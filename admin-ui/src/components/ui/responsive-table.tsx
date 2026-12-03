import { Fragment, useEffect, useRef, useState, type ReactNode } from 'react'
import { MoreHorizontal } from 'lucide-react'

import { Skeleton } from '@/components/ui/skeleton'
import { Table, TBody, TD, TH, THead, TR } from '@/components/ui/table'
import { useI18n } from '@/lib/i18n'
import { useMediaQuery } from '@/lib/useMediaQuery'
import { cn } from '@/lib/utils'

export interface ResponsiveColumn<T> {
  id: string
  label: string
  render: (row: T) => ReactNode
  priority?: 'primary' | 'secondary' | 'desktop'
  right?: boolean
  className?: string
}

export interface ResponsiveAction {
  id: string
  label: string
  onSelect: () => void
  disabled?: boolean
  destructive?: boolean
  confirmLabel?: string
}

interface ResponsiveTableProps<T> {
  rows: T[]
  columns: ResponsiveColumn<T>[]
  rowKey: (row: T) => string
  loading?: boolean
  empty?: ReactNode
  mobileStatus?: (row: T) => ReactNode
  actions?: (row: T) => ResponsiveAction[]
  onRowClick?: (row: T) => void
  rowClassName?: (row: T) => string
  /** 复杂桌面行可原样复用；手机默认由 columns 生成紧凑卡片。 */
  desktopRows?: ReactNode[]
  desktopColumns?: ResponsiveColumn<T>[]
  /** 账号等业务需要完全不同的手机行时接管手机渲染，桌面路径不变。 */
  mobileRow?: (row: T) => ReactNode
}

export function ResponsiveActionMenu({ actions }: { actions: ResponsiveAction[] }) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [confirming, setConfirming] = useState<string | null>(null)
  const rootRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const close = (event: MouseEvent) => {
      if (!rootRef.current?.contains(event.target as Node)) setOpen(false)
    }
    const escape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setOpen(false)
    }
    document.addEventListener('mousedown', close)
    document.addEventListener('keydown', escape)
    return () => {
      document.removeEventListener('mousedown', close)
      document.removeEventListener('keydown', escape)
    }
  }, [open])

  if (actions.length === 0) return null
  const selected = actions.find((action) => action.id === confirming)
  return (
    <div ref={rootRef} className="relative shrink-0" onClick={(event) => event.stopPropagation()}>
      <button
        type="button"
        aria-label={t('table.actions')}
        aria-expanded={open}
        onClick={() => { setOpen((value) => !value); setConfirming(null) }}
        className="flex h-9 w-9 items-center justify-center rounded-full text-muted-foreground hover:bg-black/5 dark:hover:bg-white/10"
      >
        <MoreHorizontal className="h-5 w-5" />
      </button>
      {open && (
        <div className="absolute right-0 top-10 z-30 w-48 rounded-2xl border bg-popover p-1.5 text-sm shadow-xl">
          {selected ? (
            <div className="space-y-2 p-2">
              <p className="text-xs text-muted-foreground">{selected.confirmLabel}</p>
              <div className="flex gap-2">
                <button type="button" className="flex-1 rounded-lg bg-rose-600 px-2 py-1.5 text-xs text-white" onClick={() => { selected.onSelect(); setOpen(false) }}>
                  {selected.label}
                </button>
                <button type="button" className="rounded-lg px-2 py-1.5 text-xs" onClick={() => setConfirming(null)}>{t('common.cancel')}</button>
              </div>
            </div>
          ) : actions.map((action) => (
            <button
              key={action.id}
              type="button"
              disabled={action.disabled}
              onClick={() => {
                if (action.confirmLabel) setConfirming(action.id)
                else { action.onSelect(); setOpen(false) }
              }}
              className={cn('block w-full rounded-xl px-3 py-2 text-left hover:bg-black/5 disabled:opacity-50 dark:hover:bg-white/10', action.destructive && 'text-rose-600 dark:text-rose-300')}
            >
              {action.label}
            </button>
          ))}
        </div>
      )}
    </div>
  )
}

/** 桌面保留原表格；手机按列优先级换成不横溢的卡片。 */
export function ResponsiveTable<T>({
  rows, columns, rowKey, loading = false, empty, mobileStatus, actions, onRowClick, rowClassName, desktopRows, desktopColumns, mobileRow,
}: ResponsiveTableProps<T>) {
  const { t } = useI18n()
  const desktop = useMediaQuery('(min-width: 768px)')
  const visibleColumns = desktop ? (desktopColumns ?? columns) : columns
  const primary = columns.find((column) => (column.priority ?? 'secondary') === 'primary') ?? columns[0]
  const secondary = columns.filter((column) => column.id !== primary?.id && (column.priority ?? 'secondary') === 'secondary')

  if (!desktop) {
    return (
      <div data-responsive-table="cards" className={mobileRow ? undefined : 'space-y-1.5 p-2'}>
        {loading ? Array.from({ length: 4 }, (_, index) => <Skeleton key={index} className={mobileRow ? 'h-14 w-full' : 'h-20 w-full rounded-xl'} />) : rows.length === 0 ? (
          <div className="py-8 text-center text-sm text-muted-foreground">{empty ?? t('table.empty')}</div>
        ) : rows.map((row) => mobileRow ? (
          <Fragment key={rowKey(row)}>{mobileRow(row)}</Fragment>
        ) : (
          <article
            key={rowKey(row)}
            onClick={onRowClick ? () => onRowClick(row) : undefined}
            className={cn('rounded-xl border bg-background/60 p-2', onRowClick && 'cursor-pointer', rowClassName?.(row))}
          >
            <div className="flex items-start gap-2">
              <div className="min-w-0 flex-1 break-words text-sm font-semibold [overflow-wrap:anywhere]">{primary?.render(row)}</div>
              {mobileStatus?.(row)}
              {actions && <ResponsiveActionMenu actions={actions(row)} />}
            </div>
            {secondary.length > 0 && (
              <dl className="mt-2 space-y-1.5">
                {secondary.map((column) => ({ column, value: column.render(row) })).filter(({ value }) => {
                  if (value === null || value === undefined) return false
                  if (typeof value === 'string') return value.trim() !== '' && value.trim() !== '—'
                  return true
                }).map(({ column, value }) => (
                  <div key={column.id} className="flex min-w-0 items-baseline gap-2 text-xs">
                    <dt className="shrink-0 text-muted-foreground">{column.label}</dt>
                    <dd className="min-w-0 flex-1 break-words [overflow-wrap:anywhere]">{value}</dd>
                  </div>
                ))}
              </dl>
            )}
          </article>
        ))}
      </div>
    )
  }

  return (
    <div data-responsive-table="table">
      <Table>
        <THead><tr>{visibleColumns.map((column) => <TH key={column.id} className={column.right ? 'text-right' : undefined}>{column.label}</TH>)}</tr></THead>
        <TBody>
          {loading ? Array.from({ length: 4 }, (_, index) => (
            <TR key={index}>{visibleColumns.map((column) => <TD key={column.id}><Skeleton className={cn('h-4 w-20', column.right && 'ml-auto w-14')} /></TD>)}</TR>
          )) : rows.length === 0 ? (
            <tr><TD colSpan={visibleColumns.length} className="py-10 text-center text-muted-foreground">{empty ?? t('table.empty')}</TD></tr>
          ) : desktopRows ?? rows.map((row) => (
            <TR key={rowKey(row)} onClick={onRowClick ? () => onRowClick(row) : undefined} className={cn(onRowClick && 'cursor-pointer', rowClassName?.(row))}>
              {visibleColumns.map((column) => <TD key={column.id} className={cn(column.right && 'text-right', column.className)}>{column.render(row)}</TD>)}
            </TR>
          ))}
        </TBody>
      </Table>
    </div>
  )
}
