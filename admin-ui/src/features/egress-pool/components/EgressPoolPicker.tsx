import { useEffect, useMemo, useState } from 'react'
import {
  AlertTriangle,
  Check,
  ChevronLeft,
  ChevronRight,
  Flag,
  Globe2,
  Loader2,
  PanelRightClose,
  PanelRightOpen,
  RefreshCw,
  RotateCcw,
  Search,
  X,
} from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { extractErrorMessage } from '@/lib/api'
import { useI18n, type I18nKey } from '@/lib/i18n'
import { cn } from '@/lib/utils'

import { useEgressPoolProxies, useReportEgressProxyTaint } from '../hooks'
import type { AccountEgressGeo, EgressPoolProxyItem } from '../types'

type TranslateFn = (key: I18nKey, vars?: Record<string, string | number>) => string

export function ipTypeLabel(ipType: string | null | undefined, t: TranslateFn): string {
  switch ((ipType ?? '').toLowerCase()) {
    case 'residential':
      return t('egressPool.ipType.residential')
    case 'isp':
      return t('egressPool.ipType.isp')
    case 'mobile':
      return t('egressPool.ipType.mobile')
    case 'datacenter':
      return t('egressPool.ipType.datacenter')
    default:
      return t('egressPool.ipType.unknown')
  }
}

export function stabilityLabel(stability: string | null | undefined, t: TranslateFn): string {
  return (stability ?? '').toLowerCase() === 'rotating'
    ? t('egressPool.stability.rotating')
    : t('egressPool.stability.static')
}

export function formatEgressGeoShort(
  geo: AccountEgressGeo | null | undefined,
  t: TranslateFn,
): string | null {
  if (!geo) return null
  const cc = geo.country_code?.trim().toUpperCase()
  const typeText = ipTypeLabel(geo.ip_type, t)
  if (cc) return `${cc} · ${typeText}`
  return typeText
}

export function formatEgressGeoTooltip(geo: AccountEgressGeo | null | undefined): string {
  if (!geo) return ''
  const parts: string[] = []
  const loc = [geo.country_code, geo.region, geo.city].filter(Boolean).join(' / ')
  if (loc) parts.push(loc)
  if (geo.exit_ip) parts.push(`IP: ${geo.exit_ip}`)
  if (geo.isp) parts.push(`ISP: ${geo.isp}`)
  if (geo.iana_timezone) parts.push(`TZ: ${geo.iana_timezone}`)
  if (typeof geo.risk_score === 'number') parts.push(`Risk: ${geo.risk_score}`)
  return parts.join(' · ')
}

function supportsProtocol(proxy: EgressPoolProxyItem, requiredProtocol?: 'http'): boolean {
  if (requiredProtocol === undefined) return true
  return proxy.supported_protocols.some((p) => {
    const lower = p.toLowerCase()
    return lower === 'http' || lower === 'https'
  })
}

export type EgressDirectLabelMode = 'direct' | 'clear' | 'clearGp'

export interface EgressPoolTriggerCardProps {
  /** 当前已选中的代理节点 ID；null 表示未选中代理池节点。 */
  selectedProxyId: string | null
  /** 是否选中「直连 / 清除代理」选项。 */
  directSelected?: boolean
  /** 侧边面板当前是否展开。 */
  panelOpen: boolean
  /** 禁用交互（如选择了子机或 AGY 主通道 H2 锁定时）。 */
  disabled?: boolean
  /** 直连 / 清除按钮文案风格。 */
  directLabelMode?: EgressDirectLabelMode
  /** 是否允许选择直连 / 清除。 */
  allowDirect?: boolean
  /** 当代理列表尚未加载或节点不在列表中时，用于回显账号已存的地理画像。 */
  fallbackGeo?: AccountEgressGeo | null
  /** 可选自定义节点列表（单测用）。 */
  proxiesOverride?: EgressPoolProxyItem[]
  /** 展开 / 收起侧边代理池管理面板。 */
  onTogglePanel: () => void
  /** 快捷选择直连 / 清除代理。 */
  onSelectDirect?: () => void
  /** 测试标识前缀。 */
  testIdPrefix?: string
}

/**
 * 表单内紧凑代理选择卡片：展示当前已选节点摘要，一键在主弹窗右侧展开「代理池管理面板」。
 */
export function EgressPoolTriggerCard({
  selectedProxyId,
  directSelected = false,
  panelOpen,
  disabled = false,
  directLabelMode = 'direct',
  allowDirect = true,
  fallbackGeo,
  proxiesOverride,
  onTogglePanel,
  onSelectDirect,
  testIdPrefix = 'egress-pool',
}: EgressPoolTriggerCardProps) {
  const { t } = useI18n()
  const proxiesQuery = useEgressPoolProxies(proxiesOverride === undefined)
  const items = proxiesOverride ?? proxiesQuery.data?.items ?? []

  const selectedProxy = useMemo(
    () => (selectedProxyId ? items.find((p) => p.id === selectedProxyId) ?? null : null),
    [items, selectedProxyId],
  )

  const directText =
    directLabelMode === 'clearGp'
      ? t('egressPool.directClearGpOption')
      : directLabelMode === 'clear'
        ? t('egressPool.directClearOption')
        : t('egressPool.directOption')

  return (
    <div
      data-testid={`${testIdPrefix}-trigger`}
      className={cn(
        'space-y-2 rounded-2xl border bg-background/50 p-3 transition-colors',
        panelOpen && 'border-primary/60 ring-1 ring-primary/30',
        disabled && 'opacity-55',
      )}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="min-w-0 flex-1 space-y-1">
          {selectedProxy ? (
            <>
              <div className="flex flex-wrap items-center gap-1.5">
                <span className="inline-flex items-center gap-1 text-xs font-semibold text-foreground">
                  <Globe2 className="h-3.5 w-3.5 shrink-0 text-primary" />
                  {selectedProxy.geo.country_code?.toUpperCase() || '??'}
                  {selectedProxy.geo.city ? ` · ${selectedProxy.geo.city}` : ''}
                </span>
                <Badge variant="muted">{ipTypeLabel(selectedProxy.ip_type, t)}</Badge>
                <Badge variant="muted">{stabilityLabel(selectedProxy.stability, t)}</Badge>
                {typeof selectedProxy.risk_score === 'number' && (
                  <Badge
                    variant={
                      selectedProxy.risk_score >= 60
                        ? 'destructive'
                        : selectedProxy.risk_score >= 30
                          ? 'warning'
                          : 'success'
                    }
                  >
                    {t('egressPool.risk', { score: selectedProxy.risk_score })}
                  </Badge>
                )}
              </div>
              <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-muted-foreground">
                <code className="font-mono text-foreground/90">
                  {selectedProxy.exit_ip ?? `${selectedProxy.host}:${selectedProxy.port}`}
                </code>
                {selectedProxy.label && <span className="truncate">{selectedProxy.label}</span>}
                <span className="tabular-nums">
                  {selectedProxy.max_leases > 0
                    ? t('egressPool.leases', {
                        used: selectedProxy.active_leases_count,
                        max: selectedProxy.max_leases,
                      })
                    : t('egressPool.leasesUnlimited', {
                        used: selectedProxy.active_leases_count,
                      })}
                </span>
                {typeof selectedProxy.latency_ms === 'number' && (
                  <span className="font-mono tabular-nums">{selectedProxy.latency_ms}ms</span>
                )}
              </div>
            </>
          ) : selectedProxyId ? (
            <div className="flex flex-wrap items-center gap-1.5 text-xs">
              <Globe2 className="h-3.5 w-3.5 shrink-0 text-primary" />
              {fallbackGeo && (
                <Badge variant="muted" title={formatEgressGeoTooltip(fallbackGeo)}>
                  {formatEgressGeoShort(fallbackGeo, t)}
                </Badge>
              )}
              <code className="font-mono text-foreground/90">
                {fallbackGeo?.exit_ip ?? selectedProxyId}
              </code>
            </div>
          ) : directSelected ? (
            <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
              <Check className="h-3.5 w-3.5 shrink-0 text-primary" />
              <span>{directText}</span>
            </div>
          ) : (
            <p className="text-xs text-muted-foreground">{t('egressPool.notSelected')}</p>
          )}
        </div>

        <div className="flex shrink-0 flex-wrap items-center gap-1.5">
          {allowDirect && onSelectDirect && !directSelected && (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              data-testid={`${testIdPrefix}-quick-direct`}
              disabled={disabled}
              onClick={onSelectDirect}
            >
              {directLabelMode === 'direct' ? t('accounts.egress.direct') : t('accounts.field.proxyClear')}
            </Button>
          )}
          <Button
            type="button"
            variant={panelOpen ? 'primary' : 'outline'}
            size="sm"
            data-testid={`${testIdPrefix}-open-panel`}
            disabled={disabled}
            onClick={onTogglePanel}
          >
            {panelOpen ? (
              <PanelRightClose className="h-3.5 w-3.5" />
            ) : (
              <PanelRightOpen className="h-3.5 w-3.5" />
            )}
            {panelOpen ? t('egressPool.closePanel') : t('egressPool.openPanel')}
          </Button>
        </div>
      </div>

      <p className="text-[11px] text-muted-foreground">{t('egressPool.manualHint')}</p>
    </div>
  )
}

type AvailabilityFilter = 'all' | 'selectable' | 'idle' | 'bound' | 'unavailable'
type SortOption = 'recommended' | 'leases_asc' | 'latency_asc' | 'risk_asc'

export interface EgressPoolPickerProps {
  /** 当前已选中的代理节点 ID；null 表示未选中代理池节点。 */
  selectedProxyId: string | null
  /** 是否选中「直连 / 清除代理」选项。 */
  directSelected?: boolean
  /** 禁用交互（如选择了子机时）。 */
  disabled?: boolean
  /** 仅显示直连选项的文案风格（新建=直连；编辑=清除主代理；编辑 3P=清除独立代理回落宿主）。 */
  directLabelMode?: EgressDirectLabelMode
  /** 是否允许点击选择直连。 */
  allowDirect?: boolean
  /** 渠道要求特定代理协议时（如 codex / claude-dario / quick 仅支持 HTTP(S)），禁选不兼容节点。 */
  requiredProtocol?: 'http'
  /** 是否展示「标污点」快捷按钮（常用于编辑账号弹窗）。 */
  showTaintAction?: boolean
  /** 标污点表单预填的 provider。 */
  defaultProvider?: string
  /** 可选额外过滤（如仅展示某节点列表；不传则内部走 useEgressPoolProxies）。 */
  proxiesOverride?: EgressPoolProxyItem[]
  /** 侧边面板标题（仅侧边面板模式展示）。 */
  title?: string
  /** 关闭侧边面板回调（提供时渲染侧边面板头尾关闭/完成按钮）。 */
  onClose?: () => void
  /** 选择特定代理节点回调。 */
  onSelectProxy: (proxyId: string) => void
  /** 选择直连 / 清除代理回调。 */
  onSelectDirect?: () => void
  /** 可选测试标识前缀。 */
  testIdPrefix?: string
  /** 每页条数初始值（默认 20，方便几百个节点流畅翻页）。 */
  initialPageSize?: number
}

/**
 * 代理池管理式浏览与选择面板（支持搜索、国家/IP类型/状态筛选、多维排序、分页与内联标污点）。
 * 既可作为 `Modal` 的 `sidePanel` 在右侧展开，也可独立挂载测试。
 */
export function EgressPoolSidePanel({
  selectedProxyId,
  directSelected = false,
  disabled = false,
  directLabelMode = 'direct',
  allowDirect = true,
  requiredProtocol,
  showTaintAction = false,
  defaultProvider = '',
  proxiesOverride,
  title,
  onClose,
  onSelectProxy,
  onSelectDirect,
  testIdPrefix = 'egress-pool',
  initialPageSize = 20,
}: EgressPoolPickerProps) {
  const { t } = useI18n()
  const proxiesQuery = useEgressPoolProxies(proxiesOverride === undefined)
  const taintMutation = useReportEgressProxyTaint()

  const [search, setSearch] = useState('')
  const [countryFilter, setCountryFilter] = useState('all')
  const [ipTypeFilter, setIpTypeFilter] = useState('all')
  const [availFilter, setAvailFilter] = useState<AvailabilityFilter>('all')
  const [sortBy, setSortBy] = useState<SortOption>('recommended')
  const [page, setPage] = useState(1)
  const [pageSize, setPageSize] = useState(initialPageSize)

  const [taintProxyId, setTaintProxyId] = useState<string | null>(null)
  const [taintProvider, setTaintProvider] = useState(defaultProvider)
  const [taintSeverity, setTaintSeverity] = useState<'soft' | 'hard'>('soft')
  const [taintReason, setTaintReason] = useState('')
  const [taintFeedback, setTaintFeedback] = useState<{
    proxyId: string
    kind: 'ok' | 'err'
    text: string
  } | null>(null)

  const items = proxiesOverride ?? proxiesQuery.data?.items ?? []

  // 动态汇总国家与 IP 类型选项（按数量降序，方便百级节点快速定位）
  const countryOptions = useMemo(() => {
    const counts = new Map<string, number>()
    for (const item of items) {
      const cc = item.geo.country_code?.trim().toUpperCase() || '??'
      counts.set(cc, (counts.get(cc) ?? 0) + 1)
    }
    return [...counts.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
  }, [items])

  const ipTypeOptions = useMemo(() => {
    const counts = new Map<string, number>()
    for (const item of items) {
      const k = (item.ip_type || 'unknown').toLowerCase()
      counts.set(k, (counts.get(k) ?? 0) + 1)
    }
    return [...counts.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
  }, [items])

  const hasActiveFilters =
    search.trim() !== '' ||
    countryFilter !== 'all' ||
    ipTypeFilter !== 'all' ||
    availFilter !== 'all' ||
    sortBy !== 'recommended'

  const resetFilters = () => {
    setSearch('')
    setCountryFilter('all')
    setIpTypeFilter('all')
    setAvailFilter('all')
    setSortBy('recommended')
    setPage(1)
  }

  useEffect(() => {
    setPage(1)
  }, [search, countryFilter, ipTypeFilter, availFilter, sortBy, pageSize])

  const isProxySelectable = (item: EgressPoolProxyItem) => {
    const selected = selectedProxyId === item.id
    const inactive = item.status !== 'active'
    const full = item.max_leases > 0 && item.active_leases_count >= item.max_leases && !selected
    const protoOk = supportsProtocol(item, requiredProtocol)
    return !inactive && !full && protoOk
  }

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase()
    const list = items.filter((item) => {
      if (countryFilter !== 'all') {
        const cc = item.geo.country_code?.trim().toUpperCase() || '??'
        if (cc !== countryFilter) return false
      }
      if (ipTypeFilter !== 'all') {
        if ((item.ip_type || 'unknown').toLowerCase() !== ipTypeFilter) return false
      }
      if (availFilter !== 'all') {
        const selectable = isProxySelectable(item)
        if (availFilter === 'selectable' && !selectable) return false
        if (availFilter === 'idle' && (!selectable || item.active_leases_count > 0)) return false
        if (availFilter === 'bound' && item.bound_accounts.length === 0) return false
        if (availFilter === 'unavailable' && selectable) return false
      }
      if (q !== '') {
        const hay = [
          item.id,
          item.label ?? '',
          item.host,
          String(item.port),
          item.exit_ip ?? '',
          item.geo.country_code ?? '',
          item.geo.region ?? '',
          item.geo.city ?? '',
          item.geo.isp ?? '',
          item.geo.asn_org ?? '',
          item.ip_type,
          ...item.tags,
          ...item.supported_protocols,
          ...item.bound_accounts.map((b) => `${b.account_id} ${b.provider}`),
        ]
          .join(' ')
          .toLowerCase()
        if (!hay.includes(q)) return false
      }
      return true
    })

    return [...list].sort((a, b) => {
      if (sortBy === 'leases_asc') {
        if (a.active_leases_count !== b.active_leases_count) {
          return a.active_leases_count - b.active_leases_count
        }
        return (a.latency_ms ?? 99999) - (b.latency_ms ?? 99999)
      }
      if (sortBy === 'latency_asc') {
        return (a.latency_ms ?? 99999) - (b.latency_ms ?? 99999)
      }
      if (sortBy === 'risk_asc') {
        const ra = a.risk_score ?? 999
        const rb = b.risk_score ?? 999
        if (ra !== rb) return ra - rb
        return (a.latency_ms ?? 99999) - (b.latency_ms ?? 99999)
      }
      // 默认推荐：已选优先 -> active 在前 -> 协议兼容在前 -> 未满在前 -> 租约数升序 -> 延迟升序
      if (a.id === selectedProxyId) return -1
      if (b.id === selectedProxyId) return 1
      const aActive = a.status === 'active' ? 0 : 1
      const bActive = b.status === 'active' ? 0 : 1
      if (aActive !== bActive) return aActive - bActive
      const aProto = supportsProtocol(a, requiredProtocol) ? 0 : 1
      const bProto = supportsProtocol(b, requiredProtocol) ? 0 : 1
      if (aProto !== bProto) return aProto - bProto
      const aFull = a.max_leases > 0 && a.active_leases_count >= a.max_leases ? 1 : 0
      const bFull = b.max_leases > 0 && b.active_leases_count >= b.max_leases ? 1 : 0
      if (aFull !== bFull) return aFull - bFull
      if (a.active_leases_count !== b.active_leases_count) {
        return a.active_leases_count - b.active_leases_count
      }
      return (a.latency_ms ?? 99999) - (b.latency_ms ?? 99999)
    })
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [items, search, countryFilter, ipTypeFilter, availFilter, sortBy, selectedProxyId, requiredProtocol])

  const totalPages = Math.max(1, Math.ceil(filtered.length / pageSize))
  const currentPage = Math.min(page, totalPages)
  const pagedItems = useMemo(() => {
    const start = (currentPage - 1) * pageSize
    return filtered.slice(start, start + pageSize)
  }, [filtered, currentPage, pageSize])

  const selectedProxy = useMemo(
    () => (selectedProxyId ? items.find((p) => p.id === selectedProxyId) ?? null : null),
    [items, selectedProxyId],
  )

  const openTaintForm = (proxyId: string) => {
    if (taintProxyId === proxyId) {
      setTaintProxyId(null)
      return
    }
    setTaintProxyId(proxyId)
    setTaintProvider(defaultProvider)
    setTaintSeverity('soft')
    setTaintReason('')
    setTaintFeedback(null)
  }

  const handleSubmitTaint = (proxyId: string) => {
    const reason = taintReason.trim()
    if (reason === '' || taintMutation.isPending) return
    setTaintFeedback(null)
    taintMutation.mutate(
      {
        proxyId,
        payload: {
          provider: taintProvider.trim() !== '' ? taintProvider.trim() : null,
          severity: taintSeverity,
          reason,
        },
      },
      {
        onSuccess: () => {
          setTaintProxyId(null)
          setTaintReason('')
          setTaintFeedback({ proxyId, kind: 'ok', text: t('egressPool.taintSuccess') })
        },
        onError: (err) => {
          setTaintFeedback({ proxyId, kind: 'err', text: extractErrorMessage(err) })
        },
      },
    )
  }

  const filterSelectClass =
    'rounded-xl border bg-input px-2.5 py-1.5 text-xs outline-none transition-colors hover:border-border focus:border-primary/60'

  const content = (
    <div
      data-testid={`${testIdPrefix}-picker`}
      className={cn(
        'flex h-full min-h-0 flex-col gap-3',
        disabled && 'pointer-events-none opacity-55',
      )}
    >
      {/* 顶栏：标题 + 总数统计 + 刷新 + 关闭 */}
      <div className="flex shrink-0 items-center justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <h3 className="flex items-center gap-1.5 text-base font-black tracking-[-0.02em]">
            <Globe2 className="h-4 w-4 text-primary" />
            <span>{title ?? t('egressPool.panelTitle')}</span>
          </h3>
          <Badge variant="muted" data-testid={`${testIdPrefix}-count`}>
            {t('egressPool.countSummary', { shown: filtered.length, total: items.length })}
          </Badge>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {proxiesOverride === undefined && (
            <button
              type="button"
              data-testid={`${testIdPrefix}-refresh`}
              title={t('egressPool.refresh')}
              disabled={proxiesQuery.isFetching}
              onClick={() => void proxiesQuery.refetch()}
              className="inline-flex h-7 w-7 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-black/5 hover:text-foreground dark:hover:bg-white/10"
            >
              <RefreshCw className={cn('h-3.5 w-3.5', proxiesQuery.isFetching && 'animate-spin')} />
            </button>
          )}
          {onClose && (
            <button
              type="button"
              data-testid={`${testIdPrefix}-close-panel`}
              title={t('egressPool.closePanel')}
              onClick={onClose}
              className="inline-flex h-7 w-7 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-black/5 hover:text-foreground dark:hover:bg-white/10"
            >
              <X className="h-4 w-4" />
            </button>
          )}
        </div>
      </div>

      {/* 搜索与多维筛选工具条（面向百级以上代理管理） */}
      <div className="shrink-0 space-y-2 rounded-2xl border bg-muted/25 p-2.5">
        <div className="relative">
          <Search className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
          <input
            type="text"
            data-testid={`${testIdPrefix}-search`}
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder={t('egressPool.searchPlaceholder')}
            className="w-full rounded-xl border bg-input py-1.5 pl-8 pr-8 text-xs outline-none placeholder:text-muted-foreground focus:border-primary/60"
          />
          {search !== '' && (
            <button
              type="button"
              onClick={() => setSearch('')}
              className="absolute right-2.5 top-1/2 -translate-y-1/2 text-muted-foreground hover:text-foreground"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          <select
            aria-label={t('egressPool.filterCountryAll')}
            data-testid={`${testIdPrefix}-filter-country`}
            value={countryFilter}
            onChange={(e) => setCountryFilter(e.target.value)}
            className={filterSelectClass}
          >
            <option value="all">{t('egressPool.filterCountryAll')}</option>
            {countryOptions.map(([cc, cnt]) => (
              <option key={cc} value={cc}>
                {cc} ({cnt})
              </option>
            ))}
          </select>

          <select
            aria-label={t('egressPool.filterIpTypeAll')}
            data-testid={`${testIdPrefix}-filter-iptype`}
            value={ipTypeFilter}
            onChange={(e) => setIpTypeFilter(e.target.value)}
            className={filterSelectClass}
          >
            <option value="all">{t('egressPool.filterIpTypeAll')}</option>
            {ipTypeOptions.map(([kind, cnt]) => (
              <option key={kind} value={kind}>
                {ipTypeLabel(kind, t)} ({cnt})
              </option>
            ))}
          </select>

          <select
            aria-label={t('egressPool.filterAvailAll')}
            data-testid={`${testIdPrefix}-filter-avail`}
            value={availFilter}
            onChange={(e) => setAvailFilter(e.target.value as AvailabilityFilter)}
            className={filterSelectClass}
          >
            <option value="all">{t('egressPool.filterAvailAll')}</option>
            <option value="selectable">{t('egressPool.filterAvailSelectable')}</option>
            <option value="idle">{t('egressPool.filterAvailIdle')}</option>
            <option value="bound">{t('egressPool.filterAvailBound')}</option>
            <option value="unavailable">{t('egressPool.filterAvailUnavailable')}</option>
          </select>

          <select
            aria-label={t('egressPool.sortRecommended')}
            data-testid={`${testIdPrefix}-sort`}
            value={sortBy}
            onChange={(e) => setSortBy(e.target.value as SortOption)}
            className={filterSelectClass}
          >
            <option value="recommended">{t('egressPool.sortRecommended')}</option>
            <option value="leases_asc">{t('egressPool.sortLeasesAsc')}</option>
            <option value="latency_asc">{t('egressPool.sortLatencyAsc')}</option>
            <option value="risk_asc">{t('egressPool.sortRiskAsc')}</option>
          </select>

          {hasActiveFilters && (
            <button
              type="button"
              data-testid={`${testIdPrefix}-reset-filters`}
              onClick={resetFilters}
              className="inline-flex items-center gap-1 rounded-xl border border-dashed px-2.5 py-1.5 text-xs text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
            >
              <RotateCcw className="h-3 w-3" />
              {t('egressPool.resetFilters')}
            </button>
          )}
        </div>

        {requiredProtocol === 'http' && (
          <p className="text-[11px] text-amber-700 dark:text-amber-300">
            {t('egressPool.httpOnlyNotice')}
          </p>
        )}
      </div>

      {/* 主体列表区域：占满剩余高度独立滚动 */}
      {proxiesOverride === undefined && proxiesQuery.isPending ? (
        <div className="flex flex-1 items-center justify-center gap-2 rounded-2xl border p-6 text-xs text-muted-foreground">
          <Loader2 className="h-4 w-4 animate-spin" />
          {t('egressPool.loading')}
        </div>
      ) : proxiesOverride === undefined && proxiesQuery.isError ? (
        <div className="rounded-2xl border border-destructive/30 bg-destructive/10 p-4 text-xs text-destructive">
          {extractErrorMessage(proxiesQuery.error)}
        </div>
      ) : (
        <div className="min-h-0 flex-1 space-y-2 overflow-y-auto pr-1">
          {allowDirect && onSelectDirect && (
            <button
              type="button"
              data-testid={`${testIdPrefix}-direct`}
              aria-pressed={directSelected}
              disabled={disabled}
              onClick={onSelectDirect}
              className={cn(
                'flex w-full items-center justify-between gap-2 rounded-xl border px-3 py-2 text-left text-xs transition-colors',
                directSelected
                  ? 'border-primary bg-primary/10 text-foreground ring-1 ring-primary/40'
                  : 'border-border/60 bg-background/50 hover:bg-muted/70 text-muted-foreground',
              )}
            >
              <span className="font-medium">
                {directLabelMode === 'clearGp'
                  ? t('egressPool.directClearGpOption')
                  : directLabelMode === 'clear'
                    ? t('egressPool.directClearOption')
                    : t('egressPool.directOption')}
              </span>
              {directSelected && <Check className="h-3.5 w-3.5 shrink-0 text-primary" />}
            </button>
          )}

          {pagedItems.length === 0 ? (
            <div className="flex flex-col items-center justify-center gap-2 rounded-2xl border border-dashed px-4 py-10 text-center text-xs text-muted-foreground">
              <p>{items.length === 0 ? t('egressPool.empty') : t('egressPool.noMatches')}</p>
              {hasActiveFilters && (
                <Button type="button" variant="outline" size="sm" onClick={resetFilters}>
                  {t('egressPool.resetFilters')}
                </Button>
              )}
            </div>
          ) : (
            <div data-testid={`${testIdPrefix}-list`} className="space-y-1.5">
              {pagedItems.map((proxy) => {
                const selected = selectedProxyId === proxy.id
                const inactive = proxy.status !== 'active'
                const full = proxy.max_leases > 0 && proxy.active_leases_count >= proxy.max_leases && !selected
                const protocolUnsupported = !supportsProtocol(proxy, requiredProtocol)
                const unselectable = disabled || inactive || full || protocolUnsupported
                const cc = proxy.geo.country_code?.toUpperCase() || '??'
                const city = proxy.geo.city ? ` · ${proxy.geo.city}` : ''
                const providerChips = Object.entries(proxy.active_lease_providers ?? {})
                const boundTitle = proxy.bound_accounts
                  .map((b) => `${b.account_id} (${b.provider}${b.disabled ? ', off' : ''})`)
                  .join('\n')
                const boundPreview = proxy.bound_accounts
                  .slice(0, 3)
                  .map((b) => b.account_id)
                  .join(', ')
                const taintOpen = showTaintAction && taintProxyId === proxy.id

                return (
                  <div
                    key={proxy.id}
                    data-testid={`${testIdPrefix}-item-${proxy.id}`}
                    className={cn(
                      'rounded-xl border transition-colors',
                      selected
                        ? 'border-primary bg-primary/10 ring-1 ring-primary/40'
                        : 'border-border/60 bg-background/50 hover:border-border',
                      (inactive || protocolUnsupported) && 'opacity-60',
                    )}
                  >
                    <div className="flex flex-col gap-2 p-2.5 sm:flex-row sm:items-center sm:justify-between">
                      {/* 左侧信息区：地区、类型、IP、ISP、绑定账号、污点 */}
                      <div className="min-w-0 flex-1 space-y-1">
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="inline-flex items-center gap-1 text-xs font-semibold text-foreground">
                            <Globe2 className="h-3.5 w-3.5 shrink-0 text-primary" />
                            {cc}
                            {city}
                          </span>
                          <Badge variant="muted">{ipTypeLabel(proxy.ip_type, t)}</Badge>
                          <Badge variant="muted">{stabilityLabel(proxy.stability, t)}</Badge>
                          {proxy.supported_protocols.map((proto) => (
                            <span
                              key={proto}
                              className="rounded bg-muted px-1.5 py-0.5 font-mono text-[10px] uppercase text-muted-foreground"
                            >
                              {proto}
                            </span>
                          ))}
                          {typeof proxy.risk_score === 'number' && (
                            <Badge
                              variant={
                                proxy.risk_score >= 60
                                  ? 'destructive'
                                  : proxy.risk_score >= 30
                                    ? 'warning'
                                    : 'success'
                              }
                            >
                              {t('egressPool.risk', { score: proxy.risk_score })}
                            </Badge>
                          )}
                          {typeof proxy.latency_ms === 'number' && (
                            <span className="font-mono text-xs tabular-nums text-muted-foreground">
                              {proxy.latency_ms}ms
                            </span>
                          )}
                          {inactive && (
                            <Badge variant="destructive">
                              {t('egressPool.inactive', { status: proxy.status })}
                            </Badge>
                          )}
                          {full && !inactive && (
                            <Badge variant="warning">{t('egressPool.full')}</Badge>
                          )}
                          {protocolUnsupported && !inactive && (
                            <Badge variant="warning">{t('egressPool.httpOnlyUnsupported')}</Badge>
                          )}
                        </div>

                        <div className="flex flex-wrap items-center gap-x-2.5 gap-y-0.5 text-xs text-muted-foreground">
                          <code className="rounded bg-muted/60 px-1.5 py-0.5 font-mono text-foreground/90">
                            {proxy.exit_ip ?? `${proxy.host}:${proxy.port}`}
                          </code>
                          {proxy.geo.isp && <span className="truncate">{proxy.geo.isp}</span>}
                          {proxy.label && (
                            <span className="rounded border px-1.5 py-0.5 text-[11px] text-foreground/80">
                              {proxy.label}
                            </span>
                          )}
                          {proxy.tags.map((tag) => (
                            <span
                              key={tag}
                              className="rounded bg-primary/10 px-1.5 py-0.5 text-[10px] text-primary"
                            >
                              #{tag}
                            </span>
                          ))}
                        </div>

                        {(proxy.bound_accounts.length > 0 || proxy.active_taints.length > 0) && (
                          <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[11px] text-muted-foreground">
                            {proxy.bound_accounts.length > 0 && (
                              <span className="truncate" title={boundTitle}>
                                {t('egressPool.boundCount', { n: proxy.bound_accounts.length })}:{' '}
                                <code className="font-mono text-foreground/80">
                                  {boundPreview}
                                  {proxy.bound_accounts.length > 3 ? '…' : ''}
                                </code>
                              </span>
                            )}
                            {proxy.active_taints.map((taint) => (
                              <span
                                key={taint.id}
                                className="inline-flex items-center gap-1 rounded-md bg-amber-500/15 px-1.5 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300"
                              >
                                <AlertTriangle className="h-3 w-3 shrink-0" />
                                {taint.provider ?? 'global'}: {taint.reason}
                              </span>
                            ))}
                          </div>
                        )}
                      </div>

                      {/* 右侧状态与操作区：租约数 + 渠道芯片 + 标污点 + 选用按钮 */}
                      <div className="flex shrink-0 flex-wrap items-center gap-2 sm:justify-end">
                        <div className="flex flex-col items-end gap-0.5">
                          <span
                            className="text-xs font-medium tabular-nums text-foreground"
                            title={boundTitle || undefined}
                          >
                            {proxy.max_leases > 0
                              ? t('egressPool.leases', {
                                  used: proxy.active_leases_count,
                                  max: proxy.max_leases,
                                })
                              : t('egressPool.leasesUnlimited', {
                                  used: proxy.active_leases_count,
                                })}
                          </span>
                          {providerChips.length > 0 && (
                            <div className="flex flex-wrap justify-end gap-1">
                              {providerChips.map(([prov, cnt]) => (
                                <span
                                  key={prov}
                                  className="rounded bg-muted px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground"
                                >
                                  {prov}×{cnt}
                                </span>
                              ))}
                            </div>
                          )}
                        </div>

                        {showTaintAction && (
                          <button
                            type="button"
                            data-testid={`${testIdPrefix}-taint-btn-${proxy.id}`}
                            onClick={() => openTaintForm(proxy.id)}
                            title={t('egressPool.taintBtn')}
                            className="inline-flex items-center gap-1 rounded-lg border px-2 py-1 text-xs text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
                          >
                            <Flag className="h-3 w-3" />
                            {t('egressPool.taintBtn')}
                          </button>
                        )}

                        <Button
                          type="button"
                          size="sm"
                          variant={selected ? 'primary' : 'outline'}
                          data-testid={`${testIdPrefix}-select-${proxy.id}`}
                          aria-pressed={selected}
                          disabled={unselectable}
                          onClick={() => onSelectProxy(proxy.id)}
                        >
                          {selected && <Check className="h-3.5 w-3.5" />}
                          {selected ? t('egressPool.selectedAction') : t('egressPool.selectAction')}
                        </Button>
                      </div>
                    </div>

                    {taintFeedback?.proxyId === proxy.id && (
                      <p
                        className={cn(
                          'px-3 pb-2 text-xs',
                          taintFeedback.kind === 'ok'
                            ? 'text-emerald-600 dark:text-emerald-400'
                            : 'text-destructive',
                        )}
                      >
                        {taintFeedback.text}
                      </p>
                    )}

                    {taintOpen && (
                      <div
                        data-testid={`${testIdPrefix}-taint-form-${proxy.id}`}
                        className="space-y-2 border-t border-border/60 bg-muted/30 p-3 text-xs"
                      >
                        <div className="flex flex-wrap items-center gap-2">
                          <input
                            type="text"
                            value={taintProvider}
                            onChange={(e) => setTaintProvider(e.target.value)}
                            placeholder={t('egressPool.taintProviderPlaceholder')}
                            className="min-w-[9rem] flex-1 rounded-lg border bg-input px-2.5 py-1.5 text-xs outline-none"
                          />
                          <select
                            value={taintSeverity}
                            onChange={(e) => setTaintSeverity(e.target.value as 'soft' | 'hard')}
                            className="rounded-lg border bg-input px-2.5 py-1.5 text-xs outline-none"
                          >
                            <option value="soft">{t('egressPool.taintSoft')}</option>
                            <option value="hard">{t('egressPool.taintHard')}</option>
                          </select>
                        </div>
                        <div className="flex items-center gap-2">
                          <input
                            type="text"
                            value={taintReason}
                            onChange={(e) => setTaintReason(e.target.value)}
                            placeholder={t('egressPool.taintReasonPlaceholder')}
                            className="min-w-0 flex-1 rounded-lg border bg-input px-2.5 py-1.5 text-xs outline-none"
                          />
                          <Button
                            type="button"
                            size="sm"
                            disabled={taintReason.trim() === '' || taintMutation.isPending}
                            onClick={() => handleSubmitTaint(proxy.id)}
                          >
                            {taintMutation.isPending && <Loader2 className="h-3 w-3 animate-spin" />}
                            {t('egressPool.taintSubmit')}
                          </Button>
                        </div>
                      </div>
                    )}
                  </div>
                )
              })}
            </div>
          )}
        </div>
      )}

      {/* 底栏：分页控件 + 当前已选摘要 + 完成按钮 */}
      <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-t pt-2.5 text-xs">
        <div className="flex flex-wrap items-center gap-2 text-muted-foreground">
          {filtered.length > 20 ? (
            <>
              <select
                aria-label="page-size"
                data-testid={`${testIdPrefix}-page-size`}
                value={pageSize}
                onChange={(e) => setPageSize(Number(e.target.value))}
                className="rounded-lg border bg-input px-2 py-1 text-xs outline-none"
              >
                {[20, 50, 100].map((n) => (
                  <option key={n} value={n}>
                    {t('egressPool.perPage', { n })}
                  </option>
                ))}
              </select>
              <div className="inline-flex items-center gap-1">
                <button
                  type="button"
                  data-testid={`${testIdPrefix}-page-prev`}
                  disabled={currentPage <= 1}
                  onClick={() => setPage((p) => Math.max(1, p - 1))}
                  className="inline-flex h-7 w-7 items-center justify-center rounded-lg border disabled:opacity-40"
                >
                  <ChevronLeft className="h-3.5 w-3.5" />
                </button>
                <span data-testid={`${testIdPrefix}-page-info`} className="px-1 tabular-nums">
                  {t('egressPool.pageInfo', { page: currentPage, pages: totalPages })}
                </span>
                <button
                  type="button"
                  data-testid={`${testIdPrefix}-page-next`}
                  disabled={currentPage >= totalPages}
                  onClick={() => setPage((p) => Math.min(totalPages, p + 1))}
                  className="inline-flex h-7 w-7 items-center justify-center rounded-lg border disabled:opacity-40"
                >
                  <ChevronRight className="h-3.5 w-3.5" />
                </button>
              </div>
            </>
          ) : (
            <span>
              {selectedProxy
                ? `${selectedProxy.geo.country_code?.toUpperCase() || '??'} · ${selectedProxy.exit_ip ?? selectedProxy.host}`
                : directSelected
                  ? t('accounts.egress.direct')
                  : t('egressPool.manualHint')}
            </span>
          )}
        </div>

        {onClose && (
          <Button
            type="button"
            size="sm"
            variant="primary"
            data-testid={`${testIdPrefix}-done`}
            onClick={onClose}
          >
            {t('egressPool.done')}
          </Button>
        )}
      </div>
    </div>
  )

  if (onClose) {
    return (
      <Card
        variant="glass-strong"
        role="region"
        aria-label={title ?? t('egressPool.panelTitle')}
        className="flex h-full min-h-0 flex-col rounded-none p-4 lg:rounded-3xl lg:p-5"
      >
        {content}
      </Card>
    )
  }

  return content
}

/** 兼容直接内嵌挂载（如组件单测）。 */
export const EgressPoolPicker = EgressPoolSidePanel
