import { useEffect, useRef, useState } from 'react'
import axios from 'axios'
import { AlertTriangle, OctagonAlert } from 'lucide-react'

import { Button } from '@/components/ui/button'
import { extractErrorMessage } from '@/lib/api'
import { useI18n } from '@/lib/i18n'

import { useKiloGuard, useResetKiloGuard } from '../hooks'

function hhmm(ts: number): string {
  if (!ts || !Number.isFinite(ts)) return '--:--'
  const ms = ts > 1e12 ? ts : ts * 1000
  const d = new Date(ms)
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`
}

function extractKiloResetErrors(error: unknown): string[] {
  if (!axios.isAxiosError(error)) return []
  const data = error.response?.data as { errors?: unknown } | undefined
  if (!Array.isArray(data?.errors)) return []
  return data.errors.filter((x): x is string => typeof x === 'string' && x.trim() !== '')
}

/**
 * Kilo 独立三层协议守卫横幅：
 * - 无锁池且无局部隔离时不渲染任何内容（零噪音）；
 * - lane 锁池（tripped=true）时展示红色高优告警横幅 + 一键 CAS 解除按钮；
 * - 仅有单号（BYOK 解绑/计费漂移）或模型隔离时展示琥珀色告警横幅 + 解除按钮。
 */
export function KiloGuardBanner() {
  const { t } = useI18n()
  const query = useKiloGuard()
  const reset = useResetKiloGuard()
  const [resetForKey, setResetForKey] = useState<string | null>(null)

  const data = query.data
  const workers = data?.workers ?? []
  const trippedWorkers = workers.filter((w) => w.guard?.tripped === true)
  const blockedModelsSet = new Set<string>()
  let blockedAccountsTotal = 0
  for (const w of workers) {
    const g = w.guard
    if (!g) continue
    blockedAccountsTotal += g.blocked_accounts ?? 0
    for (const m of g.blocked_models ?? []) {
      blockedModelsSet.add(m)
    }
  }
  const blockedModels = [...blockedModelsSet].sort()
  const laneTripped = data?.tripped === true || trippedWorkers.length > 0
  const hasPartialBlock = blockedAccountsTotal > 0 || blockedModels.length > 0
  const activeKey =
    laneTripped || hasPartialBlock
      ? workers
          .map(
            (w) =>
              `${w.instance}:${w.guard?.seq ?? 0}:${w.guard?.tripped ? 1 : 0}:${w.guard?.blocked_accounts ?? 0}:${(w.guard?.blocked_models ?? []).join(',')}`,
          )
          .join('|')
      : null

  const prevKeyRef = useRef<string | null>(activeKey)
  const resetMutationState = reset.reset
  useEffect(() => {
    if (prevKeyRef.current !== activeKey) {
      prevKeyRef.current = activeKey
      setResetForKey(null)
      resetMutationState?.()
    }
  }, [activeKey, resetMutationState])

  if (!laneTripped && !hasPartialBlock) {
    return null
  }

  const unreachable = data?.unreachable ?? []
  const hasControlDisabled = workers.some((w) => w.control_routes_enabled === false)
  const primaryTripped = trippedWorkers[0]?.guard ?? null
  const justReset = activeKey !== null && resetForKey === activeKey
  const resetErrors = reset.isError ? extractKiloResetErrors(reset.error) : []
  const resetErrorDetail =
    reset.isError && reset.error != null ? extractErrorMessage(reset.error).trim() : ''

  const onReset = () => {
    if (!window.confirm(t('poolBreaker.kiloGuard.confirm'))) return
    const targetKey = activeKey
    reset.mutate(undefined, {
      onSuccess: () => setResetForKey(targetKey),
    })
  }

  return (
    <div
      role="alert"
      data-kilo-guard-banner={laneTripped ? 'lane' : 'partial'}
      className={
        laneTripped
          ? 'shrink-0 border-b border-rose-300 bg-rose-50 px-4 py-3 text-rose-900 dark:border-rose-500/40 dark:bg-rose-950/60 dark:text-rose-100 sm:px-6'
          : 'shrink-0 border-b border-amber-300/80 bg-amber-50/90 px-4 py-3 text-amber-950 dark:border-amber-500/35 dark:bg-amber-950/50 dark:text-amber-100 sm:px-6'
      }
    >
      <div className="mx-auto flex w-full max-w-[1440px] flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0 space-y-1">
          <p className="flex items-center gap-2 text-sm font-semibold">
            {laneTripped ? (
              <OctagonAlert className="h-4 w-4 shrink-0" />
            ) : (
              <AlertTriangle className="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
            )}
            {laneTripped
              ? t('poolBreaker.kiloGuard.laneTitle', {
                  time: hhmm(primaryTripped?.tripped_at ?? 0),
                })
              : t('poolBreaker.kiloGuard.partialTitle')}
          </p>
          <p className="text-xs">
            {t(
              laneTripped
                ? 'poolBreaker.kiloGuard.laneDesc'
                : 'poolBreaker.kiloGuard.partialDesc',
            )}
          </p>
          {primaryTripped && (
            <p className="break-all font-mono text-xs" data-kilo-guard-detail>
              {t('poolBreaker.kiloGuard.detail', {
                code: primaryTripped.code || 'unknown',
                field: primaryTripped.field || '—',
                client: primaryTripped.pinned_client || '—',
              })}
            </p>
          )}
          {hasPartialBlock && (
            <p className="break-all font-mono text-xs" data-kilo-guard-blocked>
              {t('poolBreaker.kiloGuard.blockedSummary', {
                models: blockedModels.length > 0 ? blockedModels.join(', ') : '—',
                accounts: blockedAccountsTotal,
              })}
            </p>
          )}
          {unreachable.length > 0 && (
            <p className="break-words text-xs opacity-90" data-kilo-guard-unreachable>
              {t('poolBreaker.kiloGuard.unreachableHint', {
                n: unreachable.length,
                list: unreachable.join(', '),
              })}
            </p>
          )}
          {hasControlDisabled && (
            <p className="text-xs opacity-90" data-kilo-guard-control-disabled>
              {t('poolBreaker.kiloGuard.controlDisabledHint')}
            </p>
          )}
          {justReset && (
            <p className="text-xs font-medium">{t('poolBreaker.kiloGuard.resetOk')}</p>
          )}
          {reset.isError && (
            <div className="space-y-0.5 text-xs font-medium" data-kilo-guard-reset-error>
              <p className="break-words">
                {resetErrorDetail
                  ? `${t('poolBreaker.kiloGuard.resetFailed')}: ${resetErrorDetail}`
                  : t('poolBreaker.kiloGuard.resetFailed')}
              </p>
              {resetErrors.length > 0 && (
                <ul className="space-y-0.5 pl-3 font-mono">
                  {resetErrors.map((msg, i) => (
                    <li key={i}>{msg}</li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </div>
        <Button
          type="button"
          variant={laneTripped ? 'destructive' : 'outline'}
          size="sm"
          className="shrink-0 self-start"
          disabled={reset.isPending || justReset}
          onClick={onReset}
        >
          {t('poolBreaker.kiloGuard.reset')}
        </Button>
      </div>
    </div>
  )
}
