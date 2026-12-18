import { useEffect, useRef, useState } from 'react'
import { ChevronRight, KeyRound, Pencil, RotateCcw, Unlink } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import type { WindowCost } from '@/features/usage/types'
import { extractErrorMessage } from '@/lib/api'
import { useI18n, type I18nKey } from '@/lib/i18n'
import { cn, formatCompact, formatUsd as formatUsdCents } from '@/lib/utils'

import { formatMarkTtl, parseGooglePlanIssuedAtSecs } from '../lib'
import { isAuthLifetimeWindow } from '../mobile-quota'
import { formatQuotaTime } from '../quota'
import type {
  AccountRow,
  AccountRuntimeEntry,
  GooglePlanLaneStatus,
  GooglePlanPriority,
  UpdateAccountPayload,
} from '../types'
import { summarizeGooglePlanMonthlyModels } from '../window-cost'

const SEVEN_DAYS_SECS = 7 * 86_400

const COOLDOWN_REASONS = new Set([
  'rate_limited',
  'quota_window',
  'temporarily_suspended',
  'empty_response',
])

const KNOWN_REASON_KEYS: Record<string, I18nKey> = {
  rate_limited: 'accounts.gp.reason.rate_limited',
  empty_response: 'accounts.gp.reason.empty_response',
  quota_exhausted: 'accounts.gp.reason.quota_exhausted',
  quota_window: 'accounts.gp.reason.quota_window',
  invalid_refresh_token: 'accounts.gp.reason.invalid_refresh_token',
  too_many_failures: 'accounts.gp.reason.too_many_failures',
  temporarily_suspended: 'accounts.gp.reason.temporarily_suspended',
  suspended_retired: 'accounts.gp.reason.suspended_retired',
  config: 'accounts.gp.reason.config',
  invalid_config: 'accounts.gp.reason.invalid_config',
}

export type GooglePlanPillState =
  | 'unbound'
  | 'disabled'
  | 'global_disabled'
  | 'pool_breaker'
  | 'protocol_guard'
  | 'blocked'
  | 'unknown'
  | 'expired'
  | 'exhausted'
  | 'cooling'
  | 'error'
  | 'healthy'

export interface GooglePlanLaneView {
  bound: boolean
  enabled: boolean
  priority: GooglePlanPriority
  agyDisabled: boolean
  agyHasCredentials: boolean
  email: string | null
  proxy: string | null
  runtimeLane: GooglePlanLaneStatus | null
  expiresAtSec: number | null
  remainingSecs: number | null
  remainingLabel: string | null
  lifetimePercentUsed: number | null
  expired: boolean
  pillState: GooglePlanPillState
  /** AGY 通道被封/耗尽/已关，但 3P 通道健康仍在服务。 */
  agyUnavailableWhileGpHealthy: boolean
  /** 账号本身已启用，但 AGY 与 3P 双通道均未启用/不可服务，当前不会接流量。 */
  bothLanesInactive: boolean
  /** 全局或池级拦截原因（如 global_disabled / pool_breaker / protocol_guard）。 */
  blockedReason: string | null
  /** 后端上报的最终可路由标志；旧 worker 缺失时为 null。 */
  effectiveRoutable: boolean | null
  reason: string
  cooldownRemainingSecs: number
  inFlight: number | null
}

export function formatRemainingDuration(secs: number | null): string | null {
  if (secs === null || !Number.isFinite(secs) || secs <= 0) return null
  if (secs >= 86_400) return `${(secs / 86_400).toFixed(1)}d`
  if (secs >= 3600) return `${Math.max(1, Math.round(secs / 3600))}h`
  return `${Math.max(1, Math.round(secs / 60))}m`
}

export function deriveGooglePlanLaneView(
  row: AccountRow,
  runtime: AccountRuntimeEntry | undefined,
  nowSec = Math.floor(Date.now() / 1000),
): GooglePlanLaneView {
  const agyHasCredentials = row.agy_has_credentials !== false
  const runtimeLane = runtime?.online ? (runtime.status.google_plan ?? null) : null
  const bound = row.google_plan_bound ?? runtimeLane?.bound ?? false
  const enabled = row.google_plan_enabled ?? runtimeLane?.enabled ?? false
  const priority: GooglePlanPriority =
    row.google_plan_priority ?? runtimeLane?.priority ?? 'inherit'
  const agyDisabled = row.agy_disabled ?? runtimeLane?.agy_disabled ?? false
  const email = row.google_plan_email?.trim() ? row.google_plan_email.trim() : null
  const proxy =
    typeof row.extra?.google_plan_proxy === 'string' && row.extra.google_plan_proxy.trim() !== ''
      ? row.extra.google_plan_proxy.trim()
      : null

  const windows = runtimeLane?.quota?.windows ?? []
  const lifetimeWindow =
    windows.find((w) => isAuthLifetimeWindow('google-plan', w)) ?? windows[0] ?? null

  const issuedAtSec = parseGooglePlanIssuedAtSecs(row.google_plan_auth_issued_at)
  const expiresAtSec =
    lifetimeWindow?.reset_at != null && Number.isFinite(lifetimeWindow.reset_at)
      ? lifetimeWindow.reset_at
      : issuedAtSec !== null
        ? issuedAtSec + SEVEN_DAYS_SECS
        : null

  const remainingSecs = expiresAtSec !== null ? expiresAtSec - nowSec : null
  const remainingLabel = formatRemainingDuration(remainingSecs)

  let lifetimePercentUsed: number | null = null
  if (lifetimeWindow && Number.isFinite(lifetimeWindow.percent_used)) {
    lifetimePercentUsed = Math.max(0, Math.min(100, lifetimeWindow.percent_used))
  } else if (remainingSecs !== null) {
    const windowSecs = lifetimeWindow?.window_secs ?? SEVEN_DAYS_SECS
    const elapsed = windowSecs - remainingSecs
    lifetimePercentUsed = Math.max(0, Math.min(100, (elapsed / windowSecs) * 100))
  }

  const reason = runtimeLane?.reason ?? ''
  const cooldownRemainingSecs = runtimeLane?.cooldown_remaining_secs ?? 0
  const inFlight = runtimeLane ? runtimeLane.in_flight : null
  const runtimeDisabled = runtimeLane?.disabled ?? false
  const blockedReason =
    typeof runtimeLane?.blocked_reason === 'string' && runtimeLane.blocked_reason.trim() !== ''
      ? runtimeLane.blocked_reason.trim()
      : null
  const effectiveRoutable =
    runtimeLane && typeof runtimeLane.effective_routable === 'boolean'
      ? runtimeLane.effective_routable
      : null
  const laneBlocked =
    runtimeLane !== null && (blockedReason !== null || effectiveRoutable === false)

  const expired =
    bound &&
    ((remainingSecs !== null && remainingSecs <= 0) ||
      (runtimeDisabled && reason === 'invalid_refresh_token'))

  let pillState: GooglePlanPillState
  if (!bound) {
    pillState = 'unbound'
  } else if (row.disabled || !enabled) {
    pillState = 'disabled'
  } else if (expired) {
    pillState = 'expired'
  } else if (!runtimeLane) {
    pillState = 'unknown'
  } else if (blockedReason === 'global_disabled') {
    pillState = 'global_disabled'
  } else if (blockedReason === 'pool_breaker') {
    pillState = 'pool_breaker'
  } else if (blockedReason === 'protocol_guard') {
    pillState = 'protocol_guard'
  } else if (runtimeDisabled) {
    if (reason === 'quota_exhausted') {
      pillState = 'exhausted'
    } else if (COOLDOWN_REASONS.has(reason) || cooldownRemainingSecs > 0) {
      pillState = 'cooling'
    } else if (reason === 'config') {
      pillState = 'disabled'
    } else {
      pillState = 'error'
    }
  } else if (laneBlocked) {
    pillState = 'blocked'
  } else {
    pillState = 'healthy'
  }

  const agyLaneInactive = agyDisabled || !agyHasCredentials
  const agyUnavailable = agyLaneInactive || (runtime?.online === true && runtime.status.disabled)
  const agyUnavailableWhileGpHealthy =
    !row.disabled && pillState === 'healthy' && !laneBlocked && agyUnavailable
  const gpLaneInactive =
    !bound || !enabled || expired || laneBlocked || (runtimeLane !== null && runtimeDisabled)
  const bothLanesInactive = !row.disabled && agyLaneInactive && gpLaneInactive

  return {
    bound,
    enabled,
    priority,
    agyDisabled,
    agyHasCredentials,
    email,
    proxy,
    runtimeLane,
    expiresAtSec,
    remainingSecs,
    remainingLabel,
    lifetimePercentUsed,
    expired,
    pillState,
    agyUnavailableWhileGpHealthy,
    bothLanesInactive,
    blockedReason,
    effectiveRoutable,
    reason,
    cooldownRemainingSecs,
    inFlight,
  }
}

interface GooglePlanTogglePillProps {
  row: AccountRow
  view: GooglePlanLaneView
  expanded: boolean
  onToggle: () => void
  className?: string
}

export function GooglePlanTogglePill({
  row,
  view,
  expanded,
  onToggle,
  className,
}: GooglePlanTogglePillProps) {
  const { t } = useI18n()

  const blockedNoticeKey: I18nKey | null = (() => {
    if (!view.bound || row.disabled || !view.enabled) return null
    if (view.blockedReason === 'global_disabled') return 'accounts.gp.blockedNotice.global_disabled'
    if (view.blockedReason === 'pool_breaker') return 'accounts.gp.blockedNotice.pool_breaker'
    if (view.blockedReason === 'protocol_guard') return 'accounts.gp.blockedNotice.protocol_guard'
    if (view.blockedReason !== null || view.effectiveRoutable === false) {
      return 'accounts.gp.blockedNotice.not_routable'
    }
    return null
  })()

  const baseLabel = (() => {
    switch (view.pillState) {
      case 'unbound':
        return t('accounts.gp.pillUnbound')
      case 'disabled':
        return t('accounts.gp.pillOff')
      case 'global_disabled':
        return t('accounts.gp.pillGlobalDisabled')
      case 'pool_breaker':
        return t('accounts.gp.pillPoolBreaker')
      case 'protocol_guard':
        return t('accounts.gp.pillProtocolGuard')
      case 'blocked':
        return t('accounts.gp.pillBlocked')
      case 'unknown':
        return view.remainingLabel
          ? `${t('accounts.gp.pillUnknown')} · ${view.remainingLabel}`
          : t('accounts.gp.pillUnknown')
      case 'expired':
        return t('accounts.gp.pillExpired')
      case 'exhausted':
        return t('accounts.gp.pillExhausted')
      case 'cooling':
        return view.cooldownRemainingSecs > 0
          ? `${t('accounts.gp.pillCooling')} · ${formatMarkTtl(view.cooldownRemainingSecs)}`
          : t('accounts.gp.pillCooling')
      case 'error':
        return t('accounts.gp.pillError')
      case 'healthy': {
        const base = view.remainingLabel
          ? `${t('accounts.gp.pillHealthy')} · ${view.remainingLabel}`
          : t('accounts.gp.pillHealthy')
        return view.agyUnavailableWhileGpHealthy
          ? `${base} · ${t('accounts.gp.pillServing')}`
          : base
      }
    }
  })()

  const label = view.bothLanesInactive
    ? `${baseLabel} · ${t('accounts.gp.pillNoTraffic')}`
    : baseLabel

  const toneClass = (() => {
    if (view.agyUnavailableWhileGpHealthy) {
      return 'bg-emerald-500/15 font-semibold text-emerald-700 ring-1 ring-emerald-500/40 hover:bg-emerald-500/25 dark:bg-emerald-400/15 dark:text-emerald-300 dark:ring-emerald-400/40'
    }
    if (view.pillState === 'pool_breaker') {
      return 'bg-rose-100 font-semibold text-rose-700 ring-1 ring-rose-500/40 hover:bg-rose-200/70 dark:bg-rose-400/15 dark:text-rose-300 dark:ring-rose-400/40 dark:hover:bg-rose-400/25'
    }
    if (view.bothLanesInactive) {
      return 'bg-amber-100 font-semibold text-amber-800 ring-1 ring-amber-500/40 hover:bg-amber-200/70 dark:bg-amber-400/15 dark:text-amber-300 dark:ring-amber-400/40 dark:hover:bg-amber-400/25'
    }
    switch (view.pillState) {
      case 'healthy':
        return 'bg-emerald-100 text-emerald-700 hover:bg-emerald-200/70 dark:bg-emerald-400/10 dark:text-emerald-300 dark:hover:bg-emerald-400/20'
      case 'cooling':
      case 'protocol_guard':
      case 'blocked':
        return 'bg-amber-100 text-amber-700 hover:bg-amber-200/70 dark:bg-amber-400/15 dark:text-amber-300 dark:hover:bg-amber-400/25'
      case 'expired':
      case 'exhausted':
      case 'error':
        return 'bg-rose-100 text-rose-700 hover:bg-rose-200/70 dark:bg-rose-400/15 dark:text-rose-300 dark:hover:bg-rose-400/25'
      case 'disabled':
      case 'global_disabled':
      case 'unknown':
        return 'bg-black/5 text-muted-foreground hover:bg-black/10 dark:bg-white/10 dark:hover:bg-white/15'
      case 'unbound':
        return 'border border-dashed border-border text-muted-foreground hover:border-foreground/30 hover:text-foreground'
    }
  })()

  const title = view.agyUnavailableWhileGpHealthy
    ? t('accounts.gp.fallbackServingHint')
    : blockedNoticeKey !== null
      ? t(blockedNoticeKey)
      : view.bothLanesInactive
        ? t('accounts.gp.bothLanesOffHint')
        : t('accounts.gp.toggleHint')

  return (
    <button
      type="button"
      aria-expanded={expanded}
      data-gp-toggle={row.account_id}
      data-gp-pill-state={view.pillState}
      data-gp-serving-fallback={view.agyUnavailableWhileGpHealthy ? 'true' : undefined}
      data-gp-both-lanes-off={view.bothLanesInactive ? 'true' : undefined}
      title={title}
      onClick={onToggle}
      className={cn(
        'inline-flex items-center gap-1 whitespace-nowrap rounded-full px-2 py-0.5 text-xs font-medium transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50',
        toneClass,
        className,
      )}
    >
      <ChevronRight
        className={cn('h-3 w-3 shrink-0 transition-transform duration-150', expanded && 'rotate-90')}
      />
      {view.agyUnavailableWhileGpHealthy && (
        <span className="h-1.5 w-1.5 shrink-0 rounded-full bg-emerald-500" aria-hidden="true" />
      )}
      <span>{label}</span>
    </button>
  )
}

interface LaneSwitchProps {
  label: string
  checked: boolean
  disabled?: boolean
  title?: string
  hint?: string
  dataAttr: string
  onToggle: () => void
}

function LaneSwitch({ label, checked, disabled = false, title, hint, dataAttr, onToggle }: LaneSwitchProps) {
  return (
    <label
      title={title}
      className={cn(
        'inline-flex items-center gap-2 text-xs font-medium',
        disabled ? 'cursor-not-allowed opacity-50' : 'cursor-pointer',
      )}
    >
      <button
        type="button"
        role="switch"
        aria-checked={checked}
        aria-label={label}
        title={title}
        disabled={disabled}
        onClick={onToggle}
        {...{ [dataAttr]: '' }}
        className={cn(
          'relative inline-flex h-5 w-9 shrink-0 items-center rounded-full transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50',
          checked ? 'bg-emerald-600 dark:bg-emerald-500' : 'bg-muted-foreground/30',
        )}
      >
        <span
          aria-hidden="true"
          className={cn(
            'inline-block h-3.5 w-3.5 rounded-full bg-white shadow-sm transition-transform',
            checked ? 'translate-x-4.5' : 'translate-x-0.5',
          )}
        />
      </button>
      <span>{label}</span>
      {hint && <span className="text-[11px] font-normal text-muted-foreground">({hint})</span>}
    </label>
  )
}

export function formatGooglePlanMonthlySplit(
  cost: WindowCost,
  t: (key: I18nKey, vars?: Record<string, string | number>) => string,
): string | null {
  const b = summarizeGooglePlanMonthlyModels(cost)
  if (!b.hasModels) return null
  const parts = [
    `Hydrogen/Neon ${formatUsdCents(b.hydrogenNeonUsd)}`,
    `Carbon ${formatUsdCents(b.carbonUsd)}`,
  ]
  if (b.otherUsd > 0) {
    parts.push(`${t('table.gpMonthlyOther')} ${formatUsdCents(b.otherUsd)}`)
  }
  return parts.join(' · ')
}

export function formatGooglePlanMonthlyCostTitle(
  cost: WindowCost,
  t: (key: I18nKey, vars?: Record<string, string | number>) => string,
): string {
  const b = summarizeGooglePlanMonthlyModels(cost)
  const parts = [
    t('table.gpMonthlyCost', {
      requests: formatCompact(cost.requests),
      input: formatCompact(cost.input_tokens),
      hit: formatCompact(cost.real_cache_read_tokens),
      output: formatCompact(cost.output_tokens),
      real: formatUsdCents(cost.cost_real_usd),
      billed: formatUsdCents(cost.cost_billed_usd),
    }),
  ]
  if (b.hasModels) {
    const breakdownParts = [
      t('table.gpMonthlyBreakdown', {
        hn: formatUsdCents(b.hydrogenNeonUsd),
        h: formatUsdCents(b.hydrogenUsd),
        n: formatUsdCents(b.neonUsd),
        c: formatUsdCents(b.carbonUsd),
      }),
    ]
    if (b.otherUsd > 0) {
      breakdownParts.push(t('table.gpMonthlyBreakdownOther', { other: formatUsdCents(b.otherUsd) }))
    }
    parts.push(breakdownParts.join(' · '))
  }
  if (cost.unpriced_requests > 0) {
    parts.push(t('table.windowUnpriced', { n: formatCompact(cost.unpriced_requests) }))
  }
  parts.push(t('table.gpMonthlyCostNote'))
  return parts.join('\n')
}

export interface GooglePlanSubPanelProps {
  row: AccountRow
  view: GooglePlanLaneView
  monthlyCost?: WindowCost
  busy?: boolean
  layout?: 'desktop' | 'mobile'
  onUpdateGooglePlan?: (id: string, patch: UpdateAccountPayload) => unknown | Promise<unknown>
  onResetGooglePlan?: (id: string) => void
  onBindGooglePlan?: (row: AccountRow) => void
}

function isPromiseLike(value: unknown): value is PromiseLike<unknown> {
  return (
    typeof value === 'object' &&
    value !== null &&
    'then' in value &&
    typeof (value as { then?: unknown }).then === 'function'
  )
}

export function GooglePlanSubPanel({
  row,
  view,
  monthlyCost,
  busy = false,
  layout = 'desktop',
  onUpdateGooglePlan,
  onResetGooglePlan,
  onBindGooglePlan,
}: GooglePlanSubPanelProps) {
  const { t, lang } = useI18n()
  const [confirmingUnbind, setConfirmingUnbind] = useState(false)
  const [editingProxy, setEditingProxy] = useState(false)
  const [proxyDraft, setProxyDraft] = useState('')
  const [savingProxy, setSavingProxy] = useState(false)
  const [proxyError, setProxyError] = useState<string | null>(null)
  const saveSeqRef = useRef(0)

  useEffect(() => {
    saveSeqRef.current += 1
    setSavingProxy(false)
    setProxyError(null)
    return () => {
      saveSeqRef.current += 1
    }
  }, [row.account_id])

  const fireUpdate = (patch: UpdateAccountPayload) => {
    const res = onUpdateGooglePlan?.(row.account_id, patch)
    if (isPromiseLike(res)) {
      void Promise.resolve(res).catch(() => {
        /* page-level mutation error handles non-proxy toggle failures */
      })
    }
  }

  const submitProxyChange = (next: string) => {
    if (busy || savingProxy) return
    if (!onUpdateGooglePlan) {
      setEditingProxy(false)
      return
    }
    const seq = ++saveSeqRef.current
    setProxyError(null)
    let res: unknown
    try {
      res = onUpdateGooglePlan(row.account_id, { google_plan_proxy_url: next })
    } catch (err) {
      setProxyError(extractErrorMessage(err))
      return
    }
    if (isPromiseLike(res)) {
      setSavingProxy(true)
      Promise.resolve(res).then(
        (resolved) => {
          if (seq !== saveSeqRef.current) return
          setSavingProxy(false)
          if (resolved !== false) {
            setEditingProxy(false)
          }
        },
        (err) => {
          if (seq !== saveSeqRef.current) return
          setSavingProxy(false)
          setProxyError(extractErrorMessage(err))
        },
      )
      return
    }
    if (res !== false) {
      setEditingProxy(false)
    }
  }

  const reasonLabel = (() => {
    if (!view.reason) return null
    const key = KNOWN_REASON_KEYS[view.reason]
    return key ? t(key) : view.reason
  })()

  const blockedNotice = (() => {
    if (!view.bound || row.disabled || !view.enabled) return null
    if (view.blockedReason === 'global_disabled') {
      return {
        code: 'global_disabled',
        text: t('accounts.gp.blockedNotice.global_disabled'),
        className: 'bg-muted text-muted-foreground',
      }
    }
    if (view.blockedReason === 'pool_breaker') {
      return {
        code: 'pool_breaker',
        text: t('accounts.gp.blockedNotice.pool_breaker'),
        className: 'bg-rose-100 text-rose-800 dark:bg-rose-400/15 dark:text-rose-300',
      }
    }
    if (view.blockedReason === 'protocol_guard') {
      return {
        code: 'protocol_guard',
        text: t('accounts.gp.blockedNotice.protocol_guard'),
        className: 'bg-amber-100 text-amber-800 dark:bg-amber-400/15 dark:text-amber-300',
      }
    }
    if (view.blockedReason !== null || view.effectiveRoutable === false) {
      return {
        code: view.blockedReason ?? 'not_routable',
        text: t('accounts.gp.blockedNotice.not_routable'),
        className: 'bg-amber-100 text-amber-800 dark:bg-amber-400/15 dark:text-amber-300',
      }
    }
    return null
  })()

  const runtimeSummaryBadge = (() => {
    if (!view.bound) return <Badge variant="muted">{t('accounts.gp.pillUnbound')}</Badge>
    if (row.disabled) return <Badge variant="muted">{t('accounts.gp.runtimeDisabled')}</Badge>
    if (!view.enabled) return <Badge variant="muted">{t('accounts.gp.pillOff')}</Badge>
    if (view.pillState === 'unknown') return <Badge variant="muted">{t('accounts.gp.runtimeUnknown')}</Badge>
    if (view.pillState === 'global_disabled') {
      return <Badge variant="muted">{t('accounts.gp.pillGlobalDisabled')}</Badge>
    }
    if (view.pillState === 'pool_breaker') {
      return <Badge variant="destructive">{t('accounts.gp.pillPoolBreaker')}</Badge>
    }
    if (view.pillState === 'protocol_guard') {
      return <Badge variant="warning">{t('accounts.gp.pillProtocolGuard')}</Badge>
    }
    if (view.pillState === 'blocked') {
      return <Badge variant="warning">{t('accounts.gp.pillBlocked')}</Badge>
    }
    if (view.pillState === 'disabled') return <Badge variant="muted">{reasonLabel ?? t('accounts.gp.pillOff')}</Badge>
    if (view.pillState === 'healthy') {
      return (
        <Badge variant="success">
          {view.agyUnavailableWhileGpHealthy
            ? `${t('accounts.gp.runtimeHealthy')} · ${t('accounts.gp.pillServing')}`
            : t('accounts.gp.runtimeHealthy')}
        </Badge>
      )
    }
    if (view.pillState === 'cooling') {
      return <Badge variant="warning">{reasonLabel ?? t('accounts.gp.pillCooling')}</Badge>
    }
    return <Badge variant="destructive">{reasonLabel ?? t('accounts.gp.runtimeDisabled')}</Badge>
  })()

  const expiryText = view.expiresAtSec !== null ? formatQuotaTime(view.expiresAtSec, lang) : null
  const percentBar = view.lifetimePercentUsed ?? 0

  return (
    <div
      data-gp-panel={row.account_id}
      className={cn(
        'rounded-xl border border-border/70 bg-background/80 p-3 text-xs',
        layout === 'desktop'
          ? 'flex flex-wrap items-center justify-between gap-4'
          : 'space-y-3',
      )}
    >
      {/* Left: Status Summary */}
      <div className={cn('min-w-0 space-y-1.5', layout === 'desktop' && 'flex-1 basis-72')}>
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-semibold text-foreground">{t('accounts.gp.sectionTitle')}</span>
          {runtimeSummaryBadge}
          {view.agyUnavailableWhileGpHealthy && (
            <span
              data-gp-fallback-notice
              className="rounded-full bg-emerald-100 px-2 py-0.5 text-[11px] font-medium text-emerald-800 dark:bg-emerald-400/15 dark:text-emerald-300"
            >
              {t('accounts.gp.fallbackServingHint')}
            </span>
          )}
          {blockedNotice !== null && (
            <span
              data-gp-blocked-notice={blockedNotice.code}
              className={cn(
                'rounded-full px-2 py-0.5 text-[11px] font-medium',
                blockedNotice.className,
              )}
            >
              {blockedNotice.text}
            </span>
          )}
          {view.bothLanesInactive && (
            <span
              data-gp-both-lanes-off
              className="rounded-full bg-amber-100 px-2 py-0.5 text-[11px] font-medium text-amber-800 dark:bg-amber-400/15 dark:text-amber-300"
            >
              {t('accounts.gp.bothLanesOffHint')}
            </span>
          )}
        </div>

        {!view.bound ? (
          <p className="text-muted-foreground">{t('accounts.gp.unboundHint')}</p>
        ) : (
          <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-muted-foreground">
            <span>
              {t('accounts.gp.email')}:{' '}
              <span className="break-all font-mono text-foreground">{view.email ?? '—'}</span>
            </span>

            <span className="inline-flex flex-wrap items-center gap-1.5" data-gp-proxy-section>
              <span>{t('accounts.gp.proxy')}:</span>
              {editingProxy ? (
                <span className="inline-flex flex-wrap items-center gap-1">
                  <input
                    type="text"
                    aria-label={t('accounts.gp.proxy')}
                    data-gp-proxy-input
                    value={proxyDraft}
                    disabled={busy || savingProxy}
                    onChange={(event) => {
                      setProxyDraft(event.target.value)
                      if (proxyError !== null) setProxyError(null)
                    }}
                    placeholder={t('accounts.field.googlePlanProxyPlaceholder')}
                    spellCheck={false}
                    autoComplete="off"
                    className="h-6 w-56 rounded-md border border-border bg-input px-2 font-mono text-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring/50 disabled:opacity-50"
                  />
                  <Button
                    type="button"
                    size="sm"
                    disabled={busy || savingProxy}
                    data-gp-proxy-save
                    onClick={() => {
                      const next = proxyDraft.trim()
                      if (next === (view.proxy ?? '')) {
                        setProxyError(null)
                        setEditingProxy(false)
                        return
                      }
                      submitProxyChange(next)
                    }}
                    className="h-6 px-2 text-xs"
                  >
                    {t('accounts.gp.proxySave')}
                  </Button>
                  {view.proxy !== null && (
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      disabled={busy || savingProxy}
                      data-gp-proxy-clear
                      onClick={() => submitProxyChange('')}
                      className="h-6 px-2 text-xs"
                    >
                      {t('accounts.gp.proxyClear')}
                    </Button>
                  )}
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    disabled={savingProxy}
                    onClick={() => {
                      saveSeqRef.current += 1
                      setSavingProxy(false)
                      setProxyError(null)
                      setEditingProxy(false)
                    }}
                    className="h-6 px-2 text-xs"
                  >
                    {t('common.cancel')}
                  </Button>
                  {proxyError !== null && (
                    <span
                      role="alert"
                      data-gp-proxy-error
                      className="w-full text-[11px] font-medium text-destructive"
                    >
                      {proxyError}
                    </span>
                  )}
                </span>
              ) : (
                <>
                  <code className="break-all font-mono text-foreground" data-gp-proxy-value>
                    {view.proxy ?? t('accounts.gp.proxyInherit')}
                  </code>
                  {onUpdateGooglePlan && (
                    <button
                      type="button"
                      disabled={busy}
                      data-gp-proxy-edit
                      title={t('accounts.gp.proxyEdit')}
                      aria-label={t('accounts.gp.proxyEdit')}
                      onClick={() => {
                        setProxyDraft(view.proxy ?? '')
                        setProxyError(null)
                        setEditingProxy(true)
                      }}
                      className="inline-flex h-5 w-5 items-center justify-center rounded text-muted-foreground hover:bg-black/5 hover:text-foreground disabled:opacity-50 dark:hover:bg-white/10"
                    >
                      <Pencil className="h-3 w-3" />
                    </button>
                  )}
                </>
              )}
            </span>

            {view.lifetimePercentUsed !== null && (
              <span className="inline-flex flex-wrap items-center gap-2 tabular-nums">
                <span>{t('accounts.gp.authLifetime')}</span>
                <span
                  role="progressbar"
                  aria-label={t('accounts.gp.authLifetime')}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={Math.round(percentBar)}
                  className="inline-block h-1.5 w-24 overflow-hidden rounded-full bg-muted"
                >
                  <span
                    className={cn(
                      'block h-full rounded-full transition-[width]',
                      view.expired || percentBar >= 90
                        ? 'bg-rose-500'
                        : percentBar >= 75
                          ? 'bg-amber-500'
                          : 'bg-emerald-500',
                    )}
                    style={{ width: `${percentBar}%` }}
                  />
                </span>
                <span
                  className={cn(
                    'font-medium',
                    view.expired ? 'text-destructive' : 'text-foreground',
                  )}
                >
                  {view.expired
                    ? t('accounts.gp.expired')
                    : view.remainingLabel
                      ? t('accounts.gp.remaining', { time: view.remainingLabel })
                      : `${Math.round(percentBar)}%`}
                </span>
                {expiryText && (
                  <span>{t('quota.expiresAt', { time: expiryText })}</span>
                )}
              </span>
            )}

            {monthlyCost !== undefined && (() => {
              const split = formatGooglePlanMonthlySplit(monthlyCost, t)
              return (
                <span
                  data-gp-subpanel-monthly-cost
                  title={formatGooglePlanMonthlyCostTitle(monthlyCost, t)}
                  className="inline-flex flex-wrap items-center gap-1.5 tabular-nums"
                >
                  <span>{t('accounts.gp.monthlyQuota')}:</span>
                  <span className="font-medium text-foreground">
                    {formatUsdCents(monthlyCost.cost_real_usd)}
                  </span>
                  <span>
                    (
                    {split ? `${split} · ` : ''}
                    {t('accounts.gp.monthlyReqs', { n: formatCompact(monthlyCost.requests) })}
                    )
                  </span>
                </span>
              )
            })()}

            {view.runtimeLane && (
              <span className="inline-flex flex-wrap items-center gap-2 tabular-nums">
                <span>{t('accounts.gp.inFlight', { n: view.inFlight ?? 0 })}</span>
                {view.cooldownRemainingSecs > 0 && (
                  <span className="text-warning">
                    {t('accounts.gp.runtimeCooldown', {
                      time: formatMarkTtl(view.cooldownRemainingSecs),
                    })}
                  </span>
                )}
                {view.runtimeLane.disabled &&
                  reasonLabel &&
                  !(view.reason === 'config' && (!view.enabled || row.disabled)) && (
                    <span
                      data-gp-runtime-reason
                      className={
                        view.reason === 'config' || !view.enabled || row.disabled
                          ? 'text-muted-foreground'
                          : 'text-destructive'
                      }
                    >
                      {reasonLabel}
                    </span>
                  )}
              </span>
            )}
          </div>
        )}
      </div>

      {/* Middle: Independent Channel Toggles & Priority */}
      <div
        className={cn(
          'flex flex-wrap items-center gap-x-4 gap-y-2',
          layout === 'mobile' && 'border-t border-border/60 pt-2.5',
        )}
      >
        <LaneSwitch
          label={t('accounts.gp.laneThirdParty')}
          checked={view.bound && view.enabled}
          disabled={!view.bound || busy}
          dataAttr="data-gp-toggle-enabled"
          onToggle={() => fireUpdate({ google_plan_enabled: !view.enabled })}
        />

        <LaneSwitch
          label={t('accounts.gp.laneAgy')}
          checked={view.agyHasCredentials && !view.agyDisabled}
          disabled={busy || !view.agyHasCredentials}
          title={!view.agyHasCredentials ? t('accounts.gp.noAgyCredentials') : undefined}
          hint={!view.agyHasCredentials ? t('accounts.gp.noAgyCredentials') : undefined}
          dataAttr="data-gp-toggle-agy"
          onToggle={() => fireUpdate({ agy_disabled: !view.agyDisabled })}
        />

        <label
          className="inline-flex items-center gap-1.5 text-xs"
          title={t('accounts.gp.priorityHint')}
        >
          <span className="text-muted-foreground">{t('accounts.gp.priority')}</span>
          <select
            aria-label={t('accounts.gp.priority')}
            title={t('accounts.gp.priorityHint')}
            data-gp-priority-select
            value={view.priority}
            disabled={busy}
            onChange={(event) =>
              fireUpdate({
                google_plan_priority: event.target.value as GooglePlanPriority,
              })
            }
            className="h-7 rounded-lg border border-border bg-input px-2 text-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring/50 disabled:opacity-50"
          >
            <option value="inherit">{t('accounts.gp.priorityInherit')}</option>
            <option value="third_party_first">{t('accounts.gp.priorityThirdPartyFirst')}</option>
            <option value="agy_first">{t('accounts.gp.priorityAgyFirst')}</option>
          </select>
        </label>
      </div>

      {/* Right: Action Buttons */}
      <div
        className={cn(
          'flex flex-wrap items-center gap-1.5',
          layout === 'mobile' && 'border-t border-border/60 pt-2.5',
        )}
      >
        <Button
          type="button"
          variant={view.bound ? 'outline' : 'primary'}
          size="sm"
          disabled={busy}
          data-gp-action={view.bound ? 'reauth' : 'bind'}
          onClick={() => onBindGooglePlan?.(row)}
          className="h-7 px-2.5 text-xs"
        >
          <KeyRound className="h-3.5 w-3.5" />
          {view.bound ? t('accounts.gp.reauth') : t('accounts.gp.bind')}
        </Button>

        {view.bound && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={busy}
            data-gp-action="reset"
            onClick={() => onResetGooglePlan?.(row.account_id)}
            className="h-7 px-2.5 text-xs"
          >
            <RotateCcw className="h-3.5 w-3.5" />
            {t('accounts.gp.reset')}
          </Button>
        )}

        {view.bound &&
          (confirmingUnbind ? (
            <span className="inline-flex items-center gap-1.5">
              <span className="text-xs text-muted-foreground">{t('accounts.gp.unbindHint')}</span>
              <Button
                type="button"
                variant="destructive"
                size="sm"
                disabled={busy}
                data-gp-action="unbind-confirm"
                onClick={() => {
                  setConfirmingUnbind(false)
                  fireUpdate({ unbind_google_plan: true })
                }}
                className="h-7 px-2.5 text-xs"
              >
                {t('accounts.gp.unbindConfirm')}
              </Button>
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => setConfirmingUnbind(false)}
                className="h-7 px-2 text-xs"
              >
                {t('common.cancel')}
              </Button>
            </span>
          ) : (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              disabled={busy}
              data-gp-action="unbind"
              onClick={() => setConfirmingUnbind(true)}
              className="h-7 px-2.5 text-xs text-rose-600 hover:bg-rose-50 hover:text-rose-700 dark:text-rose-300 dark:hover:bg-rose-400/10"
            >
              <Unlink className="h-3.5 w-3.5" />
              {t('accounts.gp.unbind')}
            </Button>
          ))}
      </div>
    </div>
  )
}
