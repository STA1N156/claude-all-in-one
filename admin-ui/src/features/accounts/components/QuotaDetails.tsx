import { useState, type ReactNode } from 'react'
import { ChevronRight } from 'lucide-react'
import { useI18n } from '@/lib/i18n'
import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import { formatQuotaTime, formatResetCardName, redeemableResetCards, summarizeResetCards } from '../quota'
import type { QuotaWindow, ResetCards } from '../types'

export function QuotaProgress({ percent, label }: { percent: number; label: string }) {
  const { t } = useI18n()
  const value = Math.max(0, Math.min(100, percent))
  return <span role="progressbar" aria-label={label} aria-valuemin={0} aria-valuemax={100}
    aria-valuenow={value} aria-valuetext={t('quota.usedPercent', { n: Math.round(percent) })}
    className="ml-auto mt-1 block h-1.5 w-32 overflow-hidden rounded-full bg-muted/80">
    <span className={cn('block h-full rounded-full transition-[width] duration-300',
      percent >= 90 ? 'bg-rose-500' : percent >= 75 ? 'bg-amber-500' : 'bg-emerald-500')}
      style={{ width: `${value}%` }} />
  </span>
}

export function QuotaWindows({ windows, windowLabel, timeMode = 'reset', renderDetails }: {
  windows: QuotaWindow[] | undefined
  windowLabel?: (window: QuotaWindow) => string
  timeMode?: 'reset' | 'expire' | ((window: QuotaWindow) => 'reset' | 'expire')
  renderDetails?: (window: QuotaWindow) => ReactNode
}) {
  const { t, lang } = useI18n()
  if (!windows?.length) return <span className="text-muted-foreground">—</span>
  return <div className="space-y-1 tabular-nums">
    {windows.map((w, i) => {
      const label = w.label === '7d Fable' ? t('quota.fableWeekly') : windowLabel?.(w) ?? w.label
      const mode = typeof timeMode === 'function' ? timeMode(w) : timeMode
      const timeKey = mode === 'expire' ? 'quota.expiresAt' : 'quota.resetsAt'
      return <div key={`${i}-${w.label}`}>
        <span className="text-muted-foreground" title={w.label === '7d Fable' ? t('quota.fableWeeklyHint') : undefined}>{label} </span>
        <span className={cn('font-medium', w.percent_used >= 90 && 'text-destructive')}>
          {Math.round(w.percent_used)}%
        </span>
        <QuotaProgress percent={w.percent_used} label={label} />
        <div className="whitespace-nowrap text-xs text-muted-foreground">
          {t(timeKey, { time: formatQuotaTime(w.reset_at, lang) ?? t('quota.unknown') })}
        </div>
        {renderDetails?.(w)}
      </div>
    })}
  </div>
}

/** 次要额度池（如 AGY 的 Claude/GPT）默认折叠，点击按需展开完整进度条与成本。 */
export function CollapsibleQuotaGroup({ label, windows, windowLabel, renderDetails, className }: {
  label: string
  windows: QuotaWindow[]
  windowLabel?: (window: QuotaWindow) => string
  renderDetails?: (window: QuotaWindow) => ReactNode
  className?: string
}) {
  const [expanded, setExpanded] = useState(false)
  if (!windows.length) return null
  const summary = windows.map((w) => `${Math.round(w.percent_used)}%`).join(' / ')
  const high = windows.some((w) => w.percent_used >= 90)
  return <div className={cn('tabular-nums', className)}>
    <button
      type="button"
      aria-expanded={expanded}
      onClick={() => setExpanded((v) => !v)}
      className="ml-auto inline-flex items-center gap-1 whitespace-nowrap rounded px-1 py-0.5 text-xs text-muted-foreground transition-colors hover:bg-black/5 hover:text-foreground focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50 dark:hover:bg-white/10"
    >
      <ChevronRight className={cn('h-3 w-3 shrink-0 transition-transform duration-150', expanded && 'rotate-90')} />
      <span>{label}</span>
      {!expanded && (
        <span className={cn('font-medium', high && 'text-destructive')}>
          · {summary}
        </span>
      )}
    </button>
    {expanded && (
      <div className="mt-1">
        <QuotaWindows windows={windows} windowLabel={windowLabel} renderDetails={renderDetails} />
      </div>
    )}
  </div>
}

export function ResetCardDetails({ cards, onUse, pendingAttempt = false }: {
  cards: ResetCards | null | undefined; onUse?: (anchor: HTMLButtonElement) => void; pendingAttempt?: boolean
}) {
  const { t, lang } = useI18n()
  const now = Math.floor(Date.now() / 1000)
  const summary = summarizeResetCards(cards, now)
  const singleGrant = summary.grants.length === 1 ? summary.grants[0] : undefined
  const hint = [t('quota.cardsHint'), cards && t('quota.checkedAt', {
    time: formatQuotaTime(cards.checked_at, lang) ?? '—',
  })].filter(Boolean).join('\n')
  return <div className="space-y-1 whitespace-nowrap text-xs tabular-nums" title={hint}>
    <div className={summary.state === 'available' ? 'font-medium' : 'text-muted-foreground'}>
      {summary.state === 'available' ? singleGrant
        ? t('quota.cardBalance', { name: formatResetCardName(singleGrant, t), n: summary.remaining })
        : t('quota.cardsRemaining', { n: summary.remaining })
        : summary.state === 'none' ? t('quota.noCards')
          : summary.state === 'ineligible' ? t('quota.ineligible') : t('quota.unknown')}
    </div>
    {summary.grants.map((g, i) => <div key={i} className="text-muted-foreground" title={g.label ?? undefined}>
      {!singleGrant && <div>{t('quota.cardBalance', { name: formatResetCardName(g, t), n: g.resets_left })}</div>}
      <div>{t('quota.expiresAt', {
        time: formatQuotaTime(g.expires_at, lang) ?? t('quota.unknown'),
      })}</div>
      {g.paused ? <div>{t('quota.cardPaused')}</div>
        : g.starts_at !== null && g.starts_at > now
          ? <div>{t('quota.cardStarts', { time: formatQuotaTime(g.starts_at, lang)! })}</div>
          : !g.usable_now && <div>{t('quota.cardConditional')}</div>}
    </div>)}
    {onUse && <Button size="sm" variant="outline" className="mt-1 h-7 text-xs"
      disabled={!pendingAttempt && redeemableResetCards(cards, now).length === 0} onClick={(event) => onUse(event.currentTarget)}>
      {pendingAttempt ? t('quota.confirmResult') : t('quota.useCard')}
    </Button>}
  </div>
}
