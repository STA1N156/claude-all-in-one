import { useId } from 'react'
import { motion } from 'framer-motion'

import { cn } from '@/lib/utils'
import { useMediaQuery } from '@/lib/useMediaQuery'
import { Select } from '@/components/ui/select'

export interface SegmentOption<T extends string | number> {
  value: T
  label: string
}

interface SegmentProps<T extends string | number> {
  options: SegmentOption<T>[]
  value: T
  onChange: (value: T) => void
  className?: string
  disabled?: boolean
  /** 手机选项较多时用原生下拉；'always' 用于紧凑筛选行。 */
  mobileSelect?: boolean | 'always'
}

/** Segmented control with a spring-animated acid active pill (framer-motion layoutId). */
export function Segment<T extends string | number>({
  options,
  value,
  onChange,
  className,
  disabled = false,
  mobileSelect = true,
}: SegmentProps<T>) {
  const layoutId = useId()
  const desktop = useMediaQuery('(min-width: 768px)')

  if (!desktop && (mobileSelect === 'always' || (mobileSelect && options.length > 4))) {
    return (
      <Select
        aria-label="segment"
        className={cn('w-full', className)}
        value={String(value)}
        disabled={disabled}
        onChange={(event) => {
          const next = options.find((option) => String(option.value) === event.target.value)
          if (next) onChange(next.value)
        }}
      >
        {options.map((option) => <option key={String(option.value)} value={String(option.value)}>{option.label}</option>)}
      </Select>
    )
  }

  return (
    <div
      className={cn(
        'scrollbar-none inline-flex max-w-full items-center gap-1 overflow-x-auto whitespace-nowrap rounded-full bg-black/5 p-1 dark:bg-white/10',
        className,
      )}
      role="tablist"
    >
      {options.map((option) => {
        const active = option.value === value
        return (
          <button
            key={String(option.value)}
            type="button"
            role="tab"
            aria-selected={active}
            disabled={disabled}
            onClick={() => onChange(option.value)}
            className={cn(
              'relative shrink-0 rounded-full px-3.5 py-1.5 text-xs font-semibold transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/40 disabled:pointer-events-none disabled:opacity-50',
              active ? 'text-ink' : 'text-muted-foreground hover:text-foreground',
            )}
          >
            {active && (
              <motion.span
                layoutId={layoutId}
                className="absolute inset-0 rounded-full bg-acid"
                transition={{ type: 'spring', stiffness: 380, damping: 32 }}
              />
            )}
            <span className="relative z-10">{option.label}</span>
          </button>
        )
      })}
    </div>
  )
}
