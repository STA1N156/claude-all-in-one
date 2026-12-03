import type { HTMLAttributes } from 'react'
import { cva } from 'class-variance-authority'

import { cn } from '@/lib/utils'

export type MeterTone = 'success' | 'warning' | 'destructive'

const meterFillVariants = cva('block h-full rounded-full', {
  variants: {
    tone: {
      success: 'bg-emerald-600 dark:bg-emerald-400',
      warning: 'bg-amber-500 dark:bg-amber-400',
      destructive: 'bg-rose-500 dark:bg-rose-400',
    },
  },
  defaultVariants: {
    tone: 'success',
  },
})

export function normalizeMeterValue(value: number): number | null {
  return Number.isFinite(value) ? Math.max(0, value) : null
}

export function meterTone(value: number): MeterTone {
  const normalized = normalizeMeterValue(value)
  if (normalized !== null && normalized >= 90) return 'destructive'
  if (normalized !== null && normalized >= 60) return 'warning'
  return 'success'
}

export function meterWidth(value: number): number {
  const normalized = normalizeMeterValue(value)
  return normalized === null ? 0 : Math.min(100, Math.max(2, normalized))
}

export function formatMeterValue(value: number | null): string {
  return value === null ? '—' : `${Math.round(value)}%`
}

interface MeterProps extends HTMLAttributes<HTMLDivElement> {
  value: number
  label: string
  showValue?: boolean
  formatValue?: (value: number | null) => string
  trackClassName?: string
  valueClassName?: string
}

export function Meter({
  value,
  label,
  showValue = true,
  formatValue = formatMeterValue,
  trackClassName,
  valueClassName,
  className,
  ...props
}: MeterProps) {
  const normalized = normalizeMeterValue(value)
  const tone = meterTone(value)
  const formatted = formatValue(normalized)
  return (
    <div className={cn('flex min-w-0 items-center gap-2', className)} data-meter={tone} {...props}>
      <div
        className={cn('h-1.5 min-w-0 flex-1 overflow-hidden rounded-full bg-muted', trackClassName)}
        role="progressbar"
        aria-label={label}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={normalized === null ? undefined : Math.min(100, normalized)}
        aria-valuetext={formatted}
      >
        <div
          className={meterFillVariants({ tone })}
          style={{ width: `${meterWidth(value)}%` }}
          data-meter-fill={tone}
        />
      </div>
      {showValue && (
        <span
          className={cn(
            'shrink-0 text-sm font-semibold tabular-nums',
            tone === 'warning' && 'text-warning',
            tone === 'destructive' && 'text-destructive',
            valueClassName,
          )}
          data-meter-value={normalized ?? 'unknown'}
        >
          {formatted}
        </span>
      )}
    </div>
  )
}
