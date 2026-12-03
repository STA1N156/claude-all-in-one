import type { ReactNode } from 'react'

import { Badge } from '@/components/ui/badge'
import { useI18n } from '@/lib/i18n'
import { useMediaQuery } from '@/lib/useMediaQuery'
import { cn } from '@/lib/utils'

import type {
  AccountConcurrencyFilter,
  AccountHealthCounts,
  AccountHealthFilter,
  AccountStatusFilter,
} from '../lib'

interface AccountsHealthBarProps {
  counts: AccountHealthCounts
  statusValue: AccountStatusFilter | 'all'
  concurrencyValue: AccountConcurrencyFilter | 'all'
  onStatusChange: (value: AccountStatusFilter | 'all') => void
  onConcurrencyChange: (value: AccountConcurrencyFilter | 'all') => void
  disabled?: boolean
  queue?: ReactNode
}

const labels = {
  ok: 'accounts.health.ok',
  abnormal: 'accounts.health.abnormal',
  cooling: 'accounts.health.cooling',
  exhausted: 'accounts.health.exhausted',
  full: 'accounts.health.full',
  concurrency_anomaly: 'accounts.health.concurrencyAnomaly',
  disabled: 'accounts.health.disabled',
} as const

export function AccountsHealthBar({
  counts,
  statusValue,
  concurrencyValue,
  onStatusChange,
  onConcurrencyChange,
  disabled = false,
  queue,
}: AccountsHealthBarProps) {
  const { t } = useI18n()
  const desktop = useMediaQuery('(min-width: 768px)')
  return (
    <div className="flex flex-wrap items-center gap-1.5" aria-label={t('accounts.health.title')}>
      {(Object.keys(labels) as AccountHealthFilter[]).map((filter) => {
        const concurrency = filter === 'full' || filter === 'concurrency_anomaly'
        const active = concurrency ? concurrencyValue === filter : statusValue === filter
        const count = counts[filter]
        const select = () => concurrency
          ? onConcurrencyChange(active ? 'all' : filter as AccountConcurrencyFilter)
          : onStatusChange(active ? 'all' : filter as AccountStatusFilter)
        const text = `${t(labels[filter])} ${count ?? '—'}`
        const hasCount = (count ?? 0) > 0
        const destructive = filter === 'abnormal' || filter === 'concurrency_anomaly'
        const badgeVariant = active ? 'default' : hasCount && filter === 'full' ? 'warning' : hasCount && destructive ? 'destructive' : 'outline'
        if (desktop) {
          return (
            <button
              key={filter}
              type="button"
              data-health-filter={filter}
              aria-pressed={active}
              disabled={disabled}
              onClick={select}
              className={cn(
                'shrink-0 whitespace-nowrap rounded-full border px-2.5 py-0.5 text-sm font-medium disabled:cursor-not-allowed disabled:opacity-50 md:py-1 md:text-xs',
                active ? 'border-primary bg-primary text-primary-foreground' : 'bg-card/60 text-foreground',
                count === 0 && !active && 'border-transparent bg-transparent text-muted-foreground/50',
                hasCount && destructive && !active && 'border-rose-200 text-rose-700 dark:border-rose-400/30 dark:text-rose-300',
                hasCount && filter === 'full' && !active && 'border-amber-200 text-amber-700 dark:border-amber-400/30 dark:text-amber-300',
              )}
            >
              {text}
            </button>
          )
        }
        return (
          <button
            key={filter}
            type="button"
            data-health-filter={filter}
            aria-pressed={active}
            disabled={disabled}
            onClick={select}
            className="inline-flex shrink-0 rounded-full focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/40 disabled:cursor-not-allowed disabled:opacity-50"
          >
            <Badge
              variant={badgeVariant}
              className={cn(
                count === 0 && !active && 'opacity-50',
                hasCount && badgeVariant === 'outline' && 'text-foreground',
              )}
            >
              {text}
            </Badge>
          </button>
        )
      })}
      {queue}
    </div>
  )
}
