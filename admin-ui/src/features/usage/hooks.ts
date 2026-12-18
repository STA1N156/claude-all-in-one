import { keepPreviousData, useQuery } from '@tanstack/react-query'

import {
  MAX_WINDOW_LOOKBACK_SECS,
  refreshWindowCostRequests,
  type WindowCostPlan,
} from '@/features/accounts/window-cost'
import { queryKeys } from '@/lib/query-keys'

import {
  fetchAccountCreditTotals,
  fetchUsageByAccount,
  fetchUsageByKey,
  fetchUsageByModel,
  fetchUsageSummary,
  fetchWindowCosts,
} from './api'
import type { UsageFilter, WindowCost, WindowCostRequest } from './types'

export function useUsageSummary(filter: UsageFilter) {
  return useQuery({
    queryKey: queryKeys.usage.summary(filter),
    queryFn: () => fetchUsageSummary(filter),
    placeholderData: keepPreviousData,
  })
}

export function useUsageByModel(filter: UsageFilter) {
  return useQuery({
    queryKey: queryKeys.usage.byModel(filter),
    queryFn: () => fetchUsageByModel(filter),
    placeholderData: keepPreviousData,
  })
}

/**
 * by-key always lists every key, so the `key` part of the filter is stripped —
 * both from the request and from the query key (changing the key filter must
 * not refetch the key list).
 */
export function useUsageByKey(filter: UsageFilter) {
  const timeFilter: UsageFilter = {
    mode: filter.mode,
    days: filter.days,
    from: filter.from,
    to: filter.to,
  }
  return useQuery({
    queryKey: queryKeys.usage.byKey(timeFilter),
    queryFn: () => fetchUsageByKey(timeFilter),
    placeholderData: keepPreviousData,
  })
}

/** Per-account usage (same filter as summary / by-model, key filter included). */
export function useUsageByAccount(filter: UsageFilter) {
  return useQuery({
    queryKey: queryKeys.usage.byAccount(filter),
    queryFn: () => fetchUsageByAccount(filter),
    placeholderData: keepPreviousData,
  })
}

/**
 * Lifetime logged credits for the given accounts (accounts page reconciliation).
 * Deliberately NOT tied to the 15s runtime poll: a minute-old total is fine for
 * spotting a mismatch, and each call is a real DB aggregate.
 */
export function useAccountCreditTotals(ids: string[]) {
  return useQuery({
    queryKey: queryKeys.usage.accountCredits(ids),
    queryFn: () => fetchAccountCreditTotals(ids),
    enabled: ids.length > 0,
    staleTime: 60_000,
    refetchInterval: 60_000,
    placeholderData: keepPreviousData,
  })
}

/**
 * Quota-window spend at official API price for the given windows (accounts page).
 * Like credit totals: 60s cadence, not tied to the 15s runtime poll. The request
 * Claude and legacy wire AGY keys include the quota snapshot and its cutoff. Placeholder results
 * keep their old keys, so a newer snapshot cannot read an older snapshot's cost.
 *
 * Every fetch recomputes a fresh `nowSec` (via `buildPlan` or `refreshWindowCostRequests`)
 * so pages left open >24h never send a stale 30d `since` past the backend's 31-day cap.
 */
export function useWindowCosts(
  keys: string[],
  items: WindowCostRequest[],
  buildPlan?: (nowSec: number) => WindowCostPlan,
) {
  return useQuery({
    queryKey: queryKeys.usage.windowCost(keys, items),
    queryFn: async (): Promise<Map<string, WindowCost>> => {
      const nowSec = Math.floor(Date.now() / 1000)
      const fresh = buildPlan
        ? buildPlan(nowSec)
        : { keys, requests: refreshWindowCostRequests(items, nowSec) }
      // 后端硬上限 31 天；留 60s 缓冲剔除超龄旧快照，避免单条 400 拖垮整批查询。
      const minSince = nowSec - MAX_WINDOW_LOOKBACK_SECS + 60
      const validKeys: string[] = []
      const validRequests: WindowCostRequest[] = []
      fresh.requests.forEach((req, i) => {
        if (req.since >= minSince) {
          validKeys.push(fresh.keys[i])
          validRequests.push(req)
        }
      })
      if (validRequests.length === 0) return new Map<string, WindowCost>()
      const costs = await fetchWindowCosts(validRequests)
      const out = new Map<string, WindowCost>()
      validKeys.forEach((k, i) => {
        const c = costs[i]
        if (c) out.set(k, c)
      })
      return out
    },
    enabled: items.length > 0,
    staleTime: 60_000,
    refetchInterval: 60_000,
    placeholderData: keepPreviousData,
  })
}
