import { useEffect, useMemo, useState } from 'react'
import { ChevronLeft, ChevronRight, Download, RefreshCw, X } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { ErrorNote } from '@/components/ui/error-note'
import { ResponsiveTable, type ResponsiveColumn } from '@/components/ui/responsive-table'
import { Segment } from '@/components/ui/segment'
import { exportRefusals } from '@/features/refusals/api'
import { useRefusals } from '@/features/refusals/hooks'
import { sourceLabel, verdictBadge } from '@/features/refusals/present'
import { RefusalDetailModal, VerdictSelect } from '@/features/refusals/RefusalDetailModal'
import type {
  RefusalFacets,
  RefusalItem,
  RefusalKeptFilter,
  RefusalRange,
  RefusalsFilter,
  RefusalsPage as RefusalsPageData,
  RefusalVerdictFilter,
} from '@/features/refusals/types'
import { NO_END_USER } from '@/features/refusals/types'
import { useI18n, type I18nKey } from '@/lib/i18n'
import { cn, formatInt } from '@/lib/utils'

const FACET_KEYS: Record<keyof RefusalFacets, I18nKey> = {
  key: 'refusals.facet.key',
  end_user: 'refusals.facet.end_user',
  conv: 'refusals.facet.conv',
  sysfp: 'refusals.facet.sysfp',
  client: 'refusals.facet.client',
}

function formatTime(ms: number): string {
  return new Date(ms).toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })
}

/** 两张聚合卡:来源 / 系统提示。点一行即按它筛选。 */
function Aggregates({
  data,
  onFacet,
}: {
  data: RefusalsPageData['aggregates']
  onFacet: (f: RefusalFacets) => void
}) {
  const { t } = useI18n()
  const rowCls =
    'flex w-full items-center justify-between gap-3 rounded-xl px-2 py-1.5 text-left text-sm hover:bg-black/5 dark:hover:bg-white/5'
  return (
    <div className="space-y-3">
      {data.by_client.length > 0 && (
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-xs font-semibold text-muted-foreground">{t('refusals.agg.clients')}</span>
          {data.by_client.map((c) => (
            <button
              key={c.client}
              type="button"
              onClick={() => onFacet({ client: c.client })}
              className="rounded-full border px-3 py-1 text-xs hover:bg-black/5 dark:hover:bg-white/5"
            >
              {c.client} · {t('refusals.agg.clientMeta', { count: c.count, convs: c.convs })}
            </button>
          ))}
        </div>
      )}
      <div className="grid gap-3 md:grid-cols-2">
        <Card className="px-4 py-3">
          <p className="mb-2 text-xs font-semibold text-muted-foreground">{t('refusals.agg.sources')}</p>
          {data.by_source.length === 0 && <p className="text-xs text-muted-foreground">—</p>}
          {data.by_source.slice(0, 5).map((s) => (
            <button
              key={`${s.key_hash}|${s.end_user}`}
              type="button"
              className={rowCls}
              onClick={() => onFacet({ key: s.key_hash, end_user: s.end_user || NO_END_USER })}
            >
              <span className="min-w-0 truncate">{s.label}</span>
              <span className="shrink-0 text-xs text-muted-foreground">{t('refusals.agg.times', { count: s.count })}</span>
            </button>
          ))}
        </Card>
        <Card className="px-4 py-3">
          <p className="mb-2 text-xs font-semibold text-muted-foreground">{t('refusals.agg.systems')}</p>
          {data.by_system.length === 0 && <p className="text-xs text-muted-foreground">—</p>}
          {data.by_system.slice(0, 5).map((s) => (
            <button key={s.system_fp} type="button" className={rowCls} onClick={() => onFacet({ sysfp: s.system_fp })}>
              <span className="flex min-w-0 items-center gap-2">
                <span className="font-mono text-xs">{s.system_fp}</span>
                {s.client && <span className="truncate text-xs text-muted-foreground">{s.client}</span>}
                {s.suspect_template && <Badge variant="warning">{t('refusals.agg.suspect')}</Badge>}
              </span>
              <span className="shrink-0 text-xs text-muted-foreground">
                {t('refusals.agg.systemMeta', { count: s.count, convs: s.convs, sources: s.sources })}
              </span>
            </button>
          ))}
        </Card>
      </div>
    </div>
  )
}

export default function RefusalsPage() {
  const { t } = useI18n()
  const [range, setRange] = useState<RefusalRange>(48)
  const [verdict, setVerdict] = useState<RefusalVerdictFilter>('all')
  const [kept, setKept] = useState<RefusalKeptFilter>('all')
  const [modelInput, setModelInput] = useState('')
  const [model, setModel] = useState<string | undefined>(undefined)
  const [facets, setFacets] = useState<RefusalFacets>({})
  const [page, setPage] = useState(1)
  const [selected, setSelected] = useState<string | null>(null)
  const [exporting, setExporting] = useState(false)
  const [exportError, setExportError] = useState<unknown>(null)

  const filter: RefusalsFilter = useMemo(
    () => ({ range, verdict, kept, ...(model ? { model } : {}), facets }),
    [range, verdict, kept, model, facets],
  )
  useEffect(() => setPage(1), [filter])

  const { data, isPending, isError, error, refetch } = useRefusals(filter, page)
  const rows = data?.items ?? []
  const total = data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / (data?.page_size || 50)))
  const activeFacets = (Object.entries(facets) as [keyof RefusalFacets, string | undefined][]).filter(
    ([, v]) => v !== undefined && v !== '',
  )

  const applyModel = () => setModel(modelInput.trim() || undefined)
  const doExport = async () => {
    setExporting(true)
    setExportError(null)
    try {
      await exportRefusals(filter)
    } catch (e) {
      setExportError(e)
    } finally {
      setExporting(false)
    }
  }

  const columns: ResponsiveColumn<RefusalItem>[] = [
    {
      id: 'time',
      label: t('refusals.col.time'),
      render: (r) => <span className="text-xs text-muted-foreground">{formatTime(r.ts_ms)}</span>,
    },
    {
      id: 'model',
      label: t('refusals.col.model'),
      priority: 'primary',
      render: (r) => <span className="font-mono text-xs">{r.model}</span>,
    },
    {
      id: 'source',
      label: t('refusals.col.source'),
      priority: 'secondary',
      className: 'max-w-[180px] truncate',
      render: (r) => <span className="text-xs">{sourceLabel(r, t)}</span>,
    },
    {
      id: 'client',
      label: t('refusals.col.client'),
      render: (r) => <span className="text-xs">{r.client || '—'}</span>,
    },
    {
      id: 'size',
      label: t('refusals.col.size'),
      priority: 'desktop',
      render: (r) => (
        <span className="text-xs text-muted-foreground">
          {r.messages} / {r.tools} / {formatInt(r.system_chars)}
        </span>
      ),
    },
    {
      id: 'preview',
      label: t('refusals.col.preview'),
      priority: 'secondary',
      className: 'max-w-[320px]',
      render: (r) => (
        <span className="line-clamp-2 break-all text-xs text-muted-foreground">
          {r.broken ? t('refusals.broken') : r.preview || '—'}
        </span>
      ),
    },
    {
      id: 'verdict',
      label: t('refusals.col.verdict'),
      priority: 'desktop',
      render: (r) => (
        <span className="flex flex-wrap gap-1">
          {verdictBadge(r.verdict, t)}
          {r.kept && <Badge variant="default">{t('refusals.keptBadge')}</Badge>}
        </span>
      ),
    },
  ]

  return (
    <div className="space-y-6">
      <header className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <p className="eyebrow">{t('refusals.eyebrow')}</p>
          <h1 className="mt-2 font-display text-4xl font-black tracking-[-0.04em]">{t('refusals.title')}</h1>
          <p className="mt-2 max-w-2xl text-sm text-muted-foreground">{t('refusals.subtitle')}</p>
          {data && (
            <p className="mt-1 text-xs text-muted-foreground">
              {data.enabled
                ? t('refusals.stats', { files: data.stats.files, kept: data.stats.kept, max: data.stats.kept_max })
                : t('refusals.notEnabled')}
            </p>
          )}
        </div>
        <div className="flex gap-2">
          <Button
            variant="outline"
            size="sm"
            disabled={exporting || total === 0}
            onClick={() => void doExport()}
            className="flex items-center gap-1.5"
          >
            <Download className="h-3.5 w-3.5" />
            {exporting ? t('refusals.exporting') : t('refusals.export')}
          </Button>
          <Button variant="outline" size="sm" onClick={() => void refetch()} className="flex items-center gap-1.5">
            <RefreshCw className="h-3.5 w-3.5" />
            {t('refusals.refresh')}
          </Button>
        </div>
      </header>

      <Card className="flex flex-wrap items-center gap-3 px-4 py-3">
        <Segment
          options={[
            { value: 24 as RefusalRange, label: t('refusals.range.24h') },
            { value: 48 as RefusalRange, label: t('refusals.range.48h') },
            { value: 'all' as RefusalRange, label: t('refusals.range.all') },
          ]}
          value={range}
          onChange={setRange}
        />
        <Segment
          options={[
            { value: 'all' as RefusalKeptFilter, label: t('refusals.kept.all') },
            { value: 'kept' as RefusalKeptFilter, label: t('refusals.kept.kept') },
            { value: 'temp' as RefusalKeptFilter, label: t('refusals.kept.temp') },
          ]}
          value={kept}
          onChange={setKept}
        />
        <VerdictSelect value={verdict} onChange={(v) => setVerdict(v as RefusalVerdictFilter)} />
        <input
          type="text"
          value={modelInput}
          onChange={(e) => setModelInput(e.target.value)}
          onBlur={applyModel}
          onKeyDown={(e) => e.key === 'Enter' && applyModel()}
          placeholder={t('refusals.filter.model')}
          className="w-full rounded-2xl border bg-input px-3 py-1.5 text-sm focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/40 sm:w-40"
        />
        {activeFacets.length > 0 && (
          <div className="flex w-full flex-wrap items-center gap-2">
            {activeFacets.map(([k, v]) => (
              <span key={k} className="inline-flex items-center gap-1 rounded-full bg-acid/30 px-2.5 py-1 text-xs dark:bg-acid/15">
                {t(FACET_KEYS[k])}: <span className="font-mono">{v}</span>
                <button
                  type="button"
                  aria-label={t('refusals.facet.clear')}
                  onClick={() => setFacets((f) => ({ ...f, [k]: undefined }))}
                >
                  <X className="h-3 w-3" />
                </button>
              </span>
            ))}
            <button type="button" className="text-xs text-muted-foreground underline" onClick={() => setFacets({})}>
              {t('refusals.facet.clear')}
            </button>
          </div>
        )}
      </Card>

      {isError && <ErrorNote error={error} />}
      {exportError !== null && <ErrorNote error={exportError} labelKey="common.actionFailed" />}

      {data && <Aggregates data={data.aggregates} onFacet={(f) => setFacets({ ...f })} />}

      <Card className="overflow-hidden">
        <ResponsiveTable
          rows={rows}
          columns={columns}
          rowKey={(r) => r.name}
          loading={isPending}
          empty={t('refusals.empty')}
          onRowClick={(r) => setSelected(r.name)}
          mobileStatus={(r) => verdictBadge(r.verdict, t)}
          rowClassName={(r) =>
            cn(r.verdict === 'violation' && 'bg-rose-50 hover:bg-rose-100 dark:bg-rose-500/10 dark:hover:bg-rose-500/15')
          }
        />
      </Card>

      {total > 0 && (
        <div className="flex items-center justify-between text-xs text-muted-foreground">
          <span>{t('logs.page.total', { total, page, totalPages })}</span>
          <div className="flex items-center gap-2">
            <Button
              variant="outline"
              size="sm"
              disabled={page <= 1}
              onClick={() => setPage((p) => Math.max(1, p - 1))}
              className="flex items-center gap-1"
            >
              <ChevronLeft className="h-3.5 w-3.5" />
              {t('logs.page.prev')}
            </Button>
            <Button
              variant="outline"
              size="sm"
              disabled={page >= totalPages}
              onClick={() => setPage((p) => Math.min(totalPages, p + 1))}
              className="flex items-center gap-1"
            >
              {t('logs.page.next')}
              <ChevronRight className="h-3.5 w-3.5" />
            </Button>
          </div>
        </div>
      )}

      <RefusalDetailModal
        name={selected}
        onClose={() => setSelected(null)}
        onFacet={(f) => {
          setSelected(null)
          setFacets({ ...f })
        }}
      />
    </div>
  )
}
