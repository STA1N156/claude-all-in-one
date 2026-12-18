/** Quick time-range presets for usage queries: last N days or all time. */
export type TimeRange = 7 | 30 | 'all'

/**
 * Usage query filter, mirroring the backend contract (priority: from/to > all > days).
 * - mode 'preset' : last `days` days
 * - mode 'all'    : full history
 * - mode 'range'  : custom [from, to) range in unix SECONDS (`to` exclusive)
 *
 * `key` narrows summary / by-model to one client key id:
 * - undefined => all keys (param omitted)
 * - ''        => the unattributed bucket
 */
export interface UsageFilter {
  mode: 'preset' | 'range' | 'all'
  days?: number
  from?: number
  to?: number
  key?: string
}

/** Convert a quick preset to a UsageFilter (no key filter). */
export function rangeToFilter(range: TimeRange): UsageFilter {
  return range === 'all' ? { mode: 'all' } : { mode: 'preset', days: range }
}

export type CostBasis = 'billed' | 'real'

export interface UsageSummary {
  requests: number
  success_requests: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  real_cache_read_tokens: number
  metering_credit: number
  cost_billed_usd: number
  cost_real_usd: number
  unpriced_requests: number
  billed_input_tokens: number
  real_input_tokens: number
  anthropic_requests: number
}

export interface ModelUsage {
  model: string
  requests: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  real_cache_read_tokens: number
  metering_credit: number
  cost_billed_usd: number
  cost_real_usd: number
  priced: boolean
  billed_input_tokens: number
  real_input_tokens: number
  anthropic_requests: number
}

export interface KeyUsage {
  /** May be an empty string => unattributed traffic. */
  client_key_id: string
  requests: number
  success_requests: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  real_cache_read_tokens: number
  metering_credit: number
}

/** One upstream account's usage (Kiro credits are the point of this view). */
export interface AccountUsage {
  account_id: string
  requests: number
  success_requests: number
  input_tokens: number
  output_tokens: number
  /** Billed cache reads (caio's cache simulator); Kiro no longer reports real hits. */
  cache_read_tokens: number
  /** Kiro meteringEvent credits, summed (negatives counted as 0). */
  metering_credit: number
  /** Unix seconds of the last usage row inside the window. */
  last_used_at: number
  /** Account metadata — all null when the account has been deleted. */
  provider: string | null
  group_name: string | null
  disabled: boolean | null
  subscription_title: string | null
}

/** POST /usage/window-cost 的一项:某号某额度窗口从 since 到现在的用量。 */
export interface WindowCostRequest {
  account_id: string
  /** Claude 额度标签；服务端按已确认的重置卡范围排除重置前用量。 */
  window_label?: string
  /** 可选通道过滤（如 `'google-plan'` 仅汇总 3P 通道近 30 天用量）。 */
  lane?: string
  /** 窗口起点(unix 秒,含)。 */
  since: number
  /** 窗口终点(unix 秒,不含)；Claude 与旧 wire AGY 对齐额度快照的 observed_at。 */
  until?: number
  /** 模型前缀白名单;空 = 该号所有模型。 */
  include: string[]
  /** 在 include 之后再剔除的前缀。 */
  exclude: string[]
  /** 是否返回窗口内按模型拆分的折算明细（如 3P 30d 分 Hydrogen/Neon 与 Carbon 展示）。 */
  include_models?: boolean
}

/** 窗口内单个模型的折算明细。 */
export interface WindowModelCost {
  model: string
  requests: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  real_cache_read_tokens: number
  cost_real_usd: number
  cost_billed_usd: number
  unpriced_requests: number
}

/** 一个额度窗口按 API 标准价折算的结果(与请求同序)。 */
export interface WindowCost {
  requests: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  real_cache_read_tokens: number
  /** 真实口径:缓存命中按上游自报算(主显示)。 */
  cost_real_usd: number
  /** 计费口径:缓存命中按对客户计费的数算(含缓存模拟)。 */
  cost_billed_usd: number
  /** 落在无价目模型上的请求数(>0 = 金额偏低)。 */
  unpriced_requests: number
  reset_adjusted?: boolean
  reset_estimated?: boolean
  /** 请求 `include_models: true` 时返回窗口内各模型折算明细。 */
  models?: WindowModelCost[]
}
