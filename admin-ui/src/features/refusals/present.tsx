import { Badge } from '@/components/ui/badge'
import type { I18nKey } from '@/lib/i18n'

import type { RefusalItem, RefusalVerdict } from './types'

type T = (key: I18nKey, params?: Record<string, string | number>) => string

export const VERDICT_KEYS: Record<Exclude<RefusalVerdict, ''>, I18nKey> = {
  violation: 'refusals.verdict.violation',
  template: 'refusals.verdict.template',
  false_positive: 'refusals.verdict.false_positive',
  pending: 'refusals.verdict.pending',
}

const VERDICT_VARIANT = {
  violation: 'destructive',
  template: 'warning',
  false_positive: 'success',
  pending: 'muted',
} as const

export function verdictBadge(v: RefusalVerdict, t: T) {
  if (!v) return <Badge variant="outline">{t('refusals.verdict.none')}</Badge>
  return <Badge variant={VERDICT_VARIANT[v]}>{t(VERDICT_KEYS[v])}</Badge>
}

/** 来源显示:key 标签(没有标签用 hash 前缀)+ 终端用户。 */
export function sourceLabel(item: Pick<RefusalItem, 'key' | 'key_hash' | 'end_user'>, t: T): string {
  const base = item.key ? item.key.label || `key ${item.key_hash}` : `${t('refusals.unknownKey')} ${item.key_hash}`
  return item.end_user ? `${base} · ${item.end_user}` : base
}

/** 长度超过这个值的 base64 串在展示时替换为占位(原文仍可「下载 JSON」)。 */
const INLINE_MEDIA_MIN = 1024

/**
 * 展示前去掉内嵌的大段 base64(图片/文档 source.data),避免原始视图被几 MB 的字符串撑爆。
 * 不改原对象,返回新对象。
 */
export function stripInlineMedia(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(stripInlineMedia)
  if (v === null || typeof v !== 'object') return v
  const obj = v as Record<string, unknown>
  const out: Record<string, unknown> = {}
  for (const [k, val] of Object.entries(obj)) {
    if (k === 'data' && obj.type === 'base64' && typeof val === 'string' && val.length > INLINE_MEDIA_MIN) {
      out[k] = `<base64 ${Math.round((val.length * 3) / 4 / 1024)} KB>`
    } else {
      out[k] = stripInlineMedia(val)
    }
  }
  return out
}
