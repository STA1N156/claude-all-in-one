import { useState } from 'react'

import { Badge } from '@/components/ui/badge'
import { Meter } from '@/components/ui/meter'
import {
  ResponsiveActionMenu,
  type ResponsiveAction,
} from '@/components/ui/responsive-table'
import { GroupChip } from '@/features/groups/components/GroupChip'
import type { WindowCost } from '@/features/usage/types'
import { useI18n } from '@/lib/i18n'
import { cn, formatCompact, formatUsd as formatUsdCents } from '@/lib/utils'

import {
  deriveAccountStatus,
  deriveAccountTier,
  deriveConcurrency,
  formatCredits,
  formatMarkTtl,
  isAgyLaneInactive,
  priorityToTier,
  providerTabLabel,
  type AccountRuntimeState,
} from '../lib'
import {
  formatMobileQuotaPercent,
  groupMobileQuotaPools,
  isAuthLifetimeWindow,
  mobileCreditDisplay,
  mobilePoolGridStyle,
  normalizeMobileQuotaPercent,
} from '../mobile-quota'
import { formatQuotaTime } from '../quota'
import type { AccountDisplayStatus, AccountRow, AccountRuntimeEntry, QuotaWindow, UpdateAccountPayload } from '../types'
import { googlePlanMonthlyCostKey } from '../window-cost'
import { deriveKiloFallbackAuthWindow, type KiloGptLinkView } from '../kilo-link'
import {
  KiloLinkedGptQuotaBlock,
  KiloProviderBadges,
} from './KiloAccountInfo'
import {
  deriveGooglePlanLaneView,
  formatGooglePlanMonthlyCostTitle,
  formatGooglePlanMonthlySplit,
  GooglePlanSubPanel,
  GooglePlanTogglePill,
} from './GooglePlanSubPanel'

interface AccountMobileRowProps {
  row: AccountRow
  runtime?: AccountRuntimeEntry
  runtimeState?: AccountRuntimeState
  groupColors: Map<string, string>
  providerFilter: string
  actions: ResponsiveAction[]
  poolNames?: string[]
  windowCosts?: Map<string, WindowCost>
  busy?: boolean
  onUpdateGooglePlan?: (id: string, patch: UpdateAccountPayload) => unknown | Promise<unknown>
  onResetGooglePlan?: (id: string) => void
  onBindGooglePlan?: (row: AccountRow) => void
  kiloGptLink?: KiloGptLinkView
}

type BadgeVariant = 'default' | 'success' | 'warning' | 'destructive' | 'muted'

function tierVariant(tier: string): BadgeVariant {
  if (tier === 'FREE') return 'destructive'
  if (tier === 'ULTRA' || tier.startsWith('ULTRA ')) return 'default'
  if (['PRO MAX', 'PRO+', 'PRO', 'PRO LITE', 'POWER', 'PAID', 'BUSINESS', 'ENTERPRISE', 'PLUS', 'STUDENT', 'SIWC BYOK'].includes(tier)) return 'success'
  return 'muted'
}

function AccountMobileStatus({ status }: { status: AccountDisplayStatus | null }) {
  const { t } = useI18n()
  if (status?.kind === 'ok') {
    return (
      <span
        className="inline-flex h-5 w-4 items-center justify-center"
        role="img"
        aria-label={t('accounts.health.ok')}
        title={t('accounts.health.ok')}
        data-account-status-dot="ok"
      >
        <span className="h-2 w-2 rounded-full bg-success" />
      </span>
    )
  }
  const content = ((): { label: string; variant: BadgeVariant } => {
    if (status === null) return { label: t('accounts.compact.unknown'), variant: 'muted' }
    switch (status.kind) {
      case 'disabled': return { label: t('accounts.health.disabled'), variant: 'muted' }
      case 'retired': return { label: t('accounts.compact.retired'), variant: 'muted' }
      case 'offline': return { label: t('accounts.compact.offline'), variant: 'destructive' }
      case 'quota_exhausted': return { label: t('accounts.health.exhausted'), variant: 'muted' }
      case 'invalid_refresh_token':
      case 'too_many_failures':
        return { label: t('accounts.health.abnormal'), variant: 'destructive' }
      case 'rate_limited':
      case 'empty_response':
      case 'suspended':
      case 'quota_window':
      case 'probation':
        return { label: t('accounts.health.cooling'), variant: 'warning' }
      case 'lane_blocked':
        if (status.reason === 'pool_breaker') {
          return { label: t('accounts.gp.pillPoolBreaker'), variant: 'destructive' }
        }
        if (status.reason === 'protocol_guard') {
          return { label: t('accounts.gp.pillProtocolGuard'), variant: 'warning' }
        }
        return { label: t('accounts.gp.pillBlocked'), variant: 'warning' }
    }
  })()
  return <Badge variant={content.variant}>{content.label}</Badge>
}

function WindowSlot({ label, poolName, window }: { label: string; poolName: string; window?: QuotaWindow }) {
  if (!window) return <span className="block h-5" aria-hidden="true" />
  return (
    <span className="flex h-5 items-center gap-1" data-quota-slot={label}>
      <span className="w-4 shrink-0 text-xs leading-5 text-muted-foreground">{label}</span>
      <Meter
        value={window.percent_used}
        label={`${poolName} ${label}`}
        className="min-w-0 flex-1"
        valueClassName="w-9 text-right"
      />
    </span>
  )
}

export function AccountMobileRow({
  row,
  runtime,
  runtimeState = 'ready',
  groupColors,
  providerFilter,
  actions,
  poolNames,
  windowCosts,
  busy = false,
  onUpdateGooglePlan,
  onResetGooglePlan,
  onBindGooglePlan,
  kiloGptLink,
}: AccountMobileRowProps) {
  const { t, lang } = useI18n()
  const [expanded, setExpanded] = useState(false)
  const [gpExpanded, setGpExpanded] = useState(false)
  const gpView = row.provider === 'agy' ? deriveGooglePlanLaneView(row, runtime) : null
  const gpMonthlyCost =
    row.provider === 'google-plan' || gpView?.bound
      ? windowCosts?.get(googlePlanMonthlyCostKey(row.account_id))
      : undefined
  const known = runtimeState === 'ready'
  const status = known ? deriveAccountStatus(row, runtime) : null
  const concurrency = deriveConcurrency(row, runtime, runtimeState, status ?? undefined)
  const tier = known ? deriveAccountTier(row, runtime) : null
  const liveQuota = known && runtime?.online ? runtime.status.quota : undefined
  const quotaShare = known && runtime?.online
    ? (liveQuota?.quota_share ?? runtime.status.quota_share ?? null)
    : null
  const shareHint = quotaShare != null ? t('table.quotaShare', { share: quotaShare }) : null
  const fallbackKiloAuthWindow =
    row.provider === 'kilo' && (!liveQuota?.windows || liveQuota.windows.length === 0)
      ? deriveKiloFallbackAuthWindow(kiloGptLink)
      : null
  const windows =
    liveQuota?.windows && liveQuota.windows.length > 0
      ? liveQuota.windows
      : fallbackKiloAuthWindow !== null
        ? [fallbackKiloAuthWindow]
        : []
  const creditProvider = row.provider === 'kiro' || row.provider === 'cursor'
  const accountPools = groupMobileQuotaPools(windows, providerTabLabel(row.provider))
  const ownPoolNames = accountPools.map((pool) => pool.name)
  const visiblePoolNames =
    poolNames && poolNames.length > 0 && ownPoolNames.some((name) => poolNames.includes(name))
      ? poolNames
      : ownPoolNames
  const hasKiloMobileMeta = Boolean(
    row.provider === 'kilo' &&
      kiloGptLink &&
      (kiloGptLink.hasGpt63Astra === true ||
        (kiloGptLink.byokModelCount != null && kiloGptLink.byokModelCount > 0) ||
        kiloGptLink.mode !== 'none' ||
        kiloGptLink.duplicatePeerIds.length > 0),
  )
  const statusReason = (() => {
    if (status === null || ['ok', 'disabled', 'retired'].includes(status.kind)) return ''
    const lanePrefix = isAgyLaneInactive(row, runtime) ? '3P ' : ''
    const seconds = 'secs' in status && status.secs > 0 ? ` · ${formatMarkTtl(status.secs)}${t('accounts.compact.recoverAfter')}` : ''
    switch (status.kind) {
      case 'rate_limited': return `${lanePrefix}${t('accounts.compact.rateLimited')}${seconds}`
      case 'empty_response': return `${lanePrefix}${t('accounts.compact.emptyResponse')}${seconds}`
      case 'suspended': return `${lanePrefix}${t('accounts.compact.suspended')}${seconds}`
      case 'quota_window': return `${lanePrefix}${t('accounts.compact.windowExhausted')}${seconds}`
      case 'quota_exhausted': return `${lanePrefix}${t('accounts.compact.quotaExhausted')}`
      case 'invalid_refresh_token': return `${lanePrefix}${t('accounts.compact.invalidToken')}`
      case 'too_many_failures': return `${lanePrefix}${t('accounts.compact.tooManyFailures')}`
      case 'offline': return t('accounts.status.offline')
      case 'probation': return t('accounts.status.probation')
      case 'lane_blocked':
        if (status.reason === 'pool_breaker') return t('accounts.gp.blockedNotice.pool_breaker')
        if (status.reason === 'protocol_guard') return t('accounts.gp.blockedNotice.protocol_guard')
        return t('accounts.gp.blockedNotice.not_routable')
      default: return ''
    }
  })()
  const concurrencyReasons = concurrency.anomalyReasons.map((reason) => t(`accounts.concurrency.${reason}`))
  const failureCount = known ? runtime?.status.failure_count ?? 0 : 0
  const reason = [
    concurrencyReasons.length > 0 ? t('accounts.health.concurrencyAnomaly') : '',
    statusReason,
    (statusReason || concurrencyReasons.length > 0) && failureCount > 0 ? t('accounts.compact.failure', { n: failureCount }) : '',
  ].filter(Boolean).join(' · ')
  const reasonIsWarning =
    status !== null &&
    (['rate_limited', 'empty_response', 'suspended', 'quota_window', 'probation'].includes(status.kind) ||
      (status.kind === 'lane_blocked' && status.reason !== 'pool_breaker'))
  const accountId = providerFilter !== 'all' && accountPrefix(row) ? row.account_id.slice(row.provider.length + 1) : row.account_id
  const activeThreads = known && runtime?.online && typeof runtime.status.active_threads === 'number'
    ? runtime.status.active_threads
    : null
  const threadCap = known && runtime?.online && typeof runtime.status.thread_cap === 'number'
    ? runtime.status.thread_cap
    : null
  const threadCapActive = threadCap !== null && threadCap > 0
  const threadCapFull = threadCapActive && activeThreads !== null && activeThreads >= threadCap
  const threadCapHint = threadCapActive
    ? t(threadCapFull ? 'table.activeThreadsFullHint' : 'table.activeThreadsCapHint', {
      active: activeThreads ?? 0,
      cap: threadCap,
    })
    : activeThreads !== null && activeThreads > 0
      ? t('table.activeThreadsUnlimitedHint', { active: activeThreads })
      : null
  const concurrencyTitle = [
    t('table.concurrencyHint'),
    ...(threadCapHint ? [threadCapHint] : []),
    ...concurrencyReasons,
  ].join('\n')
  const credit = liveQuota && creditProvider ? mobileCreditDisplay(row.provider, liveQuota) : null
  const concurrencyVariant: BadgeVariant = concurrency.level === 'anomaly' || concurrency.level === 'full'
    ? 'destructive'
    : concurrency.level === 'high'
      ? 'warning'
      : 'muted'

  return (
    <article
      data-account-row={row.account_id}
      data-expanded={expanded}
      data-concurrency-level={concurrency.level}
      data-concurrency-full={concurrency.full}
      data-runtime-state={runtimeState}
      data-account-status={status?.kind ?? 'unknown'}
      className={cn('relative border-b border-border last:border-b-0', expanded && 'bg-muted/30')}
    >
      <button
        type="button"
        aria-expanded={expanded}
        aria-label={row.account_id}
        onClick={() => setExpanded((value) => !value)}
        className="block w-full px-3 py-2 text-left focus:outline-none focus-visible:bg-muted/50"
      >
        <span className="flex h-5 min-w-0 items-center gap-1.5 pr-9">
          <span className="max-w-24 shrink-0 overflow-hidden" data-account-status-badge title={reason || undefined}>
            <AccountMobileStatus status={status} />
          </span>
          <span className="min-w-0 flex-1 truncate text-sm font-semibold">{accountId}</span>
          {tier ? (
            <Badge variant={tierVariant(tier)} className="max-w-24 shrink-0 truncate" title={shareHint ?? tier}>
              {tier}
            </Badge>
          ) : quotaShare != null ? (
            <Badge variant="muted" className="max-w-24 shrink-0 truncate" title={shareHint ?? undefined}>
              {quotaShare}× Pro
            </Badge>
          ) : null}
          <Badge
            variant={concurrencyVariant}
            data-account-concurrency={concurrency.level}
            title={concurrencyTitle}
            className="shrink-0 px-2 tabular-nums"
          >
            {concurrency.inFlight ?? '?'}/{concurrency.max}
          </Badge>
        </span>

        {reason && (
          <span data-account-status-reason className={cn('mt-1 block truncate text-sm font-medium leading-5', reasonIsWarning ? 'text-warning' : 'text-destructive')}>
            {reason}
          </span>
        )}

        {credit ? (
          <span className="mt-2 flex h-10 items-center gap-2" data-mobile-credits>
            <span className="shrink-0 text-xs text-muted-foreground">{t('accounts.compact.credits')}</span>
            <Meter value={credit.usedPercent} label={t('accounts.compact.credits')} showValue={false} className="w-16 shrink-0" />
            <span className="ml-auto shrink-0 text-sm font-semibold tabular-nums">
              {t('accounts.compact.remaining')} {credit.remaining} / {credit.limit}
            </span>
          </span>
        ) : accountPools.length > 0 ? (
          <span
            className="mt-2 grid gap-x-2"
            style={mobilePoolGridStyle(visiblePoolNames.length)}
            data-mobile-pools
          >
            {visiblePoolNames.map((name) => {
              const pool = accountPools.find((candidate) => candidate.name === name)
              const authLifetime = Boolean(pool && !pool.fiveHour && pool.weekly && isAuthLifetimeWindow(row.provider, pool.weekly))
              const expiryText = authLifetime && pool?.weekly
                ? (pool.weekly.reset_at != null
                  ? t('quota.expiresAt', { time: formatQuotaTime(pool.weekly.reset_at, lang) ?? t('quota.unknown') })
                  : t('accounts.compact.expireUnknown'))
                : null
              return (
                <span key={name} className="min-w-0" data-mobile-pool={name}>
                  {providerFilter === 'all' && <span className="block truncate text-xs leading-4 text-muted-foreground">{name}</span>}
                  {pool ? authLifetime ? (
                    <>
                      <WindowSlot
                        label={pool.weekly?.label === '30d_auth' ? '30d' : '7d'}
                        poolName={name}
                        window={pool.weekly}
                      />
                      <span className="block h-5 truncate text-xs leading-5 text-muted-foreground" data-quota-expiry title={expiryText ?? undefined}>
                        {expiryText}
                      </span>
                    </>
                  ) : (
                    <>
                      <WindowSlot label="5h" poolName={name} window={pool.fiveHour} />
                      <WindowSlot label={t('accounts.compact.week')} poolName={name} window={pool.weekly} />
                    </>
                  ) : <span className="flex h-10 items-center text-sm text-muted-foreground">—</span>}
                </span>
              )
            })}
          </span>
        ) : gpMonthlyCost !== undefined ? (() => {
          const split = formatGooglePlanMonthlySplit(gpMonthlyCost, t)
          return (
            <span
              className="mt-2 flex min-h-10 flex-col justify-center text-xs tabular-nums"
              data-mobile-gp-monthly-cost={row.account_id}
              title={formatGooglePlanMonthlyCostTitle(gpMonthlyCost, t)}
            >
              <span className="flex items-baseline justify-between gap-2">
                <span className="text-muted-foreground">
                  {t('table.gpMonthlyLabel')} {t('table.gpMonthlyTotal')}
                </span>
                <span className="truncate text-right">
                  <span className="font-semibold text-foreground">
                    {formatUsdCents(gpMonthlyCost.cost_real_usd)}
                  </span>
                  <span className="ml-1.5 text-muted-foreground">
                    {t('table.gpMonthlySummary', { n: formatCompact(gpMonthlyCost.requests) })}
                  </span>
                </span>
              </span>
              {split !== null && (
                <span className="truncate text-right text-muted-foreground" data-mobile-gp-monthly-split={row.account_id}>
                  {split}
                </span>
              )}
            </span>
          )
        })() : (
          <span className="mt-2 flex h-10 items-center text-sm text-muted-foreground" data-mobile-quota-unknown>—</span>
        )}
      </button>
      <div className="absolute right-0 top-0" data-account-actions>
        <ResponsiveActionMenu actions={actions} />
      </div>
      {hasKiloMobileMeta && kiloGptLink && (
        <div
          data-kilo-mobile-section={row.account_id}
          className="space-y-1.5 px-3 pb-2"
        >
          <div className="flex flex-wrap items-center gap-1.5">
            <KiloProviderBadges view={kiloGptLink} />
          </div>
          <KiloLinkedGptQuotaBlock view={kiloGptLink} align="left" />
        </div>
      )}
      {gpView !== null && (
        <div data-gp-mobile-section={row.account_id} className="px-3 pb-2">
          <div className="flex flex-wrap items-center gap-1.5">
            <GooglePlanTogglePill
              row={row}
              view={gpView}
              expanded={gpExpanded}
              onToggle={() => setGpExpanded((value) => !value)}
            />
            {gpView.agyDisabled && (
              <Badge variant="muted" data-agy-channel-off>
                {t('accounts.gp.laneAgyOffBadge')}
              </Badge>
            )}
          </div>
          {gpExpanded && (
            <div className="mt-2">
              <GooglePlanSubPanel
                row={row}
                view={gpView}
                monthlyCost={gpMonthlyCost}
                busy={busy}
                layout="mobile"
                onUpdateGooglePlan={onUpdateGooglePlan}
                onResetGooglePlan={onResetGooglePlan}
                onBindGooglePlan={onBindGooglePlan}
              />
            </div>
          )}
        </div>
      )}
      {expanded && (
        <dl className="space-y-2 border-t border-border px-3 py-3 text-xs">
          <div className="flex gap-2"><dt className="w-16 shrink-0 text-muted-foreground">{t('table.quota')}</dt><dd className="min-w-0 flex-1 break-words">
            {windows.length ? windows.map((window, index) => {
              const expiry = isAuthLifetimeWindow(row.provider, window)
              const nowSec = Date.now() / 1000
              const timing = window.reset_at == null
                ? t(expiry ? 'accounts.compact.expireUnknown' : 'accounts.compact.resetUnknown')
                : expiry && window.reset_at <= nowSec
                  ? t('accounts.compact.expired')
                  : `${formatMarkTtl(Math.max(0, window.reset_at - nowSec))}${t(expiry ? 'accounts.compact.expireAfter' : 'accounts.compact.resetAfter')}`
              const displayLabel =
                expiry && (row.provider === 'kilo' || window.label === '30d_auth')
                  ? t('accounts.kilo.authLifetime')
                  : window.label
              return (
                <div key={`${window.label}-${index}`} className={cn((normalizeMobileQuotaPercent(window.percent_used) ?? 0) >= 90 && 'text-destructive')}>
                  {displayLabel} {formatMobileQuotaPercent(window.percent_used)}
                  {` · ${timing}`}
                </div>
              )
            }) : credit ? `${t('accounts.compact.remaining')} ${credit.remaining} / ${credit.limit}` : liveQuota ? `${t('accounts.compact.remaining')} ${formatCredits(liveQuota.remaining)}/${formatCredits(liveQuota.limit)}` : gpMonthlyCost === undefined ? '—' : null}
            {gpMonthlyCost !== undefined && (() => {
              const split = formatGooglePlanMonthlySplit(gpMonthlyCost, t)
              return (
                <div
                  data-mobile-expanded-gp-monthly-cost
                  title={formatGooglePlanMonthlyCostTitle(gpMonthlyCost, t)}
                  className="tabular-nums text-muted-foreground"
                >
                  <div>
                    {t('table.gpMonthlyLabel')} {t('table.gpMonthlyTotal')}{' '}
                    <span className="font-medium text-foreground">
                      {formatUsdCents(gpMonthlyCost.cost_real_usd)}
                    </span>
                    {` · ${t('table.gpMonthlySummary', { n: formatCompact(gpMonthlyCost.requests) })}`}
                  </div>
                  {split !== null && <div>{split}</div>}
                </div>
              )
            })()}
          </dd></div>
          <div className="flex gap-2"><dt className="w-16 shrink-0 text-muted-foreground">{t('table.group')}</dt><dd className="flex min-w-0 flex-1 flex-wrap gap-1">
            {row.groups?.length ? row.groups.map((member) => <GroupChip key={member.name} name={member.name} color={groupColors.get(member.name)} />) : '—'}
          </dd></div>
          <div className="flex gap-2"><dt className="w-16 shrink-0 text-muted-foreground">{t('table.rpm')}</dt><dd>{runtime?.status.rpm_used ?? 0}{typeof runtime?.status.rpm_limit === 'number' ? `/${runtime.status.rpm_limit}` : ''}</dd></div>
          {(threadCapActive || (activeThreads !== null && activeThreads > 0)) && (
            <div className="flex gap-2">
              <dt className="w-16 shrink-0 text-muted-foreground">{t('table.activeThreads')}</dt>
              <dd
                data-account-thread-cap={threadCapActive ? (threadCapFull ? 'full' : 'active') : 'unlimited'}
                title={threadCapHint ?? undefined}
                className={cn('tabular-nums', threadCapFull && 'font-semibold text-destructive')}
              >
                {threadCapActive ? `${activeThreads ?? 0}/${threadCap}` : `${activeThreads ?? 0}`}
              </dd>
            </div>
          )}
          <div className="flex gap-2"><dt className="w-16 shrink-0 text-muted-foreground">{t('table.priority')}</dt><dd className="min-w-0 flex-1">
            {row.groups?.length ? row.groups.map((member) => `${member.name}: ${t(`accounts.priorityTier.${priorityToTier(member.priority)}`)}`).join(' · ') : '—'}
          </dd></div>
          <div className="flex gap-2"><dt className="w-16 shrink-0 text-muted-foreground">{t('table.totalSuccessFail')}</dt><dd className="tabular-nums"><span className="text-success">{row.success_count ?? 0}</span> / <span className={(row.failure_count ?? 0) > 0 ? 'text-destructive' : ''}>{row.failure_count ?? 0}</span></dd></div>
          {concurrencyReasons.length > 0 && <div className="flex gap-2 text-destructive"><dt className="w-16 shrink-0">{t('accounts.health.concurrencyAnomaly')}</dt><dd>{concurrencyReasons.join('；')}</dd></div>}
        </dl>
      )}
    </article>
  )
}

function accountPrefix(row: AccountRow): boolean {
  return row.provider !== '' && row.account_id.startsWith(`${row.provider}-`) && row.account_id.length > row.provider.length + 1
}
