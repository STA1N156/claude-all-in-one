import type { I18nKey } from '@/lib/i18n'
import type { ResetCards, ResetGrant } from './types'

export function isFableResetCard(grant: ResetGrant): boolean {
  return /\bfable\b/i.test(grant.label ?? '') || grant.clears.includes('seven_day_fable')
}

export function formatResetCardName(grant: ResetGrant, t: (key: I18nKey) => string): string {
  return t(isFableResetCard(grant) ? 'quota.fableReset' : 'quota.genericReset')
}

export function formatResetCardScope(grant: ResetGrant, t: (key: I18nKey) => string): string {
  const keys: Record<string, I18nKey> = {
    five_hour: 'quota.scopeFiveHour', seven_day: 'quota.scopeWeekly',
    seven_day_fable: 'quota.scopeFableWeekly', seven_day_opus: 'quota.scopeOpusWeekly',
    seven_day_sonnet: 'quota.scopeSonnetWeekly',
  }
  const scopes = grant.clears.map((scope) => {
    if (scope === 'seven_day' && isFableResetCard(grant)) return t('quota.scopeFableWeekly')
    return t(keys[scope] ?? 'quota.scopeOther')
  })
  return [...new Set(scopes)].join(' · ') || t('quota.scopeUpstream')
}

export function formatQuotaTime(unix: number | null | undefined, lang: string): string | null {
  if (unix == null || !Number.isFinite(unix)) return null
  const date = new Date(unix * 1000)
  if (Number.isNaN(date.getTime())) return null
  return date.toLocaleString(lang === 'zh' ? 'zh-CN' : 'en-US', {
    year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit',
    hour12: false,
  })
}

export function summarizeResetCards(cards: ResetCards | null | undefined, now: number) {
  if (!cards || (!cards.eligible && cards.ineligible_reason === 'surface')) {
    return { state: 'unknown' as const, remaining: 0, grants: [] }
  }
  if (!cards.eligible && cards.ineligible_reason === 'no_grant') {
    return { state: 'none' as const, remaining: 0, grants: [] }
  }
  if (!cards.eligible) return { state: 'ineligible' as const, remaining: 0, grants: [] }
  // 暂未达到使用条件、尚未开始或暂停，不等于卡已用完。过期/已花掉的卡不计入持有量。
  const grants = cards.grants.filter((g) => g.resets_left > 0
    && (g.expires_at === null || g.expires_at > now))
    .sort((a, b) => (a.expires_at ?? Infinity) - (b.expires_at ?? Infinity))
  const remaining = grants.reduce((sum, g) => sum + g.resets_left, 0)
  return { state: remaining > 0 ? 'available' as const : 'none' as const, remaining, grants }
}

export function redeemableResetCards(cards: ResetCards | null | undefined, now: number) {
  if (!cards?.eligible) return []
  return cards.grants.filter((g) => g.id !== ''
    && g.resets_left > 0 && g.usable_now && !g.paused
    && (g.starts_at === null || g.starts_at <= now)
    && (g.expires_at === null || g.expires_at > now))
}

export interface ResetCardAttempt { grant_id: string; request_id: string }
const attemptKey = (id: string) => `caioResetCard:${id}`
export function pendingResetCardAttempt(id: string): ResetCardAttempt | null {
  try { return JSON.parse(sessionStorage.getItem(attemptKey(id)) ?? 'null') }
  catch { return null }
}

export function beginResetCardAttempt(id: string, grantId: string): ResetCardAttempt {
  const existing = pendingResetCardAttempt(id)
  if (existing) return existing
  const attempt = { grant_id: grantId, request_id: crypto.randomUUID() }
  // 在发包之前保存幂等键；结果未知时，关弹窗/刷新页面后仍确认同一次兑换。
  sessionStorage.setItem(attemptKey(id), JSON.stringify(attempt))
  return attempt
}

export function finishResetCardAttempt(id: string): void {
  sessionStorage.removeItem(attemptKey(id))
}
