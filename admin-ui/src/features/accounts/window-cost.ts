/**
 * 额度窗口按 API 标准价折算(参考 sub2api 的窗口统计):
 * 每个窗口从「重置时间 − 窗口长度」到现在,该号在本窗口所管模型上花了多少钱(后端按官方价算),
 * 两个口径:已耗 = 本窗口累计金额;估总 = 已耗 ÷ 已用% × 100(整个窗口约值多少美元)。
 *
 * 窗口长度与所管模型优先用 worker 声明的字段;旧版 worker-agy 没声明时按标签推断
 * (「Gemini 5h」「Gemini 周」「Argon 周」「Claude/GPT 周」)。dario 的「5h/7d」没有组前缀,
 * 推断不出管哪些模型 → 不折算。
 */
import type { WindowCostRequest } from '@/features/usage/types'

import type { QuotaWindow } from './types'

const FIVE_HOURS = 5 * 3600
const ONE_WEEK = 7 * 86_400
/** 已用低于这个百分比时不估总额(百分比只精确到 0.1,除以很小的数会把误差放大几十倍)。 */
export const FULL_VALUE_MIN_PERCENT = 1

export interface WindowScope {
  windowSecs: number
  include: string[]
  exclude: string[]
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
export function windowScope(w: QuotaWindow): WindowScope | null {
  const windowSecs = w.window_secs ?? secsFromLabel(w.label)
  const include = w.model_prefixes && w.model_prefixes.length > 0 ? w.model_prefixes : prefixesFromLabel(w.label)
  if (!windowSecs || windowSecs <= 0 || !include) return null
  return { windowSecs, include, exclude: w.exclude_prefixes ?? [] }
}

/** 结果 Map 的键:同一号的窗口标签唯一(worker 已修掉 Pro 号两个「Gemini 周」重名)。 */
export function windowCostKey(accountId: string, label: string): string {
  return `${accountId}\u0000${label}`
}

/**
 * 窗口起点:reset_at − 窗口长度;没有重置时间或重置时间已过(快照还没刷新)时退回 now − 窗口长度
 * (与 sub2api `codexWindowStatsStart` 同口径)。
 */
export function windowSince(w: QuotaWindow, windowSecs: number, nowSec: number): number {
  const reset = w.reset_at ?? null
  return reset !== null && reset > nowSec ? reset - windowSecs : nowSec - windowSecs
}

export interface WindowCostPlan {
  keys: string[]
  requests: WindowCostRequest[]
}

/**
 * 为一批号的额度窗口生成折算请求(keys 与 requests 同序)。
 * `since` 向下取整到分钟:没有 reset_at 的窗口每次轮询起点都会挪几秒,取整让查询键在一分钟内稳定。
 */
export function planWindowCosts(
  accounts: { accountId: string; windows: QuotaWindow[] }[],
  nowSec: number,
): WindowCostPlan {
  const keys: string[] = []
  const requests: WindowCostRequest[] = []
  for (const { accountId, windows } of accounts) {
    // 旧版 worker-agy 把 Pro 号的 Argon 周额度也标成「Gemini 周」:同号标签重名时分不清哪个是哪个,
    // 按标签推断会给两行算出同一笔(还把 argon 混进 Gemini),宁可不显示金额也不给错数。
    const labelCount = new Map<string, number>()
    for (const w of windows) labelCount.set(w.label, (labelCount.get(w.label) ?? 0) + 1)
    for (const w of windows) {
      if ((labelCount.get(w.label) ?? 0) > 1) continue
      const scope = windowScope(w)
      if (!scope) continue
      const since = Math.floor(windowSince(w, scope.windowSecs, nowSec) / 60) * 60
      keys.push(windowCostKey(accountId, w.label))
      requests.push({ account_id: accountId, since, include: scope.include, exclude: scope.exclude })
    }
  }
  return { keys, requests }
}

/** 估总 = 已耗 ÷ 已用% × 100;已用太少或没花钱 → null。 */
export function impliedFullValue(costUsd: number, percentUsed: number): number | null {
  if (percentUsed < FULL_VALUE_MIN_PERCENT || costUsd <= 0) return null
  return costUsd / (percentUsed / 100)
}
