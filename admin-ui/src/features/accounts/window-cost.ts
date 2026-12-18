/**
 * 额度窗口按 API 标准价折算(参考 sub2api 的窗口统计):
 * Claude 优先截止到额度快照的 observed_at，其他 provider（含 AGY）按滚动窗口折算到当前。
 * 两个口径:已耗 = 本窗口累计金额;估总 = 已耗 ÷ 已用% × 100(整个窗口约值多少美元)。
 *
 * 窗口长度与所管模型优先用 worker 声明的字段;旧版 worker-agy 没声明时按标签推断
 * (「Gemini 5h」「Gemini 周」「Argon 周」「Claude/GPT 周」)。
 * Claude 的「5h/7d」覆盖全 Claude，模型周窗口只覆盖对应模型族。
 */
import type { WindowCost, WindowCostRequest } from '@/features/usage/types'

import type { QuotaWindow } from './types'

const FIVE_HOURS = 5 * 3600
const ONE_WEEK = 7 * 86_400
/** Google AI Ultra 3P 为 30 天月额度池，按近 30 天滚动窗口折算等效 API 价值。 */
export const GOOGLE_PLAN_MONTHLY_WINDOW_SECS = 30 * 86_400
/** 与后端 `usage.rs::MAX_WINDOW_LOOKBACK_SECS`（31 天）对齐的最大回溯窗口。 */
export const MAX_WINDOW_LOOKBACK_SECS = 31 * 86_400
/** 折算路径的最低比例；Claude 粗估不使用此门槛。 */
export const FULL_VALUE_MIN_PERCENT = 1

export interface WindowScope {
  windowSecs: number
  include: string[]
  exclude: string[]
}

const CLAUDE_WINDOW_SCOPES: Record<string, WindowScope> = {
  '5h': { windowSecs: FIVE_HOURS, include: ['claude-'], exclude: [] },
  '7d': { windowSecs: ONE_WEEK, include: ['claude-'], exclude: [] },
  '7d Opus': { windowSecs: ONE_WEEK, include: ['claude-opus-'], exclude: [] },
  '7d Sonnet': { windowSecs: ONE_WEEK, include: ['claude-sonnet-'], exclude: [] },
  '7d Fable': { windowSecs: ONE_WEEK, include: ['claude-fable-'], exclude: [] },
}

/** 标签后缀 → 窗口长度。 */
function secsFromLabel(label: string): number | null {
  if (/(^|\s)5h$/.test(label)) return FIVE_HOURS
  if (/(^|\s)(周|7d)$/.test(label)) return ONE_WEEK
  return null
}

/** 标签前缀 → 所管模型(只认 agy 的组名;不认识 = 不折算)。 */
function prefixesFromLabel(label: string): string[] | null {
  if (label.startsWith('Argon')) return ['gemini-4-argon']
  if (label.startsWith('Gemini')) return ['gemini-']
  if (label.startsWith('Claude/GPT')) return ['claude-', 'gpt-']
  return null
}

/** 窗口的折算范围;推断不出(无长度或不知道管哪些模型)→ null。 */
export function windowScope(w: QuotaWindow, provider?: string): WindowScope | null {
  const claude = provider === 'claude-dario' ? CLAUDE_WINDOW_SCOPES[w.label] : undefined
  const windowSecs = w.window_secs ?? claude?.windowSecs ?? secsFromLabel(w.label)
  const include = w.model_prefixes && w.model_prefixes.length > 0
    ? w.model_prefixes : claude?.include ?? prefixesFromLabel(w.label)
  if (!windowSecs || windowSecs <= 0 || !include) return null
  return { windowSecs, include, exclude: w.exclude_prefixes ?? [] }
}

/** 3P（google-plan）通道近 30 天等效 API 额度折算结果的键，与 AGY 自身窗口键隔离。 */
export function googlePlanMonthlyCostKey(accountId: string): string {
  return `${accountId}\u0000google-plan\u000030d`
}

export interface GooglePlanMonthlyBreakdown {
  hydrogenNeonUsd: number
  hydrogenUsd: number
  neonUsd: number
  carbonUsd: number
  otherUsd: number
  hasModels: boolean
}

/**
 * 将 3P 30 天窗口内的按模型折算明细归类为 Hydrogen/Neon（1x 常规）与 Carbon，
 * 以便对照月额度池总消耗（全部按官方 API 1x 标准价汇总，不叠加假设倍率）。
 */
export function summarizeGooglePlanMonthlyModels(cost: WindowCost): GooglePlanMonthlyBreakdown {
  const models = cost.models ?? []
  let hydrogenUsd = 0
  let neonUsd = 0
  let carbonUsd = 0
  let otherUsd = 0
  for (const row of models) {
    const m = row.model.toLowerCase().replace(/^models\//, '')
    if (m.includes('gemini-4-hydrogen')) {
      hydrogenUsd += row.cost_real_usd
    } else if (m.includes('gemini-4-neon')) {
      neonUsd += row.cost_real_usd
    } else if (m.includes('gemini-4-carbon')) {
      carbonUsd += row.cost_real_usd
    } else {
      otherUsd += row.cost_real_usd
    }
  }
  return {
    hydrogenNeonUsd: hydrogenUsd + neonUsd,
    hydrogenUsd,
    neonUsd,
    carbonUsd,
    otherUsd,
    hasModels: models.length > 0,
  }
}

/** 额度折算结果可绑定整个快照，不能把旧金额配到新的百分比或窗口。 */
export function windowCostKey(accountId: string, label: string, snapshot?: QuotaWindow): string {
  const base = `${accountId}\u0000${label}`
  return snapshot
    ? `${base}\u0000${JSON.stringify([
      snapshot.observed_at, snapshot.reset_at, snapshot.percent_used,
      snapshot.window_secs, snapshot.model_prefixes, snapshot.exclude_prefixes,
    ])}`
    : base
}

/**
 * 窗口起点:reset_at − 窗口长度;没有重置时间或重置时间已过(快照还没刷新)时退回 now − 窗口长度
 * (与 sub2api `codexWindowStatsStart` 同口径)。
 */
export function windowSince(w: QuotaWindow, windowSecs: number, nowSec: number): number {
  const reset = w.reset_at ?? null
  return reset !== null && reset > nowSec ? reset - windowSecs : nowSec - windowSecs
}

export interface WindowCostAccountInput {
  accountId: string
  provider?: string
  googlePlanBound?: boolean
  windows: QuotaWindow[]
}

export interface WindowCostPlan {
  keys: string[]
  requests: WindowCostRequest[]
}

/**
 * 发送 `/usage/window-cost` 前刷新滚动窗口的 `since`（如 3P 30 天滚动月额度池），
 * 防止页面滞留超过 24 小时后 60s 轮询仍提交旧 `since` 越过后端 31 天上限（400）。
 */
export function refreshWindowCostRequests(
  items: WindowCostRequest[],
  nowSec: number,
): WindowCostRequest[] {
  const gpSince = Math.floor((nowSec - GOOGLE_PLAN_MONTHLY_WINDOW_SECS) / 60) * 60
  return items.map((item) => {
    if (item.lane === 'google-plan' && item.until === undefined) {
      return { ...item, since: gpSince }
    }
    return item
  })
}

/**
 * 为一批号的额度窗口生成折算请求(keys 与 requests 同序)。
 * Claude 使用精确起点和快照截止点，其他 provider（含 AGY）保留起点向下取整到分钟的行为。
 */
export function planWindowCosts(
  accounts: WindowCostAccountInput[],
  nowSec: number,
): WindowCostPlan {
  const keys: string[] = []
  const requests: WindowCostRequest[] = []
  for (const { accountId, provider, googlePlanBound, windows } of accounts) {
    // Google AI Ultra 3P（独立 google-plan 或 AGY 宿主绑定的嵌入式 3P）：按近 30 天滚动月额度池折算等效 API 价值。
    if (provider === 'google-plan' || (provider === 'agy' && googlePlanBound === true)) {
      const since = Math.floor((nowSec - GOOGLE_PLAN_MONTHLY_WINDOW_SECS) / 60) * 60
      keys.push(googlePlanMonthlyCostKey(accountId))
      requests.push({
        account_id: accountId,
        lane: 'google-plan',
        since,
        include: [],
        exclude: [],
        include_models: true,
      })
    }
    // 旧版 worker-agy 把 Pro 号的 Argon 周额度也标成「Gemini 周」:同号标签重名时分不清哪个是哪个,
    // 按标签推断会给两行算出同一笔(还把 argon 混进 Gemini),宁可不显示金额也不给错数。
    const labelCount = new Map<string, number>()
    for (const w of windows) labelCount.set(w.label, (labelCount.get(w.label) ?? 0) + 1)
    for (const w of windows) {
      if ((labelCount.get(w.label) ?? 0) > 1) continue
      const scope = windowScope(w, provider)
      if (!scope) continue
      if (provider === 'claude-dario') {
        const until = Math.min(w.observed_at ?? nowSec, nowSec)
        const since = windowSince(w, scope.windowSecs, until)
        keys.push(windowCostKey(accountId, w.label, w))
        requests.push({ account_id: accountId, window_label: w.label,
          since, until, include: scope.include, exclude: scope.exclude })
        continue
      }
      const since = Math.floor(windowSince(w, scope.windowSecs, nowSec) / 60) * 60
      keys.push(windowCostKey(accountId, w.label))
      requests.push({ account_id: accountId, since, include: scope.include, exclude: scope.exclude })
    }
  }
  return { keys, requests }
}

/** 少量用量也先给粗估；无金额或已用为零时不估。 */
export function roughFullValue(costUsd: number, percentUsed: number): number | null {
  if (percentUsed <= 0 || costUsd <= 0) return null
  return costUsd / percentUsed * 100
}

/** 估总 = 已耗 ÷ 已用% × 100;已用太少或没花钱 → null。 */
export function impliedFullValue(costUsd: number, percentUsed: number): number | null {
  if (percentUsed < FULL_VALUE_MIN_PERCENT || costUsd <= 0) return null
  return costUsd / (percentUsed / 100)
}
