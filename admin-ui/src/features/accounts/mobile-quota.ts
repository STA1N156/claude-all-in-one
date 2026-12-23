import { meterWidth, normalizeMeterValue } from '@/components/ui/meter'

import type { AccountQuota, AccountRow, AccountRuntimeEntry, QuotaWindow } from './types'
import { deriveKiloFallbackAuthWindowFromRow } from './kilo-link'
import { providerTabLabel, quotaKindForProvider } from './lib'

export type MobileWindowSlot = 'fiveHour' | 'weekly'

export interface MobileQuotaPool {
  name: string
  fiveHour?: QuotaWindow
  weekly?: QuotaWindow
}

const trailingWindow = /(?:\s*[-–—:：]?\s*)(5\s*h(?:ours?)?|周|每周|7\s*d(?:ays?)?|30\s*d(?:ays?)?|week(?:ly)?)\s*$/i
const leadingWindow = /^(5\s*h(?:ours?)?|周|每周|7\s*d(?:ays?)?|30\s*d(?:ays?)?|week(?:ly)?)(?:\s*[-–—:：_]\s*|\s+)(.+)$/i

export function isAuthLifetimeWindow(provider: string, window: Pick<QuotaWindow, 'label'>): boolean {
  return (
    provider === 'google-plan' ||
    provider === 'kilo' ||
    window.label.includes('授权寿命') ||
    window.label === '30d_auth'
  )
}

export function splitWindowLabel(label: string): { poolName: string; slot: MobileWindowSlot } | null {
  const trimmed = label.trim()
  if (trimmed.toLowerCase() === '30d_auth') {
    return { poolName: '30d Auth', slot: 'weekly' }
  }
  const trailing = trimmed.match(trailingWindow)
  if (trailing && trailing.index !== undefined) {
    return {
      poolName: trimmed.slice(0, trailing.index).trim(),
      slot: /^5/i.test(trailing[1]) ? 'fiveHour' : 'weekly',
    }
  }
  const leading = trimmed.match(leadingWindow)
  if (leading) {
    return {
      poolName: leading[2].trim(),
      slot: /^5/i.test(leading[1]) ? 'fiveHour' : 'weekly',
    }
  }
  return null
}

export function groupMobileQuotaPools(windows: QuotaWindow[], fallbackPoolName: string): MobileQuotaPool[] {
  const pools = new Map<string, MobileQuotaPool>()
  for (const window of windows) {
    const parsed = splitWindowLabel(window.label)
    if (!parsed) continue
    const name = parsed.poolName || fallbackPoolName
    const pool = pools.get(name) ?? { name }
    const current = pool[parsed.slot]
    const percent = normalizeMobileQuotaPercent(window.percent_used) ?? Number.NEGATIVE_INFINITY
    const currentPercent = current ? normalizeMobileQuotaPercent(current.percent_used) ?? Number.NEGATIVE_INFINITY : Number.NEGATIVE_INFINITY
    if (!current || percent > currentPercent) pool[parsed.slot] = window
    pools.set(name, pool)
  }
  return [...pools.values()]
}

export function collectMobilePoolNames(
  rows: AccountRow[],
  runtimeByAccount: Map<string, AccountRuntimeEntry>,
): string[] {
  if (rows.length === 0) return []
  const poolsByRow = rows.map((row) => {
    const runtime = runtimeByAccount.get(row.account_id)
    const onlineWindows = runtime?.online ? runtime.status.quota?.windows ?? [] : []
    const fallbackKilo =
      row.provider === 'kilo' && onlineWindows.length === 0
        ? deriveKiloFallbackAuthWindowFromRow(row)
        : null
    const windows =
      onlineWindows.length > 0
        ? onlineWindows
        : fallbackKilo !== null
          ? [fallbackKilo]
          : []
    return groupMobileQuotaPools(windows, providerTabLabel(row.provider))
  })
  const mostComplete = poolsByRow.reduce((best, pools, index) => pools.length > poolsByRow[best].length ? index : best, 0)
  const names: string[] = []
  const seen = new Set<string>()
  for (const pools of [poolsByRow[mostComplete], ...poolsByRow]) {
    for (const pool of pools ?? []) {
      if (!seen.has(pool.name)) {
        seen.add(pool.name)
        names.push(pool.name)
      }
    }
  }
  return names
}

export function shouldShowMobilePoolHeader(providerFilter: string, rows: AccountRow[]): boolean {
  if (providerFilter === 'all' || rows.length === 0 || quotaKindForProvider(providerFilter) !== 'windows') return false
  return rows.every((row) => row.provider === providerFilter)
}

export function normalizeMobileQuotaPercent(percentUsed: number): number | null {
  return normalizeMeterValue(percentUsed)
}

export function formatMobileQuotaPercent(percentUsed: number): string {
  const normalized = normalizeMobileQuotaPercent(percentUsed)
  return normalized === null ? '—' : `${Math.round(normalized)}%`
}

export function mobileQuotaBarWidth(percentUsed: number): number {
  return meterWidth(percentUsed)
}

export function mobilePoolGridStyle(poolCount: number): { gridTemplateColumns: string } {
  return { gridTemplateColumns: `repeat(${poolCount}, minmax(0, 1fr))` }
}

export function mobileCreditDisplay(provider: string, quota: AccountQuota): {
  usedPercent: number
  remaining: string
  limit: string
} {
  const format = (value: number) => {
    const formatted = Number.isFinite(value) && Math.abs(value - Math.round(value)) < 1e-9
      ? Math.round(value).toLocaleString()
      : value.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 })
    return provider === 'cursor' ? `$${formatted}` : formatted
  }
  return {
    usedPercent: quota.percent_used,
    remaining: format(quota.remaining),
    limit: format(quota.limit),
  }
}
