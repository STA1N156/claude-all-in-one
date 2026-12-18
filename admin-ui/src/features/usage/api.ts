import { api } from '@/lib/api'

import type {
  AccountUsage,
  KeyUsage,
  ModelUsage,
  UsageFilter,
  UsageSummary,
  WindowCost,
  WindowCostRequest,
} from './types'

/** Time part of the query string. Backend priority: from/to > all > days. */
function timeParams(filter: UsageFilter): Record<string, string | number> {
  if (filter.mode === 'range' && filter.from !== undefined && filter.to !== undefined) {
    return { from: filter.from, to: filter.to }
  }
  if (filter.mode === 'all') {
    return { all: 'true' }
  }
  return { days: filter.days ?? 30 }
}

/**
 * Full params including the optional key filter.
 * Note: `key: ''` (unattributed bucket) is intentionally sent as-is — axios only
 * drops null/undefined params, so the empty string reaches the backend as `key=`.
 */
function filterParams(filter: UsageFilter): Record<string, string | number> {
  const params = timeParams(filter)
  if (filter.key !== undefined) {
    params.key = filter.key
  }
  return params
}

export async function fetchUsageSummary(filter: UsageFilter): Promise<UsageSummary> {
  const response = await api.get<UsageSummary>('/usage/summary', {
    params: filterParams(filter),
  })
  return response.data
}

export async function fetchUsageByModel(filter: UsageFilter): Promise<ModelUsage[]> {
  const response = await api.get<ModelUsage[]>('/usage/by-model', {
    params: filterParams(filter),
  })
  return response.data
}

/** by-key lists ALL keys, so only the time part of the filter applies (no `key` param). */
export async function fetchUsageByKey(filter: UsageFilter): Promise<KeyUsage[]> {
  const response = await api.get<KeyUsage[]>('/usage/by-key', {
    params: timeParams(filter),
  })
  return response.data
}

/** Per-account usage; honours the key filter (which accounts a customer's traffic landed on). */
export async function fetchUsageByAccount(filter: UsageFilter): Promise<AccountUsage[]> {
  const response = await api.get<AccountUsage[]>('/usage/by-account', {
    params: filterParams(filter),
  })
  return response.data
}

/** 后端 `GET /usage/by-account?ids=...` 的单次上限（与 `usage.rs::MAX_ACCOUNT_IDS` 对齐）。 */
export const ACCOUNT_IDS_CHUNK_SIZE = 200

/** 后端 `POST /usage/window-cost` 的单批上限为 600；按 500 分片留出余量，防止大分页触发 400。 */
export const WINDOW_COST_CHUNK_SIZE = 500

/**
 * Lifetime logged credits for just these accounts (accounts page reconciliation).
 * The backend restricts the scan to `ids` (indexed), so this stays cheap per page.
 * Chunks at `ACCOUNT_IDS_CHUNK_SIZE` so large pages never trip the backend cap.
 */
export async function fetchAccountCreditTotals(ids: string[]): Promise<AccountUsage[]> {
  if (ids.length === 0) return []
  if (ids.length <= ACCOUNT_IDS_CHUNK_SIZE) {
    const response = await api.get<AccountUsage[]>('/usage/by-account', {
      params: { all: 'true', ids: ids.join(',') },
    })
    return response.data
  }
  const out: AccountUsage[] = []
  for (let i = 0; i < ids.length; i += ACCOUNT_IDS_CHUNK_SIZE) {
    const chunk = ids.slice(i, i + ACCOUNT_IDS_CHUNK_SIZE)
    const response = await api.get<AccountUsage[]>('/usage/by-account', {
      params: { all: 'true', ids: chunk.join(',') },
    })
    out.push(...response.data)
  }
  return out
}

/**
 * Quota windows priced at official API list price (accounts page, agy/3p rows).
 * Chunks requests at `WINDOW_COST_CHUNK_SIZE` (500 <= backend MAX_WINDOW_ITEMS=600)
 * and concatenates results in exact `items` order.
 */
export async function fetchWindowCosts(items: WindowCostRequest[]): Promise<WindowCost[]> {
  if (items.length === 0) return []
  if (items.length <= WINDOW_COST_CHUNK_SIZE) {
    const response = await api.post<WindowCost[]>('/usage/window-cost', items)
    return response.data
  }
  const out: WindowCost[] = []
  for (let i = 0; i < items.length; i += WINDOW_COST_CHUNK_SIZE) {
    const chunk = items.slice(i, i + WINDOW_COST_CHUNK_SIZE)
    const response = await api.post<WindowCost[]>('/usage/window-cost', chunk)
    out.push(...response.data)
  }
  return out
}
