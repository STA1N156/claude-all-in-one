import { useEffect, useMemo, useState } from 'react'
import { ChevronLeft, ChevronRight, RefreshCw } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { ErrorNote } from '@/components/ui/error-note'
import { Modal } from '@/components/ui/modal'
import { Segment } from '@/components/ui/segment'
import { Select } from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { ResponsiveTable, type ResponsiveColumn } from '@/components/ui/responsive-table'
import { cacheHitView } from '@/features/logs/cacheHit'
import {
  clientErrorMessage,
  isBatchBlocked,
  isClassifierBlocked,
  isRefusalRepeat,
  userGuardLabel,
} from '@/features/logs/errorKind'
import { useLogDetail, useLogs } from '@/features/logs/hooks'
import { ClassifierBanner, PayloadSection } from '@/features/logs/PayloadSection'
import type { PayloadMode } from '@/features/logs/PayloadView'
import type { LogsSuccessFilter, LogsTimeRange, RequestLogRow } from '@/features/logs/types'
import { useI18n } from '@/lib/i18n'
import { providerDisplayName, providerForAccount } from '@/lib/providers'
import { cn, formatInt } from '@/lib/utils'

function formatDuration(ms: number | null): string {
  if (ms === null) return '—'
  return `${(ms / 1000).toFixed(1)}s`
}

function formatTime(unixSec: number): string {
  return new Date(unixSec * 1000).toLocaleString('zh-CN')
}

/** 模型上下文窗口(token)。1M:opus 5、opus 4.6/4.7/4.8、sonnet 5 与 sonnet 4.6;其余按 200k。
 *  点号/连字符两种写法都归一(`claude-opus-4.8` 与 `claude-opus-4-8` 同窗口,审查 Architect#1),
 *  并兼容 -thinking / 日期快照后缀(子串匹配)。与后端 get_context_window_size 同档。
 *  ⚠️ 5 系锚定 `opus-5`/`sonnet-5` 邻接串:不能用裸 '5',否则 `claude-3-5-sonnet` 等历史名会被误判。 */
function contextWindow(model: string): number {
  const m = model.toLowerCase().replace(/\./g, '-')
  if (
    m.includes('gpt-6-3-astra') ||
    m.includes('gpt-6-2-astra') ||
    m.includes('gpt-6-astra') ||
    m.includes('gpt-astra-latest')
  ) {
    return 1_050_000
  }
  if (
    m.includes('opus-5') ||
    m.includes('opus-4-8') ||
    m.includes('opus-4-7') ||
    m.includes('opus-4-6') ||
    m.includes('sonnet-5') ||
    m.includes('sonnet-4-6')
  ) {
    return 1_000_000
  }
  return 200_000
}

/** credit:真号本次真实计费。0/缺省 → '—'(无 meteringEvent 信号)。 */
function formatCredit(c: number): string {
  return c > 0 ? c.toFixed(4) : '—'
}

/** num/denom 百分比(denom<=0 → '—')。 */
function ratioPct(num: number, denom: number, digits = 0): string {
  if (denom <= 0) return '—'
  return `${((num / denom) * 100).toFixed(digits)}%`
}

/**
 * 命中列:上游真实命中 > 按积分反推 > 无信号 > miss(口径见 cacheHitView)。
 * Kiro 已基本不回报真实命中,不能再把 0 一律显示成 miss —— 那会把热请求误看成冷请求。
 * `subBlock`:比例/来源小字换行(表格)还是同行(详情卡)。
 */
function CacheHit({ row, subBlock }: { row: RequestLogRow; subBlock: boolean }) {
  const { t } = useI18n()
  const v = cacheHitView(row)
  const sub = subBlock
    ? 'block font-sans text-xs font-normal text-muted-foreground'
    : 'ml-1.5 text-xs font-normal text-muted-foreground'
  switch (v.kind) {
    case 'real':
      return (
        <>
          {formatInt(v.tokens)}
          <span className={sub}>{ratioPct(v.tokens, row.input_tokens, 0)}</span>
        </>
      )
    case 'credit':
      return (
        <span title={t('logs.hit.byCreditHint')}>
          <span
            className={cn(
              v.warm ? 'text-emerald-700 dark:text-emerald-300' : 'text-amber-700 dark:text-amber-300',
            )}
          >
            {`${Math.round(v.ratio * 100)}%`}
          </span>
          <span className={sub}>{t('logs.hit.byCredit')}</span>
        </span>
      )
    case 'unknown':
      return (
        <span className="text-muted-foreground" title={t('logs.hit.unknownHint')}>
          —
        </span>
      )
    case 'miss':
      return <span className="text-muted-foreground">{t('logs.miss')}</span>
  }
}

/** 通道短标签(优先复用渠道注册表展示名,表格场景对 AGY / Claude 保持紧凑)。 */
function laneLabel(lane: string): string {
  if (lane === 'agy') return 'AGY'
  if (lane === 'claude-dario') return 'Claude'
  return providerDisplayName(lane)
}

/** 根据请求所属 lane 推断入口协议路径(Codex / Kilo 通道仅支持原生 /v1/responses)。 */
function endpointPath(row: Pick<RequestLogRow, 'lane'>): string {
  const lane = row.lane?.trim()
  return lane === 'codex' || lane === 'kilo' ? '/v1/responses' : '/v1/messages'
}

/** 通道徽章:仅在非空 lane 时展示,区分 Google Ultra 3P 与 AGY 等通道。 */
function LaneBadge({ lane }: { lane?: string }) {
  const normalized = lane?.trim()
  if (!normalized) return null

  const label = laneLabel(normalized)
  if (normalized === 'google-plan') {
    return (
      <Badge
        variant="muted"
        data-log-lane={normalized}
        className="border border-cyan-300/80 bg-cyan-50 px-1.5 py-0 font-sans text-[11px] leading-4 text-cyan-800 dark:border-cyan-500/35 dark:bg-cyan-500/15 dark:text-cyan-200"
      >
        {label}
      </Badge>
    )
  }
  if (normalized === 'agy') {
    return (
      <Badge
        variant="muted"
        data-log-lane={normalized}
        className="border border-blue-200/80 bg-blue-50/70 px-1.5 py-0 font-sans text-[11px] leading-4 text-blue-700 dark:border-blue-500/25 dark:bg-blue-500/10 dark:text-blue-300"
      >
        {label}
      </Badge>
    )
  }

  const definition = providerForAccount(normalized)
  return (
    <Badge
      variant="muted"
      data-log-lane={normalized}
      className="border px-1.5 py-0 font-sans text-[11px] leading-4"
      style={definition ? { color: definition.color, borderColor: `${definition.color}55` } : undefined}
    >
      {label}
    </Badge>
  )
}

/** 非标准服务档位徽章（仅 priority/fast 与 flex 展示；默认档/空串不占位）。 */
function ServiceTierBadge({ serviceTier }: { serviceTier?: string }) {
  const tier = serviceTier?.trim().toLowerCase()
  if (tier === 'priority' || tier === 'fast') {
    return (
      <Badge
        variant="muted"
        data-log-service-tier="priority"
        className="border border-amber-300/80 bg-amber-50 px-1.5 py-0 font-sans text-[11px] leading-4 text-amber-800 dark:border-amber-500/35 dark:bg-amber-500/15 dark:text-amber-200"
      >
        Fast 2x
      </Badge>
    )
  }
  if (tier === 'flex') {
    return (
      <Badge
        variant="muted"
        data-log-service-tier="flex"
        className="border border-emerald-300/80 bg-emerald-50 px-1.5 py-0 font-sans text-[11px] leading-4 text-emerald-800 dark:border-emerald-500/35 dark:bg-emerald-500/15 dark:text-emerald-200"
      >
        Flex
      </Badge>
    )
  }
  return null
}

/** 状态徽章:分类器拦截单独标出(不论 success),其余按成功/失败;失败附 error_kind 小字。 */
function StatusBadge({ row }: { row: Pick<RequestLogRow, 'success' | 'error_kind'> }) {
  const { t } = useI18n()
  if (isClassifierBlocked(row)) {
    return <Badge variant="destructive">{t('logs.classifierBlocked')}</Badge>
  }
  if (isBatchBlocked(row)) {
    return <Badge variant="warning">{t('logs.batchBlocked')}</Badge>
  }
  if (isRefusalRepeat(row)) {
    return <Badge variant="warning">{t('logs.refusalRepeat')}</Badge>
  }
  const userGuard = userGuardLabel(row)
  if (userGuard) {
    return <Badge variant="warning">{t(userGuard)}</Badge>
  }
  return (
    <>
      <Badge variant={row.success ? 'success' : 'destructive'}>
        {row.success ? t('logs.filter.success.ok') : t('logs.filter.success.fail')}
      </Badge>
      {!row.success && row.error_kind && (
        <span className="mt-0.5 block max-w-40 break-all font-mono text-xs text-muted-foreground md:max-w-none">
          {row.error_kind}
        </span>
      )}
    </>
  )
}

interface LogDetailModalProps {
  id: number | null
  onClose: () => void
}

function LogDetailModal({ id, onClose }: LogDetailModalProps) {
  const { t } = useI18n()
  const { data, isPending, isError, error, refetch } = useLogDetail(id)
  const [payloadMode, setPayloadMode] = useState<PayloadMode>('formatted')

  const payloadModeOptions = [
    { value: 'formatted' as PayloadMode, label: t('logs.detail.viewFormatted') },
    { value: 'raw' as PayloadMode, label: t('logs.detail.viewRaw') },
  ]

  return (
    <Modal open={id !== null} onClose={onClose} title={t('logs.detail.title')} className="md:max-w-4xl">
      {isError ? (
        <div className="mt-4 space-y-3">
          <ErrorNote error={error} />
          <Button variant="outline" size="sm" onClick={() => void refetch()}>
            {t('logs.detail.retryPayload')}
          </Button>
        </div>
      ) : isPending || !data ? (
        <div className="mt-4 space-y-3">
          <Skeleton className="h-24 w-full" />
          <Skeleton className="h-48 w-full" />
          <Skeleton className="h-48 w-full" />
        </div>
      ) : (
        <div className="mt-4 space-y-4">
          {/* Meta row */}
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.model')}
              </p>
              <p className="mt-0.5 truncate text-sm font-semibold">{data.model}</p>
            </div>
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.account')}
              </p>
              <div className="mt-0.5 flex flex-wrap items-center gap-1.5">
                <span className="truncate text-sm font-semibold">{data.account_id}</span>
                <LaneBadge lane={data.lane} />
                <ServiceTierBadge serviceTier={data.service_tier} />
              </div>
            </div>
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.duration')}
              </p>
              <p className="mt-0.5 text-sm font-semibold">
                {formatDuration(data.duration_ms)}
                {data.ttfb_ms !== null && (
                  <span className="ml-1.5 text-xs font-normal text-muted-foreground">
                    TTFB {formatDuration(data.ttfb_ms)}
                  </span>
                )}
              </p>
            </div>
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.status')}
              </p>
              <div className="mt-1">
                <StatusBadge row={data} />
              </div>
            </div>
          </div>

          {/* 分类器拦截:红色横幅,给出客户实际收到的那句错误(答到一半被拦则无错误体) */}
          {isClassifierBlocked(data) && (
            <ClassifierBanner
              logId={data.id}
              responseBytes={data.payloads?.response?.bytes ?? 0}
              inlineText={data.inlinePayloads?.response}
            />
          )}

          {/* Token row */}
          <div className="grid grid-cols-3 gap-2">
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.input')}
              </p>
              <p className="mt-0.5 text-sm font-semibold">
                {formatInt(data.input_tokens)}
                <span className="ml-1.5 text-xs font-normal text-muted-foreground">
                  {ratioPct(data.input_tokens, contextWindow(data.model), 1)}
                </span>
              </p>
            </div>
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.output')}
              </p>
              <p className="mt-0.5 text-sm font-semibold">{formatInt(data.output_tokens)}</p>
            </div>
            {/* credit:真号本次真实计费(Kiro 原生 metering) */}
            <div className="rounded-2xl bg-acid/15 px-3 py-2">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.credit')}
              </p>
              <p className="mt-0.5 text-sm font-semibold">{formatCredit(data.metering_credit)}</p>
            </div>
            {/* 真:Kiro 服务端真实命中(优化目标) */}
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.real')}
              </p>
              <p className="mt-0.5 text-sm font-semibold">
                <CacheHit row={data} subBlock={false} />
              </p>
            </div>
            {/* 报:上报给 NewAPI 的缓存(计费口径) */}
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.reported')}
              </p>
              <p className="mt-0.5 text-sm font-semibold">{formatInt(data.cache_read_tokens)}</p>
            </div>
            {/* 上下文占比 = input / 模型窗口 */}
            <div className="rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
              <p className="text-xs font-semibold uppercase tracking-[0.14em] text-muted-foreground">
                {t('logs.detail.context')}
              </p>
              <p className="mt-0.5 text-sm font-semibold">
                {ratioPct(data.input_tokens, contextWindow(data.model), 1)}
              </p>
            </div>
          </div>

          {/* Payload blocks:详情只带体积,正文按份另取 */}
          <div className="space-y-3">
            <div className="flex justify-end">
              <Segment options={payloadModeOptions} value={payloadMode} onChange={setPayloadMode} />
            </div>
            {data.payloads && (
              <>
                <PayloadSection
                  key={`client-${data.id}`}
                  logId={data.id}
                  kind="client"
                  size={data.payloads.client}
                  mode={payloadMode}
                  blobs={data.blobs}
                  inlineText={data.inlinePayloads?.client}
                  title={() => t('logs.detail.clientPayload')}
                />
                <PayloadSection
                  key={`kiro-${data.id}`}
                  logId={data.id}
                  kind="kiro"
                  size={data.payloads.kiro}
                  mode={payloadMode}
                  blobs={data.blobs}
                  inlineText={data.inlinePayloads?.kiro}
                  title={() => {
                    const lane = data.lane?.trim()
                    return t(
                      lane === 'codex'
                        ? 'logs.detail.codexPayload'
                        : lane === 'kilo'
                          ? 'logs.detail.kiloPayload'
                          : 'logs.detail.kiroPayload',
                    )
                  }}
                />
                {/* 模型回复 / 失败时客户端实收的错误体(旧日志无此字段) */}
                {(data.payloads.response?.bytes ?? 0) > 0 && (
                  <PayloadSection
                    key={`response-${data.id}`}
                    logId={data.id}
                    kind="response"
                    size={data.payloads.response}
                    mode={payloadMode}
                    blobs={data.blobs}
                    inlineText={data.inlinePayloads?.response}
                    title={(text) =>
                      text !== undefined && clientErrorMessage(text) !== null
                        ? t('logs.detail.clientError')
                        : t('logs.detail.responsePayload')
                    }
                  />
                )}
              </>
            )}
          </div>
        </div>
      )}
    </Modal>
  )
}

export default function RequestLogsPage() {
  const { t } = useI18n()

  const [successFilter, setSuccessFilter] = useState<LogsSuccessFilter>('all')
  const [timeRange, setTimeRange] = useState<LogsTimeRange>(7)
  const [laneFilter, setLaneFilter] = useState<string>('')
  const [accountInput, setAccountInput] = useState('')
  const [modelInput, setModelInput] = useState('')
  const [accountFilter, setAccountFilter] = useState<string | undefined>(undefined)
  const [modelFilter, setModelFilter] = useState<string | undefined>(undefined)
  const [selectedId, setSelectedId] = useState<number | null>(null)
  const [page, setPage] = useState(1)

  const filter = useMemo(
    () => ({
      success: successFilter,
      timeRange,
      ...(laneFilter ? { lane: laneFilter } : {}),
      ...(accountFilter ? { account: accountFilter } : {}),
      ...(modelFilter ? { model: modelFilter } : {}),
    }),
    [successFilter, timeRange, laneFilter, accountFilter, modelFilter],
  )

  const { data, isPending, isError, error, refetch } = useLogs(filter, page)
  const rows = data?.items ?? []
  const total = data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / (data?.page_size || 50)))
  const currentPage = Math.min(page, totalPages)

  // 结果集缩小（如旧日志淘汰）导致页码越界时自动钳回末页，避免停在空页。
  useEffect(() => {
    if (data && page > totalPages) {
      setPage(totalPages)
    }
  }, [data, page, totalPages])

  const successOptions = [
    { value: 'all' as LogsSuccessFilter, label: t('logs.filter.success.all') },
    { value: 'ok' as LogsSuccessFilter, label: t('logs.filter.success.ok') },
    { value: 'fail' as LogsSuccessFilter, label: t('logs.filter.success.fail') },
  ]

  const timeOptions = [
    { value: 7 as LogsTimeRange, label: t('range.7d') },
    { value: 30 as LogsTimeRange, label: t('range.30d') },
    { value: 'all' as LogsTimeRange, label: t('range.all') },
  ]

  const handleSuccessFilterChange = (next: LogsSuccessFilter) => {
    setSuccessFilter(next)
    setPage(1)
  }

  const handleTimeRangeChange = (next: LogsTimeRange) => {
    setTimeRange(next)
    setPage(1)
  }

  const handleLaneFilterChange = (next: string) => {
    setLaneFilter(next)
    setPage(1)
  }

  const applyAccountFilter = () => {
    const trimmed = accountInput.trim() || undefined
    if (trimmed !== accountFilter) {
      setAccountFilter(trimmed)
      setPage(1)
    }
  }

  const applyModelFilter = () => {
    const trimmed = modelInput.trim() || undefined
    if (trimmed !== modelFilter) {
      setModelFilter(trimmed)
      setPage(1)
    }
  }

  const columns: ResponsiveColumn<RequestLogRow>[] = [
    { id: 'time', label: t('logs.col.time'), render: (row) => <span className="text-xs text-muted-foreground">{formatTime(row.created_at)}</span> },
    { id: 'status', label: t('logs.col.status'), priority: 'desktop', render: (row) => <StatusBadge row={row} /> },
    { id: 'model', label: t('logs.col.model'), priority: 'primary', className: 'max-w-[200px] truncate font-mono text-xs', render: (row) => <span className="font-mono text-xs">{row.model}</span> },
    { id: 'endpoint', label: t('logs.col.endpoint'), render: (row) => <span className="text-xs">{endpointPath(row)}{row.stream ? ' · 流式' : ''}</span> },
    {
      id: 'account',
      label: t('logs.col.account'),
      className: 'font-mono text-xs',
      render: (row) => (
        <span className="inline-flex flex-wrap items-center gap-1.5">
          <span className="font-mono text-xs">{row.account_id}</span>
          <LaneBadge lane={row.lane} />
          <ServiceTierBadge serviceTier={row.service_tier} />
        </span>
      ),
    },
    { id: 'duration', label: t('logs.col.duration'), right: true, render: (row) => <span className="text-xs">{formatDuration(row.duration_ms)}{row.ttfb_ms !== null && <span className="block text-muted-foreground">TTFB {formatDuration(row.ttfb_ms)}</span>}</span> },
    { id: 'input', label: t('logs.col.input'), right: true, render: (row) => <span className="font-mono text-xs">{formatInt(row.input_tokens)}<span className="block font-sans text-xs text-muted-foreground">{ratioPct(row.input_tokens, contextWindow(row.model), 1)}</span></span> },
    { id: 'output', label: t('logs.col.output'), right: true, render: (row) => <span className="font-mono text-xs">{formatInt(row.output_tokens)}</span> },
    { id: 'real', label: t('logs.col.real'), right: true, render: (row) => <span className="font-mono text-xs"><CacheHit row={row} subBlock /></span> },
    { id: 'reported', label: t('logs.col.reported'), right: true, render: (row) => <span className="font-mono text-xs text-muted-foreground">{formatInt(row.cache_read_tokens)}</span> },
    { id: 'credit', label: t('logs.col.credit'), right: true, render: (row) => <span className="font-mono text-xs font-semibold">{formatCredit(row.metering_credit)}</span> },
  ]

  return (
    <div className="space-y-6">
      {/* Page hero */}
      <header className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <p className="eyebrow">{t('logs.eyebrow')}</p>
          <h1 className="mt-2 font-display text-4xl font-black tracking-[-0.04em]">
            {t('logs.title')}
          </h1>
          <p className="mt-2 text-sm text-muted-foreground">{t('logs.subtitle')}</p>
        </div>
        <Button
          variant="outline"
          size="sm"
          onClick={() => void refetch()}
          className="flex items-center gap-1.5"
        >
          <RefreshCw className="h-3.5 w-3.5" />
          {t('logs.refresh')}
        </Button>
      </header>

      {/* Filter bar */}
      <Card className="flex flex-wrap items-center gap-3 px-4 py-3">
        <Segment options={successOptions} value={successFilter} onChange={handleSuccessFilterChange} />
        <Segment options={timeOptions} value={timeRange} onChange={handleTimeRangeChange} />
        <Select
          value={laneFilter}
          onChange={(e) => handleLaneFilterChange(e.target.value)}
          aria-label={t('logs.filter.lane')}
          className="min-w-[130px]"
        >
          <option value="">{t('logs.filter.lane.all')}</option>
          <option value="google-plan">Ultra 3P</option>
          <option value="agy">AGY</option>
          <option value="claude-dario">Claude</option>
          <option value="kiro">Kiro</option>
          <option value="codex">Codex</option>
          <option value="kilo">Kilo</option>
          <option value="cursor">Cursor</option>
        </Select>
        <input
          type="text"
          value={accountInput}
          onChange={(e) => setAccountInput(e.target.value)}
          onBlur={applyAccountFilter}
          onKeyDown={(e) => e.key === 'Enter' && applyAccountFilter()}
          placeholder={t('logs.filter.account')}
          className="rounded-2xl border bg-input px-3 py-1.5 text-sm focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/40"
        />
        <input
          type="text"
          value={modelInput}
          onChange={(e) => setModelInput(e.target.value)}
          onBlur={applyModelFilter}
          onKeyDown={(e) => e.key === 'Enter' && applyModelFilter()}
          placeholder={t('logs.filter.model')}
          className="rounded-2xl border bg-input px-3 py-1.5 text-sm focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/40"
        />
      </Card>

      {isError && <ErrorNote error={error} />}

      {/* Logs table */}
      <Card className="overflow-hidden">
        <ResponsiveTable
          rows={rows}
          columns={columns}
          rowKey={(row) => String(row.id)}
          loading={isPending}
          empty={t('logs.empty')}
          onRowClick={(row) => setSelectedId(row.id)}
          mobileStatus={(row) => <StatusBadge row={row} />}
          rowClassName={(row) => cn(
            (isClassifierBlocked(row)) && 'bg-rose-50 hover:bg-rose-100 dark:bg-rose-500/10 dark:hover:bg-rose-500/15',
            (isBatchBlocked(row) || isRefusalRepeat(row) || userGuardLabel(row) !== null) && 'bg-amber-50 hover:bg-amber-100 dark:bg-amber-500/10 dark:hover:bg-amber-500/15',
          )}
        />
      </Card>

      {/* Pagination */}
      {total > 0 && (
        <div className="flex items-center justify-between text-xs text-muted-foreground">
          <span>{t('logs.page.total', { total, page: currentPage, totalPages })}</span>
          <div className="flex items-center gap-2">
            <Button
              variant="outline"
              size="sm"
              disabled={currentPage <= 1}
              onClick={() => setPage(Math.max(1, currentPage - 1))}
              className="flex items-center gap-1"
            >
              <ChevronLeft className="h-3.5 w-3.5" />
              {t('logs.page.prev')}
            </Button>
            <Button
              variant="outline"
              size="sm"
              disabled={currentPage >= totalPages}
              onClick={() => setPage(Math.min(totalPages, currentPage + 1))}
              className="flex items-center gap-1"
            >
              {t('logs.page.next')}
              <ChevronRight className="h-3.5 w-3.5" />
            </Button>
          </div>
        </div>
      )}

      {/* Detail modal */}
      <LogDetailModal id={selectedId} onClose={() => setSelectedId(null)} />
    </div>
  )
}
