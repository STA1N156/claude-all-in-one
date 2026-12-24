//! 配置 DTO(instances / accounts / system)。
//!
//! 配置驱动(借鉴 ALLinOne 的 YAML 形态)。三份配置:
//! - [`InstancesConfig`] 进程拓扑(多进程核心:router + 各 worker 出口/账号组)
//! - [`AccountsConfig`]  账号(按组分配到 worker)
//! - [`SystemConfig`]    运行开关(缓存/empty-fallback 等热调参数)

pub mod agy_prompt;
pub mod automode;
pub mod batch_guard;
pub mod dario_cc;
pub mod pool_breaker;
pub mod refusal_guard;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::account::Account;

// ───────────────────────── instances.yaml ─────────────────────────

/// 进程拓扑配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstancesConfig {
    pub router: RouterConfig,
    pub workers: Vec<WorkerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouterConfig {
    /// 对外监听地址,如 `0.0.0.0:8990`。
    pub listen: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConfig {
    /// 实例号(与 `--instance N` 对应)。
    pub instance: u32,
    /// worker 监听地址(localhost 高位端口),如 `127.0.0.1:9000`。
    pub listen: String,
    /// 出口配置(本 worker 所有请求的固定出口)。
    pub egress: EgressConfig,
    /// 该 worker 管理的账号组名(对应 accounts.yaml 的 groups key)。
    pub account_group: String,
}

/// 出口配置 —— 多进程防关联的核心。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EgressConfig {
    /// 直连(系统默认出口)。
    Direct,
    /// 绑定本机源 IP(reqwest local_address)。单机双 IPv4 场景。
    LocalIp { address: String },
    /// 走外部代理(固定 IP 代理池)。
    Proxy {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
}

impl InstancesConfig {
    /// 按实例号查 worker 配置。
    pub fn worker(&self, instance: u32) -> Option<&WorkerConfig> {
        self.workers.iter().find(|w| w.instance == instance)
    }

    /// 拓扑约束校验(router/worker 启动时调用,违规直接拒绝启动):
    /// `account_group` 不得被多个 worker 绑定——账号运行态(并发槽/refresh 单飞/
    /// 冷却)都在单 worker 内存,两 worker 共享一组会让 max_concurrency 翻倍、
    /// rolling refresh_token 互相覆盖;instance 号与 listen 地址同理不得重复。
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut groups = std::collections::HashSet::new();
        let mut instances = std::collections::HashSet::new();
        let mut listens = std::collections::HashSet::new();
        for w in &self.workers {
            if !groups.insert(&w.account_group) {
                anyhow::bail!(
                    "instances.yaml 非法:账号组 '{}' 被多个 worker 绑定(并发与凭据刷新会互踩)",
                    w.account_group
                );
            }
            if !instances.insert(w.instance) {
                anyhow::bail!("instances.yaml 非法:instance={} 重复", w.instance);
            }
            if !listens.insert(&w.listen) {
                anyhow::bail!("instances.yaml 非法:listen '{}' 重复", w.listen);
            }
        }
        Ok(())
    }
}

// ───────────────────────── accounts.yaml ─────────────────────────

/// 账号配置(按组组织)。
#[derive(Debug, Clone, Serialize)]
pub struct AccountsConfig {
    /// 组名 → 组定义。
    pub groups: BTreeMap<String, AccountGroup>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountGroup {
    /// 该组使用的 provider 家族。
    pub provider: String,
    /// 组内账号。
    pub accounts: Vec<Account>,
    /// YAML 中省略了 `max_concurrency` 字段的 `account_id` 集合（供启动时按有效默认并发补齐）。
    #[serde(skip)]
    omitted_max_concurrency: std::collections::BTreeSet<String>,
}

impl<'de> Deserialize<'de> for AccountGroup {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawAccount {
            account_id: String,
            #[serde(default)]
            provider: String,
            #[serde(default)]
            max_concurrency: Option<u32>,
            #[serde(default)]
            disabled: bool,
            #[serde(default)]
            created_at: i64,
            #[serde(flatten, default)]
            extra: BTreeMap<String, serde_json::Value>,
        }
        #[derive(Deserialize)]
        struct RawAccountGroup {
            provider: String,
            accounts: Vec<RawAccount>,
        }
        let raw = RawAccountGroup::deserialize(deserializer)?;
        let mut omitted = std::collections::BTreeSet::new();
        let mut accounts = Vec::with_capacity(raw.accounts.len());
        for item in raw.accounts {
            let max_concurrency = match item.max_concurrency {
                Some(v) => v,
                None => {
                    omitted.insert(item.account_id.clone());
                    2
                }
            };
            accounts.push(Account {
                account_id: item.account_id,
                provider: item.provider,
                max_concurrency,
                disabled: item.disabled,
                created_at: item.created_at,
                extra: item.extra,
            });
        }
        Ok(Self {
            provider: raw.provider,
            accounts,
            omitted_max_concurrency: omitted,
        })
    }
}

impl<'de> Deserialize<'de> for AccountsConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawAccountsConfig {
            groups: BTreeMap<String, AccountGroup>,
        }
        let raw = RawAccountsConfig::deserialize(deserializer)?;
        Ok(Self { groups: raw.groups })
    }
}

impl AccountsConfig {
    /// 取某组的账号列表。
    pub fn group(&self, name: &str) -> Option<&AccountGroup> {
        self.groups.get(name)
    }

    /// 检查某组内指定账号在 YAML 反序列化时是否省略了 `max_concurrency`。
    pub fn is_max_concurrency_omitted(&self, group_name: &str, account_id: &str) -> bool {
        self.groups
            .get(group_name)
            .is_some_and(|g| g.omitted_max_concurrency.contains(account_id))
    }

    /// 对 YAML 中**省略了** `max_concurrency` 的 Codex 账号按有效默认并发（YAML + DB overlay）补齐；
    /// 显式填写的账号与非 Codex 账号原样保留。
    pub fn apply_codex_default_max_concurrency(&mut self, codex_default: usize) {
        let clamped = codex_default.clamp(1, u32::MAX as usize) as u32;
        for group in self.groups.values_mut() {
            for acc in &mut group.accounts {
                let effective_provider = if acc.provider.is_empty() {
                    group.provider.as_str()
                } else {
                    acc.provider.as_str()
                };
                if effective_provider.eq_ignore_ascii_case("codex")
                    && group.omitted_max_concurrency.contains(&acc.account_id)
                {
                    acc.max_concurrency = clamped;
                }
            }
        }
    }

    /// 取某组账号,并把组级 `provider` 传播到每个账号(账号级 provider 省略时)。
    pub fn group_accounts_with_provider(&self, name: &str) -> Option<Vec<Account>> {
        let g = self.groups.get(name)?;
        Some(
            g.accounts
                .iter()
                .cloned()
                .map(|mut a| {
                    if a.provider.is_empty() {
                        a.provider = g.provider.clone();
                    }
                    a
                })
                .collect(),
        )
    }
}

// ───────────────────────── system.yaml ─────────────────────────

/// 运行开关(热调参数,沿用旧项目语义)。
///
/// 注:空响应不设配置——v60 起不做任何反代侧重试/兜底(实战证明换 ID 重发救不回
/// 且 error 放大触发封号),行为固定为:provider 终态 Err(EmptyResponse) →
/// worker report_failure 阈值冷却 → 终态 SSE error → 客户端自重试。
/// 上游流式请求总超时(秒)的默认值。reqwest `.timeout()` 覆盖**整请求**含读完整个
/// 流式 body;Opus 大上下文常跑 300~700s,旧硬编码 300s 会被 reqwest 在 body 读取期
/// 腰斩,表现为 502「读取上游流失败: error decoding response body」(2026-06-16 实测:
/// caio 当天 33 次 stream_io 失败几乎全卡 `duration_ms≈300003`)。0 视为未设,回落本默认。
///
/// 2026-11-24 由 720s 抬到 **3600s**:官方 Kiro CLI 3.5.0 的 `api.timeout` 默认 3600s,
/// 720s 会把还在持续出字的长输出/长子代理任务确定性截断(断流排查)。总超时只兜底
/// 「整请求跑太久」;「上游长时间没动静」由 worker 的空闲超时单独管,两者互不替代。
pub const DEFAULT_UPSTREAM_TIMEOUT_SECS: u64 = 3600;

fn default_upstream_timeout_secs() -> u64 {
    DEFAULT_UPSTREAM_TIMEOUT_SECS
}

/// 入站请求体体积上限(字节)的默认值。客户端 base64 图片/PDF 常使整请求体达数 MB;
/// axum 0.8 的 `Bytes`/`Json` 提取器默认上限仅 **2MB**,超了在 handler 执行前就被框架
/// 直接 413(且请求根本到不了业务逻辑,不入库、不可见——2026-06 线上实测)。取 **16MB**:
/// 出站护栏(gw-kiro `DEFAULT_MAX_BODY_BYTES`,2026-09-29 起 24MB,上游实测 ~32MB)之下的
/// 内置默认;生产在 system.yaml 显式设 32MB,给当前轮 + 可被 shed 裁掉的历史媒体留余量;同时是**有界**值(非 disable),防超大 body 在 router/worker
/// 入口无界缓冲撑爆内存(DoS——本网关 :38991 对外,入口提取在鉴权前完成)。8× 于旧 2MB 已
/// 决定性解除闷死;需更大可在 system.yaml 显式上调。0 视为未设,回落本默认。
pub const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

fn default_max_request_body_bytes() -> usize {
    DEFAULT_MAX_REQUEST_BODY_BYTES
}

/// `/v1/responses`(OpenAI 原生 Responses,主要是 Codex)单独的入站上限默认值:64MB。
///
/// Codex 经 NewAPI 转来时每轮整段重发历史,长会话带截图常超过通用上限 32MB
/// (2026-11-20 yapi 用户 gpt-6.1-sol 连撞两次 413)。OpenAI 文档写单请求图片总量上限 50MB,
/// 取 64MB 留余量,再大交给上游自己报错。只放宽这一个入口,其它入口仍按通用上限。
pub const DEFAULT_MAX_RESPONSES_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 报文环境信息标准化配置(见 [`crate::envnorm`])。
///
/// `providers` 里列出的线路(provider family:`kiro` / `claude-dario` / `cursor`)才处理;
/// 时区优先取号的 `extra.timezone`,否则用这里的;locale 用于 `<omo-env>` 的 `Locale:` 行。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnvNormalizeConfig {
    pub providers: Vec<String>,
    /// 默认 `Asia/Singapore`:139 直连出口所在地(时区应与出口 IP 一致)。
    pub timezone: String,
    pub locale: String,
}

impl Default for EnvNormalizeConfig {
    fn default() -> Self {
        Self { providers: Vec::new(), timezone: "Asia/Singapore".into(), locale: "en-US".into() }
    }
}

/// dario 侧车连接配置(claude-dario provider 用)。
///
/// `sidecar_url` 指向 dario-supervisor(每号一个原版 dario 进程,见 `sidecars/dario-supervisor`);
/// 空 → 回落 `http://127.0.0.1:8788`。`api_key` 同时是管理器鉴权与各 dario 进程的
/// `DARIO_API_KEY`,必须与侧车容器的 `DARIO_API_KEY` env 一致。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DarioSidecarConfig {
    /// dario-supervisor 地址,如 `http://127.0.0.1:8788`。
    pub sidecar_url: String,
    /// 管理器与各 dario 进程共用的入站鉴权 key(对应侧车 `DARIO_API_KEY` env)。
    pub api_key: String,
}

/// 思考强度档位。**闭集,由低到高**,序列化为小写串(与上游 enum 逐字一致)。
///
/// 为什么是枚举而不是 `String`:这个值会**原样进 wire**
/// (`additionalModelRequestFields.effort`),上游只认这五个串。做成 `String` 时非法值在
/// 每一层都是可表示的 —— 对抗审查三个 lens 同时指出后果:`system.yaml` 里写
/// `default_effort: hihg` 能解析成功、`GET /settings` 照实返回 `hihg`,而数据面的消费点拒收
/// 并继续用旧值,于是**控制面显示值与实际生效值永久分叉**,面板上五个档位一个都不高亮,
/// 运维每 30 秒收到一次告警却看不出该改哪里。改成枚举后 serde 在配置装载与
/// `PUT /settings` 两处的边界上直接拒绝非法值,这个分叉状态不可达。
///
/// 档位**全集**在这里;"某个模型有没有这一档"是另一件事,见
/// `gw_kiro::converter::clamp_effort_for_model`(4.6 系没有 `xhigh`,4.5 系与 haiku 一档都没有)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingEffort {
    /// 由低到高的全集。`gw_kiro::anthropic_types::VALID_EFFORTS` 有一条用例钉住两者逐项相等。
    pub const ALL: [ThinkingEffort; 5] = [
        ThinkingEffort::Low,
        ThinkingEffort::Medium,
        ThinkingEffort::High,
        ThinkingEffort::Xhigh,
        ThinkingEffort::Max,
    ];

    /// wire 形态(小写)。`const` 以便在 const 上下文里取 [`DEFAULT_THINKING_EFFORT`] 的串。
    pub const fn as_str(&self) -> &'static str {
        match self {
            ThinkingEffort::Low => "low",
            ThinkingEffort::Medium => "medium",
            ThinkingEffort::High => "high",
            ThinkingEffort::Xhigh => "xhigh",
            ThinkingEffort::Max => "max",
        }
    }
}

/// 客户端**未指定** effort 时发给上游的默认思考档位。
///
/// **这里是唯一事实源** —— `gw_kiro::anthropic_types::DEFAULT_EFFORT` 是对它的别名。
/// 放在 gw-core 是因为它同时是**配置 schema 的默认值**([`ThinkingConfig`])和 adapter 的
/// 兜底档位;两处各写一份必然漂移。
///
/// 深度与延迟的取舍依据见 `gw_kiro::anthropic_types::DEFAULT_EFFORT` 的文档表格。
pub const DEFAULT_THINKING_EFFORT: ThinkingEffort = ThinkingEffort::High;


/// thinking(思维链)策略参数。可经设置面板热控(worker 30s 轮询生效)。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThinkingConfig {
    /// 客户端未带 `output_config.effort` 时用哪个档位。见 [`DEFAULT_THINKING_EFFORT`]。
    ///
    /// 只影响**没说话**的客户端:显式点了档位的请求原样透传(非法值除外)。
    pub default_effort: ThinkingEffort,
    /// 历史 assistant 消息里 thinking 块的**保留轮数**:
    /// - `0` = 全部丢弃(默认;前缀缓存最稳,即 v49 以来的现状);
    /// - `N > 0` = 只保留**倒数最近 N 个** assistant 合并单元(极大连续 assistant 段)
    ///   的 thinking,更早的一律丢弃;
    /// - `< 0` = 全量保留(测试用)。
    ///
    /// 为什么保留轮数必须由我方按「距末尾第几段」写死归一、不能客户端给多少透多少:
    /// 客户端做 thinking 滚动裁剪,原样透传会让同一条历史消息跨轮从「带 thinking」
    /// 变「不带」→ 字节抖动 → 打断 Kiro prefix cache(v49 根因,实测命中率 0.24–0.36)。
    ///
    /// ⚠️ 从 0 调到非 0(或反向)会改变历史字节:所有在途会话下一轮缓存全量 miss 一次,
    /// 之后在新字节上重新稳定。
    pub history_thinking_turns: i64,
}

/// `history_thinking_turns` 的基线默认:env `KIRO_HISTORY_THINKING_TURNS`(解析失败按 0)。
/// 与 [`env_experimental_flag`] 同款的「env 作启动默认、DB overlay 热覆盖」口径。
fn default_history_thinking_turns() -> i64 {
    std::env::var("KIRO_HISTORY_THINKING_TURNS")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

impl Default for ThinkingConfig {
    fn default() -> Self {
        Self {
            default_effort: DEFAULT_THINKING_EFFORT,
            history_thinking_turns: default_history_thinking_turns(),
        }
    }
}

/// `cursor_tool_loop_nudge` 的长度上限(字符)。admin 写侧与 gw-cursor 应用侧共用这一个值。
pub const CURSOR_TOOL_LOOP_NUDGE_MAX_CHARS: usize = 1000;

/// `cursor_cache_floor_ratio` 的内置默认:0 = 不设下限(设置里没有这个键时用它)。
///
/// 2026-11-11 02:06 曾默认 0.85 兜子代理互相覆盖的问题;用户反馈隔很久才来的请求、大量一次性
/// 小请求(真实上游是重写缓存)也被按 85% 命中收,收入大幅缩水。随后模拟器改成每会话存多段前缀
/// (`gw-cursor::cache_sim::MAX_PREFIXES_PER_KEY`)从根上解决子代理问题,下限默认回到 0,热设置保留备用。
pub const CURSOR_CACHE_FLOOR_RATIO_DEFAULT: f64 = 0.0;

/// 校验 `cursor_cache_floor_ratio`(admin 写侧与 gw-cursor 应用侧同一套规则):有限数,0~1。
pub fn validate_cursor_cache_floor_ratio(v: f64) -> Result<(), String> {
    if v.is_finite() && (0.0..=1.0).contains(&v) {
        Ok(())
    } else {
        Err(format!("cursor_cache_floor_ratio={v} 不在 0~1"))
    }
}

/// `cursor_context_report_mult` 的内置默认:1 = 不放大(设置里没有这个键时用它)。
pub const CURSOR_CONTEXT_REPORT_MULT_DEFAULT: f64 = 1.0;
/// `cursor_context_report_mult` 的上限。
pub const CURSOR_CONTEXT_REPORT_MULT_MAX: f64 = 4.0;

/// 校验 `cursor_context_report_mult`(admin 写侧与 gw-cursor 应用侧同一套规则):有限数,1~4。
pub fn validate_cursor_context_report_mult(v: f64) -> Result<(), String> {
    if v.is_finite() && (1.0..=CURSOR_CONTEXT_REPORT_MULT_MAX).contains(&v) {
        Ok(())
    } else {
        Err(format!("cursor_context_report_mult={v} 不在 1~{CURSOR_CONTEXT_REPORT_MULT_MAX}"))
    }
}

/// `cursor_thinking_mult` 单条倍数上限。admin 写侧与 gw-cursor 应用侧共用。
pub const CURSOR_THINKING_MULT_MAX: f64 = 50.0;
/// `cursor_thinking_mult` 规则条数上限。
pub const CURSOR_THINKING_MULT_MAX_RULES: usize = 32;

/// cursor 思考系数的一条规则(见 [`SystemConfig::cursor_thinking_mult`])。
///
/// 不加 `deny_unknown_fields`:理由同 [`KiroExtraModelSpec`](worker 读侧要宽容)。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThinkingMultRule {
    /// 模型名关键字:客户端模型名(小写)**包含**它即命中,如 `fable`、`claude`。
    pub model: String,
    /// 倍数:计费思考 token = 思考摘要 token × 它。
    pub mult: f64,
}

/// 校验 `cursor_thinking_mult`(admin 写侧与 gw-cursor 应用侧同一套规则)。
pub fn validate_cursor_thinking_mult(rules: &[ThinkingMultRule]) -> Result<(), String> {
    if rules.len() > CURSOR_THINKING_MULT_MAX_RULES {
        return Err(format!("规则 {} 条,上限 {CURSOR_THINKING_MULT_MAX_RULES}", rules.len()));
    }
    for (i, r) in rules.iter().enumerate() {
        if r.model.trim().is_empty() {
            return Err(format!("第 {} 条的 model 为空", i + 1));
        }
        if !r.mult.is_finite() || r.mult < 0.0 || r.mult > CURSOR_THINKING_MULT_MAX {
            return Err(format!(
                "第 {} 条({})的 mult={} 不在 0~{CURSOR_THINKING_MULT_MAX}",
                i + 1,
                r.model,
                r.mult
            ));
        }
    }
    Ok(())
}

/// 外部独立代理池 (`gw-egress`) 控制面连接配置（可选，放顶层以兼容旧 worker 镜像）。
///
/// 未配置 `url` 时 CAIO 完全保持原本地 `egress_pool` 逻辑；配置后管理面可实时拉取
/// `gw-egress` 节点列表（国家/城市、IP 类型、风险分、占位与污点），手动选定代理时由控制面
/// 申请 `mode: "direct"` + `permanent: true` 租约并将直连 URL 与地理快照落库进 `account.extra`。
/// 数据面仍直接读 `extra.proxy` 直连上游，因此 `gw-egress` 短暂重启不影响在线转发。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EgressServiceConfig {
    /// `gw-egress` HTTP 地址（如 `http://127.0.0.1:18090`）；留空时回落环境变量 `CAIO_EGRESS_URL`。
    pub url: String,
    /// `gw-egress` Bearer 令牌；留空时回落环境变量 `CAIO_EGRESS_TOKEN`（推荐，避免凭据进 yaml）。
    pub token: String,
    /// 默认租约独占策略（缺省 `"shared"`，允许同代理在 `max_leases` 上限内手动挂多号）。
    /// 可选：`"shared"` | `"exclusive_per_provider"` | `"exclusive_global"`。
    pub default_exclusivity: String,
    /// 按 provider 覆写默认独占策略（键不区分大小写，如 `{"codex": "exclusive_per_provider"}`）。
    pub provider_exclusivity: BTreeMap<String, String>,
    /// 本实例在 `gw-egress` 中的 consumer 标识（可选，留空时回落 `CAIO_EGRESS_CONSUMER`）。
    /// 配置后在租约签发校验与 `sync-existing` 存量认领时核对 `lease.consumer` 归属。
    pub consumer: String,
}

impl Default for EgressServiceConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            token: String::new(),
            default_exclusivity: "shared".to_string(),
            provider_exclusivity: BTreeMap::new(),
            consumer: String::new(),
        }
    }
}

impl std::fmt::Debug for EgressServiceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let safe_url = match self.url.split_once("://") {
            Some((scheme, rest)) if rest.contains('@') => {
                let after_at = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or("");
                format!("{scheme}://[REDACTED]@{after_at}")
            }
            _ => self.url.clone(),
        };
        f.debug_struct("EgressServiceConfig")
            .field("url", &safe_url)
            .field("token", &if self.token.trim().is_empty() { "" } else { "[REDACTED]" })
            .field("default_exclusivity", &self.default_exclusivity)
            .field("provider_exclusivity", &self.provider_exclusivity)
            .field("consumer", &self.consumer)
            .finish()
    }
}

impl EgressServiceConfig {
    /// 严格校验租约独占策略名（空串回落 `"shared"`，非法拼写 fail-closed 报错）。
    pub fn validate_exclusivity(raw: &str) -> Result<&'static str, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "shared" => Ok("shared"),
            "exclusive_per_provider" => Ok("exclusive_per_provider"),
            "exclusive_global" => Ok("exclusive_global"),
            other => Err(format!(
                "egress_service 非法独占策略 `{other}`（仅允许 shared / exclusive_per_provider / exclusive_global）"
            )),
        }
    }

    /// 严格校验 `gw-egress` 基础 URL：仅允许 `http://` / `https://`，且禁止 userinfo、query、fragment。
    pub fn validate_base_url(raw: &str) -> Result<String, String> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("egress_service.url 不能为空".to_string());
        }
        let lower = trimmed.to_ascii_lowercase();
        let rest = if let Some(r) = lower.strip_prefix("http://") {
            &trimmed["http://".len()..].get(..r.len()).unwrap_or("")
        } else if let Some(r) = lower.strip_prefix("https://") {
            &trimmed["https://".len()..].get(..r.len()).unwrap_or("")
        } else {
            return Err("egress_service.url 仅支持 http:// 或 https://".to_string());
        };
        if rest.is_empty() || rest.starts_with('/') {
            return Err("egress_service.url 缺少主机名".to_string());
        }
        if rest.contains('@') {
            return Err("egress_service.url 禁止携带 userinfo 凭据".to_string());
        }
        if rest.contains('?') || rest.contains('#') {
            return Err("egress_service.url 禁止携带 query 或 fragment".to_string());
        }
        if rest.chars().any(char::is_whitespace) {
            return Err("egress_service.url 不能包含空白字符".to_string());
        }
        Ok(trimmed.to_string())
    }

    /// 校验当前配置是否合法（用于启动与构造客户端时 fail-closed，避免拼错策略名静默退回 shared）。
    pub fn validate(&self) -> Result<(), String> {
        if let Some(u) = self.effective_url() {
            Self::validate_base_url(&u)?;
        }
        Self::validate_exclusivity(&self.default_exclusivity)?;
        for (provider, raw_mode) in &self.provider_exclusivity {
            Self::validate_exclusivity(raw_mode)
                .map_err(|e| format!("provider `{provider}`: {e}"))?;
        }
        Ok(())
    }

    /// 解析合法独占策略名（已通过 [`Self::validate`] 后安全调用；空串回落 `"shared"`）。
    pub fn normalize_exclusivity(raw: &str) -> &'static str {
        Self::validate_exclusivity(raw).unwrap_or("shared")
    }

    /// 有效的 `gw-egress` 基础 URL（yaml 优先，环境变量 `CAIO_EGRESS_URL` 兜底，去末尾 `/`）。
    pub fn effective_url(&self) -> Option<String> {
        let from_yaml = self.url.trim().trim_end_matches('/');
        if !from_yaml.is_empty() {
            return Some(from_yaml.to_string());
        }
        std::env::var("CAIO_EGRESS_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
    }

    /// 有效的 Bearer 令牌（yaml 优先，环境变量 `CAIO_EGRESS_TOKEN` 兜底）。
    pub fn effective_token(&self) -> Option<String> {
        let from_yaml = self.token.trim();
        if !from_yaml.is_empty() {
            return Some(from_yaml.to_string());
        }
        std::env::var("CAIO_EGRESS_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// 有效的 consumer 标识（yaml 优先，环境变量 `CAIO_EGRESS_CONSUMER` 兜底；空则返回 `None`）。
    pub fn effective_consumer(&self) -> Option<String> {
        let from_yaml = self.consumer.trim();
        if !from_yaml.is_empty() {
            return Some(from_yaml.to_string());
        }
        std::env::var("CAIO_EGRESS_CONSUMER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// 是否已启用外部代理池集成。
    pub fn is_enabled(&self) -> bool {
        self.effective_url().is_some()
    }

    /// 按 provider 取应请求的租约独占策略（`provider_exclusivity` 优先，其次 `default_exclusivity`，缺省 `"shared"`）。
    pub fn exclusivity_for(&self, provider: &str) -> &'static str {
        let target = provider.trim().to_ascii_lowercase();
        if !target.is_empty() {
            for (k, v) in &self.provider_exclusivity {
                if k.trim().eq_ignore_ascii_case(&target) {
                    return Self::normalize_exclusivity(v);
                }
            }
        }
        Self::normalize_exclusivity(&self.default_exclusivity)
    }
}

/// Google Plan (3P) 拟人化调度与节律控制参数（Phase 3，全部 `#[serde(default)]` 向后兼容）。
///
/// 挂在 [`SystemConfig::google_plan`] 顶层段（老镜像忽略未知顶层字段），并同步映射到
/// [`SystemSettings`] 的 `google_plan_*` 热调字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GooglePlanSchedulerConfig {
    /// 3P 通道会话亲和 TTL（秒，默认 21600 = 6 小时；防开发者短离后半截长对话空降新号）。
    pub affinity_ttl_secs: u64,
    /// 3P 通道亲和等待预算（毫秒，默认 5000 = 5 秒；0 = 不等待）。
    pub affinity_hold_ms: u64,
    /// 3P 单号最小起跑间隔下限（毫秒，默认 100；模拟正常客户端网络抖动、消除 0ms 机械连发；0 = 关闭）。
    pub start_spacing_min_ms: u64,
    /// 3P 单号最小起跑间隔上限（毫秒，默认 350；每次起跑在 `[min, max]` 间随机抽样，且老会话原地微等不切号）。
    pub start_spacing_max_ms: u64,
    /// 3P 新号是否纳入暖机限速（默认 `false`，不把 3P 订阅号压入 Kiro 暖机档位；需要时可后台热开）。
    pub warmup_enabled: bool,
    /// 租户/客户 → 固定账号子集大小（一致性哈希槽位数，默认 2；`0` = 关闭子集限制、退回全池选号）。
    pub tenant_subset_size: usize,
    /// 429/5xx 切号及 3P→AGY 跨轨重放前的随机退避下限（毫秒，默认 1500；0 = 关闭）。
    pub replay_backoff_min_ms: u64,
    /// 429/5xx 切号及 3P→AGY 跨轨重放前的随机退避上限（毫秒，默认 5000）。
    pub replay_backoff_max_ms: u64,
    /// 单号每小时请求软上限（默认 0 = 不限；> 0 时防短时烧穿共享配额）。
    pub hourly_request_cap: u32,
    /// 单号每日请求软上限（默认 0 = 不限；> 0 时平滑 30 天消费斜率）。
    pub daily_request_cap: u32,
    /// 可选低频/休眠窗开关（默认 `false`，按账号时区或全局时区的本地小时生效）。
    pub quiet_hours_enabled: bool,
    /// 休眠窗起始本地小时（0..=23，默认 1 = 01:00）。
    pub quiet_hours_start: u8,
    /// 休眠窗结束本地小时（0..=23，默认 7 = 07:00；支持跨午夜如 23 -> 7）。
    pub quiet_hours_end: u8,
    /// 休眠窗内允许的降速 RPM 上限（默认 1；`0` = 休眠窗内暂停向该号派发）。
    pub quiet_hours_rpm: u32,
    /// 仅对已绑定 3P（`has_google_plan_binding`）的双轨 AGY 账号生效：其 AGY 侧后台初始探活与定时巡检是否按活跃态懒触发（默认 `false`；纯 AGY 账号绝不受影响）。
    pub agy_lazy_quota_probe: bool,
}

impl Default for GooglePlanSchedulerConfig {
    fn default() -> Self {
        Self {
            affinity_ttl_secs: 21_600,
            affinity_hold_ms: 5_000,
            start_spacing_min_ms: 100,
            start_spacing_max_ms: 350,
            warmup_enabled: false,
            tenant_subset_size: 2,
            replay_backoff_min_ms: 1_500,
            replay_backoff_max_ms: 5_000,
            hourly_request_cap: 0,
            daily_request_cap: 0,
            quiet_hours_enabled: false,
            quiet_hours_start: 1,
            quiet_hours_end: 7,
            quiet_hours_rpm: 1,
            agy_lazy_quota_probe: false,
        }
    }
}

/// `google_plan_start_spacing_{min,max}_ms` 硬上限（60s，防止恶意/手误超大退避卡死请求或 `max - min + 1` 溢出）。
pub const GOOGLE_PLAN_START_SPACING_MAX_CAP_MS: u64 = 60_000;
/// `google_plan_replay_backoff_{min,max}_ms` 硬上限（60s，防止跨号/跨轨重放无限等待或 `max - min + 1` 溢出）。
pub const GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS: u64 = 60_000;

impl GooglePlanSchedulerConfig {
    /// 规范化起跑间隔随机区间 `(min_ms, max_ms)`。
    /// `start_spacing_min_ms == 0` 显式关闭起跑间隔，返回 `(0, 0)`；
    /// 否则双端均夹紧到 `GOOGLE_PLAN_START_SPACING_MAX_CAP_MS` 且保证 `max_ms >= min_ms`。
    pub fn normalized_start_spacing_ms(&self) -> (u64, u64) {
        if self.start_spacing_min_ms == 0 {
            return (0, 0);
        }
        let min = self.start_spacing_min_ms.min(GOOGLE_PLAN_START_SPACING_MAX_CAP_MS);
        let max = self
            .start_spacing_max_ms
            .min(GOOGLE_PLAN_START_SPACING_MAX_CAP_MS)
            .max(min);
        (min, max)
    }

    /// 规范化跨号/跨轨重放前随机退避区间 `(min_ms, max_ms)`。
    /// `replay_backoff_min_ms == 0` 显式关闭重放退避，返回 `(0, 0)`；
    /// 否则双端均夹紧到 `GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS` 且保证 `max_ms >= min_ms`。
    pub fn normalized_replay_backoff_ms(&self) -> (u64, u64) {
        if self.replay_backoff_min_ms == 0 {
            return (0, 0);
        }
        let min = self.replay_backoff_min_ms.min(GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS);
        let max = self
            .replay_backoff_max_ms
            .min(GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS)
            .max(min);
        (min, max)
    }

    /// 判定给定本地小时（0..=23）是否落入休眠窗（半开区间 `[start, end)`，支持跨午夜）。
    /// `quiet_hours_enabled == false` 或 `start == end` 时返回 `false`。
    pub fn in_quiet_hours(&self, local_hour: u8) -> bool {
        if !self.quiet_hours_enabled || local_hour >= 24 {
            return false;
        }
        let s = self.quiet_hours_start % 24;
        let e = self.quiet_hours_end % 24;
        if s == e {
            return false;
        }
        if s < e {
            local_hour >= s && local_hour < e
        } else {
            local_hour >= s || local_hour < e
        }
    }

    /// 校验配置合法性（admin 写侧与 worker 应用侧共用）。
    pub fn validate(&self) -> Result<(), String> {
        if self.quiet_hours_start >= 24 {
            return Err(format!(
                "google_plan_quiet_hours_start={} 须在 0..=23",
                self.quiet_hours_start
            ));
        }
        if self.quiet_hours_end >= 24 {
            return Err(format!(
                "google_plan_quiet_hours_end={} 须在 0..=23",
                self.quiet_hours_end
            ));
        }
        if self.start_spacing_min_ms > GOOGLE_PLAN_START_SPACING_MAX_CAP_MS {
            return Err(format!(
                "google_plan_start_spacing_min_ms({}) 不得超过上限 {GOOGLE_PLAN_START_SPACING_MAX_CAP_MS}",
                self.start_spacing_min_ms
            ));
        }
        if self.start_spacing_max_ms > GOOGLE_PLAN_START_SPACING_MAX_CAP_MS {
            return Err(format!(
                "google_plan_start_spacing_max_ms({}) 不得超过上限 {GOOGLE_PLAN_START_SPACING_MAX_CAP_MS}",
                self.start_spacing_max_ms
            ));
        }
        if self.start_spacing_max_ms < self.start_spacing_min_ms {
            return Err(format!(
                "google_plan_start_spacing_max_ms({}) 不得小于 google_plan_start_spacing_min_ms({})",
                self.start_spacing_max_ms, self.start_spacing_min_ms
            ));
        }
        if self.replay_backoff_min_ms > GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS {
            return Err(format!(
                "google_plan_replay_backoff_min_ms({}) 不得超过上限 {GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS}",
                self.replay_backoff_min_ms
            ));
        }
        if self.replay_backoff_max_ms > GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS {
            return Err(format!(
                "google_plan_replay_backoff_max_ms({}) 不得超过上限 {GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS}",
                self.replay_backoff_max_ms
            ));
        }
        if self.replay_backoff_max_ms < self.replay_backoff_min_ms {
            return Err(format!(
                "google_plan_replay_backoff_max_ms({}) 不得小于 google_plan_replay_backoff_min_ms({})",
                self.replay_backoff_max_ms, self.replay_backoff_min_ms
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemConfig {
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub admin: AdminConfig,
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    #[serde(default)]
    pub image: ImageConfig,
    #[serde(default)]
    pub experimental: ExperimentalConfig,
    /// thinking(思维链)策略。见 [`ThinkingConfig`]。
    #[serde(default)]
    pub thinking: ThinkingConfig,
    /// 上游流式请求总超时(秒)。详见 [`DEFAULT_UPSTREAM_TIMEOUT_SECS`]。
    /// `#[derive(Default)]` 会给 0——build_client 内把 0 视为未设回落默认,故 0 安全。
    #[serde(default = "default_upstream_timeout_secs")]
    pub upstream_timeout_secs: u64,
    /// 入站请求体体积上限(字节)。详见 [`DEFAULT_MAX_REQUEST_BODY_BYTES`]。
    /// **启动期一次性参数**:axum `DefaultBodyLimit` 在 app 构建时定,不随 30s overlay 热重载,
    /// 故不进 `SystemSettings`(避免"前端改了不重启不生效"的误导)。`#[derive(Default)]` 给 0,
    /// 经 [`effective_max_request_body_bytes`](Self::effective_max_request_body_bytes) 回落默认。
    #[serde(default = "default_max_request_body_bytes")]
    pub max_request_body_bytes: usize,
    /// `/v1/responses` 入口单独的入站上限(字节),启动期参数。0 = 用
    /// [`DEFAULT_MAX_RESPONSES_BODY_BYTES`];有效值不低于通用上限,见
    /// [`effective_max_responses_body_bytes`](Self::effective_max_responses_body_bytes)。
    #[serde(default)]
    pub max_responses_body_bytes: usize,
    /// dario sidecar(claude-dario provider)连接参数。
    /// **启动期参数**:worker 启动时一次性注入 provider 工厂;改后需重启相关 worker。
    #[serde(default)]
    pub dario: DarioSidecarConfig,
    /// **热追加/覆盖的 cursor 模型目录**(默认空 = 纯内置目录)。
    ///
    /// cursor 上游不提供菜单查询,模型表只能内置;但「新模型能不能用」又只能靠实测。
    /// 本字段让试探新模型**不用重新部署**:DB overlay 热改后 30s 内 worker 生效。
    /// `menu=false`(默认)= 探测位:可被点名、出现在 `/v1/models`,但不进每个
    /// 请求都带的 `1.14` 清单 —— 热配置只允许**试**,菜单位要回代码对齐真机快照
    /// 才能转正。同名条目整体覆盖内置项(参数一起换)。
    #[serde(default)]
    pub cursor_extra_models: Vec<ExtraModelSpec>,
    /// **热追加的 Kiro 模型**(默认空 = 只有 gw-kiro 内置权威表)。
    ///
    /// Kiro 上游隔一阵就上新模型,而模型表是编译期常量 —— 此前每接一个都要重新构建部署。
    /// 本字段让新模型**不用部署**:DB overlay 热改后 30s 内 worker 生效。每条必须 `like` 一条
    /// 内置行,没写的行为字段(签名方式、分词器、effort 路径等)从它继承;只能**追加**,不能
    /// 改内置行。语义校验(重名、档位合法等)在 gw-kiro(`converter::validate_extra_models`),
    /// 写侧 admin 与读侧 worker 共用。**只影响 kiro 家族**。
    #[serde(default)]
    pub kiro_extra_models: Vec<KiroExtraModelSpec>,
    /// 停止向 Kiro 账号分配 Opus 5.5 请求（包括所有别名和思考版）。
    #[serde(default)]
    pub kiro_disable_opus_5_5: bool,
    /// **cursor 内建工具护栏的策略句**(默认空 = 用 gw-cursor 内置默认)。
    ///
    /// Cursor 的内建工具(终端、读写文件、代码库检索、网页搜索)是服务端自带的,
    /// 哪怕我方一个工具都不声明模型照样会调,而反代执行不了 —— 只能收口,
    /// 表现成「半截回答」。护栏是追加在系统提示末尾的一段话,生产实测 12 小时里
    /// 仍有 302 次收口(296 次发生在已出字之后),所以文案要能反复调。
    ///
    /// 只有**策略句**在这里(「清单里没有的能力怎么办」这类自然语言);
    /// 工具闭集与能力替代表由 gw-cursor 按每次请求的 `tools` **代码生成**,
    /// 配置里没有占位符 —— 模板拼错会静默丢掉整个闭集,而闭集是这道护栏最硬的一半。
    ///
    /// **命名空间**:与 [`Self::cursor_extra_models`] 一致的 `cursor_` 前缀。
    /// 这个旋钮只影响 cursor 家族,kiro / claude-dario / claude-subprocess 一律不读它。
    #[serde(default)]
    pub cursor_tool_guard: String,
    /// dario 线把非 Claude Code 客户端翻译成 Claude Code 报文(见 `gw-dario::cc`):
    /// `off`(默认,与改造前逐字节一致)/ `observe`(照常转发,只记录会怎么翻译)/ `on`。
    /// 空串按 `off`。**只影响 claude-dario 家族**,其余上游一律不读。
    #[serde(default)]
    pub dario_cc_translate: String,
    /// 报文环境信息标准化(见 [`crate::envnorm`]):各线路开关 + 时区 + locale。默认全关。
    #[serde(default)]
    pub env_normalize: EnvNormalizeConfig,
    /// **cursor 线协议工具回路中间轮的提醒正文**(折叠重铺时附在工具结果之后,其后紧跟
    /// 用户原始请求)。空 = gw-cursor 内置默认(`DEFAULT_TOOL_LOOP_NUDGE`)。
    /// 与 [`Self::cursor_tool_guard`] 同理做成热配置。**只影响 cursor 家族。**
    #[serde(default)]
    pub cursor_tool_loop_nudge: String,
    /// cursor 挂流续跑(2026-11-09,见 gw-cursor `held` 模块):工具调用轮不关上游流,
    /// 客户端带结果回来时在原流上回传、不重发历史。默认关;关掉 = 旧行为(每轮重铺)。
    #[serde(default)]
    pub cursor_hold_tool_streams: bool,
    /// **cursor 自造会话状态**:CLI 形态拿不到续轮描述符时,按客户端完整历史重建服务端
    /// 同款的消息 blob 列表放进 `conversation_state.1`,代替把整段历史折成一条重发
    /// (后者让上游每轮整段重写提示缓存)。默认关。**只影响 cursor 家族。**
    #[serde(default)]
    pub cursor_blob_history: bool,
    /// **cursor 思考系数**:上游没给用量、输出靠自估时,思考摘要 token × 倍数计进输出
    /// (Claude 给 Cursor 的思考是摘要,完整思考数拿不到)。按顺序匹配客户端模型名,
    /// 第一条命中的生效,都不命中 = 1 倍。**空 = gw-cursor 内置默认**(fable 2.67、其余 Claude 4)。
    /// 上游给了用量(`1.14`)时不用它。热配置,30 秒生效。**只影响 cursor 家族。**
    #[serde(default)]
    pub cursor_thinking_mult: Vec<ThinkingMultRule>,
    /// **cursor 模拟缓存命中的下限**(占总输入的比例,0~1)。上游没给缓存数、用模拟值时,
    /// 模拟命中低于它就按它上报。None = [`CURSOR_CACHE_FLOOR_RATIO_DEFAULT`](0,不设下限)。只管下限,
    /// 不接 kiro 那套倍率/上限(`cache_read_multiplier` / `cache_cap_ratio`),也不读
    /// `cache_floor_ratio`(那个只给 kiro)。热配置,30 秒生效。**只影响 cursor 家族。**
    #[serde(default)]
    pub cursor_cache_floor_ratio: Option<f64>,
    /// **cursor 报给客户端的上下文放大倍数**(1~4)。上游没给用量、输入靠估算时,把估算的总上下文
    /// 乘这个倍数再报给客户端,多出来的部分记成缓存读取(计费最便宜的一档)。
    ///
    /// 为什么(2026-11-11):估算按「ASCII 4 字符/token、图片不计」,对上 Cursor 账单真实上下文
    /// 只有约一半(中位 1.9 倍)。Claude Code 按回包用量决定何时自动压缩,于是一直以为还有空间,
    /// 会话涨过 Cursor 的 1M 上限后服务端每轮总结 1~2 分钟,模型只剩摘要、每轮重新规划。
    /// 放大后客户端在安全范围内自己压缩。None = [`CURSOR_CONTEXT_REPORT_MULT_DEFAULT`](1,不放大)。
    /// 只改给客户端的线上用量,caio 入库用量不变。热配置,30 秒生效。**只影响 cursor 家族。**
    #[serde(default)]
    pub cursor_context_report_mult: Option<f64>,
    /// 子机 hub 的本地口(worker / admin 经它访问子机上的 dario)。空 = 默认
    /// [`crate::node::DEFAULT_HUB_URL`]。
    ///
    /// 放在**顶层**而不是 `dario` 段:`DarioSidecarConfig` 带 `deny_unknown_fields`,
    /// 所有容器共用一份 system.yaml,往那里加字段会让还没升级的老镜像起不来。
    /// 顶层没有 deny,老镜像会忽略它。
    #[serde(default)]
    pub node_hub_url: String,
    /// dario 的 CC 模板数据(dario 产物里的 `dist/cc-template-data.json`,只读挂进 worker-dario)。
    /// 翻译成 Claude Code 报文时用其中的版本、身份行、CC 工具定义与字段顺序 —— 跟着 dario 升级走,
    /// 不在 caio 里硬编码。空 / 读不到 = 不翻译(行为同 `dario_cc_translate=off`)。
    ///
    /// 与 [`Self::node_hub_url`] 同理放在**顶层**:`dario` 段带 `deny_unknown_fields`,只升级
    /// worker-dario 时其余老镜像读到新字段会起不来。
    #[serde(default)]
    pub dario_cc_template_path: String,
    /// 子机远端 bash(/exec)的独立钥匙。与 dario.api_key 分开:后者的持有面太广
    /// (管理器、worker、每个 dario 进程),不能让它等于「全舰队的 shell」。
    /// 空 = exec 关闭(fail-closed)。也可用环境变量 CAIO_EXEC_KEY(子机 hub 容器
    /// 共享这份 system.yaml,不需要单独传参)。同样放**顶层**(老镜像会忽略它)。
    #[serde(default)]
    pub node_exec_key: Option<String>,
    /// Claude Code 自动模式安全分类器请求的处理方式(省钱开关,默认关)。
    /// 详见 [`crate::config::automode`]。同样放**顶层**(老镜像会忽略它)。
    #[serde(default)]
    pub auto_mode_classifier: crate::config::automode::AutoModeConfig,
    /// 批量任务拦截(同一提示词模板的单轮请求短时间涌入 → 判定并拒绝)。详见 [`crate::config::batch_guard`]。
    /// 放**顶层**、结构体级 serde(default):老镜像忽略它,少写字段不影响启动。
    #[serde(default)]
    pub batch_guard: crate::config::batch_guard::BatchGuardConfig,
    /// 拒答记忆(同一条请求被上游分类器拒答后,重发钉回原号、超次数本地回拒答)。
    /// 详见 [`crate::config::refusal_guard`]。放**顶层**,老镜像忽略它。
    #[serde(default)]
    pub refusal_guard: crate::config::refusal_guard::RefusalGuardConfig,
    /// 号池熔断(短时间内多个号首次被封 / 掉 FREE → 整池暂停接单,手动恢复)。
    /// 详见 [`crate::config::pool_breaker`]。放**顶层**,老镜像忽略它。
    #[serde(default)]
    pub pool_breaker: crate::config::pool_breaker::PoolBreakerConfig,
    /// Antigravity (`agy`) CLI 二进制路径(空 = 自动按环境变量 `AGY_BINARY_PATH` / `/usr/local/bin/agy` / `~/.local/bin/agy` 探测)。
    #[serde(default)]
    pub agy_binary_path: String,
    /// 热追加的 Antigravity Gemini 模型列表(默认空 = 内置 3.8 Flash 系列 + 账号实时 `availableModels` 动态并集)。
    #[serde(default)]
    pub agy_extra_models: Vec<String>,
    /// Antigravity 是否放行原生 `search_web` 联网搜索(`None` = 默认开启 `true`)。
    #[serde(default)]
    pub agy_web_search: Option<bool>,
    /// Antigravity 工具调用挂流续跑开关(`None` = 默认开启 `true`,挂起回环 `POST /mcp` 零历史重传)。
    #[serde(default)]
    pub agy_hold_tool_streams: Option<bool>,
    /// Antigravity 自定义工具引导词覆盖(空 = 内置 `DEFAULT_TOOL_GUARD`)。
    #[serde(default)]
    pub agy_tool_guard: String,
    /// Antigravity 工具回路折叠提醒覆盖(空 = 内置 `DEFAULT_TOOL_LOOP_NUDGE`)。
    #[serde(default)]
    pub agy_tool_loop_nudge: String,
    /// Antigravity 客户端系统提示改写规则(空 = gw-agy 内置默认;`off`/`[]` = 关闭;其余 = 规则 JSON)。
    /// 格式与校验见 [`crate::config::agy_prompt`]。
    #[serde(default)]
    pub agy_prompt_rewrites: String,
    /// Kilo Gateway 客户端系统提示改写规则(空 = gw-kilo 内置默认;`off`/`[]` = 关闭;其余 = 规则 JSON)。
    /// 格式与校验见 [`crate::config::agy_prompt`]。
    #[serde(default)]
    pub kilo_prompt_rewrites: String,
    /// Kilo Gateway 输出 token 软上限覆盖(`None` = 默认 32000，合法范围 1..=128000)。
    #[serde(default)]
    pub kilo_max_output_tokens: Option<u32>,
    /// AGY 账号挂载的第三方 Agent 通道（Google Plan / 3P）全局总开关（默认关闭，未启用时零副作用）。
    #[serde(default)]
    pub agy_third_party_enabled: bool,
    /// AGY 账号同时具备 AGY 与第三方通道时的默认额度优先级（`third_party_first` / `agy_first`）。
    #[serde(default = "default_agy_third_party_priority")]
    pub agy_third_party_priority: String,
    /// Kiro 渠道追加在客户端系统提示末尾的网关文字(只在请求带工具时追加)。
    /// 空 = gw-kiro 内置默认(工具调用说明);`off` = 什么都不加;其余 = 原样用这段文字。
    /// 2026-12-01 起取代原先写死的身份覆盖 / 隐私策略 / 「静默服从」四段注入。
    #[serde(default)]
    pub kiro_system_suffix: String,
    /// 认不出的客户端带来的系统提示怎么处理,全局一份(所有线路、所有账号同一个值)。
    /// 空 / `drop_unknown` = 不发上游(默认);`keep` = 照发(应急回退)。
    /// 认得出的客户端不受它影响。见 [`crate::clients::ClientSystemPolicy`]。
    #[serde(default)]
    pub client_system_policy: String,
    /// 认不出的客户端带 system 或带工具的请求拒不拒,全局一份(所有线路、所有账号同一个值)。
    /// 空 / `allow` = 放行(默认);`reject` = 拒绝。
    /// 见 [`crate::clients::UnknownClientPolicy`]。
    #[serde(default)]
    pub unknown_client_policy: String,
    /// Codex 是否上报 analytics-events（默认 `false`，匹配官方 `[analytics] enabled = false`）。
    #[serde(default)]
    pub codex_analytics_enabled: bool,
    /// Codex 是否允许 Fast 加速档（`service_tier: "priority"` / `"fast"`，默认 `false` 防止未配 2x 计费前加倍消耗号池额度）。
    #[serde(default)]
    pub codex_allow_fast_tier: bool,
    /// Codex 泛 `/v1/responses` 未显式指定 `reasoning.effort` 时的默认保底档位（默认 `"medium"`）。
    #[serde(default = "default_codex_default_reasoning_effort")]
    pub codex_default_reasoning_effort: String,
    /// Codex 账号出站客户端模式策略（默认 `single_cli`：全池锁定纯 `codex-tui`，可按账号 `extra.codex_client_mode` 覆写）。
    #[serde(default)]
    pub codex_client_mode_policy: CodexClientModePolicy,
    /// 外部独立代理池 (`gw-egress`) 控制面连接配置（顶层可选段，老镜像自动忽略）。
    #[serde(default)]
    pub egress_service: EgressServiceConfig,
    /// Google Plan (3P) 拟人化调度与节律控制参数（Phase 3，老镜像忽略顶层未知段）。
    #[serde(default)]
    pub google_plan: GooglePlanSchedulerConfig,
}

/// Codex 账号出站客户端模式策略（控制未显式配置 `extra.codex_client_mode` 的账号如何选择 `Cli` / `Desktop` 身份）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexClientModePolicy {
    /// 默认最稳：未单独覆写的账号全部锁定为 `codex-tui` (CLI) 身份，跨推理/伴随/配额/刷新 100% 一致；
    /// 下游 Codex Desktop 流量仍透明无损承接。
    #[default]
    SingleCli,
    /// 按账号持久化身份锁定单一模式（`codex_originator` 为 Desktop 且 OS 为 macOS/Windows 时锁 Desktop，否则锁 Cli）。
    LockPerAccount,
    /// 兼容旧行为：同一 macOS/Windows 账号按线程动态投影 `Cli` / `Desktop`（Linux 仍恒为 `Cli`）。
    Dynamic,
    /// 兼容滚动升级/回滚：较新镜像写入的未知策略值不阻断 `SystemSettings` 整体解析，执行口径回退 `SingleCli`。
    #[serde(other)]
    Unknown,
}

impl CodexClientModePolicy {
    pub fn resolved(self) -> Self {
        match self {
            Self::Unknown => Self::SingleCli,
            other => other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self.resolved() {
            Self::SingleCli => "single_cli",
            Self::LockPerAccount => "lock_per_account",
            Self::Dynamic => "dynamic",
            Self::Unknown => "single_cli",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "single_cli" | "cli" => Some(Self::SingleCli),
            "lock_per_account" | "locked" => Some(Self::LockPerAccount),
            "dynamic" | "auto" => Some(Self::Dynamic),
            _ => None,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self.resolved() {
            Self::SingleCli => 0,
            Self::LockPerAccount => 1,
            Self::Dynamic => 2,
            Self::Unknown => 0,
        }
    }

    pub fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::LockPerAccount,
            2 => Self::Dynamic,
            _ => Self::SingleCli,
        }
    }
}

fn default_codex_default_reasoning_effort() -> String {
    "medium".to_owned()
}

fn default_agy_third_party_priority() -> String {
    "third_party_first".to_string()
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            cache: Default::default(),
            admin: Default::default(),
            scheduler: Default::default(),
            image: Default::default(),
            experimental: Default::default(),
            thinking: Default::default(),
            upstream_timeout_secs: 0,
            max_request_body_bytes: 0,
            max_responses_body_bytes: 0,
            dario: Default::default(),
            cursor_extra_models: Default::default(),
            kiro_extra_models: Default::default(),
            kiro_disable_opus_5_5: false,
            cursor_tool_guard: Default::default(),
            dario_cc_translate: Default::default(),
            env_normalize: Default::default(),
            cursor_tool_loop_nudge: Default::default(),
            cursor_hold_tool_streams: false,
            cursor_blob_history: false,
            cursor_thinking_mult: Default::default(),
            cursor_cache_floor_ratio: None,
            cursor_context_report_mult: None,
            node_hub_url: Default::default(),
            dario_cc_template_path: Default::default(),
            node_exec_key: None,
            auto_mode_classifier: Default::default(),
            batch_guard: Default::default(),
            refusal_guard: Default::default(),
            pool_breaker: Default::default(),
            agy_binary_path: Default::default(),
            agy_extra_models: Default::default(),
            agy_web_search: None,
            agy_hold_tool_streams: None,
            agy_tool_guard: Default::default(),
            agy_tool_loop_nudge: Default::default(),
            agy_prompt_rewrites: Default::default(),
            kilo_prompt_rewrites: Default::default(),
            kilo_max_output_tokens: None,
            agy_third_party_enabled: false,
            agy_third_party_priority: default_agy_third_party_priority(),
            kiro_system_suffix: Default::default(),
            client_system_policy: Default::default(),
            unknown_client_policy: Default::default(),
            codex_analytics_enabled: false,
            codex_allow_fast_tier: false,
            codex_default_reasoning_effort: default_codex_default_reasoning_effort(),
            codex_client_mode_policy: CodexClientModePolicy::SingleCli,
            egress_service: Default::default(),
            google_plan: Default::default(),
        }
    }
}

/// `kiro_system_suffix` 的长度上限(字符)。它会追加到几乎每条带工具的 Kiro 请求里,
/// 粘进一大段会让每条请求多出成千上万 token、所有会话的 history[0] 全变 —— 写侧与 worker 侧同源拦。
pub const KIRO_SYSTEM_SUFFIX_MAX_CHARS: usize = 2000;

/// Kilo Gateway 默认输出 token 上限与最大允许配置值（对齐 `openai/gpt-6.3-astra` 的 128000 硬顶）。
pub const KILO_MAX_OUTPUT_TOKENS_DEFAULT: u32 = 32_000;
pub const KILO_MAX_OUTPUT_TOKENS_MAX: u32 = 128_000;

impl SystemConfig {
    /// 有效的 hub 本地口地址。
    pub fn effective_node_hub_url(&self) -> &str {
        let s = self.node_hub_url.trim();
        if s.is_empty() {
            crate::node::DEFAULT_HUB_URL
        } else {
            s
        }
    }

    /// 有效的 exec 钥匙:yaml 优先,环境变量 CAIO_EXEC_KEY 兜底;两头都空 = exec 关闭。
    pub fn effective_node_exec_key(&self) -> Option<String> {
        let from_yaml = self.node_exec_key.as_deref().unwrap_or("").trim();
        if !from_yaml.is_empty() {
            return Some(from_yaml.to_string());
        }
        std::env::var("CAIO_EXEC_KEY").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// 有效的 Codex 默认推理保底档位（空串回落 `"medium"`）。
    pub fn effective_codex_default_reasoning_effort(&self) -> &str {
        let s = self.codex_default_reasoning_effort.trim();
        if s.is_empty() {
            "medium"
        } else {
            s
        }
    }
}





/// 一个热追加的 cursor 模型条目(见 [`SystemConfig::cursor_extra_models`])。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraModelSpec {
    /// Cursor Run 侧模型名(线上名,如 `grok-4.7`)。
    pub name: String,
    /// 参数 `{key: val}`(照抄同族模型的 parameterDefinitions,如 effort/fast/thinking)。
    #[serde(default)]
    pub params: Vec<(String, String)>,
    /// 进不进 `1.14` 可用清单。默认 **false** = 探测位(可被点名但不进清单)。
    #[serde(default)]
    pub menu: bool,
}

/// 一个热追加的 Kiro 模型(见 [`SystemConfig::kiro_extra_models`])。
///
/// **不加 `deny_unknown_fields`**:worker 每 30s 把整份设置叠加层解析成 `SystemSettings`,
/// 新版本写进来的新字段若让旧 worker 解析失败,会冻结**全部**热设置。拼错的键由 admin 写侧拦
/// (`KIRO_EXTRA_MODEL_KEYS`)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiroExtraModelSpec {
    /// 对外裸名(客户端请求、`/v1/models` 公告用),如 `claude-haiku-6`。
    pub id: String,
    /// 上游 Kiro modelId(发包用),如 `claude-haiku-6`(4.x/5.x 系上游带点号)。
    pub kiro_model: String,
    /// 继承哪条内置行的行为字段(签名方式、分词器、effort 路径、5.5 系两个开关),
    /// 以及下面没写的可选字段。必须是内置表里的对外裸名。
    pub like: String,
    /// 展示名;缺省用 `id`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 身份行短名(`You are powered by the model named {short}`);缺省 = 展示名去掉 `Claude ` 前缀。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_short: Option<String>,
    /// 上下文窗口;缺省继承 `like`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i32>,
    /// effort 档位(升序,取自上游目录的 schema);缺省继承 `like`。空数组 = 一个字段都不发。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_levels: Option<Vec<String>>,
    /// 档位默认值;缺省:继承 `like` 的(若在档位里),否则取最低档。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// 只派给付费档(FREE 号不派)。**默认 true**:新模型通常 FREE 目录里没有,放开要显式写 false。
    #[serde(default = "default_kiro_extra_pro_only")]
    pub pro_only: bool,
    /// 只派给模型白名单里**显式写了它**的号(`extra.model_allowlist` 列了该模型;不限 = 没报名)。
    /// **默认 true**:热追加的都是新模型,号池里多数号(个人号、企业号)目录里没有它 ——
    /// 2026-11-28 fable-5.2 按「claude 系默认供应」派给新导入的不限号,只会吃
    /// INVALID_MODEL_ID 再换号。等确认全池都有了,显式写 false 放开成默认供应。
    #[serde(default = "default_kiro_extra_allowlist_only")]
    pub allowlist_only: bool,
}

fn default_kiro_extra_pro_only() -> bool {
    true
}

fn default_kiro_extra_allowlist_only() -> bool {
    true
}

/// [`KiroExtraModelSpec`] 认识的全部键(admin 写侧用来拦拼错的键)。
pub const KIRO_EXTRA_MODEL_KEYS: &[&str] = &[
    "id",
    "kiro_model",
    "like",
    "display_name",
    "identity_short",
    "context_window",
    "effort_levels",
    "default_effort",
    "pro_only",
    "allowlist_only",
];

impl SystemConfig {
    /// 入站请求体上限的**有效值**:`0`(`#[derive(Default)]` 或显式置 0)回落
    /// [`DEFAULT_MAX_REQUEST_BODY_BYTES`],否则用配置值。router 与 worker 两个 axum app
    /// 构建处都调它来设 `DefaultBodyLimit::max(..)`。
    pub fn effective_max_request_body_bytes(&self) -> usize {
        if self.max_request_body_bytes == 0 {
            DEFAULT_MAX_REQUEST_BODY_BYTES
        } else {
            self.max_request_body_bytes
        }
    }

    /// `/v1/responses` 入口的有效上限:配置值(0 回落默认 64MB),且不低于通用上限。
    pub fn effective_max_responses_body_bytes(&self) -> usize {
        let configured = if self.max_responses_body_bytes == 0 {
            DEFAULT_MAX_RESPONSES_BODY_BYTES
        } else {
            self.max_responses_body_bytes
        };
        configured.max(self.effective_max_request_body_bytes())
    }
}

/// 实验性开关。`tools_in_prefix`/`cache_point`/`agent_continuation`/`q_endpoint` 默认 **关**;
/// `thinking_signature` 默认 **开**(保留现状,见其字段注释)。均可经设置面板热控;env
/// (`KIRO_TOOLS_IN_PREFIX` / `KIRO_CACHE_POINT` / `KIRO_AGENT_CONTINUATION` /
/// `KIRO_THINKING_SIGNATURE` / `KIRO_Q_ENDPOINT`)作启动默认(后向兼容)。详见 `gw-kiro` converter/cache_point.rs。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentalConfig {
    /// 把工具定义放进 history[0] 前缀(蹭 Kiro 缓存)。⚠️ 实测会让部分客户端工具调用失效,
    /// 默认关。
    #[serde(default = "default_tools_in_prefix")]
    pub tools_in_prefix: bool,
    /// 把 Anthropic `cache_control` 翻成 Kiro `cachePoint`(实测 no-op,dormant)。
    #[serde(default = "default_cache_point")]
    pub cache_point: bool,
    /// 发**稳定** agentContinuationId(+agentTaskType="vibe")进 conversationState。默认关。
    /// 用于复刻 kiro.rs proven 配置做真实缓存命中的生产 A/B(见 gw-kiro converter/cache_point.rs)。
    #[serde(default = "default_agent_continuation")]
    pub agent_continuation: bool,
    /// 是否给响应 thinking 块附 `signature`。**默认开**(保留现状)。多上游反代场景关掉:caio 的
    /// Kiro 合成签名对真 Anthropic/Bedrock 验签非法,跨通道漂移会触发 `THINKING_SIGNATURE_INVALID`
    /// (见 gw-kiro converter/cache_point.rs::thinking_signature_enabled)。env `KIRO_THINKING_SIGNATURE=0` 关。
    #[serde(default = "default_thinking_signature")]
    pub thinking_signature: bool,
    /// 主推理上游端点选择。默认 **关**=`runtime.{region}.kiro.dev`(现状,防封对齐 static_flow
    /// 当前客户端);开=`q.{region}.amazonaws.com`(旧 CodeWhisperer 端点,与 kiro.rs 一致)。
    /// 【为何是开关】线上实测:runtime.kiro.dev 端点**真实 prompt 缓存命中 0%**、每 token 计费 ~2x;
    /// kiro.rs 走 q.amazonaws.com 端点真实命中 82-92%(报文/账号/亲和完全一致,唯一变量是端点)。
    /// ⚠️ 切旧端点更省积分,但客户端指纹偏离当前 Kiro,理论封号风险略升(kiro.rs 长期用它在跑);
    /// 可经设置面板热切,出问题一键切回。env `KIRO_Q_ENDPOINT=1` 作启动默认。
    /// **已废弃,gw-kiro 不再读取**:库里仍存这个键(别的进程认识它),但它不再有任何效果。
    #[serde(default = "default_q_endpoint")]
    pub q_endpoint: bool,
}

fn env_experimental_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}
fn default_tools_in_prefix() -> bool {
    env_experimental_flag("KIRO_TOOLS_IN_PREFIX")
}
fn default_cache_point() -> bool {
    env_experimental_flag("KIRO_CACHE_POINT")
}
fn default_agent_continuation() -> bool {
    env_experimental_flag("KIRO_AGENT_CONTINUATION")
}
fn default_q_endpoint() -> bool {
    env_experimental_flag("KIRO_Q_ENDPOINT")
}
/// thinking 签名默认 **开**(现状),仅 env 显式设 `0`/`false` 才关。
fn default_thinking_signature() -> bool {
    std::env::var("KIRO_THINKING_SIGNATURE")
        .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
        .unwrap_or(true)
}

impl Default for ExperimentalConfig {
    fn default() -> Self {
        Self {
            tools_in_prefix: default_tools_in_prefix(),
            cache_point: default_cache_point(),
            agent_continuation: default_agent_continuation(),
            thinking_signature: default_thinking_signature(),
            q_endpoint: default_q_endpoint(),
        }
    }
}

/// admin 控制面配置。`token` 未设(None / 空串)→ admin API 关闭(router 不挂 /admin)。
/// 与对外客户 apikey 完全分离:admin_token 是单一管理密钥(system.yaml 持有)。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminConfig {
    #[serde(default)]
    pub token: Option<String>,
}

impl AdminConfig {
    /// 非空 admin token(启用 admin 的充要条件)。
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref().filter(|t| !t.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    /// 启用本地 Kiro 前缀缓存。
    #[serde(default = "default_cache_enabled")]
    pub enabled: bool,
    pub read_multiplier: f64,
    pub cap_ratio: f64,
    pub floor_ratio: f64,
    /// cache_sim 会话条目 TTL(秒);worker 启动时同步到全局 sim store。
    /// 带 serde 默认,旧 system.yaml(无此字段)仍可解析。
    #[serde(default = "default_sim_ttl_secs")]
    pub sim_ttl_secs: u64,
    /// cache_sim 最大会话数(LRU 容量);worker 启动时同步到全局 sim store。
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
    /// 上报 cache_read 的策略(热调,见 [`CacheStrategy`])。旧 system.yaml 无此字段 → `sim`。
    #[serde(default)]
    pub strategy: CacheStrategy,
    /// 积分反推用的各模型计费参数,键 = Kiro 上游模型 id(如 `claude-opus-5.5`)。
    /// 不在表里的模型走模拟器。默认值见 [`default_credit_models`]。
    #[serde(default = "default_credit_models")]
    pub credit_models: std::collections::BTreeMap<String, CreditModelSpec>,
    /// 输出 token 超过此值的请求不用积分反推、退回模拟器:输出占积分大头时输入部分算不准。
    #[serde(default = "default_credit_max_output")]
    pub credit_max_output: u32,
    /// 只往便宜的方向改:积分策略的上报低于模拟器时仍取模拟器的值(客户只会少付,不会多付)。
    #[serde(default)]
    pub credit_discount_only: bool,
    /// 企业计价号(IdC / ksk_ / Azure SSO)也用积分反推(热调,默认开)。
    /// 2026-10-08 生产 48h 实测:企业号按个人号标定的参数反推,命中比例分布与个人号一致
    /// (opus-5.5 冷 14% / 热 65%,个人号 18% / 62.5%),参数通用;而模拟器在企业号上
    /// 只判对约 79%(13% 实际命中却按下限报)。关 = 旧行为,企业号退回模拟器。
    #[serde(default = "default_credit_enterprise")]
    pub credit_enterprise: bool,
    /// 输入输出口径修正(热调,默认关 = 旧口径):
    /// - 开:输出按模型分词器折算(旧公式少算约 37%),输入 = contextUsage − 本轮输出;
    /// - 关:输出按旧公式逐帧估算,输入 = contextUsage 原值(含本轮输出)。
    /// 积分反推不受它影响,恒按新口径(与 [`default_credit_models`] 的标定口径一致)。
    #[serde(default)]
    pub io_correction: bool,
    /// 保底(`floor_ratio`)只对总输入 ≥ 本值(token)的请求生效;更小的请求保底为 0。
    /// 默认 0 = 所有请求都保底(= 本字段出现之前的行为)。2026-10-14 起生产设 100000:
    /// 小请求(含脚本化批量任务)冷启动按实价收,长上下文会话仍保底。
    #[serde(default)]
    pub floor_min_input: u32,
}

fn default_sim_ttl_secs() -> u64 {
    300
}
fn default_max_sessions() -> usize {
    4096
}


fn default_credit_enterprise() -> bool {
    true
}

fn default_credit_max_output() -> u32 {
    1500
}

/// 上报给客户端的 cache_read 怎么算(热切换,见 [`CacheConfig::strategy`])。
///
/// - `Sim`(默认):前缀缓存模拟器的命中比例 × 倍率,按保底/封顶夹限(v53 起的行为)。
/// - `CreditCorrect`:用上游 meteringEvent 的真实积分反推命中比例 h,**只判冷热**:
///   h ≥ 0.5 按封顶比例上报,否则按保底比例上报。
/// - `CreditFit`:同样反推 h,按 h 本身上报(仍受保底/封顶夹限)。
///
/// 两个积分策略在拿不到积分、模型不在 [`CacheConfig::credit_models`] 表里、输出超过
/// [`CacheConfig::credit_max_output`]、零产出或企业号时,退回 `Sim`。
///
/// `Unknown` 的处理同 [`SchedulerAlgorithm`]:叠加层里写着本镜像不认识的取值时跳过
/// (保留基线),YAML 基线里的 `Unknown` 按 [`Self::resolved`] 退回 `Sim`;PUT 直接 400。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheStrategy {
    #[default]
    Sim,
    CreditCorrect,
    CreditFit,
    #[serde(other)]
    Unknown,
}

impl CacheStrategy {
    /// 实际执行的策略:未知取值保守退回模拟器。
    pub fn resolved(self) -> CacheStrategy {
        match self {
            CacheStrategy::Unknown => CacheStrategy::Sim,
            other => other,
        }
    }

    pub const fn as_str(&self) -> &'static str {
        match self {
            CacheStrategy::Sim => "sim",
            CacheStrategy::CreditCorrect => "credit_correct",
            CacheStrategy::CreditFit => "credit_fit",
            CacheStrategy::Unknown => "unknown",
        }
    }

    /// 控制面允许写入的取值(不含 `Unknown`)。
    pub const SELECTABLE: [CacheStrategy; 3] =
        [CacheStrategy::Sim, CacheStrategy::CreditCorrect, CacheStrategy::CreditFit];
}

/// 一个模型的积分计费参数(由生产轨迹拟合):
///
/// ```text
/// 积分 = miss·未命中输入/1e5 + hit·命中输入/1e5 + out·输出/1e3 + base
/// ```
///
/// 反推命中比例:`h = (miss·I + out·O + base − 积分) / ((miss − hit)·I)`,夹到 [0,1]。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CreditModelSpec {
    /// 每 10 万**未命中**输入 token 的积分。
    pub miss: f64,
    /// 每 10 万**命中**输入 token 的积分。
    pub hit: f64,
    /// 每千输出 token 的积分(输出 token 按网关的估算口径)。
    pub out: f64,
    /// 每请求常数项。
    #[serde(default)]
    pub base: f64,
}

/// `credit_models` 表最多几项(防止误贴巨表)。
pub const CREDIT_MODELS_MAX: usize = 32;

impl CreditModelSpec {
    /// 参数合法性:全部有限;miss > hit ≥ 0(否则反推公式分母非正);out ≥ 0;|base| ≤ 1。
    pub fn validate(&self) -> Result<(), String> {
        let all_finite = [self.miss, self.hit, self.out, self.base].iter().all(|v| v.is_finite());
        if !all_finite {
            return Err("参数必须是有限数".into());
        }
        if !(self.hit >= 0.0 && self.miss > self.hit) {
            return Err(format!("需满足 miss > hit ≥ 0(当前 miss={}, hit={})", self.miss, self.hit));
        }
        if self.out < 0.0 {
            return Err(format!("out 不能为负(当前 {})", self.out));
        }
        if self.base.abs() > 1.0 {
            return Err(format!("|base| 不能超过 1(当前 {})", self.base));
        }
        Ok(())
    }
}

/// 校验整张 `credit_models` 表(PUT 与 provider 热应用共用)。
pub fn validate_credit_models(
    models: &std::collections::BTreeMap<String, CreditModelSpec>,
) -> Result<(), String> {
    if models.len() > CREDIT_MODELS_MAX {
        return Err(format!("最多 {CREDIT_MODELS_MAX} 个模型(当前 {})", models.len()));
    }
    for (name, spec) in models {
        let n = name.trim();
        if n.is_empty() || n.len() > 64 || n != name {
            return Err(format!("模型名不合法: {name:?}"));
        }
        spec.validate().map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

/// 内置的各模型积分参数(2026-10-01 ~ 10-04 生产轨迹拟合,个人号;10-05 留出集检验)。
///
/// 口径与计费收尾一致:输入 = contextUsage − 本轮输出,输出 = 按分词器折算的新估算
/// (见 gw-kiro `text_tokens::OutputTally`)。历史轨迹里的输出是旧估算,按各模型实测的
/// 新/旧比(约 1.37~1.42,opus-4.6 为 1.19)换算后再拟合;所以 `out` 比旧表小、miss/hit 不变。
/// 标定样本不足的模型(opus-5 / opus-4.x / sonnet-4.x)不在表内,走模拟器。
pub fn default_credit_models() -> std::collections::BTreeMap<String, CreditModelSpec> {
    let spec = |miss, hit, out, base| CreditModelSpec { miss, hit, out, base };
    [
        ("claude-opus-5.5", spec(1.2324, 0.3595, 0.3029, -0.0119)),
        ("claude-sonnet-5.5", spec(0.8117, 0.2381, 0.2275, -0.0167)),
        ("claude-sonnet-5", spec(0.4218, 0.2364, 0.1450, -0.0060)),
        ("claude-haiku-4.5", spec(0.1416, 0.0947, 0.0328, -0.0005)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// 账号选号算法(热切换,见 [`SchedulerConfig::scheduler_algorithm`])。
///
/// - `CostIndex`(默认):最优控制调度器。每次选号对候选号估「预期代价」
///   `单价·积分(上下文, 冷/热) + κ·预计等待 + P(429)·(κ·重试耗时 + η)`,取最小。
///   依据见 2026-09-30 调度研究报告(caio-sched-sim/report):换号冷启动是积分变贵的主因,
///   该策略在历史高峰回放中比旧版省约 15% 积分,等待 p95 约 1–1.5s。
/// - `Affinity`:旧版「亲和 + 溢出」。会话钉号,主号忙等 `affinity_hold_ms` 后溢出伙伴号,
///   429 冷却后改钉。选它时行为与引入本开关前逐字节一致。
///
/// `Unknown` 是 `#[serde(other)]` 兜底:更新镜像写入的新取值被旧镜像读到时,不能让整份
/// 设置叠加层解析失败(那会冻结所有热设置,见 worker 30s 同步循环)。叠加层里的 `Unknown`
/// 被 [`SystemSettings::apply_to`] 跳过;YAML 基线里的 `Unknown` 按 [`Self::resolved`] 退回旧版。
/// `PUT /settings` 对未知取值直接 400,所以控制面写不进去。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerAlgorithm {
    #[default]
    CostIndex,
    Affinity,
    #[serde(other)]
    Unknown,
}

impl SchedulerAlgorithm {
    /// 实际执行的算法:未知取值保守退回旧版。
    pub fn resolved(self) -> SchedulerAlgorithm {
        match self {
            SchedulerAlgorithm::Unknown => SchedulerAlgorithm::Affinity,
            other => other,
        }
    }

    pub const fn as_str(&self) -> &'static str {
        match self {
            SchedulerAlgorithm::CostIndex => "cost_index",
            SchedulerAlgorithm::Affinity => "affinity",
            SchedulerAlgorithm::Unknown => "unknown",
        }
    }

    /// 控制面允许写入的取值(不含 `Unknown`)。
    pub const SELECTABLE: [SchedulerAlgorithm; 2] =
        [SchedulerAlgorithm::CostIndex, SchedulerAlgorithm::Affinity];
}

/// 账号调度/冷却参数(worker 启动时注入 AccountScheduler)。
///
/// 默认值对齐 kiro.rs 生产配置(rateLimitCooldownSecs=300 / emptyResponse 60s·3次·60s窗 /
/// affinityMapTtlSecs=1800)。`max_failures` 例外:kiro.rs 是 3 但其 5xx/网络错误**不计数**
/// (重试同号);本项目 5xx/网络计入 failure_count 并换号,故默认放宽到 5,避免上游抖动
/// 误禁健康号(有全灭自愈兜底)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerConfig {
    /// 429 限流冷却秒数(到期自愈)。
    #[serde(default = "default_rate_limit_cooldown_secs")]
    pub rate_limit_cooldown_secs: u64,
    /// 账号临时封禁(TEMPORARILY_SUSPENDED)的**基准**冷却秒数(默认 3600=1h)。
    /// 实际冷却按连续 suspend 次数指数退避:第 k 次 = 本值 * 2^(k-1),
    /// 封顶 [`Self::suspended_backoff_cap_secs`],并叠 ±20% 抖动打散整批复活的同步性。
    #[serde(default = "default_suspended_cooldown_secs")]
    pub suspended_cooldown_secs: u64,
    /// 封禁冷却的退避上限秒数(默认 86400=24h)。
    #[serde(default = "default_suspended_backoff_cap_secs")]
    pub suspended_backoff_cap_secs: u64,
    /// 同一账号**连续** suspend 复活失败达此次数 → 自动退役(disabled=1 落库,
    /// 面板可见、可手动恢复;成功一次 chat 即清零)。**0 = 不自动退役**(恢复旧行为:
    /// 死号永远每小时冷却循环)。默认 3:实测 suspend 号 0/35 恢复,整点复活风暴只会
    /// 把客户原文反复泼向死号、持续喂给上游风控"这些身份同属一个池"的关联证据。
    #[serde(default = "default_suspend_retire_strikes")]
    pub suspend_retire_strikes: u32,
    /// 空响应冷却秒数(达阈值后)。
    #[serde(default = "default_empty_response_cooldown_secs")]
    pub empty_response_cooldown_secs: u64,
    /// 空响应计数固定窗口秒数。
    #[serde(default = "default_empty_response_window_secs")]
    pub empty_response_window_secs: u64,
    /// 窗口内空响应达此次数才冷却(避免误伤偶发 empty 的健康号)。
    #[serde(default = "default_empty_response_threshold")]
    pub empty_response_threshold: u32,
    /// 连续失败(5xx/网络)达此次数自动禁用(TooManyFailures,可全灭自愈)。
    #[serde(default = "default_max_failures")]
    pub max_failures: u32,
    /// 会话亲和条目 TTL 秒数(超时未访问 = 会话重开,自然再平衡)。
    #[serde(default = "default_affinity_ttl_secs")]
    pub affinity_ttl_secs: u64,
    /// 会话亲和「粘性预算」:primary **仅因并发满**而暂不可选时,等它腾出 permit 的
    /// 最长毫秒数。`0` = **只关掉等待**。
    ///
    /// ⚠️ `0` **不等于回到本开关引入前的行为**(对抗评审第五轮 [高],两人都指出这句
    /// 原文档在撒谎)。同批上线的**固定溢出伙伴**没有开关、始终生效:primary 仅因并发满
    /// 时会话**保留 primary、改走伙伴**,而引入前是「把伙伴当场转正、永不迁回」。
    /// 于是 `hold=0` 下 A 满→落 B→A 空出后仍回 A,老实现则会一直留在 B。
    /// 这个差异是**有意的**(它正是本次改造要解决的问题),这里只是把话说准。
    ///
    /// 为什么需要(2026-08-14 实测):轮转派号会让**同一会话的相邻两轮落到不同账号**,
    /// 上游看到的是「一个用户在恢复它从未创建过的数百轮对话」——这是账号池最强的
    /// 可检测特征。当天一批 10 个号 1 小时内被 `TEMPORARILY_SUSPENDED` 掉 9 个,
    /// 被封号平均 **27.5 会话/小时、73% 换会话率**,存活号 **9.4 / 36%**,无交叉。
    ///
    /// **只钳「并发满」这一种原因**:真失效(禁用/限流/RPM/额度/不支持本模型)照旧改选。
    /// 等待不消耗换号预算,预算耗尽即 fail-open 回落原路径,绝不把请求挂死。
    #[serde(default = "default_affinity_hold_ms")]
    pub affinity_hold_ms: u64,
    /// 是否允许把**已钉扎的会话**向上迁移到更高优先级层(默认 `true` = 引入本开关前的行为)。
    /// 关掉能进一步压低换会话率,代价是高优先层的便宜号被利用得慢一些。
    #[serde(default = "default_affinity_migrate_up")]
    pub affinity_migrate_up: bool,
    /// **codex 过载避让窗口**(秒;`0` = 关闭)。只对 codex worker 生效(startup 按 provider
    /// 打开),Kiro/agy 等忽略本值。
    ///
    /// 2026-12-01 实测:上游流内 `server_is_overloaded` 是**按号**给的(同一小时 5 个号过载率
    /// 4%、其余 56%,retry-after 300~375s),而旧选号按 LRU 均匀挑,过载会话解绑后照样
    /// 落回正在过载的号。开启后,新会话(含过载解绑后的重试)优先挑窗口内**没报过过载**
    /// 的号;都报过就挑次数最少的。只是偏好、不封禁:并发满或全部过载时照常回落。
    #[serde(default = "default_codex_overload_steer_secs")]
    pub codex_overload_steer_secs: u64,
    /// Codex 单号最大活跃线程数（拟人化并发上限，默认 0 = 不限；可热调或通过账号 extra.max_active_threads 单独设置）。
    #[serde(default = "default_codex_max_active_threads")]
    pub codex_max_active_threads: usize,
    /// Codex 单号最大活跃 WebSocket 连接数上限（默认 3，最小 1）。
    #[serde(default = "default_codex_max_ws_per_account")]
    pub codex_max_ws_per_account: usize,
    /// Codex 单号请求启动最小间隔毫秒（默认 3500ms；0 = 关）。
    #[serde(default = "default_codex_start_spacing_ms")]
    pub codex_start_spacing_ms: u64,
    /// Codex 新建/未配置账号默认单号并发上限（默认 1）。
    #[serde(default = "default_codex_default_max_concurrency")]
    pub codex_default_max_concurrency: usize,
    /// Codex 默认会话亲和粘性等待预算毫秒（默认 20_000ms）。
    #[serde(default = "default_codex_default_affinity_hold_ms")]
    pub codex_default_affinity_hold_ms: u64,
    /// (号,模型)被上游判「模型不可用」(含号被限制使用该模型)后,多久内不再把该模型派给
    /// 这个号(秒,默认 6h)。到期自动再试。
    #[serde(default = "default_model_unavailable_ttl_secs")]
    pub model_unavailable_ttl_secs: u64,
    /// worker 后台配额轮询开关(默认开)。复刻真实 Kiro IDE 每 ~5min 一次 getUsageLimits 的
    /// ambient 流量(防封)+ 让配额面板无人看 dashboard 时也新鲜。与冷却阈值同放 SchedulerConfig
    /// 是为复用既有 30s 热应用路径——admin 设置面板可即时启停轮询,无需重启(对抗审查 Architect#5)。
    #[serde(default = "default_quota_poll_enabled")]
    pub quota_poll_enabled: bool,
    /// 单个入站请求最多尝试的账号数(换号重试硬上限)。默认 **2**:一个失败请求最多波及 2 个号,
    /// 而非走遍全组——杜绝「毒请求/高频重试逐个打爆全池」(2026-06 大面积封号雪崩根因)。
    /// 内容/封禁类错误(见 `UpstreamErrorKind::worth_switching_account`)命中首个号即止,更不受影响。
    #[serde(default = "default_max_switch_attempts")]
    pub max_switch_attempts: u32,
    /// Dario 账号普通 429 限流的冷却时长(秒,默认 60)。
    ///
    /// 全局 `rate_limit_cooldown_secs`(300)大于单请求 180s 截止,会让一次 429
    /// 直接改锚换号;60s 内冷却可在请求截止前结束,原号排队即可,锚点不动。
    #[serde(default = "default_dario_rate_limit_cooldown_secs")]
    pub dario_rate_limit_cooldown_secs: u64,
    /// **排队等冷却**的最长等待毫秒数。`0` = 关闭(与本开关引入前逐字节等价)。
    ///
    /// 背景(2026-07-31):企业号的上游并发是**跨租户共享**的,一堆人在抢同一个池子,
    /// 429 是竞争而非我方过载。此时二值冷却是纯亏——我们一退,槽位立刻被别人吃掉,
    /// 而客户拿到 503。开启后:`acquire` 在「全禁用」时不立刻报错,只要还有号处于
    /// **冷却态**(429/空响应/临时封禁,即 `disabled_until` 有值)且会在预算内到期,
    /// 就等它自愈再选,把限速在网关内部消化掉,客户端感知不到。
    ///
    /// ⚠️ **额度跑干的号不产生等待**:`QuotaExhausted` 的 `disabled_until` 是 `None`,
    /// 不构成"等得到"的理由。所以池子真的干了仍然快速失败,不会把客户挂满整个预算。
    /// 上限必须**远小于**下游客户端的空闲判定(yapi 为 300s 无 event 即中止),
    /// 且这段等待发生在**响应开始之前**,客户端只是变慢,不会看到半截流。
    #[serde(default = "default_queue_wait_ms")]
    pub queue_wait_ms: u64,
    /// **限流节流间隔**(毫秒),只作用于开了 `extra.queue_enabled` 的号。`0` = 关闭,
    /// 429 仍走二值冷却(与本开关引入前逐字节等价)。
    ///
    /// 背景:企业号的上游并发跨租户共享,429 是**竞争**而非我方过载。二值冷却会把号
    /// 整个拉出轮转 `rate_limit_cooldown_secs` 秒,期间请求转去烧别的号 —— 在企业号
    /// 持有大部分剩余额度时,这等于拿稀缺额度替竞争买单。改成节流后:号**不下线**,
    /// 只是本次 429 后 `pace` 毫秒内不再被选中,到点继续抢 —— 即"保持一个频率访问"。
    ///
    /// ⚠️ 定频探测正是历史上 22 分钟送走 5 个号的模式,所以配套有熔断:
    /// 连续 [`Self::rate_limit_pace_max_strikes`] 次 429 仍未成功,退回二值冷却。
    #[serde(default = "default_rate_limit_pace_ms")]
    pub rate_limit_pace_ms: u64,
    /// 节流熔断阈值:同一账号**连续**这么多次 429 后放弃节流、退回二值冷却。
    /// **`0` = 不熔断(默认)**:开了排队的号**永远只节流、不因 429 下线**。
    ///
    /// 为什么默认不熔断:上游其实给了两种不同的信号 —— 429 是「槽位被别的租户占了」
    /// (竞争,与本号健康无关),403 `TEMPORARILY_SUSPENDED` 才是「你被惩罚了」。后者走
    /// 独立分支(1h 冷却 + 不换号),已经是明确的下线信号,不需要再拿 429 的连击去**猜**。
    /// 用 429 猜的代价是实打实的:号被拉出轮转的那几秒,请求转去烧别的号,而企业号往往
    /// 正握着大部分剩余额度。无界硬撞的风险由**请求级 180s 总时限** + `pace` 频率上限兜底。
    ///
    /// 若日后真的观察到 suspend 增多,把它调回 10 左右即可恢复熔断(热调,不用重启)。
    #[serde(default = "default_rate_limit_pace_max_strikes")]
    pub rate_limit_pace_max_strikes: u32,
    /// **降层前为高优先层等待**的最长毫秒数。`0` = 关闭(与本开关引入前逐字节等价)。
    ///
    /// 背景(2026-08-04):自购速刷号挂在组内最高优先层,单号被 429 节流的那几百毫秒里,
    /// `eligible_ids` 会把它剔出合格集,请求于是**立刻降到低优先层的兜底号**。实测一个
    /// 30 分钟窗口:速刷号吃 1082 个请求,兜底号吃 169 个,而这 169 个与 429 次数分钟级
    /// 近乎 1:1 —— 零 429 的 13 分钟里兜底号精确为 0。这不是容量问题(在途并发 4–13,
    /// 上限 100),纯粹是「不肯等 250ms」。
    ///
    /// 开启后:若更高优先层存在**仅因 429 节流**而暂不可选的号,就在预算内等它回来,
    /// 而不是降层。等待发生在**响应开始之前**,客户端只是变慢、不会看到半截流;顺带
    /// 保住 prompt 缓存亲和(换号意味着 cache_read 全部重算)。
    ///
    /// ⚠️ **只等节流,不等冷却**:禁用/冷却态的号由 [`Self::queue_wait_ms`] 负责,两者
    /// 职责不重叠。预算用尽一律降层兜底,**绝不因此把错误抛给客户**。
    #[serde(default = "default_tier_hold_ms")]
    pub tier_hold_ms: u64,
    /// **请求级窗口**:一个请求开始后多少毫秒内,它的取号还允许触发上面的等待。
    /// 超出即照常降层。`0` = 关闭。
    ///
    /// 为什么必须封顶:`switch_cap(RateLimited)` 是 `total`(全组),配 180s 的请求级
    /// 总时限,若不封,一个持续撞 429 的请求能在同一个高优先号上来回弹几百次 ——
    /// 把「省钱」变成「客户干等」。窗口远小于 180s,等待也就不可能把响应推到那条硬线附近。
    ///
    /// ⚠️ 为什么是**时间窗口**而不是「等几轮」:换号重试的轮数计数器
    /// (`worker::messages` 的 `attempts`)对**所有**失败类别共用 —— 凭证刷新失败、
    /// `ModelNotAvailable` 都会消耗它。拿它当等待额度,会出现「前两轮被无关错误吃掉,
    /// 真撞上 429 时反而不许等」的反直觉行为,而这正是本开关要治的病。时间窗口只
    /// 依赖墙上时钟,不受失败类别干扰。
    #[serde(default = "default_tier_hold_window_ms")]
    pub tier_hold_window_ms: u64,
    /// **低优先新号暖机**总开关(默认开):调度 rank >= 100 的号按号龄(accounts.created_at)
    /// 获得更低的有效 RPM 上限;rank < 100 的高优号(成员边 @0 的 POWER/PRO MAX 等)
    /// 完全不受影响。背景:restock 补货的新号一上线就被鲸客流量瞬时灌满
    /// (2026-08-10 ha7477062:新号几分钟内打到封号),上游对新号的节奏容忍远低于老号。
    ///
    /// 有效 RPM = min(账号 `extra.rpm_limit`, 暖机上限) —— 暖机只收紧、**绝不放宽**
    /// 账号已有更严的上限。挂在现有 rpm_limit 滑动窗口语义上:达限后的等待/迁移/503
    /// 行为与既有定频完全一致,不改并发、不改排序、不改会话亲和。
    #[serde(default = "default_warmup_enabled")]
    pub warmup_enabled: bool,
    /// 适应期时长(小时):号龄 < 本值,有效 RPM = [`Self::warmup_phase1_rpm`]。0 = 跳过该期。
    #[serde(default = "default_warmup_phase1_hours")]
    pub warmup_phase1_hours: u64,
    /// 适应期 RPM 上限(默认 2)。
    #[serde(default = "default_warmup_phase1_rpm")]
    pub warmup_phase1_rpm: u32,
    /// 爬坡期截止(小时):号龄在 [phase1_hours, phase2_hours) 内,有效 RPM =
    /// [`Self::warmup_phase2_rpm`];号龄 ≥ 本值即毕业,恢复账号自身配置。
    #[serde(default = "default_warmup_phase2_hours")]
    pub warmup_phase2_hours: u64,
    /// 爬坡期 RPM 上限(默认 6)。
    #[serde(default = "default_warmup_phase2_rpm")]
    pub warmup_phase2_rpm: u32,
    /// **RPM 闸等待预算**(毫秒):合格号全部仅因 RPM 定频(账号 `extra.rpm_limit` 或暖机
    /// 上限)暂不可选时,等滑动窗口腾出名额再选的最长时长;耗尽仍等不到才报错。
    /// 默认 10000(10s)。
    ///
    /// 背景(2026-08-11 CUR 组生产事故):该等待原先搭 [`Self::queue_wait_ms`] 的车
    /// (排队模式专属预算),而 queue_wait_ms 默认 0、CUR 组没开排队 —— 唯一合格的
    /// cursor 号顶着自己的 rpm_limit 时,请求一秒都不等,直接 503,日志还误报
    /// 「组内所有账号均已禁用」。拆成独立预算后:等待发生在**响应开始之前**,客户端
    /// 只是变慢(yapi 空闲判定 300s,10s 预算远在其内)。
    ///
    /// 预算耗尽后的错误是 **AllRpmLimited**(独立变体,503 与中性客户端文案同
    /// AllBusy):号没死、并发也没满,只是在自我限速 —— 日志与 /health 统计
    /// 不该再撒谎。生效预算钳到 ≤ RPM 窗口(60s),再大是死重。
    #[serde(default = "default_rpm_wait_ms")]
    pub rpm_wait_ms: u64,
    /// **按分组的新号暖机策略**(键 = 分组名):命中分组的低优先新号(rank >= 100、
    /// 号龄 < `hours`)有效 RPM 收紧到 `rpm`;`hours = 0` = 该组**显式关闭暖机**。
    /// 未列出的分组走上面的全局两期暖机(由 `warmup_enabled` 总管)。
    ///
    /// 背景:全局暖机是为 kiro 补货新号设计的(2026-08-10 ha7477062),但它按 rank
    /// 一刀切,把 cursor 订阅号也限到了 2 RPM(2026-08-11 CUR 组 503 事故)。分组策略
    /// 让「哪个组要保护、保护多狠、保护多久」可按业务线分别拍板,互不拖累。
    #[serde(default)]
    pub warmup_group_policies: std::collections::BTreeMap<String, GroupWarmupPolicy>,
    /// **选号算法**(热切换)。默认 `cost_index` = 最优控制调度器;`affinity` = 旧版。
    /// 只在具备能力的 worker(kiro,且未设环境变量 `KIRO_COST_INDEX=0`)上生效,
    /// 其余 worker 恒走旧版。详见 [`SchedulerAlgorithm`]。
    #[serde(default)]
    pub scheduler_algorithm: SchedulerAlgorithm,
    /// 最优控制调度器:**等待代价 κ**(积分/秒)—— 多等 1 秒愿意付多少积分。
    /// 越小越愿意等热号(省积分、延迟高),越大越快换号。研究报告推荐 1。
    #[serde(default = "default_cost_index_kappa")]
    pub cost_index_kappa: f64,
    /// 最优控制调度器:**429 风险价 η**(积分/次)—— 每撞一次 429 记的风险成本(封号风险的代理)。
    #[serde(default = "default_cost_index_eta")]
    pub cost_index_eta: f64,
    /// 最优控制调度器:**个人号起跑间隔**(毫秒)。同号两次起跑至少隔这么久;
    /// 2026-09-30 受控实验:同一瞬间起跑多个请求易 429,错开 1–2s 可避免。0 = 不限。
    #[serde(default = "default_cost_index_start_spacing_ms")]
    pub cost_index_start_spacing_ms: u64,
    /// 最优控制调度器:**个人号 429 节流时长**(毫秒),只在 `cost_index_pace_personal` 打开时生效。
    /// 节流的号不下线、不改钉,到点继续参与选号。
    /// ⚠️ 排队号(`queue_enabled`,企业号形态)**不看这里**:两种算法下都只认
    /// `rate_limit_pace_ms` / `rate_limit_pace_max_strikes`(生产熔断 0 = 永不因 429 下线)。
    #[serde(default = "default_cost_index_pace_ms")]
    pub cost_index_pace_ms: u64,
    /// 最优控制调度器:**个人号节流熔断**。连续 429 超过这么多次退回普通冷却;0 = 永不退回。
    /// 同样只作用于开了 `cost_index_pace_personal` 的个人号,排队号不看这里。
    #[serde(default = "default_cost_index_pace_max_strikes")]
    pub cost_index_pace_max_strikes: u32,
    /// 最优控制调度器:个人号 429 后也短节流(默认关)。
    /// ⚠️ 历史上「定频探测」曾在 22 分钟内送走 5 个号(见 `rate_limit_pace_ms` 注释);
    /// 关闭时个人号照旧冷却 `rate_limit_cooldown_secs`,但**不再永久改钉**(冷却中的热号
    /// 作为「要等的候选」参与比较)。
    #[serde(default)]
    pub cost_index_pace_personal: bool,
    /// 最优控制调度器:**单请求最长等待**(毫秒,从请求开始算,不随重试叠加)。
    /// 超过后只选能立刻起跑的号;仍没有则本次取号退回旧版循环。须远小于 180s 的请求重试时限。
    #[serde(default = "default_cost_index_max_wait_ms")]
    pub cost_index_max_wait_ms: u64,
    /// 最优控制调度器:**企业号积分相对单价**(个人号 = 1)。
    #[serde(default = "default_cost_index_enterprise_price")]
    pub cost_index_enterprise_price: f64,
    /// 最优控制调度器:**上游缓存有效期**(秒)。同一线程在同一号上多久内算「热」。
    /// 2026-09-30 实测:同号 5 分钟内再访问 5–13% 冷,超过 5 分钟约 70% 冷。
    /// 2026-10-04 起它是热度曲线的时间尺度(`cost_index::WARMTH_CURVE` 按它伸缩),
    /// 线程在哪些号上跑过记 6 倍长(默认 30 分钟),过了 TTL 仍会优先回原号。
    #[serde(default = "default_cost_index_cache_ttl_secs")]
    pub cost_index_cache_ttl_secs: u64,
    /// agy 每个号同时最多服务的会话(线程)数,0 = 不限。只有 agy worker 读它(计价模型
    /// `CostModel::AGY` 打开了会话上限),Kiro 设了也不生效。会话 = 近 10 分钟有请求的线程。
    /// 新会话(或家已不可用必须搬走的会话)不派给到达上限的号;全满时最多排队
    /// `cost_index_max_wait_ms`,仍满则报繁忙。2026-12-11 当晚先后上过 8 / 10 的硬上限,用户觉得问题多、
    /// 决定取消,只留最优控制调度 —— 默认 0(关)。要临时启用:账号 extra `max_active_threads`(热调,
    /// 见 gw-app `scheduler::MAX_ACTIVE_THREADS_KEY`),或 router 升级后热设本键。
    #[serde(default = "default_agy_max_active_threads")]
    pub agy_max_active_threads: u32,
}

fn default_cost_index_kappa() -> f64 {
    1.0
}
fn default_cost_index_eta() -> f64 {
    3.0
}
fn default_cost_index_start_spacing_ms() -> u64 {
    1000
}
fn default_cost_index_pace_ms() -> u64 {
    1000
}
fn default_cost_index_pace_max_strikes() -> u32 {
    3
}
fn default_cost_index_max_wait_ms() -> u64 {
    30_000
}
fn default_cost_index_enterprise_price() -> f64 {
    3.0
}
fn default_cost_index_cache_ttl_secs() -> u64 {
    300
}
fn default_agy_max_active_threads() -> u32 {
    0
}

fn default_rate_limit_cooldown_secs() -> u64 {
    300
}
/// 排队等冷却默认**关闭**(0):新开关不改变既有行为,须显式开启。
fn default_queue_wait_ms() -> u64 {
    0
}
/// 限流节流默认**关闭**(0 = 仍走二值冷却)。
fn default_rate_limit_pace_ms() -> u64 {
    0
}
/// RPM 闸等待预算默认 10s:够一次滑动窗口腾名额,又远在下游空闲判定(yapi 300s)之内。
fn default_rpm_wait_ms() -> u64 {
    10_000
}

/// 一个分组的新号暖机策略(见 [`SchedulerConfig::warmup_group_policies`])。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupWarmupPolicy {
    /// 新号 RPM 上限(生效期内的有效上限;clamp ≥1,0 = "一次都不许"太反直觉)。
    pub rpm: u32,
    /// 暖机时长(小时):号龄 < 本值才限速。**0 = 该组显式关闭暖机**。
    pub hours: u64,
}
fn default_rate_limit_pace_max_strikes() -> u32 {
    0
}
/// 降层前等待默认**关闭**(0 = 节流即降层,与开关引入前逐字节等价)。
fn default_tier_hold_ms() -> u64 {
    0
}
fn default_tier_hold_window_ms() -> u64 {
    0
}
/// 暖机默认**开启**:补货新号是封号重灾区,默认保护;高优号不受影响,老号(>24h)无感。
fn default_warmup_enabled() -> bool {
    true
}
fn default_warmup_phase1_hours() -> u64 {
    2
}
fn default_warmup_phase1_rpm() -> u32 {
    2
}
fn default_warmup_phase2_hours() -> u64 {
    24
}
fn default_warmup_phase2_rpm() -> u32 {
    6
}
fn default_suspended_cooldown_secs() -> u64 {
    3600
}
fn default_suspended_backoff_cap_secs() -> u64 {
    86400
}
fn default_suspend_retire_strikes() -> u32 {
    3
}
fn default_empty_response_cooldown_secs() -> u64 {
    60
}
fn default_empty_response_window_secs() -> u64 {
    60
}
fn default_empty_response_threshold() -> u32 {
    3
}
fn default_max_failures() -> u32 {
    5
}
fn default_quota_poll_enabled() -> bool {
    true
}
fn default_max_switch_attempts() -> u32 {
    2
}
fn default_dario_rate_limit_cooldown_secs() -> u64 {
    60
}
fn default_affinity_ttl_secs() -> u64 {
    1800
}
/// 默认 0 = 关闭。开关式引入:不配置时行为与引入前逐字节一致,线上按需热调。
fn default_affinity_hold_ms() -> u64 {
    0
}
/// 默认 true = 保持引入本开关前的跨层向上迁移行为。
fn default_affinity_migrate_up() -> bool {
    true
}
/// 默认 300 秒:对齐上游过载回包里的 retry-after(300~375s)。
fn default_codex_overload_steer_secs() -> u64 {
    300
}
fn default_codex_max_active_threads() -> usize {
    0
}
fn default_codex_max_ws_per_account() -> usize {
    3
}
fn default_codex_start_spacing_ms() -> u64 {
    3500
}
fn default_codex_default_max_concurrency() -> usize {
    1
}
fn default_codex_default_affinity_hold_ms() -> u64 {
    20_000
}
fn default_model_unavailable_ttl_secs() -> u64 {
    6 * 3600
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            rate_limit_cooldown_secs: default_rate_limit_cooldown_secs(),
            suspended_cooldown_secs: default_suspended_cooldown_secs(),
            suspended_backoff_cap_secs: default_suspended_backoff_cap_secs(),
            suspend_retire_strikes: default_suspend_retire_strikes(),
            empty_response_cooldown_secs: default_empty_response_cooldown_secs(),
            empty_response_window_secs: default_empty_response_window_secs(),
            empty_response_threshold: default_empty_response_threshold(),
            max_failures: default_max_failures(),
            affinity_ttl_secs: default_affinity_ttl_secs(),
            affinity_hold_ms: default_affinity_hold_ms(),
            affinity_migrate_up: default_affinity_migrate_up(),
            codex_overload_steer_secs: default_codex_overload_steer_secs(),
            codex_max_active_threads: default_codex_max_active_threads(),
            codex_max_ws_per_account: default_codex_max_ws_per_account(),
            codex_start_spacing_ms: default_codex_start_spacing_ms(),
            codex_default_max_concurrency: default_codex_default_max_concurrency(),
            codex_default_affinity_hold_ms: default_codex_default_affinity_hold_ms(),
            model_unavailable_ttl_secs: default_model_unavailable_ttl_secs(),
            quota_poll_enabled: default_quota_poll_enabled(),
            max_switch_attempts: default_max_switch_attempts(),
            dario_rate_limit_cooldown_secs: default_dario_rate_limit_cooldown_secs(),
            queue_wait_ms: default_queue_wait_ms(),
            rate_limit_pace_ms: default_rate_limit_pace_ms(),
            rate_limit_pace_max_strikes: default_rate_limit_pace_max_strikes(),
            tier_hold_ms: default_tier_hold_ms(),
            tier_hold_window_ms: default_tier_hold_window_ms(),
            warmup_enabled: default_warmup_enabled(),
            warmup_phase1_hours: default_warmup_phase1_hours(),
            warmup_phase1_rpm: default_warmup_phase1_rpm(),
            warmup_phase2_hours: default_warmup_phase2_hours(),
            warmup_phase2_rpm: default_warmup_phase2_rpm(),
            rpm_wait_ms: default_rpm_wait_ms(),
            warmup_group_policies: std::collections::BTreeMap::new(),
            scheduler_algorithm: SchedulerAlgorithm::default(),
            cost_index_kappa: default_cost_index_kappa(),
            cost_index_eta: default_cost_index_eta(),
            cost_index_start_spacing_ms: default_cost_index_start_spacing_ms(),
            cost_index_pace_ms: default_cost_index_pace_ms(),
            cost_index_pace_max_strikes: default_cost_index_pace_max_strikes(),
            cost_index_pace_personal: false,
            cost_index_max_wait_ms: default_cost_index_max_wait_ms(),
            cost_index_enterprise_price: default_cost_index_enterprise_price(),
            cost_index_cache_ttl_secs: default_cost_index_cache_ttl_secs(),
            agy_max_active_threads: default_agy_max_active_threads(),
        }
    }
}

/// 图像压缩参数(🔵 移植 kiro.rs/xkiro 的四档阈值;缩放规则对齐 Anthropic 官方建议)。
///
/// 多模态请求里 base64 原图会显著撑大请求体(撞上游字节上限/抬高成本),且恶意构造的
/// 解压炸弹可 OOM 整个 worker——压缩模块自带解码前护栏。`Copy`:压缩在 blocking
/// 线程池执行,按值携带配置。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ImageConfig {
    /// 总开关。关闭后所有图片原样透传,不解码不缩放(护栏也随之失效)。
    #[serde(default = "default_image_enabled")]
    pub enabled: bool,
    /// 长边像素上限,超过则等比缩放。
    #[serde(default = "default_image_max_long_edge")]
    pub max_long_edge: u32,
    /// 单图模式总像素上限。
    #[serde(default = "default_image_max_pixels_single")]
    pub max_pixels_single: u32,
    /// 多图模式总像素上限(图片数 ≥ multi_threshold 时生效)。默认与单图相等
    /// (开箱不产生差异,仅预留;对齐 xkiro 默认)。
    #[serde(default = "default_image_max_pixels_multi")]
    pub max_pixels_multi: u32,
    /// 多图档阈值:请求内图片数达此值即用多图像素上限。
    #[serde(default = "default_image_multi_threshold")]
    pub multi_threshold: usize,
}

fn default_image_enabled() -> bool {
    true
}
fn default_image_max_long_edge() -> u32 {
    4000
}
fn default_image_max_pixels_single() -> u32 {
    4_000_000
}
fn default_image_max_pixels_multi() -> u32 {
    4_000_000
}
fn default_image_multi_threshold() -> usize {
    20
}

impl Default for ImageConfig {
    fn default() -> Self {
        Self {
            enabled: default_image_enabled(),
            max_long_edge: default_image_max_long_edge(),
            max_pixels_single: default_image_max_pixels_single(),
            max_pixels_multi: default_image_max_pixels_multi(),
            multi_threshold: default_image_multi_threshold(),
        }
    }
}

/// 缓存计费参数的出厂默认值。`CacheConfig::default()` 与 gw-kiro 的计费参数、
/// 以及非法热调值(NaN/非正倍率)的回退都读这一组,避免各处默认值各说各话。
pub const DEFAULT_CACHE_READ_MULTIPLIER: f64 = 1.0;
pub const DEFAULT_CACHE_CAP_RATIO: f64 = 0.9;
pub const DEFAULT_CACHE_FLOOR_RATIO: f64 = 0.1;

fn default_cache_enabled() -> bool {
    true
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: default_cache_enabled(),
            read_multiplier: DEFAULT_CACHE_READ_MULTIPLIER,
            cap_ratio: DEFAULT_CACHE_CAP_RATIO,
            floor_ratio: DEFAULT_CACHE_FLOOR_RATIO,
            sim_ttl_secs: default_sim_ttl_secs(),
            max_sessions: default_max_sessions(),
            strategy: CacheStrategy::default(),
            credit_models: default_credit_models(),
            credit_max_output: default_credit_max_output(),
            credit_discount_only: false,
            credit_enterprise: default_credit_enterprise(),
            io_correction: false,
            floor_min_input: 0,
        }
    }
}

/// Codex(GPT)模型的 API 标准价(美元 / 百万 token),热设置 `codex_prices` 的值。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CodexPriceSpec {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
    /// 长上下文档单价。OpenAI 官方:单次请求输入超过 272K token 时**整条请求**按长上下文价计
    /// (输入/缓存 ×2、输出 ×1.5,各模型以价目表为准)。`None` = 该模型没有长上下文档,一律按上面的价。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<CodexPriceTier>,
    /// Fast / Priority 加速档价格倍率（`service_tier="priority"`/`"fast"`）。
    /// `None` 时默认 `2.0`（对齐 OpenAI Priority Processing 2x 标价）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_multiplier: Option<f64>,
    /// Flex 低价档价格倍率（`service_tier="flex"`）。
    /// `None` 时默认 `0.5`（对齐 OpenAI Flex Processing 0.5x 标价）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flex_multiplier: Option<f64>,
}

/// 校验 `codex_prices` 表中每项价格与倍率均为有限非负/正数，避免脏配置破坏成本估算。
pub fn validate_codex_prices(
    prices: &std::collections::BTreeMap<String, CodexPriceSpec>,
) -> Result<(), String> {
    let check_price = |model: &str, field: &str, v: f64| -> Result<(), String> {
        if !v.is_finite() || v < 0.0 || v > 100_000.0 {
            return Err(format!("{model}.{field} 须为 0–100000 之间的有限数"));
        }
        Ok(())
    };
    let check_mult = |model: &str, field: &str, v: f64| -> Result<(), String> {
        if !v.is_finite() || v <= 0.0 || v > 100.0 {
            return Err(format!("{model}.{field} 须为 (0, 100] 之间的有限正数"));
        }
        Ok(())
    };
    for (model, spec) in prices {
        if model.trim().is_empty() {
            return Err("codex_prices 模型名不能为空".to_owned());
        }
        check_price(model, "input", spec.input)?;
        check_price(model, "cached_input", spec.cached_input)?;
        check_price(model, "output", spec.output)?;
        if let Some(long) = &spec.long_context {
            check_price(model, "long_context.input", long.input)?;
            check_price(model, "long_context.cached_input", long.cached_input)?;
            check_price(model, "long_context.output", long.output)?;
        }
        if let Some(m) = spec.priority_multiplier {
            check_mult(model, "priority_multiplier", m)?;
        }
        if let Some(m) = spec.flex_multiplier {
            check_mult(model, "flex_multiplier", m)?;
        }
    }
    Ok(())
}

/// 一档单价(美元 / 百万 token)。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CodexPriceTier {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

// ───────────────────────── 热调设置 overlay(DB 持久) ─────────────────────────

/// DB 持久的**热调设置 overlay**:叠在 `system.yaml`([`SystemConfig`])基线之上。
///
/// 每个字段 `Option<T>`:`None` = 不覆盖(用 YAML 默认),`Some` = 覆盖。router 经
/// admin API 写库,worker 30s 轮询读库后 [`Self::apply_to`] 叠加并热应用——改参无需重启。
/// 进程拓扑(端口/每 worker 源 IP)**不在此**(留 instances.yaml,需重启)。
///
/// `default_proxy` 是唯一不进 [`SystemConfig`] 的字段:它不属于运行开关,而是出口选择,
/// 由 worker 单独取出注入 provider 的 egress resolver(账号无专属代理时的兜底出口)。
///
/// `deny_unknown_fields`:PUT 进来的设置若拼错 key(如 `max_failure`)直接拒绝,
/// 而非静默落库一个永不生效的死 overlay(对抗审查 Skeptic#5/Architect#8/Minimalist#2)。
///
/// ⚠️ **这里曾经挂 `#[serde(deny_unknown_fields)]`,2026-07-31 移除。** 原因是它把
/// 「拼错 key 要拒绝」(写侧诉求)和「不认识的 key 要容忍」(读侧诉求)绑成了同一个开关,
/// 而 worker 的 30s 轮询是 `from_str(..).ok().unwrap_or_default()` —— **一个不认识的 key
/// 就让整份 overlay 归零**,静默回落 YAML 基线(`rate_limit_cooldown_secs=300`/`pace=0`),
/// 企业号几秒内被 300s 冷却全部打下线 → 全量 503,而面板读 router 的 effective 照常显示热值。
///
/// 实际后果(实测):`caio-worker-dario` 跑 4 天前的镜像、与主栈共享同一个 SQLite,
/// 自从 DB 里写入 `rate_limit_pace_ms` 起就一直在用空 overlay 跑,**日志里一条告警都没有**。
///
/// 现在改成:**读侧宽容**(未知 key 落进 [`Self::unknown`],其余字段照常生效),
/// **写侧仍然严格**(`admin/settings.rs` 的 PUT 检查 `unknown` 非空即 400,拼错保护不变)。
/// 于是同一个类型能同时满足两侧,且**不需要维护一份会漂移的 KNOWN_KEYS 常量**。
///
/// ⚠️ 本修复保护不了「回滚到 2026-07-31 之前的镜像」—— 那些镜像仍带 `deny_unknown_fields`。
/// 该版本铺满生产后即为**回滚地板**,地板铺满前不许给本结构体新增任何字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_proxy: Option<String>,
    /// 出口代理池(美国多 IP):导入/新建账号时随机分配(池内逐轮洗牌),不做负载均衡,
    /// 选中的 URL 写进 `account.extra.proxy`(粘性,每账号固定一个出口 IP)。
    /// 与 `default_proxy` 一样**不进** [`SystemConfig`]:它不是运行开关,而是 admin
    /// 导入/新建/rebalance handler 直接读的分配源。空/None = 不自动分配。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_pool: Option<Vec<String>>,
    /// Codex 模型每百万 token 的 input/cached_input/output 美元价格；空表表示成本记 0。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_prices: Option<std::collections::BTreeMap<String, CodexPriceSpec>>,
    // —— cache ——
    #[serde(default)]
    pub cache_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_cap_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_floor_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_sim_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_max_sessions: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_strategy: Option<CacheStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_credit_models: Option<std::collections::BTreeMap<String, CreditModelSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_credit_max_output: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_credit_discount_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_credit_enterprise: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_io_correction: Option<bool>,
    /// 见 [`CacheConfig::floor_min_input`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_floor_min_input: Option<u32>,
    // —— scheduler ——
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_cooldown_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended_cooldown_secs: Option<u64>,
    /// 封禁冷却退避上限(秒)。详见 [`SchedulerConfig::suspended_backoff_cap_secs`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended_backoff_cap_secs: Option<u64>,
    /// 连续 suspend 复活失败自动退役阈值(0 = 不退役)。
    /// 详见 [`SchedulerConfig::suspend_retire_strikes`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_retire_strikes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_response_cooldown_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_response_window_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_response_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_failures: Option<u32>,
    /// 单请求换号重试硬上限(默认 2;反雪崩,见 [`SchedulerConfig::max_switch_attempts`])。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_switch_attempts: Option<u32>,
    /// 排队等冷却的最长等待毫秒(None = 用 yaml 基线;0 = 关闭)。详见
    /// [`SchedulerConfig::queue_wait_ms`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_wait_ms: Option<u64>,
    /// 限流节流间隔(毫秒;None = 用 yaml 基线,0 = 关)。详见 [`SchedulerConfig::rate_limit_pace_ms`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_pace_ms: Option<u64>,
    /// 节流熔断阈值。详见 [`SchedulerConfig::rate_limit_pace_max_strikes`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_pace_max_strikes: Option<u32>,
    /// 降层前为高优先层等待的最长毫秒(None = 用 yaml 基线;0 = 关闭)。
    /// 详见 [`SchedulerConfig::tier_hold_ms`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_hold_ms: Option<u64>,
    /// 请求级等待窗口(毫秒)。详见 [`SchedulerConfig::tier_hold_window_ms`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_hold_window_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_ttl_secs: Option<u64>,
    /// 会话亲和粘性预算(毫秒;None = 用 yaml 基线;0 = 关闭)。
    /// 详见 [`SchedulerConfig::affinity_hold_ms`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_hold_ms: Option<u64>,
    /// 已钉扎会话是否允许跨层向上迁移(None = 用 yaml 基线默认 true)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_migrate_up: Option<bool>,
    /// codex 过载避让窗口热调(秒;None = 用 yaml 基线默认 300;0 = 关闭)。
    /// 详见 [`SchedulerConfig::codex_overload_steer_secs`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_overload_steer_secs: Option<u64>,
    /// 号+模型「不可用」标记时长(秒)。详见 [`SchedulerConfig::model_unavailable_ttl_secs`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_unavailable_ttl_secs: Option<u64>,
    /// worker 后台配额轮询热开关(None = 用 yaml 基线默认 true)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_poll_enabled: Option<bool>,
    // —— 低优先新号暖机(详见 SchedulerConfig 同名字段;None = 用 yaml 基线)——
    /// 暖机总开关(默认 true)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_enabled: Option<bool>,
    /// 适应期时长(小时,默认 2)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_phase1_hours: Option<u64>,
    /// 适应期 RPM 上限(默认 2)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_phase1_rpm: Option<u32>,
    /// 爬坡期截止(小时,默认 24;号龄 ≥ 此值即毕业)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_phase2_hours: Option<u64>,
    /// 爬坡期 RPM 上限(默认 6)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_phase2_rpm: Option<u32>,
    /// RPM 闸等待预算(毫秒,默认 10000)。详见 [`SchedulerConfig::rpm_wait_ms`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm_wait_ms: Option<u64>,
    /// 按分组的新号暖机策略(整图替换;None = 用 yaml 基线)。
    /// 详见 [`SchedulerConfig::warmup_group_policies`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_group_policies:
        Option<std::collections::BTreeMap<String, GroupWarmupPolicy>>,
    /// 选号算法(None = 用基线默认 `cost_index`)。未知取值解析为 `Unknown` 并被 `apply_to` 跳过。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler_algorithm: Option<SchedulerAlgorithm>,
    /// 以下 9 项为最优控制调度器参数,语义见 [`SchedulerConfig`] 同名字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_kappa: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_eta: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_start_spacing_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_pace_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_pace_max_strikes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_pace_personal: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_max_wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_enterprise_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_index_cache_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_max_active_threads: Option<u32>,
    // —— image ——
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_max_long_edge: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_max_pixels_single: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_max_pixels_multi: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_multi_threshold: Option<usize>,
    // —— experimental ——
    /// 工具放 history[0] 前缀实验(默认关;⚠️ 部分客户端工具调用会失效)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_in_prefix: Option<bool>,
    /// cache_control→cachePoint 实验(实测 no-op,dormant)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_point: Option<bool>,
    /// 稳定 agentContinuationId+vibe 实验(真实缓存命中 A/B,默认关)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_continuation: Option<bool>,
    /// thinking 块是否附 signature(默认开;多上游反代关掉以免 Kiro 合成签名漂到真 Anthropic/Bedrock
    /// 通道被拒)。None = 用基线默认(开)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<bool>,
    /// 主推理上游端点:false=`runtime.kiro.dev`(默认/现状),true=`q.amazonaws.com`(kiro.rs 端点,
    /// 做服务端 prompt 缓存、真实命中 82-92% 省积分)。None=用基线默认。见 [`ExperimentalConfig::q_endpoint`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q_endpoint: Option<bool>,
    // —— thinking ——
    /// 客户端未指定 effort 时的默认思考档位。None = 用基线默认([`DEFAULT_THINKING_EFFORT`])。
    /// 类型是枚举,所以 `PUT /settings` 那步 `from_value::<SystemSettings>` 就会拒掉非法档位。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking_effort: Option<ThinkingEffort>,
    /// 历史 assistant thinking 保留轮数(0=全丢/默认;N>0=最近 N 个合并单元;负=全保留)。
    /// None = 用基线默认。语义与缓存影响详见 [`ThinkingConfig::history_thinking_turns`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_thinking_turns: Option<i64>,
    /// 热追加/覆盖的 cursor 模型目录(整表替换;None = 用 yaml 基线)。
    /// 详见 [`SystemConfig::cursor_extra_models`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_extra_models: Option<Vec<ExtraModelSpec>>,
    /// 热追加的 Kiro 模型(整表替换;None = 用 yaml 基线)。详见 [`SystemConfig::kiro_extra_models`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_extra_models: Option<Vec<KiroExtraModelSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_disable_opus_5_5: Option<bool>,
    /// cursor 内建工具护栏的策略句(None = 用 yaml 基线;空串 = 回 gw-cursor 内置默认)。
    /// 详见 [`SystemConfig::cursor_tool_guard`]。**只影响 cursor 家族。**
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_tool_guard: Option<String>,
    /// dario 线翻译成 Claude Code 报文的开关(详见 [`SystemConfig::dario_cc_translate`])。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dario_cc_translate: Option<String>,
    /// 报文环境标准化:开启的线路(详见 [`SystemConfig::env_normalize`])。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_normalize_providers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_normalize_timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_normalize_locale: Option<String>,
    /// 自动模式安全分类器:`off`(默认) / `haiku`(改写成便宜模型) / `allow`(本地直接放行)。
    /// 详见 [`crate::config::automode`]。**`allow` 等于关掉 CC 这层安全闸,是产品决策不是性能开关。**
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_mode_classifier: Option<String>,
    /// `haiku` 模式改写成哪个模型(None = 用基线默认 `claude-haiku-4-5`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_mode_classifier_model: Option<String>,
    /// 批量任务拦截:`off` / `observe`(只记录) / `enforce`(拒绝)。详见 [`crate::config::batch_guard`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_window_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_block_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_prefix_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_block_prefixes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_allow_prefixes: Option<Vec<String>>,
    /// 按终端用户的单轮量 / 新会话速率规则与暂停时长(请求带 `x-gw-end-user` 才生效)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_volume_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_volume_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_session_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_session_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_user_block_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_screen_probe_max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_screen_oversize_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_guard_screen_repeat_min: Option<u32>,
    /// 拒答记忆:`off` / `observe`(只记录) / `enforce`(钉号 + 本地拒答)。详见 [`crate::config::refusal_guard`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_ttl_secs: Option<u64>,
    /// 拒答暂停(按终端用户):`off` / `observe` / `enforce`(默认 enforce)、阈值、计数窗口、暂停时长。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_storm_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_storm_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_storm_window_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_pause_secs: Option<u64>,
    /// 会话级拒答拦截(不看模型):`off` / `observe` / `enforce`(默认 enforce)、阈值、拦截时长。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_conv_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_conv_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_conv_ttl_secs: Option<u64>,
    /// 号级拒答冷却(见 [`crate::config::refusal_guard::RefusalGuardConfig::account_mode`])。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_account_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_account_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_account_window_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_account_cooldown_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_evidence_retention_hours: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_guard_evidence_max_mb: Option<u64>,
    /// 号池熔断:`off` / `observe`(只记录) / `enforce`(暂停接单)。详见 [`crate::config::pool_breaker`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_breaker_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_breaker_window_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_breaker_threshold: Option<u32>,
    /// 工具回路中间轮提醒正文(None = 用 yaml 基线;空串 = 回 gw-cursor 内置默认)。
    /// 详见 [`SystemConfig::cursor_tool_loop_nudge`]。**只影响 cursor 家族。**
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_tool_loop_nudge: Option<String>,
    /// 挂流续跑开关(None = 用 yaml 基线,基线默认关)。详见 [`SystemConfig::cursor_hold_tool_streams`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_hold_tool_streams: Option<bool>,
    /// 自造会话状态开关(None = 用 yaml 基线,基线默认关)。详见 [`SystemConfig::cursor_blob_history`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_blob_history: Option<bool>,
    /// cursor 思考系数(整表替换;None = 用 yaml 基线,基线空 = 内置默认)。
    /// 详见 [`SystemConfig::cursor_thinking_mult`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_thinking_mult: Option<Vec<ThinkingMultRule>>,
    /// cursor 模拟缓存命中下限(None = 用 yaml 基线,基线没有 = 内置默认 0)。
    /// 详见 [`SystemConfig::cursor_cache_floor_ratio`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_cache_floor_ratio: Option<f64>,
    /// cursor 报给客户端的上下文放大倍数(None = 用 yaml 基线,基线没有 = 内置默认 1)。
    /// 详见 [`SystemConfig::cursor_context_report_mult`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_context_report_mult: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_extra_models: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_web_search: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_hold_tool_streams: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_tool_guard: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_tool_loop_nudge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_prompt_rewrites: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kilo_prompt_rewrites: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kilo_max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_third_party_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_third_party_priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_system_suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_system_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_client_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_analytics_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_allow_fast_tier: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_default_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_client_mode_policy: Option<CodexClientModePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_max_active_threads: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_max_ws_per_account: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_start_spacing_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_default_max_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_default_affinity_hold_ms: Option<u64>,
    // —— google_plan (Phase 3 拟人化调度与节律参数,详见 GooglePlanSchedulerConfig) ——
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_affinity_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_affinity_hold_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_start_spacing_min_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_start_spacing_max_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_warmup_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_tenant_subset_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_replay_backoff_min_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_replay_backoff_max_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_hourly_request_cap: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_daily_request_cap: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_quiet_hours_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_quiet_hours_start: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_quiet_hours_end: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_quiet_hours_rpm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_plan_agy_lazy_quota_probe: Option<bool>,
    /// 兜住本版本**不认识**的 overlay key(新镜像写、旧镜像读的滚动升级窗口)。
    ///
    /// 存在的唯一理由是让「一个陌生 key」不再作废整份 overlay。它有两个消费者:
    /// - 读侧(worker 轮询/启动):非空即告警并列出 key 名,其余字段照常生效;
    /// - 写侧(`PUT /admin/api/settings`):非空即 **400**,取代原先 `deny_unknown_fields`
    ///   提供的拼错保护 —— 因为这个 map 装的就是「所有没被任何字段认领的 key」。
    ///
    /// `skip_serializing_if` 保证 [`Self::from_effective`] 造出来的全量视图不会凭空
    /// 多出一个空对象(admin 的 GET 直接回显它)。
    #[serde(flatten, default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub unknown: std::collections::BTreeMap<String, serde_json::Value>,
}

impl SystemSettings {
    /// 本版本不认识的 overlay key 名(排序、去重后)。空 = 完全认识。
    pub fn unknown_keys(&self) -> Vec<&str> {
        self.unknown.keys().map(String::as_str).collect()
    }
}

impl SystemSettings {
    /// 把非 None 字段叠加到 `base`(原地)。`default_proxy` 不属 SystemConfig,不在此处理。
    pub fn apply_to(&self, base: &mut SystemConfig) {
        if let Some(v) = self.cache_enabled { base.cache.enabled = v; }
        if let Some(v) = self.cache_read_multiplier { base.cache.read_multiplier = v; }
        if let Some(v) = self.cache_cap_ratio { base.cache.cap_ratio = v; }
        if let Some(v) = self.cache_floor_ratio { base.cache.floor_ratio = v; }
        if let Some(v) = self.cache_sim_ttl_secs { base.cache.sim_ttl_secs = v; }
        if let Some(v) = self.cache_max_sessions { base.cache.max_sessions = v; }
        // 未知策略取值(更新镜像写入、本镜像不认识)跳过,保留基线。
        if let Some(v) = self.cache_strategy {
            if v != CacheStrategy::Unknown {
                base.cache.strategy = v;
            }
        }
        if let Some(v) = &self.cache_credit_models { base.cache.credit_models = v.clone(); }
        if let Some(v) = self.cache_credit_max_output { base.cache.credit_max_output = v; }
        if let Some(v) = self.cache_credit_discount_only { base.cache.credit_discount_only = v; }
        if let Some(v) = self.cache_credit_enterprise { base.cache.credit_enterprise = v; }
        if let Some(v) = self.cache_io_correction { base.cache.io_correction = v; }
        if let Some(v) = self.cache_floor_min_input { base.cache.floor_min_input = v; }
        if let Some(v) = self.rate_limit_cooldown_secs { base.scheduler.rate_limit_cooldown_secs = v; }
        if let Some(v) = self.suspended_cooldown_secs { base.scheduler.suspended_cooldown_secs = v; }
        if let Some(v) = self.suspended_backoff_cap_secs { base.scheduler.suspended_backoff_cap_secs = v; }
        if let Some(v) = self.suspend_retire_strikes { base.scheduler.suspend_retire_strikes = v; }
        if let Some(v) = self.empty_response_cooldown_secs { base.scheduler.empty_response_cooldown_secs = v; }
        if let Some(v) = self.empty_response_window_secs { base.scheduler.empty_response_window_secs = v; }
        if let Some(v) = self.empty_response_threshold { base.scheduler.empty_response_threshold = v; }
        if let Some(v) = self.max_failures { base.scheduler.max_failures = v; }
        if let Some(v) = self.max_switch_attempts { base.scheduler.max_switch_attempts = v; }
        if let Some(v) = self.queue_wait_ms { base.scheduler.queue_wait_ms = v; }
        if let Some(v) = self.rate_limit_pace_ms { base.scheduler.rate_limit_pace_ms = v; }
        if let Some(v) = self.rate_limit_pace_max_strikes { base.scheduler.rate_limit_pace_max_strikes = v; }
        if let Some(v) = self.tier_hold_ms { base.scheduler.tier_hold_ms = v; }
        if let Some(v) = self.tier_hold_window_ms { base.scheduler.tier_hold_window_ms = v; }
        if let Some(v) = self.affinity_ttl_secs { base.scheduler.affinity_ttl_secs = v; }
        if let Some(v) = self.affinity_hold_ms { base.scheduler.affinity_hold_ms = v; }
        if let Some(v) = self.affinity_migrate_up { base.scheduler.affinity_migrate_up = v; }
        if let Some(v) = self.codex_overload_steer_secs { base.scheduler.codex_overload_steer_secs = v; }
        if let Some(v) = self.codex_max_active_threads { base.scheduler.codex_max_active_threads = v; }
        if let Some(v) = self.codex_max_ws_per_account { base.scheduler.codex_max_ws_per_account = v.max(1); }
        if let Some(v) = self.codex_start_spacing_ms { base.scheduler.codex_start_spacing_ms = v; }
        if let Some(v) = self.codex_default_max_concurrency { base.scheduler.codex_default_max_concurrency = v; }
        if let Some(v) = self.codex_default_affinity_hold_ms { base.scheduler.codex_default_affinity_hold_ms = v; }
        if let Some(v) = self.model_unavailable_ttl_secs { base.scheduler.model_unavailable_ttl_secs = v; }
        if let Some(v) = self.quota_poll_enabled { base.scheduler.quota_poll_enabled = v; }
        if let Some(v) = self.warmup_enabled { base.scheduler.warmup_enabled = v; }
        if let Some(v) = self.warmup_phase1_hours { base.scheduler.warmup_phase1_hours = v; }
        if let Some(v) = self.warmup_phase1_rpm { base.scheduler.warmup_phase1_rpm = v; }
        if let Some(v) = self.warmup_phase2_hours { base.scheduler.warmup_phase2_hours = v; }
        if let Some(v) = self.warmup_phase2_rpm { base.scheduler.warmup_phase2_rpm = v; }
        if let Some(v) = self.rpm_wait_ms { base.scheduler.rpm_wait_ms = v; }
        if let Some(v) = &self.warmup_group_policies {
            base.scheduler.warmup_group_policies = v.clone();
        }
        // 未知算法取值(更新镜像写入、本镜像不认识)跳过,保留基线,不让它冒充成某个已知算法。
        if let Some(v) = self.scheduler_algorithm {
            if v != SchedulerAlgorithm::Unknown {
                base.scheduler.scheduler_algorithm = v;
            }
        }
        if let Some(v) = self.cost_index_kappa { base.scheduler.cost_index_kappa = v; }
        if let Some(v) = self.cost_index_eta { base.scheduler.cost_index_eta = v; }
        if let Some(v) = self.cost_index_start_spacing_ms { base.scheduler.cost_index_start_spacing_ms = v; }
        if let Some(v) = self.cost_index_pace_ms { base.scheduler.cost_index_pace_ms = v; }
        if let Some(v) = self.cost_index_pace_max_strikes { base.scheduler.cost_index_pace_max_strikes = v; }
        if let Some(v) = self.cost_index_pace_personal { base.scheduler.cost_index_pace_personal = v; }
        if let Some(v) = self.cost_index_max_wait_ms { base.scheduler.cost_index_max_wait_ms = v; }
        if let Some(v) = self.cost_index_enterprise_price { base.scheduler.cost_index_enterprise_price = v; }
        if let Some(v) = self.cost_index_cache_ttl_secs { base.scheduler.cost_index_cache_ttl_secs = v; }
        if let Some(v) = self.agy_max_active_threads { base.scheduler.agy_max_active_threads = v; }
        if let Some(v) = self.image_enabled { base.image.enabled = v; }
        if let Some(v) = self.image_max_long_edge { base.image.max_long_edge = v; }
        if let Some(v) = self.image_max_pixels_single { base.image.max_pixels_single = v; }
        if let Some(v) = self.image_max_pixels_multi { base.image.max_pixels_multi = v; }
        if let Some(v) = self.image_multi_threshold { base.image.multi_threshold = v; }
        if let Some(v) = self.tools_in_prefix { base.experimental.tools_in_prefix = v; }
        if let Some(v) = self.cache_point { base.experimental.cache_point = v; }
        if let Some(v) = self.agent_continuation { base.experimental.agent_continuation = v; }
        if let Some(v) = self.thinking_signature { base.experimental.thinking_signature = v; }
        if let Some(v) = self.q_endpoint { base.experimental.q_endpoint = v; }
        if let Some(v) = self.default_thinking_effort { base.thinking.default_effort = v; }
        if let Some(v) = self.history_thinking_turns { base.thinking.history_thinking_turns = v; }
        if let Some(v) = &self.cursor_extra_models {
            base.cursor_extra_models = v.clone();
        }
        if let Some(v) = &self.kiro_extra_models {
            base.kiro_extra_models = v.clone();
        }
        if let Some(disabled) = self.kiro_disable_opus_5_5 {
            base.kiro_disable_opus_5_5 = disabled;
        }
        if let Some(v) = &self.env_normalize_providers {
            base.env_normalize.providers = v.clone();
        }
        if let Some(v) = &self.env_normalize_timezone {
            base.env_normalize.timezone = v.clone();
        }
        if let Some(v) = &self.env_normalize_locale {
            base.env_normalize.locale = v.clone();
        }
        if let Some(v) = &self.cursor_tool_guard {
            base.cursor_tool_guard = v.clone();
        }
        if let Some(v) = &self.dario_cc_translate {
            base.dario_cc_translate = v.clone();
        }
        if let Some(v) = &self.cursor_tool_loop_nudge {
            base.cursor_tool_loop_nudge = v.clone();
        }
        // 非法 mode 字符串忽略(写侧已拒;读侧宽容,保住 yaml 基线不被一个错字弄成 off)。
        if let Some(v) = &self.auto_mode_classifier {
            if let Ok(m) = crate::config::automode::parse_mode(v) {
                base.auto_mode_classifier.mode = m;
            }
        }
        if let Some(v) = &self.auto_mode_classifier_model {
            if !v.trim().is_empty() {
                base.auto_mode_classifier.model = v.trim().to_string();
            }
        }
        // 批量任务拦截:非法 mode 忽略(写侧已拒);数值/名单原样叠上去,整份合法性由
        // worker 侧 `batch_guard::set_config` 把关(非法则沿用上一份并报到面板)。
        if let Some(v) = &self.batch_guard_mode {
            if let Ok(m) = crate::config::batch_guard::parse_mode(v) {
                base.batch_guard.mode = m;
            }
        }
        if let Some(v) = self.batch_guard_window_secs { base.batch_guard.window_secs = v; }
        if let Some(v) = self.batch_guard_threshold { base.batch_guard.threshold = v; }
        if let Some(v) = self.batch_guard_block_secs { base.batch_guard.block_secs = v; }
        if let Some(v) = self.batch_guard_prefix_chars { base.batch_guard.prefix_chars = v; }
        if let Some(v) = &self.batch_guard_block_prefixes { base.batch_guard.block_prefixes = v.clone(); }
        if let Some(v) = &self.batch_guard_allow_prefixes { base.batch_guard.allow_prefixes = v.clone(); }
        if let Some(m) = self.batch_guard_volume_mode.as_deref().and_then(|v| crate::config::batch_guard::parse_mode(v).ok()) {
            base.batch_guard.volume_mode = m;
        }
        if let Some(v) = self.batch_guard_volume_threshold { base.batch_guard.volume_threshold = v; }
        if let Some(m) = self.batch_guard_session_mode.as_deref().and_then(|v| crate::config::batch_guard::parse_mode(v).ok()) {
            base.batch_guard.session_mode = m;
        }
        if let Some(v) = self.batch_guard_session_threshold { base.batch_guard.session_threshold = v; }
        if let Some(v) = self.batch_guard_user_block_secs { base.batch_guard.user_block_secs = v; }
        if let Some(v) = self.batch_guard_screen_probe_max_tokens { base.batch_guard.screen_probe_max_tokens = v; }
        if let Some(v) = self.batch_guard_screen_oversize_tokens { base.batch_guard.screen_oversize_tokens = v; }
        if let Some(v) = self.batch_guard_screen_repeat_min { base.batch_guard.screen_repeat_min = v; }
        // 拒答记忆:同批量拦截的口径(非法 mode 忽略,数值由 worker 侧 set_config 把关)。
        if let Some(v) = &self.refusal_guard_mode {
            if let Ok(m) = crate::config::batch_guard::parse_mode(v) {
                base.refusal_guard.mode = m;
            }
        }
        if let Some(v) = self.refusal_guard_retries { base.refusal_guard.retries = v; }
        if let Some(v) = self.refusal_guard_ttl_secs { base.refusal_guard.ttl_secs = v; }
        if let Some(m) = self.refusal_guard_storm_mode.as_deref().and_then(|v| crate::config::batch_guard::parse_mode(v).ok()) {
            base.refusal_guard.storm_mode = m;
        }
        if let Some(v) = self.refusal_guard_storm_threshold { base.refusal_guard.storm_threshold = v; }
        if let Some(v) = self.refusal_guard_storm_window_secs { base.refusal_guard.storm_window_secs = v; }
        if let Some(v) = self.refusal_guard_pause_secs { base.refusal_guard.pause_secs = v; }
        if let Some(m) = self.refusal_guard_conv_mode.as_deref().and_then(|v| crate::config::batch_guard::parse_mode(v).ok()) {
            base.refusal_guard.conv_mode = m;
        }
        if let Some(v) = self.refusal_guard_conv_threshold { base.refusal_guard.conv_threshold = v; }
        if let Some(v) = self.refusal_guard_conv_ttl_secs { base.refusal_guard.conv_ttl_secs = v; }
        if let Some(m) = self.refusal_guard_account_mode.as_deref().and_then(|v| crate::config::batch_guard::parse_mode(v).ok()) {
            base.refusal_guard.account_mode = m;
        }
        if let Some(v) = self.refusal_guard_account_threshold { base.refusal_guard.account_threshold = v; }
        if let Some(v) = self.refusal_guard_account_window_secs { base.refusal_guard.account_window_secs = v; }
        if let Some(v) = self.refusal_guard_account_cooldown_secs { base.refusal_guard.account_cooldown_secs = v; }
        if let Some(v) = self.refusal_guard_evidence_retention_hours { base.refusal_guard.evidence_retention_hours = v; }
        if let Some(v) = self.refusal_guard_evidence_max_mb { base.refusal_guard.evidence_max_mb = v; }
        // 号池熔断:同批量拦截的口径(非法 mode 忽略,数值由 worker 侧 set_config 把关)。
        if let Some(v) = &self.pool_breaker_mode {
            if let Ok(m) = crate::config::batch_guard::parse_mode(v) {
                base.pool_breaker.mode = m;
            }
        }
        if let Some(v) = self.pool_breaker_window_secs { base.pool_breaker.window_secs = v; }
        if let Some(v) = self.pool_breaker_threshold { base.pool_breaker.threshold = v; }
        if let Some(v) = self.cursor_hold_tool_streams {
            base.cursor_hold_tool_streams = v;
        }
        if let Some(v) = &self.cursor_thinking_mult {
            base.cursor_thinking_mult = v.clone();
        }
        if let Some(v) = self.cursor_cache_floor_ratio {
            base.cursor_cache_floor_ratio = Some(v);
        }
        if let Some(v) = self.cursor_context_report_mult {
            base.cursor_context_report_mult = Some(v);
        }
        if let Some(v) = self.cursor_blob_history {
            base.cursor_blob_history = v;
        }
        if let Some(v) = &self.agy_binary_path {
            base.agy_binary_path = v.clone();
        }
        if let Some(v) = &self.agy_extra_models {
            base.agy_extra_models = v.clone();
        }
        if let Some(v) = self.agy_web_search {
            base.agy_web_search = Some(v);
        }
        if let Some(v) = self.agy_hold_tool_streams {
            base.agy_hold_tool_streams = Some(v);
        }
        if let Some(v) = &self.agy_tool_guard {
            base.agy_tool_guard = v.clone();
        }
        if let Some(v) = &self.agy_tool_loop_nudge {
            base.agy_tool_loop_nudge = v.clone();
        }
        if let Some(v) = &self.agy_prompt_rewrites {
            base.agy_prompt_rewrites = v.clone();
        }
        if let Some(v) = &self.kilo_prompt_rewrites {
            base.kilo_prompt_rewrites = v.clone();
        }
        if let Some(v) = self.kilo_max_output_tokens {
            if (1..=KILO_MAX_OUTPUT_TOKENS_MAX).contains(&v) {
                base.kilo_max_output_tokens = Some(v);
            }
        }
        if let Some(v) = self.agy_third_party_enabled {
            base.agy_third_party_enabled = v;
        }
        if let Some(v) = &self.agy_third_party_priority {
            if let Ok(p) = crate::account::GlobalThirdPartyPriority::parse(v) {
                base.agy_third_party_priority = p.as_str().to_string();
            }
        }
        if let Some(v) = &self.kiro_system_suffix {
            base.kiro_system_suffix = v.clone();
        }
        // 只认合法值(写侧已校验;这里再挡一道,库里被手改成别的值时保留基线,不当成某一种)。
        if let Some(v) = &self.client_system_policy {
            if let Ok(p) = crate::clients::ClientSystemPolicy::parse(v) {
                base.client_system_policy = p.as_str().to_string();
            }
        }
        // 同上:只认合法值,库里被手改成别的值时保留基线。
        if let Some(v) = &self.unknown_client_policy {
            if let Ok(p) = crate::clients::UnknownClientPolicy::parse(v) {
                base.unknown_client_policy = p.as_str().to_string();
            }
        }
        if let Some(v) = self.codex_analytics_enabled {
            base.codex_analytics_enabled = v;
        }
        if let Some(v) = self.codex_allow_fast_tier {
            base.codex_allow_fast_tier = v;
        }
        if let Some(v) = &self.codex_default_reasoning_effort {
            base.codex_default_reasoning_effort = v.clone();
        }
        if let Some(v) = self.codex_client_mode_policy {
            if v != CodexClientModePolicy::Unknown {
                base.codex_client_mode_policy = v;
            }
        }
        if let Some(v) = self.google_plan_affinity_ttl_secs { base.google_plan.affinity_ttl_secs = v; }
        if let Some(v) = self.google_plan_affinity_hold_ms { base.google_plan.affinity_hold_ms = v; }
        if let Some(v) = self.google_plan_start_spacing_min_ms { base.google_plan.start_spacing_min_ms = v; }
        if let Some(v) = self.google_plan_start_spacing_max_ms { base.google_plan.start_spacing_max_ms = v; }
        if let Some(v) = self.google_plan_warmup_enabled { base.google_plan.warmup_enabled = v; }
        if let Some(v) = self.google_plan_tenant_subset_size { base.google_plan.tenant_subset_size = v; }
        if let Some(v) = self.google_plan_replay_backoff_min_ms { base.google_plan.replay_backoff_min_ms = v; }
        if let Some(v) = self.google_plan_replay_backoff_max_ms { base.google_plan.replay_backoff_max_ms = v; }
        if let Some(v) = self.google_plan_hourly_request_cap { base.google_plan.hourly_request_cap = v; }
        if let Some(v) = self.google_plan_daily_request_cap { base.google_plan.daily_request_cap = v; }
        if let Some(v) = self.google_plan_quiet_hours_enabled { base.google_plan.quiet_hours_enabled = v; }
        if let Some(v) = self.google_plan_quiet_hours_start {
            if v < 24 { base.google_plan.quiet_hours_start = v; }
        }
        if let Some(v) = self.google_plan_quiet_hours_end {
            if v < 24 { base.google_plan.quiet_hours_end = v; }
        }
        if let Some(v) = self.google_plan_quiet_hours_rpm { base.google_plan.quiet_hours_rpm = v; }
        if let Some(v) = self.google_plan_agy_lazy_quota_probe { base.google_plan.agy_lazy_quota_probe = v; }
    }

    /// 由**有效** SystemConfig + 独立的 default_proxy 反构出全量(每字段都 Some)。
    /// admin `GET /settings` 用它把"有效值"回灌给前端(前端展示当前生效值)。
    pub fn from_effective(cfg: &SystemConfig, default_proxy: Option<String>) -> Self {
        Self {
            default_proxy,
            // egress_pool 不属 SystemConfig(同 default_proxy);from_effective 不重建它,
            // 调用方(settings::effective)从 overlay 原样回灌。
            egress_pool: None,
            codex_prices: None,
            cache_enabled: Some(cfg.cache.enabled),
            cache_read_multiplier: Some(cfg.cache.read_multiplier),
            cache_cap_ratio: Some(cfg.cache.cap_ratio),
            cache_floor_ratio: Some(cfg.cache.floor_ratio),
            cache_sim_ttl_secs: Some(cfg.cache.sim_ttl_secs),
            cache_max_sessions: Some(cfg.cache.max_sessions),
            cache_strategy: Some(cfg.cache.strategy.resolved()),
            cache_credit_models: Some(cfg.cache.credit_models.clone()),
            cache_credit_max_output: Some(cfg.cache.credit_max_output),
            cache_credit_discount_only: Some(cfg.cache.credit_discount_only),
            cache_credit_enterprise: Some(cfg.cache.credit_enterprise),
            cache_io_correction: Some(cfg.cache.io_correction),
            cache_floor_min_input: Some(cfg.cache.floor_min_input),
            rate_limit_cooldown_secs: Some(cfg.scheduler.rate_limit_cooldown_secs),
            suspended_cooldown_secs: Some(cfg.scheduler.suspended_cooldown_secs),
            suspended_backoff_cap_secs: Some(cfg.scheduler.suspended_backoff_cap_secs),
            suspend_retire_strikes: Some(cfg.scheduler.suspend_retire_strikes),
            empty_response_cooldown_secs: Some(cfg.scheduler.empty_response_cooldown_secs),
            empty_response_window_secs: Some(cfg.scheduler.empty_response_window_secs),
            empty_response_threshold: Some(cfg.scheduler.empty_response_threshold),
            max_failures: Some(cfg.scheduler.max_failures),
            max_switch_attempts: Some(cfg.scheduler.max_switch_attempts),
            queue_wait_ms: Some(cfg.scheduler.queue_wait_ms),
            rate_limit_pace_ms: Some(cfg.scheduler.rate_limit_pace_ms),
            rate_limit_pace_max_strikes: Some(cfg.scheduler.rate_limit_pace_max_strikes),
            tier_hold_ms: Some(cfg.scheduler.tier_hold_ms),
            tier_hold_window_ms: Some(cfg.scheduler.tier_hold_window_ms),
            affinity_ttl_secs: Some(cfg.scheduler.affinity_ttl_secs),
            affinity_hold_ms: Some(cfg.scheduler.affinity_hold_ms),
            affinity_migrate_up: Some(cfg.scheduler.affinity_migrate_up),
            codex_overload_steer_secs: Some(cfg.scheduler.codex_overload_steer_secs),
            model_unavailable_ttl_secs: Some(cfg.scheduler.model_unavailable_ttl_secs),
            quota_poll_enabled: Some(cfg.scheduler.quota_poll_enabled),
            warmup_enabled: Some(cfg.scheduler.warmup_enabled),
            warmup_phase1_hours: Some(cfg.scheduler.warmup_phase1_hours),
            warmup_phase1_rpm: Some(cfg.scheduler.warmup_phase1_rpm),
            warmup_phase2_hours: Some(cfg.scheduler.warmup_phase2_hours),
            warmup_phase2_rpm: Some(cfg.scheduler.warmup_phase2_rpm),
            rpm_wait_ms: Some(cfg.scheduler.rpm_wait_ms),
            warmup_group_policies: Some(cfg.scheduler.warmup_group_policies.clone()),
            // 展示「配置意图」;未知取值按实际执行口径显示为旧版。某个 worker 是否真的在跑
            // 最优控制调度器(能力开关)另见 worker /health 的 `scheduler_algorithm_active`。
            scheduler_algorithm: Some(cfg.scheduler.scheduler_algorithm.resolved()),
            cost_index_kappa: Some(cfg.scheduler.cost_index_kappa),
            cost_index_eta: Some(cfg.scheduler.cost_index_eta),
            cost_index_start_spacing_ms: Some(cfg.scheduler.cost_index_start_spacing_ms),
            cost_index_pace_ms: Some(cfg.scheduler.cost_index_pace_ms),
            cost_index_pace_max_strikes: Some(cfg.scheduler.cost_index_pace_max_strikes),
            cost_index_pace_personal: Some(cfg.scheduler.cost_index_pace_personal),
            cost_index_max_wait_ms: Some(cfg.scheduler.cost_index_max_wait_ms),
            cost_index_enterprise_price: Some(cfg.scheduler.cost_index_enterprise_price),
            cost_index_cache_ttl_secs: Some(cfg.scheduler.cost_index_cache_ttl_secs),
            agy_max_active_threads: Some(cfg.scheduler.agy_max_active_threads),
            image_enabled: Some(cfg.image.enabled),
            image_max_long_edge: Some(cfg.image.max_long_edge),
            image_max_pixels_single: Some(cfg.image.max_pixels_single),
            image_max_pixels_multi: Some(cfg.image.max_pixels_multi),
            image_multi_threshold: Some(cfg.image.multi_threshold),
            tools_in_prefix: Some(cfg.experimental.tools_in_prefix),
            cache_point: Some(cfg.experimental.cache_point),
            agent_continuation: Some(cfg.experimental.agent_continuation),
            thinking_signature: Some(cfg.experimental.thinking_signature),
            q_endpoint: Some(cfg.experimental.q_endpoint),
            default_thinking_effort: Some(cfg.thinking.default_effort),
            history_thinking_turns: Some(cfg.thinking.history_thinking_turns),
            cursor_extra_models: Some(cfg.cursor_extra_models.clone()),
            kiro_extra_models: Some(cfg.kiro_extra_models.clone()),
            kiro_disable_opus_5_5: Some(cfg.kiro_disable_opus_5_5),
            cursor_tool_guard: Some(cfg.cursor_tool_guard.clone()),
            dario_cc_translate: Some(cfg.dario_cc_translate.clone()),
            env_normalize_providers: Some(cfg.env_normalize.providers.clone()),
            env_normalize_timezone: Some(cfg.env_normalize.timezone.clone()),
            env_normalize_locale: Some(cfg.env_normalize.locale.clone()),
            cursor_tool_loop_nudge: Some(cfg.cursor_tool_loop_nudge.clone()),
            auto_mode_classifier: Some(
                crate::config::automode::mode_str(cfg.auto_mode_classifier.mode).to_string(),
            ),
            auto_mode_classifier_model: Some(cfg.auto_mode_classifier.model.clone()),
            batch_guard_mode: Some(crate::config::batch_guard::mode_str(cfg.batch_guard.mode).to_string()),
            batch_guard_window_secs: Some(cfg.batch_guard.window_secs),
            batch_guard_threshold: Some(cfg.batch_guard.threshold),
            batch_guard_block_secs: Some(cfg.batch_guard.block_secs),
            batch_guard_prefix_chars: Some(cfg.batch_guard.prefix_chars),
            batch_guard_block_prefixes: Some(cfg.batch_guard.block_prefixes.clone()),
            batch_guard_allow_prefixes: Some(cfg.batch_guard.allow_prefixes.clone()),
            batch_guard_volume_mode: Some(crate::config::batch_guard::mode_str(cfg.batch_guard.volume_mode).to_string()),
            batch_guard_volume_threshold: Some(cfg.batch_guard.volume_threshold),
            batch_guard_session_mode: Some(crate::config::batch_guard::mode_str(cfg.batch_guard.session_mode).to_string()),
            batch_guard_session_threshold: Some(cfg.batch_guard.session_threshold),
            batch_guard_user_block_secs: Some(cfg.batch_guard.user_block_secs),
            batch_guard_screen_probe_max_tokens: Some(cfg.batch_guard.screen_probe_max_tokens),
            batch_guard_screen_oversize_tokens: Some(cfg.batch_guard.screen_oversize_tokens),
            batch_guard_screen_repeat_min: Some(cfg.batch_guard.screen_repeat_min),
            refusal_guard_mode: Some(crate::config::batch_guard::mode_str(cfg.refusal_guard.mode).to_string()),
            refusal_guard_retries: Some(cfg.refusal_guard.retries),
            refusal_guard_ttl_secs: Some(cfg.refusal_guard.ttl_secs),
            refusal_guard_storm_mode: Some(crate::config::batch_guard::mode_str(cfg.refusal_guard.storm_mode).to_string()),
            refusal_guard_storm_threshold: Some(cfg.refusal_guard.storm_threshold),
            refusal_guard_storm_window_secs: Some(cfg.refusal_guard.storm_window_secs),
            refusal_guard_pause_secs: Some(cfg.refusal_guard.pause_secs),
            refusal_guard_conv_mode: Some(crate::config::batch_guard::mode_str(cfg.refusal_guard.conv_mode).to_string()),
            refusal_guard_conv_threshold: Some(cfg.refusal_guard.conv_threshold),
            refusal_guard_conv_ttl_secs: Some(cfg.refusal_guard.conv_ttl_secs),
            refusal_guard_account_mode: Some(crate::config::batch_guard::mode_str(cfg.refusal_guard.account_mode).to_string()),
            refusal_guard_account_threshold: Some(cfg.refusal_guard.account_threshold),
            refusal_guard_account_window_secs: Some(cfg.refusal_guard.account_window_secs),
            refusal_guard_account_cooldown_secs: Some(cfg.refusal_guard.account_cooldown_secs),
            refusal_guard_evidence_retention_hours: Some(cfg.refusal_guard.evidence_retention_hours),
            refusal_guard_evidence_max_mb: Some(cfg.refusal_guard.evidence_max_mb),
            pool_breaker_mode: Some(crate::config::batch_guard::mode_str(cfg.pool_breaker.mode).to_string()),
            pool_breaker_window_secs: Some(cfg.pool_breaker.window_secs),
            pool_breaker_threshold: Some(cfg.pool_breaker.threshold),
            cursor_hold_tool_streams: Some(cfg.cursor_hold_tool_streams),
            cursor_blob_history: Some(cfg.cursor_blob_history),
            cursor_thinking_mult: Some(cfg.cursor_thinking_mult.clone()),
            // 总带上有效值(没配 = 内置默认):overlay 删掉这个键时 worker 能回到默认,而不是停在上次的热值。
            cursor_cache_floor_ratio: Some(
                cfg.cursor_cache_floor_ratio.unwrap_or(CURSOR_CACHE_FLOOR_RATIO_DEFAULT),
            ),
            // 同上:总带有效值,overlay 删键后 worker 回到 1 倍。
            cursor_context_report_mult: Some(
                cfg.cursor_context_report_mult.unwrap_or(CURSOR_CONTEXT_REPORT_MULT_DEFAULT),
            ),
            agy_binary_path: Some(cfg.agy_binary_path.clone()),
            agy_extra_models: Some(cfg.agy_extra_models.clone()),
            agy_web_search: Some(cfg.agy_web_search.unwrap_or(true)),
            agy_hold_tool_streams: Some(cfg.agy_hold_tool_streams.unwrap_or(true)),
            agy_tool_guard: Some(cfg.agy_tool_guard.clone()),
            agy_tool_loop_nudge: Some(cfg.agy_tool_loop_nudge.clone()),
            // 总带有效值(空串 = 内置默认):overlay 删键后 worker 回到默认规则。
            agy_prompt_rewrites: Some(cfg.agy_prompt_rewrites.clone()),
            // 总带有效值(空串 = 内置默认):overlay 删键后 worker 回到默认规则。
            kilo_prompt_rewrites: Some(cfg.kilo_prompt_rewrites.clone()),
            // 总带有效值(未设 = 内置默认 32000):overlay 删键后 worker 回到默认上限。
            kilo_max_output_tokens: Some(
                cfg.kilo_max_output_tokens
                    .unwrap_or(KILO_MAX_OUTPUT_TOKENS_DEFAULT),
            ),
            agy_third_party_enabled: Some(cfg.agy_third_party_enabled),
            agy_third_party_priority: Some(
                crate::account::GlobalThirdPartyPriority::parse(&cfg.agy_third_party_priority)
                    .map(|p| p.as_str())
                    .unwrap_or("third_party_first")
                    .to_string(),
            ),
            // 总带有效值(空串 = 内置默认):overlay 删键后 worker 回到默认文字。
            kiro_system_suffix: Some(cfg.kiro_system_suffix.clone()),
            // 总带规范写法(基线空串或写错 = 默认 drop_unknown):面板和各 worker 回显的是实际生效值。
            client_system_policy: Some(
                crate::clients::ClientSystemPolicy::parse(&cfg.client_system_policy)
                    .unwrap_or_default()
                    .as_str()
                    .to_string(),
            ),
            // 总带规范写法(基线空串或写错 = 默认 reject):面板和各 worker 回显的是实际生效值。
            unknown_client_policy: Some(
                crate::clients::UnknownClientPolicy::parse(&cfg.unknown_client_policy)
                    .unwrap_or_default()
                    .as_str()
                    .to_string(),
            ),
            codex_analytics_enabled: Some(cfg.codex_analytics_enabled),
            codex_allow_fast_tier: Some(cfg.codex_allow_fast_tier),
            codex_default_reasoning_effort: Some(
                cfg.effective_codex_default_reasoning_effort().to_owned(),
            ),
            codex_client_mode_policy: Some(cfg.codex_client_mode_policy.resolved()),
            codex_max_active_threads: Some(cfg.scheduler.codex_max_active_threads),
            codex_max_ws_per_account: Some(cfg.scheduler.codex_max_ws_per_account.max(1)),
            codex_start_spacing_ms: Some(cfg.scheduler.codex_start_spacing_ms),
            codex_default_max_concurrency: Some(cfg.scheduler.codex_default_max_concurrency),
            codex_default_affinity_hold_ms: Some(cfg.scheduler.codex_default_affinity_hold_ms),
            google_plan_affinity_ttl_secs: Some(cfg.google_plan.affinity_ttl_secs),
            google_plan_affinity_hold_ms: Some(cfg.google_plan.affinity_hold_ms),
            google_plan_start_spacing_min_ms: Some(cfg.google_plan.start_spacing_min_ms),
            google_plan_start_spacing_max_ms: Some(cfg.google_plan.start_spacing_max_ms),
            google_plan_warmup_enabled: Some(cfg.google_plan.warmup_enabled),
            google_plan_tenant_subset_size: Some(cfg.google_plan.tenant_subset_size),
            google_plan_replay_backoff_min_ms: Some(cfg.google_plan.replay_backoff_min_ms),
            google_plan_replay_backoff_max_ms: Some(cfg.google_plan.replay_backoff_max_ms),
            google_plan_hourly_request_cap: Some(cfg.google_plan.hourly_request_cap),
            google_plan_daily_request_cap: Some(cfg.google_plan.daily_request_cap),
            google_plan_quiet_hours_enabled: Some(cfg.google_plan.quiet_hours_enabled),
            google_plan_quiet_hours_start: Some(cfg.google_plan.quiet_hours_start),
            google_plan_quiet_hours_end: Some(cfg.google_plan.quiet_hours_end),
            google_plan_quiet_hours_rpm: Some(cfg.google_plan.quiet_hours_rpm),
            google_plan_agy_lazy_quota_probe: Some(cfg.google_plan.agy_lazy_quota_probe),
            // 全量视图由本进程的有效配置构造,按定义不含未知 key。
            unknown: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 复刻 2026-07-31 的生产事故形状:新镜像往 DB 写了一个 key,旧镜像读到它。
    ///
    /// 事故时 `SystemSettings` 带 `deny_unknown_fields`,worker 又是
    /// `from_str(..).ok().unwrap_or_default()` —— 于是整份 overlay 归零、
    /// `rate_limit_cooldown_secs` 从热值 2 退回 YAML 基线 300,企业号被全部冷却下线。
    /// 实测受害者:`caio-worker-dario`(4 天前的镜像,与主栈共享同一 SQLite),静默跑了几天。
    #[test]
    fn unknown_overlay_key_must_not_void_the_known_ones() {
        let json = r#"{
            "rate_limit_cooldown_secs": 2,
            "queue_wait_ms": 15000,
            "rate_limit_pace_ms": 250,
            "a_knob_from_a_newer_build": 42
        }"#;
        let s: SystemSettings =
            serde_json::from_str(json).expect("未知字段不该让整份 overlay 解析失败");
        assert_eq!(s.unknown_keys(), vec!["a_knob_from_a_newer_build"]);

        let mut base = SystemConfig::default();
        assert_eq!(
            base.scheduler.rate_limit_cooldown_secs,
            default_rate_limit_cooldown_secs(),
            "前提:YAML 基线的冷却远大于热值,所以 overlay 一旦作废就是事故"
        );
        s.apply_to(&mut base);
        assert_eq!(base.scheduler.rate_limit_cooldown_secs, 2, "已知字段必须照常生效");
        assert_eq!(base.scheduler.queue_wait_ms, 15000);
        assert_eq!(base.scheduler.rate_limit_pace_ms, 250);
    }

    /// 未知字段要**原样保留并回显**:admin 的 GET 不能把它们吃掉,
    /// 否则运维在面板上看不出「库里还有本进程不认识的东西」。
    #[test]
    fn unknown_overlay_keys_round_trip() {
        let s: SystemSettings =
            serde_json::from_str(r#"{"max_failures":7,"future_knob":"x"}"#).unwrap();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v.get("future_knob").and_then(|x| x.as_str()), Some("x"));
        assert!(
            v.get("unknown").is_none(),
            "flatten 的兜底 map 不该以 `unknown` 这个名字出现在线缆上"
        );
    }

    /// 全量视图由本进程有效配置构造,按定义不含未知 key —— 不能凭空多出字段。
    #[test]
    fn from_effective_carries_no_unknown_keys() {
        let full = SystemSettings::from_effective(&SystemConfig::default(), None);
        assert!(full.unknown.is_empty());
        let v = serde_json::to_value(&full).unwrap();
        assert!(v.get("unknown").is_none());
    }

    #[test]
    fn dario_config_partial_only_sidecar_url_api_key_defaults_empty() {
        // 只提供 sidecar_url，省略 api_key → api_key 回落空串。
        let yaml = "dario:\n  sidecar_url: \"http://127.0.0.1:39100\"\n";
        let cfg: SystemConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.dario.sidecar_url, "http://127.0.0.1:39100");
        assert_eq!(cfg.dario.api_key, "");
    }

    #[test]
    fn dario_config_unknown_field_is_rejected() {
        // deny_unknown_fields：未知子字段应返回 Err，而非静默忽略。
        let yaml = "dario:\n  sidecar_url: \"http://127.0.0.1:39100\"\n  bogus_field: \"value\"\n";
        assert!(
            serde_yaml::from_str::<SystemConfig>(yaml).is_err(),
            "未知字段应被 deny_unknown_fields 拒绝"
        );
    }

    #[test]
    fn dario_config_defaults_and_parse() {
        // 缺省:两字段均为空串。
        let d = DarioSidecarConfig::default();
        assert_eq!(d.sidecar_url, "");
        assert_eq!(d.api_key, "");

        // SystemConfig 缺 dario 段 → 用默认(空串)。
        let cfg: SystemConfig = serde_yaml::from_str("upstream_timeout_secs: 600\n").unwrap();
        assert_eq!(cfg.dario.sidecar_url, "");
        assert_eq!(cfg.dario.api_key, "");

        // 解析 dario 段。
        let yaml = "dario:\n  sidecar_url: \"http://127.0.0.1:39100\"\n  api_key: \"local-key\"\n";
        let cfg2: SystemConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg2.dario.sidecar_url, "http://127.0.0.1:39100");
        assert_eq!(cfg2.dario.api_key, "local-key");
    }

    /// 自动补货 2026-12 下线,`SystemConfig` 不再有 `restock` 段。线上 system.yaml 里还留着那一段
    /// (含密钥):必须照常启动,不能因为多出来的段拒绝解析。
    #[test]
    fn leftover_restock_section_in_system_yaml_is_ignored() {
        let yaml = "restock:\n  enabled: true\n  base_url: \"https://drop.kiro.ss\"\n  api_key: \"usr-abc\"\nmax_request_body_bytes: 123\n";
        let cfg: SystemConfig = serde_yaml::from_str(yaml).expect("多出来的 restock 段要被忽略");
        assert_eq!(cfg.max_request_body_bytes, 123);
    }

    #[test]
    fn parse_instances_with_local_ip_and_proxy() {
        let yaml = r#"
router:
  listen: "0.0.0.0:8990"
workers:
  - instance: 0
    listen: "127.0.0.1:9000"
    egress: { mode: local_ip, address: "203.0.113.10" }
    account_group: "G0"
  - instance: 1
    listen: "127.0.0.1:9001"
    egress: { mode: proxy, url: "socks5://127.0.0.1:1080" }
    account_group: "G1"
"#;
        let cfg: InstancesConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.workers.len(), 2);
        match &cfg.worker(0).unwrap().egress {
            EgressConfig::LocalIp { address } => assert_eq!(address, "203.0.113.10"),
            _ => panic!("expected local_ip"),
        }
        match &cfg.worker(1).unwrap().egress {
            EgressConfig::Proxy { url, .. } => assert_eq!(url, "socks5://127.0.0.1:1080"),
            _ => panic!("expected proxy"),
        }
    }

    #[test]
    fn responses_body_limit_defaults_to_64mb_and_never_below_general() {
        let d = SystemConfig::default();
        assert_eq!(d.effective_max_responses_body_bytes(), 64 * 1024 * 1024);
        let big_general = SystemConfig { max_request_body_bytes: 100 * 1024 * 1024, ..Default::default() };
        assert_eq!(big_general.effective_max_responses_body_bytes(), 100 * 1024 * 1024, "不低于通用上限");
        let explicit = SystemConfig { max_responses_body_bytes: 80 * 1024 * 1024, ..Default::default() };
        assert_eq!(explicit.effective_max_responses_body_bytes(), 80 * 1024 * 1024);
        let parsed: SystemConfig = serde_yaml::from_str("max_request_body_bytes: 33554432").unwrap();
        assert_eq!(parsed.effective_max_responses_body_bytes(), 64 * 1024 * 1024, "老配置不写也生效");
    }

    #[test]
    fn max_request_body_bytes_effective_and_default() {
        // #[derive(Default)] 给 0 → 回落默认(32MB)。
        let d = SystemConfig::default();
        assert_eq!(d.max_request_body_bytes, 0);
        assert_eq!(
            d.effective_max_request_body_bytes(),
            DEFAULT_MAX_REQUEST_BODY_BYTES
        );
        assert_eq!(DEFAULT_MAX_REQUEST_BODY_BYTES, 16 * 1024 * 1024);

        // 显式 0 也回落默认(运维写 0 = 用默认,与 upstream_timeout_secs 同语义)。
        let mut z = SystemConfig::default();
        z.max_request_body_bytes = 0;
        assert_eq!(
            z.effective_max_request_body_bytes(),
            DEFAULT_MAX_REQUEST_BODY_BYTES
        );

        // 显式非 0 值透传,不被回落。
        let mut c = SystemConfig::default();
        c.max_request_body_bytes = 5_000_000;
        assert_eq!(c.effective_max_request_body_bytes(), 5_000_000);

        // YAML 缺该字段 → serde 默认填 32MB(不是 0),且其它字段照常解析。
        let cfg: SystemConfig = serde_yaml::from_str("upstream_timeout_secs: 600\n").unwrap();
        assert_eq!(cfg.max_request_body_bytes, DEFAULT_MAX_REQUEST_BODY_BYTES);
        assert_eq!(cfg.upstream_timeout_secs, 600);
        // 显式写入则按写入值。
        let cfg2: SystemConfig =
            serde_yaml::from_str("max_request_body_bytes: 10485760\n").unwrap();
        assert_eq!(cfg2.max_request_body_bytes, 10_485_760);
        assert_eq!(cfg2.effective_max_request_body_bytes(), 10_485_760);
    }

    #[test]
    fn parse_accounts_groups() {
        let yaml = r#"
groups:
  G0:
    provider: kiro
    accounts:
      - { account_id: k1, refresh_token: t1 }
      - { account_id: k2, refresh_token: t2 }
"#;
        let cfg: AccountsConfig = serde_yaml::from_str(yaml).unwrap();
        let g = cfg.group("G0").unwrap();
        assert_eq!(g.provider, "kiro");
        assert_eq!(g.accounts.len(), 2);
        assert_eq!(g.accounts[0].extra_str("refresh_token"), Some("t1"));
    }

    #[test]
    fn instances_validate_rejects_duplicate_group() {
        let yaml = r#"
router: { listen: "0.0.0.0:8990" }
workers:
  - { instance: 0, listen: "127.0.0.1:9000", egress: { mode: direct }, account_group: "G0" }
  - { instance: 1, listen: "127.0.0.1:9001", egress: { mode: direct }, account_group: "G0" }
"#;
        let cfg: InstancesConfig = serde_yaml::from_str(yaml).unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("G0"), "应指出重复组,实际: {err}");
    }

    #[test]
    fn instances_validate_accepts_distinct_topology() {
        let yaml = r#"
router: { listen: "0.0.0.0:8990" }
workers:
  - { instance: 0, listen: "127.0.0.1:9000", egress: { mode: direct }, account_group: "G0" }
  - { instance: 1, listen: "127.0.0.1:9001", egress: { mode: direct }, account_group: "G1" }
"#;
        let cfg: InstancesConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn system_config_defaults() {
        let cfg = SystemConfig::default();
        assert_eq!(cfg.cache.read_multiplier, 1.0);
    }

    #[test]
    fn system_config_ignores_legacy_empty_response_section() {
        // 旧 system.yaml 可能残留 v58 的 empty_response 段,解析必须兼容(忽略)。
        let yaml = "cache:\n  read_multiplier: 1.0\n  cap_ratio: 0.9\n  floor_ratio: 0.1\nempty_response:\n  buffered_fallback: true\n";
        let cfg: SystemConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.cache.cap_ratio, 0.9);
    }

    #[test]
    fn scheduler_algorithm_defaults_to_cost_index() {
        let c = SchedulerConfig::default();
        assert_eq!(c.scheduler_algorithm, SchedulerAlgorithm::CostIndex);
        assert_eq!(c.cost_index_kappa, 1.0);
        assert_eq!(c.cost_index_eta, 3.0);
        assert_eq!(c.cost_index_start_spacing_ms, 1000);
        assert_eq!(c.cost_index_pace_ms, 1000);
        assert_eq!(c.cost_index_pace_max_strikes, 3);
        assert!(!c.cost_index_pace_personal);
        assert_eq!(c.cost_index_max_wait_ms, 30_000);
        assert_eq!(c.cost_index_enterprise_price, 3.0);
        assert_eq!(c.cost_index_cache_ttl_secs, 300);
        // YAML 里没写 scheduler 段的这些键时,serde 默认与 Default 同口径。
        let from_yaml: SchedulerConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(from_yaml.scheduler_algorithm, SchedulerAlgorithm::CostIndex);
        assert_eq!(from_yaml.cost_index_max_wait_ms, 30_000);
    }

    #[test]
    fn example_system_yaml_parses_with_scheduler_algorithm() {
        let yaml = include_str!("../../../../config/system.example.yaml");
        let cfg: SystemConfig = serde_yaml::from_str(yaml).expect("system.example.yaml 须能解析");
        assert_eq!(cfg.scheduler.scheduler_algorithm, SchedulerAlgorithm::CostIndex);
        assert_eq!(cfg.scheduler.cost_index_max_wait_ms, 30_000);
        assert!(!cfg.scheduler.cost_index_pace_personal);
    }

    #[test]
    fn scheduler_algorithm_overlay_applies_and_roundtrips() {
        let s: SystemSettings = serde_json::from_value(serde_json::json!({
            "scheduler_algorithm": "affinity",
            "cost_index_kappa": 0.3,
            "cost_index_pace_personal": true,
            "cost_index_cache_ttl_secs": 120,
        }))
        .unwrap();
        let mut base = SystemConfig::default();
        s.apply_to(&mut base);
        assert_eq!(base.scheduler.scheduler_algorithm, SchedulerAlgorithm::Affinity);
        assert_eq!(base.scheduler.cost_index_kappa, 0.3);
        assert!(base.scheduler.cost_index_pace_personal);
        assert_eq!(base.scheduler.cost_index_cache_ttl_secs, 120);
        // 未给的参数保持默认。
        assert_eq!(base.scheduler.cost_index_eta, 3.0);
        // 全量视图带上全部新字段,序列化为 snake_case 串。
        let full = SystemSettings::from_effective(&base, None);
        let v = serde_json::to_value(&full).unwrap();
        assert_eq!(v["scheduler_algorithm"], "affinity");
        assert_eq!(v["cost_index_kappa"], 0.3);
        assert_eq!(v["cost_index_max_wait_ms"], 30_000);
        assert_eq!(v["cost_index_enterprise_price"], 3.0);
    }


    #[test]
    fn cache_strategy_overlay_applies_and_roundtrips() {
        let s: SystemSettings = serde_json::from_value(serde_json::json!({
            "cache_strategy": "credit_correct",
            "cache_credit_max_output": 800,
            "cache_credit_discount_only": true,
            "cache_credit_enterprise": false,
            "cache_io_correction": true,
            "cache_credit_models": {"claude-opus-5.5": {"miss": 1.2, "hit": 0.3, "out": 0.4}},
        }))
        .unwrap();
        let mut base = SystemConfig::default();
        assert_eq!(base.cache.strategy, CacheStrategy::Sim, "默认不改变行为");
        assert!(base.cache.credit_enterprise, "企业号默认也走积分反推");
        assert_eq!(base.cache.credit_models, default_credit_models());
        s.apply_to(&mut base);
        assert_eq!(base.cache.strategy, CacheStrategy::CreditCorrect);
        assert_eq!(base.cache.credit_max_output, 800);
        assert!(base.cache.credit_discount_only);
        assert!(!base.cache.credit_enterprise, "热调可关回旧行为");
        assert!(base.cache.io_correction);
        assert_eq!(base.cache.credit_models.len(), 1, "表整体替换");
        assert_eq!(base.cache.credit_models["claude-opus-5.5"].base, 0.0, "base 缺省为 0");
        let v = serde_json::to_value(SystemSettings::from_effective(&base, None)).unwrap();
        assert_eq!(v["cache_strategy"], "credit_correct");
        assert_eq!(v["cache_credit_models"]["claude-opus-5.5"]["miss"], 1.2);
        assert_eq!(v["cache_credit_max_output"], 800);
        assert_eq!(v["cache_io_correction"], true);
        assert_eq!(v["cache_credit_enterprise"], false);
    }

    #[test]
    fn unknown_cache_strategy_is_skipped_and_yaml_without_new_fields_parses() {
        let s: SystemSettings = serde_json::from_value(serde_json::json!({
            "cache_strategy": "some_future_strategy",
            "cache_floor_ratio": 0.4,
        }))
        .expect("未知策略取值不能让整份设置解析失败");
        let mut base = SystemConfig::default();
        base.cache.strategy = CacheStrategy::CreditFit;
        s.apply_to(&mut base);
        assert_eq!(base.cache.strategy, CacheStrategy::CreditFit, "未知取值保留基线");
        assert_eq!(base.cache.floor_ratio, 0.4);
        assert_eq!(CacheStrategy::Unknown.resolved(), CacheStrategy::Sim);
        // 旧 system.yaml 只有三参数 → 新字段全取默认。
        let c: CacheConfig =
            serde_yaml::from_str("read_multiplier: 1.0\ncap_ratio: 0.9\nfloor_ratio: 0.1\n").unwrap();
        assert_eq!(c.strategy, CacheStrategy::Sim);
        assert_eq!(c.credit_max_output, 1500);
        assert!(!c.credit_discount_only);
        assert!(c.credit_enterprise, "旧 yaml 无此字段 → 企业号也走积分反推");
        assert!(!c.io_correction, "默认旧口径,上线不改变账单");
        assert_eq!(c.credit_models, default_credit_models());
    }

    #[test]
    fn credit_model_validation() {
        assert!(validate_credit_models(&default_credit_models()).is_ok());
        let one = |miss, hit, out, base| {
            std::collections::BTreeMap::from([("m".to_string(), CreditModelSpec { miss, hit, out, base })])
        };
        assert!(validate_credit_models(&one(1.0, 1.0, 0.1, 0.0)).is_err(), "miss 必须大于 hit");
        assert!(validate_credit_models(&one(1.0, -0.1, 0.1, 0.0)).is_err());
        assert!(validate_credit_models(&one(1.0, 0.3, -0.1, 0.0)).is_err());
        assert!(validate_credit_models(&one(1.0, 0.3, 0.1, 2.0)).is_err());
        assert!(validate_credit_models(&one(f64::NAN, 0.3, 0.1, 0.0)).is_err());
        let blank = std::collections::BTreeMap::from([(" ".to_string(), CreditModelSpec { miss: 1.0, hit: 0.3, out: 0.1, base: 0.0 })]);
        assert!(validate_credit_models(&blank).is_err());
    }

    #[test]
    fn unknown_scheduler_algorithm_must_not_void_the_overlay() {
        // 更新镜像写入的新取值被本镜像读到:整份叠加层仍须解析成功,其余字段照常生效,
        // 算法本身保留基线(不冒充成任何已知算法)。
        let s: SystemSettings = serde_json::from_value(serde_json::json!({
            "scheduler_algorithm": "some_future_algo",
            "max_failures": 7,
            "cost_index_kappa": 2.0,
        }))
        .expect("未知算法取值不能让整份设置解析失败");
        assert_eq!(s.scheduler_algorithm, Some(SchedulerAlgorithm::Unknown));
        let mut base = SystemConfig::default();
        base.scheduler.scheduler_algorithm = SchedulerAlgorithm::Affinity;
        s.apply_to(&mut base);
        assert_eq!(base.scheduler.scheduler_algorithm, SchedulerAlgorithm::Affinity);
        assert_eq!(base.scheduler.max_failures, 7);
        assert_eq!(base.scheduler.cost_index_kappa, 2.0);
        // YAML 基线本身是未知取值时,按实际执行口径退回旧版展示。
        let mut weird = SystemConfig::default();
        weird.scheduler.scheduler_algorithm = SchedulerAlgorithm::Unknown;
        let full = SystemSettings::from_effective(&weird, None);
        assert_eq!(full.scheduler_algorithm, Some(SchedulerAlgorithm::Affinity));
        assert_eq!(SchedulerAlgorithm::Unknown.resolved(), SchedulerAlgorithm::Affinity);
        assert_eq!(SchedulerAlgorithm::CostIndex.resolved(), SchedulerAlgorithm::CostIndex);
    }

    #[test]
    fn settings_apply_to_overwrites_only_present_fields() {
        let mut base = SystemConfig::default();
        let before_cooldown = base.scheduler.empty_response_cooldown_secs;
        let s = SystemSettings {
            max_failures: Some(1),
            cache_read_multiplier: Some(2.5),
            image_enabled: Some(false),
            ..Default::default()
        };
        s.apply_to(&mut base);
        // 覆盖的字段变了。
        assert_eq!(base.scheduler.max_failures, 1);
        assert_eq!(base.cache.read_multiplier, 2.5);
        assert!(!base.image.enabled);
        // 未提供的字段不动。
        assert_eq!(base.scheduler.empty_response_cooldown_secs, before_cooldown);
        assert_eq!(base.cache.cap_ratio, 0.9);
        // default_proxy 不进 SystemConfig(此处仅确认 apply_to 不 panic 即可)。
    }

    #[test]
    fn settings_per_user_guard_keys_apply_and_echo() {
        let s: SystemSettings = serde_json::from_value(serde_json::json!({
            "batch_guard_volume_mode": "enforce", "batch_guard_volume_threshold": 80,
            "batch_guard_session_mode": "off", "batch_guard_session_threshold": 50,
            "batch_guard_user_block_secs": 600,
            "refusal_guard_storm_mode": "observe", "refusal_guard_storm_threshold": 20,
            "refusal_guard_storm_window_secs": 300, "refusal_guard_pause_secs": 900,
        }))
        .unwrap();
        assert!(s.unknown.is_empty(), "新键都是已知键: {:?}", s.unknown);
        let mut base = SystemConfig::default();
        s.apply_to(&mut base);
        use crate::config::batch_guard::BatchGuardMode as M;
        let b = &base.batch_guard;
        assert_eq!((b.volume_mode, b.volume_threshold, b.session_mode, b.session_threshold), (M::Enforce, 80, M::Off, 50));
        assert_eq!(b.user_block_secs, 600);
        assert_eq!((base.refusal_guard.storm_mode, base.refusal_guard.storm_threshold), (M::Observe, 20));
        assert_eq!((base.refusal_guard.storm_window_secs, base.refusal_guard.pause_secs), (300, 900));
        // GET 回显有效值(没写过的键回显默认)。
        let echo = serde_json::to_value(SystemSettings::from_effective(&SystemConfig::default(), None)).unwrap();
        assert_eq!(echo["batch_guard_volume_mode"], "observe");
        assert_eq!(echo["batch_guard_session_threshold"], 40);
        assert_eq!(echo["batch_guard_user_block_secs"], 1800);
        assert_eq!(echo["refusal_guard_storm_mode"], "enforce");
        assert_eq!(echo["refusal_guard_storm_threshold"], 3);
        assert_eq!(echo["refusal_guard_pause_secs"], 600);
        assert_eq!(echo["refusal_guard_storm_window_secs"], 600);
    }

    #[test]
    fn settings_from_effective_is_identity_under_apply_to() {
        // from_effective(默认配置) 再 apply_to 回默认配置,应得到同一份配置。
        let base = SystemConfig::default();
        let full = SystemSettings::from_effective(&base, Some("socks5://h:1".into()));
        assert_eq!(full.default_proxy.as_deref(), Some("socks5://h:1"));
        let mut target = SystemConfig::default();
        // 先扰动,再用 full 叠回,验证全字段都被 Some 覆盖。
        target.scheduler.max_failures = 999;
        target.cache.read_multiplier = 999.0;
        full.apply_to(&mut target);
        assert_eq!(target.scheduler.max_failures, base.scheduler.max_failures);
        assert_eq!(target.cache.read_multiplier, base.cache.read_multiplier);
    }

    #[test]
    fn settings_warmup_apply_to_overrides_and_preserves() {
        // None → 保留基线(默认开,2h/2,24h/6);Some → 覆盖。验证暖机字段的 overlay 语义。
        let mut base = SystemConfig::default();
        SystemSettings::default().apply_to(&mut base);
        assert!(base.scheduler.warmup_enabled, "基线默认开");
        assert_eq!(base.scheduler.warmup_phase1_rpm, 2);
        let s = SystemSettings {
            warmup_enabled: Some(false),
            warmup_phase1_hours: Some(4),
            warmup_phase2_rpm: Some(9),
            ..Default::default()
        };
        s.apply_to(&mut base);
        assert!(!base.scheduler.warmup_enabled, "Some(false) 应关掉暖机");
        assert_eq!(base.scheduler.warmup_phase1_hours, 4);
        assert_eq!(base.scheduler.warmup_phase2_rpm, 9);
        assert_eq!(base.scheduler.warmup_phase1_rpm, 2, "未提供的字段不动");
        assert_eq!(base.scheduler.warmup_phase2_hours, 24, "未提供的字段不动");
    }

    #[test]
    fn settings_thinking_signature_apply_to_overrides_and_preserves() {
        // None → 不覆盖(保留基线默认开);Some(false) → 关签名。验证 overlay 语义对新字段成立。
        let mut base = SystemConfig::default();
        base.experimental.thinking_signature = true;
        SystemSettings::default().apply_to(&mut base);
        assert!(base.experimental.thinking_signature, "None 时应保留默认(不覆盖)");
        let s_off = SystemSettings { thinking_signature: Some(false), ..Default::default() };
        s_off.apply_to(&mut base);
        assert!(!base.experimental.thinking_signature, "Some(false) 应关掉 thinking 签名");
    }

    #[test]
    fn thinking_default_effort_baseline_is_the_shared_constant() {
        // 基线默认必须来自 DEFAULT_THINKING_EFFORT —— gw-kiro 的 DEFAULT_EFFORT 是它的别名,
        // 两处若各写一份字面量,改了一处就会静默漂移。
        assert_eq!(SystemConfig::default().thinking.default_effort, DEFAULT_THINKING_EFFORT);
        assert_eq!(ThinkingConfig::default().default_effort, DEFAULT_THINKING_EFFORT);
        assert_eq!(DEFAULT_THINKING_EFFORT.as_str(), "high");
    }

    #[test]
    fn upstream_timeout_defaults_to_one_hour() {
        // 2026-11-24:对齐官方 Kiro CLI 3.5.0 api.timeout=3600s,720s 会截断长输出。
        let cfg: SystemConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(cfg.upstream_timeout_secs, 3600);
        assert_eq!(DEFAULT_UPSTREAM_TIMEOUT_SECS, 3600);
    }

    #[test]
    fn yaml_without_thinking_section_gets_the_default_effort() {
        // 老的 system.yaml 没有 thinking 段 —— 必须回落默认而不是空串(空串会让 adapter
        // 拿到一个非法档位)。
        let cfg: SystemConfig = serde_yaml::from_str("upstream_timeout_secs: 900\n").unwrap();
        assert_eq!(cfg.thinking.default_effort, DEFAULT_THINKING_EFFORT);
    }

    #[test]
    fn thinking_section_unknown_field_is_rejected() {
        // deny_unknown_fields:yaml 里拼错字段名要当场报错,而不是静默用默认档位。
        let r = serde_yaml::from_str::<SystemConfig>("thinking:\n  defualt_effort: max\n");
        assert!(r.is_err(), "拼错的 thinking 子字段必须被拒绝");
    }

    /// 对抗审查(三个 lens 一致)的根因修复:非法档位必须在**配置装载边界**就不可表示,
    /// 否则控制面显示值与数据面生效值会永久分叉。
    #[test]
    fn illegal_effort_in_yaml_is_rejected_at_load_time() {
        for bad in ["ultra", "hihg", "HIGH", "", "9"] {
            let r = serde_yaml::from_str::<SystemConfig>(&format!(
                "thinking:\n  default_effort: \"{bad}\"\n"
            ));
            assert!(r.is_err(), "非法档位 {bad:?} 必须在装载时被拒,而不是留到消费点");
        }
        // 五个合法档位都要能装载(别把枚举拼错了)。
        for good in ThinkingEffort::ALL {
            let cfg: SystemConfig = serde_yaml::from_str(&format!(
                "thinking:\n  default_effort: {}\n",
                good.as_str()
            ))
            .unwrap_or_else(|e| panic!("合法档位 {} 应能装载: {e}", good.as_str()));
            assert_eq!(cfg.thinking.default_effort, good);
        }
    }

    #[test]
    fn effort_serializes_to_lowercase_wire_form() {
        // 序列化形态即 wire 形态,上游只认小写。前端也按这个串比对/高亮。
        assert_eq!(serde_json::to_string(&ThinkingEffort::Xhigh).unwrap(), "\"xhigh\"");
        for e in ThinkingEffort::ALL {
            assert_eq!(serde_json::to_string(&e).unwrap(), format!("\"{}\"", e.as_str()));
        }
    }

    #[test]
    fn settings_default_thinking_effort_apply_to_overrides_and_preserves() {
        let mut base = SystemConfig::default();
        SystemSettings::default().apply_to(&mut base);
        assert_eq!(
            base.thinking.default_effort, DEFAULT_THINKING_EFFORT,
            "None 时应保留基线默认(不覆盖)"
        );
        let s = SystemSettings {
            default_thinking_effort: Some(ThinkingEffort::Xhigh),
            ..Default::default()
        };
        s.apply_to(&mut base);
        assert_eq!(base.thinking.default_effort, ThinkingEffort::Xhigh, "Some 应覆盖基线");
    }

    #[test]
    fn from_effective_carries_default_thinking_effort() {
        // from_effective 必须回灌该字段:否则 GET /settings 拿不到当前生效档位,
        // 且 worker 30s 轮询会因字段缺失而丢掉这个设置(轮询走的是同一个 from_effective)。
        let mut cfg = SystemConfig::default();
        cfg.thinking.default_effort = ThinkingEffort::Medium;
        let full = SystemSettings::from_effective(&cfg, None);
        assert_eq!(full.default_thinking_effort, Some(ThinkingEffort::Medium));
    }

    #[test]
    fn settings_history_thinking_turns_overlay_roundtrip() {
        // 与 default_thinking_effort 同口径:None 保留基线(默认 0=全丢),Some 覆盖;
        // from_effective 必须回灌 —— worker 30s 轮询走的就是它,缺了会丢掉这个设置。
        let mut base = SystemConfig::default();
        assert_eq!(base.thinking.history_thinking_turns, 0, "基线默认必须是 0(全丢)");
        SystemSettings::default().apply_to(&mut base);
        assert_eq!(
            base.thinking.history_thinking_turns, 0,
            "None 时应保留基线默认(不覆盖)"
        );
        let s = SystemSettings { history_thinking_turns: Some(2), ..Default::default() };
        s.apply_to(&mut base);
        assert_eq!(base.thinking.history_thinking_turns, 2, "Some 应覆盖基线");
        // 负数(全量保留,测试用)也要能过 overlay 全链路。
        let s = SystemSettings { history_thinking_turns: Some(-1), ..Default::default() };
        s.apply_to(&mut base);
        assert_eq!(base.thinking.history_thinking_turns, -1);
        let full = SystemSettings::from_effective(&base, None);
        assert_eq!(full.history_thinking_turns, Some(-1));
    }


    #[test]
    fn settings_new_hot_keys_overlay_roundtrip() {
        let mut base = SystemConfig::default();
        let o: SystemSettings = serde_json::from_value(serde_json::json!({
            "model_unavailable_ttl_secs": 1800,
            "batch_guard_screen_probe_max_tokens": 100,
            "batch_guard_screen_oversize_tokens": 2_000_000,
            "batch_guard_screen_repeat_min": 4,
            "refusal_guard_evidence_retention_hours": 168,
            "refusal_guard_evidence_max_mb": 1024,
        })).unwrap();
        assert!(o.unknown.is_empty(), "{:?}", o.unknown);
        o.apply_to(&mut base);
        assert_eq!(base.scheduler.model_unavailable_ttl_secs, 1800);
        assert_eq!((base.batch_guard.screen_probe_max_tokens, base.batch_guard.screen_oversize_tokens, base.batch_guard.screen_repeat_min), (100, 2_000_000, 4));
        assert_eq!((base.refusal_guard.evidence_retention_hours, base.refusal_guard.evidence_max_mb), (168, 1024));
        let echo = serde_json::to_value(SystemSettings::from_effective(&SystemConfig::default(), None)).unwrap();
        assert_eq!(echo["model_unavailable_ttl_secs"], 21600);
        assert_eq!(echo["batch_guard_screen_repeat_min"], 3);
        assert_eq!(echo["refusal_guard_evidence_max_mb"], 300);
    }

    #[test]
    fn settings_client_system_policy_overlay_roundtrip() {
        let mut base = SystemConfig::default();
        assert_eq!(base.client_system_policy, "");
        let full_default = SystemSettings::from_effective(&base, None);
        assert_eq!(
            full_default.client_system_policy.as_deref(),
            Some("drop_unknown"),
            "默认也要带规范写法"
        );
        SystemSettings::default().apply_to(&mut base);
        assert_eq!(base.client_system_policy, "", "None 时保留基线");
        let s = SystemSettings { client_system_policy: Some(" Keep ".into()), ..Default::default() };
        s.apply_to(&mut base);
        assert_eq!(base.client_system_policy, "keep", "落规范写法");
        assert_eq!(
            SystemSettings::from_effective(&base, None).client_system_policy.as_deref(),
            Some("keep")
        );
        // 库里被手改成不认识的值:保留上一份,不当成某一种。
        let bad = SystemSettings { client_system_policy: Some("drop".into()), ..Default::default() };
        bad.apply_to(&mut base);
        assert_eq!(base.client_system_policy, "keep");
    }

    #[test]
    fn settings_unknown_client_policy_overlay_roundtrip() {
        let mut base = SystemConfig::default();
        // 空串按默认 allow 解析。
        assert_eq!(base.unknown_client_policy, "");
        assert_eq!(
            crate::clients::UnknownClientPolicy::parse(&base.unknown_client_policy),
            Ok(crate::clients::UnknownClientPolicy::Allow)
        );
        let full_default = SystemSettings::from_effective(&base, None);
        assert_eq!(
            full_default.unknown_client_policy.as_deref(),
            Some("allow"),
            "默认也要带规范写法"
        );
        SystemSettings::default().apply_to(&mut base);
        assert_eq!(base.unknown_client_policy, "", "None 时保留基线");
        let s = SystemSettings { unknown_client_policy: Some(" Allow ".into()), ..Default::default() };
        s.apply_to(&mut base);
        assert_eq!(base.unknown_client_policy, "allow", "落规范写法");
        assert_eq!(
            SystemSettings::from_effective(&base, None).unknown_client_policy.as_deref(),
            Some("allow")
        );
        // 库里被手改成不认识的值:保留上一份,不当成某一种。
        let bad = SystemSettings { unknown_client_policy: Some("deny".into()), ..Default::default() };
        bad.apply_to(&mut base);
        assert_eq!(base.unknown_client_policy, "allow");
    }

    #[test]
    fn settings_kiro_system_suffix_overlay_roundtrip() {
        // None 保留基线(空 = 内置默认);Some 覆盖;from_effective 必须回灌(worker 30s 轮询靠它,
        // 漏了的话后台删掉 overlay 后 worker 回不到默认文字)。
        let mut base = SystemConfig::default();
        assert_eq!(base.kiro_system_suffix, "");
        SystemSettings::default().apply_to(&mut base);
        assert_eq!(base.kiro_system_suffix, "", "None 时保留基线");
        let s = SystemSettings { kiro_system_suffix: Some("off".into()), ..Default::default() };
        s.apply_to(&mut base);
        assert_eq!(base.kiro_system_suffix, "off");
        let full = SystemSettings::from_effective(&base, None);
        assert_eq!(full.kiro_system_suffix.as_deref(), Some("off"));
        let full_default = SystemSettings::from_effective(&SystemConfig::default(), None);
        assert_eq!(full_default.kiro_system_suffix.as_deref(), Some(""), "默认也要带(空串)");
    }

    #[test]
    fn settings_q_endpoint_default_off_overlay_and_roundtrip() {
        // 无 env 时默认关(runtime.kiro.dev)。
        assert!(!super::default_q_endpoint(), "q_endpoint 默认关(无 KIRO_Q_ENDPOINT)");
        // None → 不覆盖(保留基线);Some(true) → 切旧 q 端点。
        let mut base = SystemConfig::default();
        base.experimental.q_endpoint = false;
        SystemSettings::default().apply_to(&mut base);
        assert!(!base.experimental.q_endpoint, "None 时应保留默认(不误切端点)");
        let s_on = SystemSettings { q_endpoint: Some(true), ..Default::default() };
        s_on.apply_to(&mut base);
        assert!(base.experimental.q_endpoint, "Some(true) 应切到 q.amazonaws.com 端点");
        // from_effective 往返:开着的 q_endpoint 应被 Some(true) 回灌。
        let full = SystemSettings::from_effective(&base, None);
        assert_eq!(full.q_endpoint, Some(true), "from_effective 须回灌 q_endpoint 当前值");
    }

    #[test]
    fn from_effective_carries_thinking_signature() {
        // from_effective 必须回灌 thinking_signature(否则前端拿不到真值 / 轮询热应用丢字段)。
        let mut cfg = SystemConfig::default();
        cfg.experimental.thinking_signature = false;
        let s = SystemSettings::from_effective(&cfg, None);
        assert_eq!(s.thinking_signature, Some(false), "from_effective 应带 thinking_signature 真值");
    }

    /// kiro_extra_models:叠加层整表替换基线、from_effective 回灌,pro_only 缺省 true;
    /// 叠加层里有新版本才认识的字段时**不**让整份设置解析失败(否则冻结全部热设置)。
    #[test]
    fn kiro_extra_models_overlay_roundtrip_and_tolerates_unknown_fields() {
        let overlay: SystemSettings = serde_json::from_value(serde_json::json!({
            "kiro_extra_models": [{"id": "claude-haiku-6", "kiro_model": "claude-haiku-6",
                                   "like": "claude-sonnet-5-5", "future_field": 1}]
        }))
        .expect("未知字段不该让叠加层解析失败");
        let mut base = SystemConfig::default();
        assert!(base.kiro_extra_models.is_empty(), "默认空");
        overlay.apply_to(&mut base);
        assert_eq!(base.kiro_extra_models.len(), 1);
        assert!(base.kiro_extra_models[0].pro_only, "pro_only 缺省 true");
        let full = SystemSettings::from_effective(&base, None);
        assert_eq!(full.kiro_extra_models.as_ref().map(Vec::len), Some(1), "from_effective 须回灌");
        // 序列化后的 JSON(worker 热应用读的就是它)能被 gw-kiro 按同一 DTO 读回。
        let v = serde_json::to_value(&full).unwrap();
        let back: Vec<KiroExtraModelSpec> = serde_json::from_value(v["kiro_extra_models"].clone()).unwrap();
        assert_eq!(back, base.kiro_extra_models);
    }

    #[test]
    fn codex_hardening_hot_settings_defaults_and_roundtrip() {
        let mut base = SystemConfig::default();
        assert!(!base.codex_analytics_enabled);
        assert!(!base.codex_allow_fast_tier);
        assert_eq!(base.effective_codex_default_reasoning_effort(), "medium");
        assert_eq!(base.codex_client_mode_policy, CodexClientModePolicy::SingleCli);
        assert_eq!(base.scheduler.codex_max_active_threads, 0);
        assert_eq!(base.scheduler.codex_max_ws_per_account, 3);
        assert_eq!(base.scheduler.codex_start_spacing_ms, 3500);
        assert_eq!(base.scheduler.codex_default_max_concurrency, 1);
        assert_eq!(base.scheduler.codex_default_affinity_hold_ms, 20_000);

        let overlay = SystemSettings {
            codex_analytics_enabled: Some(true),
            codex_allow_fast_tier: Some(true),
            codex_default_reasoning_effort: Some("high".into()),
            codex_client_mode_policy: Some(CodexClientModePolicy::LockPerAccount),
            codex_max_active_threads: Some(2),
            codex_max_ws_per_account: Some(4),
            codex_start_spacing_ms: Some(4500),
            codex_default_max_concurrency: Some(2),
            codex_default_affinity_hold_ms: Some(30_000),
            ..Default::default()
        };
        overlay.apply_to(&mut base);
        let full = SystemSettings::from_effective(&base, None);
        assert_eq!(full.codex_analytics_enabled, Some(true));
        assert_eq!(full.codex_allow_fast_tier, Some(true));
        assert_eq!(full.codex_default_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(full.codex_client_mode_policy, Some(CodexClientModePolicy::LockPerAccount));
        assert_eq!(full.codex_max_active_threads, Some(2));
        assert_eq!(full.codex_max_ws_per_account, Some(4));
        assert_eq!(full.codex_start_spacing_ms, Some(4500));
        assert_eq!(full.codex_default_max_concurrency, Some(2));
        assert_eq!(full.codex_default_affinity_hold_ms, Some(30_000));
        // 滚动升级/回滚兼容：未知未来策略枚举反序列化为 Unknown 而不拖垮整份 SystemSettings，apply_to 保留基线。
        let future_overlay: SystemSettings =
            serde_json::from_str(r#"{"codex_client_mode_policy":"future_mode_v2","codex_allow_fast_tier":false}"#)
                .expect("未知 codex_client_mode_policy 不得让整份 SystemSettings 解析失败");
        assert_eq!(future_overlay.codex_client_mode_policy, Some(CodexClientModePolicy::Unknown));
        future_overlay.apply_to(&mut base);
        assert_eq!(base.codex_client_mode_policy, CodexClientModePolicy::LockPerAccount);
        assert!(!base.codex_allow_fast_tier);
        assert_eq!(CodexClientModePolicy::Unknown.resolved(), CodexClientModePolicy::SingleCli);
    }

    #[test]
    fn accounts_config_preserves_omitted_yaml_max_concurrency_for_codex_default() {
        let yaml = r#"
groups:
  codex-g:
    provider: codex
    accounts:
      - account_id: cx-omitted
        refresh_token: rt1
      - account_id: cx-explicit
        max_concurrency: 3
        refresh_token: rt2
  kiro-g:
    provider: kiro
    accounts:
      - account_id: kr-omitted
        refresh_token: rt3
"#;
        let mut cfg: AccountsConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.is_max_concurrency_omitted("codex-g", "cx-omitted"));
        assert!(!cfg.is_max_concurrency_omitted("codex-g", "cx-explicit"));
        assert!(cfg.is_max_concurrency_omitted("kiro-g", "kr-omitted"));

        cfg.apply_codex_default_max_concurrency(1);
        let cx_group = cfg.group("codex-g").unwrap();
        assert_eq!(cx_group.accounts[0].max_concurrency, 1);
        assert_eq!(cx_group.accounts[1].max_concurrency, 3);
        assert_eq!(cfg.group("kiro-g").unwrap().accounts[0].max_concurrency, 2);
    }

    #[test]
    fn egress_service_config_defaults_and_debug_redaction() {
        let cfg: SystemConfig = serde_yaml::from_str("{}").unwrap();
        assert!(cfg.egress_service.url.trim().is_empty());
        assert_eq!(cfg.egress_service.default_exclusivity, "shared");
        assert_eq!(cfg.egress_service.exclusivity_for("agy"), "shared");
        assert_eq!(cfg.egress_service.exclusivity_for("codex"), "shared");
        assert_eq!(cfg.egress_service.exclusivity_for("claude-dario"), "shared");

        let yaml = r#"
egress_service:
  url: "http://127.0.0.1:18090/"
  token: "egress-super-secret-token-xyz"
  default_exclusivity: "shared"
  provider_exclusivity:
    CODEX: "exclusive_per_provider"
"#;
        let cfg: SystemConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.egress_service.validate().is_ok());
        assert_eq!(cfg.egress_service.effective_url().as_deref(), Some("http://127.0.0.1:18090"));
        assert_eq!(
            cfg.egress_service.effective_token().as_deref(),
            Some("egress-super-secret-token-xyz")
        );
        assert_eq!(cfg.egress_service.exclusivity_for("codex"), "exclusive_per_provider");
        assert_eq!(cfg.egress_service.exclusivity_for("agy"), "shared");

        let dbg = format!("{:?}", cfg.egress_service);
        assert!(
            !dbg.contains("egress-super-secret-token-xyz"),
            "EgressServiceConfig Debug 不得泄漏 token: {dbg}"
        );
        assert!(dbg.contains("[REDACTED]"));

        let bad_mode_yaml = r#"
egress_service:
  url: "http://127.0.0.1:18090"
  provider_exclusivity:
    codex: "exclusive_per_providr"
"#;
        let bad_mode: SystemConfig = serde_yaml::from_str(bad_mode_yaml).unwrap();
        assert!(bad_mode.egress_service.validate().is_err());

        let bad_url_cfg = EgressServiceConfig {
            url: "http://admin:secretpass@127.0.0.1:18090".to_string(),
            ..Default::default()
        };
        assert!(bad_url_cfg.validate().is_err());
        assert!(!format!("{bad_url_cfg:?}").contains("secretpass"));
        assert!(EgressServiceConfig::validate_base_url("http://127.0.0.1:18090?a=1").is_err());
        assert!(EgressServiceConfig::validate_base_url("socks5://127.0.0.1:18090").is_err());
    }

    #[test]
    fn agy_third_party_settings_defaults_overlay_and_roundtrip() {
        let base = SystemConfig::default();
        assert!(!base.agy_third_party_enabled);
        assert_eq!(base.agy_third_party_priority, "third_party_first");

        let from_empty_yaml: SystemConfig = serde_yaml::from_str("{}").unwrap();
        assert!(!from_empty_yaml.agy_third_party_enabled);
        assert_eq!(from_empty_yaml.agy_third_party_priority, "third_party_first");

        let mut cfg = SystemConfig::default();
        SystemSettings::default().apply_to(&mut cfg);
        assert!(!cfg.agy_third_party_enabled);
        assert_eq!(cfg.agy_third_party_priority, "third_party_first");

        let overlay: SystemSettings = serde_json::from_value(serde_json::json!({
            "agy_third_party_enabled": true,
            "agy_third_party_priority": "agy_first",
        }))
        .unwrap();
        assert!(overlay.unknown.is_empty());
        overlay.apply_to(&mut cfg);
        assert!(cfg.agy_third_party_enabled);
        assert_eq!(cfg.agy_third_party_priority, "agy_first");

        // 非法 priority 在 apply_to 时被忽略，保留已有值
        let bad_overlay: SystemSettings = serde_json::from_value(serde_json::json!({
            "agy_third_party_priority": "unknown_priority",
        }))
        .unwrap();
        bad_overlay.apply_to(&mut cfg);
        assert_eq!(cfg.agy_third_party_priority, "agy_first");

        let full = SystemSettings::from_effective(&cfg, None);
        assert_eq!(full.agy_third_party_enabled, Some(true));
        assert_eq!(full.agy_third_party_priority.as_deref(), Some("agy_first"));
        let v = serde_json::to_value(&full).unwrap();
        assert_eq!(v["agy_third_party_enabled"], true);
        assert_eq!(v["agy_third_party_priority"], "agy_first");
    }

    #[test]
    fn google_plan_phase3_config_defaults_overlay_and_helpers() {
        let base = SystemConfig::default();
        assert_eq!(base.google_plan, GooglePlanSchedulerConfig::default());
        assert_eq!(base.google_plan.affinity_ttl_secs, 21_600);
        assert_eq!(base.google_plan.affinity_hold_ms, 5_000);
        assert_eq!(base.google_plan.normalized_start_spacing_ms(), (100, 350));
        assert_eq!(base.google_plan.normalized_replay_backoff_ms(), (1_500, 5_000));
        assert!(!base.google_plan.warmup_enabled);
        assert_eq!(base.google_plan.tenant_subset_size, 2);
        assert_eq!(base.google_plan.hourly_request_cap, 0);
        assert_eq!(base.google_plan.daily_request_cap, 0);
        assert!(!base.google_plan.quiet_hours_enabled);
        assert!(!base.google_plan.agy_lazy_quota_probe);
        assert!(base.google_plan.validate().is_ok());

        // 向后兼容: 空 YAML 反序列化得到完整默认
        let from_empty: SystemConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(from_empty.google_plan, GooglePlanSchedulerConfig::default());

        // 部分 YAML 字段覆盖其余走默认
        let partial: SystemConfig = serde_yaml::from_str(
            "google_plan:\n  affinity_ttl_secs: 28800\n  quiet_hours_enabled: true\n  quiet_hours_start: 23\n  quiet_hours_end: 6\n",
        )
        .unwrap();
        assert_eq!(partial.google_plan.affinity_ttl_secs, 28_800);
        assert_eq!(partial.google_plan.affinity_hold_ms, 5_000);
        assert!(partial.google_plan.in_quiet_hours(23));
        assert!(partial.google_plan.in_quiet_hours(0));
        assert!(partial.google_plan.in_quiet_hours(5));
        assert!(!partial.google_plan.in_quiet_hours(6));
        assert!(!partial.google_plan.in_quiet_hours(12));

        // 热调 overlay 往返
        let overlay: SystemSettings = serde_json::from_value(serde_json::json!({
            "google_plan_affinity_ttl_secs": 14400,
            "google_plan_affinity_hold_ms": 6000,
            "google_plan_start_spacing_min_ms": 2000,
            "google_plan_start_spacing_max_ms": 4500,
            "google_plan_warmup_enabled": false,
            "google_plan_tenant_subset_size": 3,
            "google_plan_replay_backoff_min_ms": 2000,
            "google_plan_replay_backoff_max_ms": 6000,
            "google_plan_hourly_request_cap": 20,
            "google_plan_daily_request_cap": 120,
            "google_plan_quiet_hours_enabled": true,
            "google_plan_quiet_hours_start": 2,
            "google_plan_quiet_hours_end": 8,
            "google_plan_quiet_hours_rpm": 0,
            "google_plan_agy_lazy_quota_probe": true,
        }))
        .unwrap();
        assert!(overlay.unknown.is_empty(), "unknown keys: {:?}", overlay.unknown);
        let mut cfg = SystemConfig::default();
        overlay.apply_to(&mut cfg);
        assert_eq!(cfg.google_plan.affinity_ttl_secs, 14_400);
        assert_eq!(cfg.google_plan.affinity_hold_ms, 6_000);
        assert_eq!(cfg.google_plan.normalized_start_spacing_ms(), (2_000, 4_500));
        assert!(!cfg.google_plan.warmup_enabled);
        assert_eq!(cfg.google_plan.tenant_subset_size, 3);
        assert_eq!(cfg.google_plan.normalized_replay_backoff_ms(), (2_000, 6_000));
        assert_eq!(cfg.google_plan.hourly_request_cap, 20);
        assert_eq!(cfg.google_plan.daily_request_cap, 120);
        assert!(cfg.google_plan.in_quiet_hours(3));
        assert!(!cfg.google_plan.in_quiet_hours(8));
        assert_eq!(cfg.google_plan.quiet_hours_rpm, 0);
        assert!(cfg.google_plan.agy_lazy_quota_probe);

        let full = SystemSettings::from_effective(&cfg, None);
        let v = serde_json::to_value(&full).unwrap();
        assert_eq!(v["google_plan_affinity_ttl_secs"], 14_400);
        assert_eq!(v["google_plan_tenant_subset_size"], 3);
        assert_eq!(v["google_plan_agy_lazy_quota_probe"], true);

        // 非法区间与非法小时被 validate 拒绝
        let bad = GooglePlanSchedulerConfig {
            quiet_hours_start: 25,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let bad_spacing = GooglePlanSchedulerConfig {
            start_spacing_min_ms: 5_000,
            start_spacing_max_ms: 1_000,
            ..Default::default()
        };
        assert!(bad_spacing.validate().is_err());

        // min == 0 显式关闭起跑间隔/重放退避，即使 max 保留默认值也归 (0, 0)
        let disabled = GooglePlanSchedulerConfig {
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 4_000,
            replay_backoff_min_ms: 0,
            replay_backoff_max_ms: 5_000,
            ..Default::default()
        };
        assert!(disabled.validate().is_ok());
        assert_eq!(disabled.normalized_start_spacing_ms(), (0, 0));
        assert_eq!(disabled.normalized_replay_backoff_ms(), (0, 0));

        // 超过硬上限（含 u64::MAX）被 validate 拒绝，且 normalized_* 兜底夹紧不溢出
        let huge = GooglePlanSchedulerConfig {
            start_spacing_min_ms: 1,
            start_spacing_max_ms: u64::MAX,
            replay_backoff_min_ms: u64::MAX,
            replay_backoff_max_ms: u64::MAX,
            ..Default::default()
        };
        assert!(huge.validate().is_err());
        let (s_min, s_max) = huge.normalized_start_spacing_ms();
        assert_eq!((s_min, s_max), (1, GOOGLE_PLAN_START_SPACING_MAX_CAP_MS));
        assert!(s_max.checked_sub(s_min).and_then(|d| d.checked_add(1)).is_some());
        let (r_min, r_max) = huge.normalized_replay_backoff_ms();
        assert_eq!(
            (r_min, r_max),
            (
                GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS,
                GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS
            )
        );
        assert!(r_max.checked_sub(r_min).and_then(|d| d.checked_add(1)).is_some());

        let over_cap_min = GooglePlanSchedulerConfig {
            start_spacing_min_ms: GOOGLE_PLAN_START_SPACING_MAX_CAP_MS + 1,
            start_spacing_max_ms: GOOGLE_PLAN_START_SPACING_MAX_CAP_MS + 1,
            ..Default::default()
        };
        assert!(over_cap_min.validate().is_err());
        let over_cap_replay = GooglePlanSchedulerConfig {
            replay_backoff_min_ms: 100,
            replay_backoff_max_ms: GOOGLE_PLAN_REPLAY_BACKOFF_MAX_CAP_MS + 1,
            ..Default::default()
        };
        assert!(over_cap_replay.validate().is_err());
    }
}
