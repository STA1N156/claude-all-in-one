import { useEffect, useRef, useState } from 'react'
import axios from 'axios'
import { Info, OctagonAlert, X } from 'lucide-react'

import { Button } from '@/components/ui/button'
import { extractErrorMessage } from '@/lib/api'
import { useI18n, type I18nKey } from '@/lib/i18n'

import { usePoolBreaker, useResetPoolBreaker } from '../hooks'
import type { PoolBreakerScope, PoolBreakerWorkerStatus } from '../types'

const KNOWN_EVENT_KIND_KEYS: Record<string, I18nKey> = {
  suspended: 'poolBreaker.kind.suspended',
  downgraded: 'poolBreaker.kind.downgraded',
  model_restricted: 'poolBreaker.kind.model_restricted',
  google_plan_client_disabled: 'poolBreaker.kind.google_plan_client_disabled',
}

export interface NormalizedResetWorkerStatus {
  label: string
  failed: boolean
  skipped: boolean
  detail: string
}

/**
 * 从 `POST /pool-breaker/google-plan/reset` 的错误响应中提取逐 worker 探活/重置明细（H6）。
 * 兼容 `workers` / `worker_results` 字段；旧后端无此字段时返回空数组。
 */
export function extractResetWorkerStatuses(error: unknown): NormalizedResetWorkerStatus[] {
  if (!axios.isAxiosError(error)) return []
  const data = error.response?.data as
    | { workers?: unknown; worker_results?: unknown }
    | undefined
  const rawList = Array.isArray(data?.workers)
    ? data.workers
    : Array.isArray(data?.worker_results)
      ? data.worker_results
      : null
  if (!rawList) return []

  const out: NormalizedResetWorkerStatus[] = []
  for (const item of rawList) {
    if (!item || typeof item !== 'object') continue
    const w = item as PoolBreakerWorkerStatus
    const id = w.instance ?? w.worker
    const group = (w.group ?? w.account_group ?? '').trim()
    const baseName = id !== undefined && id !== '' ? `worker #${id}` : 'worker'
    const label = group !== '' ? `${baseName} (${group})` : baseName
    const statusText = typeof w.status === 'string' ? w.status.trim() : ''
    const errorOnly = (w.error ?? '').trim()
    const detailText = (w.detail ?? w.message ?? '').trim()
    const skipped = /^skip/i.test(statusText)
    const failed =
      w.ok === false ||
      errorOnly !== '' ||
      (w.ok !== true &&
        !skipped &&
        statusText !== '' &&
        /fail|err|unreach|timeout|offline|denied|reject/i.test(statusText))
    const detail = errorOnly !== '' ? errorOnly : detailText !== '' ? detailText : statusText
    out.push({ label, failed, skipped, detail })
  }
  return out
}

const DISMISSED_RELEASE_DRIFT_KEY = 'gw.googlePlan.dismissedReleaseDrift'

function readDismissedReleaseDrift(): string | null {
  try {
    return localStorage.getItem(DISMISSED_RELEASE_DRIFT_KEY)
  } catch {
    return null
  }
}

function writeDismissedReleaseDrift(version: string): void {
  try {
    localStorage.setItem(DISMISSED_RELEASE_DRIFT_KEY, version)
  } catch {
    /* ignore restricted storage */
  }
}

function hhmm(ts: number): string {
  const ms = ts > 1e12 ? ts : ts * 1000
  const d = new Date(ms)
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`
}

/**
 * 号池熔断横幅:熔断中时钉在每个页面顶上,带「恢复接单」按钮。
 *
 * 熔断只能手动恢复(用户 2026-11-09 定),所以这里是唯一的恢复入口;按钮要二次确认,
 * 免得在没查清原因前误点 —— 恢复后同一个批量负载还在的话,会接着封号。
 */
export function PoolBreakerBanner({ scope = 'default' }: { scope?: PoolBreakerScope }) {
  const { t } = useI18n()
  const status = usePoolBreaker(scope)
  const reset = useResetPoolBreaker(scope)
  const prefix = scope === 'google-plan' ? 'Google Ultra 3P · ' : ''
  // 记下「恢复的是哪一次熔断」(按当前活跃熔断组合键)。只用布尔值的话,横幅隐藏后组件仍挂着、
  // 状态不清,下一次熔断时按钮还是灰的,只能刷新页面才能恢复(审查 11-09)。
  const [resetFor, setResetFor] = useState<string | null>(null)
  const [dismissedDrift, setDismissedDrift] = useState<string | null>(readDismissedReleaseDrift)
  const data = status.data
  const guardTripped = data?.guard?.tripped === true
  const activeTripKey =
    data?.tripped || guardTripped
      ? `${data?.tripped ? (data.tripped_at ?? '') : ''}|${guardTripped ? `${data?.guard?.seq ?? ''}:${data?.guard?.tripped_at ?? ''}` : ''}`
      : null
  const prevTripKeyRef = useRef<string | null>(activeTripKey)
  const resetMutationState = reset.reset
  useEffect(() => {
    if (prevTripKeyRef.current !== activeTripKey) {
      prevTripKeyRef.current = activeTripKey
      resetMutationState?.()
    }
  }, [activeTripKey, resetMutationState])
  if (!data?.tripped && !guardTripped) {
    if (scope === 'google-plan' && data?.guard?.release_drift === true) {
      const latestRelease = data.guard.upstream_latest_release?.trim() || ''
      const dismissToken = latestRelease || '__drift__'
      if (dismissedDrift === dismissToken) {
        return null
      }
      const pinnedClient = data.guard.pinned_client?.trim() || '—'
      const onDismissDrift = () => {
        if (latestRelease) {
          writeDismissedReleaseDrift(latestRelease)
        }
        setDismissedDrift(dismissToken)
      }
      return (
        <div
          role="status"
          data-pool-breaker-release-drift
          className="shrink-0 border-b border-amber-300/80 bg-amber-50/90 px-4 py-2.5 text-amber-950 dark:border-amber-500/35 dark:bg-amber-950/40 dark:text-amber-100 sm:px-6"
        >
          <div className="mx-auto flex w-full max-w-[1440px] flex-wrap items-center justify-between gap-2">
            <p className="flex min-w-0 items-center gap-2 text-xs font-medium sm:text-sm">
              <Info className="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
              <span className="break-words">
                {prefix}
                {t('poolBreaker.guard.releaseDriftNotice', {
                  latest: latestRelease || '—',
                  pinned: pinnedClient,
                })}
              </span>
            </p>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="h-7 shrink-0 px-2.5 text-xs text-amber-900 hover:bg-amber-200/60 dark:text-amber-100 dark:hover:bg-amber-500/20"
              onClick={onDismissDrift}
            >
              <X className="mr-1 h-3.5 w-3.5" />
              {t('poolBreaker.guard.releaseDriftDismiss')}
            </Button>
          </div>
        </div>
      )
    }
    return null
  }
  const guardOnly = !data.tripped && guardTripped
  const tripKey = activeTripKey ?? '|'
  const justReset = resetFor !== null && tripKey !== '|' && resetFor === tripKey
  const onReset = () => {
    if (!window.confirm(prefix + t('poolBreaker.confirm'))) return
    const target = tripKey
    reset.mutate(undefined, { onSuccess: () => setResetFor(target) })
  }
  const guardTime = data.guard?.tripped_at ? hhmm(data.guard.tripped_at) : '--:--'
  const resetErrorDetail =
    reset.isError && reset.error != null ? extractErrorMessage(reset.error).trim() : ''
  const resetWorkers = reset.isError ? extractResetWorkerStatuses(reset.error) : []
  const eventKindLabel = (kind: string, modelRestricted?: boolean) => {
    if (modelRestricted) return t('poolBreaker.kind.model_restricted')
    const key = KNOWN_EVENT_KIND_KEYS[kind]
    return key ? t(key) : kind
  }
  return (
    <div
      role="alert"
      className="shrink-0 border-b border-rose-300 bg-rose-50 px-4 py-3 text-rose-900 dark:border-rose-500/40 dark:bg-rose-950/60 dark:text-rose-100 sm:px-6"
    >
      <div className="mx-auto flex w-full max-w-[1440px] flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0 space-y-1">
          <p className="flex items-center gap-2 text-sm font-semibold">
            <OctagonAlert className="h-4 w-4 shrink-0" />
            {guardOnly
              ? prefix + t('poolBreaker.guard.title', { time: guardTime })
              : prefix + t('poolBreaker.title', {
                  time: data.tripped_at ? hhmm(data.tripped_at) : '--:--',
                  n: data.events.length,
                })}
          </p>
          <p className="text-xs">{t(guardOnly ? 'poolBreaker.guard.desc' : 'poolBreaker.desc')}</p>
          {guardTripped && data.guard && (
            <p className="break-all font-mono text-xs" data-pool-breaker-guard>
              {t('poolBreaker.guard.detail', {
                code: data.guard.code || 'unknown',
                field: data.guard.field || '—',
              })}
              {data.guard.release_drift && data.guard.pinned_client && data.guard.upstream_latest_release && (
                <> · {t('poolBreaker.guard.releaseDrift', {
                  pinned: data.guard.pinned_client,
                  latest: data.guard.upstream_latest_release,
                })}</>
              )}
            </p>
          )}
          {data.tripped && data.events.length > 0 && (
            <ul className="flex flex-wrap gap-x-3 gap-y-1 text-xs">
              {data.events.map((e) => (
                <li key={`${e.account}-${e.at}`} className="break-all font-mono">
                  {hhmm(e.at)} {e.account}({eventKindLabel(e.kind, e.model_restricted)})
                </li>
              ))}
            </ul>
          )}
          {data.persisted === false && <p className="text-xs">{t('poolBreaker.notPersisted')}</p>}
          {justReset && <p className="text-xs font-medium">{t('poolBreaker.resetPending')}</p>}
          {reset.isError && (
            <div className="space-y-1">
              <p className="break-words text-xs font-medium" data-pool-breaker-reset-error>
                {resetErrorDetail
                  ? `${t('poolBreaker.resetFailed')}: ${resetErrorDetail}`
                  : t('poolBreaker.resetFailed')}
              </p>
              {resetWorkers.length > 0 && (
                <ul
                  data-pool-breaker-reset-workers
                  aria-label={t('poolBreaker.resetWorkerHeading')}
                  className="space-y-0.5 pl-3 text-xs font-mono"
                >
                  {resetWorkers.map((w, idx) => (
                    <li
                      key={`${w.label}-${idx}`}
                      data-worker-status={w.failed ? 'failed' : w.skipped ? 'skipped' : 'ok'}
                      className={
                        w.failed
                          ? 'font-semibold text-rose-950 dark:text-rose-100'
                          : 'opacity-80'
                      }
                    >
                      {w.label}:{' '}
                      {w.detail ||
                        (w.failed
                          ? t('poolBreaker.resetWorkerFailed')
                          : w.skipped
                            ? t('poolBreaker.resetWorkerSkipped')
                            : t('poolBreaker.resetWorkerOk'))}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </div>
        <Button
          variant="destructive"
          size="sm"
          className="shrink-0 self-start"
          disabled={reset.isPending || justReset}
          onClick={onReset}
        >
          {t('poolBreaker.reset')}
        </Button>
      </div>
    </div>
  )
}
