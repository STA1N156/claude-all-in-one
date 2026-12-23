import { STANDALONE_PROVIDERS, providerDisplayName } from '@/lib/providers'

import type {
  AccountDisplayStatus,
  AccountGroupMembership,
  AccountModelEntry,
  AccountRow,
  AccountRuntimeEntry,
  AccountRuntimeInstance,
  GooglePlanLaneStatus,
  OnDemandQuota,
} from './types'

export type AccountRuntimeState = 'loading' | 'error' | 'ready'

/** 把按 worker 实例组织的运行态摊平成 account_id 索引；同号出现在多实例时偏向在线实例。 */
export function mergeRuntimeByAccount(
  instances: AccountRuntimeInstance[] | undefined,
): Map<string, AccountRuntimeEntry> {
  const map = new Map<string, AccountRuntimeEntry>()
  for (const instance of instances ?? []) {
    for (const status of instance.accounts_status ?? []) {
      const existing = map.get(status.account_id)
      if (!existing || (instance.online && !existing.online)) {
        map.set(status.account_id, { status, online: instance.online })
      }
    }
  }
  return map
}

const SEVEN_DAYS_SECS = 7 * 86_400

/** 解析 `google_plan_auth_issued_at`（RFC3339 或 Unix 秒/毫秒数字字符串）为 Unix 秒。 */
export function parseGooglePlanIssuedAtSecs(raw: string | null | undefined): number | null {
  if (!raw) return null
  const trimmed = raw.trim()
  if (trimmed === '') return null
  if (/^\d+(?:\.\d+)?$/.test(trimmed)) {
    const num = Number(trimmed)
    if (!Number.isFinite(num) || num <= 0) return null
    return num > 1e12 ? num / 1000 : num
  }
  const ms = Date.parse(trimmed)
  return Number.isFinite(ms) ? ms / 1000 : null
}

/** 推导 3P 授权 7 天过期时刻（Unix 秒）：优先运行时窗口 reset_at，回落 auth_issued_at + 7d。 */
function deriveGooglePlanAuthExpiresAtSec(
  row: AccountRow,
  gp: GooglePlanLaneStatus | null,
): number | null {
  const windows = gp?.quota?.windows ?? []
  const lifetimeWindow = windows.find((w) => w.reset_at != null && Number.isFinite(w.reset_at))
  if (lifetimeWindow?.reset_at != null && Number.isFinite(lifetimeWindow.reset_at)) {
    return lifetimeWindow.reset_at
  }
  const issuedAtSec = parseGooglePlanIssuedAtSecs(row.google_plan_auth_issued_at)
  return issuedAtSec !== null ? issuedAtSec + SEVEN_DAYS_SECS : null
}

/** 当 AGY 原生通道关闭或无凭证时，按 3P（google_plan）通道推导账号主状态。 */
function deriveInactiveAgyGooglePlanStatus(
  row: AccountRow,
  gp: GooglePlanLaneStatus | null,
): AccountDisplayStatus {
  const bound = row.google_plan_bound ?? gp?.bound ?? false
  const enabled = row.google_plan_enabled ?? gp?.enabled ?? false
  if (!bound || !enabled || gp?.enabled === false) {
    return { kind: 'disabled' }
  }
  const expiresAtSec = deriveGooglePlanAuthExpiresAtSec(row, gp)
  if (expiresAtSec !== null && expiresAtSec <= Math.floor(Date.now() / 1000)) {
    return { kind: 'invalid_refresh_token' }
  }
  if (!gp) {
    return { kind: 'offline' }
  }
  const blockedReason =
    typeof gp.blocked_reason === 'string' && gp.blocked_reason.trim() !== ''
      ? gp.blocked_reason.trim()
      : null
  if (!gp.disabled) {
    if (blockedReason === 'global_disabled') return { kind: 'disabled' }
    if (blockedReason === 'pool_breaker' || blockedReason === 'protocol_guard') {
      return { kind: 'lane_blocked', reason: blockedReason }
    }
    if (blockedReason !== null || gp.effective_routable === false) {
      return { kind: 'lane_blocked', reason: blockedReason ?? 'not_routable' }
    }
    if (gp.reason === 'config') return { kind: 'disabled' }
    return { kind: 'ok' }
  }

  switch (gp.reason) {
    case 'rate_limited':
    case 'cooldown':
      return { kind: 'rate_limited', secs: gp.cooldown_remaining_secs }
    case 'empty_response':
      return { kind: 'empty_response', secs: gp.cooldown_remaining_secs }
    case 'temporarily_suspended':
      return { kind: 'suspended', secs: gp.cooldown_remaining_secs }
    case 'suspended_retired':
      return { kind: 'retired' }
    case 'quota_exhausted':
      return { kind: 'quota_exhausted' }
    case 'quota_window':
      return { kind: 'quota_window', secs: gp.cooldown_remaining_secs }
    case 'invalid_refresh_token':
    case 'reauth_required':
      return { kind: 'invalid_refresh_token' }
    case 'too_many_failures':
    case 'invalid_config':
      return { kind: 'too_many_failures' }
    case 'config':
      if (blockedReason === 'pool_breaker' || blockedReason === 'protocol_guard') {
        return { kind: 'lane_blocked', reason: blockedReason }
      }
      return { kind: 'disabled' }
    default:
      if (gp.cooldown_remaining_secs > 0) {
        return { kind: 'rate_limited', secs: gp.cooldown_remaining_secs }
      }
      if (blockedReason === 'global_disabled') return { kind: 'disabled' }
      if (blockedReason !== null || gp.effective_routable === false) {
        return { kind: 'lane_blocked', reason: blockedReason ?? 'not_routable' }
      }
      return gp.reason ? { kind: 'too_many_failures' } : { kind: 'disabled' }
  }
}

/**
 * AGY 账号的原生 AGY 通道是否处于停用/无凭证状态（纯 3P AGY 账号或已关闭 AGY 通道的混合账号）。
 * 此类账号调用 AGY 原生 `/refresh` 与 `/test-chat` 会被 worker 固定拒收 400，UI 应隐藏这两个入口。
 */
export function isAgyLaneInactive(
  row: Pick<AccountRow, 'provider' | 'agy_has_credentials' | 'agy_disabled'>,
  runtime?: AccountRuntimeEntry,
): boolean {
  if (row.provider !== 'agy') return false
  const runtimeAgyDisabled = runtime?.online ? runtime.status.google_plan?.agy_disabled : undefined
  return row.agy_has_credentials === false || (row.agy_disabled ?? runtimeAgyDisabled ?? false)
}

/**
 * 配置行 + 运行态 merge 出展示状态：
 * - 配置 disabled        => 已停用
 * - AGY 原生通道关闭/无凭证 => 按 3P（google_plan）通道状态推导，避免双通道皆停仍误报正常
 * - runtime 缺失/实例离线 => 离线/未服务
 * - runtime 启用         => 正常
 * - 其余按 reason 细分（冷却类带剩余秒数）
 */
export function deriveAccountStatus(
  row: AccountRow,
  runtime: AccountRuntimeEntry | undefined,
): AccountDisplayStatus {
  // 自动退役会落库 disabled=1:先判 row.disabled 会把 runtime 的 suspended_retired
  // 永远遮成普通「已停用」(红标签变死代码,退役号混进人工停用堆)。runtime 在线且
  // 报退役时优先展示退役。
  if (row.disabled) {
    if (runtime?.online && runtime.status.reason === 'suspended_retired') {
      return { kind: 'retired' }
    }
    return { kind: 'disabled' }
  }
  if (row.provider === 'agy' && (row.agy_disabled === true || row.agy_has_credentials === false)) {
    if (row.google_plan_bound === false || row.google_plan_enabled === false) {
      return { kind: 'disabled' }
    }
  }
  if (!runtime || !runtime.online) return { kind: 'offline' }

  const status = runtime.status
  if (row.provider === 'agy') {
    const gp = status.google_plan ?? null
    const agyLaneInactive =
      row.agy_has_credentials === false || (row.agy_disabled ?? gp?.agy_disabled ?? false)
    if (agyLaneInactive) {
      return deriveInactiveAgyGooglePlanStatus(row, gp)
    }
  }

  if (!status.disabled) {
    // 复活观察期:冷却刚过、单飞探测中 —— 与"正常"区分开,免得排查时
    // 把单飞限流误判成并发闸坏了。
    if (status.probation) return { kind: 'probation' }
    return { kind: 'ok' }
  }

  switch (status.reason) {
    case 'rate_limited':
      return { kind: 'rate_limited', secs: status.cooldown_remaining_secs }
    case 'empty_response':
      return { kind: 'empty_response', secs: status.cooldown_remaining_secs }
    case 'temporarily_suspended':
      return { kind: 'suspended', secs: status.cooldown_remaining_secs }
    case 'suspended_retired':
      return { kind: 'retired' }
    case 'quota_exhausted':
      return { kind: 'quota_exhausted' }
    // 额度窗口(如 agy 5 小时 / Codex 5h·7d)用完:冷却到上游给的重置时刻,到点自动恢复。
    case 'quota_window':
      return { kind: 'quota_window', secs: status.cooldown_remaining_secs }
    case 'invalid_refresh_token':
      return { kind: 'invalid_refresh_token' }
    case 'too_many_failures':
      return { kind: 'too_many_failures' }
    case 'config':
    default:
      // 'config' 或后端新增的未知原因：归并为「已停用」灰
      return { kind: 'disabled' }
  }
}

/** 取脱敏后的 refresh_token（尾号核对用）；没有则返回 null。 */
export function getMaskedRefreshToken(extra: Record<string, unknown>): string | null {
  const value = extra['refresh_token']
  return typeof value === 'string' && value !== '' ? value : null
}

/** 并发上限输入校验：>= 1 的整数；非法返回 null。 */
export function parseConcurrency(input: string): number | null {
  if (input.trim() === '') return null
  const value = Number(input)
  return Number.isInteger(value) && value >= 1 ? value : null
}

/** 中档优先目标负载的上限，与后端 `PREFERRED_LOAD_MAX` 一致。 */
export const PREFERRED_LOAD_MAX = 64

/**
 * 中档优先目标负载输入校验：空串 = 关闭（返回 0）；(0, 上限] 的数原样返回；
 * 负数、超上限、非数字返回 null（非法）。
 */
export function parsePreferredLoad(input: string): number | null {
  const trimmed = input.trim()
  if (trimmed === '') return 0
  const value = Number(trimmed)
  if (!Number.isFinite(value)) return null
  if (value === 0) return 0
  return value > 0 && value <= PREFERRED_LOAD_MAX ? value : null
}

/** 后端回显的中档优先值 → 输入框文本（没开 = 空串）。 */
export function preferredLoadText(value: number | null | undefined): string {
  return typeof value === 'number' && Number.isFinite(value) && value > 0 ? String(value) : ''
}

/** 后端回显的端点值 → 下拉框取值（null / 缺失 / 空 = ''，即默认）。 */
export function kiroEndpointValue(value: string | null | undefined): string {
  return typeof value === 'string' ? value.trim().toLowerCase() : ''
}

/**
 * 调度优先级输入校验：任意整数（数值越小越优先，允许 0 / 负数）；非法（空 / 非整数）返回 null。
 * 用 `Number()` + `Number.isInteger()` 而非 parseInt 字符串往返比较，避免误拒
 * `007` / `+5` / `1e3` 等 `<input type="number">` 语法合法的整数写法。
 */
export function parsePriority(input: string): number | null {
  if (input.trim() === '') return null
  const value = Number(input)
  return Number.isInteger(value) ? value : null
}

/**
 * 调度优先级两档:高=0,低=100。前端只暴露高/低两档;后端 priority 仍是 i64
 * (分层 LRU 支持任意层),故两档映射到固定数值即可,零数据迁移(线上恰为 0 / 100)。
 */
export type PriorityTier = 'high' | 'low'
export const HIGH_PRIORITY = 0
export const LOW_PRIORITY = 100

/** 两档 → 后端数值。 */
export function tierToPriority(tier: PriorityTier): number {
  return tier === 'high' ? HIGH_PRIORITY : LOW_PRIORITY
}

/** 后端数值 → 两档:< 100 视为「高」(兼容历史 0 及任意 < 100 的值),其余「低」。 */
export function priorityToTier(priority: number): PriorityTier {
  return priority < LOW_PRIORITY ? 'high' : 'low'
}

/**
 * 编辑账号时的成员边差集:草稿 vs 后端当前值。
 *
 * - `upserts` —— 新增的组,以及**只改了组内优先级**的组(后端 upsert 语义相同,同一个调用)
 * - `removals` —— 取消勾选的组名
 *
 * 两者都为空 = 没动过成员边,调用方**一个请求都不该发**。
 */
export interface MembershipDiff {
  upserts: AccountGroupMembership[]
  removals: string[]
}

export function diffMemberships(
  original: AccountGroupMembership[],
  draft: AccountGroupMembership[],
): MembershipDiff {
  const before = new Map(original.map((m) => [m.name, m.priority]))
  const upserts = draft.filter((m) => before.get(m.name) !== m.priority)
  const draftNames = new Set(draft.map((m) => m.name))
  const removals = original.filter((m) => !draftNames.has(m.name)).map((m) => m.name)
  return { upserts, removals }
}

/** 积分/美元展示:接近整数用整数千分位,否则保留两位小数(Cursor 官方额度是美元)。 */
export function formatCredits(n: number): string {
  if (Number.isFinite(n) && Math.abs(n - Math.round(n)) < 1e-9) {
    return Math.round(n).toLocaleString()
  }
  return n.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 })
}

/** 模型不可用标记剩余时间的短格式:< 1h 显示分钟(下限 1m),否则显示小时(整点不带小数)。 */
export function formatMarkTtl(secs: number): string {
  if (secs < 3600) return `${Math.max(1, Math.round(secs / 60))}m`
  const h = secs / 3600
  return `${Number.isInteger(h) ? h : h.toFixed(1)}h`
}

/** 模型可用四态(「查看模型」弹窗的展示口径)。 */
export type ModelAvailability = 'available' | 'marked' | 'blocked' | 'unsupported'

/**
 * 模型可用四态推导:档位不支持 > 被标记 > 通道被拦截(available=false) > 可用。
 * `mark_remaining_secs` 为 0(即将到期)仍算标记中,与后端 `is_none()` 判定对齐；
 * 当 3P 池熔断或协议守卫触发时，后端返回 `supported=true, mark_remaining_secs=null, available=false`，
 * 必须归为 `blocked` 而不能误报绿色「可用」。
 */
export function deriveModelAvailability(m: AccountModelEntry): ModelAvailability {
  if (!m.supported) return 'unsupported'
  if (m.mark_remaining_secs != null) return 'marked'
  if (!m.available) return 'blocked'
  return 'available'
}

/** 对账判据:Kiro 已用比日志累计多出 max(30, 5% × Kiro 已用) 才算「对不上」。 */
export const CREDIT_MISMATCH_MIN = 30
export const CREDIT_MISMATCH_RATIO = 0.05

/**
 * Kiro 实时「已用」与我们日志累计积分的差(gap = Kiro − 日志)。
 * - 只有**正差**超阈值才报:Kiro 记的比我们多 → 号可能被别处在用,或导入前就用过。
 *   没拿到用量就失败的请求不入日志、上游却可能已扣,也会造成小正差(每号几积分),阈值把它吸收掉。
 * - 负差(日志多于 Kiro)不报:2026-10-08 实测 7 个号 ≤3%,停流 40 分钟不变 —— 不是计数滞后,
 *   是 Kiro 实扣略少于逐条回传的计费值,对我方无害。
 */
export function creditGap(kiroUsed: number, logged: number): { gap: number; mismatch: boolean } {
  const gap = kiroUsed - logged
  return {
    gap,
    mismatch: gap > Math.max(CREDIT_MISMATCH_MIN, CREDIT_MISMATCH_RATIO * kiroUsed),
  }
}

/** 剩余是否吃紧(超额/为 0/< 上限 10%）—— 用于标红提示该换号。 */
export function isQuotaLow(remaining: number, limit: number): boolean {
  if (remaining < 0) return true // 超额一定标红(即使上限未知)
  if (limit <= 0) return false // 上限未知且未超额:不误报
  return remaining <= 0 || remaining / limit < 0.1
}

/** 美元金额短格式($ + 千分位;整数不带小数)。超额额度列专用。 */
export function formatUsd(n: number): string {
  return `$${formatCredits(n)}`
}

/**
 * 超额（on-demand）展示三态：
 * - `off`：未开启（面板显示「关」）
 * - `unlimited`：已开启但不限额
 * - `on`：已开启且有上限
 *
 * null/缺省（该 provider 无超额概念，或还没查到）由调用方按「—」处理。
 */
export function onDemandState(od: OnDemandQuota): 'off' | 'unlimited' | 'on' {
  if (!od.enabled) return 'off'
  if (od.unlimited || od.limit == null || od.limit <= 0) return 'unlimited'
  return 'on'
}

/**
 * 超额是否吃紧（已用 ≥ 上限 80%）—— 标黄提醒即将触顶（触顶后上游会开始拒绝请求）。
 * 不限额/未开启永不吃紧。
 */
export function isOnDemandHigh(od: OnDemandQuota): boolean {
  if (onDemandState(od) !== 'on' || od.limit == null || od.limit <= 0) return false
  return od.used / od.limit >= 0.8
}

/**
 * 模型白名单判定,**镜像后端 `gw-core::account::model_allowlist_allows` 的语义**:
 * - `null` / 缺失 = 不限(放行一切);
 * - 空数组 = 全禁(fail-closed,写侧正常不会存出这个形态);
 * - 条目小写精确匹配,`前缀*` 通配仅限末尾。
 * 用途:把账号现有白名单换算成「查看模型」弹窗的勾选基线。改这里必须同步后端匹配器。
 */
export function modelAllowlistAllows(
  allowlist: string[] | null | undefined,
  modelId: string,
): boolean {
  if (allowlist == null) return true
  const id = modelId.toLowerCase()
  return allowlist.some((raw) => {
    const entry = raw.toLowerCase()
    if (entry.endsWith('*')) return id.startsWith(entry.slice(0, -1))
    return id === entry
  })
}

/** 配额展示口径:'windows' = 滚动窗口利用率(5h/7d,Claude OAuth/ccmax);
 *  'credits' = 剩余/上限(Kiro=积分;Cursor=官方账期美元)。 */
export type QuotaKind = 'credits' | 'windows' | 'none'

/** provider → 配额口径。dario(claude-dario)无积分概念,只有 5h/7d 利用率窗口;
 *  cursor 走官方 GetCurrentPeriodUsage,与 Kiro 一样用剩余/上限列(单位美元,见 label)。 */
export function quotaKindForProvider(provider: string): QuotaKind {
  // codex:ChatGPT 的 5h / 周用量窗口(wham/usage 与 rate_limits 事件)。
  if (provider === 'claude-dario' || provider === 'codex') return 'windows'
  // agy / google-plan / kilo: 展示窗口（agy 为 5h/周用量窗口；google-plan 为 7d、kilo 为 30d 授权寿命窗口）。
  if (provider === 'agy' || provider === 'google-plan' || provider === 'kilo') return 'windows'
  // cursor 曾标 'none'(后端未采集);现已接 DashboardService,与积分列同形展示美元。
  if (provider === 'cursor') return 'credits'
  return 'credits'
}

export type AccountStatusFilter = 'ok' | 'abnormal' | 'cooling' | 'exhausted' | 'disabled'
export type AccountConcurrencyFilter = 'full' | 'concurrency_anomaly'
export type AccountHealthFilter = AccountStatusFilter | AccountConcurrencyFilter

const COOLING_STATUSES = new Set<AccountDisplayStatus['kind']>([
  'rate_limited', 'empty_response', 'suspended', 'quota_window', 'probation',
])
const ABNORMAL_STATUSES = new Set<AccountDisplayStatus['kind']>([
  'offline', 'invalid_refresh_token', 'too_many_failures', 'lane_blocked',
])

/** 状态下拉与健康标签共用的五态归并。 */
export function accountStatusBucket(status: AccountDisplayStatus): AccountStatusFilter {
  if (status.kind === 'ok') return 'ok'
  if (ABNORMAL_STATUSES.has(status.kind)) return 'abnormal'
  if (COOLING_STATUSES.has(status.kind)) return 'cooling'
  if (status.kind === 'quota_exhausted') return 'exhausted'
  return 'disabled'
}

export function matchesAccountStatus(
  row: AccountRow,
  runtime: AccountRuntimeEntry | undefined,
  filter: AccountStatusFilter | 'all',
  runtimeState: AccountRuntimeState = 'ready',
): boolean {
  if (filter === 'all') return true
  if (runtimeState !== 'ready') return false
  return accountStatusBucket(deriveAccountStatus(row, runtime)) === filter
}

/**
 * 账号订阅档推导：
 * 1. 优先用 runtime.quota.label（如 "KIRO PRO"）。
 * 2. 回落 row.extra.subscription_title（未脱敏字符串）。
 * 3. 大写后按关键字归档；无法识别时返回 null（未知）。
 * 仅对 kiro provider 有意义；其他 provider 直接传 undefined runtime 即可。
 */
export function deriveTier(
  row: AccountRow,
  runtime?: AccountRuntimeEntry,
): KiroTier | null {
  const raw =
    (runtime?.status?.quota?.label ?? null) ||
    (typeof row.extra?.subscription_title === 'string' ? row.extra.subscription_title : null)
  if (!raw) return null
  const upper = raw.toUpperCase()
  if (upper.includes('POWER')) return 'POWER'
  // PRO MAX / PRO+ 要先于 PRO 判断,否则都会被并进 PRO
  if (upper.includes('PRO MAX') || upper.includes('PROMAX')) return 'PRO MAX'
  if (upper.includes('PRO+') || upper.includes('PRO PLUS')) return 'PRO+'
  if (upper.includes('STUDENT')) return 'STUDENT'
  if (upper.includes('PRO')) return 'PRO'
  if (upper.includes('FREE')) return 'FREE'
  return 'OTHER'
}

/** Kiro 订阅档(按 quota.label / subscription_title 归档)。 */
export type KiroTier = 'PRO MAX' | 'PRO+' | 'PRO' | 'POWER' | 'STUDENT' | 'FREE' | 'OTHER'

export const UNKNOWN_TIER_FILTER = 'unknown'

export function normalizePlanTier(raw: string): string {
  const upper = raw.trim().toUpperCase()
  if (upper.includes('PROLITE')) return 'PRO LITE'
  if (upper.includes('ENTERPRISE')) return 'ENTERPRISE'
  if (upper.includes('BUSINESS') || upper.includes('TEAM')) return 'BUSINESS'
  if (upper.includes('PRO')) return 'PRO'
  if (upper.includes('PLUS')) return 'PLUS'
  if (upper.includes('FREE')) return 'FREE'
  return upper
}

/** Kiro 沿用旧标签归档；Codex 依次从 quota 与账号套餐字段兜底并规范成短档名。 */
export function deriveAccountTier(
  row: AccountRow,
  runtime?: AccountRuntimeEntry,
): string | null {
  if (row.provider === 'kiro') return deriveTier(row, runtime)
  if (row.provider === 'kilo') {
    const rawTier = runtime?.status.quota?.plan_tier
    if (typeof rawTier === 'string' && rawTier.trim() !== '') {
      const normalized = rawTier.trim().toUpperCase().replace(/_/g, ' ')
      return normalized
    }
    if (typeof row.kilo_byok_model_count === 'number' && row.kilo_byok_model_count > 0) {
      return 'SIWC BYOK'
    }
    return null
  }
  if (!['agy', 'cursor', 'codex', 'google-plan'].includes(row.provider)) return null
  const quota = runtime?.status.quota
  if (row.provider === 'codex') {
    const candidates = [quota?.plan_tier, quota?.label, row.extra?.plan_type, row.extra?.subscription_title]
    const raw = candidates.find((value): value is string => typeof value === 'string' && value.trim() !== '')
    return raw === undefined ? null : normalizePlanTier(raw)
  }
  const raw = quota?.plan_tier
  if (typeof raw !== 'string' || raw.trim() === '') return null
  return raw.trim().toUpperCase()
}

export interface AccountTierOption {
  tier: string | null
  count: number
}

export function buildTierOptions(
  rows: AccountRow[],
  runtimeByAccount: Map<string, AccountRuntimeEntry>,
  providerFilter: string,
): AccountTierOption[] {
  const counts = new Map<string | null, number>()
  for (const row of rows) {
    if (providerFilter !== 'all' && row.provider !== providerFilter) continue
    const tier = deriveAccountTier(row, runtimeByAccount.get(row.account_id))
    counts.set(tier, (counts.get(tier) ?? 0) + 1)
  }
  const preferred = ['PRO MAX', 'PRO+', 'PRO', 'PRO LITE', 'ULTRA', 'ULTRA 3P', 'SIWC BYOK', 'POWER', 'PAID', 'BUSINESS', 'ENTERPRISE', 'PLUS', 'STUDENT', 'FREE', 'OTHER']
  return [...counts.entries()]
    .sort(([a], [b]) => {
      if (a === null) return 1
      if (b === null) return -1
      const ai = preferred.indexOf(a)
      const bi = preferred.indexOf(b)
      if (ai !== -1 || bi !== -1) {
        return (ai === -1 ? preferred.length : ai) - (bi === -1 ? preferred.length : bi) || a.localeCompare(b)
      }
      return a.localeCompare(b)
    })
    .map(([tier, count]) => ({ tier, count }))
}

/** 档位是 FREE 类(Kiro FREE、agy free-tier、codex free 等)。不认识档位的号不算 FREE。 */
export function isFreeTier(row: AccountRow, runtime: AccountRuntimeEntry | undefined): boolean {
  const tier = deriveAccountTier(row, runtime)
  return tier !== null && tier.toUpperCase().includes('FREE')
}

export function matchesTierFilter(
  row: AccountRow,
  runtime: AccountRuntimeEntry | undefined,
  filter: string,
): boolean {
  if (filter === 'all') return true
  const tier = deriveAccountTier(row, runtime)
  return filter === UNKNOWN_TIER_FILTER ? tier === null : tier === filter
}

export type ConcurrencyAnomalyReason = 'over_limit' | 'negative_permits' | 'unavailable_in_flight'
export type ConcurrencyLevel = 'anomaly' | 'full' | 'high' | 'normal' | 'unavailable' | 'unknown'

export interface AccountConcurrency {
  inFlight: number | null
  max: number
  availablePermits: number | null
  full: boolean
  high: boolean
  anomalyReasons: ConcurrencyAnomalyReason[]
  level: ConcurrencyLevel
}

export function deriveConcurrency(
  row: AccountRow,
  runtime?: AccountRuntimeEntry,
  runtimeState: AccountRuntimeState = 'ready',
  displayStatus?: AccountDisplayStatus,
): AccountConcurrency {
  const known = runtimeState === 'ready'
  const online = known && runtime?.online === true
  const max = runtime?.status.max_concurrency ?? row.max_concurrency
  const gp = runtime?.status.google_plan ?? null
  const useGooglePlanInFlight =
    known &&
    row.provider === 'agy' &&
    gp !== null &&
    (row.agy_has_credentials === false || (row.agy_disabled ?? gp.agy_disabled ?? false))
  const availablePermits = useGooglePlanInFlight
    ? (typeof gp.in_flight === 'number' && Number.isFinite(gp.in_flight) ? max - gp.in_flight : null)
    : known
      ? (runtime?.status.available_permits ?? null)
      : null
  const inFlight = useGooglePlanInFlight
    ? (typeof gp.in_flight === 'number' && Number.isFinite(gp.in_flight) ? gp.in_flight : null)
    : availablePermits === null
      ? null
      : max - availablePermits
  const status = displayStatus ?? deriveAccountStatus(row, runtime)
  const anomalyReasons: ConcurrencyAnomalyReason[] = []
  if (online && inFlight !== null && inFlight > max) anomalyReasons.push('over_limit')
  if (online && availablePermits !== null && availablePermits < 0) anomalyReasons.push('negative_permits')
  const unexpectedInFlight = status.kind === 'probation' ? (inFlight ?? 0) > 1 : (inFlight ?? 0) > 0
  if (known && runtime && (!online || status.kind !== 'ok') && unexpectedInFlight) {
    anomalyReasons.push('unavailable_in_flight')
  }
  const full = online && inFlight !== null && max > 0 && inFlight >= max
  const high = online && inFlight !== null && max > 0 && inFlight / max >= 0.8
  const level: ConcurrencyLevel = anomalyReasons.length > 0
    ? 'anomaly'
    : !known
      ? 'unknown'
      : !online
        ? 'unavailable'
        : inFlight === null
          ? 'unknown'
          : full
            ? 'full'
            : high
              ? 'high'
              : 'normal'
  return { inFlight, max, availablePermits, full, high, anomalyReasons, level }
}

export type AccountHealthCounts = Record<AccountHealthFilter, number | null>

export interface AccountHealthFacetFilters {
  status?: AccountStatusFilter | 'all'
  concurrency?: AccountConcurrencyFilter | 'all'
}

const CONCURRENCY_HEALTH_FILTERS: AccountConcurrencyFilter[] = ['full', 'concurrency_anomaly']

function matchesConcurrencyFilter(
  concurrency: AccountConcurrency,
  filter: AccountConcurrencyFilter | 'all',
): boolean {
  if (filter === 'all') return true
  return filter === 'full' ? concurrency.full : concurrency.anomalyReasons.length > 0
}

export function matchesAccountHealth(
  row: AccountRow,
  runtime: AccountRuntimeEntry | undefined,
  filter: AccountHealthFilter | 'all',
  runtimeState: AccountRuntimeState = 'ready',
): boolean {
  if (filter === 'all') return true
  if (runtimeState !== 'ready') return false
  if (filter === 'full' || filter === 'concurrency_anomaly') {
    return matchesConcurrencyFilter(deriveConcurrency(row, runtime, runtimeState), filter)
  }
  return matchesAccountStatus(row, runtime, filter, runtimeState)
}

/**
 * 状态标签保留另一维的并发筛选，并发标签保留另一维的状态筛选；
 * 因而任意标签的数字都等于在当前叠加条件下点击它后的列表总数。
 */
export function countAccountHealth(
  rows: AccountRow[],
  runtimeByAccount: Map<string, AccountRuntimeEntry>,
  runtimeState: AccountRuntimeState = 'ready',
  filters: AccountHealthFacetFilters = {},
): AccountHealthCounts {
  if (runtimeState !== 'ready') {
    return { ok: null, abnormal: null, cooling: null, exhausted: null, full: null, concurrency_anomaly: null, disabled: null }
  }
  const counts: AccountHealthCounts = { ok: 0, abnormal: 0, cooling: 0, exhausted: 0, full: 0, concurrency_anomaly: 0, disabled: 0 }
  const statusFilter = filters.status ?? 'all'
  const concurrencyFilter = filters.concurrency ?? 'all'
  for (const row of rows) {
    const runtime = runtimeByAccount.get(row.account_id)
    const status = deriveAccountStatus(row, runtime)
    const concurrency = deriveConcurrency(row, runtime, runtimeState, status)
    const bucket = accountStatusBucket(status)
    const statusMatches = statusFilter === 'all' || statusFilter === bucket
    const concurrencyMatches = matchesConcurrencyFilter(concurrency, concurrencyFilter)
    if (concurrencyMatches) counts[bucket] = (counts[bucket] ?? 0) + 1
    if (statusMatches) {
      for (const filter of CONCURRENCY_HEALTH_FILTERS) {
        if (matchesConcurrencyFilter(concurrency, filter)) counts[filter] = (counts[filter] ?? 0) + 1
      }
    }
  }
  return counts
}

export interface AccountQuotaSummary {
  text: string
  warning: boolean
}

export function formatAccountQuotaSummary(
  row: AccountRow,
  runtime?: AccountRuntimeEntry,
): AccountQuotaSummary {
  const quota = runtime?.online ? runtime.status.quota : undefined
  const windows = quota?.windows ?? []
  const warning = windows.some((window) => window.percent_used >= 90)
  if (windows.length > 0) {
    if (row.provider === 'agy') {
      const groups = [
        { prefix: 'gemini', label: 'Gem' },
        { prefix: 'argon', label: 'Arg' },
        { prefix: 'claude', label: 'C/G' },
      ]
      const parts = groups.flatMap(({ prefix, label }) => {
        const matched = windows.filter((window) => window.label.toLowerCase().startsWith(prefix))
        if (matched.length === 0) return []
        const ordered = [...matched].sort((a, b) => {
          const aWeekly = /周|week|7d/i.test(a.label)
          const bWeekly = /周|week|7d/i.test(b.label)
          return Number(aWeekly) - Number(bWeekly)
        })
        return [`${label} ${ordered.map((window) => Math.round(window.percent_used)).join('/')}`]
      })
      if (parts.length > 0) return { text: parts.join(' · '), warning }
    }
    return {
      text: windows.map((window) => `${window.label} ${Math.round(window.percent_used)}%`).join(' · '),
      warning,
    }
  }
  if (!quota || (quota.plan_tier === 'FREE' && quota.limit === 0)) return { text: '', warning: false }
  return { text: `剩 ${formatCredits(quota.remaining)}/${formatCredits(quota.limit)}`, warning: false }
}

/**
 * 账号列表排序。
 *
 * 后端固定按 `group_name ASC, account_id ASC` 返回(见 gw-store `list_accounts`),
 * 那个顺序对「哪个号是刚上的」毫无帮助 —— 而 Kiro 的短命号(ksk_ API Key 寿命只有
 * 二三十分钟、且成批死亡)恰恰要按上号时间来管。故在前端补一层排序。
 *
 * 排序是**纯函数**且不改入参:调用方是 useMemo,原地 sort 会污染 react-query 缓存里的
 * 数组、让相同引用的后续 memo 读到被搅乱的顺序。
 */
export type AccountSortKey = 'created_desc' | 'created_asc' | 'name' | 'rpm_desc' | 'issues_first' | 'concurrency_desc'
export const ACCOUNT_SORT_KEYS: readonly AccountSortKey[] = [
  'created_desc', 'created_asc', 'name', 'rpm_desc', 'issues_first', 'concurrency_desc',
]

function problemSeverity(
  row: AccountRow,
  runtime: AccountRuntimeEntry | undefined,
  runtimeState: AccountRuntimeState,
): number {
  if (runtimeState !== 'ready') return 5
  const status = deriveAccountStatus(row, runtime)
  const concurrency = deriveConcurrency(row, runtime, runtimeState, status)
  if (concurrency.anomalyReasons.length > 0) return 0
  if (ABNORMAL_STATUSES.has(status.kind)) return 1
  if (concurrency.full) return 2
  if (COOLING_STATUSES.has(status.kind)) return 3
  if (concurrency.high) return 4
  if (status.kind === 'disabled' || status.kind === 'retired') return 6
  return 5
}

function concurrencyOccupancy(
  row: AccountRow,
  runtime: AccountRuntimeEntry | undefined,
  runtimeState: AccountRuntimeState,
): number {
  const concurrency = deriveConcurrency(row, runtime, runtimeState)
  return concurrency.max > 0 && concurrency.inFlight !== null ? concurrency.inFlight / concurrency.max : 0
}

function currentFailureCount(row: AccountRow, runtime?: AccountRuntimeEntry): number {
  return runtime?.status.failure_count ?? row.failure_count ?? 0
}

/**
 * `rpm_desc` 需要 RPM 索引；问题优先和并发排序需要运行态索引。
 */
export function sortAccounts(
  rows: AccountRow[],
  key: AccountSortKey,
  rpmById?: Map<string, number>,
  runtimeByAccount?: Map<string, AccountRuntimeEntry>,
  runtimeState: AccountRuntimeState = 'ready',
): AccountRow[] {
  const next = [...rows]
  switch (key) {
    case 'issues_first':
      return next.sort((a, b) => {
        const ar = runtimeByAccount?.get(a.account_id)
        const br = runtimeByAccount?.get(b.account_id)
        return problemSeverity(a, ar, runtimeState) - problemSeverity(b, br, runtimeState)
          || concurrencyOccupancy(b, br, runtimeState) - concurrencyOccupancy(a, ar, runtimeState)
          || currentFailureCount(b, br) - currentFailureCount(a, ar)
          || a.account_id.localeCompare(b.account_id)
      })
    case 'concurrency_desc':
      return next.sort((a, b) =>
        (deriveConcurrency(b, runtimeByAccount?.get(b.account_id), runtimeState).inFlight ?? -1)
          - (deriveConcurrency(a, runtimeByAccount?.get(a.account_id), runtimeState).inFlight ?? -1)
        || a.account_id.localeCompare(b.account_id),
      )
    case 'rpm_desc': {
      const rpm = (id: string) => rpmById?.get(id) ?? -1
      return next.sort(
        (a, b) => rpm(b.account_id) - rpm(a.account_id) || a.account_id.localeCompare(b.account_id),
      )
    }
    case 'created_desc':
      // 同一批导入的号 created_at 完全相同(秒级),再按 id 兜底保证顺序稳定,
      // 否则 15s 轮询刷新时同批号会互相跳位。
      return next.sort(
        (a, b) => b.created_at - a.created_at || a.account_id.localeCompare(b.account_id),
      )
    case 'created_asc':
      return next.sort(
        (a, b) => a.created_at - b.created_at || a.account_id.localeCompare(b.account_id),
      )
    case 'name':
      // 后端原序:先分组再账号名。
      return next.sort(
        (a, b) => a.group_name.localeCompare(b.group_name) || a.account_id.localeCompare(b.account_id),
      )
  }
}

/** provider 展示名统一走渠道注册表；后端新增但前端未登记的渠道仍原样展示。 */
export function providerTabLabel(provider: string): string {
  return providerDisplayName(provider)
}

/**
 * 账号页 provider 筛选项：**后端支持的 provider 常驻**，计数为 0 也照样列出。
 *
 * 原先只按库里现有账号 `GROUP BY provider`，于是新接的通道在上第一个号之前
 * 筛选条里根本不出现 —— 而"能不能上号"恰恰是要验证的第一件事（2026-08-09
 * cursor 上线即遇到：只看到 Kiro / ccmax，让人以为部署缺了东西）。
 *
 * `KNOWN_PROVIDERS` 按注册表顺序排列（含 Codex）；库里出现的未知 provider（后端新增
 * 但前端还没跟上）追加在后面并按名字排序，不会因为不在名单里就被吞掉。
 */
export const KNOWN_PROVIDERS = STANDALONE_PROVIDERS.map((provider) => provider.accountFilter)

export interface ProviderTab {
  provider: string
  count: number
}

export function buildProviderTabs(rows: AccountRow[] | undefined): ProviderTab[] {
  const counts = new Map<string, number>()
  for (const p of KNOWN_PROVIDERS) counts.set(p, 0)
  for (const row of rows ?? []) {
    counts.set(row.provider, (counts.get(row.provider) ?? 0) + 1)
  }
  const rank = (p: string) => {
    const i = (KNOWN_PROVIDERS as readonly string[]).indexOf(p)
    return i === -1 ? KNOWN_PROVIDERS.length : i
  }
  return [...counts.entries()]
    .sort((a, b) => rank(a[0]) - rank(b[0]) || a[0].localeCompare(b[0]))
    .map(([provider, count]) => ({ provider, count }))
}

/**
 * Cursor 建号表单的原始输入（均为未 trim 的字符串；access_token 必填，其余可空）。
 * 字段名与后端 CURSOR_ACCOUNT_SCHEMA 一一对应。
 */
export interface CursorExtraInput {
  access_token: string
  refresh_token?: string
  machine_id?: string
  mac_machine_id?: string
  config_version?: string
  timezone?: string
  proxy?: string
}

/**
 * Cursor 建号的 extra 组装：access_token 必填（调用方已校验非空）；
 * 可选字段 trim 后为空一律**省略**——空串会顶掉后端「留空 = 派生/默认」的语义
 * （machine_id/mac_machine_id 按 token 派生、config_version 每会话取新、
 *  timezone 按 Asia/Shanghai、proxy 走 worker 默认出口）。
 */
export function buildCursorExtra(input: CursorExtraInput): Record<string, unknown> {
  const extra: Record<string, unknown> = { access_token: input.access_token.trim() }
  for (const key of [
    'refresh_token',
    'machine_id',
    'mac_machine_id',
    'config_version',
    'timezone',
    'proxy',
  ] as const) {
    const value = input[key]?.trim()
    if (value) extra[key] = value
  }
  return extra
}

/**
 * Cursor 官方登录的一次轮询结果（喂给决策函数的输入）。
 * - pending：后端回 200，还没授权
 * - done：后端回 201，账号已落库
 * - error：axios 异常；status 为 HTTP 状态码，undefined = 传输层错误（无响应）
 */
export type CursorLoginPollOutcome =
  | { kind: 'pending' }
  | { kind: 'done' }
  | { kind: 'error'; status?: number }

/** 轮询决策：继续 / 成功收尾 / 终态失败 / 超时。 */
export type CursorLoginPollAction = 'continue' | 'success' | 'fail' | 'timeout'

/**
 * Cursor 登录轮询状态机（纯函数，便于单测）：
 * - done 永远算成功——凭据已落库，即使刚好越过截止线也不能按超时误报；
 * - 越过 expires_in_sec 窗口 → timeout（会话已被后端清扫，再问也是 400）；
 * - 502（后端到 Cursor 的瞬时网络错误）与传输层错误（无 status）→ 继续，会话还在；
 * - 其余 4xx/5xx → 终态失败（4xx 会话已清；未约定的其他状态码保守按终态处理）。
 */
export function decideCursorLoginPoll(
  outcome: CursorLoginPollOutcome,
  timedOut: boolean,
): CursorLoginPollAction {
  if (outcome.kind === 'done') return 'success'
  if (timedOut) return 'timeout'
  if (outcome.kind === 'pending') return 'continue'
  if (outcome.status === undefined || outcome.status === 502) return 'continue'
  return 'fail'
}

/**
 * 单号 RPM 的风险分档(只做显示,不限速 —— 2026-10-14 用户定)。
 *
 * 阈值来自 2026-10-13 夜间封号潮:13 个被封号**被封前**最忙一分钟的请求数中位 7、p90 10。
 * 注意同批没被封的号峰值反而更高(中位 9),所以这只是「需要留意」的参考线,不是封号判据。
 */
export const RPM_WARN = 7
export const RPM_HIGH = 10

export function rpmLevel(rpm: number): 'normal' | 'warn' | 'high' {
  if (rpm >= RPM_HIGH) return 'high'
  if (rpm >= RPM_WARN) return 'warn'
  return 'normal'
}
