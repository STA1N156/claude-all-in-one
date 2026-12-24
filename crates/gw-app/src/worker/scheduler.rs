//! worker 组内账号调度 —— 🟢 移植旧 kiro.rs `MultiTokenManager` 的 v52 会话亲和。
//!
//! ## 为什么在 worker 层
//!
//! kiro.rs 是单进程,一个 `MultiTokenManager` 既做选号又做亲和。claude-all-in-one 拆成多进程:
//! - **router** 做 session→worker 亲和(同会话钉同 worker,已实现);
//! - **worker**(本模块)做 session→**组内账号**亲和:同会话钉同一上游账号。
//!
//! 这一层才是 Kiro prefix cache 命中的命门——**Kiro 缓存按上游账号隔离**,同会话每换
//! 一个账号≈冷启动。v52 实测:同 conversationId 19 秒内横跳 4 个账号 → 命中率塌到个位数。
//!
//! ## v52 亲和铁律:「落在哪个号就认哪个号」
//!
//! - 新会话:在合格账号里按**优先级分层 LRU** 选 primary(最高优先级层内 last_selected 最旧);
//! - 老会话且 primary 当下可用:一直用 primary(缓存热);**唯一例外**=向上迁移(见下);
//! - primary 当下不可用(busy/冷却/禁用):**立即**改选 LRU 候选并**当场转正为新 primary**,
//!   此后钉死新号、**永不主动向下/同层迁回**原号(消除旧版「空↔满」抖动导致的橡皮筋横跳)。
//!
//! ### 例外:两层优先级下的「向上迁移」
//! primary 落在**低优先级层**、而此刻**更高层有空闲 permit** 时,允许迁回高层一次并转正
//! (让稀缺的高优先级号被积极使用,而非被老会话永久粘在低层浪费)。为不重演橡皮筋横跳,
//! 迁移带去抖 [`MIGRATE_UP_DEBOUNCE`](每会话跨层迁移 ≤1 次/窗口);高层饱和(permit=0)时
//! 不迁。**同层内**仍严格「永不迁回」。代价:每次跨层迁移 = 新账号对 Kiro 一次冷启动
//! (cache_sim 按会话键、对换号无感,会短暂高估命中→计费失真;去抖已把频率压到最低)。
//!
//! ## 亲和键 = conversationId(不是 metadata session_id)
//!
//! Claude Code 等客户端常不传 `metadata.user_id`,但 Kiro 请求体里的 conversationId 由
//! converter 从 system 锚点 + 前2条 user 稳定派生(见 gw-kiro converter)。亲和键用它,与
//! cache_sim 的 session_key **同源**(审查 #131③:router/sim/亲和三处身份链统一)。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gw_core::account::Account;
use gw_core::config::{CodexClientModePolicy, GroupWarmupPolicy, SchedulerAlgorithm, SchedulerConfig};
use gw_core::error::UpstreamErrorKind;
use parking_lot::{Mutex, RwLock};

use super::cost_index::{self as ci, CiParams, PriceClass};

/// 调度参数(由 system.yaml `scheduler` 段注入;默认值见 [`SchedulerConfig`],
/// 对齐 kiro.rs 生产配置)。全部 clamp 到 ≥1,杜绝 0 值造成"必禁用/必过期"。
/// 各方法顶部一次性从 `self.tuning.read()` 克隆重要字段,避免反复持锁。
/// (曾为 `Copy`;引入按分组暖机策略(`Arc<BTreeMap>`)后改为 `Clone`,Arc 克隆是 O(1)。)
#[derive(Clone)]
struct Tuning {
    /// 会话亲和映射 TTL:超时未访问惰性淘汰(等于会话重开,自然再平衡)。
    affinity_ttl: Duration,
    /// 会话亲和粘性预算:primary 仅因并发满时等它腾 permit 的最长时长(0 = 关)。
    /// 详见 [`gw_core::config::SchedulerConfig::affinity_hold_ms`]。
    affinity_hold: Duration,
    /// 已钉扎会话是否允许跨层向上迁移(false = 一旦钉住就不再因优先级换号)。
    affinity_migrate_up: bool,
    /// codex 过载避让窗口(`ZERO` = 关)。只在 [`AccountScheduler::with_overload_steering`]
    /// 打开后生效,见 [`gw_core::config::SchedulerConfig::codex_overload_steer_secs`]。
    overload_steer: Duration,
    /// 429 限流冷却时长(到期自愈)。
    rate_limit_cooldown: Duration,
    /// Dario 账号普通 429 限流冷却时长(默认 60s)。
    dario_rate_limit_cooldown: Duration,
    /// 账号被上游临时封禁的**基准**冷却时长(默认 1h,比限流长——别频繁重戳封禁号)。
    /// 实际冷却按连续 suspend 次数指数退避,见 [`Self::suspended_backoff_cap`]。
    suspended_cooldown: Duration,
    /// 封禁冷却的退避上限(默认 24h):第 k 次连续 suspend 冷却 = base * 2^(k-1),
    /// 封顶本值,再叠 ±20% 抖动(打散「整批死号同一秒复活」的同步性)。
    suspended_backoff_cap: Duration,
    /// 连续 suspend 复活失败达此次数 → 自动退役(持久禁用 + 落库);0 = 不退役(旧行为)。
    suspend_retire_strikes: u32,
    /// 空响应冷却时长(v58 阈值冷却用)。
    empty_cooldown: Duration,
    /// 空响应固定窗口:窗口内累计 empty 达阈值才冷却(避免误伤偶发 empty 的健康号)。
    empty_window: Duration,
    empty_threshold: u32,
    /// 连续 API 失败达此次数 → 自动禁用(TooManyFailures,可被全灭自愈)。
    max_failures: u32,
    /// worker 后台配额轮询开关(热生效:设置面板改后 30s 内经 update_tuning 替换)。
    quota_poll_enabled: bool,
    /// 单请求换号重试硬上限(默认 2)。杜绝一个失败请求走遍全组(2026-06 雪崩防护)。
    max_switch_attempts: u32,
    /// 「全禁用」时排队等冷却到期的最长时长。`0` = 关闭(与本开关引入前逐字节等价)。
    /// 详见 [`gw_core::config::SchedulerConfig::queue_wait_ms`]。
    queue_wait: Duration,
    /// 「全部合格号仅因 RPM 定频暂不可选」时等窗口腾名额的预算(独立于排队模式)。
    /// 详见 [`gw_core::config::SchedulerConfig::rpm_wait_ms`]。
    rpm_wait: Duration,
    /// 限流节流间隔(仅对开了排队的号生效;`0` = 关,走二值冷却)。
    rate_limit_pace: Duration,
    /// 节流熔断阈值;`0` = **不熔断**(默认),开了排队的号永远只节流不下线。
    rate_limit_pace_max_strikes: u32,
    /// 降层前为「仅因 429 节流而暂不可选的更高优先层」等待的上限;`0` = 关(立即降层)。
    /// 详见 [`gw_core::config::SchedulerConfig::tier_hold_ms`]。
    tier_hold: Duration,
    /// 请求级窗口:请求开始后多久内其取号还允许触发上面的等待;`0` = 关。
    tier_hold_window: Duration,
    /// 低优先新号暖机参数(详见 [`WarmupTuning`])。
    warmup: WarmupTuning,
    /// 选号算法(已按 [`SchedulerAlgorithm::resolved`] 解析,不含 `Unknown`)。
    /// 只在具备能力的调度器上生效(见 [`AccountScheduler::with_cost_index`])。
    algorithm: SchedulerAlgorithm,
    /// 最优控制调度器参数(已钳位)。
    ci: CiParams,
    /// Codex 单号活跃会话上限（0 = 不限；热配置 `codex_max_active_threads`）。
    codex_max_active_threads: usize,
    /// Codex 同号请求最小启动间隔基准（0 = 关；±20% 抖动；热配置 `codex_start_spacing_ms`）。
    codex_start_spacing: Duration,
    /// Codex 未显式配置并发时的默认并发上限（默认 1；热配置 `codex_default_max_concurrency`）。
    codex_default_max_concurrency: usize,
    /// Codex 在全局 `affinity_hold_ms=0` 时的默认会话粘性等待时长（默认 20s）。
    codex_default_affinity_hold: Duration,
    /// Codex 全局出站客户端模式锁定策略（默认 `SingleCli`，随热设置更新）。
    codex_client_mode_policy: CodexClientModePolicy,
}

/// 低优先新号暖机参数(由 [`SchedulerConfig`] 的 `warmup_*` 字段注入,随 update_tuning 热更)。
///
/// 背景(2026-08-10 ha7477062):restock 补货的新号一上线就被鲸客流量瞬时灌满,
/// 几分钟打到封号 —— 上游对新号的节奏容忍远低于老号。于是低优先号(调度 rank >=
/// [`WARMUP_MIN_RANK`])按号龄分两期限速:适应期(0 ~ phase1_hours)RPM = phase1_rpm,
/// 爬坡期(phase1_hours ~ phase2_hours)RPM = phase2_rpm,之后毕业恢复账号自身配置。
///
/// 实现上**挂在现有 `rpm_limit` 滑动窗口语义**里:有效上限 = min(账号 extra.rpm_limit,
/// 暖机上限),由 [`CredentialState::effective_rpm_limit`] 单点算出,所有 RPM 调用点
/// (eligible_ids / tier_hold_wait / queue_tier_hold_wait / select_id 原子预留 /
/// queue_probe / queue_stats / 状态快照)统一走它,口径不分叉。
///
/// `group_policies`(2026-08-11 加):按分组覆盖全局两期暖机 —— 全局那套是为 kiro
/// 补货新号设计的,但按 rank 一刀切会把 cursor 订阅号也限到 2 RPM(CUR 组 503 事故)。
/// 命中策略的组完全由策略接管(含 `hours=0` 显式关闭);未列出的组走全局,kiro 的
/// 补货保护不变。`Arc` 让热更克隆是 O(1)。
#[derive(Clone)]
struct WarmupTuning {
    /// 总开关(false = 与本功能引入前逐字节等价)。
    enabled: bool,
    phase1_hours: u64,
    phase1_rpm: u32,
    phase2_hours: u64,
    phase2_rpm: u32,
    /// 分组名 → 单期策略;命中即**替代**全局两期(见结构体文档)。
    group_policies: Arc<BTreeMap<String, GroupWarmupPolicy>>,
    /// Google Plan (3P) 拟人节律与调度配置（Phase 3，经 `update_google_plan_config` 热更）。
    gp: gw_core::config::GooglePlanSchedulerConfig,
}

/// 暖机只作用于**低优先**号:调度 rank ≥ 本值才限速。高优号(rank < 100,
/// 如成员边 @0 的 POWER/PRO MAX)完全豁免 —— 它们是花钱买的稳定主力,
/// 限了反而砸自己的服务质量。
const WARMUP_MIN_RANK: i64 = 100;

/// 原子租约尝试结果（Codex 单元测试 `try_lease_selected` 使用）。
#[cfg_attr(not(test), allow(dead_code))]
enum LeaseAttempt {
    Acquired(AccountLease),
    Busy,
    SpacingWait(Duration),
    ThreadCapFull,
}

fn codex_jittered_spacing(base: Duration, account_id: &str, seq: u64) -> Duration {
    let base_ms = base.as_millis() as u64;
    let hash = account_id
        .bytes()
        .fold(seq, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64));
    let factor = 80 + (hash % 41);
    Duration::from_millis((base_ms.saturating_mul(factor) / 100).max(1))
}

/// Codex 活跃会话统计滑动窗口（与 `affinity_ttl` 取小，默认最多 30 分钟）。
const CODEX_ACTIVE_THREAD_TTL: Duration = Duration::from_secs(30 * 60);

/// cursor / agy / codex / google-plan 号的 provider 名(见 `CredentialState::warmup_cap`)。
const CURSOR_PROVIDER: &str = "cursor";
const AGY_PROVIDER: &str = "agy";
const CODEX_PROVIDER: &str = "codex";
const GOOGLE_PLAN_PROVIDER: &str = "google-plan";
const KILO_PROVIDER: &str = "kilo";

/// 启用持久化 `rt_dead_fp` + `InvalidRefreshToken` 永久失效锁存的 provider 集合（Codex 与 Kilo 共享同一锁存不变量）。
fn uses_dead_rt_latch(provider: &str) -> bool {
    matches!(provider, CODEX_PROVIDER | KILO_PROVIDER)
}

/// 根身份凭据键：变更代表账号换绑/重授权，需要清除所有运行态禁用与配额锁。
pub(super) const ROOT_IDENTITY_CREDENTIAL_KEYS: &[&str] =
    &["refresh_token", "dpop_key", "refresh_key", "sub"];

/// 暖机阶段 + 该期的 RPM 上限;`None` = 不暖机(开关关 / 高优 / 已毕业 / 号龄未知)。
///
/// 期边界:号龄**恰好** phase1_hours → 爬坡期;恰好 phase2_hours → 毕业(左闭右开)。
/// `created_at <= 0` = 未知号龄(accounts.yaml 降级加载等)→ 不暖机,fail-open
/// 到既有行为;`now < created_at`(时钟回拨)→ 号龄按 0 算,吃最严的适应期。
///
/// `group`(2026-08-11):命中 `group_policies` 的组由该策略**完全接管**(单期,
/// `hours=0` = 该组显式关闭暖机),全局开关与两期参数对该组不再生效;
/// 未命中的组走全局两期,kiro 补货保护不变。
fn warmup_phase_cap(
    created_at: i64,
    rank: i64,
    w: &WarmupTuning,
    now_unix: i64,
    group: Option<&str>,
) -> Option<(u8, u32)> {
    if rank < WARMUP_MIN_RANK || created_at <= 0 {
        return None;
    }
    let age = now_unix.saturating_sub(created_at);
    // hours 转秒做饱和/钳位,防荒谬配置溢出(语义上小时数远超 i64 秒 = 永不毕业)。
    let secs = |h: u64| h.saturating_mul(3600).min(i64::MAX as u64) as i64;
    if let Some(p) = group.and_then(|g| w.group_policies.get(g)) {
        if p.hours == 0 {
            return None;
        }
        // 分组策略是单期:号龄到期即毕业。rpm clamp ≥1(与全局字段同哲学:
        // 0 = "一次都不许"会让一个笔误静默停掉整组新号;想关有 hours=0)。
        return (age < secs(p.hours)).then_some((0, p.rpm.max(1)));
    }
    if !w.enabled {
        return None;
    }
    if age < secs(w.phase1_hours) {
        Some((0, w.phase1_rpm))
    } else if age < secs(w.phase2_hours) {
        Some((1, w.phase2_rpm))
    } else {
        None
    }
}

impl From<&SchedulerConfig> for Tuning {
    fn from(c: &SchedulerConfig) -> Self {
        Self {
            affinity_ttl: Duration::from_secs(c.affinity_ttl_secs.max(1)),
            affinity_hold: Duration::from_millis(c.affinity_hold_ms),
            affinity_migrate_up: c.affinity_migrate_up,
            overload_steer: Duration::from_secs(c.codex_overload_steer_secs),
            rate_limit_cooldown: Duration::from_secs(c.rate_limit_cooldown_secs.max(1)),
            dario_rate_limit_cooldown: Duration::from_secs(
                c.dario_rate_limit_cooldown_secs.max(1),
            ),
            suspended_cooldown: Duration::from_secs(c.suspended_cooldown_secs.max(1)),
            suspended_backoff_cap: Duration::from_secs(c.suspended_backoff_cap_secs.max(1)),
            suspend_retire_strikes: c.suspend_retire_strikes,
            empty_cooldown: Duration::from_secs(c.empty_response_cooldown_secs.max(1)),
            empty_window: Duration::from_secs(c.empty_response_window_secs.max(1)),
            empty_threshold: c.empty_response_threshold.max(1),
            max_failures: c.max_failures.max(1),
            quota_poll_enabled: c.quota_poll_enabled,
            max_switch_attempts: c.max_switch_attempts.max(1),
            queue_wait: Duration::from_millis(c.queue_wait_ms),
            // 钳到 ≤ RPM 窗口(60s):窗口滑出一格至多 60s,更大的预算是死重;且无界值
            // 会让选号阶段越过请求级重试硬截止(对抗审核 [高])。
            rpm_wait: Duration::from_millis(c.rpm_wait_ms).min(RPM_WINDOW),
            rate_limit_pace: Duration::from_millis(c.rate_limit_pace_ms),
            // 0 = 不熔断(默认):开了排队的号永远只节流,唯一能让它下线的是真被 suspend。
            rate_limit_pace_max_strikes: c.rate_limit_pace_max_strikes,
            tier_hold: Duration::from_millis(c.tier_hold_ms),
            tier_hold_window: Duration::from_millis(c.tier_hold_window_ms),
            warmup: WarmupTuning {
                enabled: c.warmup_enabled,
                phase1_hours: c.warmup_phase1_hours,
                // RPM 上限 clamp ≥1(与 Tuning 其它字段同哲学):0 = "一次都不许"会让
                // 一个笔误静默停掉所有新号;想停新号有 warmup_enabled 总开关。
                phase1_rpm: c.warmup_phase1_rpm.max(1),
                phase2_hours: c.warmup_phase2_hours,
                phase2_rpm: c.warmup_phase2_rpm.max(1),
                group_policies: Arc::new(c.warmup_group_policies.clone()),
                gp: gw_core::config::GooglePlanSchedulerConfig::default(),
            },
            algorithm: c.scheduler_algorithm.resolved(),
            ci: CiParams::from_config(c),
            codex_max_active_threads: c.codex_max_active_threads,
            codex_start_spacing: Duration::from_millis(c.codex_start_spacing_ms),
            codex_default_max_concurrency: c.codex_default_max_concurrency.max(1),
            codex_default_affinity_hold: Duration::from_millis(c.codex_default_affinity_hold_ms),
            codex_client_mode_policy: CodexClientModePolicy::SingleCli,
        }
    }
}

/// ksk_ 凭据失效类错误允许判死前的门槛:连续 ≥3 次且跨越 ≥10 分钟。
const API_KEY_INVALID_MIN_STREAK: u32 = 3;
const API_KEY_INVALID_MIN_SPAN: Duration = Duration::from_secs(10 * 60);
/// 未达判死门槛时每次凭据失效类错误后的短冷却:避免一个真坏的 key 在 10 分钟观察期里被连续派单、
/// 让每个请求都先失败再换号。到期自愈,不落库。
const API_KEY_INVALID_COOLDOWN: Duration = Duration::from_secs(3 * 60);

/// 账号被禁用/冷却的原因(决定自愈策略)。🟢 对齐 kiro.rs DisabledReason。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisabledReason {
    /// 连续 API 失败达阈值(全灭时可自愈重置)。
    TooManyFailures,
    /// 额度耗尽(QuotaExhausted,持久,不自动恢复)。上游没给重置时刻时用(Kiro 月度积分等)。
    QuotaExhausted,
    /// 额度**窗口**用完(5 小时 / 周):上游给了重置时刻,冷却到那时自动恢复。
    /// 2026-11-19:agy 号 5 小时窗口用完被打成永久的 `QuotaExhausted`,窗口重置后仍禁着。
    QuotaWindow,
    /// 429 限流,冷却到期自愈。
    RateLimited,
    /// 账号被上游临时封禁/暂停(TEMPORARILY_SUSPENDED),较长冷却到期自愈。
    /// 与 RateLimited 区分:冷却更长(别每 5min 重戳封禁号产生异常指纹)、面板标识不同。
    TemporarilySuspended,
    /// suspend 复活连续失败达阈值后**自动退役**(持久,不自动恢复;disabled=1 落库,
    /// 可后台手动恢复)。实测 suspend 号 0/35 恢复,周期性复活只会把客户原文反复泼向
    /// 死号、持续喂给上游风控跨账号关联证据。
    SuspendedRetired,
    /// Kiro 确认该账号掉模型权限，持久停用，等待管理员恢复。
    ModelRestricted,
    /// 空响应达阈值,冷却到期自愈。
    EmptyResponse,
    /// refresh_token 永久失效(invalid_grant),持久。
    InvalidRefreshToken,
    /// ksk_ API Key 凭据失效:只有主推理**连续 ≥3 次、跨越 ≥10 分钟**才判,持久。
    /// (ksk_ 没有 refresh_token,套用 `InvalidRefreshToken` 的理由本身就是错的。)
    InvalidApiKey,
    /// ksk_ 主推理返回凭据失效类错误但未达判死门槛:短冷却(`API_KEY_INVALID_COOLDOWN`),到期自愈。
    ApiKeyInvalidCooldown,
    /// 号级拒答冷却(2026-12-03):短时间内被上游拒答太多次,先歇一歇再用,到期自愈。
    /// Kiro 对拒答过多的号会收回模型 / 删号,但次数阈值未知(见 `gates::account_refusal`)。
    RefusalCooldown,
    /// Codex 静默降智自动冷却（命中 `sb_reasons="user_risk"` 或连续 0-reasoning 塌陷）。
    DegradedCooldown,
}

impl DisabledReason {
    /// 是否为可冷却自愈类(到期自动恢复)。其余为持久禁用(需人工/全灭自愈)。
    fn is_cooldown(self) -> bool {
        matches!(
            self,
            DisabledReason::RateLimited
                | DisabledReason::TemporarilySuspended
                | DisabledReason::EmptyResponse
                | DisabledReason::QuotaWindow
                | DisabledReason::RefusalCooldown
                | DisabledReason::DegradedCooldown
                | DisabledReason::ApiKeyInvalidCooldown
        )
    }
}

/// 排队位守卫:持有期间计入在途等待数,**Drop 即释放**。
/// 必须是 RAII —— 客户端中途断开会让整个 acquire future 被 drop,
/// 手写 decrement 在那条路径上不会执行,计数只涨不落,几分钟后队列就永久“满”了。
struct QueueSlot<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for QueueSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 该账号是否开启「排队等冷却」(`extra.queue_enabled == true`)。
///
/// **逐账号**而非全局:企业号的上游并发是跨租户共享的,429 是跟别人抢、等一下就有;
/// 而社交号的 429 往往伴随额度见底,等待只是把客户多挂几秒后照样报错。所以开关必须
/// 落到账号粒度,由运维按凭据类型决定,别一刀切。
fn queue_enabled(a: &Account) -> bool {
    a.extra
        .get("queue_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// 该账号的**每分钟调用上限**(`extra.rpm_limit`);`None` = 不限(默认,行为与本开关
/// 引入前逐字节相同)。`<= 0` 视为不限 —— 0 若当成"一次都不许"会让运维一个笔误
/// 静默停掉一个号,而"不限"是这个字段缺席时的既有语义。
///
/// **为什么必须有这个闸,而 `max_concurrency` 顶不上**:并发限的是"同时几个",
/// 不是"一分钟几个"。一个 `max_concurrency=2` 的号,每请求 ~14s,一分钟能轮转 8 轮 ——
/// 2026-08-09 线上实测单个付费号一分钟被打 16 次,全程并发从未越过 2。
///
/// **为什么不能等上游信号**:实测近 3 天 social(付费)号收到的 `RateLimited` = **0 次**、
/// `EmptyResponse` = **0 次**,却有 17 次 403 直接封禁(7 个号全灭)。Kiro 对这类号
/// 不发限流预警,第一个信号就是封号 —— 所有挂在"上游先给软信号"前提上的冷却参数
/// (`rate_limit_cooldown_secs`/`empty_response_*`)在它们身上**从不执行**。
/// 唯一能救的办法是我方主动定频。
///
/// 放 `extra` 而**不是** `SystemSettings`:后者在 2026-07-31 之前的镜像里带
/// `deny_unknown_fields`,加字段会让回滚变成全量 503(见 `gw_core::config` 的硬警告)。
/// 且 RPM 本就该按凭据类型分别设:付费 social 号保守,企业号可以不设。
fn rpm_limit(a: &Account) -> Option<u32> {
    a.extra
        .get("rpm_limit")
        .and_then(|v| v.as_i64())
        .filter(|n| *n > 0)
        .map(|n| n.min(u32::MAX as i64) as u32)
}

/// 改了就让该号已有「模型不可用」标记失效的 extra 字段。
///
/// 标记的含义是「这个号在**当前落点**上拿不到这个模型」。换了上游端点(比如降级 FREE 号
/// 从 runtime 换到老端点 q 后 opus 就能用),旧结论不再成立;不清的话号要再被挡最多 6 小时,
/// 而管理面说的是约 30 秒生效(2026-11-06 审查发现)。
const ROUTE_KEYS: [&str; 1] = [gw_kiro::ENDPOINT_KEY];

/// 两份 extra 在上游落点（`ROUTE_KEYS`）上是否不同。
/// null、空串与缺失视为同一个值(都是「默认」)。
fn route_changed(old: &Account, new: &Account) -> bool {
    let norm = |a: &Account, key: &str| {
        a.extra
            .get(key)
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
    };
    ROUTE_KEYS.iter().any(|k| norm(old, k) != norm(new, k))
}

/// 仅 `google-plan` 账号专用的出口代理 / 通道启停变更检测，不波及其他既有 provider。
fn google_plan_route_changed(old: &Account, new: &Account) -> bool {
    fn norm_str<'a>(a: &'a Account, key: &str) -> Option<&'a str> {
        a.extra
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }
    let norm_bool = |a: &Account, key: &str, default: bool| {
        a.extra
            .get(key)
            .and_then(|v| v.as_bool())
            .unwrap_or(default)
    };
    norm_str(old, "proxy") != norm_str(new, "proxy")
        || norm_str(old, "google_plan_proxy") != norm_str(new, "google_plan_proxy")
        || norm_bool(old, "agy_disabled", false) != norm_bool(new, "agy_disabled", false)
        || norm_bool(old, "google_plan_enabled", true)
            != norm_bool(new, "google_plan_enabled", true)
}

/// 账号级「中档优先」开关的键(`extra.preferred_load`,正数,单位 = 同时在跑的请求数)。
pub(crate) const PREFERRED_LOAD_KEY: &str = "preferred_load";

/// 不忙的中档号在给新会话找号时的排序值:排在任何组内优先级之前。
const PREFERRED_RANK: i64 = i64::MIN;

/// 「多忙」的统计窗口:最近这么久里的平均同时在跑数。
pub(crate) const BUSY_WINDOW: Duration = Duration::from_secs(120);

/// 该号的**中档目标负载**:号的忙碌度([`CredentialState::busy_level`])低于它时,**新会话**(本线程在
/// 记忆时长内没在任何号上跑过)越过所有层先给它;达到就退回它原本的组内优先级。
/// `None` = 没开(缺省 / 非正数 / 非有限数)。
///
/// 为什么不直接把号挂到高层(2026-11-04):高层只有它们几个活号时,每个新会话都先落到
/// 它们身上,老会话为保缓存在原号上排队 —— 用户说的「高优太卡」。
/// 为什么按负载而不按会话数(同日实测):按会话数封顶时名额几乎总被不说话的会话占满
/// (Claude Code 起标题、子任务这类附带请求各算一个会话、占 5 分钟),号平均只有
/// 0.3–0.6 个请求在跑;把名额从 3 调到 5,三个号的接单占比反而从 10% 掉到 7%。
/// 用户原话:「只关心号实际上有多忙」。
///
/// 只在代价指数算法([`AccountScheduler::select_ci`])里生效;旧算法 `affinity` 与
/// 代价指数退回旧循环那条路(`ci_fallbacks`)忽略它。
fn preferred_load(a: &Account) -> Option<f64> {
    a.extra
        .get(PREFERRED_LOAD_KEY)
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0.0)
}

/// 账号级「同时会话上限」的键(`extra.max_active_threads`,非负整数,0 = 该号不限)。
///
/// 只对开了会话上限的计价模型生效(agy,见 `cost_index::CostModel::thread_cap`)。写了就覆盖全局默认
/// `agy_max_active_threads`。走账号 extra 是为了**热调**:PATCH `extra_merge` 写进去,worker 30 秒
/// 同步就生效,不用重启;线上旧 router 收不了新的系统设置键,账号 extra 它照收(2026-12-11 用户:
/// 「把这个改成热设置,不然改一个参数就重启」)。
pub(crate) const MAX_ACTIVE_THREADS_KEY: &str = "max_active_threads";

fn account_thread_cap(a: &Account) -> Option<u32> {
    a.extra
        .get(MAX_ACTIVE_THREADS_KEY)
        .and_then(|v| v.as_u64())
        .map(|n| n.min(u64::from(u32::MAX)) as u32)
}


/// 第 k 次连续 suspend 的冷却时长:`base * 2^(k-1)` 封顶 cap,再叠 ±20% 抖动。
///
/// 抖动取账号 id + 档位的 FNV-1a 散列(与 `tier_held_total` 兼任确定性抖动源同理):
/// 同档不同号散到不同时刻,消除「整批死号同一秒复活、被一个请求
/// 挨个泼客户原文」的同步性;确定性同时让测试能断言区间。
fn suspended_backoff(tuning: &Tuning, account_id: &str, strikes: u32) -> Duration {
    let shift = strikes.saturating_sub(1).min(16);
    let base = tuning
        .suspended_cooldown
        .as_secs()
        .saturating_mul(1u64 << shift)
        .min(tuning.suspended_backoff_cap.as_secs());
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in account_id.as_bytes().iter().chain(strikes.to_be_bytes().iter()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let jitter_pct = (h % 41) as i64 - 20; // -20..=20
    // 下限 1s(与 Tuning 的 .max(1) 同口径):不另设更高地板,免得操作员显式配的
    // 小冷却被静默抬高(测试也依赖小冷却能快速复活)。
    let secs = (base as i64 * (100 + jitter_pct) / 100).max(1) as u64;
    Duration::from_secs(secs)
}

/// 墙钟 Unix 秒(retry_at 落库用;冷却计时本身仍用单调时钟 Instant)。
/// 额度窗口重置时刻 → 冷却时长。重置时刻在上限以内才算「窗口」,
/// 多留 [`QUOTA_WINDOW_MARGIN`] 防两边时钟差;已过期(时钟差)按余量短冷却;没给或远得离谱 → `None`
/// (按永久耗尽处理,与 Kiro 月度积分一致)。
fn quota_window_cooldown_with_max(
    resets_at: Option<i64>,
    now_unix: i64,
    max_window: Duration,
) -> Option<Duration> {
    let left = resets_at? - now_unix;
    if left > max_window.as_secs() as i64 {
        return None;
    }
    Some(Duration::from_secs(left.max(0) as u64) + QUOTA_WINDOW_MARGIN)
}

fn quota_window_cooldown(resets_at: Option<i64>, now_unix: i64) -> Option<Duration> {
    quota_window_cooldown_with_max(resets_at, now_unix, QUOTA_WINDOW_MAX)
}

fn quota_window_cooldown_for(
    provider: &str,
    resets_at: Option<i64>,
    now_unix: i64,
) -> Option<Duration> {
    let max_window = if provider == "google-plan" {
        GOOGLE_PLAN_QUOTA_WINDOW_MAX
    } else {
        QUOTA_WINDOW_MAX
    };
    quota_window_cooldown_with_max(resets_at, now_unix, max_window)
}

/// 额度窗口最长多久(周窗口 7 天,留 1 天余量)。
const QUOTA_WINDOW_MAX: Duration = Duration::from_secs(8 * 86_400);
/// `google-plan` 月度重置窗口上限(31 天月周期 + 1 天余量)。
const GOOGLE_PLAN_QUOTA_WINDOW_MAX: Duration = Duration::from_secs(32 * 86_400);
/// 冷却到重置时刻后再多等的余量。
const QUOTA_WINDOW_MARGIN: Duration = Duration::from_secs(60);

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Default)]
struct SharedRpmWindow {
    hits: std::collections::VecDeque<(Instant, u64)>,
    seq: u64,
}

struct ConcurrencyGateState {
    capacity: usize,
    active: usize,
}

/// 不可变 per-account 并发门控（H2）：容量升降时原地调整 `capacity`，
/// 绝不替换门控对象，彻底消除 `max_concurrency` 变更期间出现双倍并发槽或主/3P 跨轨脱节的问题。
struct ConcurrencyGate {
    state: Mutex<ConcurrencyGateState>,
}

struct ConcurrencyPermit {
    gate: Arc<ConcurrencyGate>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock();
        s.active = s.active.saturating_sub(1);
    }
}

impl ConcurrencyGate {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(ConcurrencyGateState {
                capacity: capacity.max(1),
                active: 0,
            }),
        }
    }

    fn available_permits(&self) -> usize {
        let s = self.state.lock();
        s.capacity.saturating_sub(s.active)
    }

    fn active(&self) -> usize {
        self.state.lock().active
    }

    fn set_capacity(&self, capacity: usize) {
        self.state.lock().capacity = capacity.max(1);
    }

    fn try_acquire_owned(self: Arc<Self>) -> Result<ConcurrencyPermit, ()> {
        let mut s = self.state.lock();
        if s.active >= s.capacity {
            return Err(());
        }
        s.active += 1;
        drop(s);
        Ok(ConcurrencyPermit { gate: self })
    }
}

struct SharedAccountLimit {
    gate: Arc<ConcurrencyGate>,
    rpm: Arc<Mutex<SharedRpmWindow>>,
}

/// 双通道共享的 per-account 并发门控与 RPM 滑动窗口（H2）：
/// 宿主 AGY 调度器与嵌入式 3P (`google-plan`) 调度器共享同一实例，
/// 防止同一 Google 账号在双通道并发叠加跑出 2× 并发与 2× RPM。
///
/// 锁顺序：`entries` → `SharedLaneLimits::slots`（仅在构造 / `sync_accounts_since` / `remove_account`），
/// 以及 `entries` → `CredentialState::rpm` / `ConcurrencyGate::state`；永不反向取锁，无死锁风险。
#[derive(Default)]
pub struct SharedLaneLimits {
    slots: Mutex<HashMap<String, SharedAccountLimit>>,
}

impl SharedLaneLimits {
    fn get_or_init(
        &self,
        account_id: &str,
        concurrency: usize,
    ) -> (Arc<ConcurrencyGate>, Arc<Mutex<SharedRpmWindow>>) {
        let mut slots = self.slots.lock();
        let slot = slots
            .entry(account_id.to_string())
            .or_insert_with(|| SharedAccountLimit {
                gate: Arc::new(ConcurrencyGate::new(concurrency)),
                rpm: Arc::new(Mutex::new(SharedRpmWindow::default())),
            });
        slot.gate.set_capacity(concurrency);
        (slot.gate.clone(), slot.rpm.clone())
    }

    fn sync_concurrency(&self, account_id: &str, concurrency: usize) -> Arc<ConcurrencyGate> {
        let mut slots = self.slots.lock();
        let slot = slots
            .entry(account_id.to_string())
            .or_insert_with(|| SharedAccountLimit {
                gate: Arc::new(ConcurrencyGate::new(concurrency)),
                rpm: Arc::new(Mutex::new(SharedRpmWindow::default())),
            });
        // 原地调整容量，绝不替换 Arc<ConcurrencyGate>：避免旧租约持有旧池导致超发。
        slot.gate.set_capacity(concurrency);
        slot.gate.clone()
    }

    fn prune_unused(&self, account_id: &str) {
        let mut slots = self.slots.lock();
        let unused = slots.get(account_id).is_some_and(|s| {
            Arc::strong_count(&s.gate) == 1 && Arc::strong_count(&s.rpm) == 1
        });
        if unused {
            slots.remove(account_id);
        }
    }
}

/// 将缺失键与 `Value::Null` 视为等价空值，避免 M1 `Value::Null` 语义分叉。
pub(super) fn extra_non_null<'a>(
    map: &'a BTreeMap<String, serde_json::Value>,
    key: &str,
) -> Option<&'a serde_json::Value> {
    map.get(key).filter(|v| !v.is_null())
}

/// 比较两份 `extra` 的根身份凭据（`ROOT_IDENTITY_CREDENTIAL_KEYS` ∪ `gw_core::account::ROOT_CREDENTIAL_EXTRA_KEYS`）
/// 是否发生变化，缺失键与 `Value::Null` 视为等价空值。
pub(super) fn root_identity_creds_differ(
    a: &BTreeMap<String, serde_json::Value>,
    b: &BTreeMap<String, serde_json::Value>,
) -> bool {
    gw_core::account::root_credentials_differ(a, b)
        || ROOT_IDENTITY_CREDENTIAL_KEYS
            .iter()
            .any(|k| extra_non_null(a, k) != extra_non_null(b, k))
}

/// Howard Hinnant 公历↔Unix 天数换算（零依赖，用于标准美/欧/澳夏令时判定）。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let d = i64::from(d);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn nth_sunday_day(year: i64, month: u32, nth: u32) -> i64 {
    let first = days_from_civil(year, month, 1);
    let wday = (first + 4).rem_euclid(7); // 0=Sun..6=Sat
    let offset_to_first_sun = (7 - wday) % 7;
    first + offset_to_first_sun + i64::from(nth.saturating_sub(1)) * 7
}

fn last_sunday_day(year: i64, month: u32) -> i64 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let last = days_from_civil(ny, nm, 1) - 1;
    let wday = (last + 4).rem_euclid(7);
    last - wday
}

/// 北美夏令时（3 月第 2 个周日当地 02:00 标准时 → 11 月第 1 个周日当地 02:00 夏令时）。
fn is_us_dst(now_unix: i64, std_offset_secs: i64) -> bool {
    let year = civil_from_days(now_unix.div_euclid(86_400)).0;
    let start_utc = nth_sunday_day(year, 3, 2) * 86_400 + 2 * 3600 - std_offset_secs;
    let end_utc = nth_sunday_day(year, 11, 1) * 86_400 + 3600 - std_offset_secs;
    now_unix >= start_utc && now_unix < end_utc
}

/// 欧洲夏令时（3 月最后一个周日 01:00 UTC → 10 月最后一个周日 01:00 UTC）。
fn is_eu_dst(now_unix: i64) -> bool {
    let year = civil_from_days(now_unix.div_euclid(86_400)).0;
    let start_utc = last_sunday_day(year, 3) * 86_400 + 3600;
    let end_utc = last_sunday_day(year, 10) * 86_400 + 3600;
    now_unix >= start_utc && now_unix < end_utc
}

/// 悉尼夏令时（10 月第 1 个周日 02:00 AEST → 次年 4 月第 1 个周日 02:00 AEST）。
fn is_au_sydney_dst(now_unix: i64) -> bool {
    let year = civil_from_days(now_unix.div_euclid(86_400)).0;
    let end_utc = nth_sunday_day(year, 4, 1) * 86_400 + 2 * 3600 - 10 * 3600;
    let start_utc = nth_sunday_day(year, 10, 1) * 86_400 + 2 * 3600 - 10 * 3600;
    now_unix < end_utc || now_unix >= start_utc
}

/// 奥克兰夏令时（9 月最后一个周日 02:00 NZST → 次年 4 月第 1 个周日 02:00 NZST）。
fn is_nz_dst(now_unix: i64) -> bool {
    let year = civil_from_days(now_unix.div_euclid(86_400)).0;
    let end_utc = nth_sunday_day(year, 4, 1) * 86_400 + 2 * 3600 - 12 * 3600;
    let start_utc = last_sunday_day(year, 9) * 86_400 + 2 * 3600 - 12 * 3600;
    now_unix < end_utc || now_unix >= start_utc
}

fn parse_timezone_offset_secs_at(raw: &str, now_unix: i64) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.eq_ignore_ascii_case("utc") || s.eq_ignore_ascii_case("gmt") || s.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let offset_part = s
        .strip_prefix("UTC")
        .or_else(|| s.strip_prefix("utc"))
        .or_else(|| s.strip_prefix("GMT"))
        .or_else(|| s.strip_prefix("gmt"))
        .unwrap_or(s);
    if let Some(sign) = offset_part.chars().next().filter(|&c| c == '+' || c == '-') {
        let mult: i64 = if sign == '+' { 1 } else { -1 };
        let body = &offset_part[1..];
        let (hh_str, mm_str) = match body.split_once(':') {
            Some((h, m)) => (h, m),
            None => (body, "0"),
        };
        if let (Ok(hh), Ok(mm)) = (hh_str.parse::<i64>(), mm_str.parse::<i64>()) {
            if (0..=14).contains(&hh) && (0..=59).contains(&mm) {
                return Some(mult * (hh * 3600 + mm * 60));
            }
        }
    }
    match s {
        "Asia/Shanghai" | "Asia/Hong_Kong" | "Asia/Taipei" | "Asia/Singapore" | "Asia/Macau" => Some(8 * 3600),
        "Asia/Tokyo" | "Asia/Seoul" => Some(9 * 3600),
        "Asia/Kolkata" | "Asia/Calcutta" => Some(5 * 3600 + 1800),
        "Asia/Dubai" => Some(4 * 3600),
        "Europe/Moscow" => Some(3 * 3600),
        "Europe/London" => Some(if is_eu_dst(now_unix) { 3600 } else { 0 }),
        "Europe/Berlin" | "Europe/Paris" | "Europe/Amsterdam" | "Europe/Madrid" | "Europe/Rome" | "Europe/Zurich" => {
            Some(if is_eu_dst(now_unix) { 2 * 3600 } else { 3600 })
        }
        "America/New_York" | "America/Toronto" | "US/Eastern" => {
            let std = -5 * 3600;
            Some(if is_us_dst(now_unix, std) { std + 3600 } else { std })
        }
        "America/Chicago" | "US/Central" => {
            let std = -6 * 3600;
            Some(if is_us_dst(now_unix, std) { std + 3600 } else { std })
        }
        "America/Denver" | "US/Mountain" => {
            let std = -7 * 3600;
            Some(if is_us_dst(now_unix, std) { std + 3600 } else { std })
        }
        "America/Los_Angeles" | "America/Vancouver" | "US/Pacific" => {
            let std = -8 * 3600;
            Some(if is_us_dst(now_unix, std) { std + 3600 } else { std })
        }
        "Australia/Sydney" => Some(if is_au_sydney_dst(now_unix) { 11 * 3600 } else { 10 * 3600 }),
        "Pacific/Auckland" => Some(if is_nz_dst(now_unix) { 13 * 3600 } else { 12 * 3600 }),
        _ => None,
    }
}

fn local_hour_for_account(account: &Account, now_unix: i64) -> u8 {
    let offset = account
        .extra_str("timezone")
        .and_then(|tz| parse_timezone_offset_secs_at(tz, now_unix))
        .or_else(|| {
            let global = gw_core::envnorm::current();
            parse_timezone_offset_secs_at(&global.timezone, now_unix)
        })
        // 与 EnvNormalizeConfig 默认值 `Asia/Singapore` 对齐，避免静默偏移 8 小时到 UTC。
        .unwrap_or(8 * 3600);
    ((now_unix.saturating_add(offset)).rem_euclid(86_400) / 3600) as u8
}

/// Phase 3.1：对 `google-plan` 账号池按 `SHA-256("gp-tenant-subset-v1\0" || tenant_key || "\0" || account_id)`
/// 计算确定性固定子集（前 `k` 个账号），防止单租户流量在全池 LRU 散射形成明显的多号共享指纹。
fn tenant_preferred_subset(
    universe: &[String],
    tenant_key: &str,
    k: usize,
) -> HashSet<String> {
    use sha2::Digest;
    if k == 0 || universe.len() <= k {
        return universe.iter().cloned().collect();
    }
    let mut ranked: Vec<([u8; 32], &String)> = universe
        .iter()
        .map(|id| {
            let mut h = sha2::Sha256::new();
            h.update(b"gp-tenant-subset-v1\0");
            h.update(tenant_key.as_bytes());
            h.update(b"\0");
            h.update(id.as_bytes());
            (h.finalize().into(), id)
        })
        .collect();
    ranked.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    ranked.into_iter().take(k).map(|(_, id)| id.clone()).collect()
}

/// 单账号运行态(并发槽 + 禁用/冷却 + LRU + 失败计数)。🟢 对齐 kiro.rs CredentialEntry。
/// 429 节流用的两个字段见 `paced_until` / `rate_limit_strikes`。
struct CredentialState {
    /// 账号配置(含 extra 凭证字段)。刷新后由调度器整体替换为带新 token 的副本。
    account: Arc<Account>,
    /// 单号并发上限门控(容量 = account.max_concurrency；双通道共享时指向 `SharedLaneLimits` 同一不可变门控)。
    semaphore: Arc<ConcurrencyGate>,
    /// **无视图时**的兜底排序(数值越小越优先);来自 account.extra.priority,缺省 100。
    ///
    /// ⚠️ 组内优先级的事实源是**成员边**(`account_groups.priority`),经 [`GroupView`]
    /// 按请求传入 —— 同一个号在 A 组可以是主力、在 B 组是兜底,这是本字段表达不了的。
    /// 生产路径每个请求都带分组,恒有视图;本字段只服务于未分组 key 与单元测试。
    default_rank: i64,
    /// 是否禁用(冷却中也算禁用,到期自愈)。
    disabled: bool,
    /// 禁用原因(决定自愈)。
    disabled_reason: Option<DisabledReason>,
    /// B11（对齐官方 `CachedAuth.permanent_refresh_failure`）：记录触发 `InvalidRefreshToken` 时的
    /// `refresh_token` 指纹，防止未换凭据时误点 `/reset` 立刻拿死 token 再撞一次 401。
    invalid_refresh_token_fp: Option<u64>,
    /// 最近一次从配置(DB)看到的 disabled 值。sync 只在**翻转**时动 runtime:
    /// 配置 false→false 不得反复清掉运行时冷却/封禁(admin 显式开关才算意图)。
    config_disabled: bool,
    /// 未落库的字段增量；每项保留首次基准和最新目标。
    pending_extra: gw_core::account::ExtraChanges,
    /// 本地修改或写确认都会递增，阻止较早读取的 DB 快照倒灌。
    extra_revision: u64,
    /// 冷却到期时刻(仅 cooldown 类有效);到点后选号前 sweep 自愈。
    disabled_until: Option<Instant>,
    /// 进入额度窗口冷却(`QuotaWindow`)的时刻。额度轮询只认**此后才发出**的查询结果来提前解除,
    /// 防止冷却前就在途的旧查询(还显示没用满)把刚用满的号放回去。
    quota_window_since: Option<Instant>,
    /// 连续 API 失败次数(成功清零;达 tuning.max_failures 禁用)。
    failure_count: u32,
    /// ksk_ 主推理凭据失效类错误的连续次数与首次时刻(成功即清零)。
    api_key_invalid_streak: u32,
    api_key_invalid_since: Option<Instant>,
    /// 会话亲和 LRU:最后被选中的时刻(选中即更新,新会话按"最久未用优先"分配)。
    last_selected_at: Option<Instant>,
    /// 空响应固定窗口起点(v58 阈值冷却)。
    /// **429 节流闸**(仅开了排队的号会被设置):在此时刻前不被选中,但**账号不下线**
    /// —— 与 `disabled` 的本质区别是它不进 `/health` 的禁用统计、不影响面板"正常"状态,
    /// 也不会让整组被判 `AllDisabled`。到点自动可选,即"保持一个频率访问"。
    paced_until: Option<Instant>,
    /// Phase 3.2：3P 账号随机起跑间隔截止时刻（`start_spacing_min_ms..=start_spacing_max_ms`）。
    gp_start_spaced_until: Option<Instant>,
    /// 连续 429 次数(成功一次即清零)。撞到熔断阈值就放弃节流、退回二值冷却,
    /// 防止上游真把这个号限死时我们无限定频硬撞(22 分钟送走 5 个号就是这么来的)。
    rate_limit_strikes: u32,
    /// 连续 suspend 次数(仅**复活后新世代的完整成功**才清零,见 report_success 的
    /// 世代与完整口径)。决定冷却退避倍数;达 `suspend_retire_strikes` 即自动退役。
    suspend_streak: u32,
    /// suspend 世代号:每次生命周期状态转换(suspend/复活观察/退役/清零)递增。
    /// lease 在选号时快照该值;旧世代的迟到上报(成功或失败)一律不得改写
    /// 新世代的生命周期状态——否则同一批在途请求里"先到的 suspend 计击、
    /// 迟到的成功又误清零",退避永远起不来。
    suspend_gen: u64,
    /// 复活观察期(半开):冷却到期后不直接满血回轮转,而是并发限 1 单飞,
    /// 直到一次完整成功(回满血)或再次失败(下一档退避/退役)。
    /// 没有它,冷却刚过的号会在第一个 403 返回前就被塞满 max_concurrency
    /// 个客户请求——复活瞬间的并发喷洒正是要消掉的东西。
    probation: bool,
    /// 本 entry 已知的库内生命周期 epoch(人工恢复会递增它)。持久化写带它做
    /// 条件更新;sync 对账发现库内更新时,采用库内真相重水合本 entry。
    persist_epoch: i64,
    /// 本 epoch 内已产生的转换序号(每次生命周期转换 +1 后随写入落库)。
    /// 条件写要求严格更大才生效,detached 即时写乱序不会回滚库内状态。
    persist_rev: i64,
    empty_window_start: Option<Instant>,
    /// 当前窗口内 empty 次数。
    empty_count_in_window: u32,
    /// RPM 滑动窗口(双通道共享时指向 `SharedLaneLimits` 同一窗口)。
    rpm: Arc<Mutex<SharedRpmWindow>>,
    /// 是否与其他通道共享 RPM 窗口（共享时即使本通道未设 RPM 上限也须记录每次选中，
    /// 以便对侧通道准确感知同一账号的总 RPM）。
    rpm_shared: bool,
    /// Phase 3.2：3P 账号 1 小时 / 24 小时请求上限滑动窗口（仅在对应 cap > 0 时记账）。
    hourly_hits: std::collections::VecDeque<Instant>,
    daily_hits: std::collections::VecDeque<Instant>,
    /// upstream_cut 滑窗(软冷却信号,见 [`AccountScheduler::report_upstream_cut`])。
    /// 有界:只保留窗口内的戳,且条数封顶 [`CUTS_CAP`]。懒清理,无后台任务。
    cuts: std::collections::VecDeque<Instant>,
    /// 软冷却截止时刻:期间该号**不接新会话**(已有亲和仍粘着;normal 全空时
    /// fail-open 仍可用,见 select_id 的 normal/draining 拆分)。
    drain_until: Option<Instant>,
    /// 连续网络失败次数(成功一次即清零),见 [`CredentialState::note_network_failure`]。
    net_fail_streak: u32,
    /// 本轮网络冷却已升到第几档(成功一次即清零)。
    net_cool_rounds: u32,
    /// 网络冷却到期时刻:到期前选号优先避开该号,见 [`AccountScheduler::net_cooled_to_avoid`]。
    net_cool_until: Option<Instant>,
    /// 上游显式过载(`Overloaded`)的时刻(升序,封顶 [`OVERLOADS_CAP`] 条)。只在开了过载避让
    /// 的 worker 上记,见 [`AccountScheduler::report_overload`];与 `cuts` 同代际,一起清。
    overloads: std::collections::VecDeque<Instant>,
    /// 软冷却代际:reset / 配置重启用 / 移除后重新加入时换发新号并清空
    /// cuts/drain_until。lease 选号时快照;迟到的旧代际上报一律丢弃,
    /// 防止老流的 Drop 把前兆记到「救回来」的新运行态上(codex 对抗评审#7)。
    epoch: u64,
    /// 根凭据世代号（H3）：仅在新建 / 根身份凭据变更 / 出口或通道路由变更 / disabled 翻转 /
    /// reset_account 时递增。短生命周期 AT 刷新不递增本世代，避免并发 `QuotaExhausted` /
    /// `RateLimited` / 5xx / `ModelNotAvailable` 被误丢弃或在途健康租约被误判失效。
    root_cred_gen: u64,
    /// 访问令牌世代号（H3）：每次 `root_cred_gen` 推进以及纯 AT 刷新时均递增，
    /// 专用于过滤已过时 AT 迟到的 `TokenInvalid` 上报。
    at_gen: u64,
    /// 最近一次 429 的时刻(最优控制调度器估 429 概率用;具备能力才记)。
    last_429_at: Option<Instant>,
    /// 最近一次**成功领到并发许可**(起跑)的时刻。个人号起跑间隔用;
    /// 与 `last_selected_at` 不同,后者在 try_lease 失败时也会被置位。
    last_start_at: Option<Instant>,
    /// 在途表:(登记号, 起跑时刻)。lease 里的 [`InflightGuard`] 在 Drop 时删掉自己那条。
    /// 独立的 `Arc<Mutex>`,不随并发上限变化换信号量而丢失;锁序 `entries → inflight`,
    /// Drop 只拿它自己的锁。
    inflight: Arc<Mutex<Vec<(u64, Instant)>>>,
    /// 最近跑完的请求 `(起跑, 结束)`,算忙碌度([`CredentialState::busy_level`])用。由 [`InflightGuard`]
    /// 在 Drop 时追加并顺手丢掉窗口外的旧条目;锁的规矩同 `inflight`(两把锁从不嵌套持有)。
    recent_done: Arc<Mutex<std::collections::VecDeque<(Instant, Instant)>>>,
    /// 此刻正为等这个号而睡眠的请求数(最优控制调度器排队估计用,RAII 维护)。
    ci_waiters: Arc<std::sync::atomic::AtomicU32>,
    /// Codex 活跃会话跟踪表（session_key → 最近访问时刻，用于 `codex_max_active_threads` 上限）。
    codex_threads: HashMap<String, Instant>,
    /// Codex 连续 0-reasoning 塌陷计数（effort >= medium 却产出 0 reasoning tokens）。
    degraded_zero_reasoning_streak: u32,
    /// Codex 安全缓冲实际触发（`sb_engaged > 0`）滑动窗口（容量 20；true = 命中安全缓冲扣留，false = 干净）。
    codex_watchlist_window: std::collections::VecDeque<bool>,
    /// Dario 按模型的明确额度窗口冷却截止时刻。
    quota_windows: HashMap<String, Instant>,
    /// 所属调度器的租约归还唤醒信号（Dario 锚定等待用）。
    anchor_ready: Arc<tokio::sync::Notify>,
}

/// 检查 Codex / Kilo 账号 `extra.rt_dead_fp` 是否与当前 `extra.refresh_token` 的 sha256-hex16 指纹匹配；
/// 匹配时返回对应的 `credential_refresh_token_fp`（u64）用于重水合 `InvalidRefreshToken` 锁存，
/// 防止 worker 重启或 `disabled: true -> false` 翻开后用同一条已吊销 RT 再次撞刷新端点。
fn codex_persisted_dead_rt_fp(account: &Account) -> Option<u64> {
    if !uses_dead_rt_latch(&account.provider) {
        return None;
    }
    let dead_fp = account
        .extra_str(super::RT_DEAD_FP_KEY)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let rt = account
        .extra_str("refresh_token")
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if super::rt_fingerprint(rt) == dead_fp {
        Some(gw_core::error::credential_refresh_token_fp(rt))
    } else {
        None
    }
}

/// 将携带匹配持久化/运行时 dead RT 指纹的 Codex 账号同步拉入 `InvalidRefreshToken` 禁用锁存态
/// （保留终态 `SuspendedRetired` 不被覆盖），确保“启用态 + 死 RT 锁存”路由黑洞永不成立。
fn apply_codex_dead_rt_latch(e: &mut CredentialState, dead_fp: u64) {
    e.invalid_refresh_token_fp = Some(dead_fp);
    if e.disabled_reason != Some(DisabledReason::SuspendedRetired) {
        e.disabled = true;
        e.disabled_reason = Some(DisabledReason::InvalidRefreshToken);
        e.disabled_until = None;
        e.quota_window_since = None;
    }
}

impl CredentialState {
    /// 记一次网络失败(号的出口代理断了、连不上上游),返回本次新进入的冷却时长。
    ///
    /// 连续 [`NET_COOL_THRESHOLD`] 次才冷却,单次抖动不算;到期后再失败直接进下一档
    /// (60s 起翻倍,封顶 [`NET_COOL_MAX`])。冷却期内的失败是同一次故障的在途回声,不续期、不升档。
    fn note_network_failure(&mut self, now: Instant) -> Option<Duration> {
        if self.net_cool_until.is_some_and(|t| now < t) {
            return None;
        }
        self.net_fail_streak = self.net_fail_streak.saturating_add(1);
        if self.net_cool_rounds == 0 && self.net_fail_streak < NET_COOL_THRESHOLD {
            return None;
        }
        let cool = NET_COOL_BASE
            .saturating_mul(1u32 << self.net_cool_rounds.min(16))
            .min(NET_COOL_MAX);
        self.net_cool_rounds = self.net_cool_rounds.saturating_add(1);
        self.net_cool_until = Some(now + cool);
        Some(cool)
    }

    /// 清网络冷却:该号成功过一次,或被人工重置 / 重新启用。
    fn clear_network_failure(&mut self) {
        self.net_fail_streak = 0;
        self.net_cool_rounds = 0;
        self.net_cool_until = None;
    }

    #[allow(dead_code)]
    fn new(account: Arc<Account>) -> Self {
        Self::new_with_codex_default_and_shared(account, 1, None)
    }

    fn new_with_codex_default(account: Arc<Account>, codex_default_conc: usize) -> Self {
        Self::new_with_codex_default_and_shared(account, codex_default_conc, None)
    }

    fn new_with_codex_default_and_shared(
        account: Arc<Account>,
        codex_default_conc: usize,
        shared: Option<&SharedLaneLimits>,
    ) -> Self {
        let concurrency = if account.provider == CODEX_PROVIDER && account.max_concurrency == 0 {
            codex_default_conc.max(1)
        } else {
            account.max_concurrency.max(1) as usize
        };
        let default_rank = account
            .extra
            .get("priority")
            .and_then(|v| v.as_i64())
            .unwrap_or(100);
        let (semaphore, rpm, rpm_shared) = match shared {
            Some(s) => {
                let (sem, rpm) = s.get_or_init(&account.account_id, concurrency);
                (sem, rpm, true)
            }
            None => (
                Arc::new(ConcurrencyGate::new(concurrency)),
                Arc::new(Mutex::new(SharedRpmWindow::default())),
                false,
            ),
        };
        let initial_gen = next_credential_gen();
        let persisted_dead_rt_fp = codex_persisted_dead_rt_fp(&account);
        if persisted_dead_rt_fp.is_some() {
            tracing::warn!(
                account = %account.account_id,
                "启动重水合: Codex refresh_token 匹配持久化 rt_dead_fp，锁定为 invalid_refresh_token"
            );
        }
        Self {
            semaphore,
            default_rank,
            disabled: account.disabled || persisted_dead_rt_fp.is_some(),
            config_disabled: account.disabled,
            pending_extra: Default::default(),
            extra_revision: 0,
            disabled_reason: persisted_dead_rt_fp.map(|_| DisabledReason::InvalidRefreshToken),
            invalid_refresh_token_fp: persisted_dead_rt_fp,
            disabled_until: None,
            quota_window_since: None,
            failure_count: 0,
            api_key_invalid_streak: 0,
            api_key_invalid_since: None,
            last_selected_at: None,
            paced_until: None,
            gp_start_spaced_until: None,
            rate_limit_strikes: 0,
            suspend_streak: 0,
            suspend_gen: 0,
            probation: false,
            persist_epoch: 0,
            persist_rev: 0,
            empty_window_start: None,
            empty_count_in_window: 0,
            rpm,
            rpm_shared,
            hourly_hits: std::collections::VecDeque::new(),
            daily_hits: std::collections::VecDeque::new(),
            cuts: std::collections::VecDeque::new(),
            drain_until: None,
            net_fail_streak: 0,
            net_cool_rounds: 0,
            net_cool_until: None,
            overloads: std::collections::VecDeque::new(),
            epoch: next_cut_epoch(),
            root_cred_gen: initial_gen,
            at_gen: initial_gen,
            last_429_at: None,
            last_start_at: None,
            inflight: Arc::new(Mutex::new(Vec::new())),
            recent_done: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            ci_waiters: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            codex_threads: HashMap::new(),
            degraded_zero_reasoning_streak: 0,
            codex_watchlist_window: std::collections::VecDeque::new(),
            quota_windows: HashMap::new(),
            anchor_ready: Arc::new(tokio::sync::Notify::new()),
            account,
        }
    }

    fn bump_root_cred(&mut self) {
        let g = next_credential_gen();
        self.root_cred_gen = g;
        self.at_gen = g;
    }

    fn bump_at_only(&mut self) {
        self.at_gen = next_credential_gen();
    }

    /// 号的**忙碌度** = max(最近 [`BUSY_WINDOW`] 内的平均同时在跑数, 此刻在途数)。
    ///
    /// - 平均数按「跑完的请求 + 还在跑的请求」落在窗口内的时长之和 ÷ 窗口长度算,
    ///   会话在两轮之间的空档自然不计 —— 安静的会话不占任何东西。
    /// - 取「此刻在途数」做下限:刚起跑的请求时长约为 0,不计下限的话一阵新会话会在
    ///   平均数涨起来之前全派过去。在途登记与选号在同一临界区,下一个新会话立刻看得见。
    /// - `inflight` 与 `recent_done` 两把锁先后各拿一次、从不嵌套(在途守卫 Drop 同样),不分配。
    fn busy_level(&self, now: Instant) -> f64 {
        let from = now.checked_sub(BUSY_WINDOW).unwrap_or(now);
        let overlap = |start: Instant, end: Instant| end.saturating_duration_since(start.max(from));
        let (live, live_busy) = {
            let list = self.inflight.lock();
            let busy: Duration = list.iter().map(|(_, start)| overlap(*start, now)).sum();
            (list.len(), busy)
        };
        let done_busy: Duration = self
            .recent_done
            .lock()
            .iter()
            .map(|&(start, end)| overlap(start, end.min(now)))
            .sum();
        ((live_busy + done_busy).as_secs_f64() / BUSY_WINDOW.as_secs_f64()).max(live as f64)
    }

    /// 中档号此刻是否还接新会话:开了 `preferred_load`、有空闲并发、最近一次请求没失败、
    /// 忙碌度低于目标。
    ///
    /// - 有空闲并发:目标设得比并发还大时,在途下限够不着目标,满载的号仍会被当成不忙,
    ///   新会话就会去排它的队(2026-11-04 审查)。
    /// - 最近一次没失败(`failure_count == 0`,服务端/网络类错误计数、成功即清零):
    ///   快速报错的号每次只占几毫秒,看起来永远不忙,会把新会话一个接一个吸过去全部失败
    ///   (同日审查)。这样一个坏号最多吃一条,等它在老会话上重新成功一次再恢复优先。
    fn takes_preferred_new_thread(&self, now: Instant) -> bool {
        preferred_load(&self.account).is_some_and(|target| {
            self.semaphore.available_permits() > 0
                && self.failure_count == 0
                && self.busy_level(now) < target
        })
    }

    /// 该号**此刻**的有效 RPM 上限:`extra.rpm_limit` 配置值与暖机上限取 **min**
    /// (暖机只收紧,绝不放宽账号已有的更严上限;两边都没有 = None 不限)。
    ///
    /// **所有** RPM 判定/记账点都必须走这里拿上限,不允许直接读 `rpm_limit(&account)`
    /// —— 否则暖机口径在不同调用点分叉(对抗审查红线)。
    ///
    /// `rank` 的口径取舍(与调度一致 = 成员边优先、缺省 extra.priority):
    /// - **有分组视图的调用点**(eligible_ids / tier_hold_wait / queue_tier_hold_wait /
    ///   select_id 预留 / queue_probe / note_upstream_call 追加调用准入)传
    ///   `rank_of(view, e)` —— 与选号分层同一个 rank,同一个号在不同组视图下暖机口径
    ///   跟随该视图的层。生产路径每请求都带视图。
    /// - **无视图的调用点**(queue_stats / status_snapshot / 人工探针的 note_upstream_call)
    ///   传 `default_rank`。后果与取舍:一个「成员边高优但 extra.priority 缺省 100」的号,
    ///   在无视图点会被当成低优 —— 表现为快照里显示出暖机阶段、探针被按低优准入。
    ///   这些点只影响观测与低频人工操作,真正的准入判定(有视图)不受影响,故接受。
    fn effective_rpm_limit(
        &self,
        rank: i64,
        w: &WarmupTuning,
        now_unix: i64,
        group: Option<&str>,
    ) -> Option<u32> {
        let configured = rpm_limit(&self.account);
        let warm = self.warmup_cap(rank, w, now_unix, group).map(|(_, cap)| cap);
        let base = match (configured, warm) {
            (Some(c), Some(h)) => Some(c.min(h)),
            (c, h) => c.or(h),
        };
        if self.account.provider == GOOGLE_PLAN_PROVIDER && w.gp.quiet_hours_enabled {
            let local_hour = local_hour_for_account(&self.account, now_unix);
            if w.gp.in_quiet_hours(local_hour) {
                if w.gp.quiet_hours_rpm == 0 {
                    return Some(0);
                }
                return Some(match base {
                    Some(b) => b.min(w.gp.quiet_hours_rpm),
                    None => w.gp.quiet_hours_rpm,
                });
            }
        }
        base
    }

    /// 暖机阶段(0 = 适应期,1 = 爬坡期);`None` = 不暖机(高优/毕业/未知号龄/开关关)。
    /// 状态快照用;口径同 [`Self::effective_rpm_limit`]。
    fn warmup_phase(
        &self,
        rank: i64,
        w: &WarmupTuning,
        now_unix: i64,
        group: Option<&str>,
    ) -> Option<u8> {
        self.warmup_cap(rank, w, now_unix, group).map(|(p, _)| p)
    }

    /// 本号的暖机阶段与上限。cursor / agy / codex 一律不暖机；
    /// `google-plan` 由 `SystemConfig::google_plan.warmup_enabled` 显式控制（Phase 3.2）。
    fn warmup_cap(
        &self,
        rank: i64,
        w: &WarmupTuning,
        now_unix: i64,
        group: Option<&str>,
    ) -> Option<(u8, u32)> {
        if matches!(
            self.account.provider.as_str(),
            CURSOR_PROVIDER | AGY_PROVIDER
        ) {
            return None;
        }
        if self.account.provider == GOOGLE_PLAN_PROVIDER {
            if !w.gp.warmup_enabled {
                return None;
            }
            return warmup_phase_cap(self.account.created_at, rank, w, now_unix, group);
        }
        warmup_phase_cap(self.account.created_at, rank, w, now_unix, group)
    }

    /// RPM 窗口内已用次数;顺带丢弃过期条目(懒清理,不需要后台任务)。
    /// 不设上限的号从不记账(见 rpm_note_selected),deque 为空,清理是 O(1)。
    fn rpm_used(&mut self, now: Instant) -> u32 {
        let mut w = self.rpm.lock();
        while let Some((front, _)) = w.hits.front() {
            if now.duration_since(*front) >= RPM_WINDOW {
                w.hits.pop_front();
            } else {
                break;
            }
        }
        w.hits.len() as u32
    }

    /// 该号此刻是否已打满 RPM 配额(`limit` = [`Self::effective_rpm_limit`] 的结果)。
    fn rpm_exhausted(&mut self, now: Instant, limit: Option<u32>) -> bool {
        match limit {
            None => false,
            Some(0) => true,
            Some(limit) => self.rpm_used(now) >= limit,
        }
    }

    /// 配额恢复一格的剩余时间(最老那条滑出窗口的时刻);没打满则 `None`。
    fn rpm_wait(&mut self, now: Instant, limit: Option<u32>) -> Option<Duration> {
        let limit = limit?;
        if limit == 0 {
            return Some(RPM_WINDOW);
        }
        let mut w = self.rpm.lock();
        while let Some((front, _)) = w.hits.front() {
            if now.duration_since(*front) >= RPM_WINDOW {
                w.hits.pop_front();
            } else {
                break;
            }
        }
        if (w.hits.len() as u32) < limit {
            return None;
        }
        let (front, _) = *w.hits.front()?;
        Some(RPM_WINDOW.saturating_sub(now.duration_since(front)))
    }

    /// 原子检查并预留一次 RPM 名额（H1 跨通道并发安全）：
    /// 在单次 `self.rpm.lock()` 内完成过期清理、配额校验与追加，彻底消除 AGY 与嵌入式 3P 之间
    /// 各自持有独立 `entries` 锁时的 check-then-append 竞态。
    ///
    /// - 未超限：`Ok(Some(handle))`（当设了上限或跨通道共享 RPM）或 `Ok(None)`；
    /// - 已超限：`Err(wait)`（不修改窗口）。
    fn try_reserve_rpm(&self, now: Instant, limit: Option<u32>) -> Result<Option<u64>, Duration> {
        if limit == Some(0) {
            return Err(RPM_WINDOW);
        }
        if limit.is_none() && !self.rpm_shared {
            return Ok(None);
        }
        let mut w = self.rpm.lock();
        while let Some((front, _)) = w.hits.front() {
            if now.duration_since(*front) >= RPM_WINDOW {
                w.hits.pop_front();
            } else {
                break;
            }
        }
        if let Some(lim) = limit {
            if (w.hits.len() as u32) >= lim {
                let wait = w
                    .hits
                    .front()
                    .map(|(front, _)| RPM_WINDOW.saturating_sub(now.duration_since(*front)))
                    .unwrap_or(RPM_WINDOW);
                return Err(wait);
            }
        }
        w.seq += 1;
        let handle = w.seq;
        w.hits.push_back((now, handle));
        Ok(Some(handle))
    }

    #[cfg(test)]
    fn rpm_note_selected(&mut self, now: Instant, limit: Option<u32>) -> Option<u64> {
        self.try_reserve_rpm(now, limit).ok().flatten()
    }

    /// Phase 3.2：检查 3P 账号的小时级/日级请求上限，超限时返回最早腾出一格的等待时长。
    fn gp_cap_wait(
        &mut self,
        now: Instant,
        gp: &gw_core::config::GooglePlanSchedulerConfig,
    ) -> Option<Duration> {
        if self.account.provider != GOOGLE_PLAN_PROVIDER {
            return None;
        }
        let mut wait: Option<Duration> = None;
        if gp.hourly_request_cap > 0 {
            const HOUR: Duration = Duration::from_secs(3600);
            while let Some(front) = self.hourly_hits.front() {
                if now.duration_since(*front) >= HOUR {
                    self.hourly_hits.pop_front();
                } else {
                    break;
                }
            }
            if (self.hourly_hits.len() as u32) >= gp.hourly_request_cap {
                let d = self
                    .hourly_hits
                    .front()
                    .map(|f| HOUR.saturating_sub(now.duration_since(*f)))
                    .unwrap_or(HOUR);
                wait = Some(wait.map_or(d, |w| w.max(d)));
            }
        }
        if gp.daily_request_cap > 0 {
            const DAY: Duration = Duration::from_secs(86_400);
            while let Some(front) = self.daily_hits.front() {
                if now.duration_since(*front) >= DAY {
                    self.daily_hits.pop_front();
                } else {
                    break;
                }
            }
            if (self.daily_hits.len() as u32) >= gp.daily_request_cap {
                let d = self
                    .daily_hits
                    .front()
                    .map(|f| DAY.saturating_sub(now.duration_since(*f)))
                    .unwrap_or(DAY);
                wait = Some(wait.map_or(d, |w| w.max(d)));
            }
        }
        wait
    }

    /// Phase 3.2：记录一次 3P 请求到小时/日滑窗（仅在对应 cap > 0 时记账）。
    fn note_gp_caps(
        &mut self,
        now: Instant,
        gp: &gw_core::config::GooglePlanSchedulerConfig,
    ) {
        if self.account.provider != GOOGLE_PLAN_PROVIDER {
            return;
        }
        if gp.hourly_request_cap > 0 {
            const HOUR: Duration = Duration::from_secs(3600);
            while self.hourly_hits.front().is_some_and(|f| now.duration_since(*f) >= HOUR) {
                self.hourly_hits.pop_front();
            }
            self.hourly_hits.push_back(now);
        }
        if gp.daily_request_cap > 0 {
            const DAY: Duration = Duration::from_secs(86_400);
            while self.daily_hits.front().is_some_and(|f| now.duration_since(*f) >= DAY) {
                self.daily_hits.pop_front();
            }
            self.daily_hits.push_back(now);
        }
    }

    /// Phase 3.2：为 3P 账号设置下一次允许起跑的随机节律时刻（`start_spacing_min_ms..=start_spacing_max_ms`）。
    fn note_gp_start_spacing(
        &mut self,
        now: Instant,
        gp: &gw_core::config::GooglePlanSchedulerConfig,
    ) {
        if self.account.provider != GOOGLE_PLAN_PROVIDER {
            return;
        }
        let (min_ms, max_ms) = gp.normalized_start_spacing_ms();
        if max_ms == 0 {
            return;
        }
        let spacing_ms = super::random_range_u64(min_ms, max_ms);
        if spacing_ms > 0 {
            self.gp_start_spaced_until = Some(now + Duration::from_millis(spacing_ms));
        }
    }

    /// 按**句柄**退还一次预留(选号成功但 `try_lease` 没拿到 permit → 没发出上游调用)。
    /// `None` = 预留时就没记账(不限速),直接 no-op。
    ///
    /// 精确删除自己那条,**不无脑 pop_back**:并发下 deque 尾部可能已是别人的真实调用,
    /// 退错等于替别人的超频开窗(对抗审查 [中])。找不到句柄(已被窗口懒清理)也 no-op。
    fn rpm_refund_latest(&mut self, handle: Option<u64>) {
        let Some(handle) = handle else { return };
        let mut w = self.rpm.lock();
        if let Some(pos) = w.hits.iter().position(|(_, h)| *h == handle) {
            w.hits.remove(pos);
        }
    }
}

/// 单账号运行态快照(worker /status → admin 账号页)。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountStatusSnapshot {
    pub account_id: String,
    pub priority: i64,
    pub disabled: bool,
    /// 禁用原因:rate_limited / empty_response / quota_exhausted /
    /// invalid_refresh_token / too_many_failures / config('' = 正常)。
    pub reason: String,
    /// 冷却剩余秒(仅冷却类 > 0)。
    pub cooldown_remaining_secs: u64,
    pub failure_count: u32,
    /// 当前空闲并发许可数(max_concurrency - 在途)。
    pub available_permits: usize,
    /// 本通道自身的实时在途请求数（不计入共享门控另一通道的占用，L3）。
    #[serde(skip)]
    pub in_flight: usize,
    pub max_concurrency: u32,
    /// 该号是否开了「排队等冷却」(`extra.queue_enabled`)。面板逐号展示 + 可开关。
    pub queue_enabled: bool,
    /// 中档目标负载(`extra.preferred_load`);`None` = 没开。见 [`preferred_load`]。
    pub preferred_load: Option<f64>,
    /// 此刻的忙碌度(见 [`CredentialState::busy_level`]):最近 2 分钟平均同时在跑数与此刻在途数取大。
    /// 与 `preferred_load` 对照即知它此刻是否还在接新会话。
    pub busy_level: f64,
    /// 近一个缓存 TTL 内以该号为家的会话(线程)数(只有最优控制调度器维护;agy 的会话上限按它算)。
    pub active_threads: u32,
    /// 该号生效的同时会话上限(账号 extra `max_active_threads` 优先,否则全局默认);0 = 不限 / 不适用。
    pub thread_cap: u32,
    /// 该号当前生效的**有效**每分钟上限:`extra.rpm_limit` 与暖机上限取 min
    /// (无视图快照按 default_rank 口径,见 effective_rpm_limit 注释);`None` = 不限。
    pub rpm_limit: Option<u32>,
    /// 滑动窗口内已用次数。运维据此判断「号是不是被自己的 RPM 闸卡住」——
    /// 否则面板上它显示"正常"却不吃流量,查不出原因。
    pub rpm_used: u32,
    /// 低优先新号暖机阶段:`None` = 不暖机(高优/已毕业/号龄未知/开关关),
    /// `Some(0)` = 适应期,`Some(1)` = 爬坡期。快照无视图,按 default_rank 口径。
    pub warmup_phase: Option<u8>,
    /// 连续 suspend 退避档位(0 = 无退避进度)。面板/排障据此区分
    /// "第一次被封"与"反复复活失败的将退役号"。
    pub suspend_streak: u32,
    /// 是否处于复活观察期(单飞):冷却刚过、等一次完整成功证明复活。
    pub probation: bool,
    /// 该号当前生效的 `(账号,模型)` 不可用标记(INVALID_MODEL_ID)。
    /// 账号整体状态正常但模型被逐一点名时(上游"半死":配额能读、模型全拒),
    /// 面板能直接看出来,而不是显示"正常"却不吃流量(2026-08-10 排障实录)。
    pub model_unavailable: Vec<ModelUnavailableMark>,
    /// 过载避让窗口内上游报过载的次数(没开避让的 worker 恒 0)。巡检据此看哪些是「热号」。
    pub recent_overloads: usize,
    /// 距这个号最近一次**真正起跑**(领到并发许可)过了多少秒;本进程启动后还没用过 = `None`。
    /// 后台配额轮询据此区分活跃号与闲置号(闲置号很少查,见 worker `quota_poll_due`)。
    pub idle_secs: Option<u64>,
    /// 运行时协议守卫拦截实况(如 agy-wire `-32042`/`-32043` 或 3P 协议守卫)。
    /// 不置 `disabled=true`、不计 `failure_count`,控制面恢复或下次成功后自动清除;
    /// 超过 [`GUARD_BLOCKED_TTL`] 无新命中亦自动过期。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard_blocked: Option<GuardBlockSnapshot>,
}

/// 单账号协议守卫拦截快照(经 `/health` → `/admin/api/accounts/runtime` 透出给面板)。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GuardBlockSnapshot {
    pub scope: String,
    pub code: String,
    pub field: String,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub hit_count: u64,
}

/// `mark_guard_blocked` 返回的结构化结果(供调用方决定是否发送去重通知)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardBlockEvent {
    pub scope: String,
    pub code: String,
    pub field: String,
    pub hit_count: u64,
    pub should_notify: bool,
}

#[derive(Debug, Clone)]
struct GuardBlockEntry {
    scope: String,
    code: String,
    field: String,
    first_seen_at: i64,
    last_seen_at: i64,
    last_seen_mono: Instant,
    hit_count: u64,
}

impl AccountStatusSnapshot {
    #[allow(dead_code)]
    pub(super) fn quota_window_reset_at(&self, now: i64) -> Option<i64> {
        if !self.disabled || self.reason != "quota_window" {
            return None;
        }
        Some(now + self.cooldown_remaining_secs as i64 - QUOTA_WINDOW_MARGIN.as_secs() as i64)
    }
}

/// 一条 `(账号,模型)` 不可用标记的对外快照(见 [`AccountScheduler::model_unavailable`])。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelUnavailableMark {
    /// 模型名;`prefix` 为 true 时是模型名前缀加 `*`(同一额度池的一组模型,如 `claude-*`)。
    pub model: String,
    /// 标记剩余存活秒数(到期自动重探)。
    pub remaining_secs: u64,
    /// 这条标记来自**独立额度池用完**且上游给了重置时刻(到点恢复),而不是「该号没有这个模型」。
    pub quota: bool,
    /// 这条标记只是号的模型目录**此刻暂缺**该模型(短存活期,几分钟后重探),不是「该号没有这个模型」。
    pub transient: bool,
    /// 这条标记按模型名前缀匹配(`model` 形如 `claude-*`),不是一个能直接请求的模型名。
    pub prefix: bool,
}

/// 标记表的键里「标的是哪个 / 哪些模型」那一半。
///
/// 前缀与完整模型名是两种键,不靠字符串里有没有 `*` 区分:客户端传来的模型名若恰好是
/// `claude-*`,既不能被当成前缀,也不能和真正的前缀标记落到同一个键上互相覆盖
/// (覆盖后要么整个额度池被提前放行,要么一个字面模型名的标记被放大成整池)。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum MarkKey {
    /// 完整模型名,要求完全相等(客户端请求里的原样字符串)。
    Exact(String),
    /// 模型名前缀(小写,不带 `*`),同一额度池的一组模型。
    Prefix(String),
}

impl MarkKey {
    /// 这个键是否盖住模型 `model`。
    fn covers(&self, model: &str) -> bool {
        match self {
            Self::Exact(m) => m == model,
            Self::Prefix(p) => model_has_prefix(model, p),
        }
    }

    /// 对外展示用的名字:前缀键加 `*`。
    fn label(&self) -> String {
        match self {
            Self::Exact(m) => m.clone(),
            Self::Prefix(p) => format!("{p}*"),
        }
    }
}

/// 标记表里的一条记录。
#[derive(Debug, Clone, Copy)]
struct ModelMark {
    /// 打标时刻。
    at: Instant,
    /// 明确的到期时刻:上游给了额度重置时刻时才有。没有 = 按固定存活期(`at + ttl`)到期。
    until: Option<Instant>,
    /// 短暂标记:号的模型目录此刻暂缺该模型(见 `UpstreamError::unavailable_ttl`),`until` 是短存活期。
    /// 它不顶掉任何还没到期的标记,任何正式标记都能顶掉它(见 [`put_mark`])。
    transient: bool,
}

impl ModelMark {
    /// 普通标记:按固定存活期到期。
    #[cfg(test)]
    fn plain(at: Instant) -> Self {
        Self { at, until: None, transient: false }
    }

    /// 在 `now` 这一刻还剩多久到期;已到期返回 `None`。
    fn remaining(&self, now: Instant, ttl: Duration) -> Option<Duration> {
        let left = self.until.unwrap_or(self.at + ttl).saturating_duration_since(now);
        (!left.is_zero()).then_some(left)
    }
}

/// 模型名是否以 `prefix` 开头。先去掉首尾空白和 `models/` 前缀,再忽略大小写比较 ——
/// 与 provider 归一化模型名的口径一致(如 gw-agy `normalize_model_id`:`models/` 区分大小写,
/// 其余转小写),客户端写 `Claude-Opus-5-5` 也算 `claude-` 一组。
fn model_has_prefix(model: &str, prefix: &str) -> bool {
    let m = model.trim();
    let m = m.strip_prefix("models/").unwrap_or(m).as_bytes();
    let p = prefix.as_bytes();
    m.len() >= p.len() && m[..p.len()].eq_ignore_ascii_case(p)
}

/// 往标记表写一条。同一个键上已有**还没到期**的旧标记时,按「谁带着上游给的明确重置时刻」合并:
/// - 两条都有明确时刻:留到期更晚的。同一个额度池有 5 小时与周两个窗口,并发请求的报错带着不同的
///   重置时刻乱序到达时,不能让到期早的把到期晚的覆盖掉(号会被提前放回去再撞一次)。
/// - 旧的有明确时刻、新的没有:留旧的。缺信息的不能顶掉有信息的(既不能把 5 天缩成固定存活期,
///   也不能把 2 小时拉长成固定存活期)。
/// - 新的有明确时刻、旧的没有:用新的。旧的截止时刻只是固定存活期的估计,不拿它和明确时刻比早晚。
/// - 都没有:用新的(与改动前一致,重新打标即刷新)。
///
/// 短暂标记(`transient`,目录暂缺)另算:它**不顶掉**任何还没到期的旧标记(免得把 6 小时的正式标记
/// 缩成几分钟);正式标记则总能顶掉还没到期的短暂标记(以正式结论为准)。
fn put_mark(
    marks: &mut HashMap<(String, MarkKey), ModelMark>,
    ttl: Duration,
    account_id: &str,
    key: MarkKey,
    mark: ModelMark,
) {
    let slot = (account_id.to_string(), key);
    if let Some(old) = marks.get(&slot) {
        let old_live = old.remaining(mark.at, ttl).is_some();
        let keep_old = old_live
            && if mark.transient {
                true
            } else if old.transient {
                false
            } else {
                match (old.until, mark.until) {
                    (Some(old_until), Some(new_until)) => old_until >= new_until,
                    (Some(_), None) => true,
                    (None, _) => false,
                }
            };
        if keep_old {
            return;
        }
    }
    marks.insert(slot, mark);
}

/// 全组的排队实况(面板展示用)。
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct QueueStats {
    /// 此刻正在排队等冷却的请求数。
    pub waiting: usize,
    /// 队列容量 = 已开排队**且当前可服务**的号的并发之和。跑干/禁用的不计。
    /// 这就是准入阈值:`waiting` 触到它,新请求立刻 503 而不是排进来陪跑。
    pub capacity: usize,
    /// 开了排队开关的号数(不论其当前是否可用)。
    pub enabled_accounts: usize,
    /// **累计**进过排队的请求数(worker 启动以来)。
    ///
    /// 为什么要它:`waiting` 是瞬时值,而排队只在「全组都不可用」时触发,面板上几乎恒为 0
    /// —— 准确但看不出机制到底有没有在工作。累计值才能回答"这个开关有没有救到人"。
    pub queued_total: u64,
    /// **累计**被节流吸收的 429 次数(worker 启动以来)。
    ///
    /// 节流那行日志是 `debug!`,线上 `RUST_LOG=info` 看不到 —— 这个计数是它唯一的可观测面。
    pub paced_total: u64,
    /// **累计**「降层前为高优先层等待」的次数(worker 启动以来)。
    ///
    /// 口径是**每次内部睡眠 +1**,不是每个请求 +1:一次 429 可以让几十个并发请求各自
    /// 等一轮,同一个请求也可能在预算内等多轮。所以它只能回答「这个开关有没有在工作、
    /// 强度如何」,**不能**和 `paced_total` 相减去推算"漏了多少量" —— 两者口径不同,
    /// 差值正负都没有意义。真要量化漏出,看 `request_logs` 里各优先层的请求占比。
    pub tier_held_total: u64,
    /// **累计**「为会话亲和 primary 让路」的次数(worker 启动以来)。口径同
    /// `tier_held_total`:**每次内部睡眠 +1**,不是每请求 +1。
    ///
    /// ⚠️ 只在**真的睡了**那条路径上 +1。「探测到 primary 已腾出 permit、直接摘掉 busy
    /// 重试」不计数(对抗评审 [低]):那条路没有等待,记进来会在高竞争时把等待次数
    /// 显著高估。它还兼任确定性抖动源,理由同 `tier_held_total`。
    pub affinity_held_total: u64,
    /// **累计**会话被迫改钉到别的账号的次数(worker 启动以来)。这是**换会话率的直接
    /// 代理指标** —— 每 +1 就意味着上游多看到一次「某账号恢复了一段它没创建过的历史」。
    /// 与 `affinity_held_total` 配合看:等待生效时前者涨、后者应当被压住。
    pub affinity_rebind_total: u64,
    /// **累计**溢出伙伴换人次数(worker 启动以来)。与 `affinity_rebind_total` 分开看:
    /// 前者是「主线搬家」(坏),后者是「并发溢出另找副号」(可接受,但也该少)。
    pub affinity_overflow_total: u64,
    /// **累计**「primary 与固定伙伴双双并发满,本轮临时选了第三个号」的次数
    /// (worker 启动以来)。这是「账号少 + 并发高」这条硬约束真正开始咬人的先行信号
    /// —— 2026-08-14 实测触发面 **0/224 会话**(峰值在途并发 13 / 总槽位 36),
    /// 它一开始涨就该补号了。
    ///
    /// ⚠️ **口径**(对抗评审第四、五轮反复点名):它只数**一种**第三号来源 ——
    /// 「当前两个槽位双双并发满」。**它不是「会话触达过几个账号」**,两个方向都不准:
    ///
    /// 偏高(同一事件重复计):
    /// - 口径同 `tier_held_total`,每次事件 +1、**不是每请求 +1**
    ///   (一个请求的重试循环会多次走到这里);
    /// - 选出来之后 `try_lease` 仍可能失败,那次第三个号并没被真正用上;
    /// - `busy` 的含义是「本请求此前抢 permit 失败过」而非「此刻仍忙」,
    ///   伙伴可能已经腾出来了却仍记一次。
    ///
    /// 偏低(**真实的第三个号数不到**):
    /// - 伙伴**真失效**被换成新号(`affinity_overflow_total`)、primary 真失效被改钉
    ///   (`affinity_rebind_total`),这两条路上会话都确实多触达了一个身份,
    ///   但本计数器**不涨** —— `AffinityEntry` 只存当前两个槽位,没有历史触达集合。
    ///
    /// 所以:**当趋势信号用(0 → 非 0 = 并发开始压不住了,该补号),别当台账。**
    /// 要「一个会话到底触达了几个账号」,只能从 `request_logs` 按未加盐逻辑会话键重算
    /// (脚本 hopnow.py);三个计数器合起来也替代不了它。
    pub affinity_spill_total: u64,
    /// 最优控制调度器(worker 启动以来累计,仅观测):选号决策数。
    pub ci_decisions: u64,
    /// 其中选中了本线程仍热的号。
    pub ci_warm: u64,
    /// 其中线程在任何号上都没有记录(首轮 / 超过记忆时长)而去了陌生号。
    pub ci_cold_new: u64,
    /// 其中回到线程跑过、但已过缓存 TTL 的「老家」(仍有约三分之一能命中,见 `cost_index::WARMTH_CURVE`)。
    pub ci_stale: u64,
    /// 其中线程在某号上有记录、但比较代价后去了陌生号(老家要等太久 / 限流风险太高)。
    /// 这是「省不下来的换号」,与旧版的 `affinity_*` 换号计数对照着看。
    pub ci_cold_move: u64,
    /// 为等热号(或最优号)睡眠的次数(每次切片 +1,不是每请求 +1)与总毫秒。
    pub ci_waits: u64,
    pub ci_wait_ms: u64,
    /// 等待预算用完仍无可立刻起跑的号、或无候选,退回旧版循环的次数。
    pub ci_fallbacks: u64,
    /// 线程热度表当前条目数。
    pub ci_threads: usize,
    /// 每号会话上限(agy):新会话因所有号都满而排队的次数(每次切片 +1)与最终报繁忙的次数。
    pub ci_thread_cap_waits: u64,
    pub ci_thread_cap_rejects: u64,
    /// 每号会话上限(codex):新会话因全部合格号已达 `codex_max_active_threads` 而被拒的次数。
    pub codex_thread_cap_rejects: u64,
}

/// `acknowledge_extra_outcome` 的结构化回执：区分纯 AT 冲突与根身份凭据轮换，
/// 确保仅在真实根凭据轮换时触发 provider 侧单号协议守卫与目录缓存清理。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AckExtraOutcome {
    pub conflict_or_rotated: bool,
    pub root_cred_changed: bool,
}

/// [`AccountScheduler::sync_accounts`] 的变更统计(日志与缓存失效用)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    pub added: usize,
    pub removed: usize,
    /// 本次同步中认证凭据发生变化的账号 ID（含根凭据轮换与纯 AT 刷新，用于失效配额缓存与拒刷冷却）。
    pub credentials_changed: Vec<String>,
    /// 本次同步中**根身份凭据**（`refresh_token`/`dpop_key`/`auth_issued_at` 等）发生变化的账号 ID，
    /// 绝不含常规短效 `access_token` 刷新（防止常规刷新误解单号协议守卫或清空伴随状态）。
    pub root_credentials_changed: Vec<String>,
}

/// 老会话「向上迁移」去抖窗口:一次跨层迁回高层后,距上次迁移不足此窗口不再迁。
/// 把跨层横跳频率硬上限到每会话 ≤1 次/窗口——防止高层在饱和线附近抖动时,会话被
/// 「上迁 → 瞬时挤下 → 上迁」反复拉扯(重演 v52 橡皮筋 cache 崩,见 affinity-rubber-band-v52)。
/// 被挤下的那段时间会话稳定服务于低层(缓存热),窗口过后才再尝试回高层。
const MIGRATE_UP_DEBOUNCE: Duration = Duration::from_secs(60);

/// 「降层前先等」的单次睡眠下限,同时也是**是否还值得等**的门槛:剩余预算不足它就
/// 直接降层。有下限是为了保证循环推进(不空转);把它同时当门槛,是为了让实际等待
/// 永远不越过配置的 `tier_hold_ms` —— 否则「先裁到剩余预算、再取 max(下限)」会在
/// 预算尾部系统性超发。
const MIN_TIER_HOLD: Duration = Duration::from_millis(10);

/// 亲和粘性等待的单次睡眠下限。比 [`MIN_TIER_HOLD`] 大一档:等的是**并发许可**
/// (一次上游流结束的量级),10ms 粒度只会空转唤醒;25ms 让一秒内至多轮询 40 次。
const MIN_AFFINITY_HOLD: Duration = Duration::from_millis(25);

/// 睡前重算「距请求级绝对截止还剩多少」。
///
/// 循环开头算的 `budget_cap` 到真正 sleep 时可能已经**过期**(中间夹着持锁探测、
/// 队列准入等步骤,对抗评审第二轮 [中])。而某些分支的睡眠有**下限**
/// (RPM/排队 10ms、tier_hold 是 `MIN_TIER_HOLD`),下限抬完若不再收口,
/// 就会在只剩 3ms 时睡满 10ms —— 累加起来同样能越过调用方的 180s 硬线。
/// 所有 `sleep` 一律 `.min(deadline_left(deadline))` 收尾。
/// `None` = 不设截止 → `Duration::MAX`,不产生任何约束。
fn deadline_left(deadline: Option<Instant>) -> Duration {
    deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()))
}

/// RPM 滑动窗口长度。见 [`rpm_limit`] 与 [`CredentialState::rpm_hits`]。
const RPM_WINDOW: Duration = Duration::from_secs(60);

/// 同时在「等 RPM 窗口腾名额」的请求数上限。超出即快速失败(AllRpmLimited),
/// 不挂连接陪跑(见 [`AccountScheduler::rpm_waiting`])。
const MAX_RPM_WAITERS: usize = 64;

/// RPM 等待者名额的 RAII 句柄:Drop 归还,取消/超时/报错路径都不漏。
struct RpmWaiterGuard<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> RpmWaiterGuard<'a> {
    /// 抢到名额返回 Some;已达 [`MAX_RPM_WAITERS`] 返回 None(调用方快速失败)。
    fn acquire(counter: &'a std::sync::atomic::AtomicUsize) -> Option<Self> {
        use std::sync::atomic::Ordering::Relaxed;
        let n = counter.fetch_add(1, Relaxed);
        if n >= MAX_RPM_WAITERS {
            counter.fetch_sub(1, Relaxed);
            return None;
        }
        Some(Self(counter))
    }
}

impl Drop for RpmWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// RPM 等待分支的预算:`queue_wait` 与 `rpm_wait` 取大后再钳到 RPM 窗口(复审 [中]:
/// `queue_wait` 配成 120s 时,纯 RPM 等待不该跟着超 60s —— 窗口滑出一格至多 60s,
/// 超出部分是纯死等)。冷却等待(queue_probe 分支)仍用完整 `queue_wait`,不受影响。
fn rpm_wait_budget(queue_wait: Duration, rpm_wait: Duration) -> Duration {
    queue_wait.max(rpm_wait).min(RPM_WINDOW)
}

/// `(账号, 模型)` 不可用标记(INVALID_MODEL_ID)的存活时长:到期后重新放行该号服务该
/// 模型(重探一次)。AWS 把新模型滚动到该区域后自动恢复;重探即使仍不支持也只失败 1 次
/// 即再标记,代价极小。6h 足够低频重探又不长期误锁。
///
/// 这是**默认值**;实际用热设置 `model_unavailable_ttl_secs`(2026-12-03 起,存在
/// [`AccountScheduler::model_unavailable_ttl_secs`] 原子量里,选号热路径不取 tuning 锁)。
#[cfg(test)]
const MODEL_UNAVAILABLE_TTL: Duration = Duration::from_secs(6 * 3600);
/// 热设置下限:太短等于不标记,每次都会再撞一次不可用的号。
const MODEL_UNAVAILABLE_TTL_MIN_SECS: u64 = 60;

fn clamp_model_ttl(secs: u64) -> u64 {
    secs.max(MODEL_UNAVAILABLE_TTL_MIN_SECS)
}

/// 协议守卫拦截标记的陈旧过期时长:15 分钟内无新命中则从运行态快照自动消退,
/// 避免空闲已恢复账号永久挂着旧拦截标记。
const GUARD_BLOCKED_TTL: Duration = Duration::from_secs(15 * 60);

/// 协议守卫告警通知的去重冷却:同一 `(subject, code, field)` 60 分钟内只推一次,
/// 防止高频并发重试刷爆通知通道。
const GUARD_NOTIFY_COOLDOWN: Duration = Duration::from_secs(60 * 60);

/// 从协议守卫报错文本中提取 `(scope, code, field)`。
/// 优先解析 `guard_blocked:` 后的结构化键值(避开前置诊断里的 `code=-32042`),
/// 格式变化时回落到安全默认值,绝不透出敏感原文。
pub fn parse_guard_blocked_detail(message: &str) -> (String, String, String) {
    let tail = message
        .split_once("guard_blocked:")
        .map(|(_, rhs)| rhs)
        .unwrap_or(message);
    let mut scope: Option<String> = None;
    let mut code: Option<String> = None;
    let mut field: Option<String> = None;
    let sanitize = |raw: &str| -> Option<String> {
        let cleaned = raw.trim_matches(|c: char| matches!(c, ',' | ')' | ';' | '"' | '\''));
        if cleaned.is_empty()
            || cleaned.len() > 128
            || cleaned.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return None;
        }
        Some(cleaned.to_string())
    };
    for tok in tail.split_whitespace() {
        if let Some(v) = tok.strip_prefix("scope=") {
            if scope.is_none() {
                scope = sanitize(v);
            }
        } else if let Some(v) = tok.strip_prefix("code=") {
            if code.is_none() {
                code = sanitize(v);
            }
        } else if let Some(v) = tok.strip_prefix("field=") {
            if field.is_none() {
                field = sanitize(v);
            }
        }
    }
    (
        scope.unwrap_or_else(|| "account".to_string()),
        code.unwrap_or_else(|| "guard_blocked".to_string()),
        field.unwrap_or_else(|| "unknown".to_string()),
    )
}

/// 模型级过载窗口时长。收到显式 `MODEL_TEMPORARILY_UNAVAILABLE` 后的这段时间内,
/// 该模型的通用 5xx 也按过载处理(见 `AccountScheduler::model_overloaded`)。
///
/// 取 60s 的依据:2026-07-25 实测事故是**分钟级**成簇的(35 个有 5xx 的分钟里 19 个两种
/// 报文并存),60s 刚好覆盖一簇。取太长会把上游真内部错误也长期误判成过载;取太短
/// (如 5s)则簇内空隙就漏掉,退回逐个禁号。
const MODEL_OVERLOAD_WINDOW: Duration = Duration::from_secs(60);

/// upstream_cut 滑窗条数硬上限(个位数):窗口剪枝之外的第二道有界护栏。
const CUTS_CAP: usize = 8;

/// 每号保留的过载时刻条数上限。选号只关心「窗口内有没有、有几次」,32 足够分档。
const OVERLOADS_CAP: usize = 32;

/// 软冷却代际发号器(进程内单调递增)。新 entry、reset、配置重启用都取新号:
/// 「移除再加入」会得到全新 entry,若代际从 0 重启,旧 lease 的快照就可能撞上
/// 新 entry 的代际,把老流迟到的 upstream_cut 记到新运行态(codex 对抗评审#7)。
static CUT_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_cut_epoch() -> u64 {
    CUT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 凭据世代发号器(进程内单调递增)。新 entry、sync_accounts 凭据变更、reset_account、
/// 或 DB 凭据冲突时均换发新号，防止旧 RT 刷新失败（invalid_grant）迟到误杀刚续签的新凭据。
static CREDENTIAL_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_credential_gen() -> u64 {
    CREDENTIAL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 连续多少次网络失败后避开该号。
const NET_COOL_THRESHOLD: u32 = 2;
/// 网络冷却第一档时长,之后每档翻倍。
const NET_COOL_BASE: Duration = Duration::from_secs(60);
/// 网络冷却单档上限。
const NET_COOL_MAX: Duration = Duration::from_secs(600);

/// draining 软冷却参数(env OnceLock,对齐 KIRO_MIN_THINKING_BUDGET 模式)。
///
/// **不进 SystemSettings**:旧镜像对设置项 deny_unknown_fields,加字段会让回滚
/// 旧镜像时全量 503(仓库既有硬警告)。非法/0/负值 → warn + 默认值(fail-open,
/// 绝不能把坏配置解释成"立即冷却",codex 对抗评审#6 边界)。
#[derive(Clone, Copy)]
struct DrainTuning {
    /// upstream_cut 滑窗长度(默认 600s)。
    window: Duration,
    /// 窗口内达此次数进 draining(默认 2)。
    threshold: u32,
    /// 单次 draining 时长(默认 1500s;使用时 clamp 到 ≤ 亲和 TTL)。
    secs: Duration,
}

fn drain_tuning() -> DrainTuning {
    static V: std::sync::OnceLock<DrainTuning> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        fn env_secs(name: &str, default: u64) -> u64 {
            match std::env::var(name).ok().map(|s| s.trim().parse::<u64>()) {
                Some(Ok(v)) if v > 0 => v,
                Some(_) => {
                    tracing::warn!("{name} 非法/非正,回退默认值 {default}");
                    default
                }
                None => default,
            }
        }
        DrainTuning {
            window: Duration::from_secs(env_secs("KIRO_DRAIN_WINDOW_SECS", 600)),
            threshold: env_secs("KIRO_DRAIN_THRESHOLD", 2) as u32,
            secs: Duration::from_secs(env_secs("KIRO_DRAIN_SECS", 1500)),
        }
    })
}

/// 会话亲和记录:session_key → 当前 primary 账号(带 TTL 淘汰)。
/// v52:只留 primary + last_access,删 alt/streak(「落在哪个号就认哪个号」)。
#[derive(Clone)]
struct AffinityEntry {
    /// 当前主账号 id(迁移后即更新,不回弹)。
    primary: String,
    /// **溢出伙伴**:primary 仅因并发满而暂时取不到号时顶上的固定副号。
    ///
    /// 为什么需要:一个客户端会话会并发发多条请求(subagent / 并行工具调用),
    /// 必然溢出 `max_concurrency`。改这条之前,溢出会走「改选并**当场转正**」——
    /// 一次并发冲突就把**整条会话**搬到新号上,主线跟着搬家,上游那边多一个
    /// 「陌生号收到一段它没见过的长历史」。
    ///
    /// 现在:溢出**不顶替 primary**,而是固定落到同一个伙伴号上。于是一个会话
    /// 触达的账号数从「随冲突次数增长」压到 **2**,且主线永不搬家。
    /// 伙伴自己也不可用时才临时另选(不记忆),primary 真失效时连同伙伴一起作废。
    overflow: Option<String>,
    /// 最后访问时刻(TTL 淘汰用)。
    last_access: Instant,
    /// 上次「向上迁移」时刻(去抖用;None=从未迁移)。见 [`MIGRATE_UP_DEBOUNCE`]。
    last_upgrade: Option<Instant>,
}

/// 一次成功选号的租约:选中的账号 + 并发许可(持有期间占用并发槽,Drop 即释放)。
pub struct AccountLease {
    /// 选中账号(已确保未禁用;token 有效性由 worker 的 ensure_credentialed 兜底)。
    pub account: Arc<Account>,
    /// 并发许可:持有到响应流结束;Drop 自动归还门控计数。
    _permit: ConcurrencyPermit,
    /// 选号时刻的 suspend 世代快照。成功/失败上报随身携带,调度器据此丢弃
    /// 旧世代的迟到上报(见 [`CredentialState::suspend_gen`])。
    pub suspend_gen: u64,
    /// 选号时刻的软冷却代际快照。upstream_cut 上报随身携带,代际不符即丢弃
    /// (见 [`CredentialState::epoch`] 与 [`AccountScheduler::report_upstream_cut`])。
    pub cut_epoch: u64,
    /// 选号时刻的根凭据世代快照（H3）：`is_lease_still_valid` 及非 `TokenInvalid` 失败上报均以此为准。
    pub credential_gen: u64,
    /// 选号时刻的访问令牌世代快照（H3）：仅用于过滤已过时 AT 的迟到 `TokenInvalid` 上报。
    pub at_gen: u64,
    /// 起跑时刻(领到并发许可的时刻)。线程热度与耗时估计用。
    pub leased_at: Instant,
    /// 调度钉号键(会话 + 线程),由 [`AccountScheduler::acquire_with_hints`] 填入;
    /// 收尾时凭它回写热度(见 [`AccountScheduler::note_thread_usage`])。
    pub pin_key: Option<Arc<str>>,
    /// 在途登记,Drop 即注销。
    _inflight: InflightGuard,
}

/// 在途登记号发号器(进程内单调递增)。
static INFLIGHT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Dario 会话锚点:一次会话始终锚定在同一个账号上,不因短时 429 或并发满换号。
struct DarioAnchor {
    primary: String,
    last_access: Instant,
    quota_move_after: Option<Instant>,
}

const DARIO_ANCHOR_CAP: usize = 16_384;
pub(super) const DARIO_WAIT_SEGMENT: Duration = Duration::from_secs(60);
const DARIO_QUOTA_SWITCH_WAIT: Duration = Duration::from_secs(60);

enum AnchorWait {
    Ready,
    For(Duration),
    Fail,
}

/// 在途登记的 RAII 句柄:lease 持有,Drop 时从该号的在途表里删掉自己。
/// ⚠️ Drop 只拿在途表自己的锁,**绝不碰 `entries`**(parking_lot 不可重入,而 lease
/// 可能在持有 `entries` 的代码路径上被丢弃)。
struct InflightGuard {
    list: Arc<Mutex<Vec<(u64, Instant)>>>,
    done: Arc<Mutex<std::collections::VecDeque<(Instant, Instant)>>>,
    id: u64,
    ready: Arc<tokio::sync::Notify>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let id = self.id;
        // 先放开在途表的锁再拿 recent_done 的锁:两把锁从不嵌套持有。
        let started = {
            let mut list = self.list.lock();
            let pos = list.iter().position(|(i, _)| *i == id);
            pos.map(|p| list.remove(p).1)
        };
        if let Some(start) = started {
            let now = Instant::now();
            let mut done = self.done.lock();
            done.push_back((start, now));
            let from = now.checked_sub(BUSY_WINDOW).unwrap_or(now);
            while done.front().is_some_and(|(_, end)| *end < from) {
                done.pop_front();
            }
        }
        // _permit 在 _inflight 之前析构，唤醒时并发许可已经归还。
        self.ready.notify_waiters();
    }
}

/// 最优控制调度器的等待者登记(RAII):持有期间计入该号的 `ci_waiters`。
/// 取号 future 被取消(客户端断开)时随之 Drop,计数不会只涨不落。
struct CiWaiterGuard(Arc<std::sync::atomic::AtomicU32>);

impl CiWaiterGuard {
    fn new(counter: Arc<std::sync::atomic::AtomicU32>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for CiWaiterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 软 OS 亲和偏好（仅用于 Codex Desktop 新会话/改选选号时的优先级偏好，绝不硬排除可用号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "codex"), allow(dead_code))]
pub enum PreferredOs {
    /// Windows Desktop 请求：优先 Windows 身份号 → 回退 macOS → 回退任意可用号。
    Windows,
    /// macOS Desktop 请求：优先 macOS 身份号 → 回退 Windows → 回退任意可用号。
    MacOs,
    /// 未能判别具体桌面 OS 的 Codex Desktop 请求：优先专职 Desktop 桌面号 → 再回退任意桌面 OS / 任意号。
    DesktopAny,
    /// Codex CLI / OpenCode 请求：优先 CLI / 动态模式号，避免挤占专职 Desktop 号（全忙时无损借用）。
    Cli,
}

/// 最优控制调度器的选号提示(调用方按请求算好传入;全 `None`/0 时退化为无热度信息)。
#[derive(Debug, Clone, Copy, Default)]
pub struct PickHints<'a> {
    /// 调度钉号键(会话 + 线程)。只要调度器具备能力,两种算法下都会据此维护热度表
    /// (切换算法时不会一波冷启动),旧版的决策本身不读它。
    pub pin_key: Option<&'a str>,
    /// 本请求输入 token 的粗估(兜底;该线程有实测值时取两者较大)。
    pub input_tokens_est: u64,
    /// 为等热号最多等到何时(从请求开始算,跨重试不叠加)。`None` = 从本次取号起算 `max_wait`。
    pub ci_wait_deadline: Option<Instant>,
    /// 软 OS 亲和偏好（仅 Codex Desktop 请求设置；CLI / OpenCode 恒为 `None`，自由使用全部账号）。
    pub preferred_os: Option<PreferredOs>,
    /// Phase 3.1：租户/客户键（用于 `google-plan` 一致性哈希账号子集粘性，`None` 表示不启用子集限制）。
    pub tenant_key: Option<&'a str>,
    /// Delta H3：当本次选号受限于单个优先级层或主号定向 pass 时关闭 `heal_too_many_failures`，
    /// 避免在其它层仍有健康号时把当前层连续失败被禁的账号误判成“全池耗尽”并反复复活。
    pub disable_whole_pool_heal: bool,
}

/// 单个号的合格状态(见 [`AccountScheduler::entry_gate`])。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// 通过全部合格谓词,此刻可选。
    Ok,
    /// 429 节流中,剩余时长后自动可选。
    Paced(Duration),
    /// Phase 3.2：3P 账号随机起跑间隔节律窗口中，剩余时长后自动可选（仅此阻塞时亲和主号原地等待不换号）。
    GpSpacing(Duration),
    /// 自己的 RPM 窗口打满,剩余时长后腾出一格。
    Rpm(Duration),
    /// 429 冷却中(RateLimited、未人工停用),剩余时长后自愈。
    Cooling(Duration),
    /// 复活观察期单飞:已有在途请求。
    ProbationBusy,
    /// 其余一切不合格(非本组成员 / 不支持本模型 / 其它禁用)。
    Out,
}

/// 最优控制调度器一轮选号的结果。
enum CiPick {
    /// 已在同一临界区内领到并发许可。
    Lease(AccountLease),
    /// 最优的是一个要等的号:睡这么久后重新评估;附该号的等待者计数。
    Wait(Duration, Arc<std::sync::atomic::AtomicU32>),
    /// 没有可用候选(或等待预算已尽仍无能立刻起跑的号):本次取号退回旧版循环。
    Exhausted,
    /// 开了每号会话上限(agy):能接本线程的号全都满了(或等待预算已尽仍起不来)。
    /// **不退回旧版循环**(旧版不认上限,会把会话塞给已满的号);由取号循环排队或报繁忙。
    ThreadCapFull,
}

/// 亲和调度器一轮原子选号 + 占并发位的结果。
enum SelectOutcome {
    /// 已在同一临界区内选号、拿到并发许可、预留 RPM 并提交亲和表。
    Leased(AccountLease),
    /// 命中的账号（或当前全部合格候选）并发已满；未改亲和表也未记 RPM。
    Busy(String),
    /// 命中的亲和主号健康且未达 RPM/额度上限，仅被 3P `gp_start_spaced_until` 短间隔窗口阻塞；
    /// 未改亲和表也未记 RPM，由外层在截止/亲和预算内原地等待后重取原主号，避免把热会话踢到别的号。
    SpacingWait {
        primary: String,
        wait: Duration,
        /// 同一选择上下文中是否还有其它可直接承接的合格备号（不含 `primary`）。
        /// 有备号时，原地等待受 `affinity_hold_ms` 剩余预算封顶（Delta M1）；无备号时可等到 `deadline`。
        has_backup: bool,
    },
    /// Codex `codex_start_spacing_ms` 最小启动间隔等待。
    CodexSpacingWait(Duration),
    /// Codex `codex_max_active_threads` 全部合格号已达活跃线程上限。
    ThreadCapFull,
    /// 没有任何合格账号（交由调用方走排队 / RPM 等待 / 错误分类）。
    None,
}

enum LeaseReject {
    Busy,
    Rpm(Duration),
}

impl AccountLease {
    /// 选中账号的 id(用于成功/失败上报)。
    pub fn account_id(&self) -> &str {
        &self.account.account_id
    }
}

/// 选号失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// 组内全部账号禁用(无 cooldown 可救)。
    AllDisabled,
    /// 有可用账号但并发全满,且已等待重试到上限。
    AllBusy,
    /// 有可用账号,并发/禁用都没问题,但全部被自己的 RPM 定频闸(含暖机)卡住,
    /// 且等待预算(`rpm_wait`)已耗尽。与 AllBusy 区分:并发槽其实空着,
    /// 日志报"并发已满"会把运维引向错误的扩容方向(对抗审核 [低])。
    AllRpmLimited,
    /// 组内无任何账号。
    Empty,
    /// 组内没有任何账号支持请求的模型(如全 FREE 订阅请求 opus)。
    /// 与 AllDisabled 区分:这不是故障,是订阅能力不足,换时间重试也无济于事。
    NoModelSupport,
    /// 本组没有任何能服务该模型的**成员**(组里一条成员边都没配,或配的号都不支持该模型)。
    ///
    /// 必须与 [`AcquireError::NoModelSupport`] 严格区分:后者被映射成 **400**
    /// (客户侧可解:换模型/升级订阅),而本变体是**配置态**、运维加条成员边即恢复,
    /// 必须是 **503**。若把成员过滤混进 `supports` 谓词就会退化成 NoModelSupport→400,
    /// 客户端(SDK/NewAPI 对 400 不重试)会当成自己请求非法而放弃。
    GroupEmpty,
    /// 开了每号会话上限(agy `agy_max_active_threads`):所有号的会话都满了,排队到上限仍没空位。
    ThreadCapFull,
    /// 开了 Codex 每号会话上限(`codex_max_active_threads`):所有合格号的活跃会话都满了。
    CodexThreadCapFull,
    /// Dario 锚定账号排队超过请求总预算。
    WaitTimeout,
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcquireError::AllDisabled => write!(f, "组内所有账号均已禁用"),
            AcquireError::AllBusy => write!(f, "组内所有账号并发已满"),
            AcquireError::AllRpmLimited => {
                write!(f, "组内所有账号均在 RPM 定频窗口内(并发未满、未禁用)")
            }
            AcquireError::Empty => write!(f, "组内无账号"),
            AcquireError::NoModelSupport => {
                write!(
                    f,
                    "组内无可服务该模型的账号(订阅等级不足如 FREE 不支持 opus,\
                     或该模型在账号区域/档位未上线)"
                )
            }
            AcquireError::GroupEmpty => {
                write!(f, "本分组未配置任何可服务该模型的账号,请检查分组成员")
            }
            AcquireError::ThreadCapFull => {
                write!(f, "组内所有账号同时会话数已达上限(agy_max_active_threads),排队超时")
            }
            AcquireError::CodexThreadCapFull => {
                write!(f, "组内所有账号同时会话数已达上限(codex_max_active_threads)")
            }
            AcquireError::WaitTimeout => write!(f, "等待原会话账号超过请求总预算"),
        }
    }
}

impl AcquireError {
    /// **对外**中性文案。上面的 `Display` 是给运维看的(说的是账号池/分组/订阅档,
    /// 等于把渠道形态告诉客户),只进日志;客户端看这一份。
    ///
    /// 与 [`gw_core::error::UpstreamErrorKind::client_message`] 同口径:只区分
    /// 「客户能做什么」——换模型(400) vs 等一等(429 忙 / 503 没号)。
    pub fn client_message(&self) -> &'static str {
        match self {
            // 400:客户侧可解 —— 换个模型就行。
            AcquireError::NoModelSupport => "当前模型不可用,请更换模型后重试",
            // 429:容量类、稍后自行恢复 —— 明说"忙",与 503 的"没号"分开
            // (2026-08-24 用户报障:502 让用户完全看不出是并发满)。
            AcquireError::AllBusy | AcquireError::AllRpmLimited => {
                "当前请求量较大,请稍后重试"
            }
            AcquireError::ThreadCapFull => "Gemini 号池繁忙,请稍后重试",
            AcquireError::CodexThreadCapFull => "当前活跃会话数已达上限,请稍后重试",
            AcquireError::WaitTimeout => "等待会话可用名额超时，请稍后重试",
            // 503:我方配置/运行态(无账号/全禁用),客户只能等运维。
            AcquireError::AllDisabled | AcquireError::Empty | AcquireError::GroupEmpty => {
                "服务暂时不可用,请稍后重试"
            }
        }
    }
}

/// 一次请求所属分组的**成员视图**:哪些号可见 + 它们在这个组里排第几。
///
/// 来自成员边表 `account_groups`(worker 每轮同步快照)。**不在视图里的号,对本次请求
/// 根本不存在** —— 不是"被过滤掉的可用号",而是压根不属于这个组。
///
/// 为什么排序要挂在视图上而不是账号上:同一个号可以在正常组当主力(rank 0)、在低价组
/// 当兜底(rank 100)。旧模型把 priority 挂在账号上,所有组被迫共用一套排序,于是低价组
/// 要么抢主力号、要么完全够不着主力号(压满了只能硬报错),没有中间态。
///
/// 设计约束(改动前先读):
/// 1. **必须独立于 `supports` 谓词**。`supports` 表达"账号能否服务该模型"(近乎静态、
///    客户侧可解),视图表达"这个号属不属于本组"(配置态)。合并二者会让视图过滤后的
///    空集退化成 `NoModelSupport` → 400,语义完全错误。
/// 2. **rank 必须是稳定量**。成员边只在 admin 改配置时变,所以会话亲和不会因它反复重钉。
///    **不要**把 `available_permits()` 这类抖动量塞进来:primary 一失格就会走"改选并当场
///    转正、永不迁回"(见 `select_id`),抖动量会让会话反复换号、缓存冷启动,反而放大额度消耗。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupView {
    /// 分组名(按分组暖机策略的查找键;空串 = 未知/测试,不会命中任何策略)。
    group: String,
    /// account_id → 组内优先级(数值越小越优先)。键集即成员集。
    rank: std::collections::HashMap<String, i64>,
}

impl GroupView {
    pub fn new(group: impl Into<String>, rank: std::collections::HashMap<String, i64>) -> Self {
        Self { group: group.into(), rank }
    }

    pub fn contains(&self, account_id: &str) -> bool {
        self.rank.contains_key(account_id)
    }

    pub fn rank_of(&self, account_id: &str) -> Option<i64> {
        self.rank.get(account_id).copied()
    }
}

/// 本次请求下该账号的排序值;`None` = **不属于本组**,对本请求不存在。
///
/// 无视图(未分组 key / 单元测试)时回落到账号自带的 `default_rank`,行为与本次重构
/// 之前逐字节相同 —— 这是「既有 49 条调度测试零改动通过」的依据。
fn rank_of(view: Option<&GroupView>, e: &CredentialState) -> Option<i64> {
    match view {
        None => Some(e.default_rank),
        Some(v) => v.rank.get(&e.account.account_id).copied(),
    }
}

/// 同上,但按 id 从 entries 里取;取不到 entry 视为不可见。
fn rank_by_id(
    view: Option<&GroupView>,
    entries: &HashMap<String, CredentialState>,
    id: &str,
) -> Option<i64> {
    entries.get(id).and_then(|e| rank_of(view, e))
}

/// worker 组内账号调度器:会话亲和选号 + 并发控制 + 冷却/禁用生命周期。
///
/// 线程安全(内部 Mutex),被 `Arc` 多请求共享。**一个 worker 一个实例**,只管本组账号。
pub struct AccountScheduler {
    /// account_id → 运行态。HashMap 以 id 索引(选号在锁内遍历,组规模小,O(n) 可接受)。
    entries: Mutex<HashMap<String, CredentialState>>,
    /// 串行化「读取 scheduler 快照 → 调用 provider.sync_accounts」的专用锁（锁序严格早于 `entries`），
    /// 杜绝并发 `sync_accounts_from_db` 与刷新回推乱序执行覆盖权威状态（Round2 P0-1）。
    provider_sync_lock: Mutex<()>,
    /// 双通道共享的 per-account 并发信号量与 RPM 滑动窗口（H2；仅 AGY + 嵌入式 3P 启用）。
    shared_limits: Option<Arc<SharedLaneLimits>>,
    /// google-plan 通道的 quota-window 冷却落盘(只有 3P 调度器挂了路径;其余号池不落盘,同 main)。
    /// 锁序：`entries → state`（纯内存更新），放开 `entries` 后再在 blocking 线程 `io_lock → state` 读最新快照落盘。
    quota_window: Arc<QuotaWindowPersist>,
    /// 单账号协议守卫拦截运行态（锁序 `entries → guard_blocked`，不与 `guard_notify_at` 嵌套）。
    guard_blocked: Mutex<HashMap<String, GuardBlockEntry>>,
    /// 协议守卫告警通知去重时间表：`(subject, code, field) → 上次发送时刻`。
    guard_notify_at: Mutex<HashMap<(String, String, String), Instant>>,
    /// 当前正在「排队等冷却」的请求数。上限按**可排队账号的并发之和**动态算(见
    /// [`Self::queue_probe`]):不设界的话,一波流量会全部堆在同一个号上等,
    /// 最后集体等到超时 —— 比直接快速失败更糟(客户等更久、结果一样)。
    /// 用 `Relaxed`:它只是个准入近似阈值,不参与任何同步关系;短暂过冲无害。
    waiting: std::sync::atomic::AtomicUsize,
    /// 当前正在「等 RPM 窗口腾名额」的请求数。上限 [`MAX_RPM_WAITERS`]:与 `waiting`
    /// 同理,无界的话一波突发会全部挂着连接空转(单个号 RPM 打满时窗口要到点才滑出,
    /// 绝大多数等待者注定陪跑),还在每轮重选时争抢调度锁(对抗审核 [高])。
    rpm_waiting: std::sync::atomic::AtomicUsize,
    /// 累计进过排队的请求数 / 累计被节流吸收的 429 数(仅观测,不参与任何判定)。
    queued_total: std::sync::atomic::AtomicU64,
    paced_total: std::sync::atomic::AtomicU64,
    /// 累计「降层前为高优先层等待」的睡眠次数(仅观测,口径见 [`QueueStats`] 同名字段)。
    /// 它还兼任**确定性抖动源**:同一个 paced 号上挂着的多个等待者若同时醒来会一起打
    /// 上游、再撞一片 429,取它的低位散一点开,保持确定性以便测试。
    tier_held_total: std::sync::atomic::AtomicU64,
    /// 累计「为亲和 primary 让路」的睡眠次数(仅观测,口径见 [`QueueStats`] 同名字段)。
    affinity_held_total: std::sync::atomic::AtomicU64,
    /// 累计「会话被迫改钉到别的账号」的次数(仅观测)。换会话率的直接代理指标。
    affinity_rebind_total: std::sync::atomic::AtomicU64,
    /// 累计「溢出伙伴换人」的次数(仅观测)。primary 并发满时会话走伙伴号,
    /// 这里只在**伙伴位真的换了个号**时 +1 —— 稳定复用同一个伙伴不计数。
    affinity_overflow_total: std::sync::atomic::AtomicU64,
    /// 累计「会话被迫触达第 3 个号」的次数(仅观测,口径见 [`QueueStats`] 同名字段)。
    affinity_spill_total: std::sync::atomic::AtomicU64,
    /// 会话亲和映射:session_key → primary。
    affinity: Mutex<HashMap<String, AffinityEntry>>,
    /// Dario 专用会话锚点表:session_hash → 锚定账号(锁序 dario_anchors → entries)。
    dario_anchors: Mutex<HashMap<String, DarioAnchor>>,
    /// 任一租约归还时唤醒锚定等待者。
    anchor_ready: Arc<tokio::sync::Notify>,
    /// 调度参数(可热更:admin 设置面板改后 worker 30s 轮询经 [`Self::update_tuning`] 替换;
    /// **已生效的冷却**用绝对 `Instant`,不受改参影响,只影响其后新设的冷却/阈值判定)。
    tuning: RwLock<Tuning>,
    /// `(号,模型)` 不可用标记的存活秒数(热设置 `model_unavailable_ttl_secs`)。
    model_unavailable_ttl_secs: std::sync::atomic::AtomicU64,
    /// `(账号, 模型)` → 该号返回过 `INVALID_MODEL_ID`(模型在其区域/订阅档未上线)的时刻。
    /// 选号时把命中且未过标记存活期(热设置 `model_unavailable_ttl_secs`)的 `(号,模型)` 从合格集剔除,让请求
    /// 路由到有该模型的号,同时**不禁用**该号(它仍能服务其它模型)。TTL 到期后重新放行
    /// (AWS 区域上线新模型后自动恢复);仅内存,重启即清、重新学习。规模小(仅区域受限对)。
    model_unavailable: Mutex<HashMap<(String, MarkKey), ModelMark>>,
    /// **模型级过载窗口**:`模型 → 最近一次收到上游显式过载信号的时刻`。
    ///
    /// 用途见 gw-app `correct_overload_kind`:上游有时报容量不足会带
    /// `MODEL_TEMPORARILY_UNAVAILABLE`,有时只给 `reason:null` 的通用 5xx。实测
    /// 2026-07-25 的 176 条通用 5xx 里 **84.7% 与显式过载出现在同一分钟**,是同一现象。
    /// 于是拿显式信号当真相源:该模型处于窗口内时,通用 5xx 也按过载处理(不惩罚账号 +
    /// 同号退避);窗口外仍是 `ServerError`(**绝不靠猜**——重分类必须有上游显式信号背书)。
    ///
    /// 仅内存,重启即清、重新学习。键规模 = 模型数(个位数)。
    model_overloaded: Mutex<HashMap<String, Instant>>,
    /// 待落库的 suspend 生命周期队列(最新状态覆盖旧的):report_success/failure 在
    /// 锁内只改运行态,写库是 async,由 worker 的 sync 循环取走并持久化。
    /// bool = 是否同事务置 accounts.disabled=1(仅自动退役)。崩溃丢失只是回到
    /// 落库前状态(号的内存态已是目标状态),不泄不丢请求。
    pending_lifecycle:
        Mutex<HashMap<String, (gw_core::store::SuspendLifecycle, bool)>>,
    /// suspend 生命周期功能总闸(退避/观察期/世代/退役/落库)。只对 kiro 启用:
    /// 「suspend 实测 0/35 不可恢复」的数据只覆盖 Kiro 号,dario 等 provider 的
    /// TemporarilyBlocked 语义不同,闸关时走逐字节旧行为(平冷却、到期满血复活)。
    suspend_lifecycle_enabled: bool,
    /// 可选的即时落库句柄(worker 构造后注入;测试为 None → 只进队列)。
    /// 状态转换除入队外立刻 detached 写库,把"崩溃丢转换"的窗口从 30s sync
    /// 周期压到毫秒级(对抗审查阻断#4)。
    lifecycle_store: RwLock<Option<Arc<gw_store::SqliteStore>>>,
    /// 最优控制调度器的**能力**:号型计价分类器。`None` = 本调度器恒走旧版
    /// (单元测试、cursor/dario worker)。只有生产 kiro worker 构造时经
    /// [`Self::with_cost_index`] 注入 —— 所以既有调度测试一行不改、行为不变。
    cost_index: Option<Arc<dyn Fn(&Account) -> PriceClass + Send + Sync>>,
    /// 最优控制调度器的计价模型(随能力注入;默认 Kiro)。见 [`ci::CostModel`]。
    cost_model: ci::CostModel,
    /// 是否启用过载避让(只有 codex worker 在 startup 打开)。窗口长度在 tuning 里可热调。
    overload_steering: bool,
    /// 最优控制调度器共享状态(线程热度表 / 池级 429 率 / 耗时中位数)。锁序 `entries → ci`,
    /// 且不与任何号的在途表嵌套。
    ci: Mutex<ci::CiState>,
    /// 最优控制调度器观测计数(仅观测,口径见 [`QueueStats`] 同名字段)。
    ci_decisions: std::sync::atomic::AtomicU64,
    ci_warm: std::sync::atomic::AtomicU64,
    ci_cold_new: std::sync::atomic::AtomicU64,
    ci_stale: std::sync::atomic::AtomicU64,
    ci_cold_move: std::sync::atomic::AtomicU64,
    ci_waits: std::sync::atomic::AtomicU64,
    ci_wait_ms: std::sync::atomic::AtomicU64,
    ci_fallbacks: std::sync::atomic::AtomicU64,
    ci_thread_cap_waits: std::sync::atomic::AtomicU64,
    ci_thread_cap_rejects: std::sync::atomic::AtomicU64,
    codex_thread_cap_rejects: std::sync::atomic::AtomicU64,
}

/// 计算账号根身份凭据的非敏感指纹（`SHA-256(refresh_token + "\0" + dpop_key)` 前 16 位小写十六进制）。
/// 若两者均为空则返回 `None`。仅用于持久化额度窗口防离线轮换回放，绝不落盘原始凭据。
fn credential_fingerprint(acc: &Account) -> Option<String> {
    use sha2::Digest;
    use std::fmt::Write as _;

    let rt = acc.extra_str("refresh_token").map(str::trim).unwrap_or("");
    let dpop = acc.extra_str("dpop_key").map(str::trim).unwrap_or("");
    if rt.is_empty() && dpop.is_empty() {
        return None;
    }
    let mut hasher = sha2::Sha256::new();
    hasher.update(rt.as_bytes());
    hasher.update(b"\0");
    hasher.update(dpop.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(hex)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum PersistedQuotaWindow {
    Legacy(i64),
    Tagged {
        until: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cred_fp: Option<String>,
    },
}

impl PersistedQuotaWindow {
    fn until(&self) -> i64 {
        match self {
            Self::Legacy(until) | Self::Tagged { until, .. } => *until,
        }
    }

    fn cred_fp(&self) -> Option<&str> {
        match self {
            Self::Legacy(_) => None,
            Self::Tagged { cred_fp, .. } => cred_fp.as_deref(),
        }
    }
}

#[derive(Default)]
struct QuotaWindowState {
    path: Option<std::path::PathBuf>,
    resets: BTreeMap<String, PersistedQuotaWindow>,
    dirty_rev: u64,
    flushed_rev: u64,
}

impl QuotaWindowState {
    fn write_snapshot(
        path: &std::path::Path,
        resets: &BTreeMap<String, PersistedQuotaWindow>,
    ) -> anyhow::Result<()> {
        use std::io::Write;
        let temporary = path.with_extension("json.next");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(resets)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(temporary, path)?;
        Ok(())
    }

}

/// quota-window 落盘状态 + 串行化写盘的独立锁(`Arc` 共享给 blocking 线程,见 [`AccountScheduler::flush_quota_window`])。
#[derive(Default)]
struct QuotaWindowPersist {
    state: Mutex<QuotaWindowState>,
    /// 串行化落盘 IO(严禁在持有调度器 `entries` 锁期间获取)。
    io_lock: Mutex<()>,
}

impl QuotaWindowPersist {
    /// 同步写盘(`write_all` + `sync_all` + `rename`)。只在 blocking 线程或无 tokio 运行时的场景调用;
    /// 没有新变更(`flushed_rev >= dirty_rev`)时直接返回,不重写文件。失败只记日志。
    fn flush_now(&self) {
        let _io_guard = self.io_lock.lock();
        let snapshot = {
            let saved = self.state.lock();
            if saved.flushed_rev >= saved.dirty_rev {
                return;
            }
            let Some(path) = saved.path.clone() else {
                return;
            };
            (path, saved.resets.clone(), saved.dirty_rev)
        };
        let (path, resets, rev) = snapshot;
        match QuotaWindowState::write_snapshot(&path, &resets) {
            Ok(()) => {
                let mut saved = self.state.lock();
                if rev > saved.flushed_rev {
                    saved.flushed_rev = rev;
                }
            }
            Err(error) => {
                tracing::error!(path = %path.display(), "quota-window 运行态落盘失败(继续运行,下次变更重试): {error}");
            }
        }
    }
}

impl AccountScheduler {
    /// 用一组账号 + 调度参数构造调度器(参数来自 system.yaml `scheduler` 段)。
    /// suspend 生命周期默认启用(测试与 kiro 主路径);非 kiro provider 走
    /// [`Self::new_with_lifecycles`] 的 `enabled=false`。
    pub fn new(accounts: Vec<Arc<Account>>, cfg: &SchedulerConfig) -> Self {
        Self::with_suspend_lifecycle(accounts, cfg, true)
    }

    fn with_suspend_lifecycle(
        accounts: Vec<Arc<Account>>,
        cfg: &SchedulerConfig,
        suspend_lifecycle_enabled: bool,
    ) -> Self {
        let codex_default_conc = cfg.codex_default_max_concurrency.max(1);
        let anchor_ready = Arc::new(tokio::sync::Notify::new());
        let mut entries = HashMap::with_capacity(accounts.len());
        for acc in accounts {
            let mut st = CredentialState::new_with_codex_default(acc, codex_default_conc);
            st.anchor_ready = anchor_ready.clone();
            entries.insert(st.account.account_id.clone(), st);
        }
        Self {
            entries: Mutex::new(entries),
            provider_sync_lock: Mutex::new(()),
            shared_limits: None,
            quota_window: Arc::new(QuotaWindowPersist::default()),
            guard_blocked: Mutex::new(HashMap::new()),
            guard_notify_at: Mutex::new(HashMap::new()),
            waiting: std::sync::atomic::AtomicUsize::new(0),
            rpm_waiting: std::sync::atomic::AtomicUsize::new(0),
            queued_total: std::sync::atomic::AtomicU64::new(0),
            paced_total: std::sync::atomic::AtomicU64::new(0),
            tier_held_total: std::sync::atomic::AtomicU64::new(0),
            affinity_held_total: std::sync::atomic::AtomicU64::new(0),
            affinity_rebind_total: std::sync::atomic::AtomicU64::new(0),
            affinity_overflow_total: std::sync::atomic::AtomicU64::new(0),
            affinity_spill_total: std::sync::atomic::AtomicU64::new(0),
            affinity: Mutex::new(HashMap::new()),
            dario_anchors: Mutex::new(HashMap::new()),
            anchor_ready,
            tuning: RwLock::new(Tuning::from(cfg)),
            model_unavailable_ttl_secs: std::sync::atomic::AtomicU64::new(clamp_model_ttl(cfg.model_unavailable_ttl_secs)),
            model_unavailable: Mutex::new(HashMap::new()),
            model_overloaded: Mutex::new(HashMap::new()),
            pending_lifecycle: Mutex::new(HashMap::new()),
            suspend_lifecycle_enabled,
            lifecycle_store: RwLock::new(None),
            cost_index: None,
            cost_model: ci::CostModel::KIRO,
            overload_steering: false,
            ci: Mutex::new(ci::CiState::new(Instant::now())),
            ci_decisions: std::sync::atomic::AtomicU64::new(0),
            ci_warm: std::sync::atomic::AtomicU64::new(0),
            ci_cold_new: std::sync::atomic::AtomicU64::new(0),
            ci_stale: std::sync::atomic::AtomicU64::new(0),
            ci_cold_move: std::sync::atomic::AtomicU64::new(0),
            ci_waits: std::sync::atomic::AtomicU64::new(0),
            ci_wait_ms: std::sync::atomic::AtomicU64::new(0),
            ci_fallbacks: std::sync::atomic::AtomicU64::new(0),
            ci_thread_cap_waits: std::sync::atomic::AtomicU64::new(0),
            ci_thread_cap_rejects: std::sync::atomic::AtomicU64::new(0),
            codex_thread_cap_rejects: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 让 google-plan 通道已确认的账号级额度窗口冷却跨重启保留(落在账号配置之外的运行态文件)。
    /// 只给 3P 调度器(独立 google-plan worker / 嵌入式 3P 通道挂载时)调用;普通 AGY 等号池不落盘(审查 M4)。
    /// 读文件失败只记日志并以空状态继续,**绝不**让 worker 或 3P 挂载失败;裁剪后的回写交给
    /// [`Self::flush_quota_window`](tokio 线程上走 blocking 池)。
    pub fn with_quota_window_state(self, path: std::path::PathBuf) -> Self {
        let mut resets: BTreeMap<String, PersistedQuotaWindow> = match std::fs::read(&path) {
            Ok(raw) => match serde_json::from_slice(&raw) {
                Ok(parsed) => parsed,
                Err(error) => {
                    let mut corrupt_os = path.as_os_str().to_os_string();
                    corrupt_os.push(".corrupt");
                    let corrupt_path = std::path::PathBuf::from(corrupt_os);
                    tracing::error!(
                        path = %path.display(),
                        quarantine = %corrupt_path.display(),
                        %error,
                        "quota-window 运行态文件损坏，已隔离为 .corrupt 并以空状态启动"
                    );
                    let _ = std::fs::remove_file(&corrupt_path);
                    if let Err(rename_err) = std::fs::rename(&path, &corrupt_path) {
                        tracing::error!(
                            path = %path.display(),
                            quarantine = %corrupt_path.display(),
                            error = %rename_err,
                            "隔离损坏的 quota-window 文件失败"
                        );
                    }
                    Default::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(error) => {
                tracing::error!(
                    path = %path.display(),
                    %error,
                    "quota-window 运行态文件读取失败,以空状态继续启动"
                );
                Default::default()
            }
        };
        let now = unix_now();
        let original_count = resets.len();
        let mut entries = self.entries.lock();
        resets.retain(|id, persisted| {
            let Some(entry) = entries.get_mut(id) else { return false };
            if !matches!(entry.account.provider.as_str(), "agy" | "google-plan")
                || entry.config_disabled
            {
                return false;
            }
            let current_fp = credential_fingerprint(&entry.account);
            if let Some(fp) = persisted.cred_fp() {
                if current_fp.as_deref() != Some(fp) {
                    tracing::info!(
                        account = %id,
                        "账号凭据已在停机期间轮换，跳过恢复陈旧的 quota-window 冷却"
                    );
                    return false;
                }
            }
            let reset = persisted.until();
            if reset <= now {
                return false;
            }
            let Some(cooldown) =
                quota_window_cooldown_for(&entry.account.provider, Some(reset), now)
            else {
                return false;
            };
            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::QuotaWindow);
            entry.disabled_until = Some(Instant::now() + cooldown);
            true
        });
        drop(entries);
        let pruned = resets.len() != original_count;
        *self.quota_window.state.lock() = QuotaWindowState {
            path: Some(path),
            resets,
            // 裁剪掉过期/失效条目时标脏,交给 flush 回写;没变化不重写文件。
            dirty_rev: u64::from(pruned),
            flushed_rev: 0,
        };
        if pruned {
            self.flush_quota_window();
        }
        self
    }

    /// 仅在持有 `entries` 锁时调用：纯内存更新 quota-window 状态（绝不做磁盘 IO）。
    /// 没挂落盘路径(非 3P 调度器)直接返回 `false` 不动状态;内容确有变化才推进 `dirty_rev`
    /// 并返回 `true`,调用方须在释放 `entries` 锁后调用 [`Self::flush_quota_window`]。
    fn stage_quota_window(&self, id: &str, reset: Option<i64>, cred_fp: Option<String>) -> bool {
        let mut saved = self.quota_window.state.lock();
        if saved.path.is_none() {
            return false;
        }
        let now = unix_now();
        let reset = reset.filter(|reset| *reset > now);
        let mut changed = match reset {
            Some(until) => {
                let next = PersistedQuotaWindow::Tagged { until, cred_fp };
                saved.resets.insert(id.to_string(), next.clone()) != Some(next)
            }
            None => saved.resets.remove(id).is_some(),
        };
        let before = saved.resets.len();
        saved.resets.retain(|_, persisted| persisted.until() > now);
        changed |= saved.resets.len() != before;
        if changed {
            saved.dirty_rev = saved.dirty_rev.saturating_add(1);
        }
        changed
    }

    /// 必须在释放 `entries` 全局锁**之后**调用:把快照落盘(`write_all` + `sync_all` + `rename`)。
    /// 在 tokio 运行时内一律丢给 blocking 线程池,绝不在 async 线程上同步写盘 + fsync(审查 M4);
    /// 无运行时(纯同步单测)时就地执行。写序由 `dirty_rev`/`flushed_rev` + `io_lock` 保证单调。
    fn flush_quota_window(&self) {
        let persist = self.quota_window.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || persist.flush_now());
            }
            Err(_) => persist.flush_now(),
        }
    }

    /// 测试用:在 tokio 运行时里同步等本调度器的 quota-window 快照落盘完毕。
    #[cfg(test)]
    pub(crate) fn flush_quota_window_now_for_test(&self) {
        self.quota_window.flush_now();
    }
    /// 赋予本调度器「最优控制调度器」能力(号型计价分类器)。只在生产 kiro worker 构造时调用;
    /// 真正生效还要设置 `scheduler_algorithm = cost_index`(默认即是),见 [`Self::cost_index_active`]。
    pub fn with_cost_index(
        self,
        classify: impl Fn(&Account) -> PriceClass + Send + Sync + 'static,
    ) -> Self {
        self.with_cost_index_model(classify, ci::CostModel::KIRO)
    }

    /// 同 [`Self::with_cost_index`],并指定计价模型(agy 用 [`ci::CostModel::AGY`])。
    pub fn with_cost_index_model(
        mut self,
        classify: impl Fn(&Account) -> PriceClass + Send + Sync + 'static,
        model: ci::CostModel,
    ) -> Self {
        self.cost_index = Some(Arc::new(classify));
        self.cost_model = model;
        self.ci.lock().set_memory_ttls(model.memory_ttls);
        self
    }

    /// 本调度器生效的最优控制参数(全局热设置 + 本上游的计价模型)。
    fn ci_params(&self) -> CiParams {
        self.tuning.read().ci.with_model(self.cost_model)
    }

    /// 打开**过载避让**(codex 专属):新会话优先挑窗口内没报过上游过载的号。
    /// 只作用于旧版亲和选号(`select_id`);窗口长度见 tuning `overload_steer`(热调,0 = 关)。
    pub fn with_overload_steering(mut self) -> Self {
        self.overload_steering = true;
        self
    }

    /// 当前生效的过载避让窗口;`None` = 本 worker 没开或热设置为 0。
    fn overload_window(&self) -> Option<Duration> {
        if !self.overload_steering {
            return None;
        }
        let w = self.tuning.read().overload_steer;
        (!w.is_zero()).then_some(w)
    }

    /// 记一次上游**显式过载**(`Overloaded`)。没开过载避让时什么都不做。
    ///
    /// 不碰 failure_count / disabled / 冷却:过载不是号坏了,只影响**新会话**挑号的先后。
    /// 不带代际参数:过载回包在请求内同步上报,不存在「老流 Drop 迟到」的问题;
    /// reset / 重启用时随 `cuts` 一起清空。
    pub fn report_overload(&self, id: &str) {
        let Some(window) = self.overload_window() else { return };
        let now = Instant::now();
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else { return };
        while e.overloads.front().is_some_and(|t| now.duration_since(*t) >= window) {
            e.overloads.pop_front();
        }
        e.overloads.push_back(now);
        while e.overloads.len() > OVERLOADS_CAP {
            e.overloads.pop_front();
        }
    }

    /// 窗口内过载次数(纯读,不剪枝)。
    fn overloads_within(e: &CredentialState, now: Instant, window: Duration) -> usize {
        e.overloads
            .iter()
            .rev()
            .take_while(|t| now.duration_since(**t) < window)
            .count()
    }

    /// 过载避让分档:从 `ids` 里留下窗口内过载次数**最少**的那一档(有干净号就只剩干净号)。
    /// 返回空 = 不需要收窄(全部同档,或入参为空)。
    fn steer_by_overloads(
        entries: &HashMap<String, CredentialState>,
        ids: &[String],
        now: Instant,
        window: Duration,
    ) -> Vec<String> {
        let counted: Vec<(&String, usize)> = ids
            .iter()
            .map(|id| (id, entries.get(id).map_or(0, |e| Self::overloads_within(e, now, window))))
            .collect();
        let Some(min) = counted.iter().map(|(_, n)| *n).min() else { return Vec::new() };
        let kept: Vec<String> =
            counted.iter().filter(|(_, n)| *n == min).map(|(id, _)| (*id).clone()).collect();
        if kept.len() == ids.len() {
            Vec::new()
        } else {
            kept
        }
    }

    fn account_runtime_os(account: &Account) -> Option<&'static str> {
        if let Some(os_type) = account
            .extra_str("codex_os_type")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let lower = os_type.to_ascii_lowercase();
            return Some(if lower.contains("mac") || lower.contains("darwin") {
                "macos"
            } else if lower.contains("win") {
                "windows"
            } else {
                "linux"
            });
        }
        #[cfg(feature = "codex")]
        if account.provider == CODEX_PROVIDER {
            return Some(gw_codex::CodexIdentity::generate(&account.account_id).runtime_os());
        }
        None
    }

    fn account_codex_mode_class(
        account: &Account,
        os: Option<&'static str>,
        policy: CodexClientModePolicy,
    ) -> u8 {
        // 0 = Cli, 1 = Dynamic, 2 = Desktop (Linux 账号恒为 Cli)
        if !matches!(os, Some("windows" | "macos")) {
            return 0;
        }
        if let Some(raw) = account
            .extra_str("codex_client_mode")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match raw.to_ascii_lowercase().as_str() {
                "cli" | "codex-tui" | "single_cli" => return 0,
                "dynamic" | "auto" => return 1,
                "desktop" | "codex_desktop" | "codex desktop" => return 2,
                _ => {}
            }
        }
        match policy.resolved() {
            CodexClientModePolicy::SingleCli | CodexClientModePolicy::Unknown => 0,
            CodexClientModePolicy::Dynamic => 1,
            CodexClientModePolicy::LockPerAccount => {
                let is_desktop_orig = account
                    .extra_str("codex_originator")
                    .map(str::trim)
                    .is_some_and(|o| {
                        o.eq_ignore_ascii_case("Codex Desktop")
                            || o.eq_ignore_ascii_case("codex_desktop")
                    });
                if is_desktop_orig { 2 } else { 0 }
            }
        }
    }

    /// 软客户端模式与 OS 亲和分层（绝不硬排除可用号，且严格尊重 `GroupView` 优先级分层）：
    /// - Desktop 请求：同层内优先专职 Desktop 且 OS 匹配号 → 专职 Desktop 另一桌面 OS → Dynamic 同/另 OS
    ///   → CLI 同/另 OS → 存量 Linux（绝不 503，也绝不污染锁定账号身份）；
    /// - CLI 请求：同层内优先 CLI / Dynamic 号，避免挤占专职 Desktop 号（CLI 全忙时平滑借用）。
    fn steer_by_preferred_os(
        entries: &HashMap<String, CredentialState>,
        ids: &[String],
        view: Option<&GroupView>,
        preferred: PreferredOs,
        policy: CodexClientModePolicy,
    ) -> Vec<String> {
        if ids.is_empty() {
            return Vec::new();
        }
        let top_priority = ids
            .iter()
            .filter_map(|id| rank_by_id(view, entries, id))
            .min()
            .unwrap_or(i64::MAX);
        let top_ids: Vec<&String> = ids
            .iter()
            .filter(|id| rank_by_id(view, entries, id) == Some(top_priority))
            .collect();
        if top_ids.is_empty() {
            return Vec::new();
        }
        let classify = |id: &String| -> (u8, bool) {
            let Some(e) = entries.get(id) else {
                return (6, false);
            };
            let has_free = e.semaphore.available_permits() > 0;
            let os = Self::account_runtime_os(&e.account);
            let mode_class = Self::account_codex_mode_class(&e.account, os, policy);
            let tier = match preferred {
                PreferredOs::Windows => match (mode_class, os) {
                    (2, Some("windows")) => 0,
                    (2, Some("macos")) => 1,
                    (1, Some("windows")) => 2,
                    (1, Some("macos")) => 3,
                    (0, Some("windows")) => 4,
                    (0, Some("macos")) => 5,
                    _ => 6,
                },
                PreferredOs::MacOs => match (mode_class, os) {
                    (2, Some("macos")) => 0,
                    (2, Some("windows")) => 1,
                    (1, Some("macos")) => 2,
                    (1, Some("windows")) => 3,
                    (0, Some("macos")) => 4,
                    (0, Some("windows")) => 5,
                    _ => 6,
                },
                PreferredOs::DesktopAny => match (mode_class, os) {
                    (2, Some("windows" | "macos")) => 0,
                    (1, Some("windows" | "macos")) => 1,
                    (0, Some("windows" | "macos")) => 2,
                    _ => 3,
                },
                PreferredOs::Cli => match mode_class {
                    0 => 0,
                    1 => 1,
                    _ => 2,
                },
            };
            (tier, has_free)
        };
        let tagged: Vec<(&String, u8, bool)> = top_ids
            .iter()
            .map(|&id| {
                let (tier, free) = classify(id);
                (id, tier, free)
            })
            .collect();
        // 先在同层有空闲 permit 的号里找最高亲和层；若同层全忙，则在同层里找最高亲和层。
        let best_free_tier = tagged
            .iter()
            .filter(|(_, _, free)| *free)
            .map(|(_, tier, _)| *tier)
            .min();
        let kept: Vec<String> = if let Some(target_tier) = best_free_tier {
            tagged
                .iter()
                .filter(|(_, tier, free)| *free && *tier == target_tier)
                .map(|(id, _, _)| (*id).clone())
                .collect()
        } else {
            let best_tier = tagged.iter().map(|(_, tier, _)| *tier).min().unwrap_or(6);
            tagged
                .iter()
                .filter(|(_, tier, _)| *tier == best_tier)
                .map(|(id, _, _)| (*id).clone())
                .collect()
        };
        if kept.len() == top_ids.len() {
            Vec::new()
        } else {
            kept
        }
    }

    /// 是否具备最优控制调度能力(具备即维护线程热度表与池级 429 率,与当前算法无关)。
    pub fn cost_index_capable(&self) -> bool {
        self.cost_index.is_some()
    }

    /// 此刻是否在用最优控制调度器(能力 + 设置同时满足)。
    pub fn cost_index_active(&self) -> bool {
        self.cost_index.is_some() && self.tuning.read().algorithm == SchedulerAlgorithm::CostIndex
    }

    /// 实际执行的算法名(`/health` 展示用)。
    pub fn active_algorithm(&self) -> &'static str {
        if self.cost_index_active() {
            SchedulerAlgorithm::CostIndex.as_str()
        } else {
            SchedulerAlgorithm::Affinity.as_str()
        }
    }

    /// 单请求为等热号的最长等待(调用方据请求开始时刻算绝对截止)。
    pub fn cost_index_max_wait(&self) -> Duration {
        self.tuning.read().ci.max_wait
    }

    /// 注入即时落库句柄(worker 启动时;见 `lifecycle_store` 字段注释)。
    pub fn set_lifecycle_store(&self, store: Arc<gw_store::SqliteStore>) {
        *self.lifecycle_store.write() = Some(store);
    }

    /// 挂载双通道共享的 per-account 并发信号量与 RPM 滑动窗口（H2）。
    pub fn with_shared_limits(mut self, shared: Arc<SharedLaneLimits>) -> Self {
        {
            let mut entries = self.entries.lock();
            for (id, e) in entries.iter_mut() {
                let conc = e.account.max_concurrency.max(1) as usize;
                let (sem, rpm) = shared.get_or_init(id, conc);
                e.semaphore = sem;
                e.rpm = rpm;
                e.rpm_shared = true;
            }
        }
        self.shared_limits = Some(shared);
        self
    }

    /// 构造期设置 Google Plan (3P) 调度配置（Phase 3）。
    pub fn with_google_plan_config(
        self,
        cfg: &gw_core::config::GooglePlanSchedulerConfig,
    ) -> Self {
        self.update_google_plan_config(cfg);
        self
    }

    /// 热更新调度参数(worker 30s 轮询经 settings overlay 调用)。整体替换 Tuning 快照;
    /// 保留已应用的 `google_plan` 调度配置，不动任何账号运行态。
    pub fn update_tuning(&self, cfg: &SchedulerConfig) {
        let mut guard = self.tuning.write();
        let prev_gp = guard.warmup.gp.clone();
        let prev_codex_mode_policy = guard.codex_client_mode_policy;
        let mut next = Tuning::from(cfg);
        next.warmup.gp = prev_gp;
        next.codex_client_mode_policy = prev_codex_mode_policy;
        *guard = next;
        drop(guard);
        self.model_unavailable_ttl_secs.store(
            clamp_model_ttl(cfg.model_unavailable_ttl_secs),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// 启动时配置 Codex 客户端模式锁定策略（供软亲和选号对齐账号锁定模式）。
    pub fn with_codex_client_mode_policy(self, policy: CodexClientModePolicy) -> Self {
        self.tuning.write().codex_client_mode_policy = policy.resolved();
        self
    }

    /// 热更新 Codex 客户端模式锁定策略。
    pub fn update_codex_client_mode_policy(&self, policy: CodexClientModePolicy) {
        self.tuning.write().codex_client_mode_policy = policy.resolved();
    }

    /// 当前 `(号,模型)` 不可用标记的存活时长。
    fn model_unavailable_ttl(&self) -> Duration {
        Duration::from_secs(
            self.model_unavailable_ttl_secs
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// 热更新 Google Plan (3P) 拟人节律与调度配置（Phase 3）。
    pub fn update_google_plan_config(&self, cfg: &gw_core::config::GooglePlanSchedulerConfig) {
        self.tuning.write().warmup.gp = cfg.clone();
    }

    /// 读取当前生效的 Google Plan (3P) 拟人节律与调度配置快照。
    pub fn google_plan_config(&self) -> gw_core::config::GooglePlanSchedulerConfig {
        self.tuning.read().warmup.gp.clone()
    }

    /// 该账号是否在最近 `window` 内被选中承接过流量（Phase 3.3 `agy_lazy_quota_probe` 判活依据）。
    pub fn last_selected_within(&self, id: &str, window: Duration) -> bool {
        self.entries
            .lock()
            .get(id)
            .and_then(|e| e.last_selected_at)
            .is_some_and(|t| t.elapsed() <= window)
    }

    /// 构造 + 按落库的 suspend 生命周期水合运行态(重启不丢退避进度、不重抽抖动):
    /// - `suspended_retired` → 持久禁用;
    /// - `temporarily_suspended` 且 retry_at 未到 → 继续冷却剩余时长;
    /// - `temporarily_suspended` 但 retry_at 已过 → 直接进复活观察期(单飞)。
    /// `enabled=false`(非 kiro provider):不水合、全功能关闭,行为与引入前逐字节一致。
    pub fn new_with_lifecycles(
        accounts: Vec<Arc<Account>>,
        cfg: &SchedulerConfig,
        lifecycles: &HashMap<String, gw_core::store::SuspendLifecycle>,
        enabled: bool,
    ) -> Self {
        let sched = Self::with_suspend_lifecycle(accounts, cfg, enabled);
        if !enabled {
            return sched;
        }
        let now = Instant::now();
        let now_unix = unix_now();
        let mut entries = sched.entries.lock();
        for (id, lc) in lifecycles {
            let Some(e) = entries.get_mut(id) else { continue };
            // 配置停用的号不水合运行态冷却/观察期:人工停用优先,免得冷却到期后
            // 自行爬回流量池(对抗审查高#5)。**例外:retired 行必须水合**——
            // 自动退役落库本来就是 disabled=1 + retired 行的组合,跳过会让重启后的
            // 退役号丢掉原因(面板不再显示已退役、restock 无法判死回收,二轮高#3)。
            if e.config_disabled
                && !matches!(lc.reason.as_deref(), Some("suspended_retired" | "model_restricted"))
            {
                continue;
            }
            e.suspend_streak = lc.suspend_streak;
            e.persist_epoch = lc.epoch;
            e.persist_rev = lc.revision;
            match lc.reason.as_deref() {
                Some("suspended_retired") => {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::SuspendedRetired);
                    e.disabled_until = None;
                }
                Some("model_restricted") => {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::ModelRestricted);
                    e.disabled_until = None;
                }
                Some("temporarily_suspended") => match lc.retry_at {
                    Some(t) if t > now_unix => {
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::TemporarilySuspended);
                        e.disabled_until = Some(now + Duration::from_secs((t - now_unix) as u64));
                    }
                    // 冷却已在停机期间到期:不等下一次 sweep,直接观察期。
                    _ => {
                        e.probation = true;
                    }
                },
                _ => {}
            }
        }
        drop(entries);
        sched
    }

    /// sync 对账:库内 epoch 比 entry 已知的**新** → 发生过人工恢复(restore 递增
    /// epoch 并写清零行),采用库内真相重水合该 entry。这是人工恢复送达 worker 的
    /// 可靠通道——运行态冷却的号 DB `disabled` 恒 0,配置翻转路径感知不到它
    /// (对抗审查阻断#2);也让 epoch 竞态落败的 worker 与库收敛(阻断#3)。
    pub fn adopt_db_lifecycles(
        &self,
        rows: &HashMap<String, gw_core::store::SuspendLifecycle>,
    ) {
        if !self.suspend_lifecycle_enabled {
            return;
        }
        let now = Instant::now();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        for (id, lc) in rows {
            let Some(e) = entries.get_mut(id) else { continue };
            let newer = lc.epoch > e.persist_epoch
                || (lc.epoch == e.persist_epoch && lc.revision > e.persist_rev);
            if !newer {
                continue;
            }
            tracing::info!(account = %id, epoch = lc.epoch, rev = lc.revision,
                "采用库内 suspend 生命周期真相");
            e.persist_epoch = lc.epoch;
            e.persist_rev = lc.revision;
            e.suspend_streak = lc.suspend_streak;
            e.suspend_gen += 1; // 旧世代在途请求的上报就此失效
            match lc.reason.as_deref() {
                Some("suspended_retired") => {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::SuspendedRetired);
                    e.disabled_until = None;
                    e.probation = false;
                }
                Some("model_restricted") => {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::ModelRestricted);
                    e.disabled_until = None;
                    e.probation = false;
                }
                Some("temporarily_suspended") if !e.config_disabled => match lc.retry_at {
                    Some(t) if t > now_unix => {
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::TemporarilySuspended);
                        e.disabled_until =
                            Some(now + Duration::from_secs((t - now_unix) as u64));
                        e.probation = false;
                    }
                    _ => {
                        e.disabled = false;
                        e.disabled_reason = None;
                        e.disabled_until = None;
                        e.probation = true;
                    }
                },
                // 清零行(人工恢复):清运行态 suspend 痕迹;配置停用的号保持禁用。
                _ => {
                    e.suspend_streak = 0;
                    e.probation = false;
                    if matches!(
                        e.disabled_reason,
                        Some(DisabledReason::TemporarilySuspended)
                            | Some(DisabledReason::SuspendedRetired)
                            | Some(DisabledReason::ModelRestricted)
                    ) {
                        e.disabled = e.config_disabled;
                        e.disabled_reason = None;
                        e.disabled_until = None;
                    }
                }
            }
        }
    }

    /// 取走待落库的 suspend 生命周期(清空队列)。worker 的 sync 循环拿到后逐条
    /// 条件写;落库前号在内存已是目标状态,崩溃只丢"已落库"这个事实,不丢语义。
    pub fn take_pending_lifecycles(
        &self,
    ) -> Vec<(String, (gw_core::store::SuspendLifecycle, bool))> {
        std::mem::take(&mut *self.pending_lifecycle.lock())
            .into_iter()
            .collect()
    }

    /// 落库失败的条目塞回队列(下轮 sync 再试);同号已有更新条目则让位给新的。
    pub fn requeue_lifecycle(
        &self,
        id: &str,
        row: (gw_core::store::SuspendLifecycle, bool),
    ) {
        self.pending_lifecycle
            .lock()
            .entry(id.to_string())
            .or_insert(row);
    }

    /// 后台配额轮询当前是否启用(热值;worker 轮询每轮读它,设置面板改后 30s 内生效)。
    pub fn quota_poll_enabled(&self) -> bool {
        self.tuning.read().quota_poll_enabled
    }

    /// 组内账号总数。
    pub fn total(&self) -> usize {
        self.entries.lock().len()
    }

    /// 单请求换号重试硬上限(热值;worker 30s 轮询经 [`Self::update_tuning`] 替换)。
    /// 反雪崩:`messages()` 用它把单请求波及的账号数封顶,而非走遍全组。
    pub fn max_switch_attempts(&self) -> usize {
        self.tuning.read().max_switch_attempts as usize
    }

    /// 请求级等待窗口:请求开始后多久内,其取号还允许触发「降层前先等」。
    /// `0` = 关(每轮都直接降层)。供 worker 的换号重试循环拿它与 `retry_started.elapsed()`
    /// 比,得出本轮的 `allow_tier_hold`。
    pub fn tier_hold_window(&self) -> Duration {
        self.tuning.read().tier_hold_window
    }

    pub fn affinity_migrate_up(&self) -> bool {
        self.tuning.read().affinity_migrate_up
    }

    /// 只读查询某会话在当前调度器中是否已绑定一个「未过期且健康」的亲和主号：
    /// 返回 `Some((account_id, rank, last_access))`。
    /// 用于双通道在 `affinity_migrate_up == false` 时将已有热会话所在的 `(lane, filter, tier)`
    /// 提升至最前，避免高优层恢复时把正在低优层稳定命中缓存的会话强行撕离。
    ///
    /// 锁序：`entries -> affinity`（释放后再查 `quota_window_state` / `model_unavailable`），零嵌套死锁。
    pub fn active_healthy_affinity_primary<F>(
        &self,
        session_key: Option<&str>,
        tenant_key: Option<&str>,
        supports: F,
        view: Option<&GroupView>,
        model: Option<&str>,
    ) -> Option<(String, i64, Instant)>
    where
        F: Fn(&Account) -> bool,
    {
        let raw_key = session_key?;
        let (warmup, mut affinity_ttl) = {
            let t = self.tuning.read();
            (t.warmup.clone(), t.affinity_ttl)
        };
        let now = Instant::now();
        let now_unix = unix_now();
        let found = {
            let mut entries = self.entries.lock();
            let is_gp_pool = Self::is_google_plan_entries(&entries);
            if is_gp_pool {
                affinity_ttl = Duration::from_secs(warmup.gp.affinity_ttl_secs.max(1));
            }
            let scoped_key_owned = match tenant_key {
                Some(tk)
                    if is_gp_pool && warmup.gp.tenant_subset_size > 0 && !tk.is_empty() =>
                {
                    Some(format!("{raw_key}\0t:{tk}"))
                }
                _ => None,
            };
            let key = scoped_key_owned.as_deref().unwrap_or(raw_key);
            let (pid, last_access) = {
                let map = self.affinity.lock();
                let ent = map.get(key)?;
                if now.duration_since(ent.last_access) >= affinity_ttl {
                    return None;
                }
                (ent.primary.clone(), ent.last_access)
            };
            let rank = {
                let e = entries.get_mut(&pid)?;
                let r = rank_of(view, e)?;
                if e.disabled || e.config_disabled || e.account.disabled {
                    return None;
                }
                match Self::entry_gate(e, now, &supports, view, &warmup, now_unix) {
                    Gate::Ok | Gate::GpSpacing(_) => r,
                    _ => return None,
                }
            };
            // 若启用 3P 租户子集选号，先收集同优先层的静态候选，释放 entries 锁后再按
            // 与 `select_and_lease` 完全一致的运行时模型排除口径计算子集（Delta M4，零嵌套锁）。
            let subset_candidates = if is_gp_pool && warmup.gp.tenant_subset_size > 0 {
                tenant_key.filter(|s| !s.is_empty()).map(|tk| {
                    let ids: Vec<String> = entries
                        .values()
                        .filter(|e| {
                            e.account.provider == GOOGLE_PLAN_PROVIDER
                                && !e.config_disabled
                                && !e.account.disabled
                                && rank_of(view, e) == Some(rank)
                                && supports(&e.account)
                        })
                        .map(|e| e.account.account_id.clone())
                        .collect();
                    (tk.to_string(), warmup.gp.tenant_subset_size, ids)
                })
            } else {
                None
            };
            (pid, rank, last_access, subset_candidates)
        };
        if let Some(m) = model {
            if self.is_model_unavailable(&found.0, m) {
                return None;
            }
        }
        if let Some((tk, k, ids)) = found.3 {
            let universe: Vec<String> = ids
                .into_iter()
                .filter(|id| model.is_none_or(|m| !self.is_model_unavailable(id, m)))
                .collect();
            let subset = tenant_preferred_subset(&universe, &tk, k);
            if !subset.contains(&found.0) {
                return None;
            }
        }
        Some((found.0, found.1, found.2))
    }

    /// 非预留只读就绪探测（Delta M3）：检查是否存在此刻 `entry_gate == Gate::Ok`
    /// 且拥有空闲并发许可（且未被标记模型不可用）的账号，
    /// 供双通道决策 `skip_acquire_wait` 时识别“看似未禁用但实则并发满/节流/RPM 满”的低优层。
    pub fn has_immediately_ready_candidate<F>(
        &self,
        supports: F,
        view: Option<&GroupView>,
        model: Option<&str>,
    ) -> bool
    where
        F: Fn(&Account) -> bool,
    {
        let warmup = self.tuning.read().warmup.clone();
        let now = Instant::now();
        let now_unix = unix_now();
        let ready_ids: Vec<String> = {
            let mut entries = self.entries.lock();
            entries
                .values_mut()
                .filter_map(|e| {
                    if e.disabled || e.config_disabled || e.account.disabled {
                        return None;
                    }
                    if e.semaphore.available_permits() == 0 {
                        return None;
                    }
                    (Self::entry_gate(e, now, &supports, view, &warmup, now_unix) == Gate::Ok)
                        .then(|| e.account.account_id.clone())
                })
                .collect()
        };
        ready_ids
            .into_iter()
            .any(|id| model.is_none_or(|m| !self.is_model_unavailable(&id, m)))
    }

    /// 非分层全池耗尽探测（Delta H3）：供双通道按层 pass 校验整条通道是否所有可服务账号均已停用。
    pub(crate) fn is_whole_pool_exhausted<F>(&self, supports: F) -> bool
    where
        F: Fn(&Account) -> bool,
    {
        self.whole_pool_exhausted(&supports)
    }

    /// 冷却自愈 sweep:RateLimited/EmptyResponse 且 disabled_until 已到期 → 重新启用。
    /// 在每轮选号前调用(对齐 kiro.rs acquire 开头的 sweep)。
    fn heal_cooldowns(
        entries: &mut HashMap<String, CredentialState>,
        now: Instant,
        suspend_lifecycle_enabled: bool,
    ) {
        for e in entries.values_mut() {
            if e.disabled
                // 配置停用的号绝不被冷却 sweep 自愈:冷却期内人工停用后,到期
                // 不能自己爬回流量池(对抗审查高#5)。
                && !e.config_disabled
                && e.disabled_reason.map(|r| r.is_cooldown()).unwrap_or(false)
                && e.disabled_until.map(|t| now >= t).unwrap_or(true)
                && codex_persisted_dead_rt_fp(&e.account).is_none()
            {
                if suspend_lifecycle_enabled
                    && e.disabled_reason == Some(DisabledReason::TemporarilySuspended)
                {
                    // 封禁冷却到期不直接满血回轮转:进复活观察期(单飞),用一次
                    // 完整成功证明自己,失败则吃下一档退避/退役。
                    tracing::info!(account = %e.account.account_id,
                        "封禁冷却到期,进入复活观察期(单飞)");
                    e.probation = true;
                    e.suspend_gen += 1;
                } else {
                    tracing::info!(account = %e.account.account_id, "冷却到期,自动重新启用");
                }
                e.disabled = false;
                e.disabled_reason = None;
                e.disabled_until = None;
            }
        }
    }

    /// 本次选号要避开的「网络冷却中」的号。
    ///
    /// 2026-12-22 事故:号的出口代理断了,网络失败既不冷却也不排除,会话亲和把同一批用户反复送回
    /// 坏号,连败 50 次才自动停用,期间全是 502。
    ///
    /// 是**避让不是封禁**:本组没有别的号能接(未停用 + 支持本次模型)时返回空集放行 ——
    /// 本机断网 / 上游整体故障会让所有号一起网络失败,那时绝不能把整池锁死。
    /// 别的号只是忙(并发满 / RPM 满)也算能接:排队等好号,不回头撞坏号。
    /// 与软冷却(draining)不同,已有亲和的会话同样避开:坏号上的会话正是要搬走的。
    fn net_cooled_to_avoid(
        entries: &HashMap<String, CredentialState>,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        wait_until: Option<Instant>,
    ) -> HashSet<String> {
        let cooled = |e: &CredentialState| e.net_cool_until.is_some_and(|t| now < t);
        // 热路径:没有号在冷却时不分配、不求值 supports。
        if !entries.values().any(cooled) {
            return HashSet::new();
        }
        // 429 冷却在本次等号预算(`wait_until`)内到期的号算能接:等它几秒,好过去断线的号上等一遍超时。
        let usable = |e: &CredentialState| {
            !e.disabled
                || (!e.config_disabled
                    && e.disabled_reason == Some(DisabledReason::RateLimited)
                    && e.disabled_until.zip(wait_until).is_some_and(|(t, until)| t <= until))
        };
        let has_other = entries
            .values()
            .any(|e| !cooled(e) && usable(e) && rank_of(view, e).is_some() && supports(&e.account));
        if !has_other {
            return HashSet::new();
        }
        entries.values().filter(|e| cooled(e)).map(|e| e.account.account_id.clone()).collect()
    }

    /// 合格账号 id 集:未禁用 + 不在 exclude(busy)内 + 支持本次模型 + **是本组成员**
    /// + **本分钟 RPM 配额未打满**。`view = None`(未分组请求)时与重构之前逐字节等价。
    ///
    /// 取 `&mut` 是因为 RPM 窗口做懒清理(见 [`CredentialState::rpm_used`]):不设上限的号
    /// 直接短路返回,不产生任何簿记开销,所以对既有部署零影响。
    ///
    /// RPM 上限走 [`CredentialState::effective_rpm_limit`](含暖机):rank 用本请求的
    /// 成员边视图,与选号分层同一口径 —— 同一个号在高优组视图里豁免暖机、在低优组
    /// 视图里被暖机限速,跟随该次请求实际会用的层。
    fn eligible_ids(
        entries: &mut HashMap<String, CredentialState>,
        exclude: &HashSet<String>,
        spacing_excluded: &HashSet<String>,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        warmup: &WarmupTuning,
        now_unix: i64,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for e in entries.values_mut() {
            if exclude.contains(&e.account.account_id)
                || spacing_excluded.contains(&e.account.account_id)
            {
                continue;
            }
            if Self::entry_ok_ignoring_busy(e, now, supports, view, warmup, now_unix) {
                out.push(e.account.account_id.clone());
            }
        }
        out
    }

    /// 单个号是否通过**除 `exclude`(busy)以外**的全部合格谓词。
    ///
    /// 抽出来是为了**杜绝判据漂移**:合格集([`Self::eligible_ids`])、亲和粘性
    /// ([`Self::affinity_primary_if_only_busy`])、溢出伙伴判定三处必须用同一套条件。
    /// 任何一处漏掉一条,亲和就会把「真失效」误判成「只是忙」,于是死等一个永远回不来的号。
    ///
    /// 取 `&mut` 是因为 RPM 窗口做懒清理(见 [`CredentialState::rpm_used`]):不设上限的号
    /// 直接短路返回,不产生任何簿记开销。
    fn entry_ok_ignoring_busy(
        e: &mut CredentialState,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        warmup: &WarmupTuning,
        now_unix: i64,
    ) -> bool {
        Self::entry_gate(e, now, supports, view, warmup, now_unix) == Gate::Ok
    }

    /// 合格谓词的**唯一实现**:返回该号的合格状态,而不只是真假。
    ///
    /// [`Self::entry_ok_ignoring_busy`] = 本函数返回 [`Gate::Ok`],判定顺序与语义和改造前
    /// 逐字节一致;最优控制调度器额外需要知道「不合格但等一会儿就合格」的号还要等多久
    /// (节流 / RPM 窗口 / 429 冷却),以便把它们当成「要等的候选」参与比较 ——
    /// 所以扩展返回值,而不是再写一份谓词(判据漂移的历史教训见上)。
    fn entry_gate(
        e: &mut CredentialState,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        warmup: &WarmupTuning,
        now_unix: i64,
    ) -> Gate {
        // 非本组成员直接出局(rank 同时用于下面的 RPM 上限口径)。
        let Some(rank) = rank_of(view, e) else { return Gate::Out };
        if e.disabled {
            // 只有「429 冷却、到期自愈、未被人工停用」这一种禁用对等待有意义;其余一律出局。
            // supports 仍须满足(与下面同口径,且维持短路顺序:禁用号原本不求值 supports,
            // 这里只对可能入选的冷却号求值)。
            return match (e.disabled_reason, e.disabled_until) {
                (Some(DisabledReason::RateLimited), Some(t))
                    if !e.config_disabled && t > now && supports(&e.account) =>
                {
                    Gate::Cooling(t - now)
                }
                _ => Gate::Out,
            };
        }
        // 纵深防御（Round 4 P0-1）：任何携带匹配 dead RT 锁存的 Codex / Kilo 账号绝不得被选入用户流量。
        if uses_dead_rt_latch(&e.account.provider)
            && (e.invalid_refresh_token_fp.is_some()
                && e.account
                    .extra_str("refresh_token")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(gw_core::error::credential_refresh_token_fp)
                    == e.invalid_refresh_token_fp
                || codex_persisted_dead_rt_fp(&e.account).is_some())
        {
            return Gate::Out;
        }
        if !supports(&e.account) {
            return Gate::Out;
        }
        // 429 节流窗口内不选它,但它**没下线** —— 到点即恢复,不需要 sweep。
        if let Some(t) = e.paced_until {
            if now < t {
                return Gate::Paced(t - now);
            }
        }
        // RPM / 夜间静默窗口 / 3P 小时与日请求上限打满的号本轮不可选。
        let limit = e.effective_rpm_limit(rank, warmup, now_unix, view.map(|v| v.group.as_str()));
        if e.rpm_exhausted(now, limit) {
            return Gate::Rpm(e.rpm_wait(now, limit).unwrap_or(RPM_WINDOW));
        }
        if let Some(d) = e.gp_cap_wait(now, &warmup.gp) {
            return Gate::Rpm(d);
        }
        // 复活观察期单飞:已有在途请求(许可被拿走)就不再发第二个——
        // 冷却刚过的号若在第一个 403 返回前被塞满并发,复活瞬间就会
        // 把多个客户原文并发泼向一个大概率仍被封的号。
        if e.probation && e.semaphore.active() > 0 {
            return Gate::ProbationBusy;
        }
        // Phase 3.2：3P 账号起跑间隔节律窗口排在 429/RPM/cap/probation 之后：
        // 返回 `Gate::GpSpacing(d)` 严格表明「唯一阻塞该号的条件就是短暂起跑间隔」，
        // 亲和主号可据此原地等待而非把热会话踢到其他账号。
        if e.account.provider == GOOGLE_PLAN_PROVIDER {
            if let Some(t) = e.gp_start_spaced_until {
                if now < t {
                    return Gate::GpSpacing(t - now);
                }
            }
        }
        Gate::Ok
    }

    /// 「降层前先等」的判定:若**更高优先层**存在仅因 429 节流而暂不可选的号,返回其中
    /// 最早到期的剩余时间;否则 `None`(照常降层)。不改任何状态,一次持锁扫完。
    ///
    /// 判据与 [`Self::eligible_ids`] 的谓词逐条对齐,**只放开 pace 那一条** —— 否则会为一个
    /// 根本选不中的号(不支持本模型 / 非本组成员 / 已禁用 / permit 被占满)干等,把省钱
    /// 变成纯延迟。`exclude`(busy)也照剔:高层号并发满是容量问题,等不出来。
    ///
    /// 一个号都选不出时返回 `None`,**不拦截**:那条路由 [`Self::acquire_in_group`] 里既有的
    /// paced / queue 分支负责,重复拦截只会让两套预算叠加。
    ///
    /// ⚠️ 本方法跑在 `heal_cooldowns` **之前**(后者在 `select_id` 里)。于是「冷却刚到期、
    /// 还没被 sweep 掉」的号在这里仍读作 `disabled`,不计入基线。后果是极小概率多等一个
    /// 节流窗口(≤ 单轮预算),不会漏等也不会误降层 —— 换取的是不额外拿一次写锁。
    /// 锁只在本方法内持有,**不跨 `await`**:调用方拿到时长后才睡。
    fn tier_hold_wait(
        &self,
        exclude: &HashSet<String>,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
    ) -> Option<Duration> {
        let warmup = self.tuning.read().warmup.clone();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        // 此刻就能选中的最高优先层 = 「不等的话会落到哪一层」的基线。
        let mut best_selectable: Option<i64> = None;
        // 仅因节流不可选的最高优先层 + 该层最早到期时间 = 「等一下能拿到什么」。
        let mut best_paced: Option<(i64, Duration)> = None;
        for e in entries.values_mut() {
            if e.disabled || exclude.contains(&e.account.account_id) || !supports(&e.account) {
                continue;
            }
            let Some(rank) = rank_of(view, e) else { continue };
            let paced_left = e
                .paced_until
                .map(|t| t.saturating_duration_since(now))
                .filter(|d| *d > Duration::ZERO);
            match paced_left {
                // 等一个**没有空闲 permit** 的号是白等:窗口过去了照样租不到,只是把延迟
                // 加给客户。与 `best_available_higher` 用 `available_permits()` 的理由相同
                // (那里也是"高层饱和就别迁")。注意只筛候选、不筛下面的基线 ——
                // 基线要与 `select_id` 的口径逐字节一致,否则会误判"不等就会掉到哪层"。
                Some(_) if e.semaphore.available_permits() == 0 => continue,
                Some(d) => {
                    // 节流窗口过去后 RPM 仍打满 → 照样选不中,等它只是徒增延迟
                    // (对抗审查 [中]:候选侧漏了这一条,而基线侧已经检查了)。
                    if e.rpm_wait(now, e.effective_rpm_limit(rank, &warmup, now_unix, view.map(|v| v.group.as_str())))
                        .is_some_and(|r| r > d)
                    {
                        continue;
                    }
                    let better = match best_paced {
                        None => true,
                        Some((r, m)) => rank < r || (rank == r && d < m),
                    };
                    if better {
                        best_paced = Some((rank, d));
                    }
                }
                None => {
                    // RPM 打满的号此刻**选不中**,不能算进基线 —— 否则会误判"不等也不降层"。
                    // 这是基线与 `select_id`/`eligible_ids` 口径一致的一部分。
                    if e.rpm_exhausted(now, e.effective_rpm_limit(rank, &warmup, now_unix, view.map(|v| v.group.as_str()))) {
                        continue;
                    }
                    if best_selectable.map(|r| rank < r).unwrap_or(true) {
                        best_selectable = Some(rank);
                    }
                }
            }
        }
        let (paced_rank, wait) = best_paced?;
        // 同层还有号能立刻服务时不等 —— 等的意义只在于「不降层」。
        (paced_rank < best_selectable?).then_some(wait)
    }

    /// 「降层前先等**排队号**」的判定:更高优先层若有 `queue_enabled` 的号正在冷却、
    /// 且能在 `budget` 内自愈,返回其中最早到期的剩余时间;否则 `None`(照常降层)。
    ///
    /// 为什么需要它、而 [`Self::tier_hold_wait`] 不够:后者只认 `paced_until`(429 节流
    /// 窗口)。但排队号撞 429 走**二值冷却**的情形很常见 —— 关了 `rate_limit_pace_ms`、
    /// 或撞上 `rate_limit_pace_max_strikes` 熔断退回冷却时都是。生产 G0 高优层 29 个号
    /// 全部 `queue_enabled`、冷却 2s,于是每次 429 都把一批量漏给只有 31 个 permit 的
    /// 低优兜底池,把本已半死的兜底号打到封禁(2026-08-09 用户报障)。
    ///
    /// 口径(用户原话):"只要我有排队模式的号,低优先就不应该吃流量;如果没有,那高优先
    /// 的正常掉到低优先"。所以:
    /// - 只保护 `queue_enabled` 的号 —— 普通高优号冷却仍立即降层(既有语义,见
    ///   `tier_hold_ignores_cooled_down_top_tier`)。
    /// - 只等**预算内会回来**的冷却。1h 封禁(`suspended_cooldown`)远超预算 → 降层,
    ///   这正是"如果没有"的那一半。
    /// - 同层已有号能立刻服务时不等:等的意义只在于不降层。
    /// - 谓词与 [`Self::eligible_ids`] 逐条对齐,**只放开 disabled 那一条**,否则会为一个
    ///   根本选不中的号(不支持本模型/非本组/permit 满)干等,把省钱变成客户干等。
    ///
    /// 锁只在本方法内持有,**不跨 `await`**:调用方拿到时长后才睡。
    fn queue_tier_hold_wait(
        &self,
        exclude: &HashSet<String>,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        budget: Duration,
    ) -> Option<(Duration, usize)> {
        let warmup = self.tuning.read().warmup.clone();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        // 此刻就能选中的最高优先层 = 「不等的话会落到哪一层」的基线。口径必须与
        // `select_id`/`eligible_ids` 一致,否则会误判"不等就会掉到哪层"。
        let mut best_selectable: Option<i64> = None;
        // 仅因冷却不可选的排队号里,最高优先层 + 该层最早到期时间。
        let mut best_cooling: Option<(i64, Duration)> = None;
        // 队列准入容量。口径与 `queue_probe` 一致:只算**开了排队且预算内会回来**的号 ——
        // 撑大 cap 会让等待者远超真实吞吐、全部排到超时。
        let mut cap: usize = 0;
        for e in entries.values_mut() {
            if exclude.contains(&e.account.account_id) || !supports(&e.account) {
                continue;
            }
            let Some(rank) = rank_of(view, e) else { continue };
            if e.disabled {
                // 只有开了排队、且是**冷却类**(会自愈)的禁用才构成等待理由。
                // 额度跑干 / config 禁用不会自己回来,等它等于干等到超时。
                if !queue_enabled(&e.account)
                    || !e.disabled_reason.map(|r| r.is_cooldown()).unwrap_or(false)
                {
                    continue;
                }
                let Some(until) = e.disabled_until else { continue };
                let d = until.saturating_duration_since(now);
                // 已到期(sweep 还没跑到)不算冷却;超预算的(如 1h 封禁)直接放弃。
                if d.is_zero() || d > budget {
                    continue;
                }
                // 等一个 permit 已满的号是白等:冷却过去了照样租不到。理由同
                // `tier_hold_wait` / `best_available_higher` 用 `available_permits()`。
                if e.semaphore.available_permits() == 0 {
                    continue;
                }
                // 冷却到点时 RPM 仍打满 → 照样选不中,等它是白等(对抗审查 [中])。
                // 比较的是**冷却结束那一刻**的配额:rpm_wait 是从现在起的剩余,
                // 若它比冷却更久,说明冷却结束时配额还没滑出窗口。
                if e.rpm_wait(now, e.effective_rpm_limit(rank, &warmup, now_unix, view.map(|v| v.group.as_str())))
                    .is_some_and(|r| r > d)
                {
                    continue;
                }
                // 这个号预算内会回来 → 它的并发计入队列准入容量(口径同 queue_probe)。
                cap = cap.saturating_add(e.account.max_concurrency as usize);
                let better = match best_cooling {
                    None => true,
                    Some((r, m)) => rank < r || (rank == r && d < m),
                };
                if better {
                    best_cooling = Some((rank, d));
                }
            } else if e.paced_until.map(|t| now >= t).unwrap_or(true)
                && !e.rpm_exhausted(now, e.effective_rpm_limit(rank, &warmup, now_unix, view.map(|v| v.group.as_str())))
            {
                // 与 eligible_ids 同口径:未禁用 + 不在节流窗口内 + RPM 未打满 = 此刻可选。
                // RPM 那一条必须带上,否则一个被 RPM 卡住的低层号会被当成"基线可选",
                // 让闸门误判"不等也不会降层"从而放行降层 —— 正好放跑要防的那个场景。
                if best_selectable.map(|r| rank < r).unwrap_or(true) {
                    best_selectable = Some(rank);
                }
            }
        }
        let (cooling_rank, wait) = best_cooling?;
        match best_selectable {
            // 此刻一个号都选不出:交给 `select_id` 的 else 分支(既有 queue/paced/rpm 等待
            // 逻辑),这里不拦 —— 重复拦截会让两套预算叠加。
            None => None,
            // 只有当「不等就会降到更低层」时才等。
            Some(sel) => (cooling_rank < sel).then_some((wait, cap)),
        }
    }

    /// 分层 LRU:在合格集合里取**最高优先级层**(组内 rank 最小),层内选 last_selected_at
    /// 最旧者(None 视为最久未用,平局按 id)。返回选中 id。调用方保证 ids 非空。
    fn tiered_lru(
        entries: &HashMap<String, CredentialState>,
        ids: &[String],
        view: Option<&GroupView>,
    ) -> String {
        let top_priority = ids
            .iter()
            .filter_map(|id| rank_by_id(view, entries, id))
            .min()
            .unwrap_or(i64::MAX);
        ids.iter()
            .filter(|id| rank_by_id(view, entries, id) == Some(top_priority))
            .min_by(|a, b| {
                let ea = entries.get(*a).and_then(|e| e.last_selected_at);
                let eb = entries.get(*b).and_then(|e| e.last_selected_at);
                match (ea, eb) {
                    (None, None) => a.cmp(b),
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (Some(x), Some(y)) => x.cmp(&y),
                }
            })
            .cloned()
            .unwrap_or_else(|| ids[0].clone())
    }

    /// 老会话向上迁移的目标:合格集合里「优先级严格高于 `worse_than` 且此刻**有空闲
    /// permit**」的号,层内 LRU 最旧者;无则 `None`(维持原 primary)。
    ///
    /// 关键用 `available_permits()` 而非仅「未禁用/未 busy」——高优先级层被并发占满
    /// (permit=0)时**不迁**,避免高层饱和(用户抱怨的常态)时每请求空跑
    /// select→try_lease busy→回退的浪费。仅当高层真有空位才迁并转正;跨层横跳频率由调用方
    /// [`MIGRATE_UP_DEBOUNCE`] 去抖硬上限。注:permit 的 select→try_lease 之间仍有 TOCTOU
    /// 竞态窗口(读到有空位但真取时被抢),失败由 acquire_where 的 exclude 重试兜底回落到
    /// 低层,不产生错误状态,仅偶发一次空跑。注:该竞态失败路径也会烧掉 `last_upgrade`
    /// (置位在迁移决策点、早于 try_lease),故不破坏去抖上限——被挤下后 60s 内不再重迁。
    fn best_available_higher(
        entries: &HashMap<String, CredentialState>,
        ids: &[String],
        worse_than: i64,
        view: Option<&GroupView>,
        preferred_os: Option<PreferredOs>,
        codex_mode_policy: CodexClientModePolicy,
    ) -> Option<String> {
        let cands: Vec<String> = ids
            .iter()
            .filter(|id| {
                rank_by_id(view, entries, id).is_some_and(|r| r < worse_than)
                    && entries
                        .get(*id)
                        .is_some_and(|e| e.semaphore.available_permits() > 0)
            })
            .cloned()
            .collect();
        if cands.is_empty() {
            None
        } else if let Some(pref) = preferred_os {
            let steered = Self::steer_by_preferred_os(entries, &cands, view, pref, codex_mode_policy);
            if steered.is_empty() {
                Some(Self::tiered_lru(entries, &cands, view))
            } else {
                Some(Self::tiered_lru(entries, &steered, view))
            }
        } else {
            Some(Self::tiered_lru(entries, &cands, view))
        }
    }

    /// 若本会话的亲和 primary 当前**仅因并发满**而落在 `busy` 里,返回它的 id;否则 `None`。
    ///
    /// 调用方据此决定「短暂等它」而不是把会话改钉到别的号 —— 换号的代价不在延迟,而在
    /// 上游那边多一条「某账号恢复了一段它从未创建过的长历史」的记录(见
    /// [`gw_core::config::SchedulerConfig::affinity_hold_ms`] 的实测数据)。
    ///
    /// 判据**一律走** [`Self::entry_ok_ignoring_busy`],本函数只加两条自己的前置
    /// (有 session_key、primary 确实在 `busy` 里)。
    ///
    /// ⚠️ 曾经在这里手写过一套谓词,与共享版本有**真实语义差异**(对抗评审第三轮 [中]):
    /// 手写版无条件拒 `probation`、共享版只在许可被占时拒;手写版还跳过了 RPM 懒清理的
    /// 顺序。于是「判据不可能漂移」的目标名存实亡 —— 判据只能有一个来源。
    ///
    /// 锁序与 [`Self::select_id`] 一致(先 `entries` 后 `affinity`),不得颠倒。
    fn affinity_primary_if_only_busy(
        &self,
        session_key: Option<&str>,
        busy: &HashSet<String>,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
    ) -> Option<String> {
        let key = session_key?;
        if busy.is_empty() {
            return None;
        }
        let warmup = self.tuning.read().warmup.clone();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        let primary = self.affinity.lock().get(key)?.primary.clone();
        if !busy.contains(&primary) {
            return None;
        }
        let e = entries.get_mut(&primary)?;
        Self::entry_ok_ignoring_busy(e, now, supports, view, &warmup, now_unix)
            .then_some(primary)
    }

    /// 该号此刻是否有空闲并发许可。用于粘性等待:只有真腾出位子才把它从 `busy` 摘掉重试,
    /// 否则白白烧掉换号预算 `attempts`(那是 `total * 5`,几十轮空转就会误报 `AllBusy`)。
    /// select→try_lease 之间仍有 TOCTOU 窗口,失败会被重新标 busy 并回到等待,收敛。
    fn has_free_permit(&self, id: &str) -> bool {
        self.entries
            .lock()
            .get(id)
            .is_some_and(|e| e.semaphore.available_permits() > 0)
    }

    /// 从合格候选中优先挑选**此刻有空闲并发许可**的最高优先级号(优先 `normal`,
    /// `normal` 全满时 fail-open 到有空位的 `draining`,全部满并发才退回 `pool` 分层 LRU)。
    /// 开启过载避让(只有 Codex)时同 main:先在**整个候选集**里挑窗口内过载次数最少的那一档,
    /// 再分层 LRU —— 不把避让限制在最高优先层,否则新会话会落到仍在过载窗口里的顶层号上(审查 S2)。
    fn pick_ready_or_any(
        entries: &HashMap<String, CredentialState>,
        normal: &[String],
        draining: &[String],
        pool: &[String],
        view: Option<&GroupView>,
        now: Instant,
        overload_window: Option<Duration>,
        preferred_os: Option<PreferredOs>,
        codex_mode_policy: CodexClientModePolicy,
    ) -> String {
        let pick = |ids: &[String]| -> String {
            let apply_os = |slice: &[String]| -> String {
                if let Some(pref) = preferred_os {
                    let os_steered =
                        Self::steer_by_preferred_os(entries, slice, view, pref, codex_mode_policy);
                    if !os_steered.is_empty() {
                        return Self::tiered_lru(entries, &os_steered, view);
                    }
                }
                Self::tiered_lru(entries, slice, view)
            };
            let Some(window) = overload_window else {
                return apply_os(ids);
            };
            let steered = Self::steer_by_overloads(entries, ids, now, window);
            let after_overload = if steered.is_empty() { ids } else { &steered };
            apply_os(after_overload)
        };
        let ready_normal: Vec<String> = normal
            .iter()
            .filter(|id| {
                entries
                    .get(*id)
                    .is_some_and(|e| e.semaphore.available_permits() > 0)
            })
            .cloned()
            .collect();
        if !ready_normal.is_empty() {
            return pick(&ready_normal);
        }
        let ready_draining: Vec<String> = draining
            .iter()
            .filter(|id| {
                entries
                    .get(*id)
                    .is_some_and(|e| e.semaphore.available_permits() > 0)
            })
            .cloned()
            .collect();
        if !ready_draining.is_empty() {
            return pick(&ready_draining);
        }
        pick(pool)
    }

    fn is_google_plan_entries(entries: &HashMap<String, CredentialState>) -> bool {
        !entries.is_empty()
            && entries
                .values()
                .all(|e| e.account.provider == GOOGLE_PLAN_PROVIDER)
    }

    /// 按会话亲和原子选号并领并发许可(v52「落在哪个号就认哪个号」):
    /// - 全程在同一 `entries` 临界区内完成 Codex 线程上限/启动间隔复查、3P 租户子集与起跑间隔判定、
    ///   并发许可认领及 RPM 预留，零 TOCTOU、无需退还 RPM；
    /// - 非 3P 通道保留固定溢出伙伴（`ent.overflow`）与上迁对调语义；3P (`google-plan`) 采用纯主号亲和。
    #[allow(clippy::too_many_arguments)]
    fn select_and_lease_inner(
        &self,
        session_key: Option<&str>,
        tenant_key: Option<&str>,
        exclude: &HashSet<String>,
        spacing_excluded: &HashSet<String>,
        now: Instant,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        preferred_os: Option<PreferredOs>,
    ) -> SelectOutcome {
        let (
            warmup,
            overload_window,
            codex_thread_cap,
            codex_start_spacing,
            mut affinity_ttl,
            migrate_up,
            codex_mode_policy,
        ) = {
            let t = self.tuning.read();
            let ow = if self.overload_steering && !t.overload_steer.is_zero() {
                Some(t.overload_steer)
            } else {
                None
            };
            let tc = if self.overload_steering {
                t.codex_max_active_threads
            } else {
                0
            };
            let sp = if self.overload_steering {
                t.codex_start_spacing
            } else {
                Duration::ZERO
            };
            (
                t.warmup.clone(),
                ow,
                tc,
                sp,
                t.affinity_ttl,
                t.affinity_migrate_up,
                t.codex_client_mode_policy,
            )
        };
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        let is_gp_pool = Self::is_google_plan_entries(&entries);
        if is_gp_pool {
            affinity_ttl = Duration::from_secs(warmup.gp.affinity_ttl_secs.max(1));
        }
        Self::heal_cooldowns(&mut entries, now, self.suspend_lifecycle_enabled);
        let eligible = Self::eligible_ids(
            &mut entries,
            exclude,
            spacing_excluded,
            now,
            supports,
            view,
            &warmup,
            now_unix,
        );
        // 严格按「单一优先级层」计算 `google-plan` 的租户首选子集，绝不跨层扁平化，
        // 彻底杜绝 priority=100 账号因哈希排序压过 priority=0 账号造成的跨层优先级反转。
        let tier_gp_subset = |entries: &HashMap<String, CredentialState>,
                              target_rank: i64,
                              tk: &str|
         -> HashSet<String> {
            let universe: Vec<String> = entries
                .values()
                .filter(|e| {
                    e.account.provider == GOOGLE_PLAN_PROVIDER
                        && !e.config_disabled
                        && !e.account.disabled
                        && rank_of(view, e) == Some(target_rank)
                        && supports(&e.account)
                })
                .map(|e| e.account.account_id.clone())
                .collect();
            tenant_preferred_subset(&universe, tk, warmup.gp.tenant_subset_size)
        };
        let primary_in_own_tier_subset =
            |entries: &HashMap<String, CredentialState>, pid: &str| -> bool {
                if warmup.gp.tenant_subset_size == 0 {
                    return true;
                }
                let Some(tk) = tenant_key.filter(|s| !s.is_empty()) else {
                    return true;
                };
                let Some(e) = entries.get(pid) else {
                    return false;
                };
                if e.account.provider != GOOGLE_PLAN_PROVIDER {
                    return true;
                }
                let Some(p_rank) = rank_of(view, e) else {
                    return false;
                };
                tier_gp_subset(entries, p_rank, tk).contains(pid)
            };

        if eligible.is_empty() {
            // 即使其它候选全不可用(如全被 RPM/节流/冷却挡住),若本会话原 primary 仅因先前
            // 并发满留在 `exclude` 里、此刻已腾出并发位且健康,仍应优先收回原主号而不是返回 None;
            // 若原 primary 未在 `exclude` 中且仅被 3P 短起跑间隔挡住，返回 SpacingWait 原地等待。
            // Codex（overload_steering）不走 reclaim，避免绕过 thread_cap 与 start_spacing 检查。
            let mut spacing_wait: Option<(String, Duration)> = None;
            let reclaimed = if let Some(key) = session_key {
                let mut map = self.affinity.lock();
                map.retain(|_, v| now.duration_since(v.last_access) < affinity_ttl);
                if let Some(ent) = map.get_mut(key) {
                    if !self.overload_steering && exclude.contains(&ent.primary) {
                        let primary_ready = primary_in_own_tier_subset(&entries, &ent.primary)
                            && entries.get_mut(&ent.primary).is_some_and(|e| {
                                e.semaphore.available_permits() > 0
                                    && Self::entry_ok_ignoring_busy(
                                        e, now, supports, view, &warmup, now_unix,
                                    )
                            });
                        if primary_ready {
                            let pid = ent.primary.clone();
                            match Self::lease_and_reserve_rpm_locked(
                                &mut entries,
                                &pid,
                                now,
                                now_unix,
                                view,
                                &warmup,
                            ) {
                                Ok(lease) => {
                                    ent.last_access = now;
                                    Some((pid, lease))
                                }
                                Err(_) => None,
                            }
                        } else {
                            None
                        }
                    } else if !spacing_excluded.contains(&ent.primary)
                        && primary_in_own_tier_subset(&entries, &ent.primary)
                    {
                        if let Some(e) = entries.get_mut(&ent.primary) {
                            if let Gate::GpSpacing(wait) =
                                Self::entry_gate(e, now, supports, view, &warmup, now_unix)
                            {
                                spacing_wait = Some((ent.primary.clone(), wait));
                            }
                        }
                        None
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((_chosen, lease)) = reclaimed {
                if let Some(classify) = &self.cost_index {
                    self.ci
                        .lock()
                        .note_pool(classify(&lease.account), now, true, false);
                }
                return SelectOutcome::Leased(lease);
            }
            if let Some((primary, wait)) = spacing_wait {
                return SelectOutcome::SpacingWait {
                    primary,
                    wait,
                    has_backup: false,
                };
            }
            return SelectOutcome::None;
        }

        // ── Codex 拟人化会话上限 (`codex_max_active_threads`) ──
        // 已在本号活跃表中的会话始终豁免；新会话仅从当前活跃线程数 < cap 的账号中选择。
        let thread_ttl = affinity_ttl.min(CODEX_ACTIVE_THREAD_TTL);
        let mut cap_eligible: Vec<String> = Vec::with_capacity(eligible.len());
        let mut cap_blocked_any = false;
        if self.overload_steering {
            for id in &eligible {
                let Some(e) = entries.get_mut(id) else {
                    continue;
                };
                e.codex_threads
                    .retain(|_, last| now.duration_since(*last) < thread_ttl);
                let row_cap = account_thread_cap(&e.account)
                    .map(|c| c as usize)
                    .unwrap_or(codex_thread_cap);
                let counted_here =
                    session_key.is_some_and(|k| e.codex_threads.contains_key(k));
                if row_cap > 0 && !counted_here && e.codex_threads.len() >= row_cap {
                    cap_blocked_any = true;
                    continue;
                }
                cap_eligible.push(id.clone());
            }
            if cap_eligible.is_empty() && cap_blocked_any {
                return SelectOutcome::ThreadCapFull;
            }
        } else {
            cap_eligible = eligible;
        }

        // ── Codex 拟人化请求启动最小间隔 (`codex_start_spacing_ms`, ±20% 抖动) ──
        let mut spacing_ready: Vec<String> = Vec::with_capacity(cap_eligible.len());
        let mut min_spacing_wait: Option<Duration> = None;
        if self.overload_steering && !codex_start_spacing.is_zero() {
            for id in &cap_eligible {
                let Some(e) = entries.get(id) else {
                    continue;
                };
                if let Some(last_start) = e.last_start_at {
                    let seq = e.rpm.lock().seq;
                    let jittered = codex_jittered_spacing(codex_start_spacing, id, seq);
                    let elapsed = now.saturating_duration_since(last_start);
                    if elapsed < jittered {
                        let left = jittered - elapsed;
                        min_spacing_wait = Some(match min_spacing_wait {
                            Some(cur) => cur.min(left),
                            None => left,
                        });
                        continue;
                    }
                }
                spacing_ready.push(id.clone());
            }
            if spacing_ready.is_empty() {
                if let Some(wait) = min_spacing_wait {
                    return SelectOutcome::CodexSpacingWait(wait);
                }
            }
        } else {
            spacing_ready = cap_eligible;
        }
        let eligible = spacing_ready;

        // ── draining 软冷却拆分(codex 对抗评审#5)──
        // 既有谓词(warmup/RPM/probation/exclude/模型能力)已在 eligible_ids 全部跑完,
        // 这里只把合格集**分组**不过滤:draining 是偏好不是封禁。
        // 顺带对到期的 drain_until 做懒清理(软冷却无后台任务,只在选号/上报时观察)。
        let mut normal: Vec<String> = Vec::with_capacity(eligible.len());
        let mut draining: Vec<String> = Vec::new();
        for id in &eligible {
            match entries.get_mut(id).and_then(|e| {
                let d = e.drain_until?;
                if now < d {
                    Some(true)
                } else {
                    e.drain_until = None;
                    e.cuts.clear();
                    tracing::info!(account = %id, "软冷却到期,退出 draining");
                    Some(false)
                }
            }) {
                Some(true) => draining.push(id.clone()),
                _ => normal.push(id.clone()),
            }
        }
        // 无会话亲和的新请求优先 normal;normal 全空才 fail-open 用 draining
        // (两组都来自 eligible,不绕过任何既有闸门——宁可服务也不全池 503)。
        let pool = if normal.is_empty() {
            if !draining.is_empty() {
                tracing::debug!(
                    draining = draining.len(),
                    "合格集全部处于软冷却,fail-open 仍从 draining 选号"
                );
            }
            &eligible
        } else {
            &normal
        };

        // Phase 3.1：租户/客户一致性哈希固定子集选号（仅对 `google-plan` 生效），
        // 严格限定在当前最高可用优先级层 `top_rank` 内计算子集（与 `pick_ready_or_any` 同口径：
        // 优先有空位的 normal -> 有空位的 draining -> pool），绝不跨层颠倒优先级。
        let (pick_normal, pick_draining, pick_pool): (Vec<String>, Vec<String>, Vec<String>) =
            if warmup.gp.tenant_subset_size > 0 && tenant_key.is_some_and(|tk| !tk.is_empty()) {
                let tk = tenant_key.unwrap_or_default();
                let ready_normal_top = normal
                    .iter()
                    .filter(|id| {
                        entries
                            .get(*id)
                            .is_some_and(|e| e.semaphore.available_permits() > 0)
                    })
                    .filter_map(|id| rank_by_id(view, &entries, id))
                    .min();
                let ready_draining_top = draining
                    .iter()
                    .filter(|id| {
                        entries
                            .get(*id)
                            .is_some_and(|e| e.semaphore.available_permits() > 0)
                    })
                    .filter_map(|id| rank_by_id(view, &entries, id))
                    .min();
                let pool_top = pool
                    .iter()
                    .filter_map(|id| rank_by_id(view, &entries, id))
                    .min();
                // Delta M5：始终对着真正产出 `top_rank` 的那一档候选（ready normal / ready draining / pool）
                // 校验租户子集可用性，防止 normal 饱和、draining 有空位时误按空的 `pool` 抛弃 `sub_draining`。
                let (top_rank, active_slice): (Option<i64>, &[String]) =
                    if let Some(tr) = ready_normal_top {
                        (Some(tr), &normal)
                    } else if let Some(tr) = ready_draining_top {
                        (Some(tr), &draining)
                    } else {
                        (pool_top, pool)
                    };

                if let Some(top_rank) = top_rank.filter(|&tr| {
                    active_slice.iter().any(|id| {
                        rank_by_id(view, &entries, id) == Some(tr)
                            && entries
                                .get(id)
                                .is_some_and(|e| e.account.provider == GOOGLE_PLAN_PROVIDER)
                    })
                }) {
                    let subset = tier_gp_subset(&entries, top_rank, tk);
                    let in_top_subset = |id: &String| -> bool {
                        rank_by_id(view, &entries, id) == Some(top_rank) && subset.contains(id)
                    };
                    let sub_normal: Vec<String> = normal
                        .iter()
                        .filter(|id| in_top_subset(id))
                        .cloned()
                        .collect();
                    let sub_draining: Vec<String> = draining
                        .iter()
                        .filter(|id| in_top_subset(id))
                        .cloned()
                        .collect();
                    let sub_pool: Vec<String> = pool
                        .iter()
                        .filter(|id| in_top_subset(id))
                        .cloned()
                        .collect();
                    let sub_active: Vec<&String> = active_slice
                        .iter()
                        .filter(|id| in_top_subset(id))
                        .collect();
                    let subset_has_free = sub_active.iter().any(|id| {
                        entries
                            .get(*id)
                            .is_some_and(|e| e.semaphore.available_permits() > 0)
                    });
                    let top_tier_has_free = active_slice.iter().any(|id| {
                        rank_by_id(view, &entries, id) == Some(top_rank)
                            && entries
                                .get(id)
                                .is_some_and(|e| e.semaphore.available_permits() > 0)
                    });
                    if !sub_active.is_empty() && (subset_has_free || !top_tier_has_free) {
                        (sub_normal, sub_draining, sub_pool)
                    } else {
                        (normal.clone(), draining.clone(), pool.to_vec())
                    }
                } else {
                    (normal.clone(), draining.clone(), pool.to_vec())
                }
            } else {
                (normal.clone(), draining.clone(), pool.to_vec())
            };

        let (chosen, lease) = match session_key {
            None => {
                let id = Self::pick_ready_or_any(
                    &entries,
                    &pick_normal,
                    &pick_draining,
                    &pick_pool,
                    view,
                    now,
                    overload_window,
                    preferred_os,
                    codex_mode_policy,
                );
                let lease = match Self::lease_and_reserve_rpm_locked(
                    &mut entries,
                    &id,
                    now,
                    now_unix,
                    view,
                    &warmup,
                ) {
                    Ok(lease) => lease,
                    Err(LeaseReject::Busy) => return SelectOutcome::Busy(id),
                    Err(LeaseReject::Rpm(_)) => return SelectOutcome::None,
                };
                (id, lease)
            }
            Some(key) => {
                let mut map = self.affinity.lock();
                map.retain(|_, v| now.duration_since(v.last_access) < affinity_ttl);
                let eligible_set: HashSet<&String> = eligible.iter().collect();
                match map.get_mut(key) {
                    None => {
                        let id = Self::pick_ready_or_any(
                            &entries,
                            &pick_normal,
                            &pick_draining,
                            &pick_pool,
                            view,
                            now,
                            overload_window,
                            preferred_os,
                            codex_mode_policy,
                        );
                        let lease = match Self::lease_and_reserve_rpm_locked(
                            &mut entries,
                            &id,
                            now,
                            now_unix,
                            view,
                            &warmup,
                        ) {
                            Ok(lease) => lease,
                            Err(LeaseReject::Busy) => return SelectOutcome::Busy(id),
                            Err(LeaseReject::Rpm(_)) => return SelectOutcome::None,
                        };
                        map.insert(
                            key.to_string(),
                            AffinityEntry {
                                primary: id.clone(),
                                overflow: None,
                                last_access: now,
                                last_upgrade: None,
                            },
                        );
                        (id, lease)
                    }
                    Some(ent) => {
                        let primary_priority =
                            rank_by_id(view, &entries, &ent.primary).unwrap_or(i64::MAX);
                        let primary_subset_ok = primary_in_own_tier_subset(&entries, &ent.primary);
                        let primary_in_scope =
                            eligible_set.contains(&ent.primary) && primary_subset_ok;
                        if primary_in_scope {
                            // primary 当下合格:默认保持粘着(即使在 draining 也守原号);
                            // 仅在显式开启 `affinity_migrate_up` 且过了 60s 去抖窗口时才
                            // 尝试迁回有空闲许可的更高层。
                            let upgrade_cooled = ent
                                .last_upgrade
                                .map_or(true, |t| now.duration_since(t) >= MIGRATE_UP_DEBOUNCE);
                            let upgrade_target = if migrate_up && upgrade_cooled {
                                Self::best_available_higher(
                                    &entries,
                                    &pick_normal,
                                    primary_priority,
                                    view,
                                    preferred_os,
                                    codex_mode_policy,
                                )
                            } else {
                                None
                            };
                            if let Some(higher) = upgrade_target {
                                if let Ok(lease) = Self::lease_and_reserve_rpm_locked(
                                    &mut entries,
                                    &higher,
                                    now,
                                    now_unix,
                                    view,
                                    &warmup,
                                ) {
                                    // 伙伴恰好等于迁移目标时对调(保留旧 primary 作伙伴),
                                    // 防止 primary == overflow 自配对(非 3P 通道)。
                                    if ent.overflow.as_deref() == Some(higher.as_str()) {
                                        ent.overflow = Some(std::mem::replace(
                                            &mut ent.primary,
                                            higher.clone(),
                                        ));
                                    } else {
                                        ent.primary = higher.clone();
                                    }
                                    ent.last_upgrade = Some(now);
                                    ent.last_access = now;
                                    (higher, lease)
                                } else {
                                    let id = ent.primary.clone();
                                    let lease = match Self::lease_and_reserve_rpm_locked(
                                        &mut entries,
                                        &id,
                                        now,
                                        now_unix,
                                        view,
                                        &warmup,
                                    ) {
                                        Ok(lease) => lease,
                                        Err(LeaseReject::Busy) => return SelectOutcome::Busy(id),
                                        Err(LeaseReject::Rpm(_)) => return SelectOutcome::None,
                                    };
                                    ent.last_access = now;
                                    (id, lease)
                                }
                            } else {
                                let id = ent.primary.clone();
                                let lease = match Self::lease_and_reserve_rpm_locked(
                                    &mut entries,
                                    &id,
                                    now,
                                    now_unix,
                                    view,
                                    &warmup,
                                ) {
                                    Ok(lease) => lease,
                                    // primary 仅因并发满拿不到许可:不改钉,交由外层走 affinity_hold / 伙伴溢出。
                                    Err(LeaseReject::Busy) => return SelectOutcome::Busy(id),
                                    Err(LeaseReject::Rpm(_)) => return SelectOutcome::None,
                                };
                                ent.last_access = now;
                                (id, lease)
                            }
                        } else {
                            // 若 primary 仅被 3P 随机起跑间隔 (`gp_start_spaced_until`) 挡住、
                            // 且无需主动向上迁移，则绝不踢到其它空闲账号（保护前缀缓存与思考签名），
                            // 返回 `SpacingWait` 由外层在亲和/截止预算内原地等待后重取原主号。
                            if !exclude.contains(&ent.primary)
                                && !spacing_excluded.contains(&ent.primary)
                                && primary_subset_ok
                            {
                                let upgrade_cooled = ent
                                    .last_upgrade
                                    .map_or(true, |t| now.duration_since(t) >= MIGRATE_UP_DEBOUNCE);
                                let should_migrate_up = migrate_up
                                    && upgrade_cooled
                                    && Self::best_available_higher(
                                        &entries,
                                        &pick_normal,
                                        primary_priority,
                                        view,
                                        preferred_os,
                                        codex_mode_policy,
                                    )
                                    .is_some();
                                if !should_migrate_up {
                                    if let Some(e) = entries.get_mut(&ent.primary) {
                                        if let Gate::GpSpacing(wait) = Self::entry_gate(
                                            e, now, supports, view, &warmup, now_unix,
                                        ) {
                                            return SelectOutcome::SpacingWait {
                                                primary: ent.primary.clone(),
                                                wait,
                                                has_backup: true,
                                            };
                                        }
                                    }
                                }
                            }
                            // primary 不在 eligible_set 中:若它只是先前因并发满被放入 `exclude`,
                            // 而在最后一次亲和等待睡眠期间刚刚腾出了并发位且仍健康,在溢出/改钉前做最后
                            // 一次非阻塞原子复试(Codex 不走 reclaim,避免绕过 spacing/thread_cap)。
                            let reclaimed = if !self.overload_steering
                                && exclude.contains(&ent.primary)
                                && !spacing_excluded.contains(&ent.primary)
                                && primary_subset_ok
                            {
                                let primary_ready = entries.get_mut(&ent.primary).is_some_and(|e| {
                                    e.semaphore.available_permits() > 0
                                        && Self::entry_ok_ignoring_busy(
                                            e, now, supports, view, &warmup, now_unix,
                                        )
                                });
                                if primary_ready {
                                    let pid = ent.primary.clone();
                                    Self::lease_and_reserve_rpm_locked(
                                        &mut entries,
                                        &pid,
                                        now,
                                        now_unix,
                                        view,
                                        &warmup,
                                    )
                                    .ok()
                                    .map(|lease| (pid, lease))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            if let Some((pid, lease)) = reclaimed {
                                ent.last_access = now;
                                (pid, lease)
                            } else {
                                // 非 3P 通道保留固定溢出伙伴语义:primary 仅因并发满(在 exclude 中且
                                // 除 busy 外完全健康)时走固定伙伴,不顶替 primary;3P (`google-plan`) 采用
                                // 纯主号亲和,避免主/副号来回弹跳破坏按号绑定的缓存与签名。
                                let only_busy = !is_gp_pool
                                    && exclude.contains(&ent.primary)
                                    && !spacing_excluded.contains(&ent.primary)
                                    && primary_subset_ok
                                    && entries.get_mut(&ent.primary).is_some_and(|e| {
                                        Self::entry_ok_ignoring_busy(
                                            e, now, supports, view, &warmup, now_unix,
                                        )
                                    });
                                if only_busy {
                                    let reuse = ent
                                        .overflow
                                        .clone()
                                        .filter(|o| eligible_set.contains(o));
                                    match reuse {
                                        Some(o) => {
                                            let lease = match Self::lease_and_reserve_rpm_locked(
                                                &mut entries,
                                                &o,
                                                now,
                                                now_unix,
                                                view,
                                                &warmup,
                                            ) {
                                                Ok(lease) => lease,
                                                Err(LeaseReject::Busy) => {
                                                    return SelectOutcome::Busy(o);
                                                }
                                                Err(LeaseReject::Rpm(_)) => {
                                                    return SelectOutcome::None;
                                                }
                                            };
                                            ent.last_access = now;
                                            (o, lease)
                                        }
                                        None => {
                                            let partner_only_busy =
                                                ent.overflow.as_ref().is_some_and(|o| {
                                                    entries.get_mut(o).is_some_and(|e| {
                                                        Self::entry_ok_ignoring_busy(
                                                            e, now, supports, view, &warmup,
                                                            now_unix,
                                                        )
                                                    })
                                                });
                                            if partner_only_busy {
                                                let id = Self::pick_ready_or_any(
                                                    &entries,
                                                    &pick_normal,
                                                    &pick_draining,
                                                    &pick_pool,
                                                    view,
                                                    now,
                                                    overload_window,
                                                    preferred_os,
                                                    codex_mode_policy,
                                                );
                                                let lease =
                                                    match Self::lease_and_reserve_rpm_locked(
                                                        &mut entries,
                                                        &id,
                                                        now,
                                                        now_unix,
                                                        view,
                                                        &warmup,
                                                    ) {
                                                        Ok(lease) => lease,
                                                        Err(LeaseReject::Busy) => {
                                                            return SelectOutcome::Busy(id);
                                                        }
                                                        Err(LeaseReject::Rpm(_)) => {
                                                            return SelectOutcome::None;
                                                        }
                                                    };
                                                self.affinity_spill_total.fetch_add(
                                                    1,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                );
                                                tracing::debug!(
                                                    primary = %ent.primary,
                                                    partner = ent.overflow.as_deref().unwrap_or("-"),
                                                    temp = %id,
                                                    "主号与伙伴双双并发满,本轮临时用第三个号(不改伙伴)",
                                                );
                                                ent.last_access = now;
                                                (id, lease)
                                            } else {
                                                // 选固定伙伴按分层 LRU(不看 permit,保持上游既有伙伴契约),
                                                // 记录伙伴后再尝试领并发位;若恰好也满,外层将其标 busy
                                                // 并在下一轮进入 `partner_only_busy` 临时溢出。
                                                let id = match preferred_os {
                                                    Some(pref) => {
                                                        let os_steered = Self::steer_by_preferred_os(
                                                            &entries, &pick_pool, view, pref, codex_mode_policy,
                                                        );
                                                        if os_steered.is_empty() {
                                                            Self::tiered_lru(
                                                                &entries, &pick_pool, view,
                                                            )
                                                        } else {
                                                            Self::tiered_lru(
                                                                &entries, &os_steered, view,
                                                            )
                                                        }
                                                    }
                                                    None => Self::tiered_lru(
                                                        &entries, &pick_pool, view,
                                                    ),
                                                };
                                                if ent.overflow.as_deref() != Some(id.as_str()) {
                                                    self.affinity_overflow_total.fetch_add(
                                                        1,
                                                        std::sync::atomic::Ordering::Relaxed,
                                                    );
                                                }
                                                ent.overflow = Some(id.clone());
                                                ent.last_access = now;
                                                let lease =
                                                    match Self::lease_and_reserve_rpm_locked(
                                                        &mut entries,
                                                        &id,
                                                        now,
                                                        now_unix,
                                                        view,
                                                        &warmup,
                                                    ) {
                                                        Ok(lease) => lease,
                                                        Err(LeaseReject::Busy) => {
                                                            return SelectOutcome::Busy(id);
                                                        }
                                                        Err(LeaseReject::Rpm(_)) => {
                                                            return SelectOutcome::None;
                                                        }
                                                    };
                                                (id, lease)
                                            }
                                        }
                                    }
                                } else {
                                    // primary 真失效(或 3P 通道并发满/间隔超预算):
                                    // 选有空闲许可的最高层新号,拿到 lease 后直接改钉转正,绝不回弹。
                                    let id = Self::pick_ready_or_any(
                                        &entries,
                                        &pick_normal,
                                        &pick_draining,
                                        &pick_pool,
                                        view,
                                        now,
                                        overload_window,
                                        preferred_os,
                                        codex_mode_policy,
                                    );
                                    let lease = match Self::lease_and_reserve_rpm_locked(
                                        &mut entries,
                                        &id,
                                        now,
                                        now_unix,
                                        view,
                                        &warmup,
                                    ) {
                                        Ok(lease) => lease,
                                        Err(LeaseReject::Busy) => return SelectOutcome::Busy(id),
                                        Err(LeaseReject::Rpm(_)) => return SelectOutcome::None,
                                    };
                                    if id != ent.primary {
                                        self.affinity_rebind_total
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    ent.primary = id.clone();
                                    // 主号都换了,旧伙伴关系作废,不然会拖着一个无关的号。
                                    ent.overflow = None;
                                    ent.last_access = now;
                                    (id, lease)
                                }
                            }
                        }
                    }
                }
            }
        };

        // Codex 活跃会话登记在同一 `entries` 临界区内、拿到并发许可后提交，
        // 绝不在未领到许可时白占 30 分钟线程名额。
        if self.overload_steering {
            if let Some(key) = session_key {
                if let Some(e) = entries.get_mut(&chosen) {
                    e.codex_threads.insert(key.to_string(), now);
                }
            }
        }
        // 并发许可与 RPM 均已在 lease_and_reserve_rpm_locked 内原子扣减（锁序 entries → ci）。
        if let Some(classify) = &self.cost_index {
            self.ci
                .lock()
                .note_pool(classify(&lease.account), now, true, false);
        }
        SelectOutcome::Leased(lease)
    }

    /// 最优控制调度器的一轮选号(见 [`super::cost_index`] 的模型说明)。
    ///
    /// 全程在**同一个 `entries` 临界区**内完成:合格判定 → 候选快照 → 决策 → 领并发许可
    /// → `last_selected_at` 与 RPM 预留。许可在锁内领到,所以不存在旧版「选中后 try_lease
    /// 失败、要退还 RPM 预留」的竞态;RPM 只在许可到手后才记,不会漏记也不用退。
    ///
    /// 候选集:
    /// - 本线程仍热的号(缓存 TTL 内成功服务过),**任意层都进**。跨层的取舍由
    ///   [`ci::decide`] 的准入层统一判(2026-10-20):此刻有更优层能立刻起跑时,更差层的
    ///   候选整体不参与比较。这里不再自己剔一遍 —— 原来那条 `migrate_up && rank > top_now`
    ///   被准入层严格蕴含(`top_now` 那个冷候选恒在 picks 里且 `wait == 0`,故 gate ≤
    ///   `top_now`),留着就是两处各算一套层,以后给准入层加迟滞会被它悄悄抵消;
    /// - 冷号至多两个:最优先层里指数最低的号(允许等,等价于旧版 tier_hold),以及
    ///   有空位的最高层里能立刻起跑的号。冷号不从 draining(软冷却)的号里挑,除非全都在
    ///   draining(与旧版 fail-open 同口径);已热的 draining 号照样可用(旧版亲和也粘着)。
    fn select_ci(
        &self,
        hints: &PickHints<'_>,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        now: Instant,
        immediate_only: bool,
    ) -> CiPick {
        let Some(classify) = self.cost_index.clone() else { return CiPick::Exhausted };
        // 分层取舍全在 `p.strict_tiers`(= `affinity_migrate_up`)里,本函数不再单独读它。
        let (warmup, p) = {
            let t = self.tuning.read();
            (t.warmup.clone(), t.ci.with_model(self.cost_model))
        };
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        Self::heal_cooldowns(&mut entries, now, self.suspend_lifecycle_enabled);
        let mut state = self.ci.lock();
        state.maybe_sweep(now, p.cache_ttl);
        let dmed = state.dmed();
        let rates = [
            state.pool_rate(PriceClass::Personal, now),
            state.pool_rate(PriceClass::Enterprise, now),
        ];
        let key = hints.pin_key;
        let x = key
            .map_or(0, |k| state.thread_input(k))
            .max(hints.input_tokens_est);

        struct Row {
            id: String,
            cand: ci::Cand,
            draining: bool,
            /// 本线程在记忆时长内在该号上跑过(热度 > 0)。
            touched: bool,
            /// 且仍在缓存 TTL 内(只用于计数口径)。
            hot: bool,
            /// 开了中档目标负载(见 [`preferred_load`]);此刻忙不忙只在新会话时才算。
            preferred: bool,
            waiters: Arc<std::sync::atomic::AtomicU32>,
            /// 本线程此刻正计在该号名下(会话上限对它豁免)。
            counted_here: bool,
            /// 开了会话上限且该号已满、本线程又不计在它名下:不能派。
            over_cap: bool,
        }
        // 每号会话上限(agy):按当前时刻现算的精确计数(见 `CiState::cap_counts`)。上限本身逐号取:
        // 账号 extra `max_active_threads`(热调)优先,没写用全局 `agy_max_active_threads`。
        let cap_model = p.model.thread_cap;
        let cap_counts = cap_model.then(|| state.cap_counts(now, p.cache_ttl));
        let mut rows: Vec<Row> = Vec::new();
        for e in entries.values_mut() {
            let base_wait = match Self::entry_gate(e, now, supports, view, &warmup, now_unix) {
                Gate::Ok => Duration::ZERO,
                // 下限 1ms:剩余恰为 0 的边界上仍按「要等」处理,绝不把 RPM 打满的号当成
                // 能立刻起跑(那会让预留越过上限)。
                Gate::Paced(d) | Gate::GpSpacing(d) | Gate::Rpm(d) | Gate::Cooling(d) => {
                    d.max(Duration::from_millis(1))
                }
                Gate::ProbationBusy | Gate::Out => continue,
            };
            // entry_gate 非 Out ⇒ 是本组成员。
            let rank = rank_of(view, e).unwrap_or(e.default_rank);
            let draining = match e.drain_until {
                Some(d) if now < d => true,
                Some(_) => {
                    e.drain_until = None;
                    e.cuts.clear();
                    tracing::info!(account = %e.account.account_id, "软冷却到期,退出 draining");
                    false
                }
                None => false,
            };
            let class = classify(&e.account);
            let mut wait = base_wait;
            // 个人号起跑间隔:同一瞬间起跑多个请求易 429(2026-09-30 受控实验)。
            if class == PriceClass::Personal && !p.start_spacing.is_zero() {
                if let Some(t) = e.last_start_at {
                    wait = wait.max((t + p.start_spacing).saturating_duration_since(now));
                }
            }
            let waiters_ahead = e.ci_waiters.load(std::sync::atomic::Ordering::Relaxed);
            let free = e.semaphore.available_permits();
            // 在途数由并发位直接算;只有号满载时才去读在途表估「多久轮到」(本段在全局
            // entries 临界区内,不为空闲号额外加锁、分配)。
            let inflight_n = (e.account.max_concurrency.max(1) as usize).saturating_sub(free);
            if free == 0 {
                if waiters_ahead >= ci::MAX_WAITERS_PER_ACCOUNT {
                    continue;
                }
                let elapsed: Vec<Duration> = e
                    .inflight
                    .lock()
                    .iter()
                    .map(|(_, t)| now.saturating_duration_since(*t))
                    .collect();
                wait = wait.max(ci::busy_wait(&elapsed, waiters_ahead, dmed));
            }
            let age = key.and_then(|k| state.touch_age(k, &e.account.account_id, now, p.cache_ttl));
            let warmth = age.map_or(0.0, |a| ci::warmth_with(a, p.cache_ttl, &p.model));
            let hot = age.is_some_and(|a| a <= p.cache_ttl);
            // draining(软冷却)号只留住仍在 TTL 内的热线程;过了 TTL 的老家按陌生号对待 ——
            // 否则记忆时长(30 分钟)几乎覆盖整个软冷却期,它照样被老线程拉回来接活(代码评审)。
            let touched = warmth > 0.0 && (hot || !draining);
            let pool = rates[if class == PriceClass::Personal { 0 } else { 1 }];
            let preferred = preferred_load(&e.account).is_some();
            let counted_here = key.is_some_and(|k| state.counts_toward(k, &e.account.account_id, now, p.cache_ttl));
            let row_cap = if cap_model { account_thread_cap(&e.account).unwrap_or(p.thread_cap) } else { 0 };
            let over_cap = row_cap > 0
                && !counted_here
                && cap_counts
                    .as_ref()
                    .is_some_and(|m| m.get(&e.account.account_id).copied().unwrap_or(0) >= row_cap);
            rows.push(Row {
                id: e.account.account_id.clone(),
                cand: ci::Cand {
                    rank,
                    class,
                    warmth,
                    wait,
                    p429: ci::p429(pool, e.last_429_at.map(|t| now.saturating_duration_since(t))),
                    active: state.active_threads(&e.account.account_id),
                    inflight: inflight_n,
                    last_selected: e.last_selected_at,
                    hop: false,
                },
                draining,
                touched,
                hot,
                preferred,
                waiters: e.ci_waiters.clone(),
                counted_here,
                over_cap,
            });
        }
        // 会话上限:已满、本线程又不计在它名下的号整个拿掉 —— 包括本线程 30 分钟记忆里跑过、
        // 但已安静超过活跃期(或家不可用要搬去)的号:回去也算新增一个会话(Kimi 审查 [高])。
        let capped_out = rows.iter().filter(|r| r.over_cap).count();
        rows.retain(|r| !r.over_cap);
        if rows.is_empty() {
            return if capped_out > 0 { CiPick::ThreadCapFull } else { CiPick::Exhausted };
        }
        let any_touched = rows.iter().any(|r| r.touched);
        // 已经有家的线程改去陌生号要付换号代价(Kiro 的模型里为 0,不影响排序)。
        if any_touched {
            for r in rows.iter_mut().filter(|r| !r.touched) {
                r.cand.hop = true;
            }
        }
        // 中档优先只管**新会话**落点(本线程在记忆时长内没在任何号上跑过)。对已经有家的
        // 线程不抬层:严格分层打开时,一个空着名额、能立刻起跑的冷号会把准入层压到最低,
        // 把老会话从热号上拉走 —— 那就成了「所有请求都往中档号上挤」。
        if !any_touched {
            for r in rows.iter_mut().filter(|r| r.preferred) {
                if entries.get(&r.id).is_some_and(|e| e.takes_preferred_new_thread(now)) {
                    r.cand.rank = PREFERRED_RANK;
                }
            }
        }

        // 冷候选池:本线程没跑过的、不 draining 的号;全都 draining 才 fail-open。
        let cold_pool: Vec<usize> = {
            let normal: Vec<usize> = (0..rows.len())
                .filter(|&i| !rows[i].touched && !rows[i].draining)
                .collect();
            if normal.is_empty() {
                (0..rows.len()).filter(|&i| !rows[i].touched).collect()
            } else {
                normal
            }
        };
        let top_any = cold_pool.iter().map(|&i| rows[i].cand.rank).min();
        let top_now = cold_pool
            .iter()
            .filter(|&&i| rows[i].cand.wait.is_zero())
            .map(|&i| rows[i].cand.rank)
            .min();
        // 子集里按指数取最优(与最终决策同一套排序)。
        let best_in = |idx: Vec<usize>| -> Option<usize> {
            let cands: Vec<ci::Cand> = idx.iter().map(|&i| rows[i].cand.clone()).collect();
            match ci::decide(&cands, x, &p, false) {
                ci::Decision::Go(j) | ci::Decision::Wait(j, _) => Some(idx[j]),
                ci::Decision::Nothing => None,
            }
        };
        // 本线程跑过的号(含已过 TTL 但还在记忆时长内的「老家」)全部进候选,由热度定价。
        let mut picks: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].touched).collect();
        if let Some(t) = top_any {
            if let Some(i) = best_in(cold_pool.iter().copied().filter(|&i| rows[i].cand.rank == t).collect()) {
                picks.push(i);
            }
        }
        if let Some(t) = top_now {
            let now_ids = cold_pool
                .iter()
                .copied()
                .filter(|&i| rows[i].cand.rank == t && rows[i].cand.wait.is_zero())
                .collect();
            if let Some(i) = best_in(now_ids) {
                if !picks.contains(&i) {
                    picks.push(i);
                }
            }
        }
        if picks.is_empty() {
            // rows 非空 ⇒ 要么有跑过的号、要么冷池非空,这里只是兜底。
            return if capped_out > 0 { CiPick::ThreadCapFull } else { CiPick::Exhausted };
        }
        let cands: Vec<ci::Cand> = picks.iter().map(|&i| rows[i].cand.clone()).collect();
        match ci::decide(&cands, x, &p, immediate_only) {
            ci::Decision::Go(j) => {
                let i = picks[j];
                let chosen = rows[i].cand.clone();
                let (chosen_touched, chosen_hot) = (rows[i].touched, rows[i].hot);
                let chosen_counted = rows[i].counted_here;
                let id = rows[i].id.clone();
                let lease = match Self::lease_and_reserve_rpm_locked(
                    &mut entries,
                    &id,
                    now,
                    now_unix,
                    view,
                    &warmup,
                ) {
                    Ok(lease) => lease,
                    Err(LeaseReject::Busy) => {
                        return CiPick::Wait(MIN_TIER_HOLD, rows[i].waiters.clone());
                    }
                    Err(LeaseReject::Rpm(w)) => {
                        return CiPick::Wait(w.min(MIN_TIER_HOLD), rows[i].waiters.clone());
                    }
                };
                state.note_pool(chosen.class, now, true, false);
                // 开了会话上限时:只要本线程此刻不计在该号名下(新会话、安静过期后回来、搬家)
                // 就立刻登记,首轮还在跑时也占住名额,并发进来的新会话不会把号挤爆。
                // 没开上限(Kiro)保持原口径:只有没跑过的号才登记。
                let register = if cap_model { !chosen_counted } else { !chosen_touched };
                if register {
                    state.note_new_home(&id, key, now);
                }
                use std::sync::atomic::Ordering::Relaxed;
                self.ci_decisions.fetch_add(1, Relaxed);
                let kind = if chosen_hot {
                    self.ci_warm.fetch_add(1, Relaxed);
                    "warm"
                } else if chosen_touched {
                    self.ci_stale.fetch_add(1, Relaxed);
                    "stale"
                } else if any_touched {
                    self.ci_cold_move.fetch_add(1, Relaxed);
                    "cold_move"
                } else {
                    self.ci_cold_new.fetch_add(1, Relaxed);
                    "cold_new"
                };
                tracing::debug!(
                    account = %id,
                    thread = key.unwrap_or(""),
                    kind,
                    x,
                    warmth = chosen.warmth,
                    index = ci::index(&chosen, x, &p),
                    p429 = chosen.p429,
                    candidates = cands.len(),
                    "最优控制调度器选号"
                );
                CiPick::Lease(lease)
            }
            ci::Decision::Wait(j, d) => CiPick::Wait(d, rows[picks[j]].waiters.clone()),
            // 确有号因会话上限被拿掉时不退回旧版(它不认上限):交给取号循环报繁忙。
            // 没有号被上限拿掉 = 普通的忙,照旧退回旧版(那里给出正确的等待与错误口径)。
            ci::Decision::Nothing if capped_out > 0 => CiPick::ThreadCapFull,
            ci::Decision::Nothing => CiPick::Exhausted,
        }
    }

    /// 按**句柄**退还一次 RPM 预留(选号成功但没拿到 permit,故未发出上游调用)。
    /// 句柄由 `select_id` 随选中 id 一同返回;`None` = 当时未记账(不限速),no-op。
    /// 句柄制让退还精确命中自己的预留,不会因并发下 deque 尾部错位而退掉别人的
    /// 真实调用(对抗审查 [中]),也不再需要调用方回传视图重算口径。
    #[allow(dead_code)]
    fn rpm_refund(&self, account_id: &str, handle: Option<u64>) {
        if handle.is_none() {
            return;
        }
        let mut entries = self.entries.lock();
        if let Some(e) = entries.get_mut(account_id) {
            e.rpm_refund_latest(handle);
        }
    }

    /// 同一 lease 上**追加**上游调用的原子准入(第 2、3… 次):检查有效 RPM 上限,
    /// 未达限则记账并返回 `true`(放行);**已达限则不记账、返回 `false` —— 调用方
    /// 必须就此打住,走各自的等待/降级/换号语义,不得硬发**(对抗审查 [高]:
    /// 只记不拦时,适应期 RPM=2 的号一次刷新重试就能发出第 3、4 次真实调用)。
    ///
    /// 语义要点:选号时已经**预留**了第一次调用的名额(见 `select_id`),所以主链路的
    /// 首发调用**不该**再调本方法 —— 否则一次调用扣两格。本方法只用于同一 lease 上的
    /// 追加调用:token 刷新后重试、profileArn 修复后重试、Overloaded 退避的每一次重试、
    /// web search 的每一次续轮、人工探针(它不经过 select_id,故自己占一格)。
    ///
    /// 漏调一处 = 该路径的调用不计入 RPM = 号可能因超频被封。
    ///
    /// `view` = 本次请求的成员视图(与选号同口径,对抗审查 [中]:无视图按 default_rank
    /// 会让「成员边低优但 extra.priority 高优」的号的追加调用被豁免/不记账,准入侧
    /// 随后看不到这些真实调用)。人工探针等无分组上下文的调用方传 `None`
    /// (default_rank 口径,取舍见 [`CredentialState::effective_rpm_limit`])。
    ///
    /// 账号已不在池中或已停用返回 `false` 拒绝追加发送。
    pub fn note_upstream_call(&self, account_id: &str, view: Option<&GroupView>) -> bool {
        let now = Instant::now();
        let warmup = self.tuning.read().warmup.clone();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(account_id) else { return false };
        // 已移除 / 配置停用的号拒绝追加发送;运行态冷却只拦 3P(同 is_lease_still_valid,审查 S3)。
        let gp = e.account.provider == GOOGLE_PLAN_PROVIDER;
        if (gp && e.disabled) || e.config_disabled || e.account.disabled {
            return false;
        }
        if e.account.provider == GOOGLE_PLAN_PROVIDER
            && e.gp_start_spaced_until.is_some_and(|t| now < t)
        {
            return false;
        }
        if e.gp_cap_wait(now, &warmup.gp).is_some() {
            return false;
        }
        let rank = rank_of(view, e).unwrap_or(e.default_rank);
        let limit = e.effective_rpm_limit(rank, &warmup, now_unix, view.map(|v| v.group.as_str()));
        // 在单次 SharedRpmWindow 锁内原子检查并预留，跨通道并发调用不会突破共享 RPM 上限。
        if e.try_reserve_rpm(now, limit).is_err() {
            return false;
        }
        e.note_gp_caps(now, &warmup.gp);
        e.note_gp_start_spacing(now, &warmup.gp);
        true
    }

    /// 异步版 [`Self::note_upstream_call`]（M9）：对处于 3P `start_spacing` 窗口内的追加调用，
    /// 先在不持锁状态下等待至起跑节律窗口结束（受 `deadline` 约束），再原子校验并记账 RPM/spacing。
    pub async fn note_upstream_call_paced(
        &self,
        account_id: &str,
        view: Option<&GroupView>,
        deadline: Option<Instant>,
    ) -> bool {
        loop {
            let spacing_wait = {
                let entries = self.entries.lock();
                let Some(e) = entries.get(account_id) else { return false };
                let gp = e.account.provider == GOOGLE_PLAN_PROVIDER;
                if (gp && e.disabled) || e.config_disabled || e.account.disabled {
                    return false;
                }
                if gp {
                    e.gp_start_spaced_until
                        .and_then(|t| t.checked_duration_since(Instant::now()))
                } else {
                    None
                }
            };
            if let Some(wait) = spacing_wait.filter(|d| !d.is_zero()) {
                if let Some(dl) = deadline {
                    let left = dl.saturating_duration_since(Instant::now());
                    if left < wait {
                        return false;
                    }
                }
                tokio::time::sleep(wait).await;
                continue;
            }
            return self.note_upstream_call(account_id, view);
        }
    }

    /// 人工探针 / test-chat 专用的 RPM 准入：允许探测已停用账号以判断是否可复活，但账号已移出池或达 RPM/spacing 上限时仍拒绝。
    pub(crate) fn note_manual_upstream_call(&self, account_id: &str) -> bool {
        let now = Instant::now();
        let warmup = self.tuning.read().warmup.clone();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(account_id) else { return false };
        if e.account.provider == GOOGLE_PLAN_PROVIDER
            && e.gp_start_spaced_until.is_some_and(|t| now < t)
        {
            return false;
        }
        if e.gp_cap_wait(now, &warmup.gp).is_some() {
            return false;
        }
        let limit = e.effective_rpm_limit(e.default_rank, &warmup, now_unix, None);
        if e.try_reserve_rpm(now, limit).is_err() {
            return false;
        }
        e.note_gp_caps(now, &warmup.gp);
        e.note_gp_start_spacing(now, &warmup.gp);
        true
    }

    fn lease_and_reserve_rpm_locked(
        entries: &mut HashMap<String, CredentialState>,
        id: &str,
        now: Instant,
        now_unix: i64,
        view: Option<&GroupView>,
        warmup: &WarmupTuning,
    ) -> Result<AccountLease, LeaseReject> {
        let lease = Self::lease_locked(entries, id, now).ok_or(LeaseReject::Busy)?;
        if let Some(e) = entries.get_mut(id) {
            if let Some(wait) = e.gp_cap_wait(now, &warmup.gp) {
                drop(lease);
                return Err(LeaseReject::Rpm(wait));
            }
            let rank = rank_of(view, e).unwrap_or(e.default_rank);
            let limit =
                e.effective_rpm_limit(rank, warmup, now_unix, view.map(|v| v.group.as_str()));
            if let Err(wait) = e.try_reserve_rpm(now, limit) {
                drop(lease);
                return Err(LeaseReject::Rpm(wait));
            }
            e.last_selected_at = Some(now);
            e.note_gp_caps(now, &warmup.gp);
            e.note_gp_start_spacing(now, &warmup.gp);
        }
        Ok(lease)
    }

    /// 取选中账号的并发许可 + 账号副本。permit 满返回 `None`(调用方标 busy 重试);
    /// 账号不存在返回 `None`。
    #[cfg(test)]
    fn try_lease(&self, id: &str) -> Option<AccountLease> {
        let now = Instant::now();
        let mut entries = self.entries.lock();
        let lease = Self::lease_locked(&mut entries, id, now)?;
        if let Some(classify) = &self.cost_index {
            self.ci.lock().note_pool(classify(&lease.account), now, true, false);
        }
        Some(lease)
    }

    /// 原子认领选中账号的租约：对 Codex（`overload_steering == true`），在**同一把 `entries` 锁内**
    /// 复查 `codex_start_spacing` 与 `codex_max_active_threads` → 领信号量 permit → 提交
    /// `last_start_at` 与 `codex_threads`，彻底消除「选号失败白占线程槽」与「并发击穿启动间隔」。
    #[cfg(test)]
    fn try_lease_selected(&self, id: &str, session_key: Option<&str>) -> LeaseAttempt {
        if !self.overload_steering {
            return match self.try_lease(id) {
                Some(lease) => LeaseAttempt::Acquired(lease),
                None => LeaseAttempt::Busy,
            };
        }
        let (codex_thread_cap, codex_start_spacing, thread_ttl) = {
            let t = self.tuning.read();
            (
                t.codex_max_active_threads,
                t.codex_start_spacing,
                t.affinity_ttl.min(CODEX_ACTIVE_THREAD_TTL),
            )
        };
        let now = Instant::now();
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else {
            return LeaseAttempt::Busy;
        };
        if !codex_start_spacing.is_zero() {
            if let Some(last_start) = e.last_start_at {
                let seq = e.rpm.lock().seq;
                let jittered = codex_jittered_spacing(codex_start_spacing, id, seq);
                let elapsed = now.saturating_duration_since(last_start);
                if elapsed < jittered {
                    return LeaseAttempt::SpacingWait(jittered - elapsed);
                }
            }
        }
        e.codex_threads
            .retain(|_, last| now.duration_since(*last) < thread_ttl);
        let row_cap = account_thread_cap(&e.account)
            .map(|c| c as usize)
            .unwrap_or(codex_thread_cap);
        if let Some(key) = session_key {
            if row_cap > 0 && !e.codex_threads.contains_key(key) && e.codex_threads.len() >= row_cap
            {
                return LeaseAttempt::ThreadCapFull;
            }
        }
        let Some(lease) = Self::lease_locked(&mut entries, id, now) else {
            return LeaseAttempt::Busy;
        };
        if let Some(key) = session_key {
            if let Some(e) = entries.get_mut(id) {
                e.codex_threads.insert(key.to_string(), now);
            }
        }
        if let Some(classify) = &self.cost_index {
            self.ci.lock().note_pool(classify(&lease.account), now, true, false);
        }
        LeaseAttempt::Acquired(lease)
    }

    /// 在**已持有 `entries` 锁**的前提下认领并发许可、登记在途。
    /// [`Self::try_lease`] 与最优控制调度器共用,单飞检查与认领因此总在同一临界区。
    fn lease_locked(
        entries: &mut HashMap<String, CredentialState>,
        id: &str,
        now: Instant,
    ) -> Option<AccountLease> {
        let e = entries.get_mut(id)?;
        if e.probation && e.semaphore.active() > 0 {
            return None;
        }
        let permit = e.semaphore.clone().try_acquire_owned().ok()?;
        e.last_start_at = Some(now);
        let seq = INFLIGHT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        e.inflight.lock().push((seq, now));
        Some(AccountLease {
            account: e.account.clone(),
            _permit: permit,
            suspend_gen: e.suspend_gen,
            cut_epoch: e.epoch,
            credential_gen: e.root_cred_gen,
            at_gen: e.at_gen,
            leased_at: now,
            pin_key: None,
            _inflight: InflightGuard {
                list: e.inflight.clone(),
                done: e.recent_done.clone(),
                id: seq,
                ready: e.anchor_ready.clone(),
            },
        })
    }

    /// 锚点满时按 last_access 淘汰最旧的 1/8,摊薄排序成本。
    fn evict_idle_anchors(anchors: &mut HashMap<String, DarioAnchor>) {
        let mut ages: Vec<(Instant, String)> = anchors
            .iter()
            .map(|(k, a)| (a.last_access, k.clone()))
            .collect();
        ages.sort_unstable();
        for (_, k) in ages.into_iter().take((DARIO_ANCHOR_CAP / 8).max(1)) {
            anchors.remove(&k);
        }
        tracing::warn!(cap = DARIO_ANCHOR_CAP, "Dario 会话锚点达到容量,淘汰最旧一批");
    }

    /// 锚定账号是否处于「等待解决不了」的状态,必须改锚。
    /// 短时 429 不因冷却超过本请求剩余预算而改锚;额度耗尽另走 QuotaExhausted。
    /// 空响应冷却只有超出本请求截止时才算。
    /// 被封的号同样等不好,下一条请求改锚;本条请求不扩散由 chat 循环的
    /// `worth_switching_account` 保证。
    fn anchor_must_move(
        e: &CredentialState,
        model: &str,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        deadline: Instant,
    ) -> bool {
        if e.config_disabled || rank_of(view, e).is_none() || !supports(&e.account) {
            return true;
        }
        if e.quota_windows.get(model).is_some_and(|until| *until > deadline) {
            return true;
        }
        if !e.disabled {
            return false;
        }
        match e.disabled_reason {
            Some(DisabledReason::RateLimited) => false,
            Some(DisabledReason::EmptyResponse) | None => {
                e.disabled_until.is_none_or(|t| t > deadline)
            }
            _ => true,
        }
    }

    /// 不需要改锚的账号此刻的可用性。
    fn anchor_wait(
        e: &mut CredentialState,
        model: &str,
        routable: &dyn Fn(&Account) -> bool,
        now: Instant,
        deadline: Instant,
        limit: Option<u32>,
    ) -> AnchorWait {
        if let Some(until) = e.quota_windows.get(model).filter(|until| **until > now) {
            return AnchorWait::For(until.saturating_duration_since(now));
        }
        if e.disabled {
            return match e.disabled_until {
                Some(t) => AnchorWait::For(t.min(deadline).saturating_duration_since(now)),
                _ => AnchorWait::Fail,
            };
        }
        if !routable(&e.account) {
            return AnchorWait::For(Duration::from_secs(1));
        }
        if let Some(t) = e.paced_until.filter(|t| *t > now) {
            return AnchorWait::For(t - now);
        }
        if let Some(w) = e.rpm_wait(now, limit) {
            return AnchorWait::For(w);
        }
        AnchorWait::Ready
    }

    fn heal_failures_locked(
        entries: &mut HashMap<String, CredentialState>,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
    ) -> bool {
        let mut healed = false;
        for e in entries.values_mut() {
            if rank_of(view, e).is_none() {
                continue;
            }
            if e.disabled
                && e.disabled_reason == Some(DisabledReason::TooManyFailures)
                && supports(&e.account)
            {
                e.disabled = false;
                e.disabled_reason = None;
                e.failure_count = 0;
                healed = true;
            }
        }
        if healed {
            tracing::warn!("可用账号全因连续失败禁用,执行全灭自愈(清零失败计数)");
        }
        healed
    }

    /// 新会话或改锚时选号:优先此刻就能发的号(未禁用、可路由、有并发余量、
    /// 未节流、RPM 未满),没有就选一个能在截止前等到的号。层内 LRU。
    #[allow(clippy::too_many_arguments)]
    fn pick_anchor(
        entries: &mut HashMap<String, CredentialState>,
        model: &str,
        supports: &dyn Fn(&Account) -> bool,
        routable: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        warmup: &WarmupTuning,
        now: Instant,
        now_unix: i64,
        deadline: Instant,
    ) -> Result<String, AcquireError> {
        if entries.is_empty() {
            return Err(AcquireError::Empty);
        }
        let members: Vec<&CredentialState> =
            entries.values().filter(|e| rank_of(view, e).is_some()).collect();
        if members.is_empty() {
            return Err(AcquireError::GroupEmpty);
        }
        if !members.iter().any(|e| supports(&e.account)) {
            return Err(AcquireError::NoModelSupport);
        }
        if !entries.values().any(|e| !e.disabled && supports(&e.account)) {
            Self::heal_failures_locked(entries, supports, view);
        }
        let mut candidates = Vec::new();
        let mut ready = Vec::new();
        for e in entries.values_mut() {
            if Self::anchor_must_move(e, model, supports, view, deadline) {
                continue;
            }
            let rank = rank_of(view, e).unwrap_or(e.default_rank);
            let limit =
                e.effective_rpm_limit(rank, warmup, now_unix, view.map(|v| v.group.as_str()));
            let id = e.account.account_id.clone();
            match Self::anchor_wait(e, model, routable, now, deadline, limit) {
                AnchorWait::Fail => continue,
                AnchorWait::Ready if e.semaphore.available_permits() > 0 && !e.probation => {
                    ready.push(id.clone());
                }
                _ => {}
            }
            candidates.push(id);
        }
        let pool = if ready.is_empty() { candidates } else { ready };
        if pool.is_empty() {
            return Err(AcquireError::AllDisabled);
        }
        Ok(Self::tiered_lru(entries, &pool, view))
    }

    /// Dario 专用选号:同一会话始终锚定一个账号。
    ///
    /// - RPM / 暖机 / 并发满 / 429 节流或冷却 → 原号排队。每段最多
    ///   [`DARIO_WAIT_SEGMENT`],段满继续排,所有轮次共用调用方给的绝对 `deadline`,
    ///   到点报 [`AcquireError::WaitTimeout`];不换号、不返回限速。
    /// - 额度窗口能在截止前恢复 → 等原号；否则至少等待 60 秒再改锚。
    /// - 凭据失效、被封、连续失败停用、配置停用、移出分组、模型不支持、
    ///   空响应冷却超出截止 → 改锚,新锚同样固定,不回弹。
    ///
    /// 锁序 dario_anchors → entries;其它路径不持 dario_anchors。
    pub async fn acquire_anchored<F, R>(
        &self,
        session_key: &str,
        model: &str,
        supports: F,
        routable: R,
        view: Option<&GroupView>,
        deadline: Instant,
    ) -> Result<AccountLease, AcquireError>
    where
        F: Fn(&Account) -> bool,
        R: Fn(&Account) -> bool,
    {
        let key = gw_core::routing::short_hash(&["dario-anchor-v1", session_key]);
        let mut queued = false;
        loop {
            let wake = self.anchor_ready.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            let now = Instant::now();
            if now >= deadline {
                return Err(AcquireError::WaitTimeout);
            }
            let warmup = self.tuning.read().warmup.clone();
            let now_unix = unix_now();
            let wait = {
                let mut anchors = self.dario_anchors.lock();
                let mut entries = self.entries.lock();
                Self::heal_cooldowns(&mut entries, now, self.suspend_lifecycle_enabled);
                let previous = anchors.get(&key).map(|a| a.primary.clone());
                let quota_wait = previous
                    .as_ref()
                    .and_then(|id| entries.get(id))
                    .filter(|e| {
                        !e.config_disabled
                            && rank_of(view, e).is_some()
                            && supports(&e.account)
                            && (e.quota_windows.get(model).is_some_and(|until| *until > deadline)
                                || e.disabled_reason == Some(DisabledReason::QuotaExhausted))
                            && entries.values().any(|other| {
                                other.account.account_id != e.account.account_id
                                    && !Self::anchor_must_move(other, model, &supports, view, deadline)
                            })
                    })
                    .map(|_| {
                        let anchor = anchors.get_mut(&key).unwrap();
                        anchor.last_access = now;
                        let until =
                            *anchor.quota_move_after.get_or_insert(now + DARIO_QUOTA_SWITCH_WAIT);
                        until.saturating_duration_since(now)
                    })
                    .filter(|wait| !wait.is_zero());
                if let Some(wait) = quota_wait {
                    wait
                } else {
                    let keep = previous.clone().filter(|id| {
                        entries
                            .get(id)
                            .is_some_and(|e| !Self::anchor_must_move(e, model, &supports, view, deadline))
                    });
                    let is_existing = keep.is_some();
                    let id = match keep {
                        Some(id) => id,
                        None => Self::pick_anchor(
                            &mut entries,
                            model,
                            &supports,
                            &routable,
                            view,
                            &warmup,
                            now,
                            now_unix,
                            deadline,
                        )?,
                    };
                    if is_existing {
                        let quota_move_after = anchors
                            .get(&key)
                            .filter(|anchor| anchor.primary == id)
                            .filter(|_| {
                                entries.get(&id).is_some_and(|e| {
                                    e.disabled_reason == Some(DisabledReason::QuotaExhausted)
                                        || e.quota_windows.values().any(|until| *until > now)
                                })
                            })
                            .and_then(|anchor| anchor.quota_move_after);
                        anchors.insert(
                            key.clone(),
                            DarioAnchor {
                                primary: id.clone(),
                                last_access: now,
                                quota_move_after,
                            },
                        );
                    }
                    let Some(e) = entries.get_mut(&id) else {
                        return Err(AcquireError::AllDisabled);
                    };
                    let rank = rank_of(view, e).unwrap_or(e.default_rank);
                    let limit =
                        e.effective_rpm_limit(rank, &warmup, now_unix, view.map(|v| v.group.as_str()));
                    let earliest_candidate_wait =
                        |entries: &mut HashMap<String, CredentialState>, fallback: Duration| {
                            entries
                                .values_mut()
                                .filter_map(|cand| {
                                    let r = rank_of(view, cand)?;
                                    if Self::anchor_must_move(cand, model, &supports, view, deadline) {
                                        return None;
                                    }
                                    let lim = cand.effective_rpm_limit(
                                        r,
                                        &warmup,
                                        now_unix,
                                        view.map(|v| v.group.as_str()),
                                    );
                                    match Self::anchor_wait(cand, model, &routable, now, deadline, lim) {
                                        AnchorWait::For(d) => Some(d),
                                        AnchorWait::Ready => Some(DARIO_WAIT_SEGMENT),
                                        AnchorWait::Fail => None,
                                    }
                                })
                                .min()
                                .unwrap_or(fallback)
                        };
                    match Self::anchor_wait(e, model, &routable, now, deadline, limit) {
                        AnchorWait::Fail => return Err(AcquireError::AllDisabled),
                        AnchorWait::For(d) => {
                            if is_existing {
                                d
                            } else {
                                earliest_candidate_wait(&mut entries, d)
                            }
                        }
                        AnchorWait::Ready => {
                            match Self::lease_and_reserve_rpm_locked(
                                &mut entries,
                                &id,
                                now,
                                now_unix,
                                view,
                                &warmup,
                            ) {
                                Ok(lease) => {
                                    if !is_existing {
                                        if let Some(old) = previous {
                                            if old != id {
                                                self.affinity_rebind_total
                                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                                tracing::info!(from = %old, to = %id, "Dario 会话锚定账号不可恢复,改锚");
                                            }
                                        } else if anchors.len() >= DARIO_ANCHOR_CAP {
                                            Self::evict_idle_anchors(&mut anchors);
                                        }
                                        anchors.insert(
                                            key.clone(),
                                            DarioAnchor {
                                                primary: id.clone(),
                                                last_access: now,
                                                quota_move_after: None,
                                            },
                                        );
                                    }
                                    return Ok(lease);
                                }
                                Err(LeaseReject::Rpm(w)) => w,
                                Err(LeaseReject::Busy) => {
                                    // 并发满:租约归还时 anchor_ready 唤醒;新会话同时考虑其他候选号的
                                    // 最早定时恢复(RPM/冷却不会触发 anchor_ready),避免睡满 60s 错过早恢复的备选号。
                                    if is_existing {
                                        DARIO_WAIT_SEGMENT
                                    } else {
                                        earliest_candidate_wait(&mut entries, DARIO_WAIT_SEGMENT)
                                    }
                                }
                            }
                        }
                    }
                }
            };
            let left = deadline_left(Some(deadline));
            if left.is_zero() {
                return Err(AcquireError::WaitTimeout);
            }
            if !queued {
                queued = true;
                self.queued_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let nap = wait
                .clamp(Duration::from_millis(10), DARIO_WAIT_SEGMENT)
                .min(left);
            tokio::select! {
                _ = &mut wake => {}
                _ = tokio::time::sleep(nap) => {}
            }
        }
    }

    /// 选号 + 取并发许可,**无模型过滤**(等价 `acquire_where(_, |_| true)`)。
    /// 供测试与无能力差异的 provider 使用;worker 主链路走 [`Self::acquire_where`]。
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn acquire(&self, session_key: Option<&str>) -> Result<AccountLease, AcquireError> {
        self.acquire_where(session_key, |_| true).await
    }
    /// 选号 + 取并发许可(v52 亲和 + 模型能力过滤)。返回租约;持有期间占并发槽,Drop 释放。
    ///
    /// `supports` 判定账号能否服务本次模型(来自 `Provider::account_supports_model`,
    /// 对齐 kiro.rs opus 过滤):不支持的号从合格集剔除,绝不会被选中——否则 FREE 号
    /// 接 opus 被上游 403 → 误判 TokenInvalid → 永久禁用健康号。
    ///
    /// 流程(对齐 kiro.rs acquire_context_with_session_and_group):
    /// 1. 冷却 sweep + 分层 LRU 亲和选号(合格 = 未禁用 + 非 busy + 支持模型);
    /// 2. 取并发许可,满了把该号记 busy、换下一个号;
    /// 3. 全 busy 但有可用号 → 短 sleep 等并发释放后重试;
    /// 4. 无任何号支持该模型 → NoModelSupport(换时间重试无济于事,与故障区分);
    /// 5. 全禁用且有 TooManyFailures → 全灭自愈(重置失败计数)再试一轮;否则报错。
    pub async fn acquire_where<F>(
        &self,
        session_key: Option<&str>,
        supports: F,
    ) -> Result<AccountLease, AcquireError>
    where
        F: Fn(&Account) -> bool,
    {
        self.acquire_in_group(session_key, supports, None, true).await
    }

    /// [`Self::acquire_where`] + 按分组的成员视图。`view = None` 时与前者**逐字节等价**
    /// (这是"重构不改变现有分组行为"的机械保证,见测试
    /// `view_none_matches_acquire_where_exactly`)。
    ///
    /// 视图与 `supports` 的两点关键差异,别合并二者(见 [`GroupView`] 文档):
    /// - 视图过滤后的空集报 [`AcquireError::GroupEmpty`](503,可重试),
    ///   而非 `NoModelSupport`(400,客户端不重试);
    /// - **自愈按视图收窄**:全灭自愈只复活本组成员,绝不把别的组刚合法禁用的号一起
    ///   复活并清零失败计数(否则连续失败保护对所有组一起失效)。
    /// `allow_tier_hold` = 本轮取号是否允许「降层前先等高优先层的节流窗口」(见
    /// [`Self::tier_hold_wait`])。由调用方按**请求级墙上时钟**决定:请求开头的一小段
    /// 窗口内为便宜号等,窗口外照常降层兜底 —— 封顶的理由见
    /// [`gw_core::config::SchedulerConfig::tier_hold_window_ms`]。
    pub async fn acquire_in_group<F>(
        &self,
        session_key: Option<&str>,
        supports: F,
        view: Option<&GroupView>,
        allow_tier_hold: bool,
    ) -> Result<AccountLease, AcquireError>
    where
        F: Fn(&Account) -> bool,
    {
        self.acquire_in_group_until(session_key, supports, view, allow_tier_hold, None)
            .await
    }

    /// 同 [`Self::acquire_in_group`],但接受一个**请求级绝对截止时刻**。
    ///
    /// 为什么需要(对抗评审 [高]):本函数内部有四条等待分支(亲和粘性 / 降层前等 /
    /// 排队等冷却 / 等 RPM 窗口),每条各有自己的预算,而调用方 `chat` 的
    /// `RETRY_DEADLINE`(180s)是**跨多次 acquire** 的。只靠各分支自己的预算,
    /// 「两次换号各拿一份新预算」就能把 180s 撑爆,客户看到的是比报错更难查的中断。
    ///
    /// 传入 deadline 后:任何一次睡眠都取 `min(本分支剩余, deadline - now)`,
    /// 且 `now >= deadline` 时**所有等待分支直接跳过**(不再新等,只走既有的选号/改选路径)。
    /// `None` = 不设截止(测试与非请求路径用),行为与引入本参数前一致。
    pub async fn acquire_in_group_until<F>(
        &self,
        session_key: Option<&str>,
        supports: F,
        view: Option<&GroupView>,
        allow_tier_hold: bool,
        deadline: Option<Instant>,
    ) -> Result<AccountLease, AcquireError>
    where
        F: Fn(&Account) -> bool,
    {
        self.acquire_with_hints(
            session_key,
            &PickHints::default(),
            supports,
            view,
            allow_tier_hold,
            deadline,
        )
        .await
    }

    /// 同 [`Self::acquire_in_group_until`],外加最优控制调度器的选号提示
    /// (线程钉号键、输入量粗估、等待截止)。worker 主链路走这里。
    ///
    /// - 能力 + 设置都指向 `cost_index` 时:每轮先走 [`Self::select_ci`](代价指数选号,
    ///   可能决定「等」);等待预算用完仍没有能立刻起跑的号、或组内压根没有候选时,
    ///   **本次取号整段退回旧版循环**(由它给出正确的等待与错误口径)。
    /// - 否则:与改造前的旧版循环逐字节一致;`session_key` 仍是旧版亲和键,
    ///   `hints.pin_key` 只用来在成功后维护热度表。
    pub async fn acquire_with_hints<F>(
        &self,
        session_key: Option<&str>,
        hints: &PickHints<'_>,
        supports: F,
        view: Option<&GroupView>,
        allow_tier_hold: bool,
        deadline: Option<Instant>,
    ) -> Result<AccountLease, AcquireError>
    where
        F: Fn(&Account) -> bool,
    {
        let total = self.total();
        if total == 0 {
            return Err(AcquireError::Empty);
        }
        // 尝试预算与 max_failures(禁用阈值)**解耦**:复用会让运维把 max_failures
        // 调到 1 时 busy 几乎不等待、全灭自愈后没机会重选(审查 Architect#6/Minimalist#3)。
        const ACQUIRE_ATTEMPTS_PER_ACCOUNT: usize = 5;
        let max_attempts = (total * ACQUIRE_ATTEMPTS_PER_ACCOUNT).max(2);
        // 排队等冷却的预算(热值)。`started` 是**唯一**的循环边界 —— 等待分支刻意不消耗
        // `attempts`(那是给 busy 换号用的预算),否则号一多就会在等到冷却前先被判 AllBusy。
        let (queue_wait, tier_hold, rpm_wait, mut affinity_hold, gp_cfg) = {
            let t = self.tuning.read();
            let hold = if self.overload_steering && t.affinity_hold.is_zero() {
                t.codex_default_affinity_hold
            } else {
                t.affinity_hold
            };
            (
                t.queue_wait,
                t.tier_hold,
                t.rpm_wait,
                hold,
                t.warmup.gp.clone(),
            )
        };
        let is_gp_pool = Self::is_google_plan_entries(&self.entries.lock());
        if is_gp_pool {
            affinity_hold = Duration::from_millis(gp_cfg.affinity_hold_ms);
        }
        // Phase 3.1 (M7)：启用 3P 租户子集选号时按 tenant_key 隔离调度器亲和键，
        // 防止租户 B 复用租户 A 落在其子集之外的会话亲和钉号。
        let scoped_session_key_owned: Option<String> = match (session_key, hints.tenant_key) {
            (Some(k), Some(tk)) if is_gp_pool && gp_cfg.tenant_subset_size > 0 && !tk.is_empty() => {
                Some(format!("{k}\0t:{tk}"))
            }
            _ => None,
        };
        let session_key = scoped_session_key_owned.as_deref().or(session_key);
        let started = Instant::now();
        // ── 最优控制调度器 ──
        // 一次取号只用一种算法:进循环前快照,中途热切换不来回翻。
        let mut ci_mode = self.cost_index_active();
        let ci_deadline = hints
            .ci_wait_deadline
            .unwrap_or_else(|| started + self.tuning.read().ci.max_wait);
        // 当前登记的等待者名额(RAII;下一轮重新登记时旧的随赋值 Drop)。
        let mut _ci_waiter: Option<CiWaiterGuard> = None;
        // 亲和粘性用**独立时钟**(对抗评审 [中]):与 `started` 共用会让
        // tier_hold / queue_wait / rpm_wait 先花掉的时间把粘性预算提前吃光,
        // 于是「为 busy primary 等多久」取决于此前走过哪些分支,而不是配置值。
        // 首次真正进入粘性分支时才起表。
        let mut affinity_started: Option<Instant> = None;
        // 本轮因粘性而被特意从 `busy` 摘掉的 primary。它的 `try_lease` 若再失败,
        // **不消耗 `attempts`**(对抗评审 [高]):多个等待者同时醒来只有一个抢得到,
        // 其余每轮都记账的话,`total*5` 的换号预算会在还有备用号时先被烧光 → 误报 AllBusy。
        // 这条重试由粘性**时间预算**兜底,不需要也不该占用换号预算。
        let mut sticky_pinned: Option<String> = None;
        // 排队位在**首次**进入等待时取,跨轮持有到 acquire 返回(或 future 被 drop)。
        let mut queue_slot: Option<QueueSlot> = None;
        // RPM 等待者名额同理:首次进入 RPM 等待时取,RAII 归还(见 [`RpmWaiterGuard`])。
        let mut rpm_waiter_slot: Option<RpmWaiterGuard> = None;
        let mut attempts = 0;
        let mut spacing_waits = 0u32;
        let mut busy: HashSet<String> = HashSet::new();
        // Delta H4：独立记录因超出预算而放弃原地间隔等待的亲和主号，
        // 绝不混入 `busy`（避免与并发满状态混在一起引起空转重试）。
        let mut spacing_excluded: HashSet<String> = HashSet::new();
        let mut self_healed = false;

        loop {
            if attempts >= max_attempts {
                return Err(AcquireError::AllBusy);
            }
            let now = Instant::now();
            // 网络冷却中的号在这里统一避开:选号、等待判定、失败诊断都用下面这个 `supports`。
            // 只包在选号里不行 —— 诊断会把被避开的号算成「可用且不忙」,好号只是忙时就误报
            // 全部停用、立刻 503(评审发现)。
            let net_avoid = {
                let entries = self.entries.lock();
                // 429 号「等一等就好」只在 cost_index 还有等号预算时成立;旧循环不为没开排队的号等,
                // 那时把它算成能接会两头落空、直接 503。
                let wait_until = ci_mode.then_some(ci_deadline);
                Self::net_cooled_to_avoid(&entries, now, &supports, view, wait_until)
            };
            let supports = |a: &Account| !net_avoid.contains(&a.account_id) && supports(a);
            // 请求级绝对截止到本轮还剩多少。**四条等待分支的预算都要与它取小**
            // (对抗评审 [高]):否则「每次 acquire 各开一份本地预算」能把调用方的
            // `RETRY_DEADLINE`(180s)撑爆,客户拿到的是比报错更难查的中断。
            // `None` = 不设截止 → `Duration::MAX`,不产生任何额外约束。
            let budget_cap = deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(now));

            if ci_mode {
                // 等待预算(从请求开始算)用完、或请求级截止将至:只在能立刻起跑的号里挑。
                let immediate_only = now >= ci_deadline || budget_cap < MIN_TIER_HOLD;
                match self.select_ci(hints, &supports, view, now, immediate_only) {
                    CiPick::Lease(mut lease) => {
                        lease.pin_key = hints.pin_key.map(Arc::from);
                        return Ok(lease);
                    }
                    CiPick::Wait(d, waiters) => {
                        // 登记为该号的等待者(后来者据此把自己排在后面),睡完回来重新评估。
                        // 与其它等待分支一样**不消耗 `attempts`**;睡眠有下限保证推进,
                        // 由 `ci_deadline` / 请求级截止保证终止。
                        _ci_waiter = Some(CiWaiterGuard::new(waiters));
                        let d = d
                            .max(MIN_TIER_HOLD)
                            .min(budget_cap)
                            .min(deadline_left(deadline));
                        self.ci_waits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        self.ci_wait_ms
                            .fetch_add(d.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
                        tokio::time::sleep(d).await;
                        continue;
                    }
                    CiPick::ThreadCapFull => {
                        use std::sync::atomic::Ordering::Relaxed;
                        if immediate_only {
                            self.ci_thread_cap_rejects.fetch_add(1, Relaxed);
                            return Err(AcquireError::ThreadCapFull);
                        }
                        // 排队:按切片睡,回来重新评估(有号的会话数回落 / 有线程过期就能进)。
                        // 与其它等待分支一样不消耗 `attempts`;由 `ci_deadline` / 请求级截止保证终止。
                        _ci_waiter = None;
                        self.ci_thread_cap_waits.fetch_add(1, Relaxed);
                        let d = ci::WAIT_SLICE
                            .max(MIN_TIER_HOLD)
                            .min(budget_cap)
                            .min(ci_deadline.saturating_duration_since(now).max(MIN_TIER_HOLD));
                        tokio::time::sleep(d).await;
                        continue;
                    }
                    CiPick::Exhausted => {
                        // 退回旧版循环,**不能只复用它的「无候选」分支**:新模式下 `busy`
                        // 恒空,一个只是饱和的池会被那条分支误报成 AllDisabled(503)。
                        ci_mode = false;
                        _ci_waiter = None;
                        self.ci_fallbacks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }

            // ── 会话亲和粘性:primary 仅因并发满时等它,而不是把会话改钉到别的号 ──
            //
            // 动机(2026-08-14 实测,见 `SchedulerConfig::affinity_hold_ms`):轮转派号让
            // 同一会话的相邻两轮落在不同账号上,上游看到的是「一个用户在恢复它从未创建过
            // 的数百轮对话」。当天一批号平均 27.5 会话/小时、73% 换会话率,1 小时死 9 个;
            // 同期存活号是 9.4 / 36%。粘性就是拿一点延迟去买这条特征的消失。
            //
            // 必须放在 `select_id` **之前**:后者一旦跑完就把 primary 改钉到别的号了
            // (「primary 不可用 → 立即改选并当场转正」),先选后等就晚了。同理排在
            // tier_hold 之前——跨层等待也可能把会话推到另一层的号上。
            //
            // 与 tier_hold 一样**刻意不消耗 `attempts`**(那是 busy 换号的预算 `total*5`):
            // 等待轮会跑很多次,记账就会在等到之前先误报 `AllBusy`。循环终止只由
            // `started.elapsed() < affinity_hold` 保证(睡眠有下限,单调递增)。
            //
            // 只有 `has_free_permit` 为真才把它从 `busy` 摘掉重试 —— 无条件摘会让下一轮
            // try_lease 大概率再失败并 `attempts += 1`,几十轮就把预算烧光。
            // 预算耗尽即 fail-open 落回既有改选路径,**绝不把请求挂死**。
            if !affinity_hold.is_zero() {
                if let Some(primary) =
                    self.affinity_primary_if_only_busy(session_key, &busy, now, &supports, view)
                {
                    // **先判预算,再探 permit**(对抗评审 [高]):顺序反过来的话,
                    // 预算已耗尽时只要探测瞬间瞥见空位就会继续追 primary,再输一次竞态
                    // 就重复一轮,兑现不了「耗尽即 fail-open」的承诺。
                    let elapsed = affinity_started.map_or(Duration::ZERO, |t| t.elapsed());
                    // 请求级绝对截止同样是硬边界:两条取小。
                    let remaining = affinity_hold.saturating_sub(elapsed).min(budget_cap);
                    if remaining >= MIN_AFFINITY_HOLD {
                        affinity_started.get_or_insert(now);
                        if self.has_free_permit(&primary) {
                            // 位子腾出来了:摘掉 busy 标记让 select_id 重新选中它。
                            // 这里到 try_lease 之间仍有 TOCTOU 窗口(可能被别人抢走),
                            // 失败会被重新标 busy 并回到本分支继续等 —— 收敛,且因为
                            // `sticky_pinned` 的存在**不烧换号预算**。
                            busy.remove(&primary);
                            sticky_pinned = Some(primary);
                            continue;
                        }
                        // 抖动:同一个号上挂着的多个等待者若同时醒来会一起抢同一个 permit,
                        // 只有一个能成,其余全是空转 + 争锁。取计数器低位确定性散开。
                        let n = self
                            .affinity_held_total
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let jitter = Duration::from_millis(n % 11);
                        tokio::time::sleep(
                            (MIN_AFFINITY_HOLD + jitter)
                                .min(remaining)
                                .min(deadline_left(deadline)),
                        )
                        .await;
                        continue;
                    }
                    tracing::debug!(
                        account = %primary,
                        "亲和粘性预算耗尽,回落改选(本次会换号)"
                    );
                }
            }

            // 降层前先等:高优先层只是被 429 节流(几百毫秒)时,等它回来而不是把这个请求
            // 送给低优先级兜底池。必须在 `select_id` **之前** —— 后者会把会话亲和的 primary
            // 当场改钉到低层号上(「primary 不可用 → 立即改选并当场转正」),先选后等就晚了,
            // 还白烧一次 `MIGRATE_UP_DEBOUNCE` 的去抖额度。
            //
            // 刻意**不消耗 `attempts`**:那是给 busy 换号用的预算(`total * 5`),小组会被
            // 等待循环几轮耗光,把成功变成 `AllBusy`(503)。循环终止只由 `started.elapsed()
            // < tier_hold` 保证(单调 + 睡眠下限 10ms)。理由同上面排队分支的注释。
            // 也**不 `busy.clear()`**:busy 里是 permit 满的号,与节流无关,清掉只会让下一轮
            // 重选到同一个满号并真的烧掉 attempts。
            //
            // 剩余预算不足 `MIN_TIER_HOLD` 就**不再等**:睡不满一个有意义的片刻,却会让
            // 实际等待越过配置声明的上限(审查抓到的边界越界)。预算裁剪必须是**最后**
            // 一步,`.max()` 不能排在它后面。
            if allow_tier_hold && !tier_hold.is_zero() {
                let remaining = tier_hold.saturating_sub(started.elapsed()).min(budget_cap);
                if remaining >= MIN_TIER_HOLD {
                    if let Some(d) = self.tier_hold_wait(&busy, now, &supports, view) {
                        let n = self
                            .tier_held_total
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        // 抖动:同一个号上的多个等待者同时醒来会一起打上游、再撞一片 429。
                        let jitter = Duration::from_millis((n % 7) * 8);
                        // `.max()` 抬完下限后,预算与新鲜截止**必须最后收口**。
                        let wait = (d + jitter)
                            .max(MIN_TIER_HOLD)
                            .min(remaining)
                            .min(deadline_left(deadline));
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                }
            }

            // 降层前先等**排队号的冷却**:排队号(自购速刷号)撞 429 走二值冷却时,
            // 上面的 `tier_hold_wait` 管不到(它只认节流窗口),于是量会漏给低优兜底池。
            // 预算用 `queue_wait`(排队开关本身的预算)而非 `tier_hold` —— 冷却是秒级,
            // 而 `tier_hold_ms` 是为几百毫秒的节流窗口设的,拿它当预算等于永不生效。
            //
            // 与下方 `select_id` else 分支里的排队等待**不重复**:那条只在"一个号都选不出"
            // 时触发,而本闸门治的正是"低优号可选、于是高优号的冷却根本没人等"。
            // 同样刻意**不消耗 `attempts`**(那是 busy 换号的预算)、**不 `busy.clear()`**
            // (busy 里是 permit 满的号,与冷却无关),理由同上面的 tier_hold 分支。
            if !queue_wait.is_zero() {
                // 与请求级绝对截止取小(对抗评审 [高]),理由见 `budget_cap`。
                let remaining = queue_wait.saturating_sub(started.elapsed()).min(budget_cap);
                if remaining >= MIN_TIER_HOLD {
                    if let Some((d, cap)) =
                        self.queue_tier_hold_wait(&busy, now, &supports, view, remaining)
                    {
                        // **必须走队列准入**(对抗审查 [高]):否则任意数量的请求都能在这里
                        // 无界睡眠 —— sleeping future / 连接堆积,冷却结束时惊群一起打上游
                        // 再撞一片 429,而面板的 waiting/queued_total 全程显示 0(失真)。
                        // 队列已满就**不等、直接降层**:这个闸门是"省钱优化",不该为它
                        // 把请求拖到超时。降层本身是用户认可的兜底路径。
                        // 队列已满 → **不等**,直接跌落到下面的 select_id 正常降层。
                        // 这个闸门是"省钱优化",不该为它把请求拖到超时;降层本身就是
                        // 用户认可的兜底路径。不 return AllBusy —— 低优号很可能还能服务。
                        let admitted = queue_slot.is_some()
                            || match self.try_enter_queue(cap) {
                                Some(slot) => {
                                    queue_slot = Some(slot);
                                    true
                                }
                                None => false,
                            };
                        // 队列满就不等,落到下面的 select_id 常规降层。
                        // 不消耗 `attempts`:什么都没尝试过,扣预算会凭空缩短重试机会。
                        if admitted {
                            let n = self
                                .tier_held_total
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            // 抖动:一批等待者同时醒来会一起打上游、再撞一片 429。
                            let jitter = Duration::from_millis((n % 7) * 8);
                            // 上限 200ms 后回来重选:期间可能有同层号先恢复或 permit 释放,
                            // 早点回来比睡满整段更快;冷却未到则下一轮继续等(受 remaining 收敛)。
                            let wait = (d + jitter)
                                .clamp(MIN_TIER_HOLD, Duration::from_millis(200))
                                .min(remaining);
                            tokio::time::sleep(wait).await;
                            continue;
                        }
                        tracing::debug!("队列已满,放弃等高优排队号,按常规降层");
                    }
                }
            }

            let id = match self.select_and_lease_inner(
                session_key,
                hints.tenant_key,
                &busy,
                &spacing_excluded,
                now,
                &supports,
                view,
                hints.preferred_os,
            ) {
                SelectOutcome::Leased(mut lease) => {
                    lease.pin_key = hints.pin_key.map(Arc::from);
                    return Ok(lease);
                }
                SelectOutcome::SpacingWait {
                    primary,
                    wait,
                    has_backup,
                } => {
                    let left = deadline_left(deadline);
                    // Delta M1：同层存在其它可用备号时，原地等待与并发亲和共用 `affinity_hold` 累计预算
                    // （如 `affinity_hold_ms=0` 时绝不空等）；无备号时受 `deadline` 封顶。
                    let max_wait = if has_backup {
                        let elapsed = affinity_started.map_or(Duration::ZERO, |t| t.elapsed());
                        affinity_hold.saturating_sub(elapsed).min(left)
                    } else {
                        left
                    };
                    if !max_wait.is_zero()
                        && wait <= max_wait
                        && (deadline.is_some() || spacing_waits < 8)
                    {
                        if has_backup {
                            affinity_started.get_or_insert(now);
                        }
                        spacing_waits += 1;
                        let sleep_dur = (wait + Duration::from_millis(1)).min(max_wait);
                        tokio::time::sleep(sleep_dur).await;
                        continue;
                    }
                    // Delta H4：等待超出预算时记入独立 `spacing_excluded`，
                    // 有备号则下一轮立即改选备号，无备号则落入 `SelectOutcome::None` 有界等待/返回 AllBusy。
                    spacing_excluded.insert(primary);
                    continue;
                }
                SelectOutcome::CodexSpacingWait(wait) => {
                    let left = deadline_left(deadline);
                    let sleep_for = wait.min(budget_cap).min(left);
                    if sleep_for.is_zero() {
                        return Err(AcquireError::AllBusy);
                    }
                    tokio::time::sleep(sleep_for.max(Duration::from_millis(5)).min(left)).await;
                    continue;
                }
                SelectOutcome::ThreadCapFull => {
                    self.codex_thread_cap_rejects
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return Err(AcquireError::CodexThreadCapFull);
                }
                SelectOutcome::Busy(id) => id,
                SelectOutcome::None => {
                // 无合格号:区分"没号支持该模型" vs "本组无成员" vs "全 busy(有可用但
                // 占满)" vs "全禁用"。计数都只看**支持该模型**的号——不支持的号既救不了
                // busy 等待,也不该让错误从 NoModelSupport 误报成 AllDisabled。
                // `member_any`/`avail_*` 额外过一遍视图:非成员对本组不存在。
                let (
                    supported_any,
                    member_any,
                    avail_total,
                    avail_not_busy,
                    paced_soonest,
                    gp_spacing_soonest,
                    rpm_soonest,
                    probation_busy,
                ) = {
                    let warmup = self.tuning.read().warmup.clone();
                    let now_u = unix_now();
                    let mut entries = self.entries.lock();
                    let mut any = false;
                    let mut member_any = false;
                    let mut avail = 0usize;
                    let mut not_busy = 0usize;
                    let mut paced: Option<Duration> = None;
                    let mut gp_spacing: Option<Duration> = None;
                    let mut rpm_soonest: Option<Duration> = None;
                    let mut probation_busy = false;
                    for e in entries.values_mut() {
                        if !supports(&e.account) {
                            continue;
                        }
                        any = true;
                        let Some(rank) = rank_of(view, e) else { continue };
                        member_any = true;
                        if e.disabled {
                            continue;
                        }
                        avail += 1;
                        if e.probation && e.semaphore.active() > 0 {
                            probation_busy = true;
                            continue;
                        }
                        let eff_limit = e.effective_rpm_limit(
                            rank,
                            &warmup,
                            now_u,
                            view.map(|v| v.group.as_str()),
                        );
                        if let Some(d) = e
                            .rpm_wait(now, eff_limit)
                            .or_else(|| e.gp_cap_wait(now, &warmup.gp))
                        {
                            if d > Duration::ZERO
                                && rpm_soonest.map(|m| d < m).unwrap_or(true)
                            {
                                rpm_soonest = Some(d);
                            }
                            continue;
                        }
                        if e.account.provider == GOOGLE_PLAN_PROVIDER {
                            if let Some(until) = e.gp_start_spaced_until {
                                let d = until.saturating_duration_since(now);
                                if d > Duration::ZERO {
                                    if gp_spacing.map(|m| d < m).unwrap_or(true) {
                                        gp_spacing = Some(d);
                                    }
                                    continue;
                                }
                            }
                        }
                        if let Some(until) = e.paced_until {
                            let d = until.saturating_duration_since(now);
                            if d > Duration::ZERO {
                                if paced.map(|m| d < m).unwrap_or(true) {
                                    paced = Some(d);
                                }
                                continue;
                            }
                        }
                        if !busy.contains(&e.account.account_id) {
                            not_busy += 1;
                        }
                    }
                    (
                        any,
                        member_any,
                        avail,
                        not_busy,
                        paced,
                        gp_spacing,
                        rpm_soonest,
                        probation_busy,
                    )
                };
                if !supported_any {
                    return Err(AcquireError::NoModelSupport);
                }
                if !member_any {
                    return Err(AcquireError::GroupEmpty);
                }
                if avail_total > 0
                    && avail_not_busy == 0
                    && (!busy.is_empty() || probation_busy)
                    && rpm_soonest.is_none()
                {
                    let left = deadline_left(deadline);
                    if left.is_zero() {
                        return Err(AcquireError::AllBusy);
                    }
                    busy.clear();
                    let sleep_for = match gp_spacing_soonest {
                        Some(d) => d.min(Duration::from_millis(50)).min(left),
                        None => Duration::from_millis(50).min(left),
                    };
                    tokio::time::sleep(sleep_for).await;
                    if !spacing_excluded.is_empty() {
                        let after = Instant::now();
                        let entries = self.entries.lock();
                        spacing_excluded.retain(|id| {
                            entries
                                .get(id)
                                .and_then(|e| e.gp_start_spaced_until)
                                .is_some_and(|until| until > after)
                        });
                    }
                    attempts += 1;
                    continue;
                }
                // Phase 3.2：3P 账号随机起跑间隔等待（秒级，不消耗 busy 换号预算 `attempts`）。
                // 若最早到期时间已超出请求剩余截止 `left`，必不可能在截止前放行，直接返回 AllBusy 避免空等。
                if let Some(d) = gp_spacing_soonest {
                    let left = deadline_left(deadline);
                    if left.is_zero() || d > left {
                        return Err(AcquireError::AllBusy);
                    }
                    busy.clear();
                    tokio::time::sleep(d.min(Duration::from_millis(250)).min(left)).await;
                    if !spacing_excluded.is_empty() {
                        let after = Instant::now();
                        let entries = self.entries.lock();
                        spacing_excluded.retain(|id| {
                            entries
                                .get(id)
                                .and_then(|e| e.gp_start_spaced_until)
                                .is_some_and(|until| until > after)
                        });
                    }
                    continue;
                }
                // 号只是在 429 节流窗口内(未下线)→ 等窗口过去再选,**与队列开关无关**:
                // 节流窗口是我方自己设的、几百毫秒量级,不该让它变成客户的 503。
                if let Some(d) = paced_soonest {
                    busy.clear();
                    tokio::time::sleep(d.min(Duration::from_millis(50))).await;
                    attempts += 1;
                    continue;
                }
                // 全禁用:若有 TooManyFailures,做一次全灭自愈(等价重启)再试。
                // 只复活**支持本次模型、且属于本组**的号:opus 请求不该顺手复活无关 FREE
                // 失败号(审查②R Skeptic#4);低价组的请求也不该把正常组刚合法禁用的号
                // 一起复活并清零失败计数——那会让连续失败保护对所有组一起失效。
                //
                // ⚠️ 自愈是**最后手段**,触发条件必须是"整个 worker 池也没救了",不能只看
                // 本组视图(对抗审查 Skeptic#4)。否则一个只含单个坏号的小组,即使 worker
                // 里还有大量健康号,也能每个请求触发一次"全灭"自愈 → 该号被反复复活、
                // 连续失败保护对它彻底失效;而它可能同时属于别的组,污染面不止本组。
                if !hints.disable_whole_pool_heal
                    && !self_healed
                    // 有号正因断线被避开 = 池子没死透,不许据此把连败停用的号放出来。
                    && net_avoid.is_empty()
                    && self.whole_pool_exhausted(&supports)
                    && self.heal_too_many_failures(&supports, view)
                {
                    self_healed = true;
                    attempts += 1;
                    continue;
                }
                // 全禁用:在报错前先看有没有号只是**冷却中**、且会在预算内到期 ——
                // 有就等它自愈,把上游限速在网关内部消化掉,客户端只是变慢而不是拿到 503。
                // 这段等待发生在**响应开始之前**,不涉及协议改动、也不会产生半截流。
                if !queue_wait.is_zero() {
                    let elapsed = started.elapsed();
                    // 排队预算同样与请求级绝对截止取小(对抗评审 [高]):`budget_cap`
                    // 归零后 `probe_left` 也归零,不再新排,直接落到下面的报错/改选路径。
                    let probe_left = queue_wait.saturating_sub(elapsed).min(budget_cap);
                    if !probe_left.is_zero() {
                        if let Some((d, cap)) = self.queue_probe(&supports, view, now, probe_left)
                        {
                            // 队列已满则不排,立刻报错 —— 再挤进来只是陪跑到超时,
                            // 客户等更久、结果一样。容量随可排队号的并发动态变化。
                            // 队列满(含 cap==0)则**不在这里报错**:等待理由可能纯粹是
                            // RPM ——`queue_probe` 刻意不把 RPM 满的号计入 cap(那容量吃不下),
                            // 于是"全部号都开排队且只是 RPM 满"会得到 cap==0 →
                            // try_enter_queue 失败。旧代码在这里 `return AllBusy`,让下面的
                            // rpm_soonest 分支**永远到不了**,请求立刻 503(对抗审查第二轮 [高])。
                            // 改为跌落:若确有 RPM 等待理由,由下面那条分支接管;否则才报错。
                            let admitted = queue_slot.is_some()
                                || match self.try_enter_queue(cap) {
                                    Some(slot) => {
                                        queue_slot = Some(slot);
                                        true
                                    }
                                    None => false,
                                };
                            if admitted {
                                // 上限 200ms:期间可能有并发槽先释放,早点回来重选;
                                // 下限 10ms:d 接近 0 时不空转。
                                tokio::time::sleep(
                                    d.clamp(
                                        Duration::from_millis(10),
                                        Duration::from_millis(200),
                                    )
                                    // 下限抬完再按新鲜截止收口(对抗评审第二轮 [中])。
                                    .min(deadline_left(deadline)),
                                )
                                .await;
                                busy.clear();
                                continue;
                            }
                            // 没排上且没有 RPM 理由 → 真的满了,报可重试错误。
                            if rpm_soonest.is_none() {
                                return Err(AcquireError::AllBusy);
                            }
                        }
                    }
                }
                // 全组都被自己的 RPM 闸卡住:配额一定会滑出窗口,等它,别把 503 抛给客户。
                //
                // 位置在 queue 分支**之后**:那条分支只认 `queue_enabled` 的号,而 RPM 可以
                // 设在任何号上(付费号恰恰不开排队),所以必须自己兜底。
                //
                // 与上面 paced 分支的关键差别 —— **不消耗 `attempts`**:RPM 等待是秒级,
                // 消耗预算会在配额恢复前先被判 AllBusy(对抗审查 [高])。循环终止由预算保证
                // (`queue_wait` 与 `rpm_wait` 取大):超出即落到下面的 AllBusy。
                // 分片 200ms 回来重选:期间可能有别的号恢复或 permit 释放,比睡满更快。
                //
                // 预算不再只认 `queue_wait`(2026-08-11 CUR 组生产事故):排队模式没开
                // (queue_wait=0)时,唯一合格号顶着自己的 rpm_limit/暖机上限,请求一秒都
                // 不等就被误报 AllDisabled 立即 503。`rpm_wait`(默认 10s)让任何组都能
                // 等窗口腾名额;等待发生在响应开始之前,客户端只是变慢。
                let rpm_budget = rpm_wait_budget(queue_wait, rpm_wait);
                if let Some(d) = rpm_soonest {
                    let elapsed = started.elapsed();
                    if elapsed < rpm_budget {
                        // 与请求级绝对截止取小(对抗评审 [高]),理由见 `budget_cap`。
                        let remaining = (rpm_budget - elapsed).min(budget_cap);
                        // 配额恢复需要的时间超过整个预算 → 白等,直接降级报错。
                        if d <= remaining {
                            // 等待者上限(对抗审核 [高]):突发下无界等待 = 连接/task 堆积
                            // + 每轮争抢调度锁,且注定大多数陪跑。抢不到名额就快速失败。
                            if rpm_waiter_slot.is_none() {
                                rpm_waiter_slot = RpmWaiterGuard::acquire(&self.rpm_waiting);
                            }
                            if rpm_waiter_slot.is_some() {
                                tokio::time::sleep(
                                    d.clamp(
                                        Duration::from_millis(10),
                                        Duration::from_millis(200),
                                    )
                                    // 下限抬完再按新鲜截止收口(对抗评审第二轮 [中])。
                                    .min(deadline_left(deadline)),
                                )
                                .await;
                                busy.clear();
                                continue;
                            }
                        }
                    }
                    // 等不到/预算耗尽/等待者满:号没死,只是在自我限速 —— 报
                    // AllRpmLimited(503 与客户端文案同 AllBusy,但日志不再谎称
                    // 「全禁用」或「并发满」)。
                    return Err(AcquireError::AllRpmLimited);
                }
                return Err(AcquireError::AllDisabled);
                }
            };

            // 并发满:标 busy,换号重试（lease_and_reserve_rpm_locked 失败未扣 RPM 也未占位）。
            // 粘性重试(本轮是我们特意把 primary 从 busy 摘掉后重选中它)输掉了
            // TOCTOU 竞态 → **不消耗换号预算**,由粘性时间预算兜底。否则几十个
            // 并发等待者会在还有备用号时把 `total*5` 烧光并误报 AllBusy。
            let sticky_retry = sticky_pinned.as_deref() == Some(id.as_str());
            sticky_pinned = None;
            busy.insert(id);
            if sticky_retry {
                // **必须让步**(对抗评审第二轮 [中]):粘性重试不记 `attempts`,
                // 而「探测到空位 → 摘 busy → continue」这条路径本身不含任何
                // `.await`。竞态连续失败时就成了不让步的热循环 —— 墙上时钟最终
                // 会收敛,但期间会独占 worker 线程、把同 runtime 上别的请求饿着。
                // 让出一次调度即可:抢走 permit 的那个任务本来就该先跑完。
                tokio::task::yield_now().await;
            } else {
                attempts += 1;
            }
        }
    }

    /// 全组排队实况(面板用)。容量口径与 [`Self::queue_probe`] 一致:
    /// 只算**开了排队且当前可服务**的号,跑干/禁用的不计入 —— 否则面板会显示一个
    /// 根本吃不下的容量,运维照它判断就会误以为还有余量。
    pub fn queue_stats(&self) -> QueueStats {
        let warmup = self.tuning.read().warmup.clone();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        let mut st = QueueStats {
            waiting: self.waiting.load(std::sync::atomic::Ordering::Relaxed),
            queued_total: self.queued_total.load(std::sync::atomic::Ordering::Relaxed),
            paced_total: self.paced_total.load(std::sync::atomic::Ordering::Relaxed),
            tier_held_total: self.tier_held_total.load(std::sync::atomic::Ordering::Relaxed),
            affinity_held_total: self
                .affinity_held_total
                .load(std::sync::atomic::Ordering::Relaxed),
            affinity_rebind_total: self
                .affinity_rebind_total
                .load(std::sync::atomic::Ordering::Relaxed),
            affinity_overflow_total: self
                .affinity_overflow_total
                .load(std::sync::atomic::Ordering::Relaxed),
            affinity_spill_total: self
                .affinity_spill_total
                .load(std::sync::atomic::Ordering::Relaxed),
            ci_decisions: self.ci_decisions.load(std::sync::atomic::Ordering::Relaxed),
            ci_warm: self.ci_warm.load(std::sync::atomic::Ordering::Relaxed),
            ci_cold_new: self.ci_cold_new.load(std::sync::atomic::Ordering::Relaxed),
            ci_stale: self.ci_stale.load(std::sync::atomic::Ordering::Relaxed),
            ci_cold_move: self.ci_cold_move.load(std::sync::atomic::Ordering::Relaxed),
            ci_waits: self.ci_waits.load(std::sync::atomic::Ordering::Relaxed),
            ci_wait_ms: self.ci_wait_ms.load(std::sync::atomic::Ordering::Relaxed),
            ci_fallbacks: self.ci_fallbacks.load(std::sync::atomic::Ordering::Relaxed),
            ci_thread_cap_waits: self.ci_thread_cap_waits.load(std::sync::atomic::Ordering::Relaxed),
            ci_thread_cap_rejects: self.ci_thread_cap_rejects.load(std::sync::atomic::Ordering::Relaxed),
            codex_thread_cap_rejects: self.codex_thread_cap_rejects.load(std::sync::atomic::Ordering::Relaxed),
            // 锁序 entries → ci(上面已持 entries)。
            ci_threads: self.ci.lock().threads(),
            ..Default::default()
        };
        let now = Instant::now();
        for e in entries.values_mut() {
            if !queue_enabled(&e.account) {
                continue;
            }
            st.enabled_accounts += 1;
            // 口径必须与 `queue_probe` 一致(对抗审查 [低]):RPM 打满的号此刻**吃不下**,
            // 按满并发计入会让 /health 报出并不存在的可服务容量,误导容量与事故判断。
            // ⚠️ 本方法无视图(全池观测),暖机 rank 按 default_rank 口径
            // (取舍见 effective_rpm_limit 注释)。
            if !e.disabled
                && !e.rpm_exhausted(now, e.effective_rpm_limit(e.default_rank, &warmup, now_unix, None))
            {
                st.capacity = st.capacity.saturating_add(e.account.max_concurrency as usize);
            }
        }
        st
    }

    /// 取一个排队位;已达容量则 `None`(调用方据此**快速失败**,不再堆积)。
    fn try_enter_queue(&self, cap: usize) -> Option<QueueSlot<'_>> {
        use std::sync::atomic::Ordering::Relaxed;
        if cap == 0 {
            return None;
        }
        // fetch_add 后回滚的写法在过冲时可能短暂超一点,但不会漏放守卫;
        // 阈值本身是近似的,不值得为它上 CAS 循环。
        if self.waiting.fetch_add(1, Relaxed) >= cap {
            self.waiting.fetch_sub(1, Relaxed);
            return None;
        }
        self.queued_total.fetch_add(1, Relaxed);
        Some(QueueSlot(&self.waiting))
    }

    /// 排队准入探测:一把锁里同时算出「还要等多久」和「队列容量」。
    ///
    /// 返回 `None` = **没有等得到的号**,此时排队毫无意义,应当立刻报错而不是把客户挂满
    /// 整个预算(那会把容量问题放大成全站卡死):
    /// - 账号没开 `extra.queue_enabled` → 不为它等(见 [`queue_enabled`]);
    /// - **额度跑干**(`QuotaExhausted`)的 `disabled_until` 是 `None`,不构成等待理由;
    /// - `config` 禁用(DB `disabled=1`)同理;
    /// - 到期时刻在 `budget` 之外的(如 1h 的 `TemporarilySuspended`)也算等不到。
    ///
    /// `Some((d, cap))` 的 `cap` = **本组内已开排队的号的并发之和**。用它当在途等待数的
    /// 上限:等待者再多也吃不下更多并发,超出部分只是排在后面陪跑到超时。取 1× 而非
    /// 更大的倍数,是让最坏等待≈一次请求的周转时间,而不是几轮。
    fn queue_probe(
        &self,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
        now: Instant,
        budget: Duration,
    ) -> Option<(Duration, usize)> {
        let warmup = self.tuning.read().warmup.clone();
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        let mut soonest: Option<Duration> = None;
        let mut cap: usize = 0;
        for e in entries.values_mut() {
            let Some(rank) = rank_of(view, e) else { continue };
            if !supports(&e.account) || !queue_enabled(&e.account) {
                continue;
            }
            if !e.disabled {
                // RPM 打满:号还活着,但本窗口内**吃不下**了。既是等待理由(配额会滑出窗口),
                // 也**不得按满并发计入容量** —— 否则一个被 RPM 卡住的号会把 cap 撑大,
                // 等待者远超真实吞吐,全部排到超时(正是排队开关本要防的堆积)。
                if let Some(d) = e.rpm_wait(now, e.effective_rpm_limit(rank, &warmup, now_unix, view.map(|v| v.group.as_str()))) {
                    if d > Duration::ZERO && d <= budget && soonest.map(|m| d < m).unwrap_or(true) {
                        soonest = Some(d);
                    }
                    continue;
                }
                // 正在服务的号:并发全额计入容量。
                cap = cap.saturating_add(e.account.max_concurrency as usize);
                // 号没下线但在 429 节流窗口内:这是**最常见**的"等一下就有"情形,
                // 必须算作等待理由 —— 否则节流一开,全组恰好都在节流窗口时会误报 503。
                if let Some(until) = e.paced_until {
                    let d = until.saturating_duration_since(now);
                    if d > Duration::ZERO && d <= budget && soonest.map(|m| d < m).unwrap_or(true) {
                        soonest = Some(d);
                    }
                }
                continue;
            }
            // 禁用的号只有在**预算内会自愈**时才算数 —— 额度跑干/config 禁用/1h 封禁
            // 既不产生等待理由,也**不得计入容量**。否则一堆跑干的号会把 cap 撑大,
            // 等待者远超真实吞吐,全部排到超时(正是本开关要防的堆积)。
            if !e.disabled_reason.map(|r| r.is_cooldown()).unwrap_or(false) {
                continue;
            }
            let Some(until) = e.disabled_until else { continue };
            let d = until.saturating_duration_since(now);
            if d > budget {
                continue;
            }
            cap = cap.saturating_add(e.account.max_concurrency as usize);
            if soonest.map(|m| d < m).unwrap_or(true) {
                soonest = Some(d);
            }
        }
        soonest.map(|d| (d, cap))
    }

    /// 整个 worker 池(**不看分组视图**)是否已无任何可服务本模型的启用号。
    ///
    /// 这是自愈的前置闸门:自愈语义是"等价重启的最后手段",必须由**全池**告罄触发。
    /// 只看本组视图会让小组把它变成常规操作,见 `acquire_in_group` 里的说明。
    fn whole_pool_exhausted(&self, supports: &dyn Fn(&Account) -> bool) -> bool {
        let entries = self.entries.lock();
        !entries.values().any(|e| !e.disabled && supports(&e.account))
    }

    /// 全灭自愈:若存在 TooManyFailures 禁用的号,清其禁用 + 失败计数(等价重启)。
    /// 只动 `supports` 通过(支持本次模型)**且属于本组**(在 `view` 内)的号。
    /// 返回是否实际恢复了至少一个号。
    ///
    /// 按视图收窄是必须的:自愈由"本组全灭"触发,若复活范围是全局,低价组一次全灭就会
    /// 把正常组刚合法禁用的号一起复活并清零失败计数,连续失败保护对所有组一起失效。
    fn heal_too_many_failures(
        &self,
        supports: &dyn Fn(&Account) -> bool,
        view: Option<&GroupView>,
    ) -> bool {
        let mut entries = self.entries.lock();
        let mut healed = false;
        for e in entries.values_mut() {
            if rank_of(view, e).is_none() {
                continue;
            }
            if e.disabled
                && e.disabled_reason == Some(DisabledReason::TooManyFailures)
                && codex_persisted_dead_rt_fp(&e.account).is_none()
                && supports(&e.account)
            {
                e.disabled = false;
                e.disabled_reason = None;
                e.failure_count = 0;
                healed = true;
            }
        }
        if healed {
            tracing::warn!("组内账号全因连续失败禁用,执行全灭自愈(重置失败计数)");
        }
        healed
    }

    /// 用 DB 最新配置同步账号集(后台周期调用,admin 增删改无需重启 worker):
    /// 新增建态、消失移除(并清其亲和)、已有替换配置副本但保留运行态;
    /// 配置 disabled **翻转**才动 runtime(→true 强制禁用,→false 视为 admin
    /// 显式复活,清运行时禁用)。
    pub fn sync_accounts(&self, accounts: Vec<Arc<Account>>) -> SyncOutcome {
        self.sync_accounts_since(accounts, &self.extra_revisions())
    }

    /// 读取 DB 前捕获版本，发布时只接纳没有被本地更新越过的 extra。
    pub fn sync_accounts_since(&self, accounts: Vec<Arc<Account>>, revisions: &HashMap<String, u64>) -> SyncOutcome {
        let mut out = SyncOutcome::default();
        let mut qw_dirty = false;
        // Round 4 P2-3：遵循全局锁序 DAG `tuning -> entries`，先读 tuning 再锁 entries。
        let codex_default_conc = self.tuning.read().codex_default_max_concurrency;
        let mut entries = self.entries.lock();

        let incoming: HashSet<String> =
            accounts.iter().map(|a| a.account_id.clone()).collect();
        let removed_ids: Vec<String> = entries
            .keys()
            .filter(|id| !incoming.contains(*id))
            .cloned()
            .collect();
        for id in &removed_ids {
            qw_dirty |= self.stage_quota_window(id, None, None);
            entries.remove(id);
            if let Some(shared) = &self.shared_limits {
                shared.prune_unused(id);
            }
            out.removed += 1;
        }

        let mut route_changed_ids: Vec<String> = Vec::new();
        let mut root_cred_cleared_ids: Vec<String> = Vec::new();
        for acc in accounts {
            match entries.get_mut(&acc.account_id) {
                None => {
                    tracing::info!(account = %acc.account_id, "sync:新增账号");
                    let mut state = CredentialState::new_with_codex_default_and_shared(
                        acc,
                        codex_default_conc,
                        self.shared_limits.as_deref(),
                    );
                    state.anchor_ready = self.anchor_ready.clone();
                    entries.insert(state.account.account_id.clone(), state);
                    out.added += 1;
                }
                Some(e) => {
                    let mut acc = (*acc).clone();
                    if revisions.get(&acc.account_id) != Some(&e.extra_revision) {
                        acc.extra = e.account.extra.clone();
                    } else {
                        for (key, change) in &e.pending_extra {
                            match &change.value {
                                Some(value) => { acc.extra.insert(key.clone(), value.clone()); }
                                None => { acc.extra.remove(key); }
                            }
                        }
                    }
                    let acc = Arc::new(acc);
                    let mut bumped_root_gen = false;
                    // 配置 disabled 翻转才动 runtime(同值保持,避免周期 sync 洗状态)。
                    if acc.disabled != e.config_disabled {
                        e.bump_root_cred();
                        bumped_root_gen = true;
                        qw_dirty |= self.stage_quota_window(&acc.account_id, None, None);
                        self.guard_blocked.lock().remove(&acc.account_id);
                        e.config_disabled = acc.disabled;
                        e.disabled_until = None;
                        e.quota_windows.clear();
                        if acc.disabled {
                            e.disabled = true;
                            // 停用时保留 Codex / Kilo invalid_refresh_token_fp，防止未换凭据反复 disabled true->false 绕过锁存。
                            if e.disabled_reason != Some(DisabledReason::ModelRestricted)
                                && !(uses_dead_rt_latch(&acc.provider)
                                    && e.disabled_reason == Some(DisabledReason::InvalidRefreshToken))
                            {
                                e.disabled_reason = None;
                            }
                            tracing::info!(account = %acc.account_id, "sync:配置禁用");
                        } else {
                            let codex_rt_latched_fp = if uses_dead_rt_latch(&acc.provider) {
                                let cur_fp = acc
                                    .extra_str("refresh_token")
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(gw_core::error::credential_refresh_token_fp);
                                if e.invalid_refresh_token_fp.is_some()
                                    && e.invalid_refresh_token_fp == cur_fp
                                {
                                    e.invalid_refresh_token_fp
                                } else {
                                    codex_persisted_dead_rt_fp(&acc)
                                }
                            } else {
                                None
                            };
                            if let Some(dead_fp) = codex_rt_latched_fp {
                                tracing::warn!(
                                    account = %acc.account_id,
                                    "sync:配置启用但 Codex refresh_token 仍与已失效指纹一致，维持 invalid_refresh_token 锁存（请先更换凭据或显式 force=true 重置）"
                                );
                                e.disabled = true;
                                e.disabled_reason = Some(DisabledReason::InvalidRefreshToken);
                                e.invalid_refresh_token_fp = Some(dead_fp);
                            } else {
                                tracing::info!(account = %acc.account_id,
                                    "sync:配置启用(清运行时禁用 + suspend 生命周期)");
                                e.disabled = false;
                                e.disabled_reason = None;
                                e.invalid_refresh_token_fp = None;
                            }
                            e.failure_count = 0;
                            e.degraded_zero_reasoning_streak = 0;
                            e.codex_watchlist_window.clear();
                            // 人工启用 = 原子恢复的运行态一半(库侧清生命周期行由
                            // admin restore_account 同事务完成):退避进度、观察期一并清,
                            // 世代递增使任何在途旧请求的上报失效。
                            e.suspend_streak = 0;
                            e.probation = false;
                            e.suspend_gen += 1;
                            e.epoch = next_cut_epoch();
                            e.cuts.clear();
                            e.drain_until = None;
                            e.clear_network_failure();
                            e.overloads.clear();
                            if self.suspend_lifecycle_enabled {
                                e.persist_rev += 1;
                                self.pending_lifecycle.lock().insert(
                                    acc.account_id.clone(),
                                    (
                                        gw_core::store::SuspendLifecycle {
                                            epoch: e.persist_epoch,
                                            revision: e.persist_rev,
                                            ..Default::default()
                                        },
                                        false,
                                    ),
                                );
                            }
                        }
                    }
                    // 并发上限变化（或双通道共享门控）：原地调整容量，绝不替换门控对象，
                    // 彻底杜绝缩容/扩容瞬间因旧租约持旧池导致并发超发。
                    let conc = if acc.provider == CODEX_PROVIDER && acc.max_concurrency == 0 {
                        codex_default_conc.max(1)
                    } else {
                        acc.max_concurrency.max(1) as usize
                    };
                    if let Some(shared) = &self.shared_limits {
                        let shared_gate = shared.sync_concurrency(&acc.account_id, conc);
                        if !Arc::ptr_eq(&e.semaphore, &shared_gate) {
                            e.semaphore = shared_gate;
                        }
                    } else if acc.max_concurrency != e.account.max_concurrency
                        || (acc.provider == CODEX_PROVIDER && acc.max_concurrency == 0)
                    {
                        e.semaphore.set_capacity(conc);
                    }
                    e.default_rank = acc
                        .extra
                        .get("priority")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(100);
                    let is_google_plan = acc.provider == "google-plan";
                    if route_changed(&e.account, &acc) {
                        tracing::info!(account = %acc.account_id,
                            "sync:上游落点变了,清掉该号的模型不可用标记");
                        route_changed_ids.push(acc.account_id.clone());
                    }
                    let agy_channel_toggled = acc.provider == "agy"
                        && e.account
                            .extra
                            .get("agy_disabled")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                            != acc
                                .extra
                                .get("agy_disabled")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                    if (is_google_plan && google_plan_route_changed(&e.account, &acc))
                        || agy_channel_toggled
                    {
                        tracing::info!(account = %acc.account_id,
                            "sync:3P 出口代理/通道启停变了,清掉该号的模型不可用标记并推进凭据世代");
                        route_changed_ids.push(acc.account_id.clone());
                        if !bumped_root_gen {
                            e.bump_root_cred();
                            bumped_root_gen = true;
                        }
                    }
                    let root_cred_changed = root_identity_creds_differ(&e.account.extra, &acc.extra);
                    let at_cred_changed = !root_cred_changed
                        && (gw_core::account::access_token_differs(&e.account.extra, &acc.extra)
                            || gw_core::account::PRIMARY_CREDENTIAL_EXTRA_KEYS
                                .iter()
                                .any(|k| extra_non_null(&e.account.extra, k) != extra_non_null(&acc.extra, k)));
                    if root_cred_changed {
                        if !bumped_root_gen {
                            e.bump_root_cred();
                        }
                        out.credentials_changed.push(acc.account_id.clone());
                        out.root_credentials_changed.push(acc.account_id.clone());
                    } else if at_cred_changed {
                        // H3：纯 AT 刷新只推进 at_gen，不推进 root_cred_gen。
                        e.bump_at_only();
                        out.credentials_changed.push(acc.account_id.clone());
                    }
                    // 自动清除运行时禁用：
                    // - google-plan（3P 7 天重授自愈）与 kilo（30 天 Device Code 原位续签自愈）：
                    //   更换根凭据后清全部非封禁运行时禁用与配额冷却；
                    // - codex（B11）：更换有效新凭据后自动解除 `InvalidRefreshToken` 禁用与失败指纹锁存，
                    //   避免管理员通过 PATCH/重新导入换完新 token 后仍卡死在无效 RT 状态。
                    if (is_google_plan || acc.provider == "kilo")
                        && root_cred_changed
                        && !e.config_disabled
                    {
                        qw_dirty |=
                            self.clear_runtime_state_on_root_cred_change(&acc.account_id, e, "sync");
                        root_cred_cleared_ids.push(acc.account_id.clone());
                    } else if acc.provider == "codex"
                        && root_cred_changed
                        && !e.config_disabled
                        && e.disabled_reason == Some(DisabledReason::InvalidRefreshToken)
                        && codex_persisted_dead_rt_fp(&acc).is_none()
                    {
                        let new_rt_fp = acc
                            .extra_str("refresh_token")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(gw_core::error::credential_refresh_token_fp);
                        let rt_changed_from_dead = match (e.invalid_refresh_token_fp, new_rt_fp) {
                            (Some(dead_fp), Some(cur_fp)) => cur_fp != dead_fp,
                            (Some(_), None) => false,
                            (None, _) => true,
                        };
                        if rt_changed_from_dead {
                            tracing::info!(
                                account = %acc.account_id,
                                "sync:codex refresh_token 已更新，自动清除 invalid_refresh_token 运行时禁用"
                            );
                            e.disabled = false;
                            e.disabled_reason = None;
                            e.disabled_until = None;
                            e.invalid_refresh_token_fp = None;
                            e.failure_count = 0;
                            root_cred_cleared_ids.push(acc.account_id.clone());
                        }
                    }
                    // Round 4 P0-1：只要同步吸收后的 Codex / Kilo 账号携带匹配当前 RT 的 persisted `rt_dead_fp`，
                    // 无论原状态是否启用，必须同步拉入 InvalidRefreshToken 运行态禁用，绝不留“启用却挂死 RT”黑洞。
                    if uses_dead_rt_latch(&acc.provider) {
                        if let Some(dead_fp) = codex_persisted_dead_rt_fp(&acc) {
                            apply_codex_dead_rt_latch(e, dead_fp);
                        }
                    }
                    e.account = acc;
                }
            }
        }
        // 清掉指向已移除账号的亲和(下次该会话自然重选)。
        //
        // ⚠️ **仍持有 `entries` 锁**(对抗评审第四轮 [中]):先 `drop(entries)` 再清亲和
        // 的话,两个重叠的 `sync_accounts`(公开 `&self` API,代码里没有任何东西保证不
        // 重入)之间存在窗口 —— T1 删掉 B 并放锁、T2 把同 ID 的 B 加回来、此时一次 acquire
        // 就能看到「新 B + 旧 overflow=B」,正好复活本轮要消灭的陈旧伙伴关系。
        // 账号表与亲和表是一对关联状态,必须在同一临界区里改。
        //
        // 锁序 entries → affinity / entries → model_unavailable / entries → guard_blocked,
        // 与 `select_and_lease_inner`、`affinity_primary_if_only_busy`、`live_model_marks` 一致,不构成环。
        if !removed_ids.is_empty() {
            let removed: HashSet<&String> = removed_ids.iter().collect();
            {
                let mut aff = self.affinity.lock();
                aff.retain(|_, v| !removed.contains(&v.primary));
                // primary 还在但溢出伙伴被删:只清伙伴,别连坐整条亲和(评审#4)。
                // 不清的话,同 ID 账号重新加入会复活一段早已失效的伙伴关系。
                for v in aff.values_mut() {
                    if v.overflow.as_ref().is_some_and(|o| removed.contains(&o)) {
                        v.overflow = None;
                    }
                }
            }
            // 一并清掉已移除账号的模型不可用与协议守卫拦截标记(仿亲和清理,防陈旧项积压)。
            self.model_unavailable
                .lock()
                .retain(|(a, _), _| !removed.contains(a));
            self.guard_blocked
                .lock()
                .retain(|a, _| !removed.contains(a));
        }
        drop(entries);
        if qw_dirty {
            self.flush_quota_window();
        }
        // 落点或根凭据变了的号:在释放 `entries` 锁后清掉旧模型不可用与守卫拦截结论，避免嵌套持锁。
        if !route_changed_ids.is_empty() || !root_cred_cleared_ids.is_empty() {
            route_changed_ids.extend(root_cred_cleared_ids);
            self.clear_external_runtime_marks(&route_changed_ids);
        }
        if !removed_ids.is_empty() {
            let removed: HashSet<&String> = removed_ids.iter().collect();
            self.guard_notify_at
                .lock()
                .retain(|(a, _, _), _| !removed.contains(a));
        }
        out
    }

    pub fn extra_revisions(&self) -> HashMap<String, u64> {
        self.entries.lock().iter().map(|(id, e)| (id.clone(), e.extra_revision)).collect()
    }

    pub fn dirty_accounts(&self) -> Vec<Arc<Account>> {
        self.entries.lock().values().filter(|e| !e.pending_extra.is_empty())
            .map(|e| e.account.clone()).collect()
    }

    pub fn pending_extra(&self, id: &str) -> gw_core::account::ExtraChanges {
        self.entries.lock().get(id).map(|e| e.pending_extra.clone()).unwrap_or_default()
    }

    pub fn is_extra_dirty(&self, id: &str) -> bool {
        !self.pending_extra(id).is_empty()
    }

    /// 从调度器立即移除单个账号（如并发解绑 3P 后立刻清掉陈旧运行态条目，不等下轮 sync）。
    pub fn remove_account(&self, id: &str) -> bool {
        let (removed, qw_dirty) = {
            let mut entries = self.entries.lock();
            if entries.remove(id).is_none() {
                return false;
            }
            if let Some(shared) = &self.shared_limits {
                shared.prune_unused(id);
            }
            let qw_dirty = self.stage_quota_window(id, None, None);
            self.affinity.lock().retain(|_, v| v.primary != id);
            self.model_unavailable.lock().retain(|(a, _), _| a != id);
            self.guard_blocked.lock().remove(id);
            (true, qw_dirty)
        };
        if qw_dirty {
            self.flush_quota_window();
        }
        if removed {
            self.guard_notify_at.lock().retain(|(a, _, _), _| a != id);
        }
        removed
    }

    /// 仅供 `google-plan`：根身份凭据变更（且非配置禁用）时清除账号的配额窗、非封禁运行时禁用与冷却。
    /// 封禁/暂停态（`TemporarilySuspended` / `SuspendedRetired`）绝不自动解封，须由管理员显式恢复。
    /// 调用方必须已持有 `entries` 锁（纯内存更新 `stage_quota_window`），
    /// 并在释放 `entries` 锁后按返回值调用 [`Self::flush_quota_window`] 与 [`Self::clear_external_runtime_marks`]。
    fn clear_runtime_state_on_root_cred_change(
        &self,
        id: &str,
        e: &mut CredentialState,
        source: &str,
    ) -> bool {
        let is_suspended = matches!(
            e.disabled_reason,
            Some(DisabledReason::TemporarilySuspended | DisabledReason::SuspendedRetired)
        );
        if is_suspended {
            tracing::warn!(
                account = %id,
                provider = %e.account.provider,
                reason = ?e.disabled_reason,
                "{source}:根身份凭据变更，但账号处于封禁/暂停态，保留运行时禁用（需管理员显式恢复）"
            );
            return false;
        }
        let qw_dirty = self.stage_quota_window(id, None, None);
        e.quota_windows.clear();
        e.quota_window_since = None;
        e.paced_until = None;
        e.gp_start_spaced_until = None;
        e.hourly_hits.clear();
        e.daily_hits.clear();
        e.rate_limit_strikes = 0;
        e.last_429_at = None;
        e.empty_window_start = None;
        e.empty_count_in_window = 0;
        if e.disabled {
            tracing::info!(
                account = %id,
                provider = %e.account.provider,
                reason = ?e.disabled_reason,
                "{source}:根身份凭据已变更，自动清除非封禁运行时禁用与配额冷却"
            );
            e.failure_count = 0;
            e.disabled = false;
            e.disabled_reason = None;
            e.invalid_refresh_token_fp = None;
            e.disabled_until = None;
        }
        qw_dirty
    }

    /// 清理指定账号的 `model_unavailable` 与 `guard_blocked` 外部运行态标记。
    /// 须在释放 `entries` 锁后调用，严守锁序避免嵌套。
    fn clear_external_runtime_marks(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        self.model_unavailable
            .lock()
            .retain(|(a, _), _| !ids.contains(a));
        self.guard_blocked
            .lock()
            .retain(|a, _| !ids.contains(a));
    }

    /// 只确认本次已写版本。期间新增字段或同字段新版本继续待写。
    /// 返回 `true` 表示本次写入检测到 DB 凭据与在途刷新发生冲突（调用方应中止旧租约重试并清冷却）。
    pub fn acknowledge_extra(
        &self,
        id: &str,
        written: &gw_core::account::ExtraChanges,
        actual: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> bool {
        self.acknowledge_extra_outcome(id, written, actual)
            .conflict_or_rotated
    }

    /// 结构化版本：除返回是否发生凭据冲突/轮换外，额外区分是否吸收了**根身份凭据轮换**
    /// （纯 AT 冲突时 `root_cred_changed == false`，防止误解单号协议守卫）。
    pub fn acknowledge_extra_outcome(
        &self,
        id: &str,
        written: &gw_core::account::ExtraChanges,
        actual: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> AckExtraOutcome {
        let (conflict_or_rotated, root_cred_changed, clear_external_marks, qw_dirty) = {
            let mut entries = self.entries.lock();
            let Some(e) = entries.get_mut(id) else {
                return AckExtraOutcome::default();
            };
            let mut acc = (*e.account).clone();
            let credential_conflict = written.iter().any(|(key, change)|
                gw_core::account::PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&key.as_str())
                    && actual.get(key) != change.value.as_ref());
            for (key, change) in written {
                let Some(pending) = e.pending_extra.get_mut(key) else { continue };
                let conflict = ((gw_core::account::PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&key.as_str()) || change.requires_credentials)
                    && credential_conflict) || actual.get(key) != change.value.as_ref();
                if pending.revision != change.revision && !conflict {
                    // 旧写入已落库，新版本应以上次写后的 DB 值为比较基准。
                    pending.previous = actual.get(key).cloned();
                    continue;
                }
                e.pending_extra.remove(key);
                match actual.get(key) {
                    Some(value) => { acc.extra.insert(key.clone(), value.clone()); }
                    None => { acc.extra.remove(key); }
                }
            }
            let root_cred_changed = ROOT_IDENTITY_CREDENTIAL_KEYS
                .iter()
                .chain(gw_core::account::ROOT_CREDENTIAL_EXTRA_KEYS.iter())
                .any(|k| {
                    let actual_val = extra_non_null(actual, k);
                    let written_matches = written
                        .get(*k)
                        .is_some_and(|c| c.value.as_ref().filter(|v| !v.is_null()) == actual_val);
                    // 本地已入队但本轮尚未落库的根凭据变更：DB 仍保持其变更前基准 `previous` 属于正常未刷盘，
                    // 绝不可误判为外部换绑而把待刷盘的新凭据回滚丢弃；若 DB 变成第三值（既非 previous 也非
                    // 当前内存值）则仍是外部换绑，必须立刻吸收。
                    let matches_pending_baseline = e.pending_extra.get(*k).is_some_and(|p| {
                        p.previous.as_ref().filter(|v| !v.is_null()) == actual_val
                    });
                    extra_non_null(&e.account.extra, k) != actual_val
                        && !written_matches
                        && !matches_pending_baseline
                });
            if root_cred_changed {
                // 根凭据轮换/原地换绑时必须同步整套配套凭据与身份/锁存键（含 access_token/expires_at/
                // id_token/chatgpt_account_id/email/last_refresh/rt_dead_fp，以及 Codex 代理与客户端模式），
                // 绝不保留旧号 AT+WS 配新号 RT 造成跨号撕裂或误判 `codex_persisted_dead_rt_fp`。
                const ROTATION_IDENTITY_SYNC_KEYS: &[&str] = &[
                    "id_token",
                    "chatgpt_account_id",
                    "email",
                    "last_refresh",
                    gw_core::account::RT_DEAD_FP_KEY,
                ];
                for k in ROOT_IDENTITY_CREDENTIAL_KEYS
                    .iter()
                    .chain(gw_core::account::PRIMARY_CREDENTIAL_EXTRA_KEYS.iter())
                    .chain(ROTATION_IDENTITY_SYNC_KEYS.iter())
                {
                    e.pending_extra.remove(*k);
                    match extra_non_null(actual, k) {
                        Some(v) => {
                            acc.extra.insert((*k).to_string(), v.clone());
                        }
                        None => {
                            acc.extra.remove(*k);
                        }
                    }
                }
                if e.account.provider == CODEX_PROVIDER {
                    // Round 4 P2-1 + Round 5 P2-2：Codex 根凭据原地换绑时同步全套伴随身份/模式/地理/套餐字段
                    // （含高优先级的 `timezone` / `geo`），并清空这些键上残留的换绑前待写增量，防新旧画像混拼。
                    const CODEX_ROTATION_COMPANION_KEYS: &[&str] = &[
                        "proxy",
                        "codex_client_mode",
                        "codex_os_type",
                        "codex_os_version",
                        "codex_arch",
                        "codex_terminal",
                        "codex_home_dir",
                        "codex_timezone",
                        "timezone",
                        "geo",
                        "codex_installation_id",
                        "codex_originator",
                        "codex_client_version",
                        "egress_geo",
                        "egress_lease_id",
                        "egress_proxy_id",
                        "plan_type",
                        "subscription_title",
                    ];
                    for &k in CODEX_ROTATION_COMPANION_KEYS {
                        e.pending_extra.remove(k);
                        match extra_non_null(actual, k) {
                            Some(v) => {
                                acc.extra.insert(k.to_string(), v.clone());
                            }
                            None => {
                                acc.extra.remove(k);
                            }
                        }
                    }
                } else if e.account.provider == "kilo" {
                    // Kilo 根凭据原地换绑（reauth / 换 RT+DPoP）时同步伴随路由与组织字段，
                    // 防止 `/sync` 瞬态延迟或失败窗口内拿新凭据走旧代理或旧 organization_id。
                    const KILO_ROTATION_COMPANION_KEYS: &[&str] = &[
                        "proxy",
                        "organization_id",
                        "machine_id",
                        "kilo_sub",
                        "egress_geo",
                        "egress_lease_id",
                        "egress_proxy_id",
                        "byok_verified_at",
                        "byok_model_count",
                        "has_gpt_6_3_astra",
                        "byok_models_preview",
                        "linked_codex_account_id",
                        "linked_gpt_email",
                        "linked_gpt_plan",
                        "linked_gpt_note",
                    ];
                    for &k in KILO_ROTATION_COMPANION_KEYS {
                        e.pending_extra.remove(k);
                        match extra_non_null(actual, k) {
                            Some(v) => {
                                acc.extra.insert(k.to_string(), v.clone());
                            }
                            None => {
                                acc.extra.remove(k);
                            }
                        }
                    }
                }
            }
            let root_conflict = written.iter().any(|(key, change)| {
                (gw_core::account::is_root_credential_extra_key(key)
                    || ROOT_IDENTITY_CREDENTIAL_KEYS.contains(&key.as_str()))
                    && extra_non_null(actual, key) != change.value.as_ref().filter(|v| !v.is_null())
            });
            if root_cred_changed || root_conflict {
                e.bump_root_cred();
            } else if credential_conflict {
                e.bump_at_only();
            }
            if root_cred_changed {
                // P2-06: 根凭据身份更换时清空 Codex 降智/观察名单累计窗口与软排水。
                e.degraded_zero_reasoning_streak = 0;
                e.codex_watchlist_window.clear();
                e.drain_until = None;
            }
            let clear_gp_marks = matches!(e.account.provider.as_str(), "google-plan" | "kilo")
                && root_cred_changed
                && !e.config_disabled;
            let new_rt_fp = acc
                .extra_str("refresh_token")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(gw_core::error::credential_refresh_token_fp);
            let rt_changed_from_dead = match (e.invalid_refresh_token_fp, new_rt_fp) {
                (Some(dead_fp), Some(cur_fp)) => cur_fp != dead_fp,
                (Some(_), None) => false,
                (None, _) => true,
            };
            let clear_codex_rt_latch = e.account.provider == CODEX_PROVIDER
                && root_cred_changed
                && !e.config_disabled
                && e.disabled_reason == Some(DisabledReason::InvalidRefreshToken)
                && rt_changed_from_dead
                && codex_persisted_dead_rt_fp(&acc).is_none();
            let qw_dirty = if clear_gp_marks {
                self.clear_runtime_state_on_root_cred_change(id, e, "acknowledge_extra")
            } else {
                if clear_codex_rt_latch {
                    tracing::info!(
                        account = %id,
                        "acknowledge_extra: codex 吸收到新根身份凭据，自动解除 invalid_refresh_token 运行时禁用"
                    );
                    e.disabled = false;
                    e.disabled_reason = None;
                    e.disabled_until = None;
                    e.invalid_refresh_token_fp = None;
                    e.failure_count = 0;
                }
                false
            };
            let clear_external_marks = clear_gp_marks || clear_codex_rt_latch;
            // Round 4 P0-1：acknowledge_extra 吸收到匹配当前 RT 的 persisted `rt_dead_fp` 时，
            // 同步拉入 InvalidRefreshToken 运行态禁用，彻底杜绝“启用态 + 死 RT 锁存”路由黑洞。
            if uses_dead_rt_latch(&acc.provider) {
                if let Some(dead_fp) = codex_persisted_dead_rt_fp(&acc) {
                    apply_codex_dead_rt_latch(e, dead_fp);
                }
            }
            e.account = Arc::new(acc);
            e.extra_revision += 1;
            (
                credential_conflict || root_cred_changed,
                root_cred_changed,
                clear_external_marks,
                qw_dirty,
            )
        };
        if qw_dirty {
            self.flush_quota_window();
        }
        if clear_external_marks {
            self.clear_external_runtime_marks(&[id.to_string()]);
        }
        AckExtraOutcome {
            conflict_or_rotated,
            root_cred_changed,
        }
    }

    /// 相对网络调用前的基准生成增量，合入当前账号；不回写整个旧 Account。
    pub fn queue_extra(&self, base: &Account, delta: std::collections::BTreeMap<String, serde_json::Value>) {
        let _ = self.queue_extra_inner(base, delta, false, None);
    }

    /// 刷新/身份发现返回的数据须保留网络调用前的认证基准。
    /// 返回 `true` 表示本地主凭据已先于本次回写变更（即存在并发轮换冲突），增量已被丢弃。
    pub fn queue_extra_for_credentials(
        &self,
        base: &Account,
        delta: std::collections::BTreeMap<String, serde_json::Value>,
    ) -> bool {
        self.queue_extra_inner(base, delta, true, None).0
    }

    /// 与 [`Self::queue_extra_for_credentials`] 相同，额外返回写入前 `root_cred_gen` 是否已偏离
    /// `expected_root_gen`（例如刷新在途期间管理员修改了出口代理或启停状态）：
    /// 即使发生了非根凭据路由漂移，只要主凭据未冲突，新轮换出的 RT/AT 仍会安全落盘（M2），
    /// 同时调用方可据此中止旧租约、绝不把新代理/新身份静默套回旧租约（P2-H4）。
    pub fn queue_extra_for_credentials_checked(
        &self,
        base: &Account,
        delta: std::collections::BTreeMap<String, serde_json::Value>,
        expected_root_gen: Option<u64>,
    ) -> (bool, bool) {
        self.queue_extra_inner(base, delta, true, expected_root_gen)
    }

    /// 原子检查 `(expected_root_gen, expected_at_gen, dead_rt)` 后按凭据链 CAS（`requires_credentials = true`）
    /// 暂存 `rt_dead_fp`：全部检查与状态变更在同一 `entries` 临界区内完成，消除与 `reset?force=true` /
    /// `sync_accounts` 的并发 TOCTOU，并确保 SQLite 事务在并发换绑时拒绝旧 RT 的 `rt_dead_fp` 脏写。
    pub fn queue_codex_dead_rt_fp_checked(
        &self,
        id: &str,
        dead_rt: &str,
        dead_fp: &str,
        expected_root_gen: Option<u64>,
        expected_at_gen: Option<u64>,
    ) -> bool {
        use gw_core::account::{ExtraChange, PRIMARY_CREDENTIAL_EXTRA_KEYS, RT_DEAD_FP_KEY};
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else {
            return false;
        };
        if expected_root_gen.is_some_and(|exp| exp != 0 && e.root_cred_gen != exp) {
            return false;
        }
        if expected_at_gen.is_some_and(|exp| exp != 0 && e.at_gen != exp) {
            return false;
        }
        let still_same_rt = e
            .account
            .extra_str("refresh_token")
            .map(str::trim)
            .is_some_and(|cur_rt| cur_rt == dead_rt);
        if !still_same_rt {
            return false;
        }
        let dead_val = serde_json::Value::String(dead_fp.to_owned());
        let dead_fp_u64 = gw_core::error::credential_refresh_token_fp(dead_rt);
        if e.account.extra.get(RT_DEAD_FP_KEY) == Some(&dead_val) {
            if uses_dead_rt_latch(&e.account.provider) {
                apply_codex_dead_rt_latch(e, dead_fp_u64);
            }
            return false;
        }
        let mut values: std::collections::BTreeMap<String, Option<serde_json::Value>> =
            std::collections::BTreeMap::new();
        values.insert(RT_DEAD_FP_KEY.to_owned(), Some(dead_val));
        for &key in PRIMARY_CREDENTIAL_EXTRA_KEYS {
            values
                .entry(key.to_owned())
                .or_insert_with(|| e.account.extra.get(key).cloned());
        }
        e.extra_revision += 1;
        let mut acc = (*e.account).clone();
        for (key, value) in values {
            let previous = e
                .pending_extra
                .get(&key)
                .map(|c| c.previous.clone())
                .unwrap_or_else(|| e.account.extra.get(&key).cloned());
            match &value {
                Some(v) => {
                    acc.extra.insert(key.clone(), v.clone());
                }
                None => {
                    acc.extra.remove(&key);
                }
            }
            e.pending_extra.insert(
                key,
                ExtraChange {
                    previous,
                    value,
                    revision: e.extra_revision,
                    requires_credentials: true,
                },
            );
        }
        if uses_dead_rt_latch(&acc.provider) {
            apply_codex_dead_rt_latch(e, dead_fp_u64);
        }
        e.account = Arc::new(acc);
        true
    }

    /// Round 5 P1-1：`reset_account?force=true` 清理 `rt_dead_fp` 落库失败或 DB 不存在时回滚内存清除并恢复死 RT 锁存，
    /// 防止 DB 仍保留 `rt_dead_fp` 但内存已被提前抹除而误解锁。
    pub fn rollback_codex_dead_rt_clear(
        &self,
        id: &str,
        prev_dead_val: &serde_json::Value,
        failed_changes: &gw_core::account::ExtraChanges,
    ) {
        use gw_core::account::{PRIMARY_CREDENTIAL_EXTRA_KEYS, RT_DEAD_FP_KEY};
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else {
            return;
        };
        let Some(dead_change) = failed_changes.get(RT_DEAD_FP_KEY) else {
            return;
        };
        if e.pending_extra
            .get(RT_DEAD_FP_KEY)
            .is_some_and(|cur| cur.revision == dead_change.revision)
        {
            e.pending_extra.remove(RT_DEAD_FP_KEY);
            for &k in PRIMARY_CREDENTIAL_EXTRA_KEYS {
                if e.pending_extra.get(k).is_some_and(|cur| {
                    cur.revision == dead_change.revision && cur.value == cur.previous
                }) {
                    e.pending_extra.remove(k);
                }
            }
            let mut acc = (*e.account).clone();
            acc.extra
                .insert(RT_DEAD_FP_KEY.to_owned(), prev_dead_val.clone());
            if uses_dead_rt_latch(&acc.provider) {
                if let Some(dead_fp) = codex_persisted_dead_rt_fp(&acc) {
                    apply_codex_dead_rt_latch(e, dead_fp);
                }
            }
            e.account = Arc::new(acc);
            e.extra_revision += 1;
        }
    }

    fn queue_extra_inner(
        &self,
        base: &Account,
        delta: std::collections::BTreeMap<String, serde_json::Value>,
        requires_credentials: bool,
        expected_root_gen: Option<u64>,
    ) -> (bool, bool) {
        use gw_core::account::{ExtraChange, PRIMARY_CREDENTIAL_EXTRA_KEYS};
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(&base.account_id) else {
            return (false, expected_root_gen.is_some_and(|exp| exp != 0));
        };
        let root_drifted_before_write =
            expected_root_gen.is_some_and(|exp| exp != 0 && e.root_cred_gen != exp);
        if requires_credentials
            && PRIMARY_CREDENTIAL_EXTRA_KEYS
                .iter()
                .any(|key| extra_non_null(&e.account.extra, key) != extra_non_null(&base.extra, key))
        {
            // 已知本地身份变更时不短暂发布旧查询结果；DB 尚未同步的竞态由事务兜底。
            return (true, root_drifted_before_write);
        }
        let root_changed = delta.iter().any(|(key, value)| {
            (gw_core::account::is_root_credential_extra_key(key)
                || ROOT_IDENTITY_CREDENTIAL_KEYS.contains(&key.as_str()))
                && extra_non_null(&base.extra, key) != (!value.is_null()).then_some(value)
        });
        let at_changed = delta.iter().any(|(key, value)| {
            gw_core::account::is_access_token_extra_key(key)
                && extra_non_null(&base.extra, key) != (!value.is_null()).then_some(value)
        });
        let credentials_changed = root_changed || at_changed;
        let mut values: std::collections::BTreeMap<String, Option<serde_json::Value>> = delta
            .into_iter()
            .filter_map(|(key, value)| {
                if key.as_str() == gw_core::account::RT_DEAD_FP_KEY && value.is_null() {
                    base.extra.contains_key(&key).then_some((key, None))
                } else if base.extra.get(&key) != Some(&value) {
                    Some((key, Some(value)))
                } else {
                    None
                }
            })
            .collect();
        if credentials_changed || (requires_credentials && !values.is_empty()) {
            for &key in PRIMARY_CREDENTIAL_EXTRA_KEYS {
                values.entry(key.into()).or_insert_with(|| base.extra.get(key).cloned());
            }
        }
        if values.is_empty() {
            return (false, root_drifted_before_write);
        }
        e.extra_revision += 1;
        if root_changed || at_changed {
            // 本进程自身刷新轮换 RT/AT 属于同一账号租约的延续：只推进 at_gen（过滤旧 AT 迟到 401），
            // 绝不推进 root_cred_gen，以免中止当前请求、同号 403 重试与并发在途请求。
            // 只有外部来源变更（sync_accounts / acknowledge_extra 冲突 / reset_account / 配置禁启用 /
            // google-plan 出口变更）才推进 root_cred_gen 并中止旧租约。
            e.bump_at_only();
        }
        let mut acc = (*e.account).clone();
        for (key, value) in values {
            let previous = e.pending_extra.get(&key).map(|c| c.previous.clone())
                .unwrap_or_else(|| base.extra.get(&key).cloned());
            match &value {
                Some(value) => { acc.extra.insert(key.clone(), value.clone()); }
                None => { acc.extra.remove(&key); }
            }
            e.pending_extra.insert(key, ExtraChange { previous, value, revision: e.extra_revision, requires_credentials });
        }
        e.account = Arc::new(acc);
        (false, root_drifted_before_write)
    }

    /// 全账号运行态快照(worker /status → admin 账号页;id 升序稳定输出)。
    /// 先做冷却自愈 sweep:无流量时快照才不会展示已到期的陈旧冷却态。
    /// 未过期 `(账号,模型)` 不可用标记按账号归拢(按模型名排序)。
    /// `status_snapshot` 与 worker `models/local` 端点共用,保证面板两个口径一致。
    ///
    /// 锁顺序 entries → model_unavailable(与 eligible_ids → supports 谓词一致);
    /// 调用方不得在持有 entries 锁之外的地方反向取锁。
    fn live_model_marks(&self, now: Instant) -> HashMap<String, Vec<ModelUnavailableMark>> {
        let ttl = self.model_unavailable_ttl();
        let mut by_account: HashMap<String, Vec<ModelUnavailableMark>> = HashMap::new();
        for ((a, m), mark) in self.model_unavailable.lock().iter() {
            // 剩余 = 到期时刻 - now(饱和);方向写反会恒为 0 或恒为满值,过期标记滤不掉(审查 [高])。
            if let Some(left) = mark.remaining(now, ttl) {
                by_account
                    .entry(a.clone())
                    .or_default()
                    .push(ModelUnavailableMark {
                        model: m.label(),
                        remaining_secs: left.as_secs(),
                        quota: mark.until.is_some() && !mark.transient,
                        transient: mark.transient,
                        prefix: matches!(m, MarkKey::Prefix(_)),
                    });
            }
        }
        for marks in by_account.values_mut() {
            marks.sort_by(|x, y| x.model.cmp(&y.model));
        }
        by_account
    }

    /// 某账号当前生效的模型不可用标记(worker `models/local` 端点用;不打上游)。
    pub fn model_marks_for(&self, account_id: &str) -> Vec<ModelUnavailableMark> {
        self.live_model_marks(Instant::now())
            .remove(account_id)
            .unwrap_or_default()
    }

    fn live_guard_blocks(&self, now: Instant) -> HashMap<String, GuardBlockSnapshot> {
        let mut map = self.guard_blocked.lock();
        map.retain(|_, e| now.saturating_duration_since(e.last_seen_mono) < GUARD_BLOCKED_TTL);
        map.iter()
            .map(|(k, e)| {
                (
                    k.clone(),
                    GuardBlockSnapshot {
                        scope: e.scope.clone(),
                        code: e.code.clone(),
                        field: e.field.clone(),
                        first_seen_at: e.first_seen_at,
                        last_seen_at: e.last_seen_at,
                        hit_count: e.hit_count,
                    },
                )
            })
            .collect()
    }

    pub fn status_snapshot(&self) -> Vec<AccountStatusSnapshot> {
        self.status_snapshot_in_group(None)
    }

    /// 管理面按 worker 归属组展示运行态快照，使用该组的成员优先级及暖机策略。
    pub fn status_snapshot_in_group(&self, view: Option<&GroupView>) -> Vec<AccountStatusSnapshot> {
        let overload_window = self.overload_window();
        let now = Instant::now();
        // 调参锁不能在 entries 锁里取(与 update_tuning 的锁序相反),先读好。
        let (warmup, cap_ttl, cap_default, codex_thread_cap, codex_thread_ttl) = {
            let t = self.tuning.read();
            let p = t.ci.with_model(self.cost_model);
            (
                t.warmup.clone(),
                p.cache_ttl,
                p.thread_cap,
                t.codex_max_active_threads as u32,
                t.affinity_ttl.min(CODEX_ACTIVE_THREAD_TTL),
            )
        };
        let now_unix = unix_now();
        let mut entries = self.entries.lock();
        Self::heal_cooldowns(&mut entries, now, self.suspend_lifecycle_enabled);
        // 未过期的模型不可用标记与守卫拦截记录按账号归拢(锁顺序 entries → model_unavailable / guard_blocked)。
        let mut marks_by_account = self.live_model_marks(now);
        let mut guard_by_account = self.live_guard_blocks(now);
        // 锁序 entries → ci。开了会话上限的模型报准入用的精确计数,否则报平局用的近似计数。
        let ci_state = self.ci.lock();
        let cap_counts = self
            .cost_model
            .thread_cap
            .then(|| ci_state.cap_counts(now, cap_ttl));
        let mut snap: Vec<AccountStatusSnapshot> = entries
            .values_mut()
            .map(|e| {
                let rank = rank_of(view, e).unwrap_or(e.default_rank);
                let group = view.map(|v| v.group.as_str());
                let reason = match e.disabled_reason {
                    Some(DisabledReason::RateLimited) => "rate_limited",
                    Some(DisabledReason::TemporarilySuspended) => "temporarily_suspended",
                    Some(DisabledReason::SuspendedRetired) => "suspended_retired",
                    Some(DisabledReason::ModelRestricted) => "model_restricted",
                    Some(DisabledReason::EmptyResponse) => "empty_response",
                    Some(DisabledReason::QuotaExhausted) => "quota_exhausted",
                    Some(DisabledReason::QuotaWindow) => "quota_window",
                    Some(DisabledReason::InvalidRefreshToken) => "invalid_refresh_token",
                    Some(DisabledReason::InvalidApiKey) => "invalid_api_key",
                    Some(DisabledReason::ApiKeyInvalidCooldown) => "api_key_invalid_cooldown",
                    Some(DisabledReason::TooManyFailures) => "too_many_failures",
                    Some(DisabledReason::RefusalCooldown) => "refusal_cooldown",
                    Some(DisabledReason::DegradedCooldown) => "degraded_cooldown",
                    None if e.disabled => "config",
                    None => "",
                };
                if self.overload_steering {
                    e.codex_threads
                        .retain(|_, last| now.duration_since(*last) < codex_thread_ttl);
                }
                let busy = e.busy_level(now);
                let in_flight = e.inflight.lock().len();
                AccountStatusSnapshot {
                    account_id: e.account.account_id.clone(),
                    priority: e.default_rank,
                    disabled: e.disabled,
                    reason: reason.to_string(),
                    cooldown_remaining_secs: e
                        .disabled_until
                        .map(|t| t.saturating_duration_since(now).as_secs())
                        .unwrap_or(0),
                    failure_count: e.failure_count,
                    available_permits: e.semaphore.available_permits(),
                    in_flight,
                    max_concurrency: e.account.max_concurrency,
                    queue_enabled: queue_enabled(&e.account),
                    preferred_load: preferred_load(&e.account),
                    busy_level: busy,
                    active_threads: if self.overload_steering {
                        e.codex_threads.len() as u32
                    } else {
                        match &cap_counts {
                            Some(m) => m.get(&e.account.account_id).copied().unwrap_or(0),
                            None => ci_state.active_threads(&e.account.account_id),
                        }
                    },
                    thread_cap: if self.overload_steering {
                        account_thread_cap(&e.account).unwrap_or(codex_thread_cap)
                    } else if self.cost_model.thread_cap {
                        account_thread_cap(&e.account).unwrap_or(cap_default)
                    } else {
                        0
                    },
                    rpm_limit: e.effective_rpm_limit(rank, &warmup, now_unix, group),
                    rpm_used: e.rpm_used(now),
                    warmup_phase: e.warmup_phase(rank, &warmup, now_unix, group),
                    suspend_streak: e.suspend_streak,
                    probation: e.probation,
                    model_unavailable: marks_by_account
                        .remove(&e.account.account_id)
                        .unwrap_or_default(),
                    recent_overloads: overload_window
                        .map_or(0, |w| Self::overloads_within(e, now, w)),
                    idle_secs: e.last_start_at.map(|t| now.saturating_duration_since(t).as_secs()),
                    guard_blocked: guard_by_account.remove(&e.account.account_id),
                }
            })
            .collect();
        snap.sort_by(|a, b| a.account_id.cmp(&b.account_id));
        snap
    }

    /// 刷新后回写账号(带新 token 的副本),供下次选号使用。保留运行态(并发/计数/LRU)。
    #[cfg(test)]
    pub fn update_account(&self, account: Arc<Account>) {
        let mut entries = self.entries.lock();
        if let Some(e) = entries.get_mut(&account.account_id) {
            e.account = account;
            e.extra_revision += 1;
        }
    }

    /// 锁内就地合并**单个** extra 字段(配额回填 subscription_title 等元数据用)。
    /// 与 [`Self::update_account`] 的整体替换不同:不携带调用方的旧账号快照,
    /// 不会与并发 token 刷新互相覆盖。值未变化返回 false(调用方可跳过持久化)。
    #[cfg(test)]
    pub fn merge_extra(&self, id: &str, key: &str, value: serde_json::Value) -> bool {
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else { return false };
        if e.account.extra.get(key) == Some(&value) {
            return false;
        }
        let mut acc = (*e.account).clone();
        acc.extra.insert(key.to_string(), value);
        e.account = Arc::new(acc);
        true
    }

    /// 一次**成功出首包**的请求收尾时回写:该线程在这个号上变热(时刻取起跑时刻)、
    /// 记下实测输入 token(下次估冷热差价用);完整成功时更新耗时中位数估计。
    /// 失败 / 429 的尝试**不要**调本方法 —— 它们没有填上游缓存,记热会让后续请求
    /// 为一个其实是冷的号白等。不具备能力的调度器上是空操作。
    pub fn note_thread_usage(&self, lease: &AccountLease, input_tokens: Option<u64>, complete: bool) {
        if self.cost_index.is_none() {
            return;
        }
        let ttl = self.ci_params().cache_ttl;
        let now = Instant::now();
        let mut state = self.ci.lock();
        // 这里也要清扫:热度表在两种算法下都写,而 select_ci 只在新算法生效时才跑。
        // 只在那里清扫的话,切到旧版后热度表只增不删(每个会话线程一条),worker 内存无界增长。
        state.maybe_sweep(now, ttl);
        if let Some(key) = lease.pin_key.as_deref() {
            state.touch(key, lease.account_id(), lease.leased_at, input_tokens, now);
        }
        if complete {
            state.note_duration(now.saturating_duration_since(lease.leased_at));
        }
    }

    /// 人工救号(admin reset):清运行时禁用/冷却/全部计数,立即回到选号池。
    /// 配置层禁用(admin 开关 disabled=true)**不**在此解除——那是显式运营意图,
    /// 走 PATCH disabled=false。返回是否找到该账号。
    pub fn reset_account(&self, id: &str) -> bool {
        self.reset_account_with_force(id, true).unwrap_or(false)
    }

    /// 带强制开关的人工救号（B11 防误触护栏）：
    /// 对 Codex `InvalidRefreshToken` 账号，若未传 `force=true` 且当前 `refresh_token` 指纹与
    /// 永久失效时锁存的指纹相同（即尚未更换凭据），拒绝盲目复活以防再次拿死 token 撞 `401 token_revoked -> 401 refresh_token_invalidated`。
    pub fn reset_account_with_force(&self, id: &str, force: bool) -> Result<bool, String> {
        let qw_dirty = {
            let mut entries = self.entries.lock();
            let Some(e) = entries.get_mut(id) else {
                return Ok(false);
            };
            if !force && uses_dead_rt_latch(&e.account.provider) {
                let current_fp = e
                    .account
                    .extra_str("refresh_token")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(gw_core::error::credential_refresh_token_fp);
                let memory_latched = e.disabled_reason == Some(DisabledReason::InvalidRefreshToken)
                    && e.invalid_refresh_token_fp.is_some()
                    && e.invalid_refresh_token_fp == current_fp;
                let persisted_latched = codex_persisted_dead_rt_fp(&e.account).is_some();
                if memory_latched || persisted_latched {
                    return Err(format!(
                        "{} 账号 refresh_token 已永久失效且凭据尚未更换；请先通过续签/PATCH 更新新凭据（更新后会自动解除禁用），或显式传 force=true 强制重置",
                        e.account.provider
                    ));
                }
            }
            let qw_dirty = self.stage_quota_window(id, None, None);
            e.disabled = e.config_disabled;
            e.disabled_reason = None;
            e.invalid_refresh_token_fp = None;
            e.disabled_until = None;
            e.quota_windows.clear();
            e.failure_count = 0;
            e.degraded_zero_reasoning_streak = 0;
            e.codex_watchlist_window.clear();
            e.codex_threads.clear();
            e.empty_window_start = None;
            e.empty_count_in_window = 0;
            // 429 节流窗口与 strikes 也要清 —— "救号"就该让它立刻可用。
            e.paced_until = None;
            e.gp_start_spaced_until = None;
            e.hourly_hits.clear();
            e.daily_hits.clear();
            e.rate_limit_strikes = 0;
            e.last_429_at = None;
            // 双通道共享 RPM 窗口跨轨生效：单通道 reset 不清共享窗口，避免重置 3P 顺手抹掉宿主 AGY 刚打出的 RPM 计数。
            if !e.rpm_shared {
                e.rpm.lock().hits.clear();
            }
            e.epoch = next_cut_epoch();
            e.bump_root_cred();
            e.cuts.clear();
            e.drain_until = None;
            e.clear_network_failure();
            e.overloads.clear();
            // (账号,模型) 不可用标记一并清:否则 reset 返回成功、面板显示已启用,
            // 号却仍被 INVALID_MODEL_ID 标记逐模型挡在选号池外直到 6h TTL 自然过期
            // (与上面清 RPM 窗口同款理由)。锁顺序 entries → model_unavailable,与
            // eligible_ids → supports 谓词一致。
            self.model_unavailable.lock().retain(|(a, _), _| a.as_str() != id);
            self.guard_blocked.lock().remove(id);
            tracing::info!(account = %id, "admin reset:清运行时禁用与计数(含节流/RPM 窗口/模型不可用标记)");
            qw_dirty
        };
        if qw_dirty {
            self.flush_quota_window();
        }
        tracing::info!(account = %id, force, "admin reset:清运行时禁用与计数(含节流/RPM 窗口/模型不可用/守卫拦截标记)");
        Ok(true)
    }

    /// 额度提前恢复时解除额度窗口冷却(2026-11-26)。
    ///
    /// 额度窗口冷却按用满时上游给的重置时刻算,但上游会提前重置(11-26 谷歌整体重置,169 个
    /// agy 号额度已归零仍要再冷 4 天多)。额度轮询看到额度已明显没用满时调用本方法。
    ///
    /// 只解除 `QuotaWindow` 一类(其他原因的禁用与配置层禁用都不碰),且要求查询是在进入冷却
    /// **之后**发出的(`observed_at` = 查询发出时刻)。`google-plan` 的本地配额仅反映 7 天授权
    /// 倒计时而非真实推理额度，禁止提前解除其 `QuotaWindow`。返回是否解除。
    pub fn lift_quota_window(&self, id: &str, observed_at: Instant) -> bool {
        let qw_dirty = {
            let mut entries = self.entries.lock();
            let Some(e) = entries.get_mut(id) else { return false };
            if e.config_disabled
                || e.account.provider == GOOGLE_PLAN_PROVIDER
                || e.disabled_reason != Some(DisabledReason::QuotaWindow)
            {
                return false;
            }
            if e.quota_window_since.is_some_and(|since| observed_at <= since) {
                return false;
            }
            let left = e
                .disabled_until
                .map(|until| until.saturating_duration_since(Instant::now()).as_secs());
            let qw_dirty = self.stage_quota_window(id, None, None);
            e.disabled = false;
            e.disabled_reason = None;
            e.disabled_until = None;
            e.quota_window_since = None;
            tracing::info!(account = %id, cooldown_left_secs = ?left, "额度已恢复,提前解除额度窗口冷却");
            qw_dirty
        };
        if qw_dirty {
            self.flush_quota_window();
        }
        true
    }

    /// 读当前某账号的凭证副本(单飞刷新的二次检查用:他人可能刚刷新好)。
    pub fn account(&self, id: &str) -> Option<Arc<Account>> {
        self.entries.lock().get(id).map(|e| e.account.clone())
    }

    /// 当前持有账号的凭证副本快照(只读、无副作用)。
    ///
    /// 消费方:`/v1/models` 按账号属性(pool 钉)裁剪目录 —— 这类判定必须
    /// 与调度器眼中的账号集同源,不能另查库,否则裁剪口径和真实选号口径
    /// 会在 sync 窗口内打架。
    pub fn accounts_snapshot(&self) -> Vec<Arc<Account>> {
        self.entries.lock().values().map(|e| e.account.clone()).collect()
    }

    /// 在独立串行锁内执行「采样 scheduler 快照 → 推送 provider.sync_accounts」，确保全进程调用严格单调有序。
    pub fn with_provider_sync_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.provider_sync_lock.lock();
        f()
    }

    /// 检查 Codex / Kilo 账号当前是否处于 `InvalidRefreshToken` 永久失效锁存态（含持久化 `rt_dead_fp` 匹配）。
    pub fn is_codex_invalid_refresh_token_latched(&self, id: &str) -> bool {
        let entries = self.entries.lock();
        let Some(e) = entries.get(id) else {
            return false;
        };
        if !uses_dead_rt_latch(&e.account.provider) {
            return false;
        }
        if e.disabled_reason == Some(DisabledReason::InvalidRefreshToken) {
            let current_fp = e
                .account
                .extra_str("refresh_token")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(gw_core::error::credential_refresh_token_fp);
            if e.invalid_refresh_token_fp.is_none() || e.invalid_refresh_token_fp == current_fp {
                return true;
            }
        }
        codex_persisted_dead_rt_fp(&e.account).is_some()
    }

    /// 上报成功:清失败计数。**完整成功**口径的便捷包装(测试/无 lease 路径用):
    /// 以当前世代 + complete=true 上报。生产链路应走
    /// [`Self::report_success_observed`] 显式传世代与完整标志。
    pub fn report_success(&self, id: &str) {
        let gen = self
            .entries
            .lock()
            .get(id)
            .map(|e| e.suspend_gen)
            .unwrap_or(0);
        self.report_success_observed(id, gen, true);
    }

    /// 上报一次观测到的成功,带世代与完整性口径。
    ///
    /// `complete=false`(流未收完:客户端断开/上游静默中止)时**只**做既有的
    /// 失败计数/节流清理,绝不清 suspend 退避进度——半成功的流证明不了号已复活。
    /// 世代不符(状态转换前就在途的迟到成功)同理:它能清零 429 连击(对号无害),
    /// 但不能清 suspend streak(那会拆掉刚起了一档的退避)。
    pub fn report_success_observed(&self, id: &str, gen: u64, complete: bool) {
        let mut flush: Option<(String, gw_core::store::SuspendLifecycle, bool)> = None;
        let mut entries = self.entries.lock();
        if let Some(e) = entries.get_mut(id) {
            e.failure_count = 0;
            e.clear_network_failure();
            // ksk_ 的凭据失效计数必须**连续**:一次完整成功即清零。
            e.api_key_invalid_streak = 0;
            e.api_key_invalid_since = None;
            // 成功即清零 429 连击并解除节流闸:熔断只该对**持续**限流生效,
            // 竞争期间偶发的 429 不该累积到把号打回二值冷却。
            e.rate_limit_strikes = 0;
            e.paced_until = None;
            if self.suspend_lifecycle_enabled
                && complete
                && gen == e.suspend_gen
                && (e.suspend_streak > 0 || e.probation)
            {
                e.suspend_streak = 0;
                e.probation = false;
                e.suspend_gen += 1;
                e.persist_rev += 1;
                // 落库清零行:否则重启会按库里的旧 streak/retry_at 复活旧退避。
                let lc = gw_core::store::SuspendLifecycle {
                    epoch: e.persist_epoch,
                    revision: e.persist_rev,
                    ..Default::default()
                };
                self.pending_lifecycle
                    .lock()
                    .insert(id.to_string(), (lc.clone(), false));
                flush = Some((id.to_string(), lc, false));
                tracing::info!(account = %id, "完整成功:清 suspend 退避进度,退出观察期");
            }
        }
        self.guard_blocked.lock().remove(id);
        drop(entries);
        if let Some((fid, lc, sd)) = flush {
            self.flush_lifecycle_now(&fid, lc, sd);
        }
    }

    /// 账号当前是否处于禁用/冷却状态(含配置禁用与运行时禁用)。
    pub fn is_disabled(&self, id: &str) -> bool {
        self.entries
            .lock()
            .get(id)
            .is_some_and(|e| e.account.disabled || e.disabled)
    }

    /// 该号此刻是否在正常接单:配置未禁用、运行态未禁用/冷却、本轮 suspend 生命周期没被封过。
    ///
    /// 号池熔断数「掉 FREE」时用:被封的号随后也会被上游降成 FREE,那是同一次出事,
    /// 不能再算一次;停用的号平时不轮询额度,它的档位要等有人打开后台才刷新,
    /// 月初到期的掉档可能到 3 号才被看到 —— 只数在役号就避开了这两种误算(审查 11-09)。
    pub fn is_in_service(&self, id: &str) -> bool {
        self.entries
            .lock()
            .get(id)
            .is_some_and(|e| !e.account.disabled && !e.disabled && e.suspend_streak == 0)
    }

    /// 读账号当前 suspend 世代(无 lease 的上报路径在**开工时**快照用,
    /// 如人工强制刷新端点;见该端点注释)。
    pub fn current_suspend_gen(&self, id: &str) -> u64 {
        self.entries.lock().get(id).map(|e| e.suspend_gen).unwrap_or(0)
    }

    /// 读账号当前根凭据世代（`None` 表示账号已不在调度器中）。
    pub fn credential_gen(&self, id: &str) -> Option<u64> {
        self.entries.lock().get(id).map(|e| e.root_cred_gen)
    }

    /// 读账号当前访问令牌世代（H3，`None` 表示账号已不在调度器中）。
    pub fn at_gen(&self, id: &str) -> Option<u64> {
        self.entries.lock().get(id).map(|e| e.at_gen)
    }

    /// 原子读取账号快照及其当前根凭据世代。
    #[allow(dead_code)]
    pub(crate) fn account_with_cred_gen(&self, id: &str) -> Option<(Arc<Account>, u64)> {
        self.entries
            .lock()
            .get(id)
            .map(|e| (e.account.clone(), e.root_cred_gen))
    }

    /// 原子读取账号快照及其当前 `(root_cred_gen, at_gen)`（H3）。
    pub(crate) fn account_with_cred_gens(&self, id: &str) -> Option<(Arc<Account>, u64, u64)> {
        self.entries
            .lock()
            .get(id)
            .map(|e| (e.account.clone(), e.root_cred_gen, e.at_gen))
    }

    /// 校验在途租约是否仍有效：账号仍在池中、未被配置态停用，未关闭对应通道，且根凭据世代未轮换。
    /// 纯 AT 刷新不推进 `root_cred_gen`，因此不会误判健康在途租约失效（H3）。
    ///
    /// **运行态停用**(并发请求的 429 / 失败冷却等)只对 3P(google-plan)中止同租约续发;
    /// 其余号池同 main:刷新成功后用新 token 在同一枚租约上继续,不因别的请求刚把号打进冷却而回 502(审查 S3)。
    pub(crate) fn is_lease_still_valid(&self, id: &str, expected_cred_gen: u64) -> bool {
        let entries = self.entries.lock();
        entries.get(id).is_some_and(|e| {
            let gp = e.account.provider == GOOGLE_PLAN_PROVIDER;
            // Round 4 P1-2：Codex 多并发场景下若同号并发请求已触发 InvalidRefreshToken 锁存，
            // 其余在途同号租约必须立刻判失效以安全切号，绝不继续撞入 do_refresh_and_persist。
            let codex_rt_latched = uses_dead_rt_latch(&e.account.provider)
                && (e.disabled_reason == Some(DisabledReason::InvalidRefreshToken)
                    || codex_persisted_dead_rt_fp(&e.account).is_some());
            (!gp || !e.disabled)
                && !codex_rt_latched
                && !e.config_disabled
                && !e.account.disabled
                && !(e.account.provider == AGY_PROVIDER
                    && gw_core::account::is_agy_channel_disabled(&e.account))
                && !(e.account.provider == GOOGLE_PLAN_PROVIDER
                    && !gw_core::account::is_google_plan_enabled(&e.account))
                && e.root_cred_gen == expected_cred_gen
        })
    }

    /// 上报一次「上游静默掐流」前兆(provider 显式信号,见 `StreamItem::UpstreamCut`)。
    ///
    /// 软冷却:滑窗内累计达阈值 → 该号进入 draining(**不接新会话**;已有亲和仍粘着;
    /// normal 全空时 fail-open 仍服务)。与既有健康/禁用体系**完全隔离**:不碰
    /// failure_count / disabled / suspend 退避 / 429 节流,失败方向永远安全
    /// (2026-07-25 激进信号接入健康上报、35 秒禁光 7 个号的事故教训)。
    ///
    /// `epoch` = lease 选号时的软冷却代际快照;reset / 配置重启用 / 移除后重新加入
    /// 都会换发新代际并清空 cuts/drain_until,旧代际的迟到上报一律丢弃
    /// (老流的 Drop 不得把前兆记到「救回来」的新运行态上,codex 对抗评审#7)。
    pub fn report_upstream_cut(&self, id: &str, epoch: u64) {
        let t = drain_tuning();
        // drain 时长 clamp 到 ≤ 亲和 TTL:冷却期若比亲和 TTL 还长,指向该号的会话
        // 会先掉出亲和、被 perceived 成新会话而遭排除,「同会话重试仍路由回它」的
        // 反检测设计就失效了(codex 对抗评审#6)。
        let affinity_ttl = self.tuning.read().affinity_ttl;
        let secs = if t.secs > affinity_ttl {
            tracing::warn!(
                drain_secs = t.secs.as_secs(),
                affinity_ttl_secs = affinity_ttl.as_secs(),
                "KIRO_DRAIN_SECS 超过亲和 TTL,已 clamp(过长会让会话在冷却期内掉出亲和)"
            );
            affinity_ttl
        } else {
            t.secs
        };
        self.report_upstream_cut_at(id, epoch, Instant::now(), t.window, t.threshold, secs);
    }

    /// [`Self::report_upstream_cut`] 的参数注入内核(测试用固定时钟/参数驱动)。
    fn report_upstream_cut_at(
        &self,
        id: &str,
        epoch: u64,
        now: Instant,
        window: Duration,
        threshold: u32,
        secs: Duration,
    ) {
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else { return };
        if epoch != e.epoch {
            tracing::debug!(account = %id, "丢弃旧代际的 upstream_cut 上报(reset/重启用后的迟到回声)");
            return;
        }
        // 滑窗剪枝 + 有界 push(双保险:窗口外的丢弃,条数再封顶 CUTS_CAP)。
        while e.cuts.front().is_some_and(|t| now.duration_since(*t) >= window) {
            e.cuts.pop_front();
        }
        e.cuts.push_back(now);
        while e.cuts.len() > CUTS_CAP {
            e.cuts.pop_front();
        }
        if e.cuts.len() as u32 >= threshold {
            // 每次命中都续期(前兆仍在出现 = 上游还在掐,冷却跟着延续)。
            e.drain_until = Some(now + secs);
            tracing::info!(
                account = %id,
                cuts = e.cuts.len(),
                drain_secs = secs.as_secs(),
                "upstream_cut 滑窗达阈值,进入软冷却(draining:不接新会话,已有亲和保持)"
            );
        }
    }

    /// 该号此刻是否处于软冷却(draining)。仅观测/测试用;选号路径在
    /// `select_id` 内联判定(同一把锁里分组,不额外加锁)。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_draining(&self, id: &str) -> bool {
        let now = Instant::now();
        self.entries
            .lock()
            .get(id)
            .is_some_and(|e| e.drain_until.is_some_and(|t| now < t))
    }

    /// 读账号当前软冷却代际(测试与无 lease 路径快照用,对齐 current_suspend_gen)。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn current_cut_epoch(&self, id: &str) -> u64 {
        self.entries.lock().get(id).map(|e| e.epoch).unwrap_or(0)
    }

    /// 上报一次失败,按 [`UpstreamErrorKind`] 映射生命周期动作(冷却/禁用/计数)。
    /// 🟢 对齐 kiro.rs report_failure / report_rate_limited / report_empty_response /
    /// report_quota_exhausted / report_refresh_token_invalid。
    ///
    /// 便捷包装:以**当前**世代上报(测试/无 lease 路径)。生产链路应走
    /// [`Self::report_failure_with_gen`] 携带 lease 快照的世代。
    pub fn report_failure(&self, id: &str, kind: UpstreamErrorKind) {
        self.report_failure_detail(id, kind, "");
    }

    /// [`Self::report_failure`] 的带详情版:详情只进日志(判死必须留证据),
    /// 不改任何生命周期判定。
    pub fn report_failure_detail(&self, id: &str, kind: UpstreamErrorKind, detail: &str) {
        let gen = self
            .entries
            .lock()
            .get(id)
            .map(|e| e.suspend_gen)
            .unwrap_or(0);
        self.report_failure_with_detail(id, kind, gen, detail);
    }

    /// `gen` = lease 选号时的世代快照;旧世代的迟到 suspend 上报会被丢弃
    /// (同一次封禁的回声不重复计击)。其余错误类别不看世代。
    pub fn report_failure_with_gen(&self, id: &str, kind: UpstreamErrorKind, gen: u64) {
        self.report_failure_with_detail(id, kind, gen, "");
    }

    /// 记录明确的模型额度窗口，不永久禁用账号，不影响其他模型。
    pub fn report_quota_window(&self, id: &str, model: &str, retry_after: Duration) {
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else { return };
        if e.config_disabled
            || e.disabled_reason
                .is_some_and(|r| r != DisabledReason::RateLimited)
        {
            return;
        }
        // 已确认的窗口信息取代先前普通 429 的估算冷却，不改变其他禁用原因。
        e.disabled = false;
        e.disabled_reason = None;
        e.disabled_until = None;
        e.paced_until = None;
        e.quota_windows.retain(|_, until| *until > Instant::now());
        e.quota_windows
            .insert(model.to_string(), Instant::now() + retry_after);
        tracing::warn!(
            account = %id,
            model,
            reset_in_secs = retry_after.as_secs(),
            "额度窗口耗尽,恢复前不再请求此号此模型;改锚前等待 60 秒"
        );
        drop(entries);
        self.anchor_ready.notify_waiters();
    }

    /// [`Self::report_failure_with_gen`] 的带详情版。`detail` = 上游错误原文
    /// (截断):TokenInvalid 判死必须留下证据 —— shouldLogout(服务端踢会话,
    /// 终态)/ 401(RT 被外部轮换)/ 403(出口被拦)外观相同但处置完全不同,
    /// 2026-09-08 bot3/4/5 事故排查就卡在日志只剩一句"永久失效"。
    pub fn report_failure_with_detail(
        &self,
        id: &str,
        kind: UpstreamErrorKind,
        gen: u64,
        detail: &str,
    ) {
        self.report_failure_full(id, kind, gen, None, None, detail, None, None);
    }

    /// 带根凭据世代校验的失败上报：若 `expected_cred_gen` 与当前 `root_cred_gen` 不一致则忽略。
    pub fn report_failure_with_cred_gen(
        &self,
        id: &str,
        kind: UpstreamErrorKind,
        gen: u64,
        expected_cred_gen: Option<u64>,
        detail: &str,
    ) {
        self.report_failure_full(id, kind, gen, expected_cred_gen, None, detail, None, None);
    }

    /// 带 `(root_cred_gen, at_gen)` 双世代校验的失败上报（H3）：
    /// - `TokenInvalid` 同时核对 `root_cred_gen` 与 `at_gen`（过滤已过时 AT 的迟到 401）；
    /// - `QuotaExhausted` / `RateLimited` / 5xx 等只核对 `root_cred_gen`（不被小时级 AT 刷新丢弃）。
    pub fn report_failure_with_gens(
        &self,
        id: &str,
        kind: UpstreamErrorKind,
        gen: u64,
        expected_root_cred_gen: Option<u64>,
        expected_at_gen: Option<u64>,
        detail: &str,
    ) {
        self.report_failure_full(
            id,
            kind,
            gen,
            expected_root_cred_gen,
            expected_at_gen,
            detail,
            None,
            None,
        );
    }

    /// 按上游错误原样上报:与 [`Self::report_failure_with_detail`] 相同,另外带上
    /// [`UpstreamError::quota_resets_at`](额度窗口的重置时刻),让窗口额度用完的号到点自动恢复。
    pub fn report_upstream_failure(&self, id: &str, err: &gw_core::error::UpstreamError, gen: u64) {
        self.report_upstream_failure_inner(id, err, gen, None, None);
    }

    /// [`Self::report_upstream_failure`] 的根凭据世代校验版。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn report_upstream_failure_for_cred_gen(
        &self,
        id: &str,
        err: &gw_core::error::UpstreamError,
        gen: u64,
        expected_cred_gen: u64,
    ) {
        self.report_upstream_failure_inner(id, err, gen, Some(expected_cred_gen), None);
    }

    /// [`Self::report_upstream_failure`] 的 `(root_cred_gen, at_gen)` 双世代校验版（H3）。
    pub fn report_upstream_failure_for_gens(
        &self,
        id: &str,
        err: &gw_core::error::UpstreamError,
        gen: u64,
        expected_root_cred_gen: u64,
        expected_at_gen: u64,
    ) {
        self.report_upstream_failure_inner(
            id,
            err,
            gen,
            Some(expected_root_cred_gen),
            Some(expected_at_gen),
        );
    }

    fn report_upstream_failure_inner(
        &self,
        id: &str,
        err: &gw_core::error::UpstreamError,
        gen: u64,
        expected_root_cred_gen: Option<u64>,
        expected_at_gen: Option<u64>,
    ) {
        // 掉模型(上游限制该号使用某模型)计入号池熔断。放在这里:所有失败出口都经过它,
        // 不依赖各出口有没有 (号,模型) 标记。每个号在窗口内只计一次(熔断器自己去重)。
        if err.model_restriction {
            super::pool_breaker::note(id, super::pool_breaker::EventKind::ModelRestricted);
            if err.confirmed_model_restriction {
                self.disable_kiro_model_restricted(id, gen, expected_root_cred_gen);
            }
        }
        let detail: String = err.to_string().chars().take(300).collect();
        self.report_failure_full(
            id,
            err.kind,
            gen,
            expected_root_cred_gen,
            expected_at_gen,
            &detail,
            err.quota_resets_at,
            err.quota_retry_after,
        );
    }

    fn disable_kiro_model_restricted(
        &self,
        id: &str,
        gen: u64,
        expected_root_cred_gen: Option<u64>,
    ) {
        let lifecycle = {
            let mut entries = self.entries.lock();
            let Some(e) = entries.get_mut(id) else { return };
            if e.account.provider != "kiro"
                || e.config_disabled
                || e.suspend_gen != gen
                || expected_root_cred_gen.is_some_and(|expected| expected != 0 && e.root_cred_gen != expected)
                || (e.disabled && !e.disabled_reason.is_some_and(|reason| {
                    reason == DisabledReason::TooManyFailures
                        || (reason.is_cooldown() && reason != DisabledReason::TemporarilySuspended)
                }))
            {
                return;
            }
            e.disabled = true;
            e.disabled_reason = Some(DisabledReason::ModelRestricted);
            e.disabled_until = None;
            e.probation = false;
            e.suspend_gen += 1;
            e.persist_rev += 1;
            let lifecycle = gw_core::store::SuspendLifecycle {
                suspend_streak: e.suspend_streak,
                reason: Some("model_restricted".into()),
                retry_at: None,
                epoch: e.persist_epoch,
                revision: e.persist_rev,
            };
            self.pending_lifecycle.lock().insert(id.to_owned(), (lifecycle.clone(), true));
            lifecycle
        };
        self.flush_lifecycle_now(id, lifecycle, true);
        tracing::warn!(account = %id, "Kiro 模型访问受限，自动停用账号");
    }

    #[allow(clippy::too_many_arguments)]
    fn report_failure_full(
        &self,
        id: &str,
        kind: UpstreamErrorKind,
        gen: u64,
        expected_root_cred_gen: Option<u64>,
        expected_at_gen: Option<u64>,
        detail: &str,
        quota_resets_at: Option<i64>,
        quota_retry_after: Option<Duration>,
    ) {
        let now = Instant::now();
        let tuning = self.tuning.read().clone();
        let mut flush: Option<(String, gw_core::store::SuspendLifecycle, bool)> = None;
        let mut qw_dirty = false;
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(id) else { return };
        // 已禁用(含手动/额度/永久停用/API Key 态)默认不覆盖原因,幂等；
        // 仅当启用态账号暂时处于可恢复冷却（RateLimited / QuotaWindow / TooManyFailures 等）期间
        // 收到永久 `TokenInvalid` 时，才允许升级为 `InvalidRefreshToken`，防止冷却到期自动复活死 RT（Round2 P1-3）
        // 且绝不穿透 `SuspendedRetired` / `InvalidApiKey` / `ApiKeyInvalidCooldown`（Round3 P2-2）。
        let upgrade_to_permanent_rt_invalid = kind == UpstreamErrorKind::TokenInvalid
            && !e.config_disabled
            && !matches!(
                e.disabled_reason,
                Some(
                    DisabledReason::InvalidRefreshToken
                        | DisabledReason::InvalidApiKey
                        | DisabledReason::SuspendedRetired
                        | DisabledReason::ModelRestricted
                        | DisabledReason::ApiKeyInvalidCooldown
                )
            );
        if e.disabled && !upgrade_to_permanent_rt_invalid {
            return;
        }
        let root_stale = expected_root_cred_gen
            .is_some_and(|expected| expected != 0 && e.root_cred_gen != expected);
        let at_stale = kind == UpstreamErrorKind::TokenInvalid
            && expected_at_gen.is_some_and(|expected| expected != 0 && e.at_gen != expected);
        if (root_stale || at_stale)
            && matches!(
                kind,
                UpstreamErrorKind::TokenInvalid
                    | UpstreamErrorKind::QuotaExhausted
                    | UpstreamErrorKind::RateLimited
                    | UpstreamErrorKind::TemporarilyBlocked
                    | UpstreamErrorKind::ModelNotAvailable
                    | UpstreamErrorKind::ServerError
                    | UpstreamErrorKind::Network
                    | UpstreamErrorKind::Other
            )
        {
            tracing::info!(
                account = %id,
                kind = ?kind,
                expected_root_cred_gen = ?expected_root_cred_gen,
                current_root_cred_gen = e.root_cred_gen,
                expected_at_gen = ?expected_at_gen,
                current_at_gen = e.at_gen,
                "忽略旧凭据/令牌世代的失败上报，避免迟到错误污染新凭据"
            );
            return;
        }
        match kind {
            UpstreamErrorKind::RateLimited => {
                e.rate_limit_strikes = e.rate_limit_strikes.saturating_add(1);
                // 具备最优控制能力就记(与当前算法无关,切换算法时估计不从零开始):
                // 本号最近一次 429 + 池级 429 率(锁序 entries → ci)。
                let class = self.cost_index.as_ref().map(|f| f(&e.account));
                if let Some(class) = class {
                    e.last_429_at = Some(now);
                    self.ci.lock().note_pool(class, now, false, true);
                }
                // google-plan 带上游显式 Retry-After / retryDelay 时优先施加显式冷却（钳位 1..=300s），
                // 绝不因宿主继承的 queue_enabled=true 落入通用毫秒级 rate_limit_pace_ms 节流分支。
                let explicit_gp_cooldown = if e.account.provider == GOOGLE_PLAN_PROVIDER {
                    quota_retry_after
                        .map(|d| d.clamp(Duration::from_secs(1), Duration::from_secs(300)))
                } else {
                    None
                };
                if let Some(cooldown) = explicit_gp_cooldown {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::RateLimited);
                    e.disabled_until = Some(now + cooldown);
                    e.paced_until = None;
                    tracing::warn!(
                        account = %id,
                        strikes = e.rate_limit_strikes,
                        "google-plan 命中限流(显式 Retry-After),冷却 {}s",
                        cooldown.as_secs()
                    );
                } else {
                    // 排队号(企业号形态,不会被封)的 429 口径**与算法无关**,只认
                    // rate_limit_pace_*:生产熔断阈值 0 = 永不因 429 下线。2026-09-30 曾让它在新算法下
                    // 改用 cost_index_pace_*(默认熔断 3 次),企业号连撞 3 次就进了冷却,已回退修正。
                    // cost_index_pace_* 只管个人号:默认**不**节流(历史上定频探测 22 分钟送走 5 个号),
                    // 开了 cost_index_pace_personal 才节流;冷却也不再导致永久改钉 —— 冷却中的热号
                    // 作为「要等的候选」参与比较(见 select_ci)。
                    let ci_active = class.is_some() && tuning.algorithm == SchedulerAlgorithm::CostIndex;
                    let personal_paced = !queue_enabled(&e.account)
                        && ci_active
                        && tuning.ci.pace_personal
                        && class == Some(PriceClass::Personal);
                    let (pace, pace_max_strikes) = if personal_paced {
                        (tuning.ci.pace, tuning.ci.pace_max_strikes)
                    } else {
                        (tuning.rate_limit_pace, tuning.rate_limit_pace_max_strikes)
                    };
                    let pace_eligible = queue_enabled(&e.account) || personal_paced;
                    // 开了排队的号:429 是**跨租户竞争**,不是我方过载 —— 把号整个拉出轮转
                    // 只会让请求转去烧别的号(而企业号往往正握着大部分剩余额度)。
                    // 改成节流:号不下线,只是 pace 毫秒内不被选中,到点继续抢。
                    // 熔断:连续撞太多次说明上游是真把它限死了,退回二值冷却别硬撞。
                    // 熔断阈值 0 = 永不退回冷却。429 只是竞争,真正的下线信号是
                    // 403 TEMPORARILY_SUSPENDED(走 TemporarilyBlocked 分支,1h 冷却)。
                    let paced = pace_eligible
                        && !pace.is_zero()
                        && (pace_max_strikes == 0 || e.rate_limit_strikes <= pace_max_strikes);
                    if paced {
                        self.paced_total
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        e.paced_until = Some(now + pace);
                        tracing::debug!(
                            account = %id, strikes = e.rate_limit_strikes,
                            "命中限流,节流 {}ms(号不下线)", pace.as_millis(),
                        );
                    } else {
                        // claude-dario:基础冷却 60s;即使超过请求剩余预算也保留原锚点,
                        // 等到请求总截止时报等待超时,不将短时 429 扩散到其它健康号。
                        let cooldown = if e.account.provider == "claude-dario" {
                            tuning.dario_rate_limit_cooldown
                        } else if e.account.provider == GOOGLE_PLAN_PROVIDER {
                            gw_google_plan::error::jitter_duration_25pct(tuning.rate_limit_cooldown)
                        } else {
                            tuning.rate_limit_cooldown
                        };
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::RateLimited);
                        e.disabled_until = Some(now + cooldown);
                        e.paced_until = None;
                        tracing::warn!(account = %id, strikes = e.rate_limit_strikes,
                            "命中限流,冷却 {}s", cooldown.as_secs());
                    }
                }
            }
            UpstreamErrorKind::TemporarilyBlocked => {
                // 账号被上游临时封禁:指数退避冷却(base→2→4…倍封顶 cap,±20% 抖动),
                // 连续复活失败达阈值自动退役,状态转换即落库(重启不重抽、不提前复活)。
                // 不换号(worth_switching_account=false)——杜绝把封禁请求扩散到健康号。
                //
                // 世代闸门:旧世代(上次 suspend 转换前就在途)请求的迟到上报不改写
                // 新状态——第一个报告已计击,后续回声只是同一次封禁的余波。
                // (已禁用号在上面被提前 return,能走到这的都是"在役/观察期"的号。)
                if !self.suspend_lifecycle_enabled {
                    let cd = if e.account.provider == GOOGLE_PLAN_PROVIDER {
                        gw_google_plan::error::jitter_duration_25pct(tuning.suspended_cooldown)
                    } else {
                        tuning.suspended_cooldown
                    };
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::TemporarilySuspended);
                    e.disabled_until = Some(now + cd);
                    tracing::warn!(account = %id, "账号被上游临时封禁,冷却 {}s", cd.as_secs());
                } else if gen == e.suspend_gen {
                    e.suspend_streak = e.suspend_streak.saturating_add(1);
                    e.suspend_gen += 1;
                    e.persist_rev += 1;
                    let streak = e.suspend_streak;
                    // 号池熔断只数**首次**被封(连击 0→1):复活后又被封是同一个死号的余波。
                    if streak == 1 {
                        super::pool_breaker::note(id, super::pool_breaker::EventKind::Suspended);
                    }
                    if tuning.suspend_retire_strikes > 0
                        && streak >= tuning.suspend_retire_strikes
                    {
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::SuspendedRetired);
                        e.disabled_until = None;
                        e.probation = false;
                        let lc = gw_core::store::SuspendLifecycle {
                            suspend_streak: streak,
                            reason: Some("suspended_retired".to_string()),
                            retry_at: None,
                            epoch: e.persist_epoch,
                            revision: e.persist_rev,
                        };
                        self.pending_lifecycle
                            .lock()
                            .insert(id.to_string(), (lc.clone(), true));
                        flush = Some((id.to_string(), lc, true));
                        tracing::warn!(account = %id, streak,
                            "连续 suspend 复活失败达阈值,自动退役(待落库)");
                    } else {
                        let cd = suspended_backoff(&tuning, id, streak);
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::TemporarilySuspended);
                        e.disabled_until = Some(now + cd);
                        e.probation = false;
                        let lc = gw_core::store::SuspendLifecycle {
                            suspend_streak: streak,
                            reason: Some("temporarily_suspended".to_string()),
                            retry_at: Some(unix_now() + cd.as_secs() as i64),
                            epoch: e.persist_epoch,
                            revision: e.persist_rev,
                        };
                        self.pending_lifecycle
                            .lock()
                            .insert(id.to_string(), (lc.clone(), false));
                        flush = Some((id.to_string(), lc, false));
                        tracing::warn!(account = %id, streak,
                            "账号被上游临时封禁,冷却 {}s(退避第 {streak} 档)",
                            cd.as_secs());
                    }
                }
            }
            UpstreamErrorKind::EmptyResponse => {
                // v58 固定窗口阈值:窗口内累计达阈值才冷却,避免误伤偶发 empty 的健康号。
                match e.empty_window_start {
                    Some(start) if now.duration_since(start) <= tuning.empty_window => {
                        e.empty_count_in_window += 1;
                    }
                    _ => {
                        e.empty_window_start = Some(now);
                        e.empty_count_in_window = 1;
                    }
                }
                if e.empty_count_in_window >= tuning.empty_threshold {
                    if queue_enabled(&e.account) {
                        // 排队号(企业共享池)空响应不下线:它的空响应多为跨租户拥挤的
                        // 上游抖动(与 429 同哲学——唯一 hold 下线信号是 403 suspend)。
                        // 下线会缩小健康池、让 restock 把"假冷却"当成缺口一直买号。
                        // 只重置窗口计数,号留在轮转里;真毒报文有 poison_memo 多账号
                        // 确认机制兜底,不靠冷却防扩散(EmptyResponse 本来就不换号)。
                        e.empty_window_start = None;
                        e.empty_count_in_window = 0;
                        tracing::debug!(account = %id, "空响应达阈值(排队号不下线,仅计数)");
                    } else {
                        let cd = if e.account.provider == GOOGLE_PLAN_PROVIDER {
                            gw_google_plan::error::jitter_duration_25pct(tuning.empty_cooldown)
                        } else {
                            tuning.empty_cooldown
                        };
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::EmptyResponse);
                        e.disabled_until = Some(now + cd);
                        e.empty_window_start = None;
                        e.empty_count_in_window = 0;
                        tracing::warn!(account = %id, "空响应达阈值,冷却 {}s", cd.as_secs());
                    }
                }
            }
            UpstreamErrorKind::QuotaExhausted => match quota_window_cooldown_for(&e.account.provider, quota_resets_at, unix_now()) {
                Some(cd) => {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::QuotaWindow);
                    e.disabled_until = Some(now + cd);
                    if matches!(e.account.provider.as_str(), "agy" | "google-plan") {
                        qw_dirty = self.stage_quota_window(
                            id,
                            quota_resets_at,
                            credential_fingerprint(&e.account),
                        );
                    }
                    e.quota_window_since = Some(now);
                    tracing::warn!(account = %id, resets_at = ?quota_resets_at,
                        "额度窗口用完,冷却 {}s 到上游重置时刻后自动恢复", cd.as_secs());
                }
                None => {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::QuotaExhausted);
                    e.disabled_until = None;
                    tracing::warn!(account = %id, "额度耗尽,禁用");
                }
            },
            UpstreamErrorKind::TokenInvalid => {
                if gw_kiro::machine_id::is_api_key_credential(&e.account) {
                    // ksk_ 没有 refresh_token:控制面 401/403 已在 gw-kiro 侧降级为可重试错误,
                    // 走到这里的只可能是**主推理**明确返回的凭据失效类错误。
                    // 但单次/短时间内的失效不足以判死(区域回落、权限面抖动都会以 401/403 现身),
                    // 必须连续 ≥3 次且跨越 ≥10 分钟才允许按凭据失效处理;在此之前只记账号问题、不停用。
                    let since = *e.api_key_invalid_since.get_or_insert(now);
                    e.api_key_invalid_streak = e.api_key_invalid_streak.saturating_add(1);
                    let span = now.saturating_duration_since(since);
                    if e.api_key_invalid_streak >= API_KEY_INVALID_MIN_STREAK
                        && span >= API_KEY_INVALID_MIN_SPAN
                    {
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::InvalidApiKey);
                        e.disabled_until = None;
                        tracing::error!(account = %id, streak = e.api_key_invalid_streak, span_secs = span.as_secs(), "ksk_ 主推理连续返回凭据失效类错误且跨越足够时间,按凭据失效禁用: {detail}");
                    } else {
                        // 不判死,但短冷却,免得观察期里每个请求都先撞这个号再换号。
                        if !e.disabled {
                            e.disabled = true;
                            e.disabled_reason = Some(DisabledReason::ApiKeyInvalidCooldown);
                            e.disabled_until = Some(now + API_KEY_INVALID_COOLDOWN);
                            e.paced_until = None;
                        }
                        tracing::warn!(account = %id, streak = e.api_key_invalid_streak, span_secs = span.as_secs(), "ksk_ 主推理返回凭据失效类错误:未达「连续≥3次且跨越≥10分钟」,不停用,短冷却 {}s: {detail}", API_KEY_INVALID_COOLDOWN.as_secs());
                    }
                } else {
                    let current_fp = e
                        .account
                        .extra_str("refresh_token")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(gw_core::error::credential_refresh_token_fp);
                    // refresh_token 永久失效:立即禁用(worker 区分 access vs refresh 失效;
                    // 这里收到的是已判定的永久失效)。锁存失效凭据指纹防止未换凭据盲目 reset。
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::InvalidRefreshToken);
                    e.invalid_refresh_token_fp = current_fp;
                    e.disabled_until = None;
                    if detail.is_empty() {
                        tracing::error!(account = %id, "refresh_token 永久失效,禁用");
                    } else {
                        tracing::error!(account = %id, "refresh_token 永久失效,禁用: {detail}");
                    }
                }
            }
            UpstreamErrorKind::ServerError | UpstreamErrorKind::Network | UpstreamErrorKind::Other => {
                e.failure_count += 1;
                // 瞬时失败也要留证据:Network/ServerError 曾经只计数不记文案,dario 链路
                // 「worker→sidecar 连接失败」连续 8 次零日志可查(2026-10-12)。
                if detail.is_empty() {
                    tracing::warn!(account = %id, kind = ?kind, "请求失败({}次)", e.failure_count);
                } else {
                    tracing::warn!(account = %id, kind = ?kind, "请求失败({}次): {detail}", e.failure_count);
                }
                if kind == UpstreamErrorKind::Network {
                    if let Some(cool) = e.note_network_failure(Instant::now()) {
                        tracing::warn!(account = %id, cool_secs = cool.as_secs(),
                            "连续网络失败,暂时避开该号(没有别的号可用时仍会用它)");
                    }
                }
                if e.failure_count >= tuning.max_failures {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::TooManyFailures);
                    tracing::warn!(account = %id, "连续失败 {} 次,自动禁用", e.failure_count);
                }
            }
            // BadRequest 是请求本身问题,不惩罚账号。
            // ModelNotAvailable(该号不支持此模型)同样**不惩罚账号**——它仍能服务其它模型;
            // 换号 + `(账号,模型)` 不可用标记由调用方处理(见 [`Self::mark_model_unavailable`])。
            // Overloaded(上游模型级容量不足)也**不惩罚账号**:2026-07-25 opus-5 事故正是把它
            // 当 ServerError 记进 failure_count,35 秒内禁光 7 个健康号 + 触发全灭自愈;而禁用
            // 对**所有模型**生效,连带 opus-4-6/sonnet-5 一起挂。
            // 这里刻意**穷举**而非用 `spares_account_health()` 做守卫:守卫会让新增 kind 悄悄
            // 落进某个分支,穷举则编译不过、强迫做决策。两者一致性由
            // `spares_account_health_matches_no_penalty_arms` 测试锁住。
            // ContentFiltered(上游分类器拒答)拒的是内容,号本身健康;以前混在 EmptyResponse
            // 里累加空响应计数,同一会话反复触发会把健康号冷却掉。
            UpstreamErrorKind::BadRequest
            | UpstreamErrorKind::ModelNotAvailable
            | UpstreamErrorKind::Overloaded
            | UpstreamErrorKind::ContentFiltered
            // 伪造签名是客户的问题,号本身健康。
            | UpstreamErrorKind::SignatureInvalid
            // 协议守卫拦截只记运行态标记并告警，不惩罚账号健康。
            | UpstreamErrorKind::GuardBlocked => {}
        }
        drop(entries);
        if qw_dirty {
            self.flush_quota_window();
        }
        // 即时落库(B4):把"崩溃丢转换"窗口从 30s sync 周期压到毫秒级;
        // 失败不致命——队列条目仍在,sync 周期会重试。
        if let Some((fid, lc, sd)) = flush {
            self.flush_lifecycle_now(&fid, lc, sd);
        }
    }

    /// suspend 状态转换的即时落库(detached,不阻塞上报路径)。条件写(epoch)
    /// 保证与人工恢复竞态时旧状态写不回;无 store(测试)或无运行时上下文时跳过,
    /// 队列 + 30s sync 周期仍是完整兜底。
    fn flush_lifecycle_now(
        &self,
        id: &str,
        lc: gw_core::store::SuspendLifecycle,
        set_disabled: bool,
    ) {
        let Some(store) = self.lifecycle_store.read().clone() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let id = id.to_string();
        handle.spawn(async move {
            let r = tokio::task::spawn_blocking(move || {
                store.persist_suspend_lifecycle(&id, &lc, set_disabled)
            })
            .await;
            match r {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    // epoch 竞态落败(人工恢复更新):正常路径,sync 对账会采用库内真相。
                    tracing::debug!("suspend 生命周期即时落库:epoch 落败,待 sync 对账");
                }
                Ok(Err(e)) => tracing::warn!("suspend 生命周期即时落库失败(sync 周期会重试): {e}"),
                Err(e) => tracing::warn!("suspend 生命周期落库任务失败: {e}"),
            }
        });
    }

    /// 标记 `(账号, 模型)` 不可用(收到 `INVALID_MODEL_ID` = `ModelNotAvailable` 时调用)。
    /// 后续选号把该 `(号,模型)` 从合格集剔除(见 [`Self::is_model_unavailable`]),路由到
    /// 有该模型的号,而**不禁用**该号(它仍服务其它模型)。
    /// 解除会话 `session_key` 与账号 `account_id` 的亲和(该号上游过载时调用,2026-11-24 codex)。
    ///
    /// - 该号是会话的 primary:整条亲和作废(伙伴随之作废),下次该会话按常规重新选号;
    /// - 该号只是溢出伙伴:只清伙伴位,主线不动;
    /// - 其它情况不动。返回是否真的改了亲和。
    ///
    /// 不碰账号本身的健康/冷却:过载是上游容量问题,号没坏(见 `Overloaded` 不扣健康)。
    pub fn release_affinity(&self, session_key: &str, account_id: &str) -> bool {
        let mut map = self.affinity.lock();
        let Some(ent) = map.get_mut(session_key) else {
            return false;
        };
        if ent.primary == account_id {
            map.remove(session_key);
            return true;
        }
        if ent.overflow.as_deref() == Some(account_id) {
            ent.overflow = None;
            return true;
        }
        false
    }

    /// 号级拒答冷却:把在役的号冷却 `cooldown`(到期由 heal_cooldowns 自动恢复)。
    /// 已禁用 / 冷却中的号不动(不延长别的原因的禁用,也不把持久禁用改成会自愈的冷却)。
    /// 返回是否真的冷却了。
    pub fn cool_for_refusals(&self, account_id: &str, cooldown: Duration) -> bool {
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(account_id) else {
            return false;
        };
        if e.disabled {
            return false;
        }
        e.disabled = true;
        e.disabled_reason = Some(DisabledReason::RefusalCooldown);
        e.disabled_until = Some(Instant::now() + cooldown);
        e.paced_until = None;
        true
    }

    /// Codex 静默降智诊断上报与自动冷却：
    /// - 命中 `is_user_risk`（`sb_reasons="user_risk"`）→ 立即自动冷却 30 分钟；
    /// - 连续 3 轮命中 `is_zero_reasoning_collapse`（`effort >= medium` 却 0 reasoning tokens）→ 自动冷却 15 分钟；
    /// - 命中 `rerouted` → 进入 15 分钟软冷却（`drain_until`），新会话优先避开该号；
    /// - 正常产出 `reasoning_output_tokens > 0` → 清零塌陷连击。
    /// 返回触发的冷却原因标签（若触发冷却）。
    pub fn report_codex_diagnostics(
        &self,
        account_id: &str,
        diag: &gw_core::NativeDiagnostics,
    ) -> Option<&'static str> {
        const USER_RISK_COOLDOWN: Duration = Duration::from_secs(30 * 60);
        const ZERO_REASONING_COOLDOWN: Duration = Duration::from_secs(15 * 60);
        const WATCHLIST_COOLDOWN: Duration = Duration::from_secs(20 * 60);
        const REROUTED_DRAIN: Duration = Duration::from_secs(15 * 60);
        const ZERO_REASONING_THRESHOLD: u32 = 5;
        const WATCHLIST_WINDOW_CAP: usize = 20;
        const WATCHLIST_MIN_SAMPLES: usize = 6;

        let now = Instant::now();
        let mut entries = self.entries.lock();
        let e = entries.get_mut(account_id)?;

        if diag.is_user_risk {
            tracing::error!(
                account = %account_id,
                sb_reasons = ?diag.sb_reasons,
                sb_engaged = diag.sb_engaged,
                "🚨 Codex 账号命中 user_risk 风险标记，自动冷却 {}s",
                USER_RISK_COOLDOWN.as_secs()
            );
            if !e.disabled {
                e.disabled = true;
                e.disabled_reason = Some(DisabledReason::DegradedCooldown);
                e.disabled_until = Some(now + USER_RISK_COOLDOWN);
                e.paced_until = None;
            }
            return Some("user_risk");
        }

        if diag.is_zero_reasoning_collapse && diag.reasoning_output_tokens == Some(0) {
            e.degraded_zero_reasoning_streak = e.degraded_zero_reasoning_streak.saturating_add(1);
            let streak = e.degraded_zero_reasoning_streak;
            tracing::warn!(
                account = %account_id,
                streak,
                effort_req = ?diag.effort_req,
                effort_resp = ?diag.effort_resp,
                "Codex 账号出现 0-reasoning 塌陷（第 {streak}/{ZERO_REASONING_THRESHOLD} 次）"
            );
            if streak >= ZERO_REASONING_THRESHOLD {
                e.degraded_zero_reasoning_streak = 0;
                tracing::error!(
                    account = %account_id,
                    "🚨 Codex 账号连续 {ZERO_REASONING_THRESHOLD} 轮 0-reasoning 塌陷，自动冷却 {}s",
                    ZERO_REASONING_COOLDOWN.as_secs()
                );
                if !e.disabled {
                    e.disabled = true;
                    e.disabled_reason = Some(DisabledReason::DegradedCooldown);
                    e.disabled_until = Some(now + ZERO_REASONING_COOLDOWN);
                    e.paced_until = None;
                }
                return Some("zero_reasoning_collapse");
            }
        } else if diag.reasoning_output_tokens.is_some_and(|n| n > 0) {
            e.degraded_zero_reasoning_streak = 0;
        }

        // 安全缓冲高频触发滑动窗口：仅纳入拿到真实终态观测的样本（`diag.observed_terminal == true`），
        // 避免断连、取消、建流前失败稀释命中率。
        // 注：官方 `codex-cli 0.178.0` / `gpt-6.3-astra` 在所有健康回复上都会返回 `safety_buffering=false`
        // 且 `sb_engaged=0`，因此绝不能把 `safety_buffering == Some(false)` 当成异常观察名单误封号；
        // 仅当上游实际发生安全缓冲扣留（`sb_engaged > 0`）且样本 >= 6、命中率 >= 70% 时自动冷却 20 分钟。
        if diag.observed_terminal {
            let hit = diag.sb_engaged > 0;
            if e.codex_watchlist_window.len() >= WATCHLIST_WINDOW_CAP {
                e.codex_watchlist_window.pop_front();
            }
            e.codex_watchlist_window.push_back(hit);
            let total = e.codex_watchlist_window.len();
            if total >= WATCHLIST_MIN_SAMPLES {
                let hits = e.codex_watchlist_window.iter().filter(|&&h| h).count();
                if hits * 10 >= total * 7 {
                    e.codex_watchlist_window.clear();
                    let until = now + WATCHLIST_COOLDOWN;
                    if e.drain_until.is_none_or(|cur| cur < until) {
                        e.drain_until = Some(until);
                    }
                    if !e.disabled {
                        e.disabled = true;
                        e.disabled_reason = Some(DisabledReason::DegradedCooldown);
                        e.disabled_until = Some(until);
                        e.paced_until = None;
                    }
                    tracing::error!(
                        account = %account_id,
                        hits,
                        total,
                        "🚨 Codex 账号安全缓冲实际触发（sb_engaged>0）命中率 {hits}/{total} >= 70%，自动冷却 {}s",
                        WATCHLIST_COOLDOWN.as_secs()
                    );
                    return Some("watchlist_high_rate");
                }
            }
        }

        if diag.rerouted {
            let until = now + REROUTED_DRAIN;
            if e.drain_until.is_none_or(|cur| cur < until) {
                e.drain_until = Some(until);
            }
            tracing::warn!(
                account = %account_id,
                effort_req = ?diag.effort_req,
                effort_resp = ?diag.effort_resp,
                "Codex 账号命中服务端模型改道 (rerouted=true)，进入 15m 软降权"
            );
            return Some("rerouted");
        }
        None
    }

    /// 只打一条「完整模型名 + 固定存活期」的标记。正式代码的各失败出口优先走
    /// [`Self::note_model_unavailable`] / [`Self::note_model_unavailable_for_cred_gen`]。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn mark_model_unavailable(&self, account_id: &str, model: &str) {
        let ttl = self.model_unavailable_ttl();
        put_mark(
            &mut self.model_unavailable.lock(),
            ttl,
            account_id,
            MarkKey::Exact(model.to_string()),
            ModelMark { at: Instant::now(), until: None, transient: false },
        );
    }

    /// 带根凭据世代校验的模型不可用标记：若 `expected_cred_gen != 0` 且当前账号根凭据世代已推进
    /// （或账号已被移除），忽略旧世代迟到的 `ModelNotAvailable`，避免污染刚轮换/变更的新凭据。
    pub fn mark_model_unavailable_for_cred_gen(
        &self,
        account_id: &str,
        model: &str,
        expected_cred_gen: u64,
    ) {
        if expected_cred_gen != 0 {
            let entries = self.entries.lock();
            let Some(e) = entries.get(account_id) else {
                return;
            };
            if e.root_cred_gen != expected_cred_gen {
                tracing::info!(
                    account = %account_id,
                    model = %model,
                    expected_cred_gen,
                    current_cred_gen = e.root_cred_gen,
                    "忽略旧根凭据世代的模型不可用标记，避免污染刚轮换/变更的新凭据"
                );
                return;
            }
            // 锁序 entries → model_unavailable（与 sync_accounts_since / live_model_marks 一致）
            let ttl = self.model_unavailable_ttl();
            put_mark(
                &mut self.model_unavailable.lock(),
                ttl,
                account_id,
                MarkKey::Exact(model.to_string()),
                ModelMark { at: Instant::now(), until: None, transient: false },
            );
            return;
        }
        self.mark_model_unavailable(account_id, model);
    }

    /// 带根凭据世代校验的 [`Self::note_model_unavailable`]：保留前缀/重置时刻语义并忽略旧世代迟到报错。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn note_model_unavailable_for_cred_gen(
        &self,
        account_id: &str,
        model: &str,
        err: &gw_core::error::UpstreamError,
        expected_cred_gen: u64,
    ) {
        if err.kind != UpstreamErrorKind::ModelNotAvailable {
            return;
        }
        if expected_cred_gen != 0 {
            let entries = self.entries.lock();
            let Some(e) = entries.get(account_id) else {
                return;
            };
            if e.root_cred_gen != expected_cred_gen {
                tracing::info!(
                    account = %account_id,
                    model = %model,
                    expected_cred_gen,
                    current_cred_gen = e.root_cred_gen,
                    "忽略旧根凭据世代的模型不可用标记，避免污染刚轮换/变更的新凭据"
                );
                return;
            }
            // 锁序 entries → model_unavailable
            self.note_model_unavailable(account_id, model, err);
            return;
        }
        self.note_model_unavailable(account_id, model, err);
    }

    /// 记录一次协议守卫拦截(不禁用账号、不扣健康),并返回是否需要发送去重预警通知。
    pub fn mark_guard_blocked(&self, account_id: &str, message: &str) -> GuardBlockEvent {
        self.mark_guard_blocked_at(account_id, message, Instant::now(), unix_now())
    }

    fn mark_guard_blocked_at(
        &self,
        account_id: &str,
        message: &str,
        now_mono: Instant,
        now_unix: i64,
    ) -> GuardBlockEvent {
        let (scope, code, field) = parse_guard_blocked_detail(message);
        // 锁序：先单独查 entries 判断是否为通道级锁存（释放后再拿 guard_blocked / guard_notify_at）。
        // google-plan 全通道守卫与 codex 通道级（scope=codex）锁存必须按通道键去重，避免 N 个账号各发一封轰炸告警；
        // codex 账号级/模型级隔离仍按 account_id 保留独立去重。
        let dedup_subject = {
            let is_gp = account_id == GOOGLE_PLAN_PROVIDER
                || self
                    .entries
                    .lock()
                    .get(account_id)
                    .is_some_and(|e| e.account.provider == GOOGLE_PLAN_PROVIDER);
            if is_gp {
                GOOGLE_PLAN_PROVIDER.to_string()
            } else if scope == "codex" || account_id == "codex" {
                "codex".to_string()
            } else if scope == "kilo" || account_id == "kilo" {
                "kilo".to_string()
            } else {
                account_id.to_string()
            }
        };
        let hit_count = {
            let mut map = self.guard_blocked.lock();
            match map.get_mut(account_id) {
                Some(prev)
                    if now_mono.saturating_duration_since(prev.last_seen_mono) < GUARD_BLOCKED_TTL
                        && prev.scope == scope
                        && prev.code == code
                        && prev.field == field =>
                {
                    prev.hit_count = prev.hit_count.saturating_add(1);
                    prev.last_seen_at = now_unix;
                    prev.last_seen_mono = now_mono;
                    prev.hit_count
                }
                _ => {
                    map.insert(
                        account_id.to_string(),
                        GuardBlockEntry {
                            scope: scope.clone(),
                            code: code.clone(),
                            field: field.clone(),
                            first_seen_at: now_unix,
                            last_seen_at: now_unix,
                            last_seen_mono: now_mono,
                            hit_count: 1,
                        },
                    );
                    1
                }
            }
        };
        let should_notify = {
            let mut notify_map = self.guard_notify_at.lock();
            let key = (dedup_subject, code.clone(), field.clone());
            let fire = match notify_map.get(&key) {
                Some(last) => now_mono.saturating_duration_since(*last) >= GUARD_NOTIFY_COOLDOWN,
                None => true,
            };
            if fire {
                notify_map.insert(key, now_mono);
                if notify_map.len() > 256 {
                    let keep_window = GUARD_NOTIFY_COOLDOWN * 2;
                    notify_map.retain(|_, t| now_mono.saturating_duration_since(*t) < keep_window);
                }
            }
            fire
        };
        GuardBlockEvent {
            scope,
            code,
            field,
            hit_count,
            should_notify,
        }
    }

    /// 管理员人工解除通道级协议守卫后清理该通道的运行态守卫记录与告警去重窗口，
    /// 确保若随后再次触发新守卫异常能够第一时间重新发送告警。
    pub fn clear_guard_blocked_for(&self, subject: &str) {
        let clear_all = matches!(subject, GOOGLE_PLAN_PROVIDER | "codex" | "kilo");
        self.guard_blocked.lock().retain(|k, _| {
            if clear_all {
                false
            } else {
                k != subject
            }
        });
        self.guard_notify_at.lock().retain(|(subj, _, _), _| {
            if clear_all {
                false
            } else {
                subj != subject
            }
        });
    }

    /// 统计当前组内未禁用且未被协议守卫拦截的可用账号数 `(available_unblocked, total_enabled)`。
    pub fn unblocked_available_counts(&self, view: Option<&GroupView>) -> (usize, usize) {
        let now = Instant::now();
        let mut entries = self.entries.lock();
        Self::heal_cooldowns(&mut entries, now, self.suspend_lifecycle_enabled);
        let active_guards = self.live_guard_blocks(now);
        let mut available = 0usize;
        let mut total_enabled = 0usize;
        for e in entries.values() {
            if let Some(v) = view {
                if !v.contains(&e.account.account_id) {
                    continue;
                }
            }
            if e.config_disabled {
                continue;
            }
            total_enabled += 1;
            if !e.disabled && !active_guards.contains_key(&e.account.account_id) {
                available += 1;
            }
        }
        (available, total_enabled)
    }

    /// 按上游报错登记 `(账号, 模型)` 不可用。报错不是 `ModelNotAvailable` 时什么都不做,
    /// 所以各失败出口可以无条件调用。
    /// 比 [`Self::mark_model_unavailable`] 多认两样东西(都没有时两者等价):
    /// - [`UpstreamError::quota_resets_at`](gw_core::error::UpstreamError::quota_resets_at):
    ///   独立额度池用完,标记到重置时刻(外加 [`QUOTA_WINDOW_MARGIN`])到期,不按固定存活期多停。
    ///   时刻远得不像窗口额度(见 [`quota_window_cooldown`])时退回固定存活期。
    /// - [`UpstreamError::unavailable_scope`](gw_core::error::UpstreamError::unavailable_scope):
    ///   同一额度池的模型按前缀整组登记。请求的模型若不在这些前缀里(别名),另记一条完整模型名,
    ///   保证发起这次请求的模型名一定被跳过 —— 否则会在同一个号上反复撞。
    ///
    /// 2026-12-06 线上:agy 的 Claude 5 小时额度用完,上游说 2~3 小时后重置,标记却固定停 6 小时;
    /// 且 opus、sonnet 各撞一次才都停下。
    pub fn note_model_unavailable(&self, account_id: &str, model: &str, err: &gw_core::error::UpstreamError) {
        if err.kind != UpstreamErrorKind::ModelNotAvailable {
            return;
        }
        let ttl = self.model_unavailable_ttl();
        let now = Instant::now();
        let quota_left = quota_window_cooldown(err.quota_resets_at, unix_now());
        // 额度重置时刻优先;没有时才看「目录暂缺」的短存活期(两者都没有 = 固定存活期)。
        let transient = quota_left.is_none() && err.unavailable_ttl.is_some();
        let mark = ModelMark {
            at: now,
            // 短存活期不超过固定存活期(热设置把固定存活期调得比它还短时,以热设置为准)。
            until: quota_left.or(err.unavailable_ttl.map(|t| t.min(ttl))).map(|left| now + left),
            transient,
        };
        let mut marks = self.model_unavailable.lock();
        let mut covered = false;
        for prefix in err.unavailable_scope.iter().filter(|p| !p.is_empty()) {
            covered |= model_has_prefix(model, prefix);
            put_mark(&mut marks, ttl, account_id, MarkKey::Prefix(prefix.clone()), mark);
        }
        if !covered {
            put_mark(&mut marks, ttl, account_id, MarkKey::Exact(model.to_string()), mark);
        }
    }

    /// `(账号, 模型)` 是否被标记不可用且标记还没到期(选号过滤谓词用)。
    /// 表规模小(仅区域受限对 + 额度池前缀),线性扫描避免每次选号为查询分配 key String。
    pub fn is_model_unavailable(&self, account_id: &str, model: &str) -> bool {
        self.is_model_unavailable_at(account_id, model, Instant::now())
    }

    /// [`Self::is_model_unavailable`] 的带时刻版本(测试用它推进时间,不去改标记里的 `Instant`)。
    fn is_model_unavailable_at(&self, account_id: &str, model: &str, now: Instant) -> bool {
        let ttl = self.model_unavailable_ttl();
        self.model_unavailable.lock().iter().any(|((a, key), mark)| {
            a == account_id && key.covers(model) && mark.remaining(now, ttl).is_some()
        })
    }

    /// `(账号, 模型)` 上生效标记的剩余秒数(多条都盖住时取最长的);没有生效标记返回 `None`。
    /// 与 [`Self::is_model_unavailable`] 同一套匹配,供 worker `models/local` 端点逐个模型展示。
    pub fn model_mark_remaining_secs(&self, account_id: &str, model: &str) -> Option<u64> {
        self.model_mark_remaining_at(account_id, model, Instant::now()).map(|left| left.as_secs())
    }

    fn model_mark_remaining_at(&self, account_id: &str, model: &str, now: Instant) -> Option<Duration> {
        let ttl = self.model_unavailable_ttl();
        self.model_unavailable
            .lock()
            .iter()
            .filter(|((a, key), _)| a == account_id && key.covers(model))
            .filter_map(|(_, mark)| mark.remaining(now, ttl))
            .max()
    }

    /// 记一次该模型的**显式**上游过载信号(收到 `Overloaded` 时调用),开启
    /// [`MODEL_OVERLOAD_WINDOW`] 窗口。见字段 [`Self::model_overloaded`] 的说明。
    pub fn mark_model_overloaded(&self, model: &str) {
        self.model_overloaded
            .lock()
            .insert(model.to_string(), Instant::now());
    }

    /// 该模型当前是否处于过载窗口内(距上次显式过载信号 < [`MODEL_OVERLOAD_WINDOW`])。
    pub fn is_model_overloaded(&self, model: &str) -> bool {
        self.model_overloaded
            .lock()
            .get(model)
            .is_some_and(|t| t.elapsed() < MODEL_OVERLOAD_WINDOW)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// 开了 `extra.queue_enabled` 的账号(企业号形态)。
    fn qacct(id: &str, concurrency: u32) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        extra.insert("queue_enabled".to_string(), serde_json::json!(true));
        Arc::new(Account {
            account_id: id.to_string(),
            provider: "kiro".into(),
            max_concurrency: concurrency,
            disabled: false,
            created_at: 0,
            extra,
        })
    }

    fn acct(id: &str, concurrency: u32, priority: Option<i64>) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        if let Some(p) = priority {
            extra.insert("priority".to_string(), serde_json::json!(p));
        }
        Arc::new(Account {
            account_id: id.to_string(),
            provider: "kiro".into(),
            max_concurrency: concurrency,
            disabled: false,
            created_at: 0,
            extra,
        })
    }

    /// 开了排队**且**带优先级的号(自购速刷号形态:挂最高层 + 允许节流)。
    fn qacct_p(id: &str, concurrency: u32, priority: i64) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        extra.insert("queue_enabled".to_string(), serde_json::json!(true));
        extra.insert("priority".to_string(), serde_json::json!(priority));
        Arc::new(Account {
            account_id: id.to_string(),
            provider: "kiro".into(),
            max_concurrency: concurrency,
            disabled: false,
            created_at: 0,
            extra,
        })
    }

    fn sched(accounts: Vec<Arc<Account>>) -> AccountScheduler {
        AccountScheduler::new(accounts, &SchedulerConfig::default())
    }

    /// 带 RPM 上限的号(付费号形态:低并发 + 定频)。
    fn racct(id: &str, concurrency: u32, priority: i64, rpm: i64) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        extra.insert("priority".to_string(), serde_json::json!(priority));
        extra.insert("rpm_limit".to_string(), serde_json::json!(rpm));
        Arc::new(Account {
            account_id: id.to_string(),
            provider: "kiro".into(),
            max_concurrency: concurrency,
            disabled: false,
            created_at: 0,
            extra,
        })
    }

    /// 默认连续失败禁用阈值(配置默认值,测试断言用)。
    fn max_failures() -> u32 {
        SchedulerConfig::default().max_failures
    }

    #[test]
    fn model_unavailable_marks_only_that_pair() {
        let s = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        assert!(!s.is_model_unavailable("a", "claude-sonnet-5"));
        s.mark_model_unavailable("a", "claude-sonnet-5");
        assert!(s.is_model_unavailable("a", "claude-sonnet-5"));
        // 只影响该 (号,模型) 对:同号其它模型、其它号同模型都不受影响。
        assert!(!s.is_model_unavailable("a", "claude-opus-4-8"));
        assert!(!s.is_model_unavailable("b", "claude-sonnet-5"));
    }

    #[test]
    fn model_not_available_never_disables_or_counts_failure() {
        let s = sched(vec![acct("a", 2, None)]);
        // 反复上报 ModelNotAvailable 也绝不禁用/不计失败(号仍能服务其它模型)。
        for _ in 0..(max_failures() + 3) {
            s.report_failure("a", UpstreamErrorKind::ModelNotAvailable);
        }
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        assert!(!a.disabled, "ModelNotAvailable 不得禁用账号");
        assert_eq!(a.failure_count, 0, "ModelNotAvailable 不得计失败");
    }

    #[test]
    fn status_snapshot_exposes_model_unavailable_marks() {
        // 面板排障口径:号整体"正常"但被逐模型标记(上游半死)时,snapshot 必须带出来。
        let s = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        s.mark_model_unavailable("a", "claude-sonnet-5");
        s.mark_model_unavailable("a", "claude-opus-5");
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        let models: Vec<&str> = a.model_unavailable.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(
            models,
            vec!["claude-opus-5", "claude-sonnet-5"],
            "标记按模型名排序,两个都在"
        );
        for m in &a.model_unavailable {
            assert!(
                m.remaining_secs > 0 && m.remaining_secs <= MODEL_UNAVAILABLE_TTL.as_secs(),
                "剩余秒数应在 (0, TTL] 内,实际 {}",
                m.remaining_secs
            );
        }
        let b = snap.iter().find(|x| x.account_id == "b").unwrap();
        assert!(b.model_unavailable.is_empty(), "未被标记的号应为空数组");
    }

    #[test]
    fn model_unavailable_ttl_hot_setting() {
        // 热设置缩短 TTL 后,已存活超过新 TTL 的标记立即失效;下限 60s。
        let s = sched(vec![acct("a", 2, None)]);
        s.model_unavailable.lock().insert(
            ("a".to_string(), MarkKey::Exact("claude-opus-5".to_string())),
            ModelMark::plain(Instant::now() - Duration::from_secs(600)),
        );
        assert!(s.is_model_unavailable("a", "claude-opus-5"), "默认 6h 内仍标记");
        let cfg = SchedulerConfig { model_unavailable_ttl_secs: 300, ..SchedulerConfig::default() };
        s.update_tuning(&cfg);
        assert!(!s.is_model_unavailable("a", "claude-opus-5"), "TTL 改成 300s 后 600s 前的标记已过期");
        assert!(s.status_snapshot()[0].model_unavailable.is_empty());
        s.update_tuning(&SchedulerConfig { model_unavailable_ttl_secs: 0, ..SchedulerConfig::default() });
        assert_eq!(s.model_unavailable_ttl(), Duration::from_secs(60), "下限 60s");
    }

    #[test]
    fn status_snapshot_mark_ttl_counts_down_and_expired_marks_vanish() {
        // 对抗"剩余时间不递减、过期不消失"(方向写反时两个都破,且范围内的断言抓不住)。
        let s = sched(vec![acct("a", 2, None)]);
        {
            let mut marks = s.model_unavailable.lock();
            // 已存活 TTL-10s → 剩余应 ≈10s。
            marks.insert(
                ("a".to_string(), MarkKey::Exact("claude-opus-5".to_string())),
                ModelMark::plain(Instant::now() - (MODEL_UNAVAILABLE_TTL - Duration::from_secs(10))),
            );
            // 已过期 → 不得出现在快照。
            marks.insert(
                ("a".to_string(), MarkKey::Exact("claude-sonnet-5".to_string())),
                ModelMark::plain(Instant::now() - (MODEL_UNAVAILABLE_TTL + Duration::from_secs(60))),
            );
        }
        let snap = s.status_snapshot();
        let a = &snap[0];
        assert_eq!(a.model_unavailable.len(), 1, "过期标记应被滤掉");
        let m = &a.model_unavailable[0];
        assert_eq!(m.model, "claude-opus-5");
        assert!(
            (5..=10).contains(&m.remaining_secs),
            "剩余应≈10s(递减),实际 {}",
            m.remaining_secs
        );
    }

    /// 独立额度池用完改报的「模型不可用」:带重置时刻 + 池范围。
    fn pool_quota_err(resets_in_secs: i64) -> gw_core::error::UpstreamError {
        gw_core::error::UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "Claude/GPT 额度池用完")
            .with_quota_resets_at(unix_now() + resets_in_secs)
            .with_unavailable_scope(["claude-", "gpt-oss-"])
    }

    /// 从现在起过了 `secs` 秒的时刻(只做加法:Instant 减大数在刚开机的机器上会越界)。
    fn after(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    #[test]
    fn pool_quota_mark_expires_at_upstream_reset_not_fixed_ttl() {
        // 2026-12-06 线上:上游说 2h13m 后重置,标记却固定停 6h。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(8000));
        assert!(s.is_model_unavailable("a", "claude-opus-5-5"));
        let snap = s.status_snapshot();
        let m = &snap[0].model_unavailable;
        assert!(!m.is_empty() && m.iter().all(|x| x.quota && x.prefix), "来自额度池的前缀标记要标出来: {m:?}");
        let want = 8000 + QUOTA_WINDOW_MARGIN.as_secs();
        for x in m {
            assert!((want - 5..=want).contains(&x.remaining_secs), "剩余应≈重置时刻+余量,实际 {}", x.remaining_secs);
        }
        // 重置时刻之前一直停着;过了重置时刻 + 余量就恢复(远早于固定 6h)。
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(want - 60)));
        assert!(
            !s.is_model_unavailable_at("a", "claude-opus-5-5", after(want + 5)),
            "到重置时刻就该恢复,不该等满固定存活期"
        );
        assert!(s.live_model_marks(after(want + 5)).is_empty());
        assert!(want + 5 < MODEL_UNAVAILABLE_TTL.as_secs(), "这条用例要求重置时刻早于固定存活期");
    }

    #[test]
    fn pool_quota_mark_outlives_fixed_ttl_when_reset_is_later() {
        // 周额度用完:5 天后才重置,过了固定存活期也不能放回去白撞。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(5 * 86_400));
        let past_ttl = after(MODEL_UNAVAILABLE_TTL.as_secs() + 3600);
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", past_ttl), "重置时刻没到,仍应跳过");
        let left = s.model_mark_remaining_at("a", "claude-opus-5-5", past_ttl).expect("仍有生效标记");
        assert!(left > Duration::from_secs(4 * 86_400), "剩余应按重置时刻算,实际 {left:?}");
        assert!(!s.is_model_unavailable_at("a", "claude-opus-5-5", after(5 * 86_400 + 120)), "过了重置时刻恢复");
    }

    #[test]
    fn pool_quota_mark_covers_whole_pool_but_not_other_models() {
        // opus 撞了额度 → 同池的 sonnet / gpt-oss 一起停;Gemini 与别的号不受影响。
        let s = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(3600));
        for m in ["claude-opus-5-5", "claude-sonnet-5-5-medium", "gpt-oss-120b", "models/Claude-Sonnet-5-5", " claude-opus-5-5-high "] {
            assert!(s.is_model_unavailable("a", m), "{m} 与 opus 同池,应一起停");
            assert!(s.model_mark_remaining_secs("a", m).is_some(), "{m}");
        }
        for m in ["gemini-4-carbon", "gemini-4-carbon-high", "claudex", "gpt-6-sol", "claude", ""] {
            assert!(!s.is_model_unavailable("a", m), "{m:?} 不在这个额度池里");
            assert_eq!(s.model_mark_remaining_secs("a", m), None, "{m:?}");
        }
        assert!(!s.is_model_unavailable("b", "claude-opus-5-5"), "别的号不受影响");
        // 快照里是两条前缀标记,而不是每个模型名一条。
        let keys: Vec<String> = s.status_snapshot()[0].model_unavailable.iter().map(|m| m.model.clone()).collect();
        assert_eq!(keys, vec!["claude-*".to_string(), "gpt-oss-*".to_string()]);
    }

    #[test]
    fn pool_quota_mark_always_covers_the_requested_model() {
        // 请求用的是不在池前缀里的别名:另记一条完整模型名,否则会在同一个号上反复撞。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "opus-latest", &pool_quota_err(3600));
        assert!(s.is_model_unavailable("a", "opus-latest"));
        assert!(s.is_model_unavailable("a", "claude-sonnet-5-5"));
        assert!(!s.is_model_unavailable("a", "opus-latest-2"), "完整模型名标记不按前缀匹配");
        // 别名那条也跟着重置时刻到期,而不是固定存活期。
        assert!(!s.is_model_unavailable_at("a", "opus-latest", after(3600 + QUOTA_WINDOW_MARGIN.as_secs() + 5)));
    }

    #[test]
    fn note_model_unavailable_without_reset_or_scope_equals_plain_mark() {
        // 普通的「该号没有这个模型」:只停这一个模型名,按固定存活期到期。
        let ttl = MODEL_UNAVAILABLE_TTL.as_secs();
        let s = sched(vec![acct("a", 2, None)]);
        let plain = gw_core::error::UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "INVALID_MODEL_ID");
        s.note_model_unavailable("a", "claude-opus-5-5", &plain);
        assert!(s.is_model_unavailable("a", "claude-opus-5-5"));
        assert!(!s.is_model_unavailable("a", "claude-sonnet-5-5"), "没带范围就只停请求的模型");
        let m = &s.status_snapshot()[0].model_unavailable[0];
        assert!(!m.quota && !m.prefix && m.model == "claude-opus-5-5", "{m:?}");
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(ttl - 10)), "固定存活期内仍标记");
        assert!(!s.is_model_unavailable_at("a", "claude-opus-5-5", after(ttl + 10)), "过了固定存活期失效");

        // 重置时刻远得不像窗口额度(>8 天):不信它,退回固定存活期。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(30 * 86_400));
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(ttl - 10)));
        assert!(!s.is_model_unavailable_at("a", "claude-opus-5-5", after(ttl + 10)), "离谱的重置时刻按固定存活期处理");
        assert!(!s.status_snapshot()[0].model_unavailable[0].quota);
    }

    #[test]
    fn catalog_miss_mark_is_short_and_never_shortens_a_formal_mark() {
        use gw_core::error::UpstreamError;
        let ttl = MODEL_UNAVAILABLE_TTL.as_secs();
        let miss = || {
            UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "unknown model: x (not in account catalog)")
                .with_unavailable_ttl(Duration::from_secs(600))
        };
        let plain = || UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "INVALID_MODEL_ID");

        // 目录暂缺:只停 10 分钟,面板标成 transient、不算额度标记。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "gemini-4-neon-high", &miss());
        assert!(s.is_model_unavailable_at("a", "gemini-4-neon-high", after(590)));
        assert!(!s.is_model_unavailable_at("a", "gemini-4-neon-high", after(610)), "10 分钟后重探");
        let m = &s.status_snapshot()[0].model_unavailable[0];
        assert!(m.transient && !m.quota && m.remaining_secs <= 600, "{m:?}");

        // 已有 6 小时正式标记时,目录暂缺不能把它缩短。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "gemini-4-neon-high", &plain());
        s.note_model_unavailable("a", "gemini-4-neon-high", &miss());
        assert!(s.is_model_unavailable_at("a", "gemini-4-neon-high", after(ttl - 10)), "正式标记不被短标记顶掉");
        assert!(!s.status_snapshot()[0].model_unavailable[0].transient);

        // 没到期的短标记不被新的短标记续期(否则持续撞上会一直停着,永远不重探)。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "gemini-4-neon-high", &miss());
        {
            let mut marks = s.model_unavailable.lock();
            for mark in marks.values_mut() {
                mark.at -= Duration::from_secs(300);
                mark.until = mark.until.map(|u| u - Duration::from_secs(300));
            }
        }
        s.note_model_unavailable("a", "gemini-4-neon-high", &miss());
        assert!(!s.is_model_unavailable_at("a", "gemini-4-neon-high", after(310)), "第二次短标记不续期");

        // 先有短标记、再来正式结论:以正式标记为准。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "gemini-4-neon-high", &miss());
        s.note_model_unavailable("a", "gemini-4-neon-high", &plain());
        assert!(s.is_model_unavailable_at("a", "gemini-4-neon-high", after(ttl - 10)), "正式标记顶掉短标记");
        assert!(!s.status_snapshot()[0].model_unavailable[0].transient);
    }

    #[test]
    fn note_model_unavailable_ignores_other_error_kinds() {
        // 各失败出口无条件调用:不是 ModelNotAvailable 的报错(哪怕带着范围)不得留下任何标记。
        let s = sched(vec![acct("a", 2, None)]);
        let quota = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "x")
            .with_quota_resets_at(unix_now() + 3600)
            .with_unavailable_scope(["claude-"]);
        s.note_model_unavailable("a", "claude-opus-5-5", &quota);
        s.note_model_unavailable("a", "claude-opus-5-5", &gw_core::error::UpstreamError::new(UpstreamErrorKind::ServerError, "x"));
        assert!(!s.is_model_unavailable("a", "claude-opus-5-5"));
        assert!(s.status_snapshot()[0].model_unavailable.is_empty());
    }

    #[test]
    fn literal_star_model_name_neither_acts_as_prefix_nor_collides_with_pool_mark() {
        // 客户端传来的模型名恰好是 `claude-*`:只能精确匹配,不能借此把一整组模型标掉。
        let s = sched(vec![acct("a", 2, None)]);
        s.mark_model_unavailable("a", "claude-*");
        assert!(s.is_model_unavailable("a", "claude-*"));
        assert!(!s.is_model_unavailable("a", "claude-opus-5-5"));

        // 与真正的额度池前缀标记同时存在,两个顺序都不能互相覆盖。
        for pool_first in [true, false] {
            let s = sched(vec![acct("a", 2, None)]);
            if pool_first {
                s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(5 * 86_400));
                s.mark_model_unavailable("a", "claude-*");
            } else {
                s.mark_model_unavailable("a", "claude-*");
                s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(5 * 86_400));
            }
            let past_ttl = after(MODEL_UNAVAILABLE_TTL.as_secs() + 60);
            assert!(
                s.is_model_unavailable_at("a", "claude-sonnet-5-5", past_ttl),
                "额度池标记不能被字面模型名的标记冲掉(pool_first={pool_first})"
            );
            assert!(
                !s.is_model_unavailable_at("a", "claude-*", after(5 * 86_400 + 120)),
                "两条标记各自到期后都应失效(pool_first={pool_first})"
            );
            let snap = s.status_snapshot();
            let marks = &snap[0].model_unavailable;
            assert_eq!(marks.iter().filter(|m| m.model == "claude-*" && m.prefix).count(), 1, "{marks:?}");
            assert_eq!(marks.iter().filter(|m| m.model == "claude-*" && !m.prefix).count(), 1, "{marks:?}");
        }
    }

    #[test]
    fn later_reset_is_not_shortened_by_an_earlier_one() {
        // 同一个池的两个窗口(5 小时 / 周)的报错乱序到达:保留到期更晚的那条。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(5 * 86_400));
        s.note_model_unavailable("a", "claude-sonnet-5-5", &pool_quota_err(3600));
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(2 * 86_400)), "短窗口的报错不能把周窗口的标记缩短");
        let left = s.model_mark_remaining_at("a", "claude-opus-5-5", Instant::now()).expect("仍有生效标记");
        assert!(left > Duration::from_secs(5 * 86_400 - 60), "留下的应是周窗口那条,实际剩余 {left:?}");
        // 反过来:更晚的重置时刻要能把更早的顶掉。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(3600));
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(5 * 86_400));
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(2 * 86_400)));
        // 旧标记已经到期:新标记无条件生效(用带范围的普通标记顶替不了的只是「还活着且更晚」的)。
        let s = sched(vec![acct("a", 2, None)]);
        s.model_unavailable.lock().insert(
            ("a".to_string(), MarkKey::Prefix("claude-".to_string())),
            ModelMark { at: Instant::now(), until: Some(Instant::now()), transient: false },
        );
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(3600));
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(1800)));
    }

    #[test]
    fn explicit_reset_and_fixed_ttl_marks_merge_by_information_not_by_deadline() {
        let ttl = MODEL_UNAVAILABLE_TTL.as_secs();
        let margin = QUOTA_WINDOW_MARGIN.as_secs();
        // 同一个额度池的报错,但上游这次没带重置时刻(只能按固定存活期)。
        let no_reset = || {
            gw_core::error::UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "Claude/GPT 额度池用完")
                .with_unavailable_scope(["claude-", "gpt-oss-"])
        };

        // 先没时刻(固定 6h),后来上游说 2h 后重置:用明确时刻,不能因为旧标记「到期更晚」就继续停满 6h。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &no_reset());
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(7200));
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(7200 - 60)));
        assert!(!s.is_model_unavailable_at("a", "claude-opus-5-5", after(7200 + margin + 5)), "应按明确的重置时刻恢复");
        assert!(s.status_snapshot()[0].model_unavailable.iter().all(|m| m.quota), "快照要显示为额度标记");

        // 已有明确时刻(5 天后),后到一条没带时刻的:不能被改成固定 6h(会提前放回去撞)。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(5 * 86_400));
        s.note_model_unavailable("a", "claude-opus-5-5", &no_reset());
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(ttl + 3600)), "明确的重置时刻不能被固定存活期顶掉");

        // 已有明确时刻(2h 后),后到一条没带时刻的:也不能被拉长成固定 6h。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(7200));
        s.note_model_unavailable("a", "claude-opus-5-5", &no_reset());
        assert!(!s.is_model_unavailable_at("a", "claude-opus-5-5", after(7200 + margin + 5)), "明确的 2h 不能被拉长成 6h");

        // 都没带时刻:后一条照旧生效(与改动前「重新打标即刷新」一致)。
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &no_reset());
        s.note_model_unavailable("a", "claude-opus-5-5", &no_reset());
        assert!(s.is_model_unavailable_at("a", "claude-opus-5-5", after(ttl - 10)));
        assert!(!s.is_model_unavailable_at("a", "claude-opus-5-5", after(ttl + 10)));
    }

    #[test]
    fn exact_key_marks_follow_the_same_merge_rule() {
        // 完整模型名的键与前缀键共用同一套合并规则,这里直接走 Exact 键把四种组合过一遍。
        let ttl = MODEL_UNAVAILABLE_TTL.as_secs();
        let margin = QUOTA_WINDOW_MARGIN.as_secs();
        let left = |s: &AccountScheduler| s.model_mark_remaining_at("a", "m", Instant::now()).map(|d| d.as_secs());
        let s = sched(vec![acct("a", 2, None)]);
        // 旧的固定标记已经活了 100s → 再打一次固定标记:刷新回满值(None / None 用新的)。
        s.model_unavailable.lock().insert(
            ("a".to_string(), MarkKey::Exact("m".to_string())),
            ModelMark::plain(Instant::now() - Duration::from_secs(100)),
        );
        assert!(left(&s).is_some_and(|x| x <= ttl - 100));
        s.mark_model_unavailable("a", "m");
        assert!(left(&s).is_some_and(|x| x > ttl - 5), "固定标记重新打标应刷新,实际 {:?}", left(&s));
        // 带明确重置时刻(无范围)的报错:顶掉固定标记(None / Some 用新的)。
        let with_reset = |secs: i64| {
            gw_core::error::UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, "x")
                .with_quota_resets_at(unix_now() + secs)
        };
        s.note_model_unavailable("a", "m", &with_reset(7200));
        assert!(left(&s).is_some_and(|x| (7200 + margin - 5..=7200 + margin).contains(&x)), "{:?}", left(&s));
        // 之后的固定标记不能顶掉明确时刻(Some / None 留旧的)。
        s.mark_model_unavailable("a", "m");
        assert!(left(&s).is_some_and(|x| x <= 7200 + margin), "{:?}", left(&s));
        // 更早的明确时刻也顶不掉更晚的;更晚的可以(Some / Some 留较晚的)。
        s.note_model_unavailable("a", "m", &with_reset(600));
        assert!(left(&s).is_some_and(|x| x > 7000), "{:?}", left(&s));
        s.note_model_unavailable("a", "m", &with_reset(4 * 86_400));
        assert!(left(&s).is_some_and(|x| x > 4 * 86_400 - 5), "{:?}", left(&s));
        // 旧标记已到期:新标记无条件生效,哪怕它没带时刻。
        s.model_unavailable.lock().insert(
            ("a".to_string(), MarkKey::Exact("m".to_string())),
            ModelMark { at: Instant::now(), until: Some(Instant::now()), transient: false },
        );
        assert_eq!(left(&s), None);
        s.mark_model_unavailable("a", "m");
        assert!(left(&s).is_some_and(|x| x > ttl - 5));
    }

    #[test]
    fn reset_account_clears_pool_quota_marks() {
        let s = sched(vec![acct("a", 2, None)]);
        s.note_model_unavailable("a", "claude-opus-5-5", &pool_quota_err(3600));
        assert!(s.reset_account("a"));
        assert!(!s.is_model_unavailable("a", "claude-sonnet-5-5"), "救号要连额度池标记一起清");
    }

    #[test]
    fn reset_account_clears_model_unavailable_marks() {
        // 救号 = 立刻可用:模型不可用标记也要清,否则 reset 后号仍被逐模型挡在选号池外。
        let s = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        s.mark_model_unavailable("a", "claude-sonnet-5");
        s.mark_model_unavailable("b", "claude-sonnet-5");
        assert!(s.reset_account("a"));
        assert!(!s.is_model_unavailable("a", "claude-sonnet-5"));
        assert!(s.is_model_unavailable("b", "claude-sonnet-5"), "只清被 reset 的号");
        assert!(s.status_snapshot()[0].model_unavailable.is_empty());
    }


    #[test]
    fn endpoint_change_on_sync_clears_model_unavailable_marks() {
        let with_endpoint = |id: &str, ep: Option<&str>| {
            let mut a = (*acct(id, 2, None)).clone();
            if let Some(ep) = ep {
                a.extra.insert("kiro_endpoint".into(), serde_json::json!(ep));
            }
            Arc::new(a)
        };
        let s = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        s.mark_model_unavailable("a", "claude-opus-5-5");
        s.mark_model_unavailable("b", "claude-opus-5-5");

        // 只改了 a 的端点:a 的标记清掉,b 的保留。
        s.sync_accounts(vec![with_endpoint("a", Some("q")), acct("b", 2, None)]);
        assert!(!s.is_model_unavailable("a", "claude-opus-5-5"), "换端点后旧结论作废");
        assert!(s.is_model_unavailable("b", "claude-opus-5-5"), "没换端点的号不动");

        // 端点没变的周期 sync 不得洗掉新打的标记。
        s.mark_model_unavailable("a", "claude-opus-5-5");
        s.sync_accounts(vec![with_endpoint("a", Some("Q ")), acct("b", 2, None)]);
        assert!(s.is_model_unavailable("a", "claude-opus-5-5"), "大小写/空白不同不算换端点");

        // null 与缺失同义:写 null 回默认 = 从 q 换回默认,算一次变化。
        let mut back = (*acct("a", 2, None)).clone();
        back.extra.insert("kiro_endpoint".into(), serde_json::Value::Null);
        s.sync_accounts(vec![Arc::new(back), acct("b", 2, None)]);
        assert!(!s.is_model_unavailable("a", "claude-opus-5-5"));
    }

    #[tokio::test]
    async fn acquire_where_skips_model_unavailable_account() {
        // 标记 a 对 sonnet-5 不可用后,带该过滤谓词选号只落到 b(路由到有该模型的号),
        // 且 a 未被禁用——它仍可服务其它模型。
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        s.mark_model_unavailable("a", "claude-sonnet-5");
        let supports = |acc: &Account| !s.is_model_unavailable(&acc.account_id, "claude-sonnet-5");
        for i in 0..6 {
            let key = format!("s{i}");
            let lease = s.acquire_where(Some(&key), supports).await.unwrap();
            assert_eq!(lease.account_id(), "b", "sonnet-5 应绕开被标记的 a、落到 b");
        }
        // a 无过滤时仍可被选(未禁用):新会话可落到 a。
        assert!(!s.is_model_unavailable("a", "claude-opus-4-8"));
    }

    #[tokio::test]
    async fn empty_group_errors() {
        let s = sched(vec![]);
        assert_eq!(s.acquire(Some("k")).await.err(), Some(AcquireError::Empty));
    }

    #[tokio::test]
    async fn same_session_sticks_to_same_account() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None), acct("c", 4, None)]);
        let first = s.acquire(Some("sess1")).await.unwrap().account_id().to_string();
        for _ in 0..6 {
            let again = s.acquire(Some("sess1")).await.unwrap();
            assert_eq!(again.account_id(), first, "同会话必须钉同账号(v52)");
        }
    }

    #[tokio::test]
    async fn new_sessions_spread_via_lru() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let s1 = s.acquire(Some("s1")).await.unwrap().account_id().to_string();
        let s2 = s.acquire(Some("s2")).await.unwrap().account_id().to_string();
        assert_ne!(s1, s2, "两个新会话应分散到不同账号(LRU)");
    }

    #[tokio::test]
    async fn higher_priority_preferred_for_new_session() {
        let s = sched(vec![acct("low", 4, Some(200)), acct("high", 4, Some(1))]);
        let chosen = s.acquire(Some("s")).await.unwrap();
        assert_eq!(chosen.account_id(), "high", "新会话应选最高优先级层");
    }

    /// primary **仅因并发满**时:走溢出伙伴,**primary 不动**,槽位一空立刻回归。
    ///
    /// 这条替换了旧的「primary 不可用 → 立即转正、永不迁回」。旧语义下,一次并发冲突
    /// 就把整条会话永久搬到别的号上,而客户端会话天然会并发(subagent/并行工具调用),
    /// 于是会话被切成碎片撒满全池 —— 正是上游用来识别账号池的特征。
    #[tokio::test]
    async fn busy_primary_uses_overflow_partner_and_returns() {
        let s = sched(vec![acct("a", 1, Some(1)), acct("b", 4, Some(1))]);
        let lease_a = s.acquire(Some("s")).await.unwrap();
        assert_eq!(lease_a.account_id(), "a");

        let on_b = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert_eq!(on_b, "b", "primary 并发满 → 溢出到伙伴");

        drop(lease_a); // a 让出槽位
        let back = s.acquire(Some("s")).await.unwrap();
        assert_eq!(back.account_id(), "a", "primary 空出后会话必须回到它,而不是留在伙伴上");
    }

    /// 溢出伙伴是**固定**的:同一会话反复溢出应始终落在同一个副号,
    /// 否则「一个会话触达几个号」会随冲突次数增长,等于没有伙伴。
    #[tokio::test]
    async fn overflow_partner_is_stable_across_bursts() {
        // b 给 3 个 permit:前 3 次溢出都落 b,期间伙伴始终没忙过。
        let s = sched(vec![acct("a", 1, Some(1)), acct("b", 3, Some(1)), acct("c", 4, Some(1))]);
        let _hold = s.acquire(Some("s")).await.unwrap(); // 占满 a(mc=1)
        let mut seen = std::collections::HashSet::new();
        let mut leases = Vec::new();
        for _ in 0..3 {
            let l = s.acquire(Some("s")).await.unwrap();
            seen.insert(l.account_id().to_string());
            leases.push(l);
        }
        assert_eq!(seen.len(), 1, "多次溢出应固定落在同一个伙伴号上,实际落在 {seen:?}");
        assert_eq!(s.affinity.lock().get("s").unwrap().overflow.as_deref(), Some("b"));
        // 第 4 次:b 也满了 → 临时用 c,但伙伴位仍须是 b(这条由
        // `busy_partner_is_not_replaced_by_the_temporary_third_account` 深测)。
        let l4 = s.acquire(Some("s")).await.unwrap();
        assert_eq!(l4.account_id(), "c", "伙伴也满 → 临时第三号");
        assert_eq!(s.affinity.lock().get("s").unwrap().overflow.as_deref(), Some("b"));
    }

    /// 上游过载放弃会话亲和(2026-11-24 codex):只解除「这个会话 ↔ 过载的这个号」的绑定,
    /// 客户端重试时重新选号;别的会话、同会话绑在别的号上的亲和都不动。
    #[tokio::test]
    async fn release_affinity_unbinds_only_the_overloaded_account() {
        let s = sched(vec![acct("a", 1, Some(1)), acct("b", 3, Some(1)), acct("c", 4, Some(1))]);
        let first = s.acquire(Some("s")).await.unwrap();
        let primary = first.account_id().to_string();
        let _other = s.acquire(Some("t")).await.unwrap();
        drop(first);
        // 别的号:不动
        let not_primary = ["a", "b", "c"].into_iter().find(|id| *id != primary).unwrap();
        assert!(!s.release_affinity("s", not_primary), "不是该会话绑定的号,不该解绑");
        assert_eq!(s.affinity.lock().get("s").unwrap().primary, primary);
        // 过载的正是 primary:整条亲和作废,其它会话不受影响
        assert!(s.release_affinity("s", &primary));
        assert!(s.affinity.lock().get("s").is_none());
        assert!(s.affinity.lock().get("t").is_some(), "别的会话的亲和不能被连坐");
        // 溢出伙伴过载:只清伙伴位,主号保留
        let _hold = s.acquire(Some("u")).await.unwrap();
        let ent = s.affinity.lock().get("u").cloned().unwrap();
        s.affinity.lock().get_mut("u").unwrap().overflow = Some("z".into());
        assert!(s.release_affinity("u", "z"));
        let after = s.affinity.lock().get("u").cloned().unwrap();
        assert_eq!(after.primary, ent.primary);
        assert!(after.overflow.is_none());
        // 没有亲和的会话:无事发生
        assert!(!s.release_affinity("nobody", "a"));
    }

    // ── codex 过载避让(overload steering)──

    /// 开了避让的调度器(窗口取默认 300s；关闭默认 500ms 起步间隔以免干扰纯过载避让测试)。
    fn steering_sched(accounts: Vec<Arc<Account>>) -> AccountScheduler {
        AccountScheduler::new(
            accounts,
            &SchedulerConfig {
                codex_start_spacing_ms: 0,
                ..SchedulerConfig::default()
            },
        )
        .with_overload_steering()
    }

    /// 无会话挑号 N 次,统计各号被选中的次数(每次立刻放回许可)。
    async fn pick_counts(s: &AccountScheduler, n: usize) -> HashMap<String, usize> {
        let mut c = HashMap::new();
        for _ in 0..n {
            let l = s.acquire(None).await.unwrap();
            *c.entry(l.account_id().to_string()).or_default() += 1;
        }
        c
    }

    #[tokio::test]
    async fn overload_steering_prefers_accounts_without_recent_overloads() {
        let s = steering_sched(vec![acct("a", 2, Some(1)), acct("b", 2, Some(1)), acct("c", 2, Some(1))]);
        s.report_overload("a");
        s.report_overload("b");
        let c = pick_counts(&s, 6).await;
        assert_eq!(c.get("c"), Some(&6), "有干净号时新会话只挑干净号: {c:?}");
        // 新会话(带会话键)同样只落干净号
        let l = s.acquire(Some("new-session")).await.unwrap();
        assert_eq!(l.account_id(), "c");
    }

    /// 审查 S2 回归:过载避让作用于整个候选池(同 main),不限于最高优先层 ——
    /// 高优先层的号还在过载窗口里时,新会话落到低一层的干净号上。
    #[tokio::test]
    async fn overload_steering_spans_the_whole_pool_not_just_top_tier() {
        let s = steering_sched(vec![acct("hot-top", 2, Some(0)), acct("clean-low", 2, Some(100))]);
        s.report_overload("hot-top");
        let c = pick_counts(&s, 4).await;
        assert_eq!(c.get("clean-low"), Some(&4), "过载中的顶层号不接新会话: {c:?}");
        let l = s.acquire(Some("new-session")).await.unwrap();
        assert_eq!(l.account_id(), "clean-low");
    }

    #[tokio::test]
    async fn overload_steering_all_hot_picks_fewest_overloads() {
        let s = steering_sched(vec![acct("a", 2, Some(1)), acct("b", 2, Some(1)), acct("c", 2, Some(1))]);
        for _ in 0..3 {
            s.report_overload("a");
        }
        s.report_overload("b");
        s.report_overload("c");
        s.report_overload("c");
        let c = pick_counts(&s, 4).await;
        assert_eq!(c.get("b"), Some(&4), "全热时挑过载次数最少的: {c:?}");
    }

    #[tokio::test]
    async fn overload_steering_falls_back_when_clean_account_is_busy() {
        // c 干净但并发 1:占满后必须回落到热号,不能让请求挂住。
        let s = steering_sched(vec![acct("a", 2, Some(1)), acct("c", 1, Some(1))]);
        s.report_overload("a");
        let first = s.acquire(None).await.unwrap();
        assert_eq!(first.account_id(), "c");
        let second = s.acquire(None).await.unwrap();
        assert_eq!(second.account_id(), "a", "干净号满了要回落到热号");
    }

    #[tokio::test]
    async fn overload_steering_keeps_existing_affinity() {
        // 会话已钉在 a 上、a 可用:即使 a 后来报过过载(别的会话),本会话照常粘着。
        let s = steering_sched(vec![acct("a", 2, Some(1)), acct("b", 2, Some(1))]);
        s.affinity.lock().insert(
            "s".into(),
            AffinityEntry { primary: "a".into(), overflow: None, last_access: Instant::now(), last_upgrade: None },
        );
        s.report_overload("a");
        let l = s.acquire(Some("s")).await.unwrap();
        assert_eq!(l.account_id(), "a", "已钉住且可用的会话不迁走(缓存还热)");
    }

    #[tokio::test]
    async fn overload_steering_off_by_default_and_when_window_zero() {
        // 没开避让(非 codex worker):报过载不记、选号不变、快照恒 0。
        let plain = sched(vec![acct("a", 2, Some(1)), acct("b", 2, Some(1))]);
        plain.report_overload("a");
        assert!(plain.entries.lock().get("a").unwrap().overloads.is_empty());
        assert!(plain.status_snapshot().iter().all(|x| x.recent_overloads == 0));
        let c = pick_counts(&plain, 4).await;
        assert_eq!((c.get("a"), c.get("b")), (Some(&2), Some(&2)), "LRU 轮流: {c:?}");

        // 开了但热设置为 0:同样关闭。
        let s = steering_sched(vec![acct("a", 2, Some(1)), acct("b", 2, Some(1))]);
        s.update_tuning(&SchedulerConfig { codex_overload_steer_secs: 0, ..SchedulerConfig::default() });
        s.report_overload("a");
        assert!(s.overload_window().is_none());
        let c = pick_counts(&s, 4).await;
        assert_eq!((c.get("a"), c.get("b")), (Some(&2), Some(&2)), "窗口 0 = 关: {c:?}");
    }

    #[tokio::test]
    async fn overload_steering_window_expires_and_reset_clears() {
        let s = steering_sched(vec![acct("a", 2, Some(1)), acct("b", 2, Some(1))]);
        // 人为放一条窗口外的旧记录:不算数
        s.entries
            .lock()
            .get_mut("a")
            .unwrap()
            .overloads
            .push_back(Instant::now() - Duration::from_secs(301));
        let snap = s.status_snapshot();
        assert_eq!(snap.iter().find(|x| x.account_id == "a").unwrap().recent_overloads, 0);
        let c = pick_counts(&s, 4).await;
        assert_eq!((c.get("a"), c.get("b")), (Some(&2), Some(&2)), "过期记录不影响: {c:?}");

        s.report_overload("a");
        s.report_overload("a");
        let snap = s.status_snapshot();
        assert_eq!(snap.iter().find(|x| x.account_id == "a").unwrap().recent_overloads, 2);
        assert!(s.reset_account("a"));
        assert!(s.entries.lock().get("a").unwrap().overloads.is_empty(), "admin reset 一并清空");
    }

    #[tokio::test]
    async fn overload_record_is_capped() {
        let s = steering_sched(vec![acct("a", 1, Some(1))]);
        for _ in 0..(OVERLOADS_CAP + 10) {
            s.report_overload("a");
        }
        assert_eq!(s.entries.lock().get("a").unwrap().overloads.len(), OVERLOADS_CAP);
        s.report_overload("unknown"); // 不存在的号:无事发生
    }

    // ── 溢出观测(affinity_spill_total)──
    //
    // primary + 固定伙伴 = 2 个号。双双并发满时本轮临时用第三个号 —— 只计数,不拦截。
    // 第四轮评审砍掉了 `session_account_cap` / `_enforce`:cap 检查只长在这一个分支上,
    // 而真实失效路径(primary 死了改钉、伙伴死了换人)全部绕过它,`AffinityEntry` 也不记
    // 历史触达集合 —— 那个「上限」拦不住它声称要拦的东西,却引入了三条 high。
    // 实测触发面 0/224 会话,于是只留最便宜的先行指标。

    /// **本轮最重要的契约**(评审两人独立指出旧测试没锁住它:把写回改回无条件,
    /// 535 条测试照样全绿):伙伴**仅仅是忙**时临时用第三个号,伙伴位**不得**被覆盖 ——
    /// 它腾出槽位后会话必须回到原伙伴,而不是跟着临时号漂走。
    #[tokio::test]
    async fn busy_partner_is_not_replaced_by_the_temporary_third_account() {
        // a=primary、b=伙伴、c=临时第三号。三个都 mc=1,便于逐个占满。
        let s = sched(vec![acct("a", 1, Some(1)), acct("b", 1, Some(1)), acct("c", 1, Some(1))]);
        let hold_a = s.acquire(Some("s")).await.unwrap();
        assert_eq!(hold_a.account_id(), "a", "primary");
        let hold_b = s.acquire(Some("s")).await.unwrap();
        assert_eq!(hold_b.account_id(), "b", "首次溢出 → 固定伙伴");
        assert_eq!(s.affinity.lock().get("s").unwrap().overflow.as_deref(), Some("b"));
        assert_eq!(s.queue_stats().affinity_spill_total, 0, "两个号之内不算 spill");

        // a、b 双双占满 → 临时用 c。
        let hold_c = s.acquire(Some("s")).await.unwrap();
        assert_eq!(hold_c.account_id(), "c", "双双并发满 → 临时第三号");
        assert_eq!(
            s.queue_stats().affinity_spill_total, 1,
            "临时用第三号必须**恰好**计一次(评审第五轮 [低]:>=1 挡不住重复计数)"
        );
        assert_eq!(
            s.affinity.lock().get("s").unwrap().overflow.as_deref(),
            Some("b"),
            "伙伴位不得被临时号 c 覆盖 —— 覆盖了就是伙伴沿全池漂移"
        );

        // b 腾出槽位:会话必须回到 b,而不是留在 c 上。
        drop(hold_b);
        drop(hold_c);
        assert_eq!(
            s.acquire(Some("s")).await.unwrap().account_id(),
            "b",
            "伙伴一空出就该回去(a 仍被占满)"
        );
    }

    /// 对照组:伙伴**真失效**(不是忙)时才换人并记住 —— 否则伙伴会被一个死号占死。
    #[tokio::test]
    async fn dead_partner_is_replaced_and_remembered() {
        let s = sched(vec![acct("a", 1, Some(1)), acct("b", 4, Some(1)), acct("c", 4, Some(1))]);
        let _hold_a = s.acquire(Some("s")).await.unwrap();
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "b", "伙伴 = b");

        s.report_failure("b", UpstreamErrorKind::QuotaExhausted);
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "c", "伙伴真失效 → 换 c");
        assert_eq!(
            s.affinity.lock().get("s").unwrap().overflow.as_deref(),
            Some("c"),
            "真失效换人必须记住,否则每轮都要重挑"
        );
        // ⚠️ 这里 spill=0,但会话**实际已经触达 a、b、c 三个身份**(评审第五轮 [高])。
        // 这不是 bug,是这个计数器的**已知盲区**:它只数「两个当前槽位双双并发满」,
        // 不数「伙伴真失效被换人」。锁死这条断言是为了让盲区显式、可被后人看见 ——
        // 谁要拿它当「触达账号数」用,会先撞上这行注释。真实触达数只能从 request_logs
        // 重算(见 `QueueStats::affinity_spill_total` 的口径说明)。
        assert_eq!(
            s.queue_stats().affinity_spill_total, 0,
            "换伙伴走的不是 spill 分支 —— 这是计数器的盲区,不是「只触达了 2 个号」"
        );
    }

    /// 向上迁移的目标恰好是现任伙伴时,**必须把旧 primary 换到伙伴位**(对抗评审第四轮 [高],
    /// 三个评审员各自独立复现)。否则 primary 与 overflow 指向同一个号,
    /// 此后它一忙就被同时当成「主号忙」和「伙伴忙」—— 伙伴槽位被自己占死,
    /// 每次溢出都要临时另挑,「固定伙伴」绕道退化成漂移,spill 也被虚增。
    ///
    /// ⚠️ 构造这个状态比看上去难,踩过两次同一个坑:`entry_ok_ignoring_busy` **不看
    /// permit**,所以「把高层号占满」并不能让新会话钉到低层 —— 首次选号照样挑最高层。
    /// 要让 primary 真的落在低层,创建会话时高层号必须**真失效**;而要让高层号成为
    /// *伙伴*,它又必须是合格的、只是 permit 被占光(`best_available_higher` 看 permit,
    /// 于是迁移被挡住;`tiered_lru` 不看 permit,于是它被选成伙伴)。
    #[tokio::test]
    async fn up_migration_onto_the_partner_swaps_instead_of_self_pairing() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,
            rate_limit_cooldown_secs: 1,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![acct("hi", 1, Some(1)), acct("lo", 1, Some(50)), acct("lo2", 4, Some(100))],
            &cfg,
        );

        // 1) hi 真失效 → 新会话只能钉在低层的 lo。
        s.report_failure("hi", UpstreamErrorKind::RateLimited);
        let hold_lo = s.acquire(Some("s")).await.unwrap();
        assert_eq!(hold_lo.account_id(), "lo", "hi 失效 → primary 落在低层");

        // 2) hi 冷却自愈,但立刻被**别的会话**占满 permit:
        //    迁移看 permit → 被挡住;选伙伴不看 permit → hi 被选成伙伴。
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        let occ = s.acquire(Some("occ")).await.unwrap();
        assert_eq!(occ.account_id(), "hi");

        let temp = s.acquire(Some("s")).await.unwrap();
        assert_eq!(temp.account_id(), "lo2", "主号与伙伴都满 → 临时第三号");
        {
            let m = s.affinity.lock();
            let ent = m.get("s").unwrap();
            assert_eq!(ent.primary, "lo", "前提:primary 仍在低层");
            assert_eq!(ent.overflow.as_deref(), Some("hi"), "前提:伙伴恰好是未来的迁移目标");
        }

        // 3) 全部释放 → 上迁到 hi。伙伴位必须被清掉,不能自己当自己的伙伴。
        drop(occ);
        drop(temp);
        drop(hold_lo);
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "hi", "上迁到 hi");
        let ent = s.affinity.lock().get("s").cloned().unwrap();
        assert_eq!(ent.primary, "hi");
        assert_eq!(
            ent.overflow.as_deref(),
            Some("lo"),
            "伙伴等于新 primary 时**对调**:旧 primary 顶上,而不是把槽位清空"
        );

        // 4) 对调的意义(评审第五轮 [中]):hi 再满时会话必须回到已经用过的 lo,
        //    而不是按分层 LRU 另挑一个陌生号 —— 清空的话这里就会多触达一个身份。
        let hold_hi = s.acquire(Some("s")).await.unwrap();
        assert_eq!(hold_hi.account_id(), "hi");
        assert_eq!(
            s.acquire(Some("s")).await.unwrap().account_id(),
            "lo",
            "溢出应回到旧 primary(伙伴位),不得挑第三个号"
        );
    }

    /// 账号被移除时必须把指向它的**伙伴**位清掉(对抗评审第三轮 [低])。
    /// 不清的话,同 ID 账号重新加入会复活一段早已失效的伙伴关系。
    /// 注:primary 指向被删号时整条亲和项都删,这条测的是「primary 还在」的分支。
    #[tokio::test]
    async fn sync_accounts_clears_overflow_pointing_at_removed_account() {
        let a = acct("a", 1, Some(1));
        let b = acct("b", 4, Some(1));
        let c = acct("c", 4, Some(1));
        let s = sched(vec![a.clone(), b.clone(), c.clone()]);
        let hold = s.acquire(Some("s")).await.unwrap();
        assert_eq!(hold.account_id(), "a");
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "b", "伙伴 = b");
        assert_eq!(s.affinity.lock().get("s").unwrap().overflow.as_deref(), Some("b"));

        // 删掉伙伴 b,primary a 仍在 → 亲和项保留,但 overflow 必须置 None。
        s.sync_accounts(vec![a.clone(), c.clone()]);
        let ent = s.affinity.lock().get("s").cloned().expect("primary 还在,亲和项不该被连坐删除");
        assert_eq!(ent.primary, "a");
        assert_eq!(ent.overflow, None, "指向已删账号的伙伴位必须清空");

        // b 以同 ID 回来后,伙伴位仍必须是空的(旧关系不得复活)。
        // ⚠️ 别用「下次溢出选到谁」来断言这件事:旧关系复活也会选到 b,零区分度。
        s.sync_accounts(vec![a, b, c]);
        assert_eq!(
            s.affinity.lock().get("s").unwrap().overflow,
            None,
            "同 ID 账号回来不该复活旧伙伴关系"
        );
    }

    /// 对照组:primary **真失效**(被禁用)时仍然改钉转正,并作废旧伙伴 ——
    /// 粘性只针对「瞬时忙」,不能把会话钉死在一个回不来的号上。
    ///
    /// ⚠️ 必须**先造出伙伴**再打死 primary(评审第五轮 [中]:原版从没制造过 overflow,
    /// 于是把 `ent.overflow = None` 那行删掉测试照样绿)。若清理回归,新 primary 会
    /// 同时出现在 overflow 位上 —— 正是第四轮刚修掉的「自己当自己的伙伴」。
    #[tokio::test]
    async fn dead_primary_still_repins_and_drops_its_partner() {
        let s = sched(vec![acct("a", 1, Some(1)), acct("b", 4, Some(1))]);
        let hold = s.acquire(Some("s")).await.unwrap();
        assert_eq!(hold.account_id(), "a", "primary");
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "b", "溢出 → 伙伴 b");
        assert_eq!(s.affinity.lock().get("s").unwrap().overflow.as_deref(), Some("b"));

        s.report_failure("a", UpstreamErrorKind::QuotaExhausted);
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "b", "primary 真失效 → 改钉 b");
        let ent = s.affinity.lock().get("s").cloned().unwrap();
        assert_eq!(ent.primary, "b");
        assert_eq!(ent.overflow, None, "改钉后旧伙伴必须作废,不能让 b 既是主号又是伙伴");

        assert_eq!(
            s.acquire(Some("s")).await.unwrap().account_id(),
            "b",
            "改钉后应稳定粘在新 primary 上"
        );
    }

    /// 2026-11-19 线上:agy 号 5 小时窗口用完被打成永久 `QuotaExhausted`,窗口重置后仍禁着。
    /// 上游给了重置时刻 → 标 `quota_window`、冷却到重置时刻 + 余量,到点由 heal 自动恢复。
    #[tokio::test]
    async fn quota_window_with_reset_time_heals_at_reset() {
        let s = sched(vec![acct("a", 4, Some(1)), acct("b", 4, Some(1))]);
        let err = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "Resets in 1h17m52s")
            .with_quota_resets_at(unix_now() + 4672);
        s.report_upstream_failure("a", &err, 0);
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        assert!(a.disabled);
        assert_eq!(a.reason, "quota_window");
        assert!((4672..=4672 + 61).contains(&a.cooldown_remaining_secs), "剩余 {}s", a.cooldown_remaining_secs);
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "b", "冷却中跳过 a");

        // 到点:heal 之后重新可选。
        let later = Instant::now() + Duration::from_secs(4672 + 61);
        AccountScheduler::heal_cooldowns(&mut s.entries.lock(), later, false);
        let a = s.status_snapshot().into_iter().find(|x| x.account_id == "a").unwrap();
        assert!(!a.disabled, "过了重置时刻应自动恢复");
    }

    /// 上游提前重置额度(2026-11-26 谷歌):冷却开始后发出的查询看到额度已恢复 → 提前解除;
    /// 冷却前就在途的旧查询不算;其他原因的禁用、配置层禁用都不碰。
    #[tokio::test]
    async fn quota_window_lifts_early_when_quota_restored() {
        let s = sched(vec![acct("a", 4, Some(1)), acct("b", 4, Some(1)), acct("c", 4, Some(1))]);
        let before = Instant::now();
        let week = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "weekly")
            .with_quota_resets_at(unix_now() + 4 * 86_400);
        s.report_upstream_failure("a", &week, 0);
        assert!(!s.lift_quota_window("a", before), "冷却前发出的旧查询不能解除");
        assert!(s.status_snapshot().iter().any(|x| x.account_id == "a" && x.disabled));

        assert!(s.lift_quota_window("a", Instant::now() + Duration::from_millis(1)));
        let a = s.status_snapshot().into_iter().find(|x| x.account_id == "a").unwrap();
        assert!(!a.disabled && a.cooldown_remaining_secs == 0, "{} {}", a.disabled, a.reason);
        assert!(!s.lift_quota_window("a", Instant::now()), "已解除的号再调用无事发生");

        // 别的禁用原因不动。
        s.report_failure("b", UpstreamErrorKind::TokenInvalid);
        assert!(!s.lift_quota_window("b", Instant::now() + Duration::from_secs(1)));
        assert!(s.status_snapshot().iter().any(|x| x.account_id == "b" && x.disabled));
        assert!(!s.lift_quota_window("ghost", Instant::now()));

        // google-plan 的本地配额只是 7 天授权倒计时，绝不能提前解除 429 月/日额度耗尽冷却。
        let mut gp = (*acct("gp", 2, Some(1))).clone();
        gp.provider = "google-plan".into();
        let sg = sched(vec![Arc::new(gp)]);
        sg.report_upstream_failure("gp", &week, 0);
        assert!(
            !sg.lift_quota_window("gp", Instant::now() + Duration::from_secs(1)),
            "google-plan 的 QuotaWindow 不应被本地 7d 授权窗口提前解除"
        );
        assert!(sg.status_snapshot().iter().any(|x| x.account_id == "gp" && x.disabled));
    }

    /// 没给重置时刻(Kiro 月度积分)或远到不像窗口:仍是永久的 `quota_exhausted`,heal 不动它。
    #[test]
    fn quota_exhausted_without_window_stays_permanent() {
        let s = sched(vec![acct("a", 4, Some(1)), acct("b", 4, Some(1))]);
        s.report_upstream_failure("a", &gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "x"), 0);
        let far = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "x")
            .with_quota_resets_at(unix_now() + 30 * 86_400);
        s.report_upstream_failure("b", &far, 0);
        AccountScheduler::heal_cooldowns(&mut s.entries.lock(), Instant::now() + Duration::from_secs(40 * 86_400), false);
        for id in ["a", "b"] {
            let x = s.status_snapshot().into_iter().find(|x| x.account_id == id).unwrap();
            assert!(x.disabled && x.reason == "quota_exhausted", "{id}: {} {}", x.disabled, x.reason);
        }
    }

    #[test]
    fn quota_window_cooldown_bounds() {
        let now = 1_800_000_000;
        assert_eq!(quota_window_cooldown(None, now), None);
        assert_eq!(quota_window_cooldown(Some(now + 3600), now), Some(Duration::from_secs(3600) + QUOTA_WINDOW_MARGIN));
        assert_eq!(quota_window_cooldown(Some(now - 5), now), Some(QUOTA_WINDOW_MARGIN), "已过(时钟差)按余量短冷却");
        assert!(quota_window_cooldown(Some(now + 7 * 86_400), now).is_some(), "周窗口算");
        assert_eq!(quota_window_cooldown(Some(now + 9 * 86_400), now), None, "超过 8 天不算窗口");
        assert!(
            quota_window_cooldown_for("google-plan", Some(now + 20 * 86_400), now).is_some(),
            "google-plan 月度 20 天窗口应被接受"
        );
        assert_eq!(
            quota_window_cooldown_for("google-plan", Some(now + 33 * 86_400), now),
            None,
            "超过 32 天不算窗口"
        );
    }

    #[test]
    fn google_plan_rate_limited_uses_clamped_quota_retry_after() {
        let mut gp = (*acct("gp", 2, Some(1))).clone();
        gp.provider = "google-plan".into();
        let mut gp_hi = (*acct("gp-hi", 2, Some(1))).clone();
        gp_hi.provider = "google-plan".into();
        let mut gp_lo = (*acct("gp-lo", 2, Some(1))).clone();
        gp_lo.provider = "google-plan".into();
        let kiro = acct("kiro-1", 2, Some(1));
        let s = sched(vec![Arc::new(gp), Arc::new(gp_hi), Arc::new(gp_lo), kiro]);

        let mut e18 = gw_core::error::UpstreamError::new(UpstreamErrorKind::RateLimited, "burst 18s");
        e18.quota_retry_after = Some(Duration::from_secs(18));
        s.report_upstream_failure("gp", &e18, 0);
        s.report_upstream_failure("kiro-1", &e18, 0);

        let mut e_hi = gw_core::error::UpstreamError::new(UpstreamErrorKind::RateLimited, "burst 900s");
        e_hi.quota_retry_after = Some(Duration::from_secs(900));
        s.report_upstream_failure("gp-hi", &e_hi, 0);

        let mut e_lo = gw_core::error::UpstreamError::new(UpstreamErrorKind::RateLimited, "burst 0s");
        e_lo.quota_retry_after = Some(Duration::from_secs(0));
        s.report_upstream_failure("gp-lo", &e_lo, 0);

        let snap = s.status_snapshot();
        let gp_snap = snap.iter().find(|x| x.account_id == "gp").unwrap();
        assert!(gp_snap.disabled && gp_snap.reason == "rate_limited");
        assert!(
            (17..=18).contains(&gp_snap.cooldown_remaining_secs),
            "google-plan 18s burst 冷却应为 ~18s, 实际 {}s",
            gp_snap.cooldown_remaining_secs
        );
        let hi_snap = snap.iter().find(|x| x.account_id == "gp-hi").unwrap();
        assert!(
            (299..=300).contains(&hi_snap.cooldown_remaining_secs),
            "google-plan burst 冷却上限应钳位到 300s, 实际 {}s",
            hi_snap.cooldown_remaining_secs
        );
        let lo_snap = snap.iter().find(|x| x.account_id == "gp-lo").unwrap();
        assert!(
            lo_snap.cooldown_remaining_secs <= 1,
            "google-plan burst 冷却下限应钳位到 1s, 实际 {}s",
            lo_snap.cooldown_remaining_secs
        );
        let kiro_snap = snap.iter().find(|x| x.account_id == "kiro-1").unwrap();
        assert!(
            kiro_snap.cooldown_remaining_secs > 18,
            "非 google-plan 渠道应维持默认 rate_limit_cooldown, 实际 {}s",
            kiro_snap.cooldown_remaining_secs
        );
    }

    /// 审查 M4 回归:quota-window 落盘出错(此处把路径指向一个目录:读、写都会失败)只记日志,
    /// 构造调度器不 panic、不返回错误,冷却照常在内存生效。
    #[test]
    fn quota_window_io_failures_never_break_scheduler() {
        let dir = std::env::temp_dir().join(format!("qw-dir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut gp = (*acct("gp-io", 2, Some(1))).clone();
        gp.provider = "google-plan".into();
        let s = AccountScheduler::new(vec![Arc::new(gp)], &Default::default())
            .with_quota_window_state(dir.clone());
        let err = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "q")
            .with_quota_resets_at(unix_now() + 3_600);
        s.report_upstream_failure("gp-io", &err, 0);
        assert_eq!(s.status_snapshot()[0].reason, "quota_window");
        assert!(dir.is_dir(), "写盘失败不得破坏原路径");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(dir.with_extension("json.next"));
    }

    /// 审查 M4 回归:没挂落盘路径的调度器(普通 AGY 等号池)完全不记 quota-window 快照;
    /// 挂了路径时内容不变的重复登记不推进 dirty_rev(不重写文件)。
    #[test]
    fn quota_window_stage_is_noop_without_path_and_skips_unchanged_writes() {
        let mut agy = (*acct("agy-1", 2, Some(1))).clone();
        agy.provider = "agy".into();
        let plain = AccountScheduler::new(vec![Arc::new(agy)], &Default::default());
        let err = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "q")
            .with_quota_resets_at(unix_now() + 3_600);
        plain.report_upstream_failure("agy-1", &err, 0);
        assert_eq!(plain.status_snapshot()[0].reason, "quota_window", "冷却本身照常生效");
        {
            let st = plain.quota_window.state.lock();
            assert!(st.path.is_none() && st.resets.is_empty() && st.dirty_rev == 0);
        }

        let path = std::env::temp_dir().join(format!("qw-noop-{}.json", uuid::Uuid::new_v4()));
        let mut gp = (*acct("gp-2", 2, Some(1))).clone();
        gp.provider = "google-plan".into();
        let s = AccountScheduler::new(vec![Arc::new(gp)], &Default::default())
            .with_quota_window_state(path.clone());
        let until = unix_now() + 3_600;
        assert!(s.stage_quota_window("gp-2", Some(until), Some("fp".into())), "首次登记是变更");
        let rev = s.quota_window.state.lock().dirty_rev;
        assert!(!s.stage_quota_window("gp-2", Some(until), Some("fp".into())), "同值重复登记不是变更");
        assert!(!s.stage_quota_window("other", None, None), "移除不存在的号不是变更");
        assert_eq!(s.quota_window.state.lock().dirty_rev, rev, "无变更不得推进 dirty_rev");
        assert!(s.stage_quota_window("gp-2", None, None), "清除是变更");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn google_plan_monthly_quota_window_persists_across_restart() {
        let mut gp = (*acct("gp-month", 2, Some(1))).clone();
        gp.provider = "google-plan".into();
        let gp = Arc::new(gp);
        let path = std::env::temp_dir().join(format!("gp-quota-window-{}.json", uuid::Uuid::new_v4()));
        let make = || {
            AccountScheduler::new(vec![gp.clone()], &Default::default())
                .with_quota_window_state(path.clone())
        };

        let s1 = make();
        let resets_at = unix_now() + 20 * 86_400;
        let err = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "monthly quota")
            .with_quota_resets_at(resets_at);
        s1.report_upstream_failure("gp-month", &err, 0);
        let snap1 = s1.status_snapshot();
        assert!(snap1[0].disabled);
        assert_eq!(snap1[0].reason, "quota_window");
        assert!(
            snap1[0].cooldown_remaining_secs >= 20 * 86_400 - 5,
            "20 天月度窗口应进入 quota_window 冷却: {}s",
            snap1[0].cooldown_remaining_secs
        );

        // 重启后重新水合：仍处于 quota_window 冷却。
        let s2 = make();
        let snap2 = s2.status_snapshot();
        assert!(snap2[0].disabled);
        assert_eq!(snap2[0].reason, "quota_window");
        assert!(snap2[0].cooldown_remaining_secs >= 20 * 86_400 - 5);

        // sync 更新 dpop_key/auth_issued_at 应报告 credentials_changed。
        let mut updated = (*gp).clone();
        updated.extra.insert("dpop_key".into(), serde_json::json!("new-dpop"));
        updated.extra.insert("auth_issued_at".into(), serde_json::json!("2026-12-18T00:00:00Z"));
        let out = s2.sync_accounts(vec![Arc::new(updated)]);
        assert_eq!(out.credentials_changed, vec!["gp-month".to_string()]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn rate_limited_account_skipped_until_cooldown() {
        let s = sched(vec![acct("a", 4, Some(1)), acct("b", 4, Some(1))]);
        let id = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        s.report_failure(&id, UpstreamErrorKind::RateLimited);
        let other = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert_ne!(other, id, "限流号应被跳过");
    }

    /// **账号级开关**:没开 `queue_enabled` 的号(社交号形态)即使在冷却里也不为它等 ——
    /// 那类 429 常伴随额度见底,等待只是把客户多挂几秒后照样报错。
    #[tokio::test]
    async fn queue_ignores_accounts_without_the_per_account_flag() {
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 1,
            queue_wait_ms: 5_000,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![acct("plain", 2, None)], &cfg);
        s.report_failure("plain", UpstreamErrorKind::RateLimited);
        let t0 = Instant::now();
        let err = match s.acquire(Some("s")).await {
            Ok(_) => panic!("本用例期望取号失败"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllDisabled), "实际={err:?}");
        assert!(t0.elapsed() < Duration::from_millis(200), "不该为没开开关的号等待: {:?}", t0.elapsed());
    }

    /// **队列容量按并发动态定**:容量 = 可排队号的并发之和。超出的请求立刻失败,
    /// 不堆在同一个号上陪跑到超时。conc=2 的单号 → 最多 2 个在途等待,第 3 个即刻被拒。
    #[tokio::test]
    async fn queue_depth_is_capped_by_total_concurrency() {
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 3,
            queue_wait_ms: 5_000,
            ..SchedulerConfig::default()
        };
        let s = Arc::new(AccountScheduler::new(vec![qacct("a", 2)], &cfg));
        s.report_failure("a", UpstreamErrorKind::RateLimited);

        // 先占满 2 个排队位(它们会一直等到冷却到期)。
        let mut waiters = Vec::new();
        for _ in 0..2 {
            let sc = s.clone();
            waiters.push(tokio::spawn(async move { sc.acquire(Some("s")).await.is_ok() }));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;

        // 第 3 个:队列满 → 立刻 AllBusy,而不是陪等 3 秒。
        let t0 = Instant::now();
        let err = match s.acquire(Some("s")).await {
            Ok(_) => panic!("队列已满时不该拿到租约"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllBusy), "队列满应报 AllBusy,实际={err:?}");
        assert!(t0.elapsed() < Duration::from_millis(200), "满队列应立刻失败: {:?}", t0.elapsed());

        // 守卫是 RAII:等待者结束后位置必须归还,否则队列会永久“满”。
        for w in waiters {
            assert!(w.await.unwrap(), "先入队的请求应等到冷却到期并拿到租约");
        }
        assert_eq!(s.waiting.load(std::sync::atomic::Ordering::Relaxed), 0, "排队位必须全部归还");
    }

    /// **容量口径**:额度跑干的号即使开了排队开关,也不得计入队列容量 ——
    /// 否则一堆跑干的号把 cap 撑大,等待者远超真实吞吐、全部排到超时。
    /// 这里 a(健康,conc=1)+ b(跑干,conc=10):容量应是 1 而不是 11。
    #[tokio::test]
    async fn queue_capacity_excludes_quota_exhausted_accounts() {
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 3,
            queue_wait_ms: 5_000,
            ..SchedulerConfig::default()
        };
        let s = Arc::new(AccountScheduler::new(vec![qacct("a", 1), qacct("b", 10)], &cfg));
        s.report_failure("b", UpstreamErrorKind::QuotaExhausted);
        // a 限流冷却中 → 有等待理由;容量只应来自 a(=1)。
        s.report_failure("a", UpstreamErrorKind::RateLimited);

        let sc = s.clone();
        let w = tokio::spawn(async move { sc.acquire(Some("s")).await.is_ok() });
        tokio::time::sleep(Duration::from_millis(150)).await;

        let t0 = Instant::now();
        let err = match s.acquire(Some("s")).await {
            Ok(_) => panic!("容量为 1 时第二个请求不该入队"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllBusy), "实际={err:?}");
        assert!(t0.elapsed() < Duration::from_millis(200), "应立刻失败: {:?}", t0.elapsed());
        assert!(w.await.unwrap(), "先入队的应等到 a 冷却到期");
        assert_eq!(s.waiting.load(std::sync::atomic::Ordering::Relaxed), 0, "排队位必须归还");
    }

    /// 节流的**本质区别**:429 后账号**不下线**(`disabled=false`,面板仍显示正常),
    /// 只是 pace 窗口内不被选中,到点自动可选 —— 这就是"保持一个频率访问"。
    #[tokio::test]
    async fn paced_account_is_not_disabled_and_returns_by_itself() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 120,
            rate_limit_cooldown_secs: 600, // 故意设很大:若走了二值冷却,本用例必然超时失败
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        s.report_failure("a", UpstreamErrorKind::RateLimited);

        let snap = s.status_snapshot();
        assert!(!snap[0].disabled, "节流不该把号下线");
        assert_eq!(snap[0].reason, "", "面板 reason 应仍为正常,而不是 rate_limited");

        // 窗口内不可选。
        let t0 = Instant::now();
        let lease = s.acquire(Some("s")).await;
        assert!(lease.is_ok(), "单号被节流后应等窗口过去再拿到,而不是报错");
        assert!(t0.elapsed() >= Duration::from_millis(100), "应等过节流窗口: {:?}", t0.elapsed());
        assert!(t0.elapsed() < Duration::from_secs(5), "不该退化成 600s 冷却: {:?}", t0.elapsed());
    }

    /// 节流**只对开了排队的号**生效;普通号照旧走二值冷却(行为不变)。
    #[tokio::test]
    async fn pacing_only_applies_to_queue_enabled_accounts() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 120,
            rate_limit_cooldown_secs: 600,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![acct("plain", 2, None)], &cfg);
        s.report_failure("plain", UpstreamErrorKind::RateLimited);
        let snap = s.status_snapshot();
        assert!(snap[0].disabled, "普通号仍应被二值冷却下线");
        assert_eq!(snap[0].reason, "rate_limited");
    }

    /// **默认语义**:熔断阈值 0 = 开了排队的号**永远不因 429 下线**,只节流。
    /// 唯一能让它下线的是真被上游 suspend(走 TemporarilyBlocked 分支)。
    #[tokio::test]
    async fn queue_account_never_cools_down_on_429_by_default() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 30,
            rate_limit_cooldown_secs: 600,
            ..SchedulerConfig::default()
        };
        assert_eq!(
            SchedulerConfig::default().rate_limit_pace_max_strikes,
            0,
            "默认必须是不熔断"
        );
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        for i in 1..=50 {
            s.report_failure("a", UpstreamErrorKind::RateLimited);
            assert!(!s.status_snapshot()[0].disabled, "第 {i} 次 429 也不该下线");
        }
        // 但真被 suspend 时必须下线 —— 这是唯一的下线信号。
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        let snap = s.status_snapshot();
        assert!(snap[0].disabled, "被 suspend 必须下线");
        assert_eq!(snap[0].reason, "temporarily_suspended");
    }

    /// **熔断**:连续 429 撞满阈值后放弃节流、退回二值冷却 —— 上游真把号限死时
    /// 不能无限定频硬撞(历史上 22 分钟送走 5 个号)。
    #[tokio::test]
    async fn pacing_falls_back_to_cooldown_after_consecutive_strikes() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 50,
            rate_limit_pace_max_strikes: 3,
            rate_limit_cooldown_secs: 600,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        for i in 1..=3 {
            s.report_failure("a", UpstreamErrorKind::RateLimited);
            assert!(!s.status_snapshot()[0].disabled, "第 {i} 次仍应是节流,不下线");
        }
        s.report_failure("a", UpstreamErrorKind::RateLimited); // 第 4 次:超阈值
        let snap = s.status_snapshot();
        assert!(snap[0].disabled, "撞满连击后应退回二值冷却");
        assert_eq!(snap[0].reason, "rate_limited");
    }

    // ——— 降层前先等(tier hold)———
    //
    // 场景是生产实测出来的:自购速刷号挂 priority 0、PRO+ 兜底号挂 100,速刷号被 429
    // 节流那几百毫秒里,请求会**立刻**掉到 100 层(30 分钟窗口漏了 169 个,与 429 次数
    // 分钟级 1:1)。下面七条锁住新开关的边界。

    // ── 会话亲和粘性(affinity_hold_ms)──
    //
    // 背景见 `SchedulerConfig::affinity_hold_ms`:轮转派号让同一会话的相邻两轮落到
    // 不同账号,上游因此看到「陌生账号恢复长历史」。下面四条锁住开关的边界:
    // 默认关(行为不变)、并发满时粘住、真失效时照旧改选、预算耗尽必须 fail-open。

    /// 同层双号,两个都 1 并发 —— 便于用一个在途租约把 primary 占满。
    fn affinity_pair(hold_ms: u64) -> AccountScheduler {
        let cfg = SchedulerConfig {
            affinity_hold_ms: hold_ms,
            ..SchedulerConfig::default()
        };
        AccountScheduler::new(vec![acct("a", 1, Some(0)), acct("b", 1, Some(0))], &cfg)
    }

    /// 默认必须是关,且关闭时 primary 一满就换号 —— 与引入本开关前逐字节等价。
    #[tokio::test]
    async fn affinity_hold_disabled_falls_through_to_partner_without_waiting() {
        assert_eq!(SchedulerConfig::default().affinity_hold_ms, 0, "默认必须是关");
        assert!(SchedulerConfig::default().affinity_migrate_up, "迁移默认保持旧行为");

        let s = affinity_pair(0);
        let first = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        let pinned = first.account_id().to_string();
        // 不释放 first:primary 并发满
        let t0 = Instant::now();
        let second = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        assert_ne!(second.account_id(), pinned, "关掉等待后应立刻换个号服务,而不是干等");
        assert!(t0.elapsed() < Duration::from_millis(100), "不该有等待: {:?}", t0.elapsed());

        // ⚠️ 名字曾经叫 `..._rebinds_on_busy`,那是**错的**(评审第五轮 [高]):
        // `affinity_hold_ms=0` 只关掉「等 primary」,并**不**回到「busy 即改钉」的老行为
        // —— 固定溢出伙伴没有开关、始终生效,primary 原封不动。锁住这条,免得日后
        // 有人照着旧名字以为关掉它就能回滚整套改造。
        let ent = s.affinity.lock().get("s").cloned().unwrap();
        assert_eq!(ent.primary, pinned, "primary 不得被改钉");
        assert_eq!(ent.overflow.as_deref(), Some(second.account_id()), "第二个号是伙伴,不是新主号");
        drop(second);
        drop(first);
        assert_eq!(
            s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap().account_id(),
            pinned,
            "primary 空出后必须回去"
        );
    }

    /// 核心行为:primary 仅因并发满时**等它**,等到租约释放后仍落回同一个号。
    #[tokio::test]
    async fn affinity_hold_waits_for_busy_primary_instead_of_rebinding() {
        let s = affinity_pair(2_000);
        let first = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        let pinned = first.account_id().to_string();

        // 200ms 后释放,粘性预算 2s 足够等到它。
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(first);
        });

        let t0 = Instant::now();
        let second = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        assert_eq!(second.account_id(), pinned, "并发满只是暂时的,会话不该换号");
        assert!(t0.elapsed() >= Duration::from_millis(150), "应确实等过: {:?}", t0.elapsed());
    }

    /// 安全底线:primary 一直不腾位子时,预算耗尽必须**改选成功**,而不是把请求挂死。
    ///
    /// 双向断言(对抗评审 [中]:原来只断言 `<2s`,实现完全不等待也能通过):
    /// 下界证明它**确实等满了预算**,上界证明它**没有超等**。
    #[tokio::test]
    async fn affinity_hold_falls_through_when_budget_exhausted() {
        let s = affinity_pair(300);
        let first = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        let pinned = first.account_id().to_string();

        let t0 = Instant::now();
        let second = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        let took = t0.elapsed();
        assert_ne!(second.account_id(), pinned, "预算耗尽应回落改选");
        assert!(took >= Duration::from_millis(250), "应真的等满预算才回落: {took:?}");
        // 上界收紧到预算的 ~3 倍(对抗评审第二轮 [低]:原来 `<2s` 对 300ms 预算太松,
        // 错等 1.9s 也能通过)。留出余量是因为最后一轮睡眠可能刚好跨过预算边界,
        // 且 CI 上 tokio 定时器有调度抖动。
        assert!(took < Duration::from_millis(900), "超等太多: {took:?}");
        assert!(
            s.queue_stats().affinity_held_total > 0,
            "等待路径必须被计数"
        );
    }

    /// 请求级绝对截止**压过**粘性预算:deadline 已过时一轮都不许等,立刻改选。
    /// 防的是「每次 acquire 各开一份本地预算」把调用方 180s 硬线撑爆(对抗评审 [高])。
    #[tokio::test]
    async fn affinity_hold_respects_request_deadline() {
        let s = affinity_pair(10_000); // 粘性预算远大于截止
        let first = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        let pinned = first.account_id().to_string();

        let t0 = Instant::now();
        let second = s
            .acquire_in_group_until(Some("s"), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        let took = t0.elapsed();
        assert_ne!(second.account_id(), pinned, "截止已过必须立刻改选");
        assert!(took < Duration::from_millis(200), "截止已过不该等: {took:?}");
    }

    /// 多个等待者抢同一个 permit:只有一个能粘回 primary,其余**必须落到备用号**,
    /// 而不是把换号预算 `total*5` 烧光后误报 `AllBusy`(对抗评审 [高])。
    #[tokio::test]
    async fn affinity_hold_contention_does_not_exhaust_attempts() {
        let cfg = SchedulerConfig { affinity_hold_ms: 400, ..SchedulerConfig::default() };
        // primary 1 并发,备用号并发足够大,谁没抢到都该有地方去。
        let s = std::sync::Arc::new(AccountScheduler::new(
            vec![acct("a", 1, Some(0)), acct("b", 8, Some(0))],
            &cfg,
        ));
        let held = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        assert_eq!(held.account_id(), "a", "夹具前提:第一个租约应落在 a");

        // 8 个并发等待者共用同一个 session_key,全部盯着同一个 primary。
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let s2 = s.clone();
            tasks.push(tokio::spawn(async move {
                s2.acquire_in_group(Some("s"), |_| true, None, false)
                    .await
                    // 抢到的**继续持有**租约到本任务结束,让竞态真实存在。
                    .map(|l| l.account_id().to_string())
            }));
        }
        // 关键(对抗评审第二轮 [中]):等它们**先睡进粘性分支**,再释放 primary。
        // 原来一直握着 `held` 到最后,8 个任务只会等满预算然后落备用号,
        // `sticky_pinned` 那条路径根本不会被执行,等于没测。
        tokio::time::sleep(Duration::from_millis(80)).await;
        drop(held);

        let mut on_primary = 0;
        for t in tasks {
            let got = t.await.expect("任务不该 panic");
            let id = got.expect("有备用号时不该报 AllBusy");
            if id == "a" {
                on_primary += 1;
            }
        }
        assert!(on_primary >= 1, "primary 释放后至少该有一个等待者粘回去");
    }

    /// **只钳并发满**:primary 是真失效(被禁用)时不等,立刻改选 —— 等下去纯属把
    /// 延迟叠给客户,因为它不会"马上好"。
    #[tokio::test]
    async fn affinity_hold_does_not_wait_on_real_failure() {
        let s = affinity_pair(5_000);
        let pinned = {
            let l = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
            l.account_id().to_string()
        }; // 租约在此释放:primary 并发是空的,不可用的原因只能是禁用
        s.report_failure(&pinned, UpstreamErrorKind::TemporarilyBlocked);

        let t0 = Instant::now();
        let second = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        assert_ne!(second.account_id(), pinned, "真失效应改选");
        assert!(t0.elapsed() < Duration::from_millis(500), "真失效不该等: {:?}", t0.elapsed());
    }

    /// 双档配置:hi 在最高层且开了排队(会被节流),lo 是低优先兜底。
    fn tier_pair(pace_ms: u64, hold_ms: u64) -> AccountScheduler {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: pace_ms,
            tier_hold_ms: hold_ms,
            tier_hold_window_ms: 2_000,
            rate_limit_cooldown_secs: 600, // 故意很大:走了二值冷却本组用例必然超时
            ..SchedulerConfig::default()
        };
        AccountScheduler::new(vec![qacct_p("hi", 10, 0), acct("lo", 10, Some(100))], &cfg)
    }

    /// 核心行为:高优先层只是被节流时,**等它回来**而不是把量送给低优先兜底池。
    #[tokio::test]
    async fn tier_hold_waits_for_paced_top_tier_instead_of_descending() {
        let s = tier_pair(120, 400);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "hi", "节流窗口内不该降层到兜底号");
        assert!(t0.elapsed() >= Duration::from_millis(100), "应等过节流窗口: {:?}", t0.elapsed());
    }

    /// 预算用尽必须**降层成功**,而不是把错误抛给客户 —— 这条是整个开关的安全底线。
    #[tokio::test]
    async fn tier_hold_falls_through_to_lower_tier_when_budget_exhausted() {
        let s = tier_pair(5_000, 100); // 节流 5s 远超 100ms 预算
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo", "预算用尽应降层兜底");
        assert!(t0.elapsed() < Duration::from_secs(1), "不该傻等满 5s: {:?}", t0.elapsed());
    }

    /// `tier_hold_ms = 0`(默认)= 开关关闭,与引入前逐字节等价:节流即降层。
    #[tokio::test]
    async fn tier_hold_disabled_descends_immediately() {
        assert_eq!(SchedulerConfig::default().tier_hold_ms, 0, "默认必须是关");
        let s = tier_pair(5_000, 0);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo");
        assert!(t0.elapsed() < Duration::from_millis(80), "关掉时不该有等待: {:?}", t0.elapsed());
    }

    /// **只等节流,不等冷却**:高层号是被二值冷却下线的(非 queue_enabled 号的 429 归宿),
    /// 那是 `queue_wait` 的职责,tier hold 不抢这个活,否则两套预算叠加。
    #[tokio::test]
    async fn tier_hold_ignores_cooled_down_top_tier() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 120,
            tier_hold_ms: 400,
            tier_hold_window_ms: 2_000,
            rate_limit_cooldown_secs: 600,
            ..SchedulerConfig::default()
        };
        // hi **不开**排队 → 429 走二值冷却(disabled),不是节流。
        let s = AccountScheduler::new(vec![acct("hi", 10, Some(0)), acct("lo", 10, Some(100))], &cfg);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);
        assert!(s.status_snapshot().iter().find(|x| x.account_id == "hi").unwrap().disabled);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo");
        assert!(t0.elapsed() < Duration::from_millis(80), "冷却态不归 tier hold 管: {:?}", t0.elapsed());
    }

    /// **只要还有排队模式的高优先号会在预算内回来,就不许降层。**
    ///
    /// 用户口径(2026-08-09):"只要我有排队模式的号,低优先就不应该吃流量;如果没有,
    /// 那高优先的正常掉到低优先"。排队号(`queue_enabled`)是自购速刷号:它们撞 429 是
    /// 跨租户竞争,冷却几秒就回来 —— 这几秒把量送给低优兜底池,等于用被封风险换几秒延迟。
    ///
    /// 与 [`Self::tier_hold_wait`] 的区别:那个只认 `paced_until`(429 节流窗口),
    /// 冷却态(`disabled` + cooldown)一律立即降层。可 `rate_limit_pace_max_strikes`
    /// 熔断后、以及 `queue_enabled` 但未开节流的号,撞 429 走的正是二值冷却分支 ——
    /// 生产上 G0 高优层 29 个号全是 `queue_enabled`,冷却 2s,于是每次 429 都漏一批量
    /// 到只有 31 个 permit 的低优层,把本已半死的兜底号打到封禁。
    #[tokio::test]
    async fn queue_tier_hold_waits_for_cooling_queue_account_instead_of_descending() {
        let cfg = SchedulerConfig {
            // 走**二值冷却**(不是节流):pace 关掉,冷却 200ms —— 预算内会自愈。
            rate_limit_pace_ms: 0,
            rate_limit_cooldown_secs: 1,
            queue_wait_ms: 2_000,
            ..SchedulerConfig::default()
        };
        // hi = 排队号挂最高层;lo = 普通兜底号。
        let s = AccountScheduler::new(vec![qacct_p("hi", 10, 0), acct("lo", 10, Some(100))], &cfg);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);
        assert!(
            s.status_snapshot().iter().find(|x| x.account_id == "hi").unwrap().disabled,
            "前提:hi 走的是二值冷却(disabled),不是节流"
        );

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(
            lease.account_id(),
            "hi",
            "排队号冷却中且预算内会回来 → 必须等它,不许把量送给低优兜底号"
        );
        assert!(t0.elapsed() >= Duration::from_millis(500), "应等过冷却: {:?}", t0.elapsed());
    }

    /// 边界:排队号的冷却**超出预算**时照常降层 —— 用户口径的后半句
    /// "如果没有,那高优先的正常掉到低优先"。1h 封禁属于这一类。
    #[tokio::test]
    async fn queue_tier_hold_descends_when_cooldown_exceeds_budget() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,
            rate_limit_cooldown_secs: 600, // 远超预算
            queue_wait_ms: 200,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct_p("hi", 10, 0), acct("lo", 10, Some(100))], &cfg);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo", "排队号短期回不来 → 正常降层兜底");
        assert!(t0.elapsed() < Duration::from_secs(1), "不该傻等满 600s: {:?}", t0.elapsed());
    }

    /// 封禁(1h)不该把请求钉在高层等 —— `suspended_cooldown` 远超预算,必须降层。
    #[tokio::test]
    async fn queue_tier_hold_descends_on_long_ban() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,
            queue_wait_ms: 300,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct_p("hi", 10, 0), acct("lo", 10, Some(100))], &cfg);
        s.report_failure("hi", UpstreamErrorKind::TemporarilyBlocked);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo", "1h 封禁远超预算 → 降层");
        assert!(t0.elapsed() < Duration::from_secs(1), "不该等封禁: {:?}", t0.elapsed());
    }

    // ─────────────────────────── RPM 定频闸门 ───────────────────────────
    //
    // 背景(2026-08-09 实测):`kiro-apikey-a3863547bf6b` 一生 75 分钟、2037 次调用,
    // 均值 27 次/分、峰值 53 次/分,随后收到
    //   403 {"reason":"TEMPORARILY_SUSPENDED","message":"...We detected unusual user
    //        activity and locked it as a security precaution..."}
    // 全程 `max_concurrency` 从未被突破 —— 并发限的是"同时几个",管不了"一分钟几个"。
    // 付费 social 号同期 `RateLimited`=0、`EmptyResponse`=0:上游**不发预警**,第一个
    // 信号就是封号,所以所有"等上游软信号再退避"的冷却参数在它们身上从不执行。

    /// 取号 = 首发调用的名额在 `select_id` 里**已预留**,所以这里不再额外记账。
    /// (生产里 `note_upstream_call` 只用于同一 lease 上的追加调用。)
    async fn acquire_and_call(s: &AccountScheduler, key: &str) -> String {
        let l = s.acquire(Some(key)).await.unwrap();
        l.account_id().to_string()
    }

    #[tokio::test]
    async fn rpm_limit_blocks_selection_after_quota_used_up() {
        // rpm=2:两次真实调用后该号本窗口内不可选,请求落到不限速的兜底号。
        let s = sched(vec![racct("hi", 10, 0, 2), acct("lo", 10, Some(100))]);
        assert_eq!(acquire_and_call(&s, "s1").await, "hi", "第 1 次:配额充足");
        assert_eq!(acquire_and_call(&s, "s2").await, "hi", "第 2 次:配额刚好用完");
        assert_eq!(acquire_and_call(&s, "s3").await, "lo", "第 3 次:RPM 打满 → 不选它");
    }

    /// **同一个 lease 上的重试也必须计数**(对抗审查抓到的最严重缺陷):
    /// token 刷新重试 / profileArn 修复重试 / Overloaded 退避都会在同号再打一次上游,
    /// 只按"选号次数"记账会让实际调用数数倍超限,定频防封失效。
    #[tokio::test]
    async fn rpm_counts_every_upstream_call_not_just_selections() {
        let s = sched(vec![racct("a", 10, 0, 3), acct("lo", 10, Some(100))]);
        let lease = s.acquire(Some("s")).await.unwrap();
        assert_eq!(lease.account_id(), "a");
        // 一次选号 = 首发调用(名额已预留)+ 两次同号重试(各记一次)= 共 3 次。
        assert!(s.note_upstream_call("a", None));
        assert!(s.note_upstream_call("a", None));
        drop(lease);
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        assert_eq!(a.rpm_used, 3, "三次真实调用必须记三次");
        // 配额已满 → 下一个请求不该再选它。
        assert_eq!(acquire_and_call(&s, "s2").await, "lo", "配额满 → 降到兜底号");
    }

    /// **并发准入必须原子**(对抗审查第二轮 [高]):只剩 1 个名额时,多个并发请求
    /// 不得在第一个记账之前全部通过检查 —— 那会让实际调用突破 rpm_limit,
    /// 突发幅度可达 `max_concurrency`(生产上是 100)。
    #[tokio::test]
    async fn rpm_admission_is_atomic_under_concurrency() {
        // hi 有 20 个 permit 但 rpm 只剩 3 → 并发打 10 个,只有 3 个能落在 hi。
        let s = std::sync::Arc::new(sched(vec![racct("hi", 20, 0, 3), acct("lo", 20, Some(100))]));
        let mut handles = Vec::new();
        for i in 0..10 {
            let s2 = s.clone();
            handles.push(tokio::spawn(async move {
                let l = s2.acquire(Some(&format!("s{i}"))).await.unwrap();
                let id = l.account_id().to_string();
                // 持住 lease 直到全部取完,确保不是靠 permit 释放来串行化。
                tokio::time::sleep(Duration::from_millis(120)).await;
                id
            }));
        }
        let mut on_hi = 0;
        for h in handles {
            if h.await.unwrap() == "hi" {
                on_hi += 1;
            }
        }
        assert_eq!(on_hi, 3, "只剩 3 个名额,不该有第 4 个请求落在 hi(实际 {on_hi})");
        assert_eq!(s.status_snapshot().iter().find(|x| x.account_id == "hi").unwrap().rpm_used, 3);
    }

    /// permit 抢不到而重选别的号时,**不该**扣掉本号配额 —— 没发出任何上游请求。
    #[tokio::test]
    async fn rpm_not_consumed_when_lease_fails_no_upstream_call() {
        // hi 只有 1 个 permit 且被占住 → 第二个请求会重选到 lo,hi 不该扣配额。
        let s = sched(vec![racct("hi", 1, 0, 5), acct("lo", 10, Some(100))]);
        let hog = s.acquire(Some("hog")).await.unwrap();
        assert_eq!(hog.account_id(), "hi"); // 占位者的名额已在选号时预留
        let second = s.acquire(Some("s2")).await.unwrap();
        assert_eq!(second.account_id(), "lo", "hi permit 满 → 落 lo");
        let snap = s.status_snapshot();
        let hi = snap.iter().find(|x| x.account_id == "hi").unwrap();
        assert_eq!(hi.rpm_used, 1, "只有真实发出的那 1 次被计,选号失败不扣配额");
    }

    #[tokio::test]
    async fn rpm_unset_means_unlimited_zero_overhead() {
        // 不设 rpm_limit 的号(企业号现状)行为完全不变:连打 20 次都还选它。
        let s = sched(vec![acct("only", 50, Some(0))]);
        for i in 0..20 {
            let id = acquire_and_call(&s, &format!("s{i}")).await;
            assert_eq!(id, "only", "第 {} 次不该被限", i + 1);
        }
        let snap = s.status_snapshot();
        assert_eq!(snap[0].rpm_limit, None, "未设上限");
        assert_eq!(snap[0].rpm_used, 0, "未设上限的号不记账(零开销)");
    }

    #[tokio::test]
    async fn rpm_limit_zero_or_negative_means_unlimited_not_zero_quota() {
        // 0 / 负数视为"不限"而不是"一次都不许"——后者会让一个笔误静默停掉一个号。
        for bad in [0i64, -1] {
            let s = sched(vec![racct("a", 4, 0, bad)]);
            assert_eq!(acquire_and_call(&s, "s").await, "a", "rpm_limit={bad} 应视为不限");
            assert_eq!(s.status_snapshot()[0].rpm_limit, None);
        }
    }

    #[tokio::test]
    async fn rpm_used_is_visible_in_snapshot_for_diagnosis() {
        // 面板必须能看出"号显示正常却不吃流量"的原因,否则无法运维。
        let s = sched(vec![racct("a", 10, 0, 5), acct("b", 10, Some(100))]);
        assert_eq!(acquire_and_call(&s, "s1").await, "a");
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        assert_eq!(a.rpm_limit, Some(5));
        assert_eq!(a.rpm_used, 1, "选中一次即计一次");
        assert!(!a.disabled, "RPM 卡住**不等于**禁用:不进 /health 统计");
        assert_eq!(a.reason, "", "不该有 disabled_reason");
    }

    /// 全组都被 RPM 卡住时**不得**报 503:配额会滑出窗口,等一小会儿即可。
    /// 这是与 `paced_until` 同类的软状态,若两边都不认领就会掉进 AllDisabled。
    #[tokio::test]
    async fn rpm_exhausted_whole_group_waits_instead_of_503() {
        let cfg = SchedulerConfig { queue_wait_ms: 300, ..SchedulerConfig::default() };
        // 唯一的号,rpm=1:第二个请求必须等而不是 503。
        let s = AccountScheduler::new(vec![racct("only", 10, 0, 1)], &cfg);
        let first = s.acquire(Some("s1")).await.unwrap();
        drop(first); // 名额已在选号时预留,drop lease 不退还
        let err = match s.acquire(Some("s2")).await {
            Ok(l) => panic!("窗口 60s 远超 300ms 预算,不该拿到号: {}", l.account_id()),
            Err(e) => e,
        };
        // 预算内等不到 → 报可重试错误,但**绝不能**是 NoModelSupport(400,客户端不重试)。
        // 2026-08-11 起纯 RPM 闸报 AllRpmLimited(日志说真话);AllDisabled/AllBusy 仍列在
        // 这里守住「可重试 503」的语义边界。
        assert!(
            matches!(
                err,
                AcquireError::AllDisabled | AcquireError::AllBusy | AcquireError::AllRpmLimited
            ),
            "应是可重试类错误,实际={err:?}"
        );
    }

    /// RPM 闸门不该把请求钉在高层:高层被 RPM 卡住时,正常降层到兜底号。
    #[tokio::test]
    async fn rpm_exhausted_top_tier_descends_not_holds() {
        let cfg = SchedulerConfig {
            queue_wait_ms: 15_000,
            tier_hold_ms: 300,
            tier_hold_window_ms: 2_000,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![qacct_p("hi", 10, 0), acct("lo", 10, Some(100))],
            &cfg,
        );
        // hi 无 rpm 限制,先确认正常走高层。
        let a = s.acquire_in_group(Some("s1"), |_| true, None, true).await.unwrap();
        assert_eq!(a.account_id(), "hi");
        drop(a);

        // 换一组:高层带 rpm=1 且已用满 → 应降层,不该干等 60s。
        let s2 = AccountScheduler::new(
            vec![racct("hi2", 10, 0, 1), acct("lo2", 10, Some(100))],
            &cfg,
        );
        let used = s2.acquire_in_group(Some("s1"), |_| true, None, true).await.unwrap();
        drop(used); // rpm=1 已在选号时用掉
        let t0 = Instant::now();
        let b = s2.acquire_in_group(Some("s2"), |_| true, None, true).await.unwrap();
        assert_eq!(b.account_id(), "lo2", "高层 RPM 满 → 降层兜底");
        assert!(t0.elapsed() < Duration::from_millis(400), "不该等满窗口: {:?}", t0.elapsed());
    }

    // ─────────────────── 低优先新号暖机(动态有效 RPM)───────────────────
    //
    // 背景(2026-08-10 ha7477062):补货新号上线即被鲸客流量瞬时灌满,几分钟封号。
    // 低优先号(rank >= 100)按号龄两期限速:0~2h RPM=2(适应期),2~24h RPM=6(爬坡期),
    // >24h 毕业。有效 RPM = min(extra.rpm_limit, 暖机上限),高优号完全豁免。

    /// 带号龄的号(暖机测试用):created_at = now - age_secs。
    fn wacct(id: &str, concurrency: u32, priority: i64, age_secs: i64) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        extra.insert("priority".to_string(), serde_json::json!(priority));
        Arc::new(Account {
            account_id: id.to_string(),
            provider: "kiro".into(),
            max_concurrency: concurrency,
            disabled: false,
            created_at: unix_now() - age_secs,
            extra,
        })
    }

    fn default_warmup() -> WarmupTuning {
        Tuning::from(&SchedulerConfig::default()).warmup
    }

    #[test]
    fn warmup_phase_cap_period_boundaries() {
        let w = default_warmup(); // 2h/2, 24h/6
        let now = unix_now();
        let cap = |age_secs: i64| warmup_phase_cap(now - age_secs, 100, &w, now, None);
        assert_eq!(cap(0), Some((0, 2)), "刚出生 → 适应期");
        assert_eq!(cap(3600), Some((0, 2)), "1h → 适应期");
        assert_eq!(cap(7199), Some((0, 2)), "2h 前 1s → 仍是适应期");
        assert_eq!(cap(7200), Some((1, 6)), "恰好 2h → 爬坡期(左闭右开)");
        assert_eq!(cap(23 * 3600), Some((1, 6)), "23h → 爬坡期");
        assert_eq!(cap(24 * 3600), None, "恰好 24h → 毕业");
        assert_eq!(cap(25 * 3600), None, "25h → 毕业");
    }

    #[test]
    fn warmup_phase_cap_exemptions_and_edge_cases() {
        let w = default_warmup();
        let now = unix_now();
        // 高优号(rank < 100)无论多新都豁免。
        assert_eq!(warmup_phase_cap(now, 0, &w, now, None), None, "rank 0 的新号不暖机");
        assert_eq!(warmup_phase_cap(now, 99, &w, now, None), None);
        // 号龄未知(created_at = 0,如 accounts.yaml 降级加载)→ 不暖机,fail-open。
        assert_eq!(warmup_phase_cap(0, 100, &w, now, None), None, "未知号龄不按新号处理");
        // 时钟回拨(now < created_at)→ 号龄按 0,吃最严的适应期。
        assert_eq!(warmup_phase_cap(now + 600, 100, &w, now, None), Some((0, 2)));
        // 总开关关闭 → 一律不暖机。
        let off = WarmupTuning { enabled: false, ..w };
        assert_eq!(warmup_phase_cap(now, 100, &off, now, None), None, "开关关 = 旧行为");
    }

    /// 有效上限 = min(配置, 暖机):暖机绝不放宽账号已有的更严上限。
    #[tokio::test]
    async fn warmup_never_relaxes_stricter_configured_rpm() {
        // 新号(rank 100, 刚出生):配置 10 → 暖机收到 2;配置 1 → 保持 1(暖机不放宽);
        // 老号(48h):配置 10 → 原样 10。
        let with_rpm = |a: Arc<Account>, rpm: i64| {
            let mut a = (*a).clone();
            a.extra.insert("rpm_limit".to_string(), serde_json::json!(rpm));
            Arc::new(a)
        };
        let s = sched(vec![
            with_rpm(wacct("new10", 10, 100, 0), 10),
            with_rpm(wacct("new1", 10, 100, 0), 1),
            with_rpm(wacct("old10", 10, 100, 48 * 3600), 10),
        ]);
        let snap = s.status_snapshot();
        let get = |id: &str| snap.iter().find(|x| x.account_id == id).unwrap().rpm_limit;
        assert_eq!(get("new10"), Some(2), "min(配置 10, 暖机 2) = 2");
        assert_eq!(get("new1"), Some(1), "min(配置 1, 暖机 2) = 1(不放宽)");
        assert_eq!(get("old10"), Some(10), "老号毕业 = 账号自身配置");
    }

    /// 暖机号 RPM 打满后退出合格集,老号承接(走 acquire 全链路,不限快照)。
    #[tokio::test]
    async fn warmup_caps_new_low_priority_account_old_account_takes_over() {
        // young:rank 100 + 刚出生 → 适应期 RPM=2;old:rank 200 + 48h → 不限。
        let s = sched(vec![
            wacct("young", 10, 100, 0),
            wacct("old", 10, 200, 48 * 3600),
        ]);
        assert_eq!(acquire_and_call(&s, "s1").await, "young", "第 1 次:配额充足");
        assert_eq!(acquire_and_call(&s, "s2").await, "young", "第 2 次:刚好用满");
        assert_eq!(acquire_and_call(&s, "s3").await, "old", "第 3 次:暖机上限打满 → 老号承接");
        let snap = s.status_snapshot();
        let young = snap.iter().find(|x| x.account_id == "young").unwrap();
        assert_eq!(young.warmup_phase, Some(0), "适应期");
        assert_eq!(young.rpm_limit, Some(2), "快照报有效上限");
        assert_eq!(young.rpm_used, 2);
        assert!(!young.disabled, "RPM 卡住不等于禁用");
        let old = snap.iter().find(|x| x.account_id == "old").unwrap();
        assert_eq!(old.warmup_phase, None, "已毕业");
    }

    /// 爬坡期(2~24h)上限 6:第 7 次才溢出。
    #[tokio::test]
    async fn warmup_phase2_allows_six_per_minute() {
        let s = sched(vec![
            wacct("young", 10, 100, 3 * 3600),
            wacct("old", 10, 200, 48 * 3600),
        ]);
        for i in 0..6 {
            assert_eq!(
                acquire_and_call(&s, &format!("s{i}")).await,
                "young",
                "第 {} 次:爬坡期 6 格内",
                i + 1
            );
        }
        assert_eq!(acquire_and_call(&s, "s6").await, "old", "第 7 次:打满 → 老号承接");
        assert_eq!(
            s.status_snapshot().iter().find(|x| x.account_id == "young").unwrap().warmup_phase,
            Some(1),
            "爬坡期"
        );
    }

    /// 高优新号完全豁免:rank 0 的新生号连打也不被暖机限速。
    #[tokio::test]
    async fn warmup_exempts_high_priority_new_account() {
        let s = sched(vec![wacct("vip", 10, 0, 0)]);
        for i in 0..8 {
            assert_eq!(
                acquire_and_call(&s, &format!("s{i}")).await,
                "vip",
                "第 {} 次:高优号不受暖机影响",
                i + 1
            );
        }
        let snap = s.status_snapshot();
        assert_eq!(snap[0].warmup_phase, None);
        assert_eq!(snap[0].rpm_limit, None, "未配置 rpm_limit 的高优号 = 不限");
    }

    /// cursor 号一律不暖机(2026-11-07 用户要求):全局暖机开着、号是新生低优,照样不限速。
    #[tokio::test]
    async fn warmup_never_applies_to_cursor_accounts() {
        let base = wacct("cur-new", 10, 100, 0);
        let a = Arc::new(Account { provider: "cursor".into(), ..(*base).clone() });
        let s = sched(vec![a]);
        for i in 0..8 {
            assert_eq!(
                acquire_and_call(&s, &format!("s{i}")).await,
                "cur-new",
                "第 {} 次:cursor 新号不受暖机影响",
                i + 1
            );
        }
        let snap = s.status_snapshot();
        assert_eq!(snap[0].warmup_phase, None);
        assert_eq!(snap[0].rpm_limit, None);
    }

    /// 开关关闭 = 逐字节旧行为:新生低优号也不限速。
    #[tokio::test]
    async fn warmup_disabled_means_no_cap_for_new_accounts() {
        let cfg = SchedulerConfig { warmup_enabled: false, ..SchedulerConfig::default() };
        let s = AccountScheduler::new(vec![wacct("young", 10, 100, 0)], &cfg);
        for i in 0..8 {
            assert_eq!(acquire_and_call(&s, &format!("s{i}")).await, "young");
        }
        let snap = s.status_snapshot();
        assert_eq!(snap[0].warmup_phase, None);
        assert_eq!(snap[0].rpm_limit, None);
    }

    /// 配置热更新(update_tuning)即时生效,无需重启。
    #[tokio::test]
    async fn warmup_tuning_hot_update_takes_effect() {
        let s = sched(vec![
            wacct("young", 10, 100, 0),
            wacct("old", 10, 200, 48 * 3600),
        ]);
        assert_eq!(acquire_and_call(&s, "s1").await, "young");
        assert_eq!(acquire_and_call(&s, "s2").await, "young");
        assert_eq!(acquire_and_call(&s, "s3").await, "old", "暖机打满 → 老号");
        // 热关掉暖机:young 立刻恢复不限(窗口里的 2 条记账还在,但已无上限可比)。
        s.update_tuning(&SchedulerConfig {
            warmup_enabled: false,
            ..SchedulerConfig::default()
        });
        assert_eq!(acquire_and_call(&s, "s4").await, "young", "热更后不再受限");
        assert_eq!(
            s.status_snapshot().iter().find(|x| x.account_id == "young").unwrap().warmup_phase,
            None,
            "热更后快照无暖机阶段"
        );
    }

    // ───── 按分组暖机策略(2026-08-11 CUR 组事故:全局暖机把 cursor 订阅号限到 2 RPM)─────

    /// 分组策略**完全接管**命中组:单期、到期毕业、hours=0 关闭;未列出组走全局。
    #[test]
    fn group_warmup_policy_overrides_global_for_listed_group_only() {
        let now = unix_now();
        let w = WarmupTuning {
            group_policies: Arc::new(BTreeMap::from([
                ("CUR".to_string(), GroupWarmupPolicy { rpm: 10, hours: 4 }),
                ("OFF".to_string(), GroupWarmupPolicy { rpm: 2, hours: 0 }),
            ])),
            ..default_warmup() // 全局:2h/2 → 24h/6
        };
        // 命中策略的组:全局口径(2h/2)不适用,策略(4h/10)接管。
        assert_eq!(warmup_phase_cap(now, 100, &w, now, Some("CUR")), Some((0, 10)));
        assert_eq!(
            warmup_phase_cap(now - 3 * 3600, 100, &w, now, Some("CUR")),
            Some((0, 10)),
            "全局适应期 2h 早过了,但策略 4h 仍在限速 —— 证明是策略在管而不是全局"
        );
        assert_eq!(warmup_phase_cap(now - 5 * 3600, 100, &w, now, Some("CUR")), None, "策略到期毕业");
        // hours=0 = 该组显式关闭暖机(刚出生也不限)。
        assert_eq!(warmup_phase_cap(now, 100, &w, now, Some("OFF")), None);
        // 未列出的组走全局两期,kiro 补货保护不变。
        assert_eq!(warmup_phase_cap(now, 100, &w, now, Some("G0")), Some((0, 2)));
        // 高优号即使组有策略也豁免(rank 闸在策略查找之前)。
        assert_eq!(warmup_phase_cap(now, 0, &w, now, Some("CUR")), None);
        // 全局开关关:未列出组不暖机,但**显式策略仍生效**(策略是逐组拍板,不受总开关管)。
        let off = WarmupTuning { enabled: false, ..w };
        assert_eq!(warmup_phase_cap(now, 100, &off, now, Some("CUR")), Some((0, 10)));
        assert_eq!(warmup_phase_cap(now, 100, &off, now, Some("G0")), None);
    }

    /// 走 acquire 全链路:CUR 组 hours=0 → 新生低优号不被限速(旧代码会被全局暖机限到 2)。
    #[tokio::test]
    async fn group_policy_hours_zero_exempts_group_from_warmup() {
        let cfg = SchedulerConfig {
            // 等 50ms 就报错:策略若没生效,第 3 次 acquire 会快速 AllBusy 暴露,不拖慢套件。
            rpm_wait_ms: 50,
            warmup_group_policies: BTreeMap::from([(
                "CUR".to_string(),
                GroupWarmupPolicy { rpm: 2, hours: 0 },
            )]),
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![wacct("cur1", 10, 100, 0)], &cfg);
        let v = GroupView::new("CUR", HashMap::from([("cur1".to_string(), 100)]));
        for i in 0..6 {
            let lease = s
                .acquire_in_group(Some(&format!("s{i}")), |_| true, Some(&v), true)
                .await
                .unwrap();
            assert_eq!(lease.account_id(), "cur1", "第 {} 次:hours=0 不该限速", i + 1);
            drop(lease);
        }
    }

    /// 策略比全局更严也生效(rpm=1 < 全局 2):第 2 次即达限。
    #[tokio::test]
    async fn group_policy_can_be_stricter_than_global() {
        let cfg = SchedulerConfig {
            rpm_wait_ms: 50,
            warmup_group_policies: BTreeMap::from([(
                "CUR".to_string(),
                GroupWarmupPolicy { rpm: 1, hours: 48 },
            )]),
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![wacct("cur1", 10, 100, 0)], &cfg);
        let v = GroupView::new("CUR", HashMap::from([("cur1".to_string(), 100)]));
        let lease = s.acquire_in_group(Some("s1"), |_| true, Some(&v), true).await.unwrap();
        assert_eq!(lease.account_id(), "cur1");
        drop(lease);
        // AccountLease 没实现 Debug,不能用 unwrap_err。
        let err = match s.acquire_in_group(Some("s2"), |_| true, Some(&v), true).await {
            Ok(_) => panic!("策略 rpm=1 打满后不该拿到租约"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllRpmLimited), "策略 rpm=1 打满: {err}");
    }

    // ───── RPM 闸等待与误报分类(2026-08-11 CUR 组 503 事故修复)─────

    /// **唯一合格号顶着 RPM 闸时不再立即 503**:queue_wait=0(未开排队)也会在
    /// `rpm_wait` 预算内等窗口腾名额(原代码把等待预算绑死在排队模式上)。
    #[tokio::test]
    async fn rpm_gated_single_account_waits_for_window_instead_of_all_disabled() {
        // rpm=1;窗口里预置一条 ~59.7s 前的调用(≈0.3s 后滑出)。
        let s = sched(vec![racct("only", 10, 0, 1)]);
        {
            let mut entries = s.entries.lock();
            let e = entries.get_mut("only").unwrap();
            e.rpm.lock().hits.push_back((Instant::now() - Duration::from_millis(59_700), 0));
        }
        let t0 = std::time::Instant::now();
        let lease = s.acquire(Some("s")).await.unwrap();
        assert_eq!(lease.account_id(), "only");
        assert!(
            t0.elapsed() >= Duration::from_millis(250),
            "必须真的等了窗口(不是立刻成功、更不是 503): {:?}",
            t0.elapsed()
        );
    }

    /// 预算耗尽仍等不到 → 报 **AllRpmLimited** 而不是 AllDisabled/AllBusy:号没死、
    /// 并发也没满,只是在自我限速,日志和 /health 统计三样都不许撒谎
    /// (503 与客户端文案与 AllBusy 相同)。
    #[tokio::test]
    async fn rpm_gated_budget_exhausted_reports_rpm_limited_not_disabled_or_busy() {
        let cfg = SchedulerConfig { rpm_wait_ms: 50, ..SchedulerConfig::default() };
        let s = AccountScheduler::new(vec![racct("only", 10, 0, 1)], &cfg);
        // 占满本窗口唯一名额(permit 随后释放,但 RPM 记账留在 60s 窗口里)。
        let lease = s.acquire(Some("s1")).await.unwrap();
        drop(lease);
        let err = match s.acquire(Some("s2")).await {
            Ok(_) => panic!("RPM 闸 + 预算耗尽后不该拿到租约"),
            Err(e) => e,
        };
        assert!(
            matches!(err, AcquireError::AllRpmLimited),
            "RPM 闸必须报 AllRpmLimited,实际: {err}"
        );
    }

    /// RPM 等待预算公式(复审 [中]):取大后再钳窗口,queue_wait 配 120s 也不许
    /// 纯 RPM 等待超 60s。
    #[test]
    fn rpm_wait_budget_capped_at_window() {
        let w = Duration::from_secs(10);
        assert_eq!(rpm_wait_budget(Duration::ZERO, w), w, "排队关 → 用 rpm_wait");
        assert_eq!(
            rpm_wait_budget(Duration::from_secs(30), w),
            Duration::from_secs(30),
            "queue_wait 更大 → 取大"
        );
        assert_eq!(
            rpm_wait_budget(Duration::from_secs(120), w),
            RPM_WINDOW,
            "queue_wait 超窗口 → 钳到 60s"
        );
        assert_eq!(
            rpm_wait_budget(Duration::ZERO, Duration::from_secs(999)),
            RPM_WINDOW,
            "rpm_wait 本身也钳(Tuning::from 之外双保险)"
        );
    }

    /// 混合「A 并发满 + B 被 RPM 闸住」(对抗审核 [高]):busy 等待分支不得烧光
    /// attempts 抢在 RPM 窗口滑出前误报 —— 让给 RPM 分支等(不耗 attempts),
    /// 期间 A 的 permit 释放也照样能被选中。
    #[tokio::test]
    async fn mixed_busy_and_rpm_blocked_waits_on_rpm_schedule() {
        // A:1 permit 且被占位;B:rpm=1 且窗口里有一条 ~59.6s 前的调用(≈0.4s 后滑出)。
        let s = sched(vec![racct("a", 1, 0, 0), racct("b", 10, 0, 1)]);
        {
            let mut entries = s.entries.lock();
            let e = entries.get_mut("b").unwrap();
            e.rpm.lock().hits.push_back((Instant::now() - Duration::from_millis(59_600), 0));
        }
        let hog = s.acquire(Some("hog")).await.unwrap(); // 占住 A 的唯一 permit
        assert_eq!(hog.account_id(), "a");
        let t0 = std::time::Instant::now();
        let lease = s.acquire(Some("s")).await.unwrap();
        assert_eq!(lease.account_id(), "b", "等到 B 的 RPM 窗口滑出");
        assert!(t0.elapsed() >= Duration::from_millis(350), "确实等过: {:?}", t0.elapsed());
        drop(hog);
        drop(lease);
    }

    // ───── 审查修复(gpt-5.6-sol 暖机复审):追加调用准入 / 视图口径 / 句柄退还 ─────

    /// [高] 同一 lease 的追加调用也受有效 RPM 约束:达限后 note_upstream_call 返回
    /// false 且**不多记**,调用方据此停发(各调用点的语义见 worker/mod.rs 注释)。
    #[tokio::test]
    async fn rpm_additional_call_blocked_at_effective_limit() {
        let s = sched(vec![racct("a", 10, 0, 2), acct("lo", 10, Some(100))]);
        let lease = s.acquire(Some("s")).await.unwrap(); // 首发名额已预留:used=1
        assert_eq!(lease.account_id(), "a");
        assert!(s.note_upstream_call("a", None), "第 2 次:还有一格,放行");
        assert!(!s.note_upstream_call("a", None), "第 3 次:达限,必须拦住");
        assert!(!s.note_upstream_call("a", None), "再试照样拦(不因为是重试就放行)");
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        assert_eq!(a.rpm_used, 2, "被拦的调用不得记账");
        drop(lease);
        // 被拦期间新请求也不该选它(与既有定频语义一致)。
        assert_eq!(acquire_and_call(&s, "s2").await, "lo");
    }

    /// [中] 追加调用的 rank 口径与准入一致(传视图):「成员边低优(100)但
    /// extra.priority 高优(0)」的新号,追加调用必须按视图里的低优被暖机拦住 ——
    /// 传 None(default_rank)会错误豁免,这正是要修的口径分叉。
    #[tokio::test]
    async fn note_upstream_call_follows_view_rank_not_default_rank() {
        let s = sched(vec![
            wacct("young", 10, 0, 0),       // default_rank 0(高优),但视图里低优
            wacct("old", 10, 200, 48 * 3600),
        ]);
        let v = view(&[("young", 100), ("old", 200)]);
        let lease = s
            .acquire_in_group(Some("s1"), |_| true, Some(&v), true)
            .await
            .unwrap();
        assert_eq!(lease.account_id(), "young", "视图内 rank 最小");
        // 视图口径:适应期 RPM=2。首发预留 1 格,追加只再放行 1 次。
        assert!(s.note_upstream_call("young", Some(&v)), "第 2 次放行");
        assert!(!s.note_upstream_call("young", Some(&v)), "第 3 次:视图低优 + 暖机 → 拦");
        // 对照:同一号按 default_rank(None 视图)会被豁免 —— 这正是调用方必须传 view 的原因。
        assert!(s.note_upstream_call("young", None), "default_rank=0 高优豁免(对照)");
    }

    /// [中] 退还按句柄精确删除:A 的预留退还绝不能抹掉 B 后到的真实调用
    /// (旧 pop_back 会退错对象,等于替别人的超频开窗)。
    #[test]
    fn rpm_refund_removes_only_its_own_reservation() {
        let mut e = CredentialState::new(racct("a", 2, 0, 5));
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(10);
        let h1 = e.rpm_note_selected(t0, Some(5)); // A 的选号预留
        let h2 = e.rpm_note_selected(t1, Some(5)); // B 的真实追加调用(后到,在尾部)
        e.rpm_refund_latest(h1); // A 的 lease 失败,退自己的预留
        assert_eq!(e.rpm.lock().hits.len(), 1, "只退 A 自己那条");
        assert_eq!(
            e.rpm.lock().hits.front().unwrap().1,
            h2.unwrap(),
            "留下的必须是 B 的真实调用(旧 pop_back 会把它抹掉 → 少记 = 超频窗口)"
        );
        // 无句柄(预留时未记账)/ 重复退还同一一句柄:都 no-op。
        e.rpm_refund_latest(None);
        e.rpm_refund_latest(h1);
        assert_eq!(e.rpm.lock().hits.len(), 1, "无句柄/重复退不得误删");
        e.rpm_refund_latest(h2);
        assert_eq!(e.rpm.lock().hits.len(), 0, "按句柄能退掉 B 那条");
    }

    /// 最坏情形:整个高优层都被封 1h(2026-08-09 生产上 12/12 就是这样)。
    /// 必须**立刻**降层兜底,绝不能把请求钉住等一小时。
    #[tokio::test]
    async fn queue_tier_hold_descends_immediately_when_whole_top_tier_banned() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,
            queue_wait_ms: 15_000, // 与生产同值
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![qacct_p("hi-1", 10, 0), qacct_p("hi-2", 10, 0), acct("lo", 10, Some(100))],
            &cfg,
        );
        s.report_failure("hi-1", UpstreamErrorKind::TemporarilyBlocked);
        s.report_failure("hi-2", UpstreamErrorKind::TemporarilyBlocked);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo", "高优层全封 → 必须降层,不能钉住等 1h");
        assert!(t0.elapsed() < Duration::from_millis(300), "不该等: {:?}", t0.elapsed());
    }

    /// 冷却比 `queue_wait` 预算长时,等待**总时长受预算收敛**,不会累积超发。
    #[tokio::test]
    async fn queue_tier_hold_total_wait_bounded_by_budget() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,
            rate_limit_cooldown_secs: 3, // 3s 冷却 > 600ms 预算
            queue_wait_ms: 600,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct_p("hi", 10, 0), acct("lo", 10, Some(100))], &cfg);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo", "预算内等不回来 → 降层");
        // 200ms 分片多轮循环,但总时长必须收敛到预算附近(留足 CI 抖动余量)。
        assert!(t0.elapsed() < Duration::from_millis(1_500), "总等待超发: {:?}", t0.elapsed());
    }

    /// **不开排队的高优号不受此闸门管** —— 保持既有语义(见
    /// `tier_hold_ignores_cooled_down_top_tier`):普通高优号冷却即降层。
    #[tokio::test]
    async fn queue_tier_hold_ignores_non_queue_top_tier() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,
            rate_limit_cooldown_secs: 1,
            queue_wait_ms: 2_000,
            ..SchedulerConfig::default()
        };
        // hi **不开**排队 → 不在闸门保护范围内。
        let s = AccountScheduler::new(vec![acct("hi", 10, Some(0)), acct("lo", 10, Some(100))], &cfg);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo", "非排队号冷却 → 立即降层(既有语义不变)");
        assert!(t0.elapsed() < Duration::from_millis(200), "不该等: {:?}", t0.elapsed());
    }

    /// 同层还有排队号能立刻服务时**不等** —— 等的意义只在于"不降层"。
    #[tokio::test]
    async fn queue_tier_hold_does_not_wait_when_same_tier_has_free_account() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,
            rate_limit_cooldown_secs: 1,
            queue_wait_ms: 2_000,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![qacct_p("hi-1", 10, 0), qacct_p("hi-2", 10, 0), acct("lo", 10, Some(100))],
            &cfg,
        );
        s.report_failure("hi-1", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "hi-2", "同层有空闲号 → 直接用它,不等不降层");
        assert!(t0.elapsed() < Duration::from_millis(200), "不该等: {:?}", t0.elapsed());
    }

    /// 高层号**并发满**时不等:窗口过去了照样租不到,等只是把延迟加给客户。
    #[tokio::test]
    async fn tier_hold_does_not_wait_for_saturated_top_tier() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 5_000,
            tier_hold_ms: 400,
            tier_hold_window_ms: 2_000,
            rate_limit_cooldown_secs: 600,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct_p("hi", 1, 0), acct("lo", 10, Some(100))], &cfg);
        let _hog = s.acquire_in_group(Some("hog"), |_| true, None, true).await.unwrap();
        assert_eq!(_hog.account_id(), "hi", "唯一的 permit 先被占住");
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "lo");
        assert!(t0.elapsed() < Duration::from_millis(80), "满 permit 的号不值得等: {:?}", t0.elapsed());
    }

    /// 被节流的号**就在当前最高层**(没有更高层可等)时不拦截:那条路交给既有的
    /// 「全不可选 → 等 pace 窗口 / 排队」分支,重复拦截会让两套预算叠加。
    #[tokio::test]
    async fn tier_hold_does_not_fire_within_the_same_tier() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 5_000,
            tier_hold_ms: 400,
            tier_hold_window_ms: 2_000,
            rate_limit_cooldown_secs: 600,
            ..SchedulerConfig::default()
        };
        // 同层两个号:a 被节流,b 立刻可用 → 直接用 b,不等。
        let s = AccountScheduler::new(vec![qacct_p("a", 10, 0), qacct_p("b", 10, 0)], &cfg);
        s.report_failure("a", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, true).await.unwrap();
        assert_eq!(lease.account_id(), "b", "同层还有号能立刻服务就别等");
        assert!(t0.elapsed() < Duration::from_millis(80), "同层不该触发等待: {:?}", t0.elapsed());
    }

    /// `allow_tier_hold = false`(调用方判定本请求已超出等待窗口)→ 照常降层。
    /// 这是兜底闸,worker 用请求级墙上时钟(`retry_started.elapsed()` vs 窗口)驱动它。
    #[tokio::test]
    async fn tier_hold_respects_caller_opt_out() {
        let s = tier_pair(5_000, 400);
        s.report_failure("hi", UpstreamErrorKind::RateLimited);

        let t0 = Instant::now();
        let lease = s.acquire_in_group(Some("s"), |_| true, None, false).await.unwrap();
        assert_eq!(lease.account_id(), "lo");
        assert!(t0.elapsed() < Duration::from_millis(80), "opt-out 时不该等: {:?}", t0.elapsed());
    }

    /// 成功一次即清零连击并解除节流闸:竞争期间偶发的 429 不该累积到把号打回冷却。
    #[tokio::test]
    async fn success_resets_rate_limit_strikes_and_pace_gate() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 5_000, // 很长:若没被 report_success 解除,下面必然等超时
            rate_limit_pace_max_strikes: 3,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        s.report_failure("a", UpstreamErrorKind::RateLimited);
        s.report_failure("a", UpstreamErrorKind::RateLimited);
        s.report_success("a");

        let t0 = Instant::now();
        assert!(s.acquire(Some("s")).await.is_ok(), "成功后节流闸应已解除");
        assert!(t0.elapsed() < Duration::from_millis(300), "不该还在等 5s 节流: {:?}", t0.elapsed());

        // 连击已清零:再撞 3 次仍是节流而非冷却。
        for _ in 0..3 {
            s.report_failure("a", UpstreamErrorKind::RateLimited);
        }
        assert!(!s.status_snapshot()[0].disabled, "连击清零后不该立刻熔断");
    }

    /// 排队开关默认关闭:全禁用时立刻报错,与引入本开关前逐字节等价。
    #[tokio::test]
    async fn queue_wait_off_by_default_fails_fast_on_all_disabled() {
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &SchedulerConfig::default());
        assert_eq!(SchedulerConfig::default().queue_wait_ms, 0, "默认必须是关的");
        s.report_failure("a", UpstreamErrorKind::RateLimited);
        let t0 = Instant::now();
        let err = match s.acquire(Some("s")).await {
            Ok(_) => panic!("本用例期望取号失败"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllDisabled), "实际={err:?}");
        assert!(t0.elapsed() < Duration::from_millis(200), "不该等待: {:?}", t0.elapsed());
    }

    /// 开启后:唯一的号在 429 冷却中,acquire 应等到自愈再返回租约,而不是把 503 透给客户。
    #[tokio::test]
    async fn queue_waits_out_rate_limit_cooldown_instead_of_failing() {
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 1,
            queue_wait_ms: 5_000,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        s.report_failure("a", UpstreamErrorKind::RateLimited);
        let t0 = Instant::now();
        let lease = s.acquire(Some("s")).await.expect("应等到冷却到期后拿到租约");
        assert_eq!(lease.account_id(), "a");
        assert!(t0.elapsed() >= Duration::from_millis(900), "应真的等过冷却: {:?}", t0.elapsed());
    }

    /// **安全闸**:额度跑干(disabled_until = None)不构成等待理由 —— 池子真干时必须
    /// 立刻失败,否则每个请求都会被挂满整个预算,把容量问题放大成全站卡死。
    #[tokio::test]
    async fn queue_does_not_wait_for_quota_exhausted_accounts() {
        let cfg = SchedulerConfig { queue_wait_ms: 5_000, ..SchedulerConfig::default() };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        s.report_failure("a", UpstreamErrorKind::QuotaExhausted);
        let t0 = Instant::now();
        let err = match s.acquire(Some("s")).await {
            Ok(_) => panic!("本用例期望取号失败"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllDisabled), "实际={err:?}");
        assert!(t0.elapsed() < Duration::from_millis(200), "不该为跑干的号等待: {:?}", t0.elapsed());
    }

    /// 冷却到期时刻在预算之外(如 1h 的临时封禁)同样立刻失败,不做无望的等待。
    #[tokio::test]
    async fn queue_does_not_wait_when_cooldown_outlasts_budget() {
        let cfg = SchedulerConfig {
            suspended_cooldown_secs: 3600,
            queue_wait_ms: 300,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        let t0 = Instant::now();
        let err = match s.acquire(Some("s")).await {
            Ok(_) => panic!("本用例期望取号失败"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllDisabled), "实际={err:?}");
        assert!(t0.elapsed() < Duration::from_millis(200), "1h 封禁不该等: {:?}", t0.elapsed());
    }

    // ── suspend 退避 / 复活观察期 / 世代闸门 / 自动退役 / 水合 ─────────────

    /// 小冷却 + 可配退役阈值的 suspend 测试配置。
    fn suspend_cfg(retire: u32) -> SchedulerConfig {
        SchedulerConfig {
            suspended_cooldown_secs: 1, // 小冷却:测试能快速等到复活
            suspend_retire_strikes: retire,
            ..SchedulerConfig::default()
        }
    }

    /// 退避档位递增 + 冷却到期**不直接满血**、进复活观察期(单飞)。
    #[tokio::test]
    async fn suspend_backoff_progresses_and_revives_into_probation() {
        let cfg = SchedulerConfig { suspended_cooldown_secs: 2, ..suspend_cfg(5) };
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].reason, "temporarily_suspended");
        assert_eq!(snap[0].suspend_streak, 1);
        assert!(
            (1..=3).contains(&snap[0].cooldown_remaining_secs),
            "第 1 档应 ≈2s(±20%%),实际 {}",
            snap[0].cooldown_remaining_secs
        );

        // 冷却到期 → 观察期:能取到一个 lease,但第二个进不来(单飞)。
        tokio::time::sleep(Duration::from_secs(3)).await;
        let l1 = s.acquire(Some("s")).await.expect("观察期应能取到号");
        assert!(s.status_snapshot()[0].probation, "复活后应在观察期(单飞)");
        let err = match s.acquire(Some("s2")).await {
            Ok(_) => panic!("观察期单飞不该放进第二个请求"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllBusy), "实际={err:?}");

        // 观察期再撞 suspend → 第 2 档退避 ≈ 4s。
        s.report_failure_with_gen("a", UpstreamErrorKind::TemporarilyBlocked, l1.suspend_gen);
        drop(l1);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].suspend_streak, 2);
        assert!(!snap[0].probation, "再次 suspend 应退出观察期");
        assert!(
            (3..=5).contains(&snap[0].cooldown_remaining_secs),
            "第 2 档应 ≈4s(±20%%),实际 {}",
            snap[0].cooldown_remaining_secs
        );
    }

    /// 观察期**完整成功**清零:streak 归零、退出观察期、恢复满并发、落库清零行。
    #[tokio::test]
    async fn probation_complete_success_clears_streak() {
        let cfg = suspend_cfg(5);
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let l1 = s.acquire(Some("s")).await.expect("观察期应能取号");
        s.report_success_observed("a", l1.suspend_gen, true);
        drop(l1);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].suspend_streak, 0);
        assert!(!snap[0].probation);
        assert!(!snap[0].disabled);
        // 满血:两个并发槽都能拿到。
        let _a = s.acquire(Some("s")).await.expect("清零后应满血");
        let _b = s.acquire(Some("s")).await.expect("清零后并发 2 都可用");
        // 落库队列里必须有清零行,否则重启会按库里的旧 streak/retry_at 复活旧退避。
        let pend = s.take_pending_lifecycles();
        assert!(
            pend.iter()
                .any(|(id, (lc, dis))| id == "a" && lc.suspend_streak == 0
                    && lc.reason.is_none() && !*dis),
            "清零转换必须落库,实际={pend:?}"
        );
    }

    /// 世代闸门:旧世代的迟到成功/失败都不改写 suspend 生命周期;
    /// 不完整成功(客户端断流/上游静默)同样不清退避进度。
    #[tokio::test]
    async fn stale_or_incomplete_reports_do_not_touch_suspend_lifecycle() {
        let cfg = suspend_cfg(5);
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        let l1 = s.acquire(Some("s")).await.expect("取号");
        let g0 = l1.suspend_gen;
        drop(l1);
        // 当前世代 suspend 计击(gen 前进)。
        s.report_failure_with_gen("a", UpstreamErrorKind::TemporarilyBlocked, g0);
        assert_eq!(s.status_snapshot()[0].suspend_streak, 1);
        // 旧世代迟到成功:不清。
        s.report_success_observed("a", g0, true);
        assert_eq!(s.status_snapshot()[0].suspend_streak, 1, "旧世代迟到成功不得清退避");
        // 冷却到期进观察期后:旧世代 suspend 回声不重复计击、不打下线。
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let l2 = s.acquire(Some("s")).await.expect("观察期取号");
        s.report_failure_with_gen("a", UpstreamErrorKind::TemporarilyBlocked, g0);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].suspend_streak, 1, "旧世代回声不得重复计击");
        assert!(snap[0].probation, "旧世代回声不得把观察期的号打下线");
        // 不完整成功(断流):不清 streak、不退出观察期。
        s.report_success_observed("a", l2.suspend_gen, false);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].suspend_streak, 1, "不完整成功不得清退避");
        assert!(snap[0].probation, "不完整成功不得退出观察期");
        drop(l2);
    }

    /// 连续复活失败达阈值 → 自动退役:持久禁用、reason=suspended_retired、
    /// 落库条目带 set_disabled=true;退役不是冷却,永不被 sweep 复活。
    #[tokio::test]
    async fn suspend_strikes_retire_account() {
        let cfg = suspend_cfg(2);
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked); // streak 1
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let l1 = s.acquire(Some("s")).await.expect("观察期取号");
        s.report_failure_with_gen("a", UpstreamErrorKind::TemporarilyBlocked, l1.suspend_gen);
        drop(l1);
        let snap = s.status_snapshot();
        assert!(snap[0].disabled);
        assert_eq!(snap[0].reason, "suspended_retired");
        let pend = s.take_pending_lifecycles();
        let (id, (lc, dis)) = pend
            .iter()
            .find(|(id, _)| id == "a")
            .expect("退役必须有落库条目");
        assert_eq!(id, "a");
        assert_eq!(lc.reason.as_deref(), Some("suspended_retired"));
        assert!(dis, "退役必须同事务置 disabled=1");
        // 永不被冷却 sweep 复活(最新状态覆盖:队列里只剩退役行)。
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(matches!(s.acquire(Some("s")).await, Err(AcquireError::AllDisabled)));
    }

    /// retire 阈值 0 = 永不自动退役(旧行为):复活失败只涨退避档位。
    #[tokio::test]
    async fn retire_disabled_keeps_backoff_only() {
        let cfg = suspend_cfg(0);
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked); // streak 1,冷却 1s
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let l1 = s.acquire(Some("s")).await.expect("观察期取号");
        s.report_failure_with_gen("a", UpstreamErrorKind::TemporarilyBlocked, l1.suspend_gen);
        drop(l1);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].reason, "temporarily_suspended", "阈值 0 不得退役");
        assert_eq!(snap[0].suspend_streak, 2);
    }

    /// 启动水合:未到期冷却继续剩时、已到期冷却直接观察期、已退役保持持久禁用。
    #[test]
    fn lifecycle_hydration_restores_states() {
        let mut m = HashMap::new();
        m.insert(
            "cooling".to_string(),
            gw_core::store::SuspendLifecycle {
                suspend_streak: 2,
                reason: Some("temporarily_suspended".into()),
                retry_at: Some(unix_now() + 3600),
                epoch: 0,
                revision: 0,
            },
        );
        m.insert(
            "probation".to_string(),
            gw_core::store::SuspendLifecycle {
                suspend_streak: 1,
                reason: Some("temporarily_suspended".into()),
                retry_at: Some(unix_now() - 10),
                epoch: 0,
                revision: 0,
            },
        );
        m.insert(
            "retired".to_string(),
            gw_core::store::SuspendLifecycle {
                suspend_streak: 3,
                reason: Some("suspended_retired".into()),
                retry_at: None,
                epoch: 0,
                revision: 0,
            },
        );
        let s = AccountScheduler::new_with_lifecycles(
            vec![acct("cooling", 2, None), acct("probation", 2, None), acct("retired", 2, None)],
            &SchedulerConfig::default(),
            &m,
            true,
        );
        let snap = s.status_snapshot();
        let find = |id: &str| snap.iter().find(|x| x.account_id == id).unwrap();
        assert_eq!(find("cooling").reason, "temporarily_suspended");
        assert!(
            find("cooling").cooldown_remaining_secs > 3000,
            "未到期冷却必须按落库 retry_at 续上,不重抽"
        );
        assert_eq!(find("cooling").suspend_streak, 2);
        assert!(find("probation").probation && !find("probation").disabled);
        assert_eq!(find("retired").reason, "suspended_retired");
        assert!(find("retired").disabled);
    }

    /// 人工启用(配置 disabled 翻转 true→false)清 suspend 生命周期:
    /// 退避进度/观察期归零、世代前进、入队落库清零行。
    #[tokio::test]
    async fn manual_enable_clears_suspend_lifecycle() {
        let cfg = suspend_cfg(5);
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(s.status_snapshot()[0].suspend_streak, 1);
        s.sync_accounts(vec![acct_disabled("a", true)]);
        s.sync_accounts(vec![acct_disabled("a", false)]);
        let snap = s.status_snapshot();
        assert!(!snap[0].disabled);
        assert_eq!(snap[0].suspend_streak, 0, "人工启用必须清退避进度");
        assert!(!snap[0].probation);
        let pend = s.take_pending_lifecycles();
        let (_, (lc, _)) = pend
            .iter()
            .find(|(id, _)| id == "a")
            .expect("人工启用必须入队生命周期清零行");
        assert!(lc.reason.is_none() && lc.suspend_streak == 0);
    }

    /// 观察期单飞的并发竞争(阻断#1):N 个并发 acquire 只有 1 个能拿到 lease。
    #[tokio::test]
    async fn probation_single_flight_holds_under_concurrency() {
        let cfg = suspend_cfg(5);
        let s = Arc::new(AccountScheduler::new(vec![acct("a", 4, None)], &cfg));
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        // 触发 sweep 进观察期(并发上限 4 > 1,竞争才能被观测)。
        let l0 = s.acquire(Some("s")).await.expect("观察期首个 lease");
        // 并发再抢 8 个:全部必须失败(单飞)。
        let mut handles = Vec::new();
        for i in 0..8 {
            let s = s.clone();
            handles.push(tokio::spawn(async move {
                s.acquire(Some(&format!("c{i}"))).await
            }));
        }
        let mut ok = 0;
        for h in handles {
            if h.await.unwrap().is_ok() {
                ok += 1;
            }
        }
        assert_eq!(ok, 0, "观察期单飞被并发突破:额外放出 {ok} 个 lease");
        drop(l0);
    }

    /// 人工恢复**不依赖配置翻转**(阻断#2):运行态冷却的号 DB disabled 恒 0,
    /// 恢复经「清零行 + epoch 递增」送达,worker 对账后冷却/退避立即清。
    #[tokio::test]
    async fn adopt_db_lifecycles_restores_cooling_account_without_config_flip() {
        let cfg = suspend_cfg(5);
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        assert!(s.status_snapshot()[0].disabled, "冷却中");
        // 模拟 admin restore_account 的库内结果:清零行,epoch 0→1。
        let mut rows = HashMap::new();
        rows.insert(
            "a".to_string(),
            gw_core::store::SuspendLifecycle { epoch: 1, ..Default::default() },
        );
        s.adopt_db_lifecycles(&rows);
        let snap = s.status_snapshot();
        assert!(!snap[0].disabled, "恢复后运行态必须解除冷却");
        assert_eq!(snap[0].suspend_streak, 0);
        assert!(!snap[0].probation);
    }

    /// epoch 竞态(阻断#3):恢复之后,worker 队列里的旧 epoch 退役写必须落败,
    /// 且对账不会把已恢复的号再打回退役。
    #[tokio::test]
    async fn stale_epoch_write_loses_to_restore() {
        let cfg = suspend_cfg(1); // 1 次即退役
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].reason, "suspended_retired");
        // 队列里的退役条目 epoch=0;恢复把库推到 epoch=1 → 旧写落败(store 测试已锁)。
        // 这里锁调度器侧:恢复对账后,运行态退役被解除。
        let mut rows = HashMap::new();
        rows.insert(
            "a".to_string(),
            gw_core::store::SuspendLifecycle { epoch: 1, ..Default::default() },
        );
        s.adopt_db_lifecycles(&rows);
        let snap = s.status_snapshot();
        assert!(!snap[0].disabled, "恢复后退役必须解除");
        assert_eq!(snap[0].suspend_streak, 0);
    }

    /// 水合尊重配置停用(高#5):配置 disabled=1 的号即使带了冷却行,
    /// 也不水合冷却/观察期,冷却到期更不得自行爬回流量池。
    #[tokio::test]
    async fn hydration_respects_config_disabled() {
        let mut m = HashMap::new();
        m.insert(
            "a".to_string(),
            gw_core::store::SuspendLifecycle {
                suspend_streak: 1,
                reason: Some("temporarily_suspended".into()),
                retry_at: Some(unix_now() - 10), // 已到期:若水合会进观察期
                epoch: 0,
                revision: 0,
            },
        );
        let s = AccountScheduler::new_with_lifecycles(
            vec![acct_disabled("a", true)],
            &suspend_cfg(5),
            &m,
            true,
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let snap = s.status_snapshot();
        assert!(snap[0].disabled, "配置停用不得被水合/sweep 解除");
        assert!(!snap[0].probation);
        assert!(matches!(
            s.acquire(Some("s")).await,
            Err(AcquireError::AllDisabled)
        ));
    }

    /// 退役行水合不受配置停用守卫影响(二轮高#3):自动退役落库的形态本来就是
    /// `accounts.disabled=1` + retired 生命周期行,重启后必须恢复"已退役"原因——
    /// 否则面板不再显示已退役、restock 无法判死回收。
    #[test]
    fn hydration_restores_retired_even_when_config_disabled() {
        let mut m = HashMap::new();
        m.insert(
            "a".to_string(),
            gw_core::store::SuspendLifecycle {
                suspend_streak: 3,
                reason: Some("suspended_retired".into()),
                retry_at: None,
                epoch: 0,
                revision: 4,
            },
        );
        let s = AccountScheduler::new_with_lifecycles(
            vec![acct_disabled("a", true)],
            &suspend_cfg(2),
            &m,
            true,
        );
        let snap = s.status_snapshot();
        assert!(snap[0].disabled);
        assert_eq!(snap[0].reason, "suspended_retired", "退役原因不得丢");
        assert_eq!(snap[0].suspend_streak, 3);
    }

    /// 非 kiro 闸(高#6):enabled=false 时逐字节旧行为——平冷却、不计击、
    /// 到期满血复活(无观察期)、不落库。
    #[tokio::test]
    async fn non_kiro_provider_keeps_legacy_flat_cooldown() {
        let cfg = suspend_cfg(1); // retire=1:若闸漏了会立刻退役,正好放大观测
        let s = AccountScheduler::new_with_lifecycles(
            vec![acct("a", 2, None)],
            &cfg,
            &HashMap::new(),
            false,
        );
        s.report_failure("a", UpstreamErrorKind::TemporarilyBlocked);
        let snap = s.status_snapshot();
        assert_eq!(snap[0].reason, "temporarily_suspended", "旧行为:平冷却");
        assert_eq!(snap[0].suspend_streak, 0, "闸关时不计击");
        assert!(
            (0..=2).contains(&snap[0].cooldown_remaining_secs),
            "闸关时无退避增长,实际 {}",
            snap[0].cooldown_remaining_secs
        );
        assert!(s.take_pending_lifecycles().is_empty(), "闸关时不落库");
        // 到期满血复活,无观察期。
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let _l1 = s.acquire(Some("s")).await.expect("到期满血复活");
        let _l2 = s.acquire(Some("s")).await.expect("无单飞限制");
        assert!(!s.status_snapshot()[0].probation);
    }

    /// 排队号空响应**不下线**(与 429 同哲学:企业共享池的空响应多是跨租户拥挤,
    /// 下线缩小健康池 → restock 把假冷却当缺口一直买号);非排队号维持阈值冷却。
    #[tokio::test]
    async fn queue_account_does_not_cool_down_on_empty_response() {
        let cfg = SchedulerConfig {
            empty_response_threshold: 3,
            empty_response_window_secs: 60,
            empty_response_cooldown_secs: 600,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        for i in 1..=6 {
            s.report_failure("a", UpstreamErrorKind::EmptyResponse);
            assert!(!s.status_snapshot()[0].disabled, "排队号第 {i} 次空响应也不该下线");
        }
        // 对照:非排队号达阈值照旧冷却。
        let s2 = AccountScheduler::new(vec![acct("plain", 2, None)], &cfg);
        for _ in 0..3 {
            s2.report_failure("plain", UpstreamErrorKind::EmptyResponse);
        }
        let snap = s2.status_snapshot();
        assert!(snap[0].disabled);
        assert_eq!(snap[0].reason, "empty_response");
    }

    /// 等待有硬预算:冷却比预算长一点点时,超预算即放弃(不会无限等)。
    #[tokio::test]
    async fn queue_gives_up_at_budget() {
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 5,
            queue_wait_ms: 400,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![qacct("a", 2)], &cfg);
        s.report_failure("a", UpstreamErrorKind::RateLimited);
        let t0 = Instant::now();
        let err = match s.acquire(Some("s")).await {
            Ok(_) => panic!("本用例期望取号失败"),
            Err(e) => e,
        };
        assert!(matches!(err, AcquireError::AllDisabled), "实际={err:?}");
        assert!(t0.elapsed() < Duration::from_secs(3), "不该等满 5s 冷却: {:?}", t0.elapsed());
    }

    #[tokio::test]
    async fn rate_limited_top_tier_descends_to_lower_priority_pool() {
        // 高优先级层两个号(priority=1)+ 低优先级兜底号(priority=100)。
        // 逐个把高优先级层限流后,acquire 应沿优先级阶梯下探到低优先级兜底号,而非无号可选。
        let s = sched(vec![
            acct("hi-1", 4, Some(1)),
            acct("hi-2", 4, Some(1)),
            acct("lo", 4, Some(100)),
        ]);
        let first = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert!(first == "hi-1" || first == "hi-2", "先落最高优先级层: {first}");
        s.report_failure(&first, UpstreamErrorKind::RateLimited);
        let second = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert!(
            (second == "hi-1" || second == "hi-2") && second != first,
            "高优先级层还有号时仍停在本层: {second}"
        );
        s.report_failure(&second, UpstreamErrorKind::RateLimited);
        // 高优先级层全冷却 → 下探到低优先级兜底池。
        let third = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert_eq!(third, "lo", "高优先级层全限流后应下探到低优先级号");
    }

    #[tokio::test]
    async fn quota_exhausted_top_tier_descends_to_lower_priority_pool() {
        // 额度耗尽与限流同属"良性可下探":高优先级号额度用光后,acquire 落到低优先级兜底号。
        let s = sched(vec![acct("hi", 4, Some(1)), acct("lo", 4, Some(100))]);
        let first = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert_eq!(first, "hi", "先落最高优先级层");
        s.report_failure(&first, UpstreamErrorKind::QuotaExhausted);
        let second = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert_eq!(second, "lo", "高优先级号额度耗尽后应下探到低优先级号");
    }

    #[tokio::test]
    async fn low_tier_session_migrates_up_when_high_tier_frees() {
        // hi 仅 1 permit;先用别的会话占满 hi,逼会话 s 下沉到低层 lo。
        let s = sched(vec![acct("hi", 1, Some(1)), acct("lo", 4, Some(100))]);
        let occupy = s.acquire(Some("occupy")).await.unwrap();
        assert_eq!(occupy.account_id(), "hi", "占位会话先落最高层");
        let on_lo = s.acquire(Some("s")).await.unwrap();
        assert_eq!(on_lo.account_id(), "lo", "hi 满 → 会话 s 下沉低层并转正");
        drop(on_lo);
        drop(occupy); // 释放高层 permit
        let migrated = s.acquire(Some("s")).await.unwrap();
        assert_eq!(migrated.account_id(), "hi", "高层空出 → 老会话向上迁移到高层");
        drop(migrated);
        // 迁后钉住:再取仍是 hi(不横跳、不下沉)。
        let stay = s.acquire(Some("s")).await.unwrap();
        assert_eq!(stay.account_id(), "hi", "迁后钉在高层");
    }

    #[tokio::test]
    async fn high_tier_primary_stays_when_no_higher_available() {
        // 会话已在最高层:高层内不横跳(无更高层可迁),保持 v52 粘着。
        let s = sched(vec![acct("hi-1", 4, Some(1)), acct("hi-2", 4, Some(1))]);
        let first = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        for _ in 0..5 {
            let again = s.acquire(Some("s")).await.unwrap();
            assert_eq!(again.account_id(), first, "已在最高层 → 粘着,不横跳");
        }
    }

    #[tokio::test]
    async fn no_upward_migration_when_high_tier_busy() {
        // hi 仅 1 permit 且被占位会话占满**不释放**:老会话落 lo 后不误迁到 permit=0 的 hi
        // (证明高层饱和时不空跑 select→busy)。
        let s = sched(vec![acct("hi", 1, Some(1)), acct("lo", 4, Some(100))]);
        let _occupy = s.acquire(Some("occupy")).await.unwrap();
        assert_eq!(_occupy.account_id(), "hi");
        let on_lo = s.acquire(Some("s")).await.unwrap().account_id().to_string();
        assert_eq!(on_lo, "lo", "hi 满 → 落低层");
        for _ in 0..3 {
            let again = s.acquire(Some("s")).await.unwrap();
            assert_eq!(again.account_id(), "lo", "高层 busy(permit=0)时不向上迁移");
        }
    }

    /// 会话钉在低层时,高层空出会**向上迁移一次**;此后并发满**不再把它打回低层**。
    ///
    /// ⚠️ 本用例原名 `upgraded_session_debounced_against_rethrash`,复现的是
    /// 「上迁后被瞬时挤下低层、来回横跳」。引入**溢出伙伴**后那个场景**已构造不出来**:
    /// 并发满只产生溢出(primary 不变),不再降级钉扎,所以橡皮筋的另一半消失了。
    /// `MIGRATE_UP_DEBOUNCE` 仍在,但现在只有 primary **真失效**才可能把会话打到低层、
    /// 进而触发第二次上迁 —— 那条路由 `dead_primary_still_repins` 覆盖。
    #[tokio::test]
    async fn low_pinned_session_migrates_up_once_then_busy_does_not_demote() {
        let s = sched(vec![acct("hi", 1, Some(1)), acct("lo", 4, Some(100))]);
        // 首选时 hi 已被占满 → 会话钉在低层 lo。
        let occ = s.acquire(Some("occ")).await.unwrap();
        assert_eq!(occ.account_id(), "hi");
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "lo");

        drop(occ);
        assert_eq!(
            s.acquire(Some("s")).await.unwrap().account_id(),
            "hi",
            "首次迁移:高层空出 → 迁到 hi(去抖 last_upgrade 置位)"
        );

        // 再占满 hi:这属于**溢出**,primary 仍是 hi。
        let occ2 = s.acquire(Some("occ2")).await.unwrap();
        assert_eq!(occ2.account_id(), "hi");
        assert_eq!(
            s.acquire(Some("s")).await.unwrap().account_id(),
            "lo",
            "primary 并发满 → 请求走伙伴 lo"
        );
        drop(occ2);
        for _ in 0..3 {
            assert_eq!(
                s.acquire(Some("s")).await.unwrap().account_id(),
                "hi",
                "钉扎从未改变,hi 一空出就该回去(而不是留在伙伴上)"
            );
        }
    }

    /// 去抖本身仍必须成立(对抗评审第三轮 [中]:上面那条只证明「并发满不改钉」,
    /// 把 `MIGRATE_UP_DEBOUNCE` 的实际触发路径漏测了)。「并发满」这个触发源被溢出
    /// 伙伴移除后,pace/RPM/冷却/模型能力/成员变化仍能让高层 primary **真失效**,
    /// 于是「上迁 → 真失效下沉 → 自愈 → 又上迁」的橡皮筋依旧可能出现。
    /// 本用例走真失效路径:上迁一次 → 429 二值冷却把 hi 打下去 → 会话改钉 lo →
    /// 冷却自愈后 hi 又空闲 → 去抖窗口内**不得**二次上迁。
    /// ⚠️ 写这条时踩到的坑,记下来免得下次又设计错:**并发满已经不会把会话钉到低层了**。
    /// 「占满 hi → 新会话」得到的是 `primary=hi` + `overflow=lo`(第一次 acquire 在 busy
    /// 还是空集时就把 primary 定成了 hi),所以那条路径压根不产生上迁,`last_upgrade`
    /// 始终是 None,测不到去抖。要让会话真的钉在低层,**必须让高层号真失效**。
    #[tokio::test]
    async fn migrate_up_debounced_after_real_failure_not_just_busy() {
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 0,       // 关节流:让 429 走二值冷却(真失效)
            rate_limit_cooldown_secs: 1, // 1s 自愈,测试等得起
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![acct("hi", 4, Some(1)), acct("lo", 4, Some(100))], &cfg);

        // 1) hi 真失效(冷却中)→ 新会话只能钉在低层 lo。
        s.report_failure("hi", UpstreamErrorKind::RateLimited);
        assert!(
            s.status_snapshot().iter().find(|x| x.account_id == "hi").unwrap().disabled,
            "前提:hi 走的是二值冷却(disabled),不是节流"
        );
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "lo", "只剩 lo 可选");

        // 2) 冷却自愈 → 首次向上迁移(置 last_upgrade,去抖窗口从此刻起算)。
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert_eq!(
            s.acquire(Some("s")).await.unwrap().account_id(),
            "hi",
            "首次上迁应发生(否则后面测不到去抖)"
        );

        // 3) hi 再次真失效 → 改钉回低层(这条路径与溢出伙伴无关)。
        s.report_failure("hi", UpstreamErrorKind::RateLimited);
        assert_eq!(s.acquire(Some("s")).await.unwrap().account_id(), "lo", "真失效 → 改钉");

        // 4) 又自愈,hi 重新可用且空闲 —— 但距上次上迁远不到 MIGRATE_UP_DEBOUNCE。
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        for _ in 0..3 {
            assert_eq!(
                s.acquire(Some("s")).await.unwrap().account_id(),
                "lo",
                "去抖窗口内不许二次上迁,否则高层饱和线附近会橡皮筋横跳"
            );
        }
    }

    #[tokio::test]
    async fn quota_exhausted_disables_permanently() {
        let s = sched(vec![acct("a", 4, None)]);
        s.report_failure("a", UpstreamErrorKind::QuotaExhausted);
        assert_eq!(s.acquire(Some("s")).await.err(), Some(AcquireError::AllDisabled));
    }

    #[tokio::test]
    async fn empty_response_threshold_then_cooldown() {
        let s = sched(vec![acct("a", 4, None)]);
        s.report_failure("a", UpstreamErrorKind::EmptyResponse);
        s.report_failure("a", UpstreamErrorKind::EmptyResponse);
        assert!(s.acquire(Some("s")).await.is_ok(), "未达阈值不应禁用");
        s.report_failure("a", UpstreamErrorKind::EmptyResponse);
        assert_eq!(s.acquire(Some("s")).await.err(), Some(AcquireError::AllDisabled));
    }

    /// 上游分类器拒答拒的是内容:同一会话反复触发(实测一个会话 6 分钟内 3 次)也不许
    /// 把健康号冷却掉 —— 以前它混在 EmptyResponse 里,3 次就撞空响应阈值。
    #[tokio::test]
    async fn content_filtered_never_cools_down_account() {
        let s = sched(vec![acct("a", 4, None)]);
        for _ in 0..10 {
            s.report_failure("a", UpstreamErrorKind::ContentFiltered);
        }
        assert!(s.acquire(Some("s")).await.is_ok(), "分类器拒答不得禁用/冷却账号");
        let snap = s.status_snapshot();
        assert_eq!(snap.iter().find(|x| x.account_id == "a").unwrap().failure_count, 0);
    }

    #[tokio::test]
    async fn too_many_failures_then_self_heal() {
        let s = sched(vec![acct("a", 4, None)]);
        for _ in 0..max_failures() {
            s.report_failure("a", UpstreamErrorKind::ServerError);
        }
        assert!(s.acquire(Some("s")).await.is_ok(), "全灭自愈后应恢复");
    }

    #[tokio::test]
    async fn success_resets_failure_count() {
        let s = sched(vec![acct("a", 4, None)]);
        for _ in 0..(max_failures() - 1) {
            s.report_failure("a", UpstreamErrorKind::ServerError);
        }
        s.report_success("a");
        for _ in 0..(max_failures() - 1) {
            s.report_failure("a", UpstreamErrorKind::ServerError);
        }
        assert!(s.acquire(Some("s")).await.is_ok(), "成功后失败计数应清零");
    }

    #[tokio::test]
    async fn no_session_key_still_picks() {
        let s = sched(vec![acct("a", 4, None)]);
        assert!(s.acquire(None).await.is_ok(), "无 session_key 应退化为 LRU 选号");
    }

    #[tokio::test]
    async fn bad_request_does_not_penalize() {
        let s = sched(vec![acct("a", 4, None)]);
        for _ in 0..(max_failures() * 2) {
            s.report_failure("a", UpstreamErrorKind::BadRequest);
        }
        assert!(s.acquire(Some("s")).await.is_ok(), "BadRequest 不应惩罚账号");
    }

    /// 2026-07-25 opus-5 事故的回归测试:上游模型级过载**绝不能**记进账号连续失败。
    ///
    /// 当时把它当 ServerError,35 秒内禁光 7 个健康号并触发全灭自愈;而禁用对**所有模型**
    /// 生效,连带 opus-4-6/sonnet-5 一起挂。单账号场景下"全灭自愈"会掩盖禁用,故这里用
    /// **两个**账号:若 Overloaded 仍计失败,a 会被真禁用而 b 健在,自愈不触发,断言即失败。
    #[tokio::test]
    async fn overloaded_does_not_penalize_account() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        for _ in 0..(max_failures() * 3) {
            s.report_failure("a", UpstreamErrorKind::Overloaded);
        }
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").expect("账号 a 应在快照里");
        assert_eq!(a.failure_count, 0, "上游没容量不是账号的错,failure_count 必须为 0");
        assert!(!a.disabled, "Overloaded 绝不能禁用账号(禁用对所有模型生效)");
    }

    /// 锁住 `spares_account_health()` 与 `report_failure` 的"不惩罚"分支一致:
    /// 前者是策略声明,后者是实现,两处分开写就可能漂移。
    #[tokio::test]
    async fn spares_account_health_matches_no_penalty_arms() {
        use UpstreamErrorKind as K;
        const ALL: &[K] = &[
            K::TokenInvalid, K::RateLimited, K::TemporarilyBlocked, K::QuotaExhausted,
            K::Network, K::ServerError, K::Overloaded, K::BadRequest,
            K::ModelNotAvailable, K::EmptyResponse, K::ContentFiltered, K::SignatureInvalid,
            K::GuardBlocked, K::Other,
        ];
        for &kind in ALL {
            // 两个号:避免单号被禁时"全灭自愈"重置计数,掩盖真实惩罚行为。
            let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
            s.report_failure("a", kind);
            let snap = s.status_snapshot();
            let a = snap.iter().find(|x| x.account_id == "a").unwrap();
            // 只有走 failure_count 分支的 kind 才会 +1;冷却/禁用类走别的字段。
            let bumped = a.failure_count > 0;
            assert!(
                !(kind.spares_account_health() && bumped),
                "{kind:?} 声明不惩罚账号,却把 failure_count 加到了 {}",
                a.failure_count
            );
        }
    }

    #[tokio::test]
    async fn update_account_preserves_runtime_state() {
        let s = sched(vec![acct("a", 4, None)]);
        s.report_failure("a", UpstreamErrorKind::ServerError);
        let mut extra = BTreeMap::new();
        extra.insert("access_token".to_string(), serde_json::json!("new"));
        let updated = Arc::new(Account {
            account_id: "a".into(),
            provider: "kiro".into(),
            max_concurrency: 4,
            disabled: false,
            created_at: 0,
            extra,
        });
        s.update_account(updated);
        let lease = s.acquire(Some("s")).await.unwrap();
        assert_eq!(lease.account.extra_str("access_token"), Some("new"));
    }

    // ───────── sync_accounts(admin 增删改免重启) ─────────

    fn acct_disabled(id: &str, disabled: bool) -> Arc<Account> {
        let mut a = (*acct(id, 2, None)).clone();
        a.disabled = disabled;
        Arc::new(a)
    }

    #[tokio::test]
    async fn sync_adds_and_removes_accounts() {
        let s = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        // 钉一个会话到 a(平局按 id,首选 a)。
        let first = s.acquire(Some("sess-pin")).await.unwrap().account_id().to_string();
        assert_eq!(first, "a");

        let out = s.sync_accounts(vec![acct("b", 2, None), acct("c", 2, None)]);
        assert_eq!((out.added, out.removed), (1, 1), "新增 c,移除 a");
        assert_eq!(s.total(), 2);
        // a 已移除:原钉 a 的会话必须改钉存活账号,不得报错。
        let next = s.acquire(Some("sess-pin")).await.unwrap().account_id().to_string();
        assert_ne!(next, "a");
        // c 可被租用。
        assert!(s.account("c").is_some());
        assert!(s.account("a").is_none());
    }

    #[tokio::test]
    async fn sync_config_disable_then_enable() {
        let s = sched(vec![acct("a", 2, None)]);
        // 配置翻转 → 禁用。
        s.sync_accounts(vec![acct_disabled("a", true)]);
        assert_eq!(s.acquire(None).await.err(), Some(AcquireError::AllDisabled));
        // 同配置重复 sync:保持禁用(不抖动)。
        s.sync_accounts(vec![acct_disabled("a", true)]);
        assert_eq!(s.acquire(None).await.err(), Some(AcquireError::AllDisabled));
        // 翻回 false → 复活。
        s.sync_accounts(vec![acct_disabled("a", false)]);
        assert!(s.acquire(None).await.is_ok());
    }

    #[tokio::test]
    async fn sync_unchanged_config_keeps_runtime_disable() {
        let s = sched(vec![acct("a", 2, None)]);
        s.report_failure("a", UpstreamErrorKind::QuotaExhausted);
        assert_eq!(s.acquire(None).await.err(), Some(AcquireError::AllDisabled));
        // 配置一直是 false → false:30s 周期 sync 不得把运行时封禁洗掉。
        s.sync_accounts(vec![acct("a", 2, None)]);
        assert_eq!(
            s.acquire(None).await.err(),
            Some(AcquireError::AllDisabled),
            "配置未翻转,运行时禁用必须保留"
        );
        // admin 显式禁用→启用一轮 = 人工复活。
        s.sync_accounts(vec![acct_disabled("a", true)]);
        s.sync_accounts(vec![acct_disabled("a", false)]);
        assert!(s.acquire(None).await.is_ok(), "显式开关翻转应清运行时禁用");
    }

    #[tokio::test]
    async fn sync_replaces_account_config_keeps_runtime() {
        let s = sched(vec![acct("a", 2, None)]);
        s.report_failure("a", UpstreamErrorKind::ServerError);
        // 换 extra(凭据轮换)+ 提并发。
        let mut newer = (*acct("a", 4, Some(7))).clone();
        newer.extra.insert("refresh_token".into(), serde_json::json!("rt-new"));
        s.sync_accounts(vec![Arc::new(newer)]);
        let got = s.account("a").unwrap();
        assert_eq!(got.extra_str("refresh_token"), Some("rt-new"));
        assert_eq!(got.max_concurrency, 4);
        // 运行态保留:failure_count 不归零(snapshot 验证)。
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        assert_eq!(a.failure_count, 1, "sync 不得清运行时失败计数");
        assert_eq!(a.priority, 7, "priority 跟随新配置");
        assert_eq!(a.max_concurrency, 4);
    }

    #[test]
    fn pending_extra_acknowledges_only_written_revision_and_keeps_config() {
        let s = sched(vec![acct("a", 1, None)]);
        let base = s.account("a").unwrap();
        s.queue_extra(&base, [("refresh_token".into(), serde_json::json!("rt-1"))].into());
        let first = s.pending_extra("a");
        let current = s.account("a").unwrap();
        s.queue_extra(&current, [("refresh_token".into(), serde_json::json!("rt-2")),
            ("sand_agent_id".into(), serde_json::json!("agent-1"))].into());
        let actual = [("refresh_token".into(), serde_json::json!("rt-1"))].into();
        s.acknowledge_extra("a", &first, &actual);
        let pending = s.pending_extra("a");
        assert_eq!(pending["refresh_token"].previous, Some(serde_json::json!("rt-1")));
        assert_eq!(pending["refresh_token"].value, Some(serde_json::json!("rt-2")));
        assert!(pending.contains_key("sand_agent_id"));
        let mut db = (*base).clone();
        db.max_concurrency = 7;
        db.extra.insert("proxy".into(), serde_json::json!("admin-proxy"));
        s.sync_accounts(vec![Arc::new(db)]);
        let got = s.account("a").unwrap();
        assert_eq!(got.extra_str("refresh_token"), Some("rt-2"));
        assert_eq!(got.extra_str("proxy"), Some("admin-proxy"));
        assert_eq!(got.max_concurrency, 7);
    }

    #[test]
    fn pending_extra_partial_ack_and_admin_conflict_do_not_erase_or_rebase_old_tokens() {
        let s = sched(vec![acct("a", 1, None)]);
        s.queue_extra(&s.account("a").unwrap(), [("refresh_token".into(), serde_json::json!("rt-1"))].into());
        let first = s.pending_extra("a");
        s.queue_extra(&s.account("a").unwrap(), [("sand_agent_id".into(), serde_json::json!("agent"))].into());
        let ordinary = s.pending_extra("a").into_iter().filter(|(key, _)| key == "sand_agent_id").collect();
        s.acknowledge_extra("a", &ordinary, &[("sand_agent_id".into(), serde_json::json!("agent"))].into());
        assert!(s.pending_extra("a").contains_key("refresh_token"));
        assert_eq!(
            s.account("a").unwrap().extra_str("refresh_token"),
            Some("rt-1"),
            "仅确认普通字段时，DB 仍停留在待写 refresh_token 的旧基准不得误判为外部换绑并擦除内存新 RT"
        );
        s.queue_extra(&s.account("a").unwrap(), [("refresh_token".into(), serde_json::json!("rt-2"))].into());
        s.acknowledge_extra("a", &first, &[("refresh_token".into(), serde_json::json!("rt-admin"))].into());
        assert_eq!(s.account("a").unwrap().extra_str("refresh_token"), Some("rt-admin"));
        assert!(!s.is_extra_dirty("a"), "冲突不能重设基准让下一次 flush 覆盖管理员凭据");
        // 部分确认普通字段期间若 DB 根凭据确实被外部改写成第三值（偏离 pending.previous），仍必须立即吸收并清待写。
        s.queue_extra(&s.account("a").unwrap(), [("refresh_token".into(), serde_json::json!("rt-local"))].into());
        s.queue_extra(&s.account("a").unwrap(), [("sand_agent_id".into(), serde_json::json!("agent-2"))].into());
        let ordinary2 = s.pending_extra("a").into_iter().filter(|(key, _)| key == "sand_agent_id").collect();
        let rotated = s.acknowledge_extra(
            "a",
            &ordinary2,
            &[
                ("sand_agent_id".into(), serde_json::json!("agent-2")),
                ("refresh_token".into(), serde_json::json!("rt-admin-2")),
            ]
            .into(),
        );
        assert!(rotated, "部分确认期间 DB 根凭据变成第三值必须判定外部换绑");
        assert_eq!(s.account("a").unwrap().extra_str("refresh_token"), Some("rt-admin-2"));
        assert!(!s.pending_extra("a").contains_key("refresh_token"));
    }

    #[test]
    fn pending_extra_rejects_snapshot_read_before_successful_rotation() {
        let s = sched(vec![acct("a", 1, None)]);
        let versions = s.extra_revisions();
        let snapshot = s.account("a").unwrap();
        s.queue_extra(&snapshot, [("refresh_token".into(), serde_json::json!("rt-new"))].into());
        let written = s.pending_extra("a");
        let actual = s.account("a").unwrap().extra.clone();
        s.acknowledge_extra("a", &written, &actual);
        assert!(!s.is_extra_dirty("a"));
        s.sync_accounts_since(vec![snapshot], &versions);
        assert_eq!(s.account("a").unwrap().extra_str("refresh_token"), Some("rt-new"));
    }

    #[tokio::test]
    async fn sync_skips_extra_overwrite_when_dirty() {
        let s = sched(vec![acct("a", 1, None)]);
        // 刷新成功但回写 DB 失败:内存进新 token + 置脏。
        let mut refreshed = (*acct("a", 1, None)).clone();
        refreshed.extra.insert("refresh_token".into(), serde_json::json!("rt-new"));
        s.queue_extra(&s.account("a").unwrap(), refreshed.extra);

        // DB 里还是旧 token:sync 不得把内存洗回去。
        let mut stale = (*acct("a", 1, None)).clone();
        stale.extra.insert("refresh_token".into(), serde_json::json!("rt-stale"));
        s.sync_accounts(vec![Arc::new(stale.clone())]);
        assert_eq!(
            s.account("a").unwrap().extra_str("refresh_token"),
            Some("rt-new"),
            "脏标记期间 sync 不得用 DB 旧值覆盖内存新 token"
        );
        assert_eq!(s.dirty_accounts().len(), 1);

        // 持久化成功 → 清脏,之后 sync 恢复正常覆盖。
        let pending = s.pending_extra("a");
        s.acknowledge_extra("a", &pending, &s.account("a").unwrap().extra);
        s.sync_accounts(vec![Arc::new(stale)]);
        assert_eq!(s.account("a").unwrap().extra_str("refresh_token"), Some("rt-stale"));
    }

    // ───────── 模型能力过滤(acquire_where) ─────────

    /// 标了 subscription_title 的账号(模型过滤测试用)。
    fn acct_sub(id: &str, concurrency: u32, title: &str) -> Arc<Account> {
        let mut a = (*acct(id, concurrency, None)).clone();
        a.extra
            .insert("subscription_title".into(), serde_json::json!(title));
        Arc::new(a)
    }

    /// 模拟 KiroProvider::account_supports_model 的 opus 过滤谓词。
    fn opus_pred(a: &Account) -> bool {
        a.extra_str("subscription_title")
            .map(|t| !t.to_uppercase().contains("FREE"))
            .unwrap_or(true)
    }

    #[tokio::test]
    async fn acquire_where_skips_unsupported_accounts() {
        // FREE 号 id 字典序更靠前(无过滤时会先选中),验证谓词真正生效。
        let s = sched(vec![acct_sub("a-free", 4, "KIRO FREE"), acct_sub("b-pro", 4, "KIRO PRO")]);
        for sess in ["s1", "s2", "s3"] {
            let lease = s.acquire_where(Some(sess), opus_pred).await.unwrap();
            assert_eq!(lease.account_id(), "b-pro", "FREE 号绝不能被 opus 请求选中");
        }
    }

    #[tokio::test]
    async fn acquire_where_no_capable_account_errors_distinctly() {
        let s = sched(vec![acct_sub("a-free", 4, "KIRO FREE")]);
        assert_eq!(
            s.acquire_where(Some("s"), opus_pred).await.err(),
            Some(AcquireError::NoModelSupport),
            "全 FREE 请求 opus 应报 NoModelSupport,而非 AllDisabled"
        );
        // 非过滤请求(如 sonnet)照常可用。
        assert!(s.acquire(Some("s")).await.is_ok());
    }

    #[tokio::test]
    async fn affinity_primary_unsupported_promotes_capable() {
        let s = sched(vec![acct_sub("a-free", 4, "KIRO FREE"), acct_sub("b-pro", 4, "KIRO PRO")]);
        // 无过滤的请求把会话钉到 FREE 号(字典序先选 a-free)。
        let first = s.acquire(Some("mix")).await.unwrap().account_id().to_string();
        assert_eq!(first, "a-free");
        // 同会话来了 opus 请求:primary 不支持 → 改选 PRO 并当场转正。
        let second = s
            .acquire_where(Some("mix"), opus_pred)
            .await
            .unwrap()
            .account_id()
            .to_string();
        assert_eq!(second, "b-pro");
        // 转正后,后续非 opus 请求也钉在新 primary(落在哪认哪)。
        let third = s.acquire(Some("mix")).await.unwrap().account_id().to_string();
        assert_eq!(third, "b-pro");
    }

    #[tokio::test]
    async fn busy_supported_account_waits_instead_of_falling_to_unsupported() {
        // PRO 号并发 1 且被占满;FREE 号空闲。opus 请求必须等 PRO 释放,绝不落到 FREE。
        let s = sched(vec![acct_sub("a-free", 4, "KIRO FREE"), acct_sub("b-pro", 1, "KIRO PRO")]);
        let hold = s.acquire_where(Some("s1"), opus_pred).await.unwrap();
        assert_eq!(hold.account_id(), "b-pro");
        // 占满时 acquire_where 应进入 busy-wait(而非立刻落到 FREE),释放后拿到 PRO。
        let acquire_fut = s.acquire_where(Some("s2"), opus_pred);
        tokio::pin!(acquire_fut);
        // 先让它跑一小会(进入 busy-wait 循环),确认未错误落到 FREE。
        tokio::select! {
            r = &mut acquire_fut => {
                panic!("PRO 占满时不应立刻成功(更不能落 FREE):{:?}", r.map(|l| l.account_id().to_string()));
            }
            _ = tokio::time::sleep(Duration::from_millis(30)) => {}
        }
        drop(hold); // 释放 PRO 并发
        let got = acquire_fut.await.unwrap();
        assert_eq!(got.account_id(), "b-pro", "释放后应拿到 PRO,而非 FREE");
    }

    #[tokio::test]
    async fn self_heal_respects_model_filter() {
        // a-free 连续失败禁用,b-pro 额度耗尽:opus 请求不得顺手复活无关的 FREE 失败号。
        let s = sched(vec![acct_sub("a-free", 2, "KIRO FREE"), acct_sub("b-pro", 2, "KIRO PRO")]);
        for _ in 0..max_failures() {
            s.report_failure("a-free", UpstreamErrorKind::ServerError);
        }
        s.report_failure("b-pro", UpstreamErrorKind::QuotaExhausted);
        assert_eq!(
            s.acquire_where(Some("s"), opus_pred).await.err(),
            Some(AcquireError::AllDisabled)
        );
        let snap = s.status_snapshot();
        let a = snap.iter().find(|x| x.account_id == "a-free").unwrap();
        assert!(a.disabled, "opus 请求不应复活不支持 opus 的失败号");
        // 无过滤(如 sonnet)请求才触发对它的全灭自愈。
        assert!(s.acquire(Some("s2")).await.is_ok());
    }

    #[tokio::test]
    async fn single_account_low_max_failures_heals_then_acquires() {
        // max_failures=1 的极端配置:一次失败即禁用;acquire 的尝试预算与其解耦,
        // 自愈后必须还有机会重选(否则恒报 AllBusy)。
        let cfg = SchedulerConfig { max_failures: 1, ..SchedulerConfig::default() };
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::ServerError);
        let got = s.acquire(None).await;
        assert!(got.is_ok(), "全灭自愈后应能租到刚恢复的账号: {:?}", got.err());
    }

    #[tokio::test]
    async fn update_tuning_changes_empty_threshold_live() {
        // EmptyResponse 是冷却类(不被全灭自愈复活),可在单账号上直接观测。
        // 默认阈值 3:一次 empty 不冷却。热更阈值到 1 后:首个 empty 即冷却。
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &SchedulerConfig::default());
        s.report_failure("a", UpstreamErrorKind::EmptyResponse);
        assert!(s.acquire(None).await.is_ok(), "默认阈值 3:单个 empty 不应冷却");
        s.update_tuning(&SchedulerConfig {
            empty_response_threshold: 1,
            ..SchedulerConfig::default()
        });
        s.report_failure("a", UpstreamErrorKind::EmptyResponse);
        assert_eq!(
            s.acquire(None).await.err(),
            Some(AcquireError::AllDisabled),
            "热更阈值到 1 后,再来一个 empty 即应冷却禁用"
        );
    }

    // ───────── reset_account / merge_extra ─────────

    #[tokio::test]
    async fn reset_account_revives_runtime_disable() {
        let s = sched(vec![acct("a", 2, None)]);
        s.report_failure("a", UpstreamErrorKind::QuotaExhausted);
        assert_eq!(s.acquire(None).await.err(), Some(AcquireError::AllDisabled));
        assert!(s.reset_account("a"));
        assert!(s.acquire(None).await.is_ok(), "reset 后应立即回到选号池");
        assert!(!s.reset_account("ghost"), "不存在的账号返回 false");
    }

    #[tokio::test]
    async fn reset_account_keeps_config_disable() {
        let s = sched(vec![acct_disabled("a", true)]);
        assert!(s.reset_account("a"));
        assert_eq!(
            s.acquire(None).await.err(),
            Some(AcquireError::AllDisabled),
            "配置层禁用不被 reset 解除(显式运营意图,走 PATCH disabled=false)"
        );
    }

    #[tokio::test]
    async fn merge_extra_updates_single_field_in_place() {
        let s = sched(vec![acct("a", 2, None)]);
        assert!(s.merge_extra("a", "subscription_title", serde_json::json!("KIRO PRO")));
        assert_eq!(
            s.account("a").unwrap().extra_str("subscription_title"),
            Some("KIRO PRO")
        );
        // 等值合并返回 false(调用方据此跳过持久化)。
        assert!(!s.merge_extra("a", "subscription_title", serde_json::json!("KIRO PRO")));
        // 不影响其它字段与运行态。
        s.report_failure("a", UpstreamErrorKind::ServerError);
        assert!(s.merge_extra("a", "subscription_title", serde_json::json!("KIRO POWER")));
        let snap = s.status_snapshot();
        assert_eq!(snap[0].failure_count, 1, "merge_extra 不得动运行态");
        assert!(!s.merge_extra("ghost", "k", serde_json::json!(1)));
    }

    // ───────── 配置注入(Tuning) ─────────

    #[tokio::test]
    async fn custom_empty_threshold_from_config() {
        let cfg = SchedulerConfig {
            empty_response_threshold: 1,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![acct("a", 2, None)], &cfg);
        s.report_failure("a", UpstreamErrorKind::EmptyResponse);
        assert_eq!(
            s.acquire(None).await.err(),
            Some(AcquireError::AllDisabled),
            "阈值 1:首个 empty 即应冷却"
        );
    }

    // ───────── status_snapshot ─────────

    #[tokio::test]
    async fn status_snapshot_reflects_runtime_states() {
        let s = sched(vec![acct("a", 2, None), acct("b", 1, None)]);
        s.report_failure("a", UpstreamErrorKind::RateLimited);

        let snap = s.status_snapshot();
        assert_eq!(snap.len(), 2);
        let a = snap.iter().find(|x| x.account_id == "a").unwrap();
        assert!(a.disabled);
        assert_eq!(a.reason, "rate_limited");
        assert!(a.cooldown_remaining_secs > 0 && a.cooldown_remaining_secs <= 300);
        let b = snap.iter().find(|x| x.account_id == "b").unwrap();
        assert!(!b.disabled);
        assert_eq!(b.reason, "");
        assert_eq!(b.available_permits, 1);
        assert_eq!(b.max_concurrency, 1);

        // 在途租约要反映到 available_permits。
        let _lease = s.acquire(None).await.unwrap(); // a 禁用 → 租到 b
        let snap = s.status_snapshot();
        let b = snap.iter().find(|x| x.account_id == "b").unwrap();
        assert_eq!(b.available_permits, 0, "持有租约期间并发槽占用");
    }
    // ───────── 按分组的成员视图(账号↔分组 N:M) ─────────

    /// 造一张视图:`(account_id, 组内优先级)` 列表。组名固定 "T"(默认无分组暖机策略,
    /// 走全局口径;需要策略语义的测试自行构造 GroupView)。
    fn view(pairs: &[(&str, i64)]) -> GroupView {
        GroupView::new("T", pairs.iter().map(|(id, p)| ((*id).to_string(), *p)).collect())
    }

    /// **「重构不改变现有分组行为」的机械证明**:同一批号、同一串会话,带 `None` 视图与
    /// 走老路径 `acquire_where` 必须选出**完全相同**的账号序列。
    #[tokio::test]
    async fn view_none_matches_acquire_where_exactly() {
        let mk = || sched(vec![acct("a", 2, Some(0)), acct("b", 2, Some(0)), acct("c", 2, Some(100))]);
        let (old, new) = (mk(), mk());
        let (mut seq_old, mut seq_new) = (Vec::new(), Vec::new());
        for i in 0..12 {
            let sess = format!("s{}", i % 5);
            seq_old.push(old.acquire_where(Some(&sess), |_| true).await.unwrap().account_id().to_string());
            seq_new
                .push(new.acquire_in_group(Some(&sess), |_| true, None, true).await.unwrap().account_id().to_string());
        }
        assert_eq!(seq_old, seq_new, "view=None 必须与老路径逐个选号完全一致");
    }

    /// 非成员对本组**不存在**。反向断言证明那个号本来是首选 —— 否则「没选中它」
    /// 可能只是测试构造得巧,而非成员过滤真的起作用。
    #[tokio::test]
    async fn account_not_in_group_is_invisible() {
        // 主力号 id 字典序靠前且优先级更高:无视图时必被首选。
        let s = sched(vec![acct("a-main", 4, Some(0)), acct("b-backup", 4, Some(100))]);
        let only_backup = view(&[("b-backup", 0)]);
        for i in 0..6 {
            let lease = s
                .acquire_in_group(Some(&format!("s{i}")), |_| true, Some(&only_backup), true)
                .await
                .unwrap();
            assert_eq!(lease.account_id(), "b-backup", "不在成员集里的号绝不能被选中");
        }
        assert_eq!(
            s.acquire(Some("normal")).await.unwrap().account_id(),
            "a-main",
            "反向:无视图的请求本来就该首选主力号"
        );
    }

    /// **本次重构的核心能力**:同一个号在两个组里可以排到不同的层。
    /// 旧模型 priority 挂在账号上,所有组共用一套排序,这条根本表达不了。
    #[tokio::test]
    async fn same_account_ranks_differently_per_group() {
        let s = sched(vec![acct("power", 4, Some(0)), acct("promax", 4, Some(100))]);
        // 正常组:主力优先。低价组:小号优先、主力号当兜底。
        let normal = view(&[("power", 0), ("promax", 100)]);
        let low = view(&[("promax", 0), ("power", 100)]);
        assert_eq!(
            s.acquire_in_group(Some("n1"), |_| true, Some(&normal), true).await.unwrap().account_id(),
            "power"
        );
        assert_eq!(
            s.acquire_in_group(Some("l1"), |_| true, Some(&low), true).await.unwrap().account_id(),
            "promax",
            "同一个号在低价组必须排到主力号前面"
        );
    }

    /// **2026-07-27 事故的反面**:低价组的小号压满/冷却后应当**溢出**到主力号,
    /// 而不是硬报错。旧模型只能硬报错(档位区间把主力号完全挡在外面)。
    #[tokio::test]
    async fn low_tier_group_spills_to_mainstay_when_saturated() {
        let s = sched(vec![acct("power", 4, Some(0)), acct("promax", 4, Some(100))]);
        let low = view(&[("promax", 0), ("power", 100)]);
        // 小号冷却 → 本组仍有兜底层(主力号),必须溢出过去而不是 503。
        s.report_failure("promax", UpstreamErrorKind::RateLimited);
        let lease = s.acquire_in_group(Some("s"), |_| true, Some(&low), true).await.unwrap();
        assert_eq!(lease.account_id(), "power", "小号不可用时必须溢出到组内下一层");

        // 反向:组里**只有**小号时,没有下一层可溢出 → 报可重试的错,绝不越界取非成员。
        let only_low = view(&[("promax", 0)]);
        assert!(
            s.acquire_in_group(Some("s2"), |_| true, Some(&only_low), true).await.is_err(),
            "组里没有别的成员时不得偷偷用非成员的号"
        );
    }

    /// 组里一个成员都没有(或成员都不支持该模型)→ `GroupEmpty`(503,运维加条边就好),
    /// **绝不能**是 `NoModelSupport`(400,客户端不重试,且提示"换模型"完全误导)。
    #[tokio::test]
    async fn group_empty_is_never_no_model_support() {
        let s = sched(vec![acct("a", 4, Some(0))]);
        let empty = view(&[]);
        let e = s.acquire_in_group(Some("s"), |_| true, Some(&empty), true).await.err();
        assert_eq!(e, Some(AcquireError::GroupEmpty));
        assert_ne!(e, Some(AcquireError::NoModelSupport), "组没配号不是订阅能力问题");

        // 反向:真的没号支持该模型时,语义不能被视图改写。
        let s2 = sched(vec![acct_sub("a-free", 4, "KIRO FREE")]);
        assert_eq!(
            s2.acquire_in_group(Some("s"), opus_pred, None, true).await.err(),
            Some(AcquireError::NoModelSupport),
            "全 FREE 请求 opus 仍应是 NoModelSupport"
        );
    }

    /// 自愈必须**按视图收窄**:低价组一次全灭,不得把别的组刚合法禁用的号一起复活
    /// 并清零失败计数 —— 那会让连续失败保护对所有组一起失效。
    #[tokio::test]
    async fn heal_is_scoped_to_group_members() {
        let s = sched(vec![acct("mine", 4, Some(0)), acct("theirs", 4, Some(0))]);
        // 两个号都因连续失败被禁用。
        for _ in 0..10 {
            s.report_failure("mine", UpstreamErrorKind::ServerError);
            s.report_failure("theirs", UpstreamErrorKind::ServerError);
        }
        // 前提用快照断言:**不能**用 acquire(None) —— 那本身就是全量视图,
        // 会当场触发自愈把两个号都救活,前提就被自己的探测破坏了。
        let disabled = |s: &AccountScheduler, id: &str| {
            s.status_snapshot().iter().find(|a| a.account_id == id).map(|a| a.disabled)
        };
        assert_eq!((disabled(&s, "mine"), disabled(&s, "theirs")), (Some(true), Some(true)));

        // 只含 mine 的组发起请求 → 自愈只该复活 mine。
        let only_mine = view(&[("mine", 0)]);
        let lease = s.acquire_in_group(Some("s"), |_| true, Some(&only_mine), true).await.unwrap();
        assert_eq!(lease.account_id(), "mine", "本组成员应被自愈复活");
        drop(lease);
        assert_eq!(disabled(&s, "theirs"), Some(true), "别的组的号绝不能被顺手复活");

        // 此刻 mine 已healthy → **全池不再告罄** → 自愈闸门关闭,theirs 组拿不到自愈。
        // 这是刻意的:自愈是"等价重启"的最后手段,只能由全池告罄触发。否则一个只含单个
        // 坏号的小组每个请求都能触发一次自愈,该号被反复复活,连续失败保护对它彻底失效
        // (对抗审查 Skeptic#4)。
        let only_theirs = view(&[("theirs", 0)]);
        assert_eq!(
            s.acquire_in_group(Some("s2"), |_| true, Some(&only_theirs), true).await.err(),
            Some(AcquireError::AllDisabled),
            "池里还有健康号时,小组不得靠自愈把自己的坏号捞回来"
        );
    }

    /// 自愈闸门:**全池告罄**才允许自愈。小组视图为空但池里仍有健康号时,绝不触发 ——
    /// 否则连续失败保护会被"每请求自愈一次"架空。
    #[tokio::test]
    async fn heal_requires_whole_pool_exhausted() {
        let s = sched(vec![acct("bad", 4, Some(0)), acct("good", 4, Some(0))]);
        for _ in 0..10 {
            s.report_failure("bad", UpstreamErrorKind::ServerError);
        }
        let only_bad = view(&[("bad", 0)]);
        assert_eq!(
            s.acquire_in_group(Some("s"), |_| true, Some(&only_bad), true).await.err(),
            Some(AcquireError::AllDisabled),
            "池里 good 还健康,只含坏号的小组不得触发自愈"
        );
        // 反向:池子真的全灭时,自愈照常兜底(保护不是永久锁死)。
        for _ in 0..10 {
            s.report_failure("good", UpstreamErrorKind::ServerError);
        }
        assert!(
            s.acquire_in_group(Some("s2"), |_| true, Some(&only_bad), true).await.is_ok(),
            "全池告罄时自愈必须仍然生效"
        );
    }

    /// **已知且刻意保留的耦合**(对抗审查 Skeptic#5):`last_selected_at` 挂在账号上、
    /// 全 worker 共享,所以两个组若共享同一层里的号,一个组选走它会改变另一个组在**同层内**
    /// 的轮转顺序。
    ///
    /// 保留而不修的理由:分层(哪一层可见、先用哪层)才是隔离语义,已由成员边严格保证;
    /// 而层内 LRU 只影响"同层里先用谁",不影响可见性、不影响溢出顺序、不会让流量落到
    /// 非成员上。要做到层内 LRU 也按组独立,得给每个组维护一份 last_selected_at ——
    /// 那会让"同一个号被多个组用"的负载统计彼此看不见,反而更容易把号打爆。
    #[tokio::test]
    async fn shared_account_lru_is_coupled_across_groups_by_design() {
        let s = sched(vec![acct("a", 4, Some(0)), acct("b", 4, Some(0))]);
        let big = view(&[("a", 0), ("b", 0)]);
        let small = view(&[("a", 0)]);
        // 先让 small 组用掉 a(平局时 tiered_lru 按 id 选,首选就是 a)。
        let first = s.acquire_in_group(None, |_| true, Some(&small), true).await.unwrap();
        assert_eq!(first.account_id(), "a");
        drop(first);
        // big 组的首个请求因此改选 b —— 这是共享 LRU 的直接后果,不是 bug。
        let next = s.acquire_in_group(None, |_| true, Some(&big), true).await.unwrap();
        assert_eq!(next.account_id(), "b", "同层共享号的 LRU 是跨组耦合的(已知取舍)");
    }

    /// 隔离语义的真正保证:低价组的流量**不会让正常组选到非成员**,也不会改变正常组
    /// 的分层顺序(哪一层先用)。层内先用谁的耦合见上一条测试。
    #[tokio::test]
    async fn group_selection_keeps_lru_cursor_stable() {
        let mk = || sched(vec![acct("a", 4, Some(0)), acct("b", 4, Some(0)), acct("c", 4, Some(100))]);
        let (base, mixed) = (mk(), mk());
        let low = view(&[("c", 0)]);
        let mut seq_base = Vec::new();
        let mut seq_mixed = Vec::new();
        for i in 0..8 {
            let sess = format!("n{i}");
            seq_base.push(base.acquire(Some(&sess)).await.unwrap().account_id().to_string());
            // 每轮先让低价组打一次(只会落到 c),再让正常请求打一次。
            let _ = mixed.acquire_in_group(Some(&format!("l{i}")), |_| true, Some(&low), true).await.unwrap();
            seq_mixed.push(mixed.acquire(Some(&sess)).await.unwrap().account_id().to_string());
        }
        assert_eq!(seq_base, seq_mixed, "低价组的流量不得改变正常请求的轮转顺序");
    }

    /// `GroupEmpty` 的文案必须能与 `NoModelSupport` 区分(运维看日志要能分辨)。
    #[test]
    fn acquire_error_display_distinguishes_group_empty() {
        let t = AcquireError::GroupEmpty.to_string();
        assert!(!t.is_empty());
        assert_ne!(t, AcquireError::NoModelSupport.to_string());
    }

    // ───── upstream_cut 软冷却(draining)─────

    /// 以**当前代际**在窗口内连报 `n` 次 cut(默认口径:600s 窗 / 阈值 2 / 1500s 冷却)。
    fn report_cuts(s: &AccountScheduler, id: &str, n: u32) {
        let epoch = s.current_cut_epoch(id);
        let now = Instant::now();
        for _ in 0..n {
            s.report_upstream_cut_at(id, epoch, now, Duration::from_secs(600), 2, Duration::from_secs(1500));
        }
    }

    #[test]
    fn upstream_cut_below_threshold_not_draining() {
        let s = sched(vec![acct("a", 1, Some(100))]);
        report_cuts(&s, "a", 1);
        assert!(!s.is_draining("a"), "未达阈值不进软冷却");
    }

    #[test]
    fn upstream_cut_threshold_triggers_drain() {
        let s = sched(vec![acct("a", 1, Some(100))]);
        report_cuts(&s, "a", 2);
        assert!(s.is_draining("a"), "窗口内达阈值应进软冷却");
    }

    #[test]
    fn upstream_cut_window_expiry_does_not_accumulate() {
        let s = sched(vec![acct("a", 1, Some(100))]);
        let epoch = s.current_cut_epoch("a");
        let t0 = Instant::now();
        let window = Duration::from_secs(600);
        s.report_upstream_cut_at("a", epoch, t0, window, 2, Duration::from_secs(1500));
        // 第二次已在窗口外:第一次被剪掉,窗口内只剩 1 次 → 不触发。
        s.report_upstream_cut_at(
            "a",
            epoch,
            t0 + window + Duration::from_secs(1),
            window,
            2,
            Duration::from_secs(1500),
        );
        assert!(!s.is_draining("a"), "窗口外的 cut 不得累计");
    }

    #[test]
    fn upstream_cut_stale_epoch_is_dropped() {
        let s = sched(vec![acct("a", 1, Some(100))]);
        let epoch = s.current_cut_epoch("a");
        let now = Instant::now();
        // 代际不符:报多少次都丢弃。
        for _ in 0..3 {
            s.report_upstream_cut_at("a", epoch + 1000, now, Duration::from_secs(600), 2, Duration::from_secs(1500));
        }
        assert!(!s.is_draining("a"), "代际不符的上报必须丢弃");
        // reset 换发新代际并清空冷却态;旧代际的迟到上报继续被丢弃。
        assert!(s.reset_account("a"));
        let new_epoch = s.current_cut_epoch("a");
        assert_ne!(epoch, new_epoch, "reset 必须换发软冷却代际");
        for _ in 0..2 {
            s.report_upstream_cut_at("a", epoch, now, Duration::from_secs(600), 2, Duration::from_secs(1500));
        }
        assert!(!s.is_draining("a"), "reset 后旧代际上报不得生效");
        // 新代际正常累计。
        report_cuts(&s, "a", 2);
        assert!(s.is_draining("a"));
    }

    #[tokio::test]
    async fn draining_new_session_prefers_normal_account() {
        let s = sched(vec![acct("a", 1, Some(100)), acct("b", 1, Some(100))]);
        report_cuts(&s, "a", 2);
        let lease = s.acquire(None).await.unwrap();
        assert_eq!(lease.account_id(), "b", "无亲和新会话优先 normal 号");
    }

    #[tokio::test]
    async fn draining_fail_open_when_normal_empty() {
        let s = sched(vec![acct("a", 1, Some(100))]);
        report_cuts(&s, "a", 2);
        let lease = s.acquire(None).await.unwrap();
        assert_eq!(lease.account_id(), "a", "normal 全空 fail-open:draining 仍服务,不全池 503");
    }

    #[tokio::test]
    async fn draining_keeps_existing_affinity_sticky() {
        let s = sched(vec![acct("a", 1, Some(100)), acct("b", 1, Some(100))]);
        // 先把会话钉到 a(同层 LRU 平局按 id 序,"a" < "b")。
        let l1 = s.acquire(Some("s")).await.unwrap();
        assert_eq!(l1.account_id(), "a");
        drop(l1);
        report_cuts(&s, "a", 2);
        let l2 = s.acquire(Some("s")).await.unwrap();
        assert_eq!(l2.account_id(), "a", "已有亲和:primary draining 也保持粘着");
    }

    #[tokio::test]
    async fn draining_does_not_bypass_disabled_gate() {
        // a 配置禁用 + draining:fail-open 也不得复活禁用号(draining 不绕过任何既有闸门)。
        let s = sched(vec![acct_disabled("a", true), acct("b", 1, Some(100))]);
        report_cuts(&s, "a", 2);
        let lease = s.acquire(None).await.unwrap();
        assert_eq!(lease.account_id(), "b");
    }

    #[tokio::test]
    async fn draining_still_respects_rpm_gate() {
        // 两个号都 draining;a 的 RPM 打满后,fail-open 也不得再选它。
        let s = sched(vec![racct("a", 2, 100, 1), acct("b", 2, Some(100))]);
        report_cuts(&s, "a", 2);
        report_cuts(&s, "b", 2);
        // 全部 draining → fail-open;同层 LRU 平局按 id → a(消耗 a 唯一一格 RPM)。
        let l1 = s.acquire(None).await.unwrap();
        assert_eq!(l1.account_id(), "a");
        drop(l1);
        let l2 = s.acquire(None).await.unwrap();
        assert_eq!(l2.account_id(), "b", "RPM 打满的 draining 号不得被 fail-open 选中");
    }

    // ================= 最优控制调度器(代价指数) =================

    /// 测试用分类器:id 以 `ent` 开头的算企业号。
    fn ci_class(a: &Account) -> PriceClass {
        if a.account_id.starts_with("ent") {
            PriceClass::Enterprise
        } else {
            PriceClass::Personal
        }
    }

    /// 具备能力、算法 = cost_index 的调度器。默认关掉起跑间隔,需要它的用例自己开。
    fn ci_sched_with(accounts: Vec<Arc<Account>>, tweak: impl FnOnce(&mut SchedulerConfig)) -> AccountScheduler {
        let mut cfg = SchedulerConfig {
            cost_index_start_spacing_ms: 0,
            ..SchedulerConfig::default()
        };
        tweak(&mut cfg);
        AccountScheduler::new(accounts, &cfg).with_cost_index(ci_class)
    }

    fn ci_sched(accounts: Vec<Arc<Account>>) -> AccountScheduler {
        ci_sched_with(accounts, |_| {})
    }

    fn hints(pin: &str, x: u64) -> PickHints<'_> {
        PickHints {
            pin_key: Some(pin),
            input_tokens_est: x,
            ci_wait_deadline: None,
            preferred_os: None,
            tenant_key: None,
            disable_whole_pool_heal: false,
        }
    }

    /// 把耗时中位数估计压到约 1 秒(让「并发满要等多久」可预期)。
    fn ci_fast_dmed(s: &AccountScheduler) {
        let mut st = s.ci.lock();
        for _ in 0..200 {
            st.note_duration(Duration::from_secs(1));
        }
    }

    fn ci_pick(s: &AccountScheduler, h: &PickHints<'_>, immediate_only: bool) -> CiPick {
        s.select_ci(h, &|_| true, None, Instant::now(), immediate_only)
    }

    #[test]
    fn ci_plain_new_is_legacy_and_capability_is_opt_in() {
        let legacy = sched(vec![acct("a", 1, None)]);
        assert!(!legacy.cost_index_capable());
        assert!(!legacy.cost_index_active(), "默认配置是 cost_index,但没有能力就恒走旧版");
        assert_eq!(legacy.active_algorithm(), "affinity");
        let s = ci_sched(vec![acct("a", 1, None)]);
        assert!(s.cost_index_active());
        assert_eq!(s.active_algorithm(), "cost_index");
        // 热切换回旧版、再切回来。
        s.update_tuning(&SchedulerConfig {
            scheduler_algorithm: SchedulerAlgorithm::Affinity,
            ..SchedulerConfig::default()
        });
        assert!(!s.cost_index_active());
        assert!(s.cost_index_capable(), "切到旧版不丢能力(热度表照常维护)");
        s.update_tuning(&SchedulerConfig::default());
        assert!(s.cost_index_active());
    }

    #[tokio::test]
    async fn ci_warm_thread_sticks_and_new_thread_takes_top_tier() {
        let s = ci_sched(vec![acct("a", 2, Some(0)), acct("b", 2, Some(0)), acct("c", 2, Some(100))]);
        let l1 = s.acquire_with_hints(None, &hints("t1", 100_000), |_| true, None, true, None).await.unwrap();
        let first = l1.account_id().to_string();
        assert_ne!(first, "c", "冷号只从最优先层挑");
        assert_eq!(l1.pin_key.as_deref(), Some("t1"));
        s.note_thread_usage(&l1, Some(100_000), true);
        drop(l1);
        // 同线程回到热号(即便另一个同层号更「久未用」)。
        for _ in 0..3 {
            let l = s.acquire_with_hints(None, &hints("t1", 100_000), |_| true, None, true, None).await.unwrap();
            assert_eq!(l.account_id(), first, "热线程应粘在原号");
            s.note_thread_usage(&l, Some(110_000), true);
        }
        // 新线程去同层另一个号(LRU)。
        let l2 = s.acquire_with_hints(None, &hints("t2", 100_000), |_| true, None, true, None).await.unwrap();
        assert_ne!(l2.account_id(), first);
        assert_ne!(l2.account_id(), "c");
        let st = s.queue_stats();
        assert_eq!(st.ci_decisions, 5);
        assert_eq!(st.ci_warm, 3);
        assert_eq!(st.ci_cold_new, 2);
        assert_eq!(st.ci_cold_move, 0);
    }

    #[test]
    fn ci_busy_warm_account_big_context_waits_small_context_moves() {
        let s = ci_sched(vec![acct("a", 1, None), acct("b", 1, None)]);
        ci_fast_dmed(&s);
        let held = s.try_lease("a").unwrap(); // a 的唯一并发位被占着
        {
            let now = Instant::now();
            s.ci.lock().touch("t1", "a", now, None, now);
        }
        // 40 万上下文:冷启动多花约 3.4 积分,远大于等约 1 秒 → 等热号。
        match ci_pick(&s, &hints("t1", 400_000), false) {
            CiPick::Wait(d, _) => assert!(d <= ci::WAIT_SLICE && !d.is_zero()),
            _ => panic!("大上下文应等热号"),
        }
        // 3 万上下文:冷启动只多花约 0.26 积分 → 直接去空闲的冷号。
        match ci_pick(&s, &hints("t1", 30_000), false) {
            CiPick::Lease(l) => assert_eq!(l.account_id(), "b"),
            _ => panic!("小上下文应立刻换冷号"),
        }
        assert_eq!(s.queue_stats().ci_cold_move, 1, "有热号仍换冷号计入 cold_move");
        drop(held);
    }

    /// 回归(2026-10-03 生产):线程过了缓存 TTL 就被当成新线程,平局规则(最久未选)反而
    /// 避开它刚用过的号。现在过了 TTL 仍回「老家」(热度约 0.2–0.58),并计入 ci_stale。
    #[test]
    fn ci_stale_thread_returns_home_instead_of_least_recently_used() {
        let s = ci_sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        {
            let now = Instant::now();
            s.ci.lock().touch("t1", "a", now, Some(200_000), now);
            s.ci.lock().age_for_test(Duration::from_secs(400));
            // a 刚被别的线程选过,b 从没被选过:旧逻辑会按 LRU 去 b。
            s.entries.lock().get_mut("a").unwrap().last_selected_at = Some(now);
        }
        let CiPick::Lease(l) = ci_pick(&s, &hints("t1", 200_000), false) else { panic!("应能立刻领号") };
        assert_eq!(l.account_id(), "a", "过了 TTL 仍应回原号");
        let st = s.queue_stats();
        assert_eq!((st.ci_stale, st.ci_warm, st.ci_cold_new, st.ci_cold_move), (1, 0, 0, 0));
    }

    /// 2026-10-20 生产回归:线程热在**低优层**、高优层有空位时,必须一轮就迁到高优层
    /// 并**留住**。改前它每 30 分钟(记忆时长)才被强制迁一次,迁完下一轮又被企业号
    /// 3 倍单价弹回低优层 —— 生产上一个 rank=0 的 POWER 企业号(20 并发只占 2 个)
    /// 因此只拿到 8% 流量。
    #[test]
    fn ci_strict_tier_pulls_warm_thread_off_worse_layer_and_keeps_it() {
        // ent* = 企业号(单价 3 倍)且挂最高层;low = 个人号挂兜底层。
        let s = ci_sched(vec![acct("ent-top", 20, Some(0)), acct("low", 2, Some(100))]);
        let now = Instant::now();
        s.ci.lock().touch("t1", "low", now, Some(300_000), now);
        let CiPick::Lease(l) = ci_pick(&s, &hints("t1", 300_000), false) else {
            panic!("高优层有空位,应能立刻领号")
        };
        assert_eq!(l.account_id(), "ent-top", "高优层有空位 → 把热线程迁上来");
        drop(l);
        // 迁上来之后要留住:接下来每轮都在 ent-top 上跑过(热),仍不该被弹回 low。
        for round in 0..3 {
            let t = Instant::now();
            s.ci.lock().touch("t1", "ent-top", t, Some(300_000), t);
            let CiPick::Lease(l) = ci_pick(&s, &hints("t1", 300_000), false) else { panic!() };
            assert_eq!(l.account_id(), "ent-top", "第 {round} 轮:不得被企业号单价弹回低优层");
        }
    }

    /// 高优层并发占满 → 准入层退让,低优层重新入围并能立刻起跑(溢出语义不变)。
    #[test]
    fn ci_strict_tier_overflows_to_worse_layer_when_top_saturated() {
        let s = ci_sched(vec![acct("ent-top", 1, Some(0)), acct("low", 2, Some(100))]);
        ci_fast_dmed(&s);
        let held = s.try_lease("ent-top").expect("占满高优层唯一的并发位");
        let CiPick::Lease(l) = ci_pick(&s, &hints("t1", 50_000), false) else {
            panic!("高优层满了也不该卡死,应溢出到低优层")
        };
        assert_eq!(l.account_id(), "low");
        drop((l, held));
    }

    /// `affinity_migrate_up=false` → 跨层热号仍粘着,与改前逐字节一致(热回滚判据)。
    #[test]
    fn ci_strict_tier_off_keeps_cross_layer_stickiness() {
        let s = ci_sched_with(
            vec![acct("ent-top", 20, Some(0)), acct("low", 2, Some(100))],
            |c| c.affinity_migrate_up = false,
        );
        let now = Instant::now();
        s.ci.lock().touch("t1", "low", now, Some(300_000), now);
        let CiPick::Lease(l) = ci_pick(&s, &hints("t1", 300_000), false) else { panic!() };
        assert_eq!(l.account_id(), "low", "开关关掉时,热的低层号照旧赢过冷的高层号");
    }

    /// 主号满时,优先去本线程近期跑过的号(相当于旧版的固定伙伴),而不是再挑一个陌生号。
    #[test]
    fn ci_overflow_prefers_recent_partner_over_fresh_account() {
        let s = ci_sched(vec![acct("a", 1, None), acct("b", 1, None), acct("c", 1, None)]);
        ci_fast_dmed(&s);
        let held = s.try_lease("a").unwrap();
        {
            let now = Instant::now();
            let mut st = s.ci.lock();
            st.touch("t1", "b", now - Duration::from_secs(100), None, now);
            st.touch("t1", "a", now, None, now);
        }
        // c 从没被选过(LRU 最优先),但 b 是本线程 100 秒前溢出过的伙伴。
        let CiPick::Lease(l) = ci_pick(&s, &hints("t1", 200_000), false) else { panic!("应能立刻领号") };
        assert_eq!(l.account_id(), "b");
        drop(held);
    }

    /// 新线程在代价打平的陌生号之间,先挑近期挂着的活跃线程少的号。
    #[test]
    fn ci_new_threads_go_to_accounts_with_fewer_active_threads() {
        let s = ci_sched(vec![acct("a", 4, None), acct("b", 4, None), acct("c", 4, None)]);
        {
            let now = Instant::now();
            let mut st = s.ci.lock();
            for (t, a) in [("h1", "a"), ("h2", "a"), ("h3", "b")] {
                st.touch(t, a, now, None, now);
            }
            st.age_for_test(Duration::from_secs(31));
            st.maybe_sweep(Instant::now(), Duration::from_secs(300));
        }
        // 让 c 看起来「刚被选过」:旧逻辑按 LRU 会避开它。
        s.entries.lock().get_mut("c").unwrap().last_selected_at = Some(Instant::now());
        let CiPick::Lease(l1) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!() };
        assert_eq!(l1.account_id(), "c", "c 没有活跃线程");
        // c 已计入新线程(1),与 b 打平;c 还有在途,所以下一个新线程去 b。
        let CiPick::Lease(l2) = ci_pick(&s, &hints("n2", 50_000), false) else { panic!() };
        assert_eq!(l2.account_id(), "b");
        drop((l1, l2));
    }

    /// 带中档目标负载(`extra.preferred_load`)的号,组内优先级照常给。
    fn pref_acct(id: &str, concurrency: u32, priority: i64, target: f64) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        extra.insert("priority".to_string(), serde_json::json!(priority));
        extra.insert(PREFERRED_LOAD_KEY.to_string(), serde_json::json!(target));
        Arc::new(Account {
            account_id: id.to_string(),
            provider: "kiro".into(),
            max_concurrency: concurrency,
            disabled: false,
            created_at: 0,
            extra,
        })
    }

    /// 往某号的「最近跑完的请求」里塞一条 `[now-ago, now-ago+dur]`(模拟历史负载)。
    fn push_done(s: &AccountScheduler, id: &str, ago: Duration, dur: Duration) {
        let now = Instant::now();
        let start = now - ago;
        s.entries.lock()[id].recent_done.lock().push_back((start, start + dur));
    }

    /// 窗口内平均同时在跑数:只算落在窗口里的那一段;此刻在途数是下限。
    #[test]
    fn busy_level_averages_window_overlap_and_floors_at_live_count() {
        let s = ci_sched(vec![acct("a", 4, None)]);
        let w = BUSY_WINDOW;
        // 取一个「未来」的 now:往回减几个窗口也不会越过开机时刻(低运行时长的机器上
        // Instant 减法越界会 panic)。
        let now = Instant::now() + w * 4;
        let entries = s.entries.lock();
        let e = &entries["a"];
        {
            let mut done = e.recent_done.lock();
            // 整段在窗口里:贡献 w/2;一半在窗口外:只算窗口内那 w/4;整段在窗口外:不算。
            done.push_back((now - w / 2, now));
            done.push_back((now - w - w / 4, now - w + w / 4));
            done.push_back((now - w * 3, now - w * 2));
        }
        assert!((e.busy_level(now) - 0.75).abs() < 1e-6, "{}", e.busy_level(now));
        // 此刻 2 个在途(刚起跑、时长约 0)→ 取 max(平均, 在途数) = 2。
        e.inflight.lock().extend([(1, now), (2, now)]);
        assert!((e.busy_level(now) - 2.0).abs() < 1e-6);
        // 跑了半个窗口的在途请求也计入平均。
        e.recent_done.lock().clear();
        e.inflight.lock().clear();
        e.inflight.lock().push((3, now - w / 2));
        assert!((e.busy_level(now) - 1.0).abs() < 1e-6);
    }

    /// 最近一次请求失败过(服务端/网络类)的中档号不再优先,成功一次后恢复:
    /// 快速报错的号每次只占几毫秒,看起来永远不忙,不设这道闸会把新会话一个个吸过去。
    #[test]
    fn ci_preferred_loses_preference_after_a_failure_until_it_succeeds_again() {
        let s = ci_sched(vec![acct("top", 4, Some(0)), pref_acct("pref", 4, 100, 1.5)]);
        s.entries.lock().get_mut("pref").unwrap().failure_count = 1;
        let CiPick::Lease(l1) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!() };
        assert_eq!(l1.account_id(), "top", "刚失败过 → 不优先");
        drop(l1);
        s.entries.lock().get_mut("pref").unwrap().failure_count = 0;
        let CiPick::Lease(l2) = ci_pick(&s, &hints("n2", 50_000), false) else { panic!() };
        assert_eq!(l2.account_id(), "pref", "成功后恢复优先");
    }

    /// 目标设得比并发还大:在途下限够不着目标,但并发满了就不再算「不忙」。
    #[test]
    fn ci_preferred_target_above_concurrency_still_yields_when_full() {
        let s = ci_sched(vec![acct("top", 4, Some(0)), pref_acct("pref", 1, 100, 5.0)]);
        assert!(s.entries.lock()["pref"].takes_preferred_new_thread(Instant::now()));
        let held = s.try_lease("pref").unwrap();
        assert!(!s.entries.lock()["pref"].takes_preferred_new_thread(Instant::now()));
        let CiPick::Lease(l) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!("应立刻去别处") };
        assert_eq!(l.account_id(), "top");
        drop((l, held));
    }

    /// lease 释放时把这次的起止时刻记进「最近跑完」,在途表同时删掉。
    #[test]
    fn released_lease_is_recorded_as_recent_busy_time() {
        let s = ci_sched(vec![acct("a", 2, None)]);
        let l = s.try_lease("a").unwrap();
        assert_eq!(s.entries.lock()["a"].recent_done.lock().len(), 0);
        drop(l);
        let e = &s.entries.lock()["a"];
        assert_eq!(e.inflight.lock().len(), 0);
        assert_eq!(e.recent_done.lock().len(), 1);
    }

    /// 不忙:新会话越过所有层先给中档号(哪怕 0 层的号空着);在途到了目标就不再给,
    /// 新会话回到最高层。目标写 0 = 没开。
    #[test]
    fn ci_preferred_takes_new_threads_ahead_of_every_tier_while_not_busy() {
        let s = ci_sched(vec![
            acct("top", 4, Some(0)),
            pref_acct("pref", 4, 100, 1.5),
            pref_acct("zero", 4, 100, 0.0),
        ]);
        let CiPick::Lease(l1) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!() };
        assert_eq!(l1.account_id(), "pref", "不忙 → 新会话先给中档号");
        let CiPick::Lease(l2) = ci_pick(&s, &hints("n2", 50_000), false) else { panic!() };
        assert_eq!(l2.account_id(), "pref", "在途 1 < 目标 1.5,仍给");
        let CiPick::Lease(l3) = ci_pick(&s, &hints("n3", 50_000), false) else { panic!() };
        assert_eq!(l3.account_id(), "top", "在途 2 ≥ 目标 1.5 → 退回原层,新会话回最高层");
        drop((l1, l2, l3));
    }

    /// 只看「实际多忙」:此刻没有在途,但最近 2 分钟平均同时在跑已达目标 → 不再给新会话;
    /// 挂着多少个安静的会话与此无关。
    #[test]
    fn ci_preferred_respects_recent_average_load_not_session_count() {
        let s = ci_sched(vec![acct("top", 4, Some(0)), pref_acct("pref", 4, 100, 1.5)]);
        // 最近一个窗口里两条请求各跑满整个窗口 → 平均 2.0。
        push_done(&s, "pref", BUSY_WINDOW, BUSY_WINDOW);
        push_done(&s, "pref", BUSY_WINDOW, BUSY_WINDOW);
        let CiPick::Lease(l) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!() };
        assert_eq!(l.account_id(), "top", "最近很忙 → 新会话不给它");
        drop(l);
        // 换成「挂着很多会话但都不说话」:活跃会话数再多也不影响。
        let s = ci_sched(vec![acct("top", 4, Some(0)), pref_acct("pref", 4, 100, 1.5)]);
        {
            let now = Instant::now();
            let mut st = s.ci.lock();
            for t in ["q1", "q2", "q3", "q4", "q5", "q6"] {
                st.touch(t, "pref", now, None, now);
                st.note_new_home("pref", Some(t), now);
            }
        }
        let CiPick::Lease(l) = ci_pick(&s, &hints("n2", 50_000), false) else { panic!() };
        assert_eq!(l.account_id(), "pref", "安静的会话不占任何东西");
    }

    /// 只管**新会话**落点:已经在别的号上有家的会话,严格分层开或关都不会被拉过来
    /// (严格分层打开时,若让不忙的中档冷号参与准入层,它会把准入线压到最低,老会话被拉走)。
    #[test]
    fn ci_preferred_never_pulls_threads_that_already_have_a_home() {
        for strict in [true, false] {
            let s = ci_sched_with(
                vec![acct("low", 2, Some(100)), pref_acct("pref", 4, 100, 3.0)],
                |c| c.affinity_migrate_up = strict,
            );
            let now = Instant::now();
            s.ci.lock().touch("t1", "low", now, Some(300_000), now);
            let CiPick::Lease(l) = ci_pick(&s, &hints("t1", 300_000), false) else { panic!() };
            assert_eq!(l.account_id(), "low", "strict={strict}:老会话应留在原号");
        }
    }

    /// 中档号并发占满时,新会话不为它排队,立刻去别的能起跑的号。
    #[test]
    fn ci_preferred_account_that_is_full_does_not_make_new_threads_wait() {
        for strict in [true, false] {
            let s = ci_sched_with(
                vec![pref_acct("pref", 1, 100, 5.0), acct("other", 2, Some(100))],
                |c| c.affinity_migrate_up = strict,
            );
            ci_fast_dmed(&s);
            let held = s.try_lease("pref").unwrap();
            match ci_pick(&s, &hints("n1", 400_000), false) {
                CiPick::Lease(l) => assert_eq!(l.account_id(), "other", "strict={strict}"),
                _ => panic!("strict={strict}:中档号满了,新会话应立刻去别处"),
            }
            drop(held);
        }
    }

    /// 快照回显目标负载与当前忙碌度,运维据此核对是否生效。
    #[test]
    fn ci_status_snapshot_reports_preferred_load_and_busy_level() {
        let s = ci_sched(vec![pref_acct("pref", 4, 100, 1.5), acct("plain", 4, Some(100))]);
        let CiPick::Lease(l) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!() };
        assert_eq!(l.account_id(), "pref");
        let snap = s.status_snapshot();
        let p = snap.iter().find(|a| a.account_id == "pref").unwrap();
        assert_eq!(p.preferred_load, Some(1.5));
        assert!((p.busy_level - 1.0).abs() < 1e-6, "{}", p.busy_level);
        let q = snap.iter().find(|a| a.account_id == "plain").unwrap();
        assert_eq!((q.preferred_load, q.busy_level), (None, 0.0));
    }

    #[tokio::test]
    async fn ci_wait_then_go_when_permit_frees() {
        let s = Arc::new(ci_sched(vec![acct("a", 1, None), acct("b", 1, None)]));
        ci_fast_dmed(&s);
        let held = s.try_lease("a").unwrap();
        {
            let now = Instant::now();
            s.ci.lock().touch("t1", "a", now, None, now);
        }
        let s2 = s.clone();
        let waiter = tokio::spawn(async move {
            s2.acquire_with_hints(None, &hints("t1", 2_000_000), |_| true, None, true, None)
                .await
                .map(|l| l.account_id().to_string())
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        drop(held);
        let got = tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap().unwrap();
        assert_eq!(got, "a", "热号腾出位子后应回到热号");
        assert!(s.queue_stats().ci_waits >= 1);
    }

    #[tokio::test]
    async fn ci_saturated_pool_falls_back_to_legacy_not_all_disabled() {
        // 回归(规划审查 B):新模式下 busy 恒空,若只复用旧版「无候选」分支会把饱和池误报成
        // AllDisabled(503)。必须整段退回旧版循环,报 AllBusy(429)。
        let s = ci_sched(vec![acct("a", 1, None)]);
        let _held = s.try_lease("a").unwrap();
        let h = PickHints {
            pin_key: Some("t1"),
            input_tokens_est: 10_000,
            ci_wait_deadline: Some(Instant::now()),
            preferred_os: None,
            tenant_key: None,
            disable_whole_pool_heal: false,
        };
        let r = s
            .acquire_with_hints(None, &h, |_| true, None, true, Some(Instant::now() + Duration::from_secs(3)))
            .await;
        assert_eq!(r.err(), Some(AcquireError::AllBusy));
        assert_eq!(s.queue_stats().ci_fallbacks, 1);
    }

    #[tokio::test]
    async fn ci_group_and_model_errors_unchanged() {
        let s = ci_sched(vec![acct("a", 1, None)]);
        let r = s.acquire_with_hints(None, &hints("t", 1), |_| false, None, true, None).await;
        assert_eq!(r.err(), Some(AcquireError::NoModelSupport));
        let v = view(&[("zzz", 0)]);
        let r = s.acquire_with_hints(None, &hints("t", 1), |_| true, Some(&v), true, None).await;
        assert_eq!(r.err(), Some(AcquireError::GroupEmpty));
    }

    #[test]
    fn ci_429_paces_queue_accounts_and_cools_personal_by_default() {
        // 排队号的节流参数是 rate_limit_pace_*(与生产一致:500ms、不熔断)。
        let s = ci_sched_with(vec![qacct("q", 1), acct("p", 1, None)], |c| c.rate_limit_pace_ms = 500);
        s.report_failure("q", UpstreamErrorKind::RateLimited);
        s.report_failure("p", UpstreamErrorKind::RateLimited);
        {
            let e = s.entries.lock();
            let q = &e["q"];
            assert!(!q.disabled && q.paced_until.is_some(), "排队号只节流不下线");
            assert!(q.last_429_at.is_some());
            let p = &e["p"];
            assert!(p.disabled && p.disabled_reason == Some(DisabledReason::RateLimited), "个人号默认照旧冷却");
            assert!(p.last_429_at.is_some());
        }
        // 开了 pace_personal:个人号也只节流;连续超过熔断次数才冷却。
        let s = ci_sched_with(vec![acct("p", 1, None)], |c| {
            c.cost_index_pace_personal = true;
            c.cost_index_pace_max_strikes = 2;
        });
        s.report_failure("p", UpstreamErrorKind::RateLimited);
        assert!(!s.entries.lock()["p"].disabled);
        s.entries.lock().get_mut("p").unwrap().paced_until = None;
        s.report_failure("p", UpstreamErrorKind::RateLimited);
        assert!(!s.entries.lock()["p"].disabled, "第 2 次仍在熔断阈值内");
        s.entries.lock().get_mut("p").unwrap().paced_until = None;
        s.report_failure("p", UpstreamErrorKind::RateLimited);
        assert!(s.entries.lock()["p"].disabled, "第 3 次越过熔断阈值 → 冷却");
        // reset 清掉 last_429_at。
        assert!(s.reset_account("p"));
        assert!(s.entries.lock()["p"].last_429_at.is_none());
    }

    /// 回归(2026-09-30 上线事故):新算法下排队号曾改用 `cost_index_pace_*`(默认熔断 3 次),
    /// 生产 `rate_limit_pace_max_strikes=0`(排队号永不因 429 下线)被绕过,企业号连撞 3 次
    /// 就进了限流冷却。排队号的 429 口径必须与算法无关,只认 `rate_limit_pace_*`。
    #[test]
    fn ci_queue_account_429_follows_legacy_pace_settings_not_ci_knobs() {
        let s = ci_sched_with(vec![qacct("q", 1)], |c| {
            c.rate_limit_pace_ms = 500;
            c.rate_limit_pace_max_strikes = 0;
            c.cost_index_pace_ms = 1000;
            c.cost_index_pace_max_strikes = 3;
        });
        assert!(s.cost_index_active());
        for i in 1..=50 {
            s.report_failure("q", UpstreamErrorKind::RateLimited);
            let e = s.entries.lock();
            assert!(!e["q"].disabled, "第 {i} 次 429:排队号不得下线");
            let left = e["q"].paced_until.unwrap().saturating_duration_since(Instant::now());
            assert!(left <= Duration::from_millis(500), "节流时长用 rate_limit_pace_ms");
        }
        // rate_limit_pace_ms=0(旧版默认):两种算法下排队号都走二值冷却,逐字节一致。
        let s = ci_sched(vec![qacct("q", 1)]);
        s.report_failure("q", UpstreamErrorKind::RateLimited);
        assert!(s.entries.lock()["q"].disabled, "pace=0 时新旧算法一致:冷却");
    }

    #[test]
    fn ci_legacy_mode_429_path_is_unchanged_but_still_recorded() {
        // 具备能力但设置为旧版:节流判据仍走 rate_limit_pace_*(这里为 0 → 排队号也冷却),
        // 同时照常记 last_429_at 与池级 429 率。
        let s = ci_sched_with(vec![qacct("q", 1)], |c| c.scheduler_algorithm = SchedulerAlgorithm::Affinity);
        s.report_failure("q", UpstreamErrorKind::RateLimited);
        let e = s.entries.lock();
        assert!(e["q"].disabled, "旧版且 rate_limit_pace_ms=0:冷却");
        assert!(e["q"].last_429_at.is_some());
    }

    #[test]
    fn ci_cooling_warm_account_is_waitable_not_permanently_abandoned() {
        let s = ci_sched_with(vec![acct("a", 1, None), acct("b", 1, None)], |c| c.rate_limit_cooldown_secs = 2);
        {
            let now = Instant::now();
            s.ci.lock().touch("t1", "a", now, None, now);
        }
        s.report_failure("a", UpstreamErrorKind::RateLimited);
        // 冷却 2 秒 + 429 风险:超大上下文值得等原号。
        assert!(matches!(ci_pick(&s, &hints("t1", 5_000_000), false), CiPick::Wait(_, _)));
        // 普通上下文去冷号,但原号仍热 —— 冷却结束后该线程还能回去。
        match ci_pick(&s, &hints("t1", 50_000), false) {
            CiPick::Lease(l) => assert_eq!(l.account_id(), "b"),
            _ => panic!("应去冷号"),
        }
        assert!(s.ci.lock().is_warm("t1", "a", Instant::now(), Duration::from_secs(300)));
    }

    #[test]
    fn ci_start_spacing_applies_to_personal_only() {
        let s = ci_sched_with(vec![acct("p", 4, None)], |c| c.cost_index_start_spacing_ms = 1000);
        drop(s.try_lease("p").unwrap());
        assert!(matches!(ci_pick(&s, &hints("t", 10_000), false), CiPick::Wait(_, _)), "个人号刚起跑过,要隔开");
        let s = ci_sched_with(vec![acct("ent-1", 4, None)], |c| c.cost_index_start_spacing_ms = 1000);
        drop(s.try_lease("ent-1").unwrap());
        assert!(matches!(ci_pick(&s, &hints("t", 10_000), false), CiPick::Lease(_)), "企业号不受起跑间隔约束");
    }

    #[test]
    fn ci_immediate_only_and_empty_pool() {
        let s = ci_sched(vec![acct("a", 1, None)]);
        let _held = s.try_lease("a").unwrap();
        assert!(matches!(ci_pick(&s, &hints("t", 1), true), CiPick::Exhausted));
        let empty = ci_sched(vec![]);
        assert!(matches!(ci_pick(&empty, &hints("t", 1), false), CiPick::Exhausted));
    }

    #[test]
    fn ci_rpm_reservation_and_probation_hold() {
        // RPM=1:第一次领号即预留名额;第二次只能等窗口,绝不越限。
        let s = ci_sched(vec![racct("r", 4, 100, 1)]);
        let CiPick::Lease(l) = ci_pick(&s, &hints("t", 1), false) else { panic!("第一次应领到") };
        drop(l);
        assert!(matches!(ci_pick(&s, &hints("t", 1), false), CiPick::Wait(_, _)));
        assert_eq!(s.entries.lock().get_mut("r").unwrap().rpm_used(Instant::now()), 1);
        // 复活观察期:已有在途就不是候选(单飞)。
        let s = ci_sched(vec![acct("a", 4, None)]);
        s.entries.lock().get_mut("a").unwrap().probation = true;
        let l = s.try_lease("a").unwrap();
        assert!(matches!(ci_pick(&s, &hints("t", 1), false), CiPick::Exhausted));
        drop(l);
        assert!(matches!(ci_pick(&s, &hints("t", 1), false), CiPick::Lease(_)));
    }

    #[test]
    fn ci_draining_accounts_do_not_take_new_threads_but_keep_warm_ones() {
        let s = ci_sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        s.entries.lock().get_mut("a").unwrap().drain_until = Some(Instant::now() + Duration::from_secs(60));
        for _ in 0..3 {
            let CiPick::Lease(l) = ci_pick(&s, &hints("new", 1), false) else { panic!() };
            assert_eq!(l.account_id(), "b", "新线程不进 draining 号");
        }
        {
            let now = Instant::now();
            s.ci.lock().touch("old", "a", now, None, now);
        }
        let CiPick::Lease(l) = ci_pick(&s, &hints("old", 200_000), false) else { panic!() };
        assert_eq!(l.account_id(), "a", "已热的线程可以留在 draining 号上");
    }

    /// 网络冷却的档位:单次不冷却、第 2 次 60s、到期后再失败翻倍、封顶 600s;成功清零。
    #[test]
    fn network_cooldown_escalates_and_resets() {
        let s = sched(vec![acct("a", 2, None)]);
        let mut entries = s.entries.lock();
        let e = entries.get_mut("a").unwrap();
        let mut now = Instant::now();
        assert_eq!(e.note_network_failure(now), None, "单次抖动不冷却");
        assert_eq!(e.note_network_failure(now), Some(Duration::from_secs(60)));
        assert_eq!(e.note_network_failure(now + Duration::from_secs(1)), None, "冷却期内的在途回声不升档");
        for want in [120, 240, 480, 600, 600] {
            now = e.net_cool_until.unwrap();
            assert_eq!(e.note_network_failure(now), Some(Duration::from_secs(want)));
        }
        e.clear_network_failure();
        assert_eq!(e.note_network_failure(now), None, "成功过一次就从头计");
    }

    /// 走完整取号入口拿一个号(避让收口在取号循环里,只调 `select_ci` 测不到)。
    async fn net_pick(s: &AccountScheduler, pin: &str, input: u64, wait: Duration) -> Result<AccountLease, AcquireError> {
        let until = Instant::now() + wait;
        let h = PickHints { ci_wait_deadline: Some(until), ..hints(pin, input) };
        s.acquire_with_hints(None, &h, |_| true, None, true, Some(until)).await
    }

    fn net_down(s: &AccountScheduler, ids: &[&str]) {
        for id in ids {
            for _ in 0..2 {
                s.report_failure(id, UpstreamErrorKind::Network);
            }
        }
    }

    /// 网络冷却中的号:热线程、粘着的会话都要搬走(与 draining 不同);成功一次立刻恢复。
    #[tokio::test]
    async fn network_cooled_account_is_avoided_by_warm_threads_and_sticky_sessions() {
        let s = ci_sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        {
            let now = Instant::now();
            s.ci.lock().touch("old", "a", now, None, now);
        }
        net_down(&s, &["a"]);
        let l = net_pick(&s, "old", 200_000, Duration::from_secs(1)).await.unwrap();
        assert_eq!(l.account_id(), "b", "已热的线程也不留在断网的号上");
        drop(l);

        let s = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        let first = s.acquire(Some("sess")).await.unwrap().account_id().to_string();
        net_down(&s, &[&first]);
        let next = s.acquire(Some("sess")).await.unwrap().account_id().to_string();
        assert_ne!(next, first, "粘着的会话要搬走");
        s.report_success(&first);
        assert!(s.entries.lock()[&first].net_cool_until.is_none(), "成功一次立刻解除");
    }

    /// 避让不是封禁:没有别的号能接(单号 / 全都断网 / 其余号停用或不支持该模型)时照常放行。
    #[tokio::test]
    async fn network_cooldown_fails_open_when_nothing_else_can_serve() {
        let wait = Duration::from_secs(1);
        let solo = ci_sched(vec![acct("a", 2, None)]);
        net_down(&solo, &["a"]);
        assert!(net_pick(&solo, "t", 1, wait).await.is_ok(), "单号组");
        let all = ci_sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        net_down(&all, &["a", "b"]);
        assert!(net_pick(&all, "t", 1, wait).await.is_ok(), "本机断网:全都在冷却");
        let all = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        net_down(&all, &["a", "b"]);
        assert!(all.acquire(None).await.is_ok(), "旧算法同口径");
        let other = sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        net_down(&other, &["a"]);
        let got = other.acquire_where(None, |a| a.account_id == "a").await.unwrap();
        assert_eq!(got.account_id(), "a", "b 不支持该模型,不算能接");
    }

    /// 高优先层整层断网时落到低优先层。
    #[tokio::test]
    async fn network_cooldown_falls_to_lower_tier() {
        let s = ci_sched(vec![acct("hi", 2, Some(0)), acct("lo", 1, Some(100))]);
        net_down(&s, &["hi"]);
        let l = net_pick(&s, "t", 1, Duration::from_secs(1)).await.unwrap();
        assert_eq!(l.account_id(), "lo");
    }

    /// 评审回归:坏号在冷却、好号只是并发满时要**等好号**,不得误报全部停用立刻 503,
    /// 也不得回头撞坏号。两种算法同口径。
    #[tokio::test]
    async fn network_cooldown_waits_for_a_busy_peer_instead_of_reporting_all_disabled() {
        for ci in [true, false] {
            let mk = if ci { ci_sched } else { sched };
            let s = Arc::new(mk(vec![acct("a", 2, None), acct("b", 1, None)]));
            net_down(&s, &["a"]);
            let held = net_pick(&s, "t1", 1, Duration::from_secs(1)).await.unwrap();
            assert_eq!(held.account_id(), "b", "ci={ci}");
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(120)).await;
                drop(held);
            });
            let got = net_pick(&s, "t2", 1, Duration::from_secs(3)).await;
            assert_eq!(got.expect("应等到 b 腾出位子").account_id(), "b", "ci={ci}");
            let _held = net_pick(&s, "t3", 1, Duration::from_secs(1)).await.unwrap();
            let err = net_pick(&s, "t4", 1, Duration::from_millis(200)).await.err().expect("一直满就该报忙");
            assert!(matches!(err, AcquireError::AllBusy), "ci={ci}: 应报忙而不是全部停用: {err:?}");
        }
    }

    /// 好号在等号预算内就结束 429 冷却:等它,不去断线的号上碰运气;等不到(预算外 / 旧算法不等)
    /// 则放行断线的号。都走完整取号入口,且不得把连败停用的号自愈放出来。
    #[tokio::test]
    async fn network_cooldown_with_rate_limited_peer_waits_or_fails_open_without_reviving() {
        for (ci, cool_ms, want) in [(true, 300u64, "b"), (true, 60_000, "a"), (false, 300, "a")] {
            let mk = if ci { ci_sched } else { sched };
            let s = mk(vec![acct("a", 2, None), acct("b", 2, None), acct("dead", 2, None)]);
            for _ in 0..200 {
                s.report_failure("dead", UpstreamErrorKind::ServerError);
            }
            net_down(&s, &["a"]);
            {
                let mut entries = s.entries.lock();
                let b = entries.get_mut("b").unwrap();
                b.disabled = true;
                b.disabled_reason = Some(DisabledReason::RateLimited);
                b.disabled_until = Some(Instant::now() + Duration::from_millis(cool_ms));
            }
            let got = net_pick(&s, "t", 1, Duration::from_secs(2)).await;
            let tag = format!("ci={ci} cool={cool_ms}ms");
            assert_eq!(got.unwrap_or_else(|e| panic!("{tag}: {e:?}")).account_id(), want, "{tag}");
            assert!(s.entries.lock()["dead"].disabled, "{tag}: 连败停用的号不得被放出来");
        }
    }

    /// 代码评审:过了 TTL 的老家若正在 draining,按陌生号对待,不把老线程拉回去;
    /// 全池都在 draining 时照旧 fail-open。
    #[test]
    fn ci_stale_home_that_is_draining_is_treated_as_cold() {
        let s = ci_sched(vec![acct("a", 2, None), acct("b", 2, None)]);
        {
            let now = Instant::now();
            s.ci.lock().touch("old", "a", now, None, now);
            s.ci.lock().age_for_test(Duration::from_secs(400));
        }
        s.entries.lock().get_mut("a").unwrap().drain_until = Some(Instant::now() + Duration::from_secs(600));
        let CiPick::Lease(l) = ci_pick(&s, &hints("old", 200_000), false) else { panic!() };
        assert_eq!(l.account_id(), "b", "过了 TTL 的老家在软冷却,不该再拉回去");
        drop(l);
        let solo = ci_sched(vec![acct("a", 2, None)]);
        {
            let now = Instant::now();
            solo.ci.lock().touch("old", "a", now, None, now);
            solo.ci.lock().age_for_test(Duration::from_secs(400));
        }
        solo.entries.lock().get_mut("a").unwrap().drain_until = Some(Instant::now() + Duration::from_secs(600));
        assert!(matches!(ci_pick(&solo, &hints("old", 200_000), false), CiPick::Lease(_)), "全池 draining 仍 fail-open");
    }

    #[tokio::test]
    async fn ci_failed_attempt_is_not_warm_and_inflight_released() {
        let s = ci_sched(vec![acct("a", 2, None)]);
        let l = s.acquire_with_hints(None, &hints("t", 1), |_| true, None, true, None).await.unwrap();
        assert_eq!(s.entries.lock()["a"].inflight.lock().len(), 1);
        drop(l); // 未调用 note_thread_usage = 失败/429,不记热
        assert!(!s.ci.lock().is_warm("t", "a", Instant::now(), Duration::from_secs(300)));
        assert_eq!(s.entries.lock()["a"].inflight.lock().len(), 0, "lease Drop 注销在途");
    }

    #[tokio::test]
    async fn ci_cancelled_waiter_releases_its_slot() {
        let s = Arc::new(ci_sched(vec![acct("a", 1, None)]));
        let _held = s.try_lease("a").unwrap();
        {
            let now = Instant::now();
            s.ci.lock().touch("t", "a", now, None, now);
        }
        let s2 = s.clone();
        let fut = async move {
            s2.acquire_with_hints(None, &hints("t", 5_000_000), |_| true, None, true, None).await
        };
        let _ = tokio::time::timeout(Duration::from_millis(150), fut).await; // 被取消
        assert_eq!(
            s.entries.lock()["a"].ci_waiters.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "取号 future 被取消后等待者名额必须归还"
        );
    }

    #[tokio::test]
    async fn ci_warm_table_is_swept_even_in_affinity_mode() {
        // 回归(代码评审 [严重]):旧版模式下 select_ci 不跑,热度表若只在那里清扫就会无界增长。
        let s = ci_sched_with(vec![acct("a", 4, None)], |c| c.scheduler_algorithm = SchedulerAlgorithm::Affinity);
        let l = s.acquire_with_hints(None, &hints("old", 1), |_| true, None, true, None).await.unwrap();
        s.note_thread_usage(&l, None, true);
        drop(l);
        assert_eq!(s.queue_stats().ci_threads, 1);
        // 把时钟「拨过」记忆时长(6 个 TTL)与清扫间隔:这条线程已被遗忘。
        s.ci.lock().age_for_test(Duration::from_secs(2000));
        let l = s.acquire_with_hints(None, &hints("new", 1), |_| true, None, true, None).await.unwrap();
        s.note_thread_usage(&l, None, true);
        assert_eq!(s.queue_stats().ci_threads, 1, "冷透的线程应在回写时被清掉,只剩新线程");
    }

    #[tokio::test]
    async fn ci_affinity_mode_still_maintains_warm_table() {
        let s = ci_sched_with(vec![acct("a", 1, None)], |c| c.scheduler_algorithm = SchedulerAlgorithm::Affinity);
        let l = s.acquire_with_hints(Some("sess"), &hints("t", 1), |_| true, None, true, None).await.unwrap();
        assert_eq!(l.pin_key.as_deref(), Some("t"), "旧版路径也带上钉号键");
        s.note_thread_usage(&l, Some(1234), true);
        assert!(s.ci.lock().is_warm("t", "a", Instant::now(), Duration::from_secs(300)));
        assert_eq!(s.queue_stats().ci_decisions, 0, "旧版模式不走代价指数决策");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ci_concurrent_stress_has_no_deadlock() {
        let s = Arc::new(ci_sched(vec![
            qacct("q1", 2),
            acct("p1", 2, None),
            acct("p2", 2, Some(100)),
            acct("ent-1", 4, None),
        ]));
        let mut tasks = Vec::new();
        for i in 0..64u64 {
            let s = s.clone();
            tasks.push(tokio::spawn(async move {
                let pin = format!("t{}", i % 7);
                let h = PickHints {
                    pin_key: Some(&pin),
                    input_tokens_est: (i % 5) * 100_000,
                    ci_wait_deadline: Some(Instant::now() + Duration::from_millis(300)),
                    preferred_os: None,
                    tenant_key: None,
                    disable_whole_pool_heal: false,
                };
                if let Ok(l) = s
                    .acquire_with_hints(None, &h, |_| true, None, true, Some(Instant::now() + Duration::from_secs(3)))
                    .await
                {
                    tokio::time::sleep(Duration::from_millis(i % 13)).await;
                    if i % 6 == 0 {
                        s.report_failure_with_gen(l.account_id(), UpstreamErrorKind::RateLimited, l.suspend_gen);
                    } else {
                        s.report_success(l.account_id());
                        s.note_thread_usage(&l, Some(i * 1000), true);
                    }
                    let _ = s.queue_stats();
                }
            }));
        }
        tokio::time::timeout(Duration::from_secs(20), async {
            for t in tasks {
                t.await.unwrap();
            }
        })
        .await
        .expect("并发压测不得死锁");
        for e in s.entries.lock().values() {
            assert_eq!(e.inflight.lock().len(), 0);
            assert_eq!(e.ci_waiters.load(std::sync::atomic::Ordering::Relaxed), 0);
        }
    }

    // ── 2026-12-11:agy 用最优控制调度 + 每号会话上限 ──

    fn agy_sched(accounts: Vec<Arc<Account>>, cap: u32) -> AccountScheduler {
        let cfg = SchedulerConfig {
            cost_index_start_spacing_ms: 0,
            agy_max_active_threads: cap,
            ..SchedulerConfig::default()
        };
        AccountScheduler::new(accounts, &cfg).with_cost_index_model(ci_class, ci::CostModel::AGY)
    }

    /// a 上挂 h1/h2、b 上挂 h3/h4,都在 10 分钟内说过话(上限按这个数)。
    fn agy_seed_threads(s: &AccountScheduler) {
        let now = Instant::now();
        let mut st = s.ci.lock();
        for (t, a) in [("h1", "a"), ("h2", "a"), ("h3", "b"), ("h4", "b")] {
            st.touch(t, a, now, None, now);
        }
        st.age_for_test(Duration::from_secs(31));
        st.maybe_sweep(Instant::now(), Duration::from_secs(600));
    }

    #[test]
    fn agy_thread_cap_blocks_new_threads_but_lets_existing_threads_home() {
        let s = agy_sched(vec![acct("a", 4, None), acct("b", 4, None)], 2);
        agy_seed_threads(&s);
        assert!(matches!(ci_pick(&s, &hints("n1", 50_000), false), CiPick::ThreadCapFull), "两个号都满 2 个会话,新会话进不来");
        let CiPick::Lease(l) = ci_pick(&s, &hints("h1", 50_000), false) else { panic!("老会话回家不受上限限制") };
        assert_eq!(l.account_id(), "a");
        drop(l);
        let snap = s.status_snapshot();
        assert!(snap.iter().all(|x| x.active_threads == 2), "快照报每号活跃会话数: {:?}", snap.iter().map(|x| x.active_threads).collect::<Vec<_>>());
        // 上限热调大到 3:新会话可以进了,且计入新家。
        s.update_tuning(&SchedulerConfig { cost_index_start_spacing_ms: 0, agy_max_active_threads: 3, ..SchedulerConfig::default() });
        let CiPick::Lease(l) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!("上限调大后应能进") };
        assert_eq!(s.ci.lock().active_threads(l.account_id()), 3);
        drop(l);
        // 上限 0 = 不限。
        s.update_tuning(&SchedulerConfig { cost_index_start_spacing_ms: 0, agy_max_active_threads: 0, ..SchedulerConfig::default() });
        assert!(matches!(ci_pick(&s, &hints("n2", 50_000), false), CiPick::Lease(_)));
    }

    #[tokio::test]
    async fn agy_thread_cap_queues_then_reports_busy_without_legacy_fallback() {
        let s = agy_sched(vec![acct("a", 4, None), acct("b", 4, None)], 2);
        agy_seed_threads(&s);
        let h = PickHints {
            pin_key: Some("n1"),
            input_tokens_est: 10_000,
            ci_wait_deadline: Some(Instant::now() + Duration::from_millis(300)),
            ..PickHints::default()
        };
        let r = s.acquire_with_hints(Some("n1"), &h, |_| true, None, true, None).await;
        assert_eq!(r.err(), Some(AcquireError::ThreadCapFull));
        let q = s.queue_stats();
        assert!(q.ci_thread_cap_waits >= 1, "先排队再报繁忙");
        assert_eq!(q.ci_thread_cap_rejects, 1);
        assert_eq!(q.ci_fallbacks, 0, "不退回不认上限的旧版循环");
        assert_eq!(AcquireError::ThreadCapFull.client_message(), "Gemini 号池繁忙,请稍后重试");
    }

    #[test]
    fn kiro_ignores_agy_thread_cap() {
        let s = ci_sched_with(vec![acct("a", 4, None), acct("b", 4, None)], |c| c.agy_max_active_threads = 1);
        agy_seed_threads(&s);
        assert!(matches!(ci_pick(&s, &hints("n1", 50_000), false), CiPick::Lease(_)), "Kiro 设了也不生效");
    }

    /// 与 `ci_busy_warm_account_big_context_waits_small_context_moves` 对照:Kiro 下 3 万上下文
    /// 会直接换冷号;agy 计了换号代价,热号忙时等它,新会话照常立刻去空闲号。
    #[test]
    fn agy_busy_home_small_context_waits_instead_of_hopping() {
        let s = agy_sched(vec![acct("a", 1, None), acct("b", 1, None)], 0);
        ci_fast_dmed(&s);
        let held = s.try_lease("a").unwrap();
        {
            let now = Instant::now();
            s.ci.lock().touch("t1", "a", now, None, now);
        }
        match ci_pick(&s, &hints("t1", 30_000), false) {
            CiPick::Wait(d, _) => assert!(d <= ci::WAIT_SLICE && !d.is_zero()),
            _ => panic!("agy 老会话应等热号,不换号"),
        }
        let CiPick::Lease(l) = ci_pick(&s, &hints("fresh", 30_000), false) else { panic!("新会话不付换号代价") };
        assert_eq!(l.account_id(), "b");
        drop((l, held));
    }

    // ── Kimi 审查修正(12-11):上限只豁免「此刻计在该号名下」的会话;按当前时刻现算;只在真被上限挡时报会话满 ──

    #[test]
    fn agy_dormant_thread_returning_to_full_home_is_capped() {
        let s = agy_sched(vec![acct("a", 4, None), acct("b", 4, None)], 2);
        {
            let now = Instant::now();
            let mut st = s.ci.lock();
            st.touch("d1", "a", now, None, now); // d1 在 a 上说过话
            st.age_for_test(Duration::from_secs(660)); // 安静 11 分钟:已出活跃期,仍在 30 分钟记忆里
            let now = Instant::now();
            for (t, a) in [("h1", "a"), ("h2", "a"), ("h3", "b"), ("h4", "b")] {
                st.touch(t, a, now, None, now);
            }
        }
        assert!(matches!(ci_pick(&s, &hints("d1", 50_000), false), CiPick::ThreadCapFull), "回来算新增会话,a、b 都满");
        assert!(matches!(ci_pick(&s, &hints("h1", 50_000), false), CiPick::Lease(_)), "此刻计在 a 名下的照常回家");
    }

    #[test]
    fn agy_thread_moving_off_unavailable_home_cannot_overfill_previous_account() {
        let s = agy_sched(vec![acct("a", 4, None), acct("b", 4, None)], 2);
        {
            let now = Instant::now();
            let mut st = s.ci.lock();
            st.touch("m", "b", now, None, now); // m 先在 b 跑过
            st.age_for_test(Duration::from_secs(60));
            let now = Instant::now();
            st.touch("m", "a", now, None, now); // 现在的家是 a
            for (t, a) in [("h3", "b"), ("h4", "b")] {
                st.touch(t, a, now, None, now);
            }
        }
        // a 不可用(额度用完等):m 只能去 b,而 b 已满 2 个、m 不计在 b 名下。
        let pick = s.select_ci(&hints("m", 50_000), &|acc: &Account| acc.account_id != "a", None, Instant::now(), false);
        assert!(matches!(pick, CiPick::ThreadCapFull), "搬去以前跑过的号也受上限");
    }

    #[test]
    fn agy_expired_threads_free_slots_without_waiting_for_sweep() {
        let s = agy_sched(vec![acct("a", 4, None)], 2);
        let t0 = Instant::now();
        {
            let mut st = s.ci.lock();
            let seen = t0.checked_sub(Duration::from_secs(590)).unwrap();
            st.touch("h1", "a", seen, None, seen);
            st.touch("h2", "a", seen, None, seen);
        }
        assert!(matches!(s.select_ci(&hints("n1", 50_000), &|_| true, None, t0, false), CiPick::ThreadCapFull));
        // 15 秒后两个会话都过了 10 分钟活跃期;30 秒一次的清扫还没到,准入照样立刻放行。
        let later = t0 + Duration::from_secs(15);
        assert!(matches!(s.select_ci(&hints("n1", 50_000), &|_| true, None, later, false), CiPick::Lease(_)));
    }

    #[test]
    fn agy_plain_busy_without_cap_pressure_is_not_reported_as_cap_full() {
        let s = agy_sched(vec![acct("a", 1, None)], 8);
        let held = s.try_lease("a").unwrap();
        {
            let now = Instant::now();
            s.ci.lock().touch("t1", "a", now, None, now);
        }
        // 等待预算已尽、唯一的号并发满,但会话数远没到上限:是普通的忙,照旧退回旧版。
        assert!(matches!(ci_pick(&s, &hints("t1", 50_000), true), CiPick::Exhausted));
        drop(held);
    }

    // ── 12-11:每号会话上限可按号热调(账号 extra `max_active_threads`)──

    fn cap_acct(id: &str, concurrency: u32, cap: u64) -> Arc<Account> {
        let mut a = (*acct(id, concurrency, None)).clone();
        a.extra.insert(MAX_ACTIVE_THREADS_KEY.to_string(), serde_json::json!(cap));
        Arc::new(a)
    }

    #[test]
    fn agy_account_extra_overrides_global_thread_cap() {
        // 全局默认 10,a 单独限 1:a 已有 1 个会话就不再接新会话,新会话去 b。
        let s = agy_sched(vec![cap_acct("a", 4, 1), acct("b", 4, None)], 10);
        {
            let now = Instant::now();
            s.ci.lock().touch("h1", "a", now, None, now);
        }
        let CiPick::Lease(l) = ci_pick(&s, &hints("n1", 50_000), false) else { panic!() };
        assert_eq!(l.account_id(), "b");
        drop(l);
        let snap = s.status_snapshot();
        let cap_of = |id: &str| snap.iter().find(|x| x.account_id == id).unwrap().thread_cap;
        assert_eq!((cap_of("a"), cap_of("b")), (1, 10), "快照报每号生效上限");
        // 热调:sync 进来 a 的新 extra(上限 0 = 该号不限),全局即使只有 1 也照样放行。
        s.update_tuning(&SchedulerConfig { cost_index_start_spacing_ms: 0, agy_max_active_threads: 1, ..SchedulerConfig::default() });
        s.update_account(cap_acct("a", 4, 0));
        s.update_account(cap_acct("b", 4, 0));
        let CiPick::Lease(l) = ci_pick(&s, &hints("n2", 50_000), false) else { panic!("extra 上限 0 = 该号不限") };
        drop(l);
    }

    #[test]
    fn kiro_ignores_account_thread_cap() {
        let s = ci_sched(vec![cap_acct("a", 4, 1)]);
        {
            let now = Instant::now();
            s.ci.lock().touch("h1", "a", now, None, now);
        }
        assert!(matches!(ci_pick(&s, &hints("n1", 50_000), false), CiPick::Lease(_)), "Kiro 不认账号上限");
        assert_eq!(s.status_snapshot()[0].thread_cap, 0);
    }

    fn codex_acct(id: &str, concurrency: u32, created_at: i64) -> Arc<Account> {
        Arc::new(Account {
            account_id: id.into(),
            provider: CODEX_PROVIDER.into(),
            max_concurrency: concurrency,
            disabled: false,
            created_at,
            extra: Default::default(),
        })
    }

    #[test]
    fn codex_account_is_no_longer_exempt_from_warmup_cap() {
        let now = unix_now();
        let cfg = SchedulerConfig {
            warmup_enabled: true,
            warmup_phase1_hours: 6,
            warmup_phase1_rpm: 2,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![codex_acct("cx-new", 1, now - 60)], &cfg)
            .with_overload_steering();
        let snap = s.status_snapshot();
        assert_eq!(snap[0].warmup_phase, Some(0), "新 Codex 号必须进入暖机适应期");
        assert_eq!(snap[0].rpm_limit, Some(2));
    }

    #[test]
    fn codex_unconfigured_concurrency_uses_codex_default() {
        let cfg = SchedulerConfig {
            codex_default_max_concurrency: 1,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![codex_acct("cx-0", 0, 0)], &cfg)
            .with_overload_steering();
        assert_eq!(s.status_snapshot()[0].available_permits, 1);
    }

    #[tokio::test]
    async fn codex_enforces_max_active_threads_and_allows_existing_session() {
        let cfg = SchedulerConfig {
            codex_max_active_threads: 2,
            codex_start_spacing_ms: 0,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![codex_acct("cx-1", 2, 0)], &cfg)
            .with_overload_steering();
        let l1 = s.acquire_in_group(Some("t1"), |_| true, None, false).await.unwrap();
        drop(l1);
        let l2 = s.acquire_in_group(Some("t2"), |_| true, None, false).await.unwrap();
        drop(l2);
        // 已有会话 t1 不受上限阻挡
        let l1_again = s.acquire_in_group(Some("t1"), |_| true, None, false).await.unwrap();
        drop(l1_again);
        // 第 3 个新会话触发 CodexThreadCapFull（绝不混报 Gemini 文案，且计入 codex_thread_cap_rejects）
        let err = match s.acquire_in_group(Some("t3"), |_| true, None, false).await {
            Ok(_) => panic!("第 3 个新会话应触发 CodexThreadCapFull"),
            Err(e) => e,
        };
        assert_eq!(err, AcquireError::CodexThreadCapFull);
        assert_eq!(err.client_message(), "当前活跃会话数已达上限,请稍后重试");
        assert!(!err.client_message().contains("Gemini"));
        assert!(err.to_string().contains("codex_max_active_threads"));
        assert_eq!(s.queue_stats().codex_thread_cap_rejects, 1);
    }

    #[tokio::test]
    async fn codex_default_thread_cap_is_unlimited() {
        let cfg = SchedulerConfig {
            codex_start_spacing_ms: 0,
            ..SchedulerConfig::default()
        };
        assert_eq!(cfg.codex_max_active_threads, 0);
        let s = AccountScheduler::new(vec![codex_acct("cx-default", 4, 0)], &cfg)
            .with_overload_steering();
        for i in 1..=5 {
            let sid = format!("session-{i}");
            let lease = s.acquire_in_group(Some(&sid), |_| true, None, false).await.unwrap();
            drop(lease);
        }
        let snap = s.status_snapshot();
        assert_eq!(snap[0].thread_cap, 0);
        assert_eq!(snap[0].active_threads, 5);
        assert_eq!(s.queue_stats().codex_thread_cap_rejects, 0);
    }

    #[tokio::test]
    async fn codex_failed_lease_does_not_leak_active_thread_slot_or_bypass_spacing() {
        let cfg = SchedulerConfig {
            codex_max_active_threads: 1,
            codex_start_spacing_ms: 0,
            codex_default_affinity_hold_ms: 0,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![codex_acct("cx-busy", 1, 0)], &cfg)
            .with_overload_steering();
        // 先直接占满信号量（不登记任何会话）
        let held = s.try_lease("cx-busy").unwrap();
        // 尝试用新会话 t-fail 领租约：因为并发满必须失败，且绝不能把 t-fail 泄漏进 codex_threads
        let attempt = s.try_lease_selected("cx-busy", Some("t-fail"));
        assert!(matches!(attempt, LeaseAttempt::Busy));
        assert_eq!(
            s.status_snapshot()[0].active_threads,
            0,
            "失败的 try_lease 绝不能占用 codex_threads 槽位"
        );
        drop(held);

        // 打开 start_spacing_ms 后，连续第二次 try_lease_selected 必须在同一临界区被 SpacingWait 拦下
        // （使用独立调度器与干净账号，避免上半段 `held` 刚刚记录的 last_start_at 提前拦下 `first`）。
        let s_spacing = AccountScheduler::new(
            vec![codex_acct("cx-spacing", 1, 0)],
            &SchedulerConfig {
                codex_max_active_threads: 3,
                codex_start_spacing_ms: 5000,
                codex_default_affinity_hold_ms: 0,
                ..SchedulerConfig::default()
            },
        )
        .with_overload_steering();
        let first = s_spacing.try_lease_selected("cx-spacing", Some("t-ok"));
        assert!(matches!(first, LeaseAttempt::Acquired(_)));
        drop(first);
        let second = s_spacing.try_lease_selected("cx-spacing", Some("t-ok-2"));
        assert!(
            matches!(second, LeaseAttempt::SpacingWait(_)),
            "同一临界区必须拦截并发/紧邻击穿 start_spacing"
        );
        assert_eq!(
            s_spacing.status_snapshot()[0].active_threads,
            1,
            "被 SpacingWait 拦下的新会话同样不能占用 codex_threads"
        );
    }

    #[test]
    fn codex_diagnostics_auto_cools_on_user_risk_and_consecutive_zero_reasoning() {
        let s = AccountScheduler::new(
            vec![codex_acct("cx-risk", 1, 0), codex_acct("cx-zero", 1, 0)],
            &SchedulerConfig::default(),
        )
        .with_overload_steering();

        let risk = gw_core::NativeDiagnostics {
            is_user_risk: true,
            sb_reasons: Some("user_risk".into()),
            ..Default::default()
        };
        assert_eq!(s.report_codex_diagnostics("cx-risk", &risk), Some("user_risk"));
        let snap = s.status_snapshot();
        let risk_row = snap.iter().find(|r| r.account_id == "cx-risk").unwrap();
        assert!(risk_row.disabled);
        assert_eq!(risk_row.reason, "degraded_cooldown");

        let missing = gw_core::NativeDiagnostics {
            reasoning_output_tokens: None,
            is_zero_reasoning_collapse: true,
            effort_req: Some("medium".into()),
            ..Default::default()
        };
        // 缺失 reasoning_tokens（None）绝不能误触发 15m 冷却
        for _ in 0..5 {
            assert_eq!(s.report_codex_diagnostics("cx-zero", &missing), None);
        }

        let zero = gw_core::NativeDiagnostics {
            reasoning_output_tokens: Some(0),
            is_zero_reasoning_collapse: true,
            effort_req: Some("medium".into()),
            ..Default::default()
        };
        let healthy = gw_core::NativeDiagnostics {
            reasoning_output_tokens: Some(120),
            ..Default::default()
        };
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        // 中间插入一次正常思考会清零连续塌陷计数
        assert_eq!(s.report_codex_diagnostics("cx-zero", &healthy), None);
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        assert_eq!(s.report_codex_diagnostics("cx-zero", &zero), None);
        assert_eq!(
            s.report_codex_diagnostics("cx-zero", &zero),
            Some("zero_reasoning_collapse")
        );
        let snap = s.status_snapshot();
        let zero_row = snap.iter().find(|r| r.account_id == "cx-zero").unwrap();
        assert!(zero_row.disabled);
        assert_eq!(zero_row.reason, "degraded_cooldown");
    }

    #[test]
    fn codex_watchlist_high_rate_triggers_cooldown_while_low_rate_passes() {
        let s = AccountScheduler::new(
            vec![
                codex_acct("cx-high", 1, 0),
                codex_acct("cx-low", 1, 0),
                codex_acct("cx-reroute", 1, 0),
                codex_acct("cx-unobserved", 1, 0),
                codex_acct("cx-normal-sb-false", 1, 0),
            ],
            &SchedulerConfig::default(),
        );
        let hit = gw_core::NativeDiagnostics {
            safety_buffering: Some(true),
            sb_engaged: 1,
            observed_terminal: true,
            ..Default::default()
        };
        let clean = gw_core::NativeDiagnostics {
            safety_buffering: Some(false),
            sb_engaged: 0,
            observed_terminal: true,
            ..Default::default()
        };
        let unobserved_fail = gw_core::NativeDiagnostics {
            safety_buffering: None,
            sb_engaged: 0,
            observed_terminal: false,
            ..Default::default()
        };

        // 0.178.0 / gpt-6.3-astra 健康回复 100% 带 safety_buffering=false & sb_engaged=0，连续 10 轮绝不误封
        for _ in 0..10 {
            assert_eq!(s.report_codex_diagnostics("cx-normal-sb-false", &clean), None);
        }
        assert!(
            !s.status_snapshot()
                .iter()
                .find(|r| r.account_id == "cx-normal-sb-false")
                .unwrap()
                .disabled
        );

        // 5/6 (83%) 实际触发安全缓冲（sb_engaged > 0）→ 在第 6 样本触发 watchlist_high_rate 冷却
        for _ in 0..4 {
            assert_eq!(s.report_codex_diagnostics("cx-high", &hit), None);
        }
        assert_eq!(s.report_codex_diagnostics("cx-high", &clean), None);
        assert_eq!(
            s.report_codex_diagnostics("cx-high", &hit),
            Some("watchlist_high_rate")
        );
        let snap = s.status_snapshot();
        let high_row = snap.iter().find(|r| r.account_id == "cx-high").unwrap();
        assert!(high_row.disabled);
        assert_eq!(high_row.reason, "degraded_cooldown");

        // 回归(R4 P2 #9): 4 次真实命中 + 多次无观测失败（observed_terminal=false）绝不能稀释滑窗；
        // 随后再补 2 次真实命中（累计 6/6）仍必须触发 watchlist_high_rate。
        for _ in 0..4 {
            assert_eq!(s.report_codex_diagnostics("cx-unobserved", &hit), None);
        }
        for _ in 0..5 {
            assert_eq!(
                s.report_codex_diagnostics("cx-unobserved", &unobserved_fail),
                None
            );
        }
        assert_eq!(s.report_codex_diagnostics("cx-unobserved", &hit), None);
        assert_eq!(
            s.report_codex_diagnostics("cx-unobserved", &hit),
            Some("watchlist_high_rate")
        );

        // 1/6 (17%) 不触发
        assert_eq!(s.report_codex_diagnostics("cx-low", &hit), None);
        for _ in 0..5 {
            assert_eq!(s.report_codex_diagnostics("cx-low", &clean), None);
        }
        let snap = s.status_snapshot();
        let low_row = snap.iter().find(|r| r.account_id == "cx-low").unwrap();
        assert!(!low_row.disabled);

        // rerouted 返回 Some("rerouted") 并进入软降权
        let rerouted = gw_core::NativeDiagnostics {
            rerouted: true,
            observed_terminal: true,
            ..Default::default()
        };
        assert_eq!(
            s.report_codex_diagnostics("cx-reroute", &rerouted),
            Some("rerouted")
        );
    }

    fn codex_os_account(id: &str, os_type: &str, max_concurrency: u32) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        extra.insert(
            "codex_os_type".to_owned(),
            serde_json::Value::String(os_type.to_owned()),
        );
        Arc::new(Account {
            account_id: id.to_owned(),
            provider: CODEX_PROVIDER.to_owned(),
            max_concurrency,
            disabled: false,
            created_at: 0,
            extra,
        })
    }

    #[tokio::test]
    async fn codex_soft_os_affinity_prefers_matching_os_and_falls_back_without_wasting_idle_accounts() {
        let cfg = SchedulerConfig {
            codex_max_active_threads: 0,
            codex_start_spacing_ms: 0,
            codex_default_affinity_hold_ms: 0,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![
                codex_os_account("linux-1", "Ubuntu", 1),
                codex_os_account("mac-1", "Mac OS", 1),
                codex_os_account("win-1", "Windows", 1),
            ],
            &cfg,
        )
        .with_overload_steering();

        // 1) Windows Desktop 优先选 Windows 号
        let win_hints = PickHints {
            preferred_os: Some(PreferredOs::Windows),
            ..PickHints::default()
        };
        let l_win = s
            .acquire_with_hints(Some("th-win-1"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l_win.account_id(), "win-1");

        // 2) Windows 号正忙时，新的 Windows Desktop 请求立即软回退到空闲 macOS 号（不浪费空闲号）
        let l_win_fb_mac = s
            .acquire_with_hints(Some("th-win-2"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l_win_fb_mac.account_id(), "mac-1");

        // 3) Windows 与 macOS 都忙时，再软回退到空闲存量 Linux 号
        let l_win_fb_linux = s
            .acquire_with_hints(Some("th-win-3"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l_win_fb_linux.account_id(), "linux-1");

        drop(l_win);
        drop(l_win_fb_mac);
        drop(l_win_fb_linux);

        // 4) macOS Desktop 优先选 macOS 号；macOS 忙时回退 Windows
        let mac_hints = PickHints {
            preferred_os: Some(PreferredOs::MacOs),
            ..PickHints::default()
        };
        let l_mac = s
            .acquire_with_hints(Some("th-mac-1"), &mac_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l_mac.account_id(), "mac-1");
        let l_mac_fb_win = s
            .acquire_with_hints(Some("th-mac-2"), &mac_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l_mac_fb_win.account_id(), "win-1");

        // 5) 已有会话 th-win-2 钉在 mac-1 上：即使释放 win-1 后，再次续传仍保持粘着原号不跳号
        drop(l_mac);
        drop(l_mac_fb_win);
        let l_pinned = s
            .acquire_with_hints(Some("th-win-2"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l_pinned.account_id(), "mac-1");
        drop(l_pinned);

        // 5b) 未识别具体 OS 的 Desktop 请求（DesktopAny）优先桌面 OS（macOS/Windows），两者皆忙时回退 Linux
        let any_desktop_hints = PickHints {
            preferred_os: Some(PreferredOs::DesktopAny),
            ..PickHints::default()
        };
        let l_any_1 = s
            .acquire_with_hints(Some("th-any-1"), &any_desktop_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert!(matches!(l_any_1.account_id(), "win-1" | "mac-1"));
        let l_any_2 = s
            .acquire_with_hints(Some("th-any-2"), &any_desktop_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert!(matches!(l_any_2.account_id(), "win-1" | "mac-1"));
        assert_ne!(l_any_1.account_id(), l_any_2.account_id());
        let l_any_3 = s
            .acquire_with_hints(Some("th-any-3"), &any_desktop_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l_any_3.account_id(), "linux-1");
        drop(l_any_1);
        drop(l_any_2);
        drop(l_any_3);

        // 6) CLI / OpenCode (preferred_os = None) 自由轮转全部账号（含存量 Linux 号）
        let cli_hints = PickHints::default();
        let mut seen = HashSet::new();
        for i in 0..3 {
            let lease = s
                .acquire_with_hints(
                    Some(&format!("th-cli-{i}")),
                    &cli_hints,
                    |_| true,
                    None,
                    false,
                    None,
                )
                .await
                .unwrap();
            seen.insert(lease.account_id().to_owned());
        }
        assert!(seen.contains("linux-1"), "CLI/OpenCode 应自由使用存量 Linux 号: {seen:?}");
        assert!(seen.contains("mac-1"), "CLI/OpenCode 应自由使用 macOS 号: {seen:?}");
        assert!(seen.contains("win-1"), "CLI/OpenCode 应自由使用 Windows 号: {seen:?}");
    }

    #[tokio::test]
    async fn codex_soft_os_affinity_respects_group_priority_tiers() {
        let cfg = SchedulerConfig {
            codex_max_active_threads: 0,
            codex_start_spacing_ms: 0,
            codex_default_affinity_hold_ms: 0,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![
                codex_os_account("win-0", "Windows", 1),
                codex_os_account("mac-0", "Mac OS", 1),
                codex_os_account("win-1", "Windows", 1),
            ],
            &cfg,
        )
        .with_overload_steering();
        // Tier 0（主力）= win-0, mac-0；Tier 1（兜底）= win-1
        let v = view(&[("win-0", 0), ("mac-0", 0), ("win-1", 10)]);
        let win_hints = PickHints {
            preferred_os: Some(PreferredOs::Windows),
            ..PickHints::default()
        };

        // 1) Tier 0 有空闲 Windows 号 → 选中 win-0
        let l1 = s
            .acquire_with_hints(Some("th-tier-1"), &win_hints, |_| true, Some(&v), false, None)
            .await
            .unwrap();
        assert_eq!(l1.account_id(), "win-0");

        // 2) Tier 0 win-0 忙但 mac-0 空闲：绝不得为凑 Windows 跳过 Tier 0 落入 Tier 1 win-1
        let l2 = s
            .acquire_with_hints(Some("th-tier-2"), &win_hints, |_| true, Some(&v), false, None)
            .await
            .unwrap();
        assert_eq!(l2.account_id(), "mac-0");

        // 3) Tier 0 全忙后才降层使用 Tier 1 win-1
        let l3 = s
            .acquire_with_hints(Some("th-tier-3"), &win_hints, |_| true, Some(&v), false, None)
            .await
            .unwrap();
        assert_eq!(l3.account_id(), "win-1");
    }

    /// 审查 S3 回归:非 3P 号被并发请求的 429 打进运行态冷却后,同一枚租约上「刷新后续发」
    /// 仍有效、追加调用仍放行(同 main);3P 号的运行态停用照旧中止续发。
    /// 已移除 / 配置停用 / 根凭据轮换对两类号都中止。
    #[test]
    fn runtime_cooldown_does_not_abort_same_lease_continuation_for_non_3p() {
        let kiro = acct("k1", 2, Some(1));
        let mut gp = (*acct("g1", 2, Some(1))).clone();
        gp.provider = "google-plan".into();
        gp.extra.insert("google_plan_enabled".into(), serde_json::json!(true));
        let sched = AccountScheduler::new(vec![kiro.clone(), Arc::new(gp)], &SchedulerConfig::default());
        let gk = sched.credential_gen("k1").unwrap();
        let gg = sched.credential_gen("g1").unwrap();
        sched.report_failure("k1", UpstreamErrorKind::RateLimited);
        sched.report_failure("g1", UpstreamErrorKind::RateLimited);
        assert!(sched.is_disabled("k1") && sched.is_disabled("g1"), "两号都进入运行态冷却");
        assert!(sched.is_lease_still_valid("k1", gk), "非 3P:并发 429 冷却不得令同租约续发失效");
        assert!(sched.note_upstream_call("k1", None), "非 3P:续发的追加调用照常放行");
        assert!(!sched.is_lease_still_valid("g1", gg), "3P:运行态停用照旧中止续发");
        assert!(!sched.note_upstream_call("g1", None));
        // 根凭据轮换(外部 sync 换 RT)对非 3P 同样中止。
        let mut rotated = (*kiro).clone();
        rotated.extra.insert("refresh_token".into(), serde_json::json!("rt-external"));
        sched.sync_accounts(vec![Arc::new(rotated)]);
        assert_ne!(sched.credential_gen("k1"), Some(gk), "外部换 RT 推进根凭据世代");
        assert!(!sched.is_lease_still_valid("k1", gk), "根凭据轮换后旧租约失效");
        // 移除后一律失效。
        sched.sync_accounts(vec![]);
        assert!(!sched.is_lease_still_valid("k1", gk));
        assert!(!sched.note_upstream_call("k1", None));
    }

    #[test]
    fn is_lease_still_valid_and_note_upstream_call_reject_missing_disabled_and_rotated() {
        let a = Arc::new(Account {
            account_id: "acct-v".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("rt-1")),
                ("access_token".into(), serde_json::json!("at-1")),
            ]),
        });
        let sched = AccountScheduler::new(vec![a.clone()], &SchedulerConfig::default());
        let g1 = sched.credential_gen("acct-v").unwrap();
        let at1 = sched.at_gen("acct-v").unwrap();
        assert!(sched.is_lease_still_valid("acct-v", g1));
        assert!(sched.note_upstream_call("acct-v", None));

        // H3：纯 AT 刷新只推进 at_gen，不推进 root_cred_gen，健康在途租约继续有效
        sched.queue_extra_for_credentials(
            &a,
            BTreeMap::from([("access_token".into(), serde_json::json!("at-2"))]),
        );
        let g_after_at = sched.credential_gen("acct-v").unwrap();
        let at2 = sched.at_gen("acct-v").unwrap();
        assert_eq!(g_after_at, g1, "纯 AT 刷新不得推进 root_cred_gen");
        assert_ne!(at2, at1, "纯 AT 刷新必须推进 at_gen");
        assert!(sched.is_lease_still_valid("acct-v", g1), "纯 AT 刷新不得令在途租约失效");

        // 本进程自身刷新轮换 RT（queue_extra_for_credentials）属于同一账号延续：
        // 只推进 at_gen，不推进 root_cred_gen，健康在途租约继续有效（不会中止当前请求/403 重试）
        let cur_before_rot = sched.account("acct-v").unwrap();
        sched.queue_extra_for_credentials(
            &cur_before_rot,
            BTreeMap::from([("refresh_token".into(), serde_json::json!("rt-2"))]),
        );
        let g_after_self_rot = sched.credential_gen("acct-v").unwrap();
        let at3 = sched.at_gen("acct-v").unwrap();
        assert_eq!(g_after_self_rot, g1, "自身刷新轮换 RT 不得推进 root_cred_gen");
        assert_ne!(at3, at2, "自身刷新轮换 RT 必须推进 at_gen");
        assert!(sched.is_lease_still_valid("acct-v", g1), "自身刷新轮换 RT 不得令在途租约失效");
        // 模拟自身刷新完成落库并确认（清空 pending_extra），随后外部 sync_accounts 换入新根凭据
        let pending_self = sched.pending_extra("acct-v");
        let persisted_self = sched.account("acct-v").unwrap();
        assert!(!sched.acknowledge_extra("acct-v", &pending_self, &persisted_self.extra));

        // 外部来源（sync_accounts）更换根凭据推进 root_cred_gen -> 旧 gen 失效
        let mut ext_rot = (*sched.account("acct-v").unwrap()).clone();
        ext_rot.extra.insert("refresh_token".into(), serde_json::json!("rt-external"));
        sched.sync_accounts(vec![Arc::new(ext_rot)]);
        let g2 = sched.credential_gen("acct-v").unwrap();
        assert_ne!(g2, g1);
        assert!(!sched.is_lease_still_valid("acct-v", g1));
        assert!(sched.is_lease_still_valid("acct-v", g2));

        // 非凭据字段不推进 credential_gen
        let cur = sched.account("acct-v").unwrap();
        sched.queue_extra(
            &cur,
            BTreeMap::from([("subscription_title".into(), serde_json::json!("ULTRA"))]),
        );
        assert_eq!(sched.credential_gen("acct-v"), Some(g2));

        // 停用账号后 is_lease_still_valid 与 note_upstream_call 均返回 false
        sched.report_failure("acct-v", UpstreamErrorKind::TokenInvalid);
        assert!(!sched.is_lease_still_valid("acct-v", g2));
        assert!(!sched.note_upstream_call("acct-v", None));

        // 移除账号后均返回 false
        sched.sync_accounts(vec![]);
        assert!(!sched.is_lease_still_valid("acct-v", g2));
        assert!(!sched.note_upstream_call("acct-v", None));
    }

    #[test]
    fn sync_accounts_clears_invalid_refresh_token_when_credentials_rotate() {
        let a = Arc::new(Account {
            account_id: "acct-m03".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("rt-1")),
                ("dpop_key".into(), serde_json::json!("dk-1")),
            ]),
        });
        let sched = AccountScheduler::new(vec![a.clone()], &SchedulerConfig::default());
        sched.report_failure("acct-m03", UpstreamErrorKind::TokenInvalid);
        assert!(sched.is_disabled("acct-m03"));

        // 凭据未变化时 sync 不误解除 InvalidRefreshToken
        sched.sync_accounts(vec![a.clone()]);
        assert!(sched.is_disabled("acct-m03"));

        // 凭据轮换后 sync 自动清除 InvalidRefreshToken
        let mut rotated = (*a).clone();
        rotated
            .extra
            .insert("refresh_token".into(), serde_json::json!("rt-2"));
        rotated
            .extra
            .insert("dpop_key".into(), serde_json::json!("dk-2"));
        sched.sync_accounts(vec![Arc::new(rotated)]);
        assert!(!sched.is_disabled("acct-m03"));
    }

    #[test]
    fn google_plan_is_exempt_from_warmup_cap() {
        let now = unix_now();
        let mut cfg = SchedulerConfig::default();
        cfg.warmup_enabled = true;
        cfg.warmup_phase1_hours = 24;
        cfg.warmup_phase1_rpm = 2;

        let gp = Arc::new(Account {
            account_id: "gp-new".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: now,
            extra: BTreeMap::from([("priority".into(), serde_json::json!(100))]),
        });
        let kiro = Arc::new(Account {
            account_id: "kiro-new".into(),
            provider: "kiro".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: now,
            extra: BTreeMap::from([("priority".into(), serde_json::json!(100))]),
        });
        let sched = AccountScheduler::new(vec![gp, kiro], &cfg);
        // 默认 google_plan.warmup_enabled = false，3P 新号默认不进 Kiro 暖机，kiro 对照组仍正常暖机
        let snaps_off = sched.status_snapshot();
        let gp_snap_off = snaps_off.iter().find(|s| s.account_id == "gp-new").unwrap();
        let kiro_snap = snaps_off.iter().find(|s| s.account_id == "kiro-new").unwrap();
        assert_eq!(gp_snap_off.warmup_phase, None, "默认 warmup_enabled=false 时 google-plan 豁免暖机");
        assert_eq!(gp_snap_off.rpm_limit, None);
        assert_eq!(kiro_snap.warmup_phase, Some(0), "kiro 对照组仍正常暖机");
        assert_eq!(kiro_snap.rpm_limit, Some(2));

        // 显式开启 google_plan.warmup_enabled 后，google-plan 新号进入暖机
        let mut gp_on = gw_core::config::GooglePlanSchedulerConfig::default();
        gp_on.warmup_enabled = true;
        sched.update_google_plan_config(&gp_on);
        let snaps_on = sched.status_snapshot();
        let gp_snap_on = snaps_on.iter().find(|s| s.account_id == "gp-new").unwrap();
        assert_eq!(gp_snap_on.warmup_phase, Some(0), "warmup_enabled=true 时 google-plan 新号须参与暖机");
        assert_eq!(gp_snap_on.rpm_limit, Some(2));
    }

    #[test]
    fn with_quota_window_state_quarantines_corrupt_json_and_starts_clean() {
        let path = std::env::temp_dir().join(format!(
            "corrupt-quota-window-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, b"{corrupt json").unwrap();
        let gp = Arc::new(Account {
            account_id: "gp-corrupt".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        });
        let sched = AccountScheduler::new(vec![gp], &SchedulerConfig::default())
            // 损坏的 quota-window 文件不得阻断启动(构造本身已不可失败)。
            .with_quota_window_state(path.clone());
        assert!(!sched.is_disabled("gp-corrupt"));
        assert!(!path.exists(), "原损坏文件应已被移走");
        let mut corrupt_os = path.as_os_str().to_os_string();
        corrupt_os.push(".corrupt");
        let corrupt_path = std::path::PathBuf::from(corrupt_os);
        assert!(corrupt_path.exists(), "损坏文件应被隔离为 .corrupt");
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), b"{corrupt json");
        let _ = std::fs::remove_file(&corrupt_path);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sync_accounts_root_credential_change_clears_all_runtime_disables_and_saved_quota() {
        let path = std::env::temp_dir().join(format!(
            "root-cred-clear-{}.json",
            uuid::Uuid::new_v4()
        ));
        let make_acc = |id: &str, rt: &str, dpop: &str, sub: &str| {
            Arc::new(Account {
                account_id: id.into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([
                    ("refresh_token".into(), serde_json::json!(rt)),
                    ("dpop_key".into(), serde_json::json!(dpop)),
                    ("sub".into(), serde_json::json!(sub)),
                ]),
            })
        };
        let a_qw = make_acc("a-qw", "rt-1", "dk-1", "s-1");
        let a_qe = make_acc("a-qe", "rt-1", "dk-1", "s-2");
        let a_rl = make_acc("a-rl", "rt-1", "dk-1", "s-3");
        let a_tmf = make_acc("a-tmf", "rt-1", "dk-1", "s-4");
        let a_irt = make_acc("a-irt", "rt-1", "dk-1", "s-5");
        let mut cfg = SchedulerConfig::default();
        cfg.max_failures = 1;
        let sched = AccountScheduler::new(
            vec![a_qw.clone(), a_qe.clone(), a_rl.clone(), a_tmf.clone(), a_irt.clone()],
            &cfg,
        )
        .with_quota_window_state(path.clone());

        let err_qw = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "qw")
            .with_quota_resets_at(unix_now() + 86_400);
        sched.report_upstream_failure("a-qw", &err_qw, 0);
        sched.mark_model_unavailable("a-qw", "gemini-4-neon");
        sched.mark_guard_blocked("a-qw", "guard_blocked: scope=lane code=test field=hdr");
        sched.report_failure("a-qe", UpstreamErrorKind::QuotaExhausted);
        sched.report_failure("a-rl", UpstreamErrorKind::RateLimited);
        sched.report_failure("a-tmf", UpstreamErrorKind::ServerError);
        sched.report_failure("a-irt", UpstreamErrorKind::TokenInvalid);

        for id in ["a-qw", "a-qe", "a-rl", "a-tmf", "a-irt"] {
            assert!(sched.is_disabled(id), "{id} 应处于运行时禁用态");
        }
        assert!(path.exists(), "a-qw 应已持久化 quota-window");

        // 仅改 access_token 不应清除 QuotaWindow
        let mut at_only = (*a_qw).clone();
        at_only.extra.insert("access_token".into(), serde_json::json!("at-new"));
        sched.sync_accounts(vec![
            Arc::new(at_only),
            a_qe.clone(),
            a_rl.clone(),
            a_tmf.clone(),
            a_irt.clone(),
        ]);
        assert!(sched.is_disabled("a-qw"), "仅改 access_token 不得误清 QuotaWindow");

        // 根身份凭据变更（refresh_token / dpop_key / refresh_key / sub）后清除所有运行时禁用与持久配额窗
        let mut b_qw = (*a_qw).clone();
        b_qw.extra.insert("refresh_token".into(), serde_json::json!("rt-2"));
        let mut b_qe = (*a_qe).clone();
        b_qe.extra.insert("dpop_key".into(), serde_json::json!("dk-2"));
        let mut b_rl = (*a_rl).clone();
        b_rl.extra.insert("sub".into(), serde_json::json!("s-3-new"));
        let mut b_tmf = (*a_tmf).clone();
        b_tmf.extra.insert("refresh_key".into(), serde_json::json!("rk-2"));
        let mut b_irt = (*a_irt).clone();
        b_irt.extra.insert("refresh_token".into(), serde_json::json!("rt-2"));

        let out = sched.sync_accounts(vec![
            Arc::new(b_qw),
            Arc::new(b_qe),
            Arc::new(b_rl),
            Arc::new(b_tmf),
            Arc::new(b_irt),
        ]);
        assert_eq!(out.credentials_changed.len(), 5);
        for id in ["a-qw", "a-qe", "a-rl", "a-tmf", "a-irt"] {
            assert!(!sched.is_disabled(id), "{id} 根凭据变更后应清除运行时禁用");
        }
        assert!(!sched.is_model_unavailable("a-qw", "gemini-4-neon"));
        assert!(
            sched
                .status_snapshot()
                .iter()
                .find(|s| s.account_id == "a-qw")
                .unwrap()
                .guard_blocked
                .is_none()
        );
        // 持久化文件也已清除 a-qw 的 quota_window
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(persisted.get("a-qw").is_none(), "save_quota_window(None) 应清除持久化记录");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sync_accounts_does_not_auto_clear_non_3p_or_suspended_accounts_and_proxy_edit_keeps_non_3p_gen() {
        let make = |id: &str, provider: &str, rt: &str, proxy: &str| {
            Arc::new(Account {
                account_id: id.into(),
                provider: provider.into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([
                    ("refresh_token".into(), serde_json::json!(rt)),
                    ("proxy".into(), serde_json::json!(proxy)),
                ]),
            })
        };
        let kiro_acc = make("kiro-1", "kiro", "rt-old", "http://p1:8080");
        let agy_acc = make("agy-1", "agy", "rt-old", "http://p1:8080");
        let gp_susp = make("gp-susp", "google-plan", "rt-old", "http://p1:8080");
        let sched = AccountScheduler::new(
            vec![kiro_acc.clone(), agy_acc.clone(), gp_susp.clone()],
            &SchedulerConfig::default(),
        );

        let kiro_gen0 = sched.credential_gen("kiro-1").unwrap();
        let agy_gen0 = sched.credential_gen("agy-1").unwrap();

        // 1) 非 3P 账号改代理不得推进 root_cred_gen、不得中止在途租约
        let mut kiro_p2 = (*kiro_acc).clone();
        kiro_p2.extra.insert("proxy".into(), serde_json::json!("http://p2:8080"));
        let mut agy_p2 = (*agy_acc).clone();
        agy_p2.extra.insert("proxy".into(), serde_json::json!("http://p2:8080"));
        sched.sync_accounts(vec![Arc::new(kiro_p2.clone()), Arc::new(agy_p2.clone()), gp_susp.clone()]);
        assert_eq!(sched.credential_gen("kiro-1").unwrap(), kiro_gen0, "kiro 改代理不得推进世代号");
        assert_eq!(sched.credential_gen("agy-1").unwrap(), agy_gen0, "agy 改代理不得推进世代号");
        assert!(sched.is_lease_still_valid("kiro-1", kiro_gen0));
        assert!(sched.is_lease_still_valid("agy-1", agy_gen0));

        // 2) 非 3P 账号运行时禁用（含 QuotaExhausted / TemporarilyBlocked）在 sync 换 RT 时不自动解禁；
        //    google-plan 被封/暂停态（TemporarilyBlocked）同样不得因重导 RT 自动回池。
        sched.report_failure("kiro-1", UpstreamErrorKind::QuotaExhausted);
        sched.report_failure("agy-1", UpstreamErrorKind::TemporarilyBlocked);
        sched.report_failure("gp-susp", UpstreamErrorKind::TemporarilyBlocked);
        assert!(sched.is_disabled("kiro-1"));
        assert!(sched.is_disabled("agy-1"));
        assert!(sched.is_disabled("gp-susp"));

        let mut kiro_rt2 = kiro_p2;
        kiro_rt2.extra.insert("refresh_token".into(), serde_json::json!("rt-new"));
        let mut agy_rt2 = agy_p2;
        agy_rt2.extra.insert("refresh_token".into(), serde_json::json!("rt-new"));
        let mut gp_rt2 = (*gp_susp).clone();
        gp_rt2.extra.insert("refresh_token".into(), serde_json::json!("rt-new"));
        sched.sync_accounts(vec![Arc::new(kiro_rt2), Arc::new(agy_rt2), Arc::new(gp_rt2)]);

        assert!(sched.is_disabled("kiro-1"), "kiro 不得在 sync 换 RT 时自动清运行时禁用");
        assert!(sched.is_disabled("agy-1"), "agy 不得在 sync 换 RT 时自动清运行时禁用");
        assert!(sched.is_disabled("gp-susp"), "google-plan 封禁/暂停态不得因重导 RT 自动回池");
    }

    #[test]
    fn mark_guard_blocked_dedups_google_plan_at_lane_scope() {
        let a1 = Arc::new(Account {
            account_id: "gp-1".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        });
        let a2 = Arc::new(Account {
            account_id: "gp-2".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        });
        let sched = AccountScheduler::new(vec![a1, a2], &SchedulerConfig::default());
        let msg = "guard_blocked: scope=lane code=inference_dpop_required field=www-authenticate";
        let t0 = Instant::now();
        let e1 = sched.mark_guard_blocked_at("gp-1", msg, t0, 1000);
        assert!(e1.should_notify, "首条 google-plan 守卫告警应触发通知");
        let e2 = sched.mark_guard_blocked_at("gp-2", msg, t0 + Duration::from_secs(10), 1010);
        assert!(
            !e2.should_notify,
            "google-plan 不同账号同 code/field 在冷却窗内应按通道级去重"
        );
        let e3 = sched.mark_guard_blocked_at(
            "google-plan",
            msg,
            t0 + Duration::from_secs(20),
            1020,
        );
        assert!(!e3.should_notify, "oauth_exchange 复用 google-plan 通道键亦去重");
        let e4 = sched.mark_guard_blocked_at(
            "gp-2",
            msg,
            t0 + GUARD_NOTIFY_COOLDOWN + Duration::from_secs(1),
            5000,
        );
        assert!(e4.should_notify, "超过去重冷却后应允许再次告警");
    }

    #[test]
    fn acknowledge_extra_root_credential_rotation_clears_runtime_disables_and_respects_config_disabled() {
        let path = std::env::temp_dir().join(format!(
            "ack-root-cred-clear-{}.json",
            uuid::Uuid::new_v4()
        ));
        let make_acc = |id: &str, disabled: bool| {
            Arc::new(Account {
                account_id: id.into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled,
                created_at: 0,
                extra: BTreeMap::from([
                    ("refresh_token".into(), serde_json::json!("rt-old")),
                    ("dpop_key".into(), serde_json::json!("dk-old")),
                    ("access_token".into(), serde_json::json!("at-old")),
                ]),
            })
        };
        let a_qw = make_acc("ack-qw", false);
        let a_irt = make_acc("ack-irt", false);
        let a_cfg_off = make_acc("ack-cfg-off", true);
        let sched = AccountScheduler::new(
            vec![a_qw.clone(), a_irt.clone(), a_cfg_off.clone()],
            &SchedulerConfig::default(),
        )
        .with_quota_window_state(path.clone());

        // 置运行态禁用、持久化 quota-window、model_unavailable、guard_blocked 与脏 pending_extra
        let err_qw = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "qw")
            .with_quota_resets_at(unix_now() + 86_400);
        sched.report_upstream_failure("ack-qw", &err_qw, 0);
        sched.mark_model_unavailable("ack-qw", "gemini-4-neon");
        sched.mark_guard_blocked("ack-qw", "guard_blocked: scope=lane code=test field=hdr");
        sched.report_failure("ack-irt", UpstreamErrorKind::TokenInvalid);

        for acc in [&a_qw, &a_irt, &a_cfg_off] {
            assert!(!sched.queue_extra_for_credentials(
                acc,
                BTreeMap::from([("access_token".into(), serde_json::json!("at-dirty"))]),
            ));
        }

        // 模拟 DB 根凭据已轮换 -> acknowledge_extra 收到新 actual
        let rotated_actual: BTreeMap<String, serde_json::Value> = BTreeMap::from([
            ("refresh_token".into(), serde_json::json!("rt-new")),
            ("dpop_key".into(), serde_json::json!("dk-new")),
            ("access_token".into(), serde_json::json!("at-new")),
        ]);
        for id in ["ack-qw", "ack-irt", "ack-cfg-off"] {
            let written = sched.pending_extra(id);
            assert!(sched.acknowledge_extra(id, &written, &rotated_actual));
        }

        assert!(!sched.is_disabled("ack-qw"), "acknowledge_extra 必须清除 QuotaWindow 禁用");
        assert!(!sched.is_disabled("ack-irt"), "acknowledge_extra 必须清除 InvalidRefreshToken 禁用");
        assert!(sched.is_disabled("ack-cfg-off"), "config_disabled 账号绝不可因根凭据轮换解除禁用");
        assert!(!sched.is_model_unavailable("ack-qw", "gemini-4-neon"));
        assert!(
            sched
                .status_snapshot()
                .iter()
                .find(|s| s.account_id == "ack-qw")
                .unwrap()
                .guard_blocked
                .is_none()
        );
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            persisted.get("ack-qw").is_none(),
            "acknowledge_extra 必须清除 quota-window-*.json 持久化记录"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn stale_cred_gen_skips_quota_rate_limit_failures_token_invalid_and_model_unavailable() {
        let make_gp = |id: &str, rt: &str| {
            Arc::new(Account {
                account_id: id.into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([
                    ("refresh_token".into(), serde_json::json!(rt)),
                    ("dpop_key".into(), serde_json::json!("dk-1")),
                ]),
            })
        };
        let mut cfg = SchedulerConfig::default();
        cfg.max_failures = 1;
        let sched = AccountScheduler::new(vec![make_gp("gp-m1", "rt-old")], &cfg);
        let old_gen = sched.credential_gen("gp-m1").unwrap();

        // 轮换凭据推进 credential_gen
        sched.sync_accounts(vec![make_gp("gp-m1", "rt-new")]);
        let new_gen = sched.credential_gen("gp-m1").unwrap();
        assert_ne!(new_gen, old_gen);

        // 旧世代迟到的 QuotaExhausted(31d QuotaWindow) / RateLimited / ServerError(TooManyFailures) /
        // TokenInvalid / ModelNotAvailable 全部必须被忽略
        let err_qw = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "31d")
            .with_quota_resets_at(unix_now() + 31 * 86_400);
        sched.report_upstream_failure_for_cred_gen("gp-m1", &err_qw, 0, old_gen);
        assert!(!sched.is_disabled("gp-m1"), "旧世代 31d QuotaWindow 不得锁死新凭据");

        let mut err_rl = gw_core::error::UpstreamError::new(UpstreamErrorKind::RateLimited, "429");
        err_rl.quota_retry_after = Some(Duration::from_secs(60));
        sched.report_upstream_failure_for_cred_gen("gp-m1", &err_rl, 0, old_gen);
        assert!(!sched.is_disabled("gp-m1"), "旧世代 RateLimited 不得冷却新凭据");

        let err_500 = gw_core::error::UpstreamError::new(UpstreamErrorKind::ServerError, "500");
        sched.report_upstream_failure_for_cred_gen("gp-m1", &err_500, 0, old_gen);
        assert!(!sched.is_disabled("gp-m1"), "旧世代 ServerError 不得触发 TooManyFailures");

        let err_ti = gw_core::error::UpstreamError::new(UpstreamErrorKind::TokenInvalid, "401");
        sched.report_upstream_failure_for_cred_gen("gp-m1", &err_ti, 0, old_gen);
        assert!(!sched.is_disabled("gp-m1"), "旧世代 TokenInvalid 不得禁用新凭据");

        sched.mark_model_unavailable_for_cred_gen("gp-m1", "gemini-4-neon", old_gen);
        assert!(
            !sched.is_model_unavailable("gp-m1", "gemini-4-neon"),
            "旧世代 ModelNotAvailable 不得标记新凭据"
        );

        // 当前世代（new_gen）的上报照常生效
        sched.mark_model_unavailable_for_cred_gen("gp-m1", "gemini-4-neon", new_gen);
        assert!(sched.is_model_unavailable("gp-m1", "gemini-4-neon"));
        sched.report_upstream_failure_for_cred_gen("gp-m1", &err_qw, 0, new_gen);
        assert!(sched.is_disabled("gp-m1"));
    }

    #[test]
    fn quota_window_state_skips_stale_window_after_offline_credential_rotation_and_supports_legacy() {
        let path = std::env::temp_dir().join(format!(
            "offline-rot-qw-{}.json",
            uuid::Uuid::new_v4()
        ));
        let make_gp = |id: &str, rt: &str, dpop: &str| {
            Arc::new(Account {
                account_id: id.into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([
                    ("refresh_token".into(), serde_json::json!(rt)),
                    ("dpop_key".into(), serde_json::json!(dpop)),
                ]),
            })
        };

        // 1) 进程 1：记录 20 天额度窗并持久化（含非敏感 cred_fp，不含原始凭据）
        let acc_old = make_gp("gp-off", "1//secret-rt-old", "secret-dpop-old");
        let s1 = AccountScheduler::new(vec![acc_old.clone()], &SchedulerConfig::default())
            .with_quota_window_state(path.clone());
        let resets_at = unix_now() + 20 * 86_400;
        let err = gw_core::error::UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "monthly")
            .with_quota_resets_at(resets_at);
        s1.report_upstream_failure("gp-off", &err, 0);
        assert!(s1.is_disabled("gp-off"));
        let raw_json = std::fs::read_to_string(&path).unwrap();
        assert!(!raw_json.contains("secret-rt-old"), "持久化文件绝不得含明文 RT");
        assert!(!raw_json.contains("secret-dpop-old"), "持久化文件绝不得含明文 DPoP");
        assert!(raw_json.contains("cred_fp"), "应记录非敏感 cred_fp: {raw_json}");

        // 2) 未轮换凭据重启 -> 正常恢复 QuotaWindow
        let s_same = AccountScheduler::new(vec![acc_old], &SchedulerConfig::default())
            .with_quota_window_state(path.clone());
        assert!(s_same.is_disabled("gp-off"), "同凭据重启应恢复 QuotaWindow");

        // 3) 离线轮换凭据后重启 -> cred_fp 不匹配，跳过恢复并从持久化文件清理
        let acc_new = make_gp("gp-off", "1//secret-rt-new", "secret-dpop-new");
        let s_rot = AccountScheduler::new(vec![acc_new.clone()], &SchedulerConfig::default())
            .with_quota_window_state(path.clone());
        assert!(
            !s_rot.is_disabled("gp-off"),
            "离线轮换凭据后重启不得恢复旧凭据的 QuotaWindow"
        );
        let persisted_after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(persisted_after.get("gp-off").is_none());

        // 4) 兼容旧格式裸 i64 时间戳 JSON 文件
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({ "gp-off": resets_at })).unwrap(),
        )
        .unwrap();
        let s_legacy = AccountScheduler::new(vec![acc_new], &SchedulerConfig::default())
            .with_quota_window_state(path.clone());
        assert!(
            s_legacy.is_disabled("gp-off"),
            "旧版裸 i64 时间戳格式必须向后兼容正常恢复"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn google_plan_explicit_retry_after_takes_precedence_over_queue_enabled_pacing() {
        let gp = Arc::new(Account {
            account_id: "gp-q".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([("queue_enabled".into(), serde_json::json!(true))]),
        });
        let cfg = SchedulerConfig {
            rate_limit_pace_ms: 500,
            rate_limit_pace_max_strikes: 0,
            rate_limit_cooldown_secs: 10,
            ..Default::default()
        };
        let sched = AccountScheduler::new(vec![gp], &cfg);
        let mut err = gw_core::error::UpstreamError::new(UpstreamErrorKind::RateLimited, "429 burst");
        err.quota_retry_after = Some(Duration::from_secs(45));
        sched.report_upstream_failure("gp-q", &err, 0);

        let snap = sched.status_snapshot();
        assert!(
            snap[0].disabled,
            "google-plan 带显式 quota_retry_after 时不得被 queue_enabled 降级为毫秒 pacing"
        );
        assert_eq!(snap[0].reason, "rate_limited");
        assert!(
            (40..=46).contains(&snap[0].cooldown_remaining_secs),
            "应按显式 45s 冷却而非 500ms pacing，实际 {}s",
            snap[0].cooldown_remaining_secs
        );
        assert_eq!(sched.queue_stats().paced_total, 0);
    }

    #[test]
    fn sync_accounts_bumps_cred_gen_on_route_proxy_channel_or_disabled_changes() {
        let base = Account {
            account_id: "acc-route".into(),
            provider: "agy".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("1//agy-rt")),
                ("proxy".into(), serde_json::json!("http://p1:8080")),
                ("google_plan_proxy".into(), serde_json::json!("http://gp1:8080")),
                ("agy_disabled".into(), serde_json::json!(false)),
                ("google_plan_enabled".into(), serde_json::json!(true)),
            ]),
        };
        let sched = AccountScheduler::new(vec![Arc::new(base.clone())], &SchedulerConfig::default());
        let g0 = sched.credential_gen("acc-route").unwrap();
        assert!(sched.is_lease_still_valid("acc-route", g0));

        // 1) 非 3P 宿主 AGY 改 proxy 不推进 credential_gen（不打断非 3P 在途租约）
        let mut a1 = base.clone();
        a1.extra.insert("proxy".into(), serde_json::json!("http://p2:8080"));
        sched.sync_accounts(vec![Arc::new(a1.clone())]);
        let g1 = sched.credential_gen("acc-route").unwrap();
        assert_eq!(g1, g0);
        assert!(sched.is_lease_still_valid("acc-route", g0));

        // 2) agy_disabled 置为 true -> 推进 credential_gen 且 is_lease_still_valid 返回 false
        let mut a2 = a1.clone();
        a2.extra
            .insert("agy_disabled".into(), serde_json::json!(true));
        sched.sync_accounts(vec![Arc::new(a2.clone())]);
        let g2 = sched.credential_gen("acc-route").unwrap();
        assert_ne!(g2, g1);
        assert!(!sched.is_lease_still_valid("acc-route", g2));

        // 3) disabled 翻转 -> 推进 credential_gen
        let mut a3 = a2;
        a3.disabled = true;
        sched.sync_accounts(vec![Arc::new(a3)]);
        let g3 = sched.credential_gen("acc-route").unwrap();
        assert_ne!(g3, g2);
        assert!(!sched.is_lease_still_valid("acc-route", g3));

        // 4) google-plan 账号：proxy / google_plan_proxy / google_plan_enabled / disabled 变更均推进 credential_gen
        let gp_base = Account {
            account_id: "gp-route".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("1//gp-rt")),
                ("proxy".into(), serde_json::json!("http://p1:8080")),
                ("google_plan_proxy".into(), serde_json::json!("http://gp1:8080")),
                ("google_plan_enabled".into(), serde_json::json!(true)),
            ]),
        };
        let gp_sched =
            AccountScheduler::new(vec![Arc::new(gp_base.clone())], &SchedulerConfig::default());
        let gg0 = gp_sched.credential_gen("gp-route").unwrap();
        let mut g1_acc = gp_base.clone();
        g1_acc.extra.insert("proxy".into(), serde_json::json!("http://p2:8080"));
        gp_sched.sync_accounts(vec![Arc::new(g1_acc.clone())]);
        let gg1 = gp_sched.credential_gen("gp-route").unwrap();
        assert_ne!(gg1, gg0);
        assert!(!gp_sched.is_lease_still_valid("gp-route", gg0));

        let mut g2_acc = g1_acc.clone();
        g2_acc
            .extra
            .insert("google_plan_proxy".into(), serde_json::json!("http://gp2:8080"));
        gp_sched.sync_accounts(vec![Arc::new(g2_acc.clone())]);
        let gg2 = gp_sched.credential_gen("gp-route").unwrap();
        assert_ne!(gg2, gg1);

        let mut g3_acc = g2_acc;
        g3_acc
            .extra
            .insert("google_plan_enabled".into(), serde_json::json!(false));
        gp_sched.sync_accounts(vec![Arc::new(g3_acc)]);
        let gg3 = gp_sched.credential_gen("gp-route").unwrap();
        assert_ne!(gg3, gg2);
    }

    #[tokio::test]
    async fn h2_shared_lane_limits_enforces_cross_lane_concurrency_and_rpm() {
        let shared = Arc::new(SharedLaneLimits::default());
        let host_acc = Arc::new(Account {
            account_id: "dual-1".into(),
            provider: "agy".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([("rpm_limit".into(), serde_json::json!(1))]),
        });
        let tp_acc = Arc::new(Account {
            account_id: "dual-1".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([("rpm_limit".into(), serde_json::json!(1))]),
        });
        let fast_gp = gw_core::config::GooglePlanSchedulerConfig {
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            tenant_subset_size: 0,
            ..Default::default()
        };
        let host = AccountScheduler::new(vec![host_acc.clone()], &SchedulerConfig::default())
            .with_shared_limits(shared.clone())
            .with_google_plan_config(&fast_gp);
        let tp = AccountScheduler::new(vec![tp_acc.clone()], &SchedulerConfig::default())
            .with_shared_limits(shared.clone())
            .with_google_plan_config(&fast_gp);

        // 1) Shared concurrency = 1: holding lease on 3P blocks host AGY acquire immediately.
        let lease_tp = tp
            .acquire_with_hints(
                None,
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .expect("3P should acquire first slot");
        let host_err = host
            .acquire_with_hints(
                None,
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .err()
            .expect("host AGY must be blocked while 3P holds slot");
        assert!(
            matches!(host_err, AcquireError::AllBusy | AcquireError::AllRpmLimited),
            "holding 3P concurrency/RPM must block host AGY on same account_id, got {host_err:?}"
        );

        // 2) After releasing 3P lease, shared RPM=1 hit still blocks host AGY with AllRpmLimited.
        drop(lease_tp);
        let host_rpm_err = host
            .acquire_with_hints(
                None,
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .err()
            .expect("host AGY must see shared RPM exhaustion");
        assert!(
            matches!(host_rpm_err, AcquireError::AllRpmLimited),
            "3P RPM consumption must share RPM budget with host AGY, got {host_rpm_err:?}"
        );

        // 3) Syncing higher max_concurrency=2 updates shared semaphore permits across both lanes.
        let mut host_acc2 = (*host_acc).clone();
        host_acc2.max_concurrency = 2;
        host_acc2.extra.insert("rpm_limit".into(), serde_json::json!(10));
        let mut tp_acc2 = (*tp_acc).clone();
        tp_acc2.max_concurrency = 2;
        tp_acc2.extra.insert("rpm_limit".into(), serde_json::json!(10));
        host.sync_accounts(vec![Arc::new(host_acc2)]);
        tp.sync_accounts(vec![Arc::new(tp_acc2)]);
        let l1 = tp
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .expect("slot 1 on 3P");
        let l2 = host
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .expect("slot 2 on host AGY");
        let l3 = host
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await;
        assert!(matches!(l3, Err(AcquireError::AllBusy)));
        drop((l1, l2));
    }

    #[test]
    fn h3_at_refresh_preserves_non_token_failures_while_filtering_stale_token_invalid() {
        let base = Account {
            account_id: "gp-h3".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("1//rt-same")),
                ("dpop_key".into(), serde_json::json!("dpop-same")),
                ("access_token".into(), serde_json::json!("at-v1")),
                ("expires_at".into(), serde_json::json!("2099-01-01T00:00:00Z")),
            ]),
        };
        let sched = AccountScheduler::new(vec![Arc::new(base.clone())], &SchedulerConfig::default());
        let root0 = sched.credential_gen("gp-h3").unwrap();
        let at0 = sched.at_gen("gp-h3").unwrap();

        // Hourly AT-only refresh via queue_extra_for_credentials: bumps ONLY at_gen, NOT root_cred_gen.
        let mut delta = BTreeMap::new();
        delta.insert("access_token".into(), serde_json::json!("at-v2"));
        delta.insert("expires_at".into(), serde_json::json!("2099-01-01T01:00:00Z"));
        assert!(!sched.queue_extra_for_credentials(&base, delta));
        let root1 = sched.credential_gen("gp-h3").unwrap();
        let at1 = sched.at_gen("gp-h3").unwrap();
        assert_eq!(root1, root0, "AT-only refresh must NOT advance root_cred_gen");
        assert_ne!(at1, at0, "AT-only refresh MUST advance at_gen");
        assert!(
            sched.is_lease_still_valid("gp-h3", root0),
            "in-flight lease with same root_cred_gen must remain valid after AT-only refresh"
        );

        // Stale-AT TokenInvalid (old at0) MUST be filtered out and NOT disable the account.
        let ti = gw_core::error::UpstreamError::new(UpstreamErrorKind::TokenInvalid, "stale at 401");
        sched.report_upstream_failure_for_gens("gp-h3", &ti, 0, root0, at0);
        assert!(
            !sched.is_disabled("gp-h3"),
            "stale-AT TokenInvalid must be ignored after AT refresh"
        );

        // Concurrent RateLimited & ModelNotAvailable with old at0 MUST NOT be discarded!
        sched.mark_model_unavailable_for_cred_gen("gp-h3", "gemini-4-neon", root0);
        assert!(sched.is_model_unavailable("gp-h3", "gemini-4-neon"));
        let mut rl = gw_core::error::UpstreamError::new(UpstreamErrorKind::RateLimited, "429");
        rl.quota_retry_after = Some(Duration::from_secs(60));
        sched.report_upstream_failure_for_gens("gp-h3", &rl, 0, root0, at0);
        assert!(
            sched.is_disabled("gp-h3"),
            "concurrent RateLimited must NOT be discarded by hourly AT refresh"
        );

        // Reset, then verify current-AT TokenInvalid DOES disable the account.
        assert!(sched.reset_account("gp-h3"));
        let root2 = sched.credential_gen("gp-h3").unwrap();
        let at2 = sched.at_gen("gp-h3").unwrap();
        sched.report_upstream_failure_for_gens("gp-h3", &ti, 0, root2, at2);
        assert!(sched.is_disabled("gp-h3"));
    }

    #[tokio::test]
    async fn phase3_tenant_subset_pins_to_k_accounts_and_fails_open() {
        let accounts: Vec<Arc<Account>> = (0..5)
            .map(|i| {
                Arc::new(Account {
                    account_id: format!("gp-t-{i}"),
                    provider: "google-plan".into(),
                    max_concurrency: 2,
                    disabled: false,
                    created_at: 0,
                    extra: BTreeMap::new(),
                })
            })
            .collect();
        let sched = AccountScheduler::new(accounts, &SchedulerConfig::default())
            .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
                start_spacing_min_ms: 0,
                start_spacing_max_ms: 0,
                warmup_enabled: false,
                tenant_subset_size: 2,
                ..Default::default()
            });
        let hints = PickHints {
            tenant_key: Some("tenant-alpha"),
            ..Default::default()
        };
        let mut seen = std::collections::HashSet::new();
        for _ in 0..8 {
            let lease = sched
                .acquire_with_hints(None, &hints, |_| true, None, false, Some(Instant::now()))
                .await
                .unwrap();
            seen.insert(lease.account_id().to_string());
        }
        assert!(
            !seen.is_empty() && seen.len() <= 2,
            "tenant_subset_size=2 must constrain picks to <=2 accounts, saw {seen:?}"
        );

        // Disabling the preferred subset must fail open to remaining healthy accounts.
        for id in &seen {
            sched.report_failure(id, UpstreamErrorKind::TokenInvalid);
        }
        let fallback = sched
            .acquire_with_hints(None, &hints, |_| true, None, false, Some(Instant::now()))
            .await
            .expect("must fail open outside tenant subset when subset is unavailable");
        assert!(!seen.contains(fallback.account_id()));
    }

    #[tokio::test]
    async fn phase3_google_plan_start_spacing_caps_and_quiet_hours() {
        let acc = Arc::new(Account {
            account_id: "gp-rhythm".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([("timezone".into(), serde_json::json!("UTC"))]),
        });
        let sched = AccountScheduler::new(vec![acc], &SchedulerConfig::default())
            .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
                start_spacing_min_ms: 60,
                start_spacing_max_ms: 60,
                warmup_enabled: false,
                tenant_subset_size: 0,
                hourly_request_cap: 2,
                daily_request_cap: 0,
                quiet_hours_enabled: false,
                ..Default::default()
            });

        // 1) Two consecutive acquires enforce >=60ms start spacing.
        let t0 = Instant::now();
        let l1 = sched
            .acquire_with_hints(
                None,
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(t0 + Duration::from_secs(2)),
            )
            .await
            .unwrap();
        drop(l1);
        let l2 = sched
            .acquire_with_hints(
                None,
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(t0 + Duration::from_secs(2)),
            )
            .await
            .unwrap();
        drop(l2);
        assert!(
            t0.elapsed() >= Duration::from_millis(50),
            "expected start_spacing wait >= 50ms, elapsed={:?}",
            t0.elapsed()
        );

        // 2) Third acquire hits hourly_request_cap=2 -> AllRpmLimited.
        let err_cap = sched
            .acquire_with_hints(
                None,
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .err()
            .expect("3rd acquire should hit hourly_request_cap");
        assert!(
            matches!(err_cap, AcquireError::AllRpmLimited),
            "hourly_request_cap=2 must block 3rd acquire with AllRpmLimited, got {err_cap:?}"
        );

        // 3) Quiet hours covering current UTC hour with quiet_hours_rpm=0 pauses dispatching.
        let utc_hour = ((unix_now().rem_euclid(86_400)) / 3600) as u8;
        sched.update_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            tenant_subset_size: 0,
            hourly_request_cap: 0,
            quiet_hours_enabled: true,
            quiet_hours_start: utc_hour,
            quiet_hours_end: (utc_hour + 1) % 24,
            quiet_hours_rpm: 0,
            ..Default::default()
        });
        let err_quiet = sched
            .acquire_with_hints(
                None,
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .err()
            .expect("quiet_hours_rpm=0 should pause dispatching");
        assert!(
            matches!(err_quiet, AcquireError::AllRpmLimited),
            "quiet_hours_rpm=0 during active quiet hour must return AllRpmLimited, got {err_quiet:?}"
        );
    }

    #[test]
    fn phase3_google_plan_cooldown_jitter_within_25_percent() {
        let acc = Arc::new(Account {
            account_id: "gp-jitter".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        });
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 100,
            ..Default::default()
        };
        let sched = AccountScheduler::new(vec![acc], &cfg);
        sched.report_failure("gp-jitter", UpstreamErrorKind::RateLimited);
        let snap = sched.status_snapshot();
        assert!(snap[0].disabled);
        assert!(
            (74..=126).contains(&snap[0].cooldown_remaining_secs),
            "expected ±25% jittered cooldown around 100s, got {}s",
            snap[0].cooldown_remaining_secs
        );
    }

    /// P2-H1：AGY 与嵌入式 3P 共享 RPM 窗口时，并发竞争 `rpm_limit=1`（`max_concurrency=2`）
    /// 必须原子裁决，跨通道绝不能超发成 2 次准入。
    #[tokio::test]
    async fn codex_p2_h1_atomic_shared_rpm_across_lanes_never_over_admits() {
        for _ in 0..20 {
            let shared = Arc::new(SharedLaneLimits::default());
            let mut extra = BTreeMap::new();
            extra.insert("rpm_limit".into(), serde_json::json!(1));
            let host_acc = Arc::new(Account {
                account_id: "dual-race".into(),
                provider: "agy".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: extra.clone(),
            });
            let tp_acc = Arc::new(Account {
                account_id: "dual-race".into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra,
            });
            let gp_cfg = gw_core::config::GooglePlanSchedulerConfig {
                start_spacing_min_ms: 0,
                start_spacing_max_ms: 0,
                warmup_enabled: false,
                tenant_subset_size: 0,
                ..Default::default()
            };
            let host = Arc::new(
                AccountScheduler::new(vec![host_acc], &SchedulerConfig::default())
                    .with_shared_limits(shared.clone()),
            );
            let tp = Arc::new(
                AccountScheduler::new(vec![tp_acc], &SchedulerConfig::default())
                    .with_shared_limits(shared)
                    .with_google_plan_config(&gp_cfg),
            );
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let b1 = barrier.clone();
            let h1 = host.clone();
            let t1 = tokio::spawn(async move {
                b1.wait().await;
                h1.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
                    .await
            });
            let b2 = barrier.clone();
            let p1 = tp.clone();
            let t2 = tokio::spawn(async move {
                b2.wait().await;
                p1.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
                    .await
            });
            let (r1, r2) = tokio::join!(t1, t2);
            let ok_count = usize::from(r1.unwrap().is_ok()) + usize::from(r2.unwrap().is_ok());
            assert_eq!(ok_count, 1, "rpm_limit=1 跨通道并发竞争必须严格只放行 1 个请求");
        }
    }

    /// P2-H2：并发上限热缩容（2 -> 1）与热扩容（1 -> 3）原地更新 `ConcurrencyGate`，
    /// 绝不替换信号量实例导致超额发放新许可。
    #[tokio::test]
    async fn codex_p2_h2_concurrency_gate_in_place_resize_never_over_allocates() {
        let shared = Arc::new(SharedLaneLimits::default());
        let make = |provider: &str, conc: u32| {
            Arc::new(Account {
                account_id: "dual-conc".into(),
                provider: provider.into(),
                max_concurrency: conc,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::new(),
            })
        };
        let gp_cfg = gw_core::config::GooglePlanSchedulerConfig {
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            tenant_subset_size: 0,
            ..Default::default()
        };
        let host = AccountScheduler::new(vec![make("agy", 2)], &SchedulerConfig::default())
            .with_shared_limits(shared.clone());
        let tp = AccountScheduler::new(vec![make("google-plan", 2)], &SchedulerConfig::default())
            .with_shared_limits(shared)
            .with_google_plan_config(&gp_cfg);

        // 同时占满 2 个并发槽（1 AGY + 1 3P）
        let l1 = host
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        let l2 = tp
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();

        // 仅 3P 先同步缩容到 1（模拟嵌入式先于宿主 sync）-> 绝不出现第 3 个许可
        tp.sync_accounts(vec![make("google-plan", 1)]);
        assert!(matches!(
            host.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now())).await,
            Err(AcquireError::AllBusy)
        ));
        assert!(matches!(
            tp.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now())).await,
            Err(AcquireError::AllBusy)
        ));
        host.sync_accounts(vec![make("agy", 1)]);

        // 释放 1 个后 active=1 == cap=1 -> 仍不得发新租约
        drop(l1);
        assert!(matches!(
            tp.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now())).await,
            Err(AcquireError::AllBusy)
        ));

        // 释放第 2 个后 active=0 < cap=1 -> 恢复放行 1 个
        drop(l2);
        let l3 = tp
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        assert!(matches!(
            host.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now())).await,
            Err(AcquireError::AllBusy)
        ));

        // 在持 1 个租约时扩容到 3 -> 最多再放行 2 个（总共 3 个，第 4 个拒）
        tp.sync_accounts(vec![make("google-plan", 3)]);
        host.sync_accounts(vec![make("agy", 3)]);
        let l4 = host
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        let l5 = tp
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        assert!(matches!(
            host.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now())).await,
            Err(AcquireError::AllBusy)
        ));
        drop((l3, l4, l5));
    }

    /// P2-H6：根凭据轮换后，旧世代迟到的 `TemporarilyBlocked` / `ModelNotAvailable` 必须被丢弃；
    /// 而纯小时级 AT 刷新不推进 `root_cred_gen`，不会误丢这两类有效故障。
    #[test]
    fn codex_p2_h6_stale_root_rejects_temporarily_blocked_and_model_unavailable() {
        let acc = Arc::new(Account {
            account_id: "gp-h6".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("rt-old")),
                ("access_token".into(), serde_json::json!("at-1")),
            ]),
        });
        let sched = AccountScheduler::new(vec![acc.clone()], &SchedulerConfig::default());
        let root_gen_1 = sched.credential_gen("gp-h6").unwrap();
        let at_gen_1 = sched.at_gen("gp-h6").unwrap();

        // 1) 管理员轮换根凭据 -> root_cred_gen 推进
        let mut rotated = (*acc).clone();
        rotated.extra.insert("refresh_token".into(), serde_json::json!("rt-new"));
        sched.sync_accounts(vec![Arc::new(rotated.clone())]);
        let root_gen_2 = sched.credential_gen("gp-h6").unwrap();
        assert_ne!(root_gen_2, root_gen_1);

        // 旧世代迟到的 TemporarilyBlocked 不得冷却新凭据
        sched.report_upstream_failure_for_gens(
            "gp-h6",
            &gw_core::error::UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, "old suspension"),
            0,
            root_gen_1,
            at_gen_1,
        );
        assert!(!sched.is_disabled("gp-h6"), "旧 root_gen 的 TemporarilyBlocked 不得冷却替换凭据");

        // 旧世代迟到的 ModelNotAvailable 不得污染新凭据
        sched.mark_model_unavailable_for_cred_gen("gp-h6", "gemini-4-neon", root_gen_1);
        assert!(
            !sched.is_model_unavailable("gp-h6", "gemini-4-neon"),
            "旧 root_gen 的 ModelNotAvailable 不得污染替换凭据"
        );

        // 2) 纯 AT 刷新（root_cred_gen 不变）后，TemporarilyBlocked 仍正常生效
        sched.queue_extra_for_credentials(
            &rotated,
            BTreeMap::from([("access_token".into(), serde_json::json!("at-2"))]),
        );
        sched.report_upstream_failure_for_gens(
            "gp-h6",
            &gw_core::error::UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, "current suspension"),
            0,
            root_gen_2,
            at_gen_1,
        );
        assert!(sched.is_disabled("gp-h6"), "同 root_gen（即使 at_gen 更新）的 TemporarilyBlocked 必须生效");
    }

    /// P2-M1：嵌入式 3P 通道执行 `reset_account` 不得清空跨通道共享的 RPM 历史。
    #[tokio::test]
    async fn codex_p2_m1_reset_account_preserves_shared_rpm_history() {
        let shared = Arc::new(SharedLaneLimits::default());
        let mut extra = BTreeMap::new();
        extra.insert("rpm_limit".into(), serde_json::json!(1));
        let host = AccountScheduler::new(
            vec![Arc::new(Account {
                account_id: "dual-reset".into(),
                provider: "agy".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: extra.clone(),
            })],
            &SchedulerConfig::default(),
        )
        .with_shared_limits(shared.clone());
        let tp = AccountScheduler::new(
            vec![Arc::new(Account {
                account_id: "dual-reset".into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra,
            })],
            &SchedulerConfig::default(),
        )
        .with_shared_limits(shared)
        .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            tenant_subset_size: 0,
            ..Default::default()
        });

        let l = host
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        drop(l);
        // 3P 单轨 reset 后，共享 RPM 历史必须保留，3P 不能立刻突破 rpm_limit=1
        tp.reset_account("dual-reset");
        assert!(matches!(
            tp.acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now())).await,
            Err(AcquireError::AllRpmLimited)
        ));
    }

    /// P2-M7：不同租户携带相同 conversation `affinity_key` 时，不得跨租户继承子集外的旧亲和账号。
    #[tokio::test]
    async fn codex_p2_m7_tenant_affinity_does_not_leak_outside_subset() {
        let accounts: Vec<Arc<Account>> = (0..8)
            .map(|i| {
                Arc::new(Account {
                    account_id: format!("gp-sub-{i}"),
                    provider: "google-plan".into(),
                    max_concurrency: 4,
                    disabled: false,
                    created_at: 0,
                    extra: BTreeMap::new(),
                })
            })
            .collect();
        let universe: Vec<String> = accounts.iter().map(|a| a.account_id.clone()).collect();
        let sched = AccountScheduler::new(accounts, &SchedulerConfig::default())
            .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
                tenant_subset_size: 2,
                start_spacing_min_ms: 0,
                start_spacing_max_ms: 0,
                warmup_enabled: false,
                ..Default::default()
            });

        // 找两个拥有不相交首选子集的租户
        let sub_a = tenant_preferred_subset(&universe, "tenant-alpha", 2);
        let tenant_b = (0..100)
            .map(|i| format!("tenant-beta-{i}"))
            .find(|t| {
                let s = tenant_preferred_subset(&universe, t, 2);
                s.is_disjoint(&sub_a)
            })
            .expect("should find disjoint tenant subset among 8 accounts");
        let sub_b = tenant_preferred_subset(&universe, &tenant_b, 2);

        let hints_a = PickHints {
            tenant_key: Some("tenant-alpha"),
            ..Default::default()
        };
        let l_a = sched
            .acquire_with_hints(Some("shared-conv-key"), &hints_a, |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        assert!(sub_a.contains(l_a.account_id()));
        drop(l_a);

        // Tenant B 使用完全相同的 affinity_key -> 必须落在 sub_b 内，绝不继承 sub_a 的号
        let hints_b = PickHints {
            tenant_key: Some(&tenant_b),
            ..Default::default()
        };
        let l_b = sched
            .acquire_with_hints(Some("shared-conv-key"), &hints_b, |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        assert!(
            sub_b.contains(l_b.account_id()),
            "Tenant B must pick inside its own subset {sub_b:?}, got {}",
            l_b.account_id()
        );
    }

    /// P2-M9：追加调用 (`note_upstream_call` / `note_manual_upstream_call` / `note_upstream_call_paced`)
    /// 必须遵守并推进 `google-plan` 的 `start_spacing`。
    #[tokio::test]
    async fn codex_p2_m9_start_spacing_enforced_on_additional_and_manual_calls() {
        let acc = Arc::new(Account {
            account_id: "gp-space".into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        });
        let sched = AccountScheduler::new(vec![acc], &SchedulerConfig::default())
            .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
                start_spacing_min_ms: 80,
                start_spacing_max_ms: 80,
                warmup_enabled: false,
                tenant_subset_size: 0,
                ..Default::default()
            });

        let t0 = Instant::now();
        let l = sched
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(t0 + Duration::from_secs(1)))
            .await
            .unwrap();
        // 刚刚发完首发：同步追加调用与手动调用都必须被 start_spacing 拦住
        assert!(!sched.note_upstream_call("gp-space", None));
        assert!(!sched.note_manual_upstream_call("gp-space"));

        // 异步 paced 接口无锁等待间隔后准入，并推进下一次间距窗口
        assert!(sched.note_upstream_call_paced("gp-space", None, Some(t0 + Duration::from_secs(2))).await);
        assert!(t0.elapsed() >= Duration::from_millis(70), "paced wait must honor >=70ms spacing");
        assert!(!sched.note_upstream_call("gp-space", None), "paced 记账后必须推进下一次 start_spacing");
        drop(l);
    }

    /// P2-M10：静默时段同时支持 DST 夏令时（美/欧/澳）及无 `extra.timezone` 时回退全局 `envnorm` 时区（默认 Asia/Singapore +8h）。
    #[test]
    fn codex_p2_m10_quiet_hours_honors_dst_and_global_envnorm_timezone() {
        // 2026-01-15 12:00:00 UTC (冬令时) vs 2026-07-15 12:00:00 UTC (夏令时)
        let jan_ts = 1_768_478_400_i64;
        let jul_ts = 1_784_116_800_i64;
        assert_eq!(parse_timezone_offset_secs_at("America/New_York", jan_ts), Some(-5 * 3600));
        assert_eq!(parse_timezone_offset_secs_at("America/New_York", jul_ts), Some(-4 * 3600));
        assert_eq!(parse_timezone_offset_secs_at("Europe/London", jan_ts), Some(0));
        assert_eq!(parse_timezone_offset_secs_at("Europe/London", jul_ts), Some(3600));
        assert_eq!(parse_timezone_offset_secs_at("Australia/Sydney", jan_ts), Some(11 * 3600));
        assert_eq!(parse_timezone_offset_secs_at("Australia/Sydney", jul_ts), Some(10 * 3600));

        // 未配置 extra.timezone 的账号回退全局 envnorm 时区（默认 Asia/Singapore = UTC+8）
        let acc_no_tz = Account {
            account_id: "gp-tz".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        };
        let expected_offset = parse_timezone_offset_secs_at(&gw_core::envnorm::current().timezone, jan_ts)
            .unwrap_or(8 * 3600);
        let expected_hour = ((jan_ts + expected_offset).rem_euclid(86_400) / 3600) as u8;
        assert_eq!(local_hour_for_account(&acc_no_tz, jan_ts), expected_hour);
    }

    /// P2-L3：跨通道共享并发池时，`status_snapshot().in_flight` 只反映当前通道自身在途数，
    /// 不把宿主 AGY 流量误报成嵌入式 3P 在途。
    #[tokio::test]
    async fn codex_p2_l3_lane_local_in_flight_count_isolated_from_shared_permits() {
        let shared = Arc::new(SharedLaneLimits::default());
        let host = AccountScheduler::new(
            vec![Arc::new(Account {
                account_id: "dual-inflight".into(),
                provider: "agy".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::new(),
            })],
            &SchedulerConfig::default(),
        )
        .with_shared_limits(shared.clone());
        let tp = AccountScheduler::new(
            vec![Arc::new(Account {
                account_id: "dual-inflight".into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::new(),
            })],
            &SchedulerConfig::default(),
        )
        .with_shared_limits(shared);

        let l_agy = host
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        let host_snap = host.status_snapshot();
        let tp_snap = tp.status_snapshot();
        assert_eq!(host_snap[0].in_flight, 1);
        assert_eq!(host_snap[0].available_permits, 1);
        assert_eq!(tp_snap[0].in_flight, 0, "宿主 AGY 在途不得计入 3P 的 lane-local in_flight");
        assert_eq!(tp_snap[0].available_permits, 1, "共享可用许可仍如实反映剩余 1 槽");
        drop(l_agy);
    }

    /// #60-2：`tenant_preferred_subset` 严格在单一优先级层内计算，绝不跨层扁平化，
    /// 保证 priority=0 的 3P 账号在任意 tenant_key 下始终压过 priority=100 账号；
    /// 且 `affinity_migrate_up=false` 时不因高优层恢复而驱逐低优层在途热会话。
    #[tokio::test]
    async fn tenant_subset_never_inverts_priority_tiers() {
        let mut accounts = Vec::new();
        accounts.push(Arc::new(Account {
            account_id: "gp-p0".into(),
            provider: "google-plan".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([("priority".into(), serde_json::json!(0))]),
        }));
        for i in 0..8 {
            accounts.push(Arc::new(Account {
                account_id: format!("gp-p100-{i}"),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([("priority".into(), serde_json::json!(100))]),
            }));
        }
        let sched = AccountScheduler::new(
            accounts,
            &SchedulerConfig {
                affinity_migrate_up: false,
                ..Default::default()
            },
        )
        .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
            tenant_subset_size: 2,
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            ..Default::default()
        });

        // 1) 50 个不同 tenant_key 必须全部命中 priority=0 的 gp-p0（零跨层反转）
        for i in 0..50 {
            let tk = format!("tenant-{i}");
            let hints = PickHints {
                tenant_key: Some(&tk),
                ..Default::default()
            };
            let lease = sched
                .acquire_with_hints(None, &hints, |_| true, None, false, Some(Instant::now()))
                .await
                .unwrap();
            assert_eq!(
                lease.account_id(),
                "gp-p0",
                "tenant={tk} 不得跳过 priority=0 选中 priority=100 账号"
            );
            drop(lease);
        }

        // 2) gp-p0 占满并发时，会话粘着到 priority=100 账号；随后 gp-p0 恢复空闲，
        //    affinity_migrate_up=false 时该老会话仍守在原 priority=100 账号（不被 top_rank=0 子集驱逐），
        //    而新会话立即命中 gp-p0。
        let hold_p0 = sched
            .acquire_with_hints(None, &PickHints::default(), |_| true, None, false, Some(Instant::now()))
            .await
            .unwrap();
        assert_eq!(hold_p0.account_id(), "gp-p0");

        let hints_sticky = PickHints {
            tenant_key: Some("tenant-sticky"),
            ..Default::default()
        };
        let l1 = sched
            .acquire_with_hints(
                Some("conv-p100"),
                &hints_sticky,
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .unwrap();
        let p100_id = l1.account_id().to_string();
        assert!(p100_id.starts_with("gp-p100-"));
        drop(l1);
        drop(hold_p0); // priority=0 恢复空闲

        let l2 = sched
            .acquire_with_hints(
                Some("conv-p100"),
                &hints_sticky,
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .unwrap();
        assert_eq!(
            l2.account_id(),
            p100_id,
            "affinity_migrate_up=false 时老会话应保留原 priority=100 热号"
        );
        drop(l2);

        let l_new = sched
            .acquire_with_hints(
                Some("conv-fresh"),
                &hints_sticky,
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .unwrap();
        assert_eq!(l_new.account_id(), "gp-p0", "新会话必须严格优先命中 priority=0");
    }

    /// #60-3：同一会话连续两轮间隔 50ms（小于 `start_spacing=150ms`）且池中有第 2 个空闲 3P 账号时，
    /// 必须原地等待短暂起跑间隔并留在同一主号上，绝不把热会话踢到另一账号；
    /// 当 `deadline` 已无剩余预算时，优雅回退到空闲账号而不卡死。
    #[tokio::test]
    async fn gp_start_spacing_waits_in_place_instead_of_hopping_pinned_session() {
        let accounts = vec![
            Arc::new(Account {
                account_id: "gp-s1".into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::new(),
            }),
            Arc::new(Account {
                account_id: "gp-s2".into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::new(),
            }),
        ];
        let sched = AccountScheduler::new(accounts, &SchedulerConfig::default())
            .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
                start_spacing_min_ms: 150,
                start_spacing_max_ms: 150,
                warmup_enabled: false,
                tenant_subset_size: 0,
                affinity_hold_ms: 500,
                ..Default::default()
            });

        // Turn 1：建立亲和绑定
        let t1 = Instant::now();
        let l1 = sched
            .acquire_with_hints(
                Some("conv-fast-tool"),
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(t1 + Duration::from_secs(2)),
            )
            .await
            .unwrap();
        let primary = l1.account_id().to_string();
        drop(l1);

        // 50ms 后 Turn 2 到达（距离 150ms 间隔还剩 ~100ms），另一个账号完全空闲
        tokio::time::sleep(Duration::from_millis(50)).await;
        let t2 = Instant::now();
        let l2 = sched
            .acquire_with_hints(
                Some("conv-fast-tool"),
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(t2 + Duration::from_secs(2)),
            )
            .await
            .unwrap();
        assert_eq!(
            l2.account_id(),
            primary,
            "热会话在 gp_start_spaced_until 窗口内必须原地等待同一账号，绝不得跳到空闲备号"
        );
        assert!(
            t2.elapsed() >= Duration::from_millis(75),
            "应真实等待剩余 start_spacing 窗口，elapsed={:?}",
            t2.elapsed()
        );
        drop(l2);

        // 零预算 deadline（Immediate）时绝不卡死，优雅改选到空闲备号
        let l3 = sched
            .acquire_with_hints(
                Some("conv-fast-tool"),
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .unwrap();
        assert_ne!(
            l3.account_id(),
            primary,
            "deadline 已到零预算时应优雅回退到空闲备号而非卡死"
        );
    }

    /// Delta H4 + M1：
    /// 1) 存在空闲备号时，若 `affinity_hold_ms = 0`，`SpacingWait` 必须立即拒绝等待并改选备号
    ///    （不得等待 500ms，也不得因反复重试主号导致空转）；
    /// 2) 单号池在 `start_spacing > deadline_left` 时必须立即返回 `AcquireError::AllBusy`，绝不空转。
    #[tokio::test]
    async fn delta_h4_and_m1_spacing_wait_respects_affinity_hold_and_never_spins() {
        let mk = |id: &str| {
            Arc::new(Account {
                account_id: id.into(),
                provider: "google-plan".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::new(),
            })
        };
        let cfg = SchedulerConfig::default();
        let sched = AccountScheduler::new(vec![mk("gp-1"), mk("gp-2")], &cfg)
            .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
                start_spacing_min_ms: 500,
                start_spacing_max_ms: 500,
                warmup_enabled: false,
                tenant_subset_size: 0,
                affinity_hold_ms: 0,
                ..Default::default()
            });

        // Turn 1：建立亲和绑定，同时为主号写入 500ms `gp_start_spaced_until`
        let l1 = sched
            .acquire_with_hints(
                Some("conv-h4"),
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now() + Duration::from_secs(2)),
            )
            .await
            .unwrap();
        let primary = l1.account_id().to_string();
        drop(l1);

        // Turn 2：有备号且 affinity_hold_ms=0 -> 必须立刻切备号（< 150ms），绝不空等 500ms 也不得忙等
        let t2 = Instant::now();
        let l2 = sched
            .acquire_with_hints(
                Some("conv-h4"),
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(t2 + Duration::from_secs(2)),
            )
            .await
            .unwrap();
        assert_ne!(
            l2.account_id(),
            primary,
            "affinity_hold_ms=0 且有空闲备号时应立即改选备号"
        );
        assert!(
            t2.elapsed() < Duration::from_millis(150),
            "有备号且 affinity_hold_ms=0 时不得空等或忙等，elapsed={:?}",
            t2.elapsed()
        );
        drop(l2);

        // 单号池：start_spacing=2000ms > deadline_left=400ms -> 必须立刻报 AllBusy（< 150ms）
        let solo = AccountScheduler::new(vec![mk("gp-only")], &cfg).with_google_plan_config(
            &gw_core::config::GooglePlanSchedulerConfig {
                start_spacing_min_ms: 2000,
                start_spacing_max_ms: 2000,
                warmup_enabled: false,
                tenant_subset_size: 0,
                affinity_hold_ms: 0,
                ..Default::default()
            },
        );
        let s1 = solo
            .acquire_with_hints(
                Some("conv-solo"),
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(Instant::now() + Duration::from_secs(2)),
            )
            .await
            .unwrap();
        drop(s1);

        let ts = Instant::now();
        let err = solo
            .acquire_with_hints(
                Some("conv-solo"),
                &PickHints::default(),
                |_| true,
                None,
                false,
                Some(ts + Duration::from_millis(400)),
            )
            .await
            .err();
        assert_eq!(err, Some(AcquireError::AllBusy));
        assert!(
            ts.elapsed() < Duration::from_millis(150),
            "单号间隔超过剩余截止时应立刻返回 AllBusy 而非空等/忙等，elapsed={:?}",
            ts.elapsed()
        );
    }

    /// Delta M5：当 `normal` 候选全部并发占满而退回 `draining` 切片时，
    /// 租户优先子集也必须对照实际激活切片（`draining`）求交与判定，不得在 `draining` 路径丢弃租户子集。
    #[tokio::test]
    async fn delta_m5_draining_fallback_respects_tenant_subset() {
        let ids = ["gp-d0", "gp-d1", "gp-d2", "gp-d3"];
        let accounts: Vec<Arc<Account>> = ids
            .iter()
            .map(|id| {
                let mut extra = BTreeMap::new();
                extra.insert("priority".into(), serde_json::json!(100));
                Arc::new(Account {
                    account_id: (*id).into(),
                    provider: "google-plan".into(),
                    max_concurrency: 1,
                    disabled: false,
                    created_at: 0,
                    extra,
                })
            })
            .collect();
        let sched = AccountScheduler::new(accounts, &SchedulerConfig::default())
        .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            tenant_subset_size: 1,
            ..Default::default()
        });

        let universe: Vec<String> = ids.iter().map(|s| (*s).to_string()).collect();
        let sub = tenant_preferred_subset(&universe, "tenant-drain", 1);
        assert_eq!(sub.len(), 1);
        let pref = sub.iter().next().unwrap().clone();
        let non_pref: Vec<String> = universe.into_iter().filter(|id| id != &pref).collect();
        let other_drain = non_pref[0].clone();
        let normal_busy_1 = non_pref[1].clone();
        let normal_busy_2 = non_pref[2].clone();

        // 将 `pref` 和 `other_drain` 置为 draining，将两个 `normal` 账号打满并发
        {
            let mut entries = sched.entries.lock();
            let until = Instant::now() + Duration::from_secs(60);
            entries.get_mut(&pref).unwrap().drain_until = Some(until);
            entries.get_mut(&other_drain).unwrap().drain_until = Some(until);
        }
        let _h1 = sched.try_lease(&normal_busy_1).unwrap();
        let _h2 = sched.try_lease(&normal_busy_2).unwrap();

        let hints = PickHints {
            tenant_key: Some("tenant-drain"),
            ..Default::default()
        };
        for _ in 0..4 {
            let lease = sched
                .acquire_with_hints(None, &hints, |_| true, None, false, Some(Instant::now()))
                .await
                .unwrap();
            assert_eq!(
                lease.account_id(),
                pref,
                "退回 draining 切片时必须持续命中租户子集账号 {pref}，而非飘到 {other_drain}"
            );
        }
    }

    /// Delta M4：`active_healthy_affinity_primary` 计算 `tenant_preferred_subset` 时必须剔除
    /// 运行时 `is_model_unavailable` 的号，与选号时的子集全集完全对齐。
    #[tokio::test]
    async fn delta_m4_active_healthy_affinity_primary_aligns_subset_with_runtime_model_unavailability() {
        let ids = ["gp-r0", "gp-r1", "gp-r2", "gp-r3"];
        let accounts: Vec<Arc<Account>> = ids
            .iter()
            .map(|id| {
                let mut extra = BTreeMap::new();
                extra.insert("priority".into(), serde_json::json!(100));
                Arc::new(Account {
                    account_id: (*id).into(),
                    provider: "google-plan".into(),
                    max_concurrency: 2,
                    disabled: false,
                    created_at: 0,
                    extra,
                })
            })
            .collect();
        let sched = AccountScheduler::new(
            accounts,
            &SchedulerConfig {
                affinity_migrate_up: false,
                ..SchedulerConfig::default()
            },
        )
        .with_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            tenant_subset_size: 1,
            ..Default::default()
        });

        let universe: Vec<String> = ids.iter().map(|s| (*s).to_string()).collect();
        let static_pref = tenant_preferred_subset(&universe, "tenant-m4", 1)
            .into_iter()
            .next()
            .unwrap();
        // 将静态首选号标记为当前模型不可用 -> 运行时选号会基于剩余 3 个号计算租户子集
        sched.mark_model_unavailable(&static_pref, "gemini-4-neon");

        let hints = PickHints {
            tenant_key: Some("tenant-m4"),
            ..Default::default()
        };
        let lease = sched
            .acquire_with_hints(
                Some("conv-m4"),
                &hints,
                |a| !sched.is_model_unavailable(&a.account_id, "gemini-4-neon"),
                None,
                false,
                Some(Instant::now()),
            )
            .await
            .unwrap();
        let runtime_pref = lease.account_id().to_string();
        assert_ne!(runtime_pref, static_pref);
        drop(lease);

        let probed = sched.active_healthy_affinity_primary(
            Some("conv-m4"),
            Some("tenant-m4"),
            |_| true,
            None,
            Some("gemini-4-neon"),
        );
        assert_eq!(
            probed.map(|(id, rank, _)| (id, rank)),
            Some((runtime_pref, 100)),
            "active_healthy_affinity_primary 必须与运行时模型可用性过滤后的子集宇宙保持一致"
        );
    }

    fn soon(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    async fn anchored(
        s: &AccountScheduler,
        session: &str,
        deadline: Instant,
    ) -> Result<AccountLease, AcquireError> {
        s.acquire_anchored(session, "model", |_| true, |_| true, None, deadline).await
    }

    async fn anchored_id(s: &AccountScheduler, session: &str) -> String {
        anchored(s, session, soon(1_000)).await.unwrap().account_id().to_string()
    }

    /// 把该号 RPM 窗口里唯一一条记录改成 `free_in` 后滑出窗口。
    fn rpm_frees_in(s: &AccountScheduler, id: &str, free_in: Duration) {
        let mut entries = s.entries.lock();
        let e = entries.get_mut(id).unwrap();
        let mut rpm = e.rpm.lock();
        assert_eq!(rpm.hits.len(), 1);
        let handle = rpm.hits[0].1;
        rpm.hits[0] = (Instant::now() - RPM_WINDOW + free_in, handle);
    }

    #[tokio::test]
    async fn anchored_session_stays_on_one_account() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let first = anchored_id(&s, "s1").await;
        for _ in 0..5 {
            assert_eq!(anchored_id(&s, "s1").await, first, "同会话不随 LRU 轮转");
        }
        assert_ne!(anchored_id(&s, "s2").await, first, "新会话仍按 LRU 分到其它号");
        assert_eq!(anchored_id(&s, "s1").await, first, "其它会话不影响已有锚点");
    }

    #[tokio::test]
    async fn anchored_rpm_full_waits_on_anchor_while_other_account_idle() {
        let s = sched(vec![racct("a", 4, 100, 1), racct("b", 4, 100, 1)]);
        let first = anchored_id(&s, "s").await;
        rpm_frees_in(&s, &first, Duration::from_millis(300));
        let t0 = Instant::now();
        let lease = anchored(&s, "s", soon(5_000)).await.unwrap();
        assert_eq!(lease.account_id(), first, "另一个号空闲也只等原号");
        let waited = t0.elapsed();
        assert!(waited >= Duration::from_millis(250), "确实等了名额: {waited:?}");
        assert!(waited < Duration::from_secs(2), "名额空出即发: {waited:?}");
    }

    #[tokio::test]
    async fn anchored_wait_times_out_at_deadline_without_touching_other_account() {
        let s = sched(vec![racct("a", 4, 100, 1), racct("b", 4, 100, 1)]);
        let first = anchored_id(&s, "s").await;
        let other = if first == "a" { "b" } else { "a" };
        let t0 = Instant::now();
        let err = anchored(&s, "s", soon(300)).await.err();
        assert_eq!(err, Some(AcquireError::WaitTimeout));
        assert!(t0.elapsed() >= Duration::from_millis(250));
        assert!(s.entries.lock()[other].rpm.lock().hits.is_empty(), "未在另一个号上占名额");
        assert_eq!(anchored_id_after_free(&s, &first).await, first, "超时后锚点不变");
    }

    async fn anchored_id_after_free(s: &AccountScheduler, id: &str) -> String {
        rpm_frees_in(s, id, Duration::ZERO);
        anchored_id(s, "s").await
    }

    #[tokio::test]
    async fn anchored_concurrency_full_waits_for_release_without_overflow() {
        let s = Arc::new(sched(vec![acct("a", 1, None), acct("b", 1, None)]));
        let held = anchored(&s, "s", soon(1_000)).await.unwrap();
        let first = held.account_id().to_string();
        let sc = s.clone();
        let waiter = tokio::spawn(async move {
            anchored(&sc, "s", soon(3_000)).await.map(|l| l.account_id().to_string())
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!waiter.is_finished(), "并发满不溢出到空闲的另一个号");
        let t0 = Instant::now();
        drop(held);
        assert_eq!(waiter.await.unwrap().unwrap(), first);
        assert!(t0.elapsed() < Duration::from_millis(500), "租约归还即唤醒等待者");
    }

    #[tokio::test]
    async fn anchored_waiter_cancellation_leaves_no_state() {
        let s = Arc::new(sched(vec![acct("a", 1, None), acct("b", 1, None)]));
        let held = anchored(&s, "s", soon(1_000)).await.unwrap();
        let first = held.account_id().to_string();
        let sc = s.clone();
        let waiter = tokio::spawn(async move { anchored(&sc, "s", soon(10_000)).await.is_ok() });
        tokio::time::sleep(Duration::from_millis(100)).await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        drop(held);
        assert_eq!(anchored_id(&s, "s").await, first);
        assert_eq!(s.entries.lock()[first.as_str()].semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn anchored_short_cooldown_waits_on_anchor() {
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 1,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![acct("a", 4, None), acct("b", 4, None)], &cfg);
        let first = anchored_id(&s, "s").await;
        s.report_failure(&first, UpstreamErrorKind::RateLimited);
        let t0 = Instant::now();
        let lease = anchored(&s, "s", soon(3_000)).await.unwrap();
        assert_eq!(lease.account_id(), first, "截止前能到期的冷却在原号等");
        assert!(t0.elapsed() >= Duration::from_millis(800));
    }

    #[tokio::test]
    async fn anchored_rate_limit_beyond_deadline_times_out_without_rebinding() {
        let cfg = SchedulerConfig {
            rate_limit_cooldown_secs: 1,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(vec![acct("a", 4, None), acct("b", 4, None)], &cfg);
        let first = anchored_id(&s, "s").await;
        let other = if first == "a" { "b" } else { "a" };
        s.report_failure(&first, UpstreamErrorKind::RateLimited);
        assert_eq!(anchored(&s, "s", soon(100)).await.err(), Some(AcquireError::WaitTimeout));
        assert_eq!(s.affinity_rebind_total.load(std::sync::atomic::Ordering::Relaxed), 0);
        {
            let mut entries = s.entries.lock();
            assert!(entries[other].rpm.lock().hits.is_empty(), "晚到 429 不占另一个号的名额");
            entries.get_mut(&first).unwrap().disabled_until = Some(Instant::now());
        }
        assert_eq!(anchored_id(&s, "s").await, first, "冷却结束后仍保留原锚点");
    }

    #[tokio::test]
    async fn anchored_expired_deadline_does_not_acquire_or_create_anchor() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        assert_eq!(anchored(&s, "s", Instant::now()).await.err(), Some(AcquireError::WaitTimeout));
        assert!(s.dario_anchors.lock().is_empty());
        assert!(s.entries.lock().values().all(|e| e.rpm.lock().hits.is_empty()));
    }

    #[tokio::test]
    async fn anchored_moves_on_quota_exhausted_and_does_not_snap_back() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let first = anchored_id(&s, "s").await;
        s.report_failure(&first, UpstreamErrorKind::QuotaExhausted);
        assert!(tokio::time::timeout(Duration::from_millis(50), anchored(&s, "s", soon(70_000))).await.is_err(),
            "永久额度耗尽也不立即改锚");
        expire_quota_switch_wait(&s, "s");
        let moved = anchored_id(&s, "s").await;
        assert_ne!(moved, first);
        assert!(s.reset_account(&first));
        assert_eq!(anchored_id(&s, "s").await, moved, "原号恢复后不回跳");
    }

    fn expire_quota_switch_wait(s: &AccountScheduler, session: &str) {
        let key = gw_core::routing::short_hash(&["dario-anchor-v1", session]);
        let mut anchors = s.dario_anchors.lock();
        let anchor = anchors.get_mut(&key).unwrap();
        let remaining = anchor.quota_move_after.unwrap().saturating_duration_since(Instant::now());
        assert!(remaining > Duration::from_secs(59), "生产切号间隔固定为 60 秒");
        anchor.quota_move_after = Some(Instant::now());
    }

    #[tokio::test]
    async fn anchored_quota_window_waits_before_moving_and_never_snaps_back() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let first = anchored_id(&s, "s").await;
        s.report_quota_window(&first, "model", Duration::from_secs(3600));
        assert!(tokio::time::timeout(Duration::from_millis(50), anchored(&s, "s", soon(70_000))).await.is_err());
        assert_eq!(s.affinity_rebind_total.load(std::sync::atomic::Ordering::Relaxed), 0);
        expire_quota_switch_wait(&s, "s");
        let moved = anchored_id(&s, "s").await;
        assert_ne!(moved, first);
        assert!(s.reset_account(&first));
        assert_eq!(anchored_id(&s, "s").await, moved);
    }

    #[tokio::test]
    async fn anchored_quota_window_recovering_before_deadline_keeps_original() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let first = anchored_id(&s, "s").await;
        s.report_quota_window(&first, "model", Duration::from_millis(100));
        let start = Instant::now();
        assert_eq!(anchored_id(&s, "s").await, first);
        assert!(start.elapsed() >= Duration::from_millis(80));
        assert_eq!(s.affinity_rebind_total.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn anchored_quota_window_deadline_and_cancellation_do_not_move_or_leak() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let first = anchored_id(&s, "s").await;
        s.report_quota_window(&first, "model", Duration::from_secs(3600));
        assert_eq!(anchored(&s, "s", soon(100)).await.err(), Some(AcquireError::WaitTimeout));
        assert!(tokio::time::timeout(Duration::from_millis(20), anchored(&s, "s", soon(70_000))).await.is_err());
        assert_eq!(s.affinity_rebind_total.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(s.status_snapshot().iter().all(|entry| entry.available_permits == 4));
        expire_quota_switch_wait(&s, "s");
        assert_ne!(anchored_id(&s, "s").await, first);
    }

    #[tokio::test]
    async fn anchored_quota_window_is_model_scoped_and_shares_pending_migration() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let first = anchored_id(&s, "s").await;
        s.report_quota_window(&first, "model", Duration::from_secs(3600));
        assert!(tokio::time::timeout(Duration::from_millis(20), anchored(&s, "s", soon(70_000))).await.is_err());
        let key = gw_core::routing::short_hash(&["dario-anchor-v1", "s"]);
        let wait_until = s.dario_anchors.lock()[&key].quota_move_after;
        let other_model = s.acquire_anchored("s", "other-model", |_| true, |_| true, None, soon(100)).await.unwrap();
        assert_eq!(other_model.account_id(), first, "模型窗口耗尽不影响该号的其他模型");
        drop(other_model);
        assert_eq!(s.dario_anchors.lock()[&key].quota_move_after, wait_until);
        s.report_quota_window(&first, "model", Duration::from_secs(3600));
        assert!(tokio::time::timeout(Duration::from_millis(20), anchored(&s, "s", soon(70_000))).await.is_err());
        assert_eq!(s.dario_anchors.lock()[&key].quota_move_after, wait_until, "并发/后续请求不重开等待计时");
        assert_ne!(anchored_id(&s, "new-session").await, first, "新会话跳过已知耗尽账号");
    }

    #[tokio::test]
    async fn anchored_suspended_account_moves_next_request_and_others_keep_anchor() {
        let s = sched(vec![acct("a", 4, None), acct("b", 4, None)]);
        let first = anchored_id(&s, "s1").await;
        let second = anchored_id(&s, "s2").await;
        assert_ne!(first, second);
        s.report_failure(&first, UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(anchored_id(&s, "s1").await, second);
        assert_eq!(anchored_id(&s, "s2").await, second, "健康号上的会话不受影响");
    }

    #[tokio::test]
    async fn anchored_all_unusable_reports_disabled_not_timeout() {
        let s = sched(vec![acct("a", 4, None)]);
        anchored_id(&s, "s").await;
        s.report_failure("a", UpstreamErrorKind::QuotaExhausted);
        let t0 = Instant::now();
        assert_eq!(anchored(&s, "s", soon(2_000)).await.err(), Some(AcquireError::AllDisabled));
        assert!(t0.elapsed() < Duration::from_millis(200), "等不好的状态不白等");
    }

    #[tokio::test]
    async fn anchored_heals_when_whole_pool_failed_out() {
        let s = sched(vec![acct("a", 4, None)]);
        for _ in 0..max_failures() {
            s.report_failure("a", UpstreamErrorKind::ServerError);
        }
        assert!(s.entries.lock()["a"].disabled);
        assert_eq!(anchored_id(&s, "s").await, "a");
    }


    #[tokio::test]
    async fn dario_new_session_does_not_bind_before_lease_and_takes_first_ready_account() {
        let s = Arc::new(sched(vec![acct("a", 1, Some(0)), acct("b", 1, Some(0))]));
        let hold_a = s.try_lease("a").unwrap();
        let hold_b = s.try_lease("b").unwrap();

        // 1) 取消等待前从未拿到 lease → 不得写死锚点。
        assert!(
            tokio::time::timeout(Duration::from_millis(60), anchored(&s, "cancel-me", soon(5_000)))
                .await
                .is_err()
        );
        assert!(s.dario_anchors.lock().is_empty(), "未拿到租约前取消不得遗留假锚点");

        // 2) a、b 都满载时启动新会话;随后先释放 b → 应立刻拿 b 并锚定 b(不死等 a)。
        let s2 = s.clone();
        let waiter = tokio::spawn(async move { anchored(&s2, "s-new", soon(5_000)).await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(s.dario_anchors.lock().is_empty(), "等待期间不提前写死锚点");
        drop(hold_b);
        let lease = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(lease.account_id(), "b", "b 先空出应立刻拿 b 而不是死等 a");
        drop(hold_a);
        drop(lease);
        // 锚定后粘住 b。
        assert_eq!(anchored(&s, "s-new", soon(1_000)).await.unwrap().account_id(), "b");

        // 3) 复审回归#2:高优 A 并发满且长期占着,低优 B 仅 RPM 剩 ~120ms 恢复 →
        //    新 Dario 会话必须按 B 的恢复时间醒来拿到 B,不能睡满 60s 超时。
        let s_rpm = sched(vec![acct("a", 1, Some(0)), racct("b", 1, 100, 1)]);
        let _hold_a2 = s_rpm.try_lease("a").unwrap();
        let soon_open = Instant::now() - RPM_WINDOW + Duration::from_millis(120);
        s_rpm
            .entries
            .lock()
            .get_mut("b")
            .unwrap()
            .rpm_note_selected(soon_open, Some(1));
        let t_rpm = Instant::now();
        let got_b = anchored(&s_rpm, "s-rpm", soon(1_000)).await.unwrap();
        assert_eq!(got_b.account_id(), "b", "应按 B 的 RPM 恢复定时醒来拿到 B");
        assert!(t_rpm.elapsed() < Duration::from_millis(500), "等待过久: {:?}", t_rpm.elapsed());
    }

    fn codex_os_mode_account(
        id: &str,
        os_type: &str,
        mode: Option<&str>,
        max_concurrency: u32,
    ) -> Arc<Account> {
        let mut extra = BTreeMap::new();
        extra.insert(
            "codex_os_type".to_owned(),
            serde_json::Value::String(os_type.to_owned()),
        );
        if let Some(m) = mode {
            extra.insert(
                "codex_client_mode".to_owned(),
                serde_json::Value::String(m.to_owned()),
            );
        }
        Arc::new(Account {
            account_id: id.to_owned(),
            provider: CODEX_PROVIDER.to_owned(),
            max_concurrency,
            disabled: false,
            created_at: 0,
            extra,
        })
    }

    #[tokio::test]
    async fn codex_client_mode_affinity_steers_desktop_and_cli_cleanly_without_503() {
        let cfg = SchedulerConfig {
            codex_max_active_threads: 0,
            codex_start_spacing_ms: 0,
            codex_default_affinity_hold_ms: 0,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![
                codex_os_mode_account("linux-cli", "Ubuntu", None, 1),
                codex_os_mode_account("win-cli", "Windows", None, 1),
                codex_os_mode_account("win-desk", "Windows", Some("desktop"), 1),
                codex_os_mode_account("mac-desk", "Mac OS", Some("desktop"), 1),
            ],
            &cfg,
        )
        .with_codex_client_mode_policy(gw_core::config::CodexClientModePolicy::SingleCli)
        .with_overload_steering();

        let win_hints = PickHints {
            preferred_os: Some(PreferredOs::Windows),
            ..PickHints::default()
        };
        let cli_hints = PickHints {
            preferred_os: Some(PreferredOs::Cli),
            ..PickHints::default()
        };

        // 1) Windows Desktop 优先选同 OS 专属 Desktop 号 -> 其次异 OS Desktop 号 -> 其次同 OS CLI 号 -> 绝不 503
        let l1 = s
            .acquire_with_hints(Some("th-m-1"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l1.account_id(), "win-desk");

        let l2 = s
            .acquire_with_hints(Some("th-m-2"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l2.account_id(), "mac-desk");

        let l3 = s
            .acquire_with_hints(Some("th-m-3"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l3.account_id(), "win-cli");

        let l4 = s
            .acquire_with_hints(Some("th-m-4"), &win_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert_eq!(l4.account_id(), "linux-cli");

        drop((l1, l2, l3, l4));

        // 2) CLI 请求优先选 CLI 号，仅在所有 CLI 号全忙时借用 Desktop 号
        let c1 = s
            .acquire_with_hints(Some("th-c-1"), &cli_hints, |_| true, None, false, None)
            .await
            .unwrap();
        let c2 = s
            .acquire_with_hints(Some("th-c-2"), &cli_hints, |_| true, None, false, None)
            .await
            .unwrap();
        let cli_pair = [c1.account_id().to_owned(), c2.account_id().to_owned()];
        assert!(
            cli_pair.iter().all(|id| id == "linux-cli" || id == "win-cli"),
            "CLI 请求前两槽应优先落在 CLI 账号，避免打扰专属 Desktop 号: {cli_pair:?}"
        );
        let c3 = s
            .acquire_with_hints(Some("th-c-3"), &cli_hints, |_| true, None, false, None)
            .await
            .unwrap();
        assert!(
            c3.account_id() == "win-desk" || c3.account_id() == "mac-desk",
            "所有 CLI 号占满后应平滑借用 Desktop 号而非 503: {}",
            c3.account_id()
        );
    }

    #[tokio::test]
    async fn codex_client_mode_affinity_respects_group_priority_tiers_and_hot_update() {
        let cfg = SchedulerConfig {
            codex_max_active_threads: 0,
            codex_start_spacing_ms: 0,
            codex_default_affinity_hold_ms: 0,
            ..SchedulerConfig::default()
        };
        let s = AccountScheduler::new(
            vec![
                codex_os_mode_account("tier0-cli", "Windows", None, 1),
                codex_os_mode_account("tier1-desk", "Windows", Some("desktop"), 1),
            ],
            &cfg,
        )
        .with_codex_client_mode_policy(gw_core::config::CodexClientModePolicy::SingleCli)
        .with_overload_steering();

        // 热更新策略后再执行 update_tuning，确认策略不丢
        s.update_codex_client_mode_policy(gw_core::config::CodexClientModePolicy::LockPerAccount);
        s.update_tuning(&cfg);
        assert_eq!(
            s.tuning.read().codex_client_mode_policy,
            gw_core::config::CodexClientModePolicy::LockPerAccount
        );

        let v = view(&[("tier0-cli", 0), ("tier1-desk", 10)]);
        let win_hints = PickHints {
            preferred_os: Some(PreferredOs::Windows),
            ..PickHints::default()
        };
        // Tier 0 永远优先于 Tier 1，哪怕 Tier 1 是专属 Desktop 号
        let l1 = s
            .acquire_with_hints(Some("th-pt-1"), &win_hints, |_| true, Some(&v), false, None)
            .await
            .unwrap();
        assert_eq!(l1.account_id(), "tier0-cli");
    }

    /// ksk_ 主推理凭据失效类错误:未达门槛只短冷却(到期自愈、不判死);
    /// 连续 ≥3 次且跨越 ≥10 分钟才按 InvalidApiKey 持久禁用。
    #[test]
    fn ksk主推理凭据失效未达门槛只短冷却_达到门槛才判死() {
        let a = Arc::new(Account {
            account_id: "ksk-acct".into(),
            provider: "kiro".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([(
                "kiro_api_key".into(),
                serde_json::json!("ksk_unit_test_placeholder_value"),
            )]),
        });
        let sched = AccountScheduler::new(vec![a], &SchedulerConfig::default());

        sched.report_failure("ksk-acct", UpstreamErrorKind::TokenInvalid);
        {
            let entries = sched.entries.lock();
            let e = entries.get("ksk-acct").unwrap();
            assert!(e.disabled, "未达门槛也要短冷却,避免观察期内连续派单");
            assert_eq!(e.disabled_reason, Some(DisabledReason::ApiKeyInvalidCooldown));
            assert!(e.disabled_until.is_some(), "短冷却必须带到期时间(自愈)");
            assert_eq!(e.api_key_invalid_streak, 1);
        }

        // 模拟冷却到期 + 已连续失败 2 次、首次在 11 分钟前:第 3 次才判死。
        {
            let mut entries = sched.entries.lock();
            let e = entries.get_mut("ksk-acct").unwrap();
            e.disabled = false;
            e.disabled_reason = None;
            e.disabled_until = None;
            e.api_key_invalid_streak = 2;
            e.api_key_invalid_since = Some(Instant::now() - Duration::from_secs(11 * 60));
        }
        sched.report_failure("ksk-acct", UpstreamErrorKind::TokenInvalid);
        let entries = sched.entries.lock();
        let e = entries.get("ksk-acct").unwrap();
        assert!(e.disabled);
        assert_eq!(e.disabled_reason, Some(DisabledReason::InvalidApiKey));
        assert!(e.disabled_until.is_none(), "达到门槛后是持久禁用");
    }

    /// B11：Codex `InvalidRefreshToken` 绑定失败时 `refresh_token` 指纹：
    /// 1) 凭据未更换时，盲目 `reset_account_with_force(id, false)` 必须拒绝（防死循环再撞 401 -> 401）；
    /// 2) 显式 `force = true` 允许强制重置；
    /// 3) `sync_accounts` 检测到新的有效 `refresh_token` 时自动解除 Codex 的 `InvalidRefreshToken` 禁用。
    #[test]
    fn codex_invalid_refresh_token_latch_blocks_blind_reset_and_autoclears_on_rt_rotation() {
        let mk = |rt: &str| {
            Arc::new(Account {
                account_id: "codex-b11".into(),
                provider: "codex".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([
                    ("refresh_token".into(), serde_json::json!(rt)),
                    ("access_token".into(), serde_json::json!("at-old")),
                    ("chatgpt_account_id".into(), serde_json::json!("cgpt-1")),
                ]),
            })
        };
        let sched = AccountScheduler::new(vec![mk("rt-revoked-1")], &SchedulerConfig::default());

        sched.report_failure("codex-b11", UpstreamErrorKind::TokenInvalid);
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-b11").unwrap();
            assert!(e.disabled);
            assert_eq!(e.disabled_reason, Some(DisabledReason::InvalidRefreshToken));
            assert!(e.invalid_refresh_token_fp.is_some());
        }

        // 1) 同一个已吊销 refresh_token 下，非 force 的 reset 必须被拦截
        let err = sched
            .reset_account_with_force("codex-b11", false)
            .expect_err("凭据未换时不得允许盲目复活 InvalidRefreshToken 的 Codex 号");
        assert!(err.contains("refresh_token"), "应明确提示需先更换 refresh_token: {err}");
        assert!(sched.entries.lock().get("codex-b11").unwrap().disabled);

        // 2) 同凭据仅在显式 force=true 时放行
        assert!(sched.reset_account_with_force("codex-b11", true).unwrap());
        assert!(!sched.entries.lock().get("codex-b11").unwrap().disabled);

        // 3) 再次打上 InvalidRefreshToken 后，通过 sync_accounts 换绑新 refresh_token -> 自动解除禁用
        sched.report_failure("codex-b11", UpstreamErrorKind::TokenInvalid);
        assert!(sched.entries.lock().get("codex-b11").unwrap().disabled);
        sched.sync_accounts(vec![mk("rt-fresh-2")]);
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-b11").unwrap();
            assert!(
                !e.disabled,
                "Codex 换绑新 refresh_token 后 sync_accounts 应自动解除 InvalidRefreshToken"
            );
            assert_eq!(e.disabled_reason, None);
            assert_eq!(e.invalid_refresh_token_fp, None);
        }
    }

    #[test]
    fn codex_rt_dead_fp_rehydrates_on_startup_and_survives_disabled_toggle_without_rt_rotation() {
        let dead_rt = "rt-revoked-persisted";
        let dead_fp = crate::worker::rt_fingerprint(dead_rt);
        let mk = |rt: &str, disabled: bool, with_dead_fp: bool| {
            let mut extra = BTreeMap::from([
                ("refresh_token".into(), serde_json::json!(rt)),
                ("access_token".into(), serde_json::json!("at-old")),
                ("chatgpt_account_id".into(), serde_json::json!("cgpt-1")),
            ]);
            if with_dead_fp {
                extra.insert(
                    crate::worker::RT_DEAD_FP_KEY.into(),
                    serde_json::json!(dead_fp.clone()),
                );
            }
            Arc::new(Account {
                account_id: "codex-persist".into(),
                provider: "codex".into(),
                max_concurrency: 2,
                disabled,
                created_at: 0,
                extra,
            })
        };

        // 1) 重启加载时 extra.rt_dead_fp 匹配当前 refresh_token -> 立即重水合 InvalidRefreshToken 锁存
        let sched = AccountScheduler::new(vec![mk(dead_rt, false, true)], &SchedulerConfig::default());
        assert!(sched.is_codex_invalid_refresh_token_latched("codex-persist"));
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-persist").unwrap();
            assert!(e.disabled);
            assert_eq!(e.disabled_reason, Some(DisabledReason::InvalidRefreshToken));
            assert_eq!(
                e.invalid_refresh_token_fp,
                Some(gw_core::error::credential_refresh_token_fp(dead_rt))
            );
        }

        // 2) 未换 refresh_token 时反复 PATCH disabled: true -> false 绝不能绕过锁存
        sched.sync_accounts(vec![mk(dead_rt, true, true)]);
        sched.sync_accounts(vec![mk(dead_rt, false, true)]);
        assert!(sched.is_codex_invalid_refresh_token_latched("codex-persist"));
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-persist").unwrap();
            assert!(e.disabled, "未更换 RT 时 disabled true->false 不得绕过 InvalidRefreshToken 锁存");
            assert_eq!(e.disabled_reason, Some(DisabledReason::InvalidRefreshToken));
        }

        // 3) 更换为全新 refresh_token 后（即使旧 rt_dead_fp 仍在 extra 中）指纹失配 -> 自动解锁
        sched.sync_accounts(vec![mk("rt-rotated-new", false, true)]);
        assert!(!sched.is_codex_invalid_refresh_token_latched("codex-persist"));
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-persist").unwrap();
            assert!(!e.disabled);
            assert_eq!(e.disabled_reason, None);
            assert_eq!(e.invalid_refresh_token_fp, None);
        }
    }

    #[test]
    fn codex_round2_cooldown_upgrades_to_invalid_rt_and_acknowledge_extra_unlocks_on_rotation() {
        let mk = |rt: &str| {
            Arc::new(Account {
                account_id: "codex-r2".into(),
                provider: "codex".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([
                    ("refresh_token".into(), serde_json::json!(rt)),
                    ("access_token".into(), serde_json::json!("at-1")),
                    ("chatgpt_account_id".into(), serde_json::json!("cgpt-r2")),
                ]),
            })
        };
        let sched = AccountScheduler::new(vec![mk("rt-old")], &SchedulerConfig::default());

        // 1) 账号先进入临时冷却（RateLimited），再触发 TokenInvalid -> 必须穿透早退并升级为永久 InvalidRefreshToken
        sched.report_failure("codex-r2", UpstreamErrorKind::RateLimited);
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-r2").unwrap();
            assert!(e.disabled);
            assert_eq!(e.disabled_reason, Some(DisabledReason::RateLimited));
        }
        sched.report_failure("codex-r2", UpstreamErrorKind::TokenInvalid);
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-r2").unwrap();
            assert!(e.disabled);
            assert_eq!(e.disabled_reason, Some(DisabledReason::InvalidRefreshToken));
            assert_eq!(
                e.invalid_refresh_token_fp,
                Some(gw_core::error::credential_refresh_token_fp("rt-old"))
            );
            assert!(e.disabled_until.is_none());
        }
        assert!(sched.is_codex_invalid_refresh_token_latched("codex-r2"));

        // 2) 当 acknowledge_extra 吸收到管理员新写入的 refresh_token 时，必须立即解锁 InvalidRefreshToken，不遗留永久 409
        let cur = sched.account("codex-r2").unwrap();
        sched.queue_extra(&cur, BTreeMap::from([("plan_type".into(), serde_json::json!("plus"))]));
        let pending = sched.pending_extra("codex-r2");
        let mut db_actual = cur.extra.clone();
        db_actual.insert("refresh_token".into(), serde_json::json!("rt-new-from-admin"));
        db_actual.insert("plan_type".into(), serde_json::json!("plus"));
        assert!(sched.acknowledge_extra("codex-r2", &pending, &db_actual));
        assert!(!sched.is_codex_invalid_refresh_token_latched("codex-r2"));
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-r2").unwrap();
            assert!(!e.disabled, "acknowledge_extra 吸收新 RT 后必须解除 InvalidRefreshToken 禁用");
            assert_eq!(e.disabled_reason, None);
            assert_eq!(e.invalid_refresh_token_fp, None);
        }
    }

    #[test]
    fn round3_slice3_acknowledge_extra_no_tearing_dead_rt_cas_and_upgrade_guards() {
        let mk_codex = |rt: &str, at: &str, ws: &str, email: &str, dead_fp: Option<&str>| {
            let mut extra = BTreeMap::from([
                ("refresh_token".into(), serde_json::json!(rt)),
                ("access_token".into(), serde_json::json!(at)),
                ("expires_at".into(), serde_json::json!("2099-01-01T00:00:00Z")),
                ("id_token".into(), serde_json::json!(format!("id-{ws}"))),
                ("chatgpt_account_id".into(), serde_json::json!(ws)),
                ("email".into(), serde_json::json!(email)),
                ("proxy".into(), serde_json::json!(format!("http://127.0.0.1:{}", if ws == "ws-a" { 1081 } else { 1082 }))),
            ]);
            if let Some(fp) = dead_fp {
                extra.insert(
                    gw_core::account::RT_DEAD_FP_KEY.into(),
                    serde_json::json!(fp),
                );
            }
            Arc::new(Account {
                account_id: "codex-r3".into(),
                provider: "codex".into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra,
            })
        };

        // 1) P1-1: acknowledge_extra 吸收新根凭据时必须整套同步 AT/WS/id_token/email/proxy/rt_dead_fp，绝不跨号撕裂
        let dead_a_fp = crate::worker::rt_fingerprint("rt-a");
        let sched = AccountScheduler::new(
            vec![mk_codex("rt-a", "at-a", "ws-a", "a@x.com", Some(&dead_a_fp))],
            &SchedulerConfig::default(),
        );
        assert!(sched.is_codex_invalid_refresh_token_latched("codex-r3"));
        let cur = sched.account("codex-r3").unwrap();
        sched.queue_extra(&cur, BTreeMap::from([("plan_type".into(), serde_json::json!("plus"))]));
        let pending = sched.pending_extra("codex-r3");
        let healthy_b = mk_codex("rt-b", "at-b", "ws-b", "b@x.com", None);
        assert!(sched.acknowledge_extra("codex-r3", &pending, &healthy_b.extra));
        let synced = sched.account("codex-r3").unwrap();
        assert_eq!(synced.extra_str("refresh_token"), Some("rt-b"));
        assert_eq!(synced.extra_str("access_token"), Some("at-b"));
        assert_eq!(synced.extra_str("chatgpt_account_id"), Some("ws-b"));
        assert_eq!(synced.extra_str("email"), Some("b@x.com"));
        assert_eq!(synced.extra_str("proxy"), Some("http://127.0.0.1:1082"));
        assert!(synced.extra.get(gw_core::account::RT_DEAD_FP_KEY).is_none());
        assert!(!sched.is_codex_invalid_refresh_token_latched("codex-r3"));

        // 若新吸收的 RT 自身已在 DB 带匹配的 rt_dead_fp，则绝不可误解锁
        let dead_c_fp = crate::worker::rt_fingerprint("rt-c");
        sched.report_failure("codex-r3", UpstreamErrorKind::TokenInvalid);
        let cur2 = sched.account("codex-r3").unwrap();
        sched.queue_extra(&cur2, BTreeMap::from([("plan_type".into(), serde_json::json!("pro"))]));
        let pending2 = sched.pending_extra("codex-r3");
        let dead_c = mk_codex("rt-c", "at-c", "ws-c", "c@x.com", Some(&dead_c_fp));
        assert!(sched.acknowledge_extra("codex-r3", &pending2, &dead_c.extra));
        assert!(
            sched.is_codex_invalid_refresh_token_latched("codex-r3"),
            "DB 新 RT 若自身带匹配 rt_dead_fp，acknowledge_extra 不得误解锁"
        );

        // 2) P1-2: queue_codex_dead_rt_fp_checked 拒绝过期 root_cred_gen（如 reset?force=true 后）且打标 requires_credentials=true
        let root_gen_before = sched.credential_gen("codex-r3");
        let at_gen_before = sched.at_gen("codex-r3");
        assert!(sched.reset_account_with_force("codex-r3", true).unwrap());
        assert!(
            !sched.queue_codex_dead_rt_fp_checked(
                "codex-r3",
                "rt-c",
                &dead_c_fp,
                root_gen_before,
                at_gen_before,
            ),
            "reset?force=true 推进 root_cred_gen 后，旧世代迟到死 RT 落盘必须原子拒绝"
        );
        // 清理旧 rt_dead_fp 后，同世代写入必须成功且标记 requires_credentials = true
        let cur3 = sched.account("codex-r3").unwrap();
        sched.queue_extra(
            &cur3,
            BTreeMap::from([(
                gw_core::account::RT_DEAD_FP_KEY.into(),
                serde_json::Value::Null,
            )]),
        );
        assert!(
            !sched
                .account("codex-r3")
                .unwrap()
                .extra
                .contains_key(gw_core::account::RT_DEAD_FP_KEY),
            "queue_extra 写 rt_dead_fp=null 必须立即删键"
        );
        let root_now = sched.credential_gen("codex-r3");
        let at_now = sched.at_gen("codex-r3");
        assert!(sched.queue_codex_dead_rt_fp_checked(
            "codex-r3",
            "rt-c",
            &dead_c_fp,
            root_now,
            at_now,
        ));
        assert!(
            sched
                .pending_extra("codex-r3")
                .get(gw_core::account::RT_DEAD_FP_KEY)
                .is_some_and(|c| c.requires_credentials),
            "rt_dead_fp 写入必须带 requires_credentials=true 走 SQLite 凭据链 CAS"
        );

        // 3) P2-2: report_failure_full 绝不穿透 SuspendedRetired / InvalidApiKey / ApiKeyInvalidCooldown
        let kiro_acc = Arc::new(Account {
            account_id: "kiro-r3".into(),
            provider: "kiro".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([("refresh_token".into(), serde_json::json!("krt-1"))]),
        });
        let sched_k = AccountScheduler::new(vec![kiro_acc], &SchedulerConfig::default());
        {
            let mut entries = sched_k.entries.lock();
            let e = entries.get_mut("kiro-r3").unwrap();
            e.disabled = true;
            e.disabled_reason = Some(DisabledReason::SuspendedRetired);
        }
        sched_k.report_failure("kiro-r3", UpstreamErrorKind::TokenInvalid);
        assert_eq!(
            sched_k.entries.lock().get("kiro-r3").unwrap().disabled_reason,
            Some(DisabledReason::SuspendedRetired),
            "TokenInvalid 不得覆盖 SuspendedRetired"
        );

        // sync_accounts_since 对已带匹配 rt_dead_fp 的新 Codex RT 同样拒绝自动解锁
        let sched_sync = AccountScheduler::new(
            vec![mk_codex("rt-a", "at-a", "ws-a", "a@x.com", None)],
            &SchedulerConfig::default(),
        );
        sched_sync.report_failure("codex-r3", UpstreamErrorKind::TokenInvalid);
        assert!(sched_sync.is_codex_invalid_refresh_token_latched("codex-r3"));
        let dead_d_fp = crate::worker::rt_fingerprint("rt-d");
        sched_sync.sync_accounts(vec![mk_codex("rt-d", "at-d", "ws-d", "d@x.com", Some(&dead_d_fp))]);
        assert!(
            sched_sync.is_codex_invalid_refresh_token_latched("codex-r3"),
            "sync_accounts 换入的 RT 若自身带匹配 rt_dead_fp，绝不得自动解锁"
        );
    }

    #[tokio::test]
    async fn round4_slice3_dead_rt_latch_disables_routing_invalidates_sibling_lease_and_syncs_codex_keys() {
        let mk_codex = |rt: &str, dead_fp: Option<&str>, os: &str, tz: &str| {
            let mut extra = BTreeMap::from([
                ("refresh_token".into(), serde_json::json!(rt)),
                ("access_token".into(), serde_json::json!(format!("at-{rt}"))),
                ("chatgpt_account_id".into(), serde_json::json!(format!("ws-{rt}"))),
                ("codex_os_type".into(), serde_json::json!(os)),
                ("codex_timezone".into(), serde_json::json!(tz)),
                ("egress_geo".into(), serde_json::json!("US")),
            ]);
            if let Some(fp) = dead_fp {
                extra.insert(gw_core::account::RT_DEAD_FP_KEY.into(), serde_json::json!(fp));
            }
            Arc::new(Account {
                account_id: "codex-r4".into(),
                provider: CODEX_PROVIDER.into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra,
            })
        };

        // 1) P0-1 & P1-2: 启用态账号仅经 queue_codex_dead_rt_fp_checked（模拟 /models 或 /probe）写死 RT 时，
        //    必须同步置 disabled=true + InvalidRefreshToken，entry_gate 拒选，且并发同号租约 is_lease_still_valid=false
        let sched = AccountScheduler::new(
            vec![mk_codex("rt-1", None, "Ubuntu", "UTC")],
            &SchedulerConfig::default(),
        );
        let root_gen = sched.credential_gen("codex-r4").unwrap();
        let at_gen = sched.at_gen("codex-r4").unwrap();
        assert!(sched.is_lease_still_valid("codex-r4", root_gen));

        let dead_1 = crate::worker::rt_fingerprint("rt-1");
        assert!(sched.queue_codex_dead_rt_fp_checked(
            "codex-r4",
            "rt-1",
            &dead_1,
            Some(root_gen),
            Some(at_gen),
        ));
        {
            let entries = sched.entries.lock();
            let e = entries.get("codex-r4").unwrap();
            assert!(e.disabled, "P0-1: 写入 dead RT 后必须立刻禁用以防路由黑洞");
            assert_eq!(e.disabled_reason, Some(DisabledReason::InvalidRefreshToken));
        }
        assert!(
            !sched.is_lease_still_valid("codex-r4", root_gen),
            "P1-2: 同号并发租约在 InvalidRefreshToken 锁存后必须判失效以安全切号"
        );
        assert!(
            sched.acquire(None).await.is_err(),
            "P0-1: 写入 dead RT 锁存后调度器绝不得再把用户流量路由给该号"
        );

        // 2) P0-1: sync_accounts_since 吸收到启用态 + 匹配 rt_dead_fp 时同步禁用
        let sched2 = AccountScheduler::new(
            vec![mk_codex("rt-2", None, "Ubuntu", "UTC")],
            &SchedulerConfig::default(),
        );
        let dead_2 = crate::worker::rt_fingerprint("rt-2");
        sched2.sync_accounts(vec![mk_codex("rt-2", Some(&dead_2), "Ubuntu", "UTC")]);
        assert!(
            sched2.acquire(None).await.is_err(),
            "P0-1: sync_accounts 吸收到匹配 rt_dead_fp 的启用账号必须立即禁选"
        );

        // 3) P2-1: acknowledge_extra 根凭据换绑同步 Codex 伴随身份/地理字段
        let sched3 = AccountScheduler::new(
            vec![mk_codex("rt-a", None, "Ubuntu", "UTC")],
            &SchedulerConfig::default(),
        );
        let cur = sched3.account("codex-r4").unwrap();
        sched3.queue_extra(&cur, BTreeMap::from([("access_token".into(), serde_json::json!("at-stale"))]));
        let written = sched3.pending_extra("codex-r4");
        let actual_new = BTreeMap::from([
            ("refresh_token".into(), serde_json::json!("rt-b")),
            ("access_token".into(), serde_json::json!("at-b")),
            ("chatgpt_account_id".into(), serde_json::json!("ws-b")),
            ("codex_os_type".into(), serde_json::json!("macOS")),
            ("codex_timezone".into(), serde_json::json!("Asia/Tokyo")),
            ("egress_geo".into(), serde_json::json!("JP")),
            ("plan_type".into(), serde_json::json!("pro")),
        ]);
        sched3.acknowledge_extra("codex-r4", &written, &actual_new);
        let synced = sched3.account("codex-r4").unwrap();
        assert_eq!(synced.extra_str("codex_os_type"), Some("macOS"));
        assert_eq!(synced.extra_str("codex_timezone"), Some("Asia/Tokyo"));
        assert_eq!(synced.extra_str("egress_geo"), Some("JP"));
        assert_eq!(synced.extra_str("plan_type"), Some("pro"));
    }

    #[tokio::test]
    async fn round5_slice3_dead_rt_clear_rollback_non_rt_latch_guard_and_timezone_sync() {
        let mk_codex = |rt: &str, ws: &str, dead_fp: Option<&str>, tz: &str, geo: &str| {
            let mut extra = BTreeMap::from([
                ("refresh_token".into(), serde_json::json!(rt)),
                ("access_token".into(), serde_json::json!(format!("at-{rt}"))),
                ("chatgpt_account_id".into(), serde_json::json!(ws)),
                ("timezone".into(), serde_json::json!(tz)),
                ("geo".into(), serde_json::json!(geo)),
            ]);
            if let Some(fp) = dead_fp {
                extra.insert(gw_core::account::RT_DEAD_FP_KEY.into(), serde_json::json!(fp));
            }
            Arc::new(Account {
                account_id: "codex-r5".into(),
                provider: CODEX_PROVIDER.into(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra,
            })
        };

        // 1) P1-1: rollback_codex_dead_rt_clear 恢复内存 rt_dead_fp 与 InvalidRefreshToken 锁存，不破坏其他待写项
        let dead_1 = crate::worker::rt_fingerprint("rt-1");
        let sched = AccountScheduler::new(
            vec![mk_codex("rt-1", "ws-1", Some(&dead_1), "UTC", "US")],
            &SchedulerConfig::default(),
        );
        let base = sched.account("codex-r5").unwrap();
        sched.queue_extra(&base, BTreeMap::from([("note".into(), serde_json::json!("keep"))]));
        let base2 = sched.account("codex-r5").unwrap();
        assert!(!sched.queue_extra_for_credentials(
            &base2,
            BTreeMap::from([(gw_core::account::RT_DEAD_FP_KEY.into(), serde_json::Value::Null)]),
        ));
        let failed_changes = sched.pending_extra("codex-r5");
        assert!(failed_changes.get(gw_core::account::RT_DEAD_FP_KEY).unwrap().requires_credentials);
        assert!(sched.account("codex-r5").unwrap().extra.get(gw_core::account::RT_DEAD_FP_KEY).is_none());
        sched.rollback_codex_dead_rt_clear("codex-r5", &serde_json::json!(dead_1), &failed_changes);
        assert_eq!(
            sched.account("codex-r5").unwrap().extra_str(gw_core::account::RT_DEAD_FP_KEY),
            Some(dead_1.as_str()),
            "P1-1: DB 落库失败回滚必须恢复 rt_dead_fp"
        );
        assert!(sched.pending_extra("codex-r5").contains_key("note"));
        assert!(!sched.pending_extra("codex-r5").contains_key(gw_core::account::RT_DEAD_FP_KEY));
        assert!(sched.acquire(None).await.is_err());

        // 2) P2-3: 仅变更非 RT 根字段（chatgpt_account_id）且 RT 仍为死 RT 时，sync 与 acknowledge_extra 均不得误解锁
        let sched2 = AccountScheduler::new(
            vec![mk_codex("rt-dead", "ws-a", None, "UTC", "US")],
            &SchedulerConfig::default(),
        );
        let dead_u64 = gw_core::error::credential_refresh_token_fp("rt-dead");
        {
            let mut entries = sched2.entries.lock();
            let e = entries.get_mut("codex-r5").unwrap();
            apply_codex_dead_rt_latch(e, dead_u64);
        }
        // sync 改变 ws-a -> ws-b 但 refresh_token 仍是 rt-dead
        sched2.sync_accounts(vec![mk_codex("rt-dead", "ws-b", None, "UTC", "US")]);
        {
            let entries = sched2.entries.lock();
            let e = entries.get("codex-r5").unwrap();
            assert!(e.disabled && e.disabled_reason == Some(DisabledReason::InvalidRefreshToken),
                "P2-3: 仅变更非 RT 根键不得误解锁死 RT");
        }
        // sync 真正换成新 rt-fresh -> 应自动解除禁用
        sched2.sync_accounts(vec![mk_codex("rt-fresh", "ws-b", None, "UTC", "US")]);
        {
            let entries = sched2.entries.lock();
            let e = entries.get("codex-r5").unwrap();
            assert!(!e.disabled && e.disabled_reason.is_none(),
                "P2-3: 更换新 refresh_token 后应自动解除 InvalidRefreshToken");
        }

        // 3) P2-2: acknowledge_extra 根凭据换绑同步 timezone / geo 并清掉换绑前残留 pending_extra
        let sched3 = AccountScheduler::new(
            vec![mk_codex("rt-old", "ws-old", None, "America/New_York", "US")],
            &SchedulerConfig::default(),
        );
        let cur3 = sched3.account("codex-r5").unwrap();
        sched3.queue_extra(
            &cur3,
            BTreeMap::from([
                ("access_token".into(), serde_json::json!("at-stale")),
                ("timezone".into(), serde_json::json!("America/Chicago")),
            ]),
        );
        let written3 = sched3.pending_extra("codex-r5");
        let actual3 = BTreeMap::from([
            ("refresh_token".into(), serde_json::json!("rt-new")),
            ("access_token".into(), serde_json::json!("at-new")),
            ("chatgpt_account_id".into(), serde_json::json!("ws-new")),
            ("timezone".into(), serde_json::json!("Asia/Tokyo")),
            ("geo".into(), serde_json::json!("JP")),
        ]);
        // 仅把 access_token 作为 written 确认，模拟 timezone 仍是尚未落盘的换绑前 pending
        let partial_written: gw_core::account::ExtraChanges = written3
            .into_iter()
            .filter(|(k, _)| k == "access_token")
            .collect();
        sched3.acknowledge_extra("codex-r5", &partial_written, &actual3);
        let acc3 = sched3.account("codex-r5").unwrap();
        assert_eq!(acc3.extra_str("timezone"), Some("Asia/Tokyo"));
        assert_eq!(acc3.extra_str("geo"), Some("JP"));
        assert!(
            !sched3.pending_extra("codex-r5").contains_key("timezone"),
            "P2-2: 根凭据换绑时必须清掉残留的旧 timezone pending_extra"
        );
    }
}
