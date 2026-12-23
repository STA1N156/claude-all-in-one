import { AlertTriangle, Link2 } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { useI18n } from '@/lib/i18n'
import { cn } from '@/lib/utils'

import type { AccountDisplayStatus } from '../types'
import type { KiloGptLinkView } from '../kilo-link'
import { formatQuotaTime } from '../quota'

function formatAbnormalCodexStatus(
  status: AccountDisplayStatus | null,
  t: ReturnType<typeof useI18n>['t'],
): { label: string; severe: boolean } | null {
  if (!status || status.kind === 'ok') return null
  switch (status.kind) {
    case 'disabled':
      return { label: t('accounts.kilo.linkedCodexStatusDisabled'), severe: false }
    case 'offline':
      return { label: t('accounts.kilo.linkedCodexStatusOffline'), severe: true }
    case 'rate_limited':
      return { label: `${t('accounts.status.rateLimited')} ${status.secs}s`, severe: false }
    case 'quota_window':
      return { label: t('accounts.status.quotaExhausted'), severe: false }
    case 'quota_exhausted':
      return { label: t('accounts.status.quotaExhausted'), severe: false }
    case 'suspended':
      return { label: `${t('accounts.status.suspended')} ${status.secs}s`, severe: true }
    case 'invalid_refresh_token':
      return { label: t('accounts.status.invalidToken'), severe: true }
    case 'too_many_failures':
      return { label: t('accounts.status.tooManyFailures'), severe: true }
    case 'empty_response':
      return { label: `${t('accounts.status.emptyResponse')} ${status.secs}s`, severe: false }
    case 'probation':
      return { label: t('accounts.status.probation'), severe: false }
    case 'retired':
      return { label: t('accounts.status.retired'), severe: false }
    case 'lane_blocked':
      return { label: t('accounts.gp.pillBlocked'), severe: false }
  }
}

function codexStatusDotClass(view: KiloGptLinkView): string {
  const kind = view.codexStatus?.kind
  if (kind === 'ok') return 'bg-success'
  if (
    kind === 'rate_limited' ||
    kind === 'quota_window' ||
    kind === 'empty_response' ||
    kind === 'suspended' ||
    kind === 'probation'
  ) {
    return 'bg-warning'
  }
  if (kind === 'disabled' || kind === 'retired' || kind === 'quota_exhausted') {
    return 'bg-muted-foreground/60'
  }
  return 'bg-destructive'
}

/**
 * Kilo 账号行内徽章组（展示在桌面端「渠道」列与移动端摘要区域）：
 * - BYOK 模型验证状态（含 gpt-6.3-astra 标识与悬停核验模型预览）
 * - 关联的 ChatGPT / Codex 账号信息（邮箱/ID + 套餐档位 + 池内 Codex 实时状态圆点）
 * - 多启用 Kilo 号重复绑定同一 GPT/Codex 额度池的告警徽章
 */
export function KiloProviderBadges({ view }: { view: KiloGptLinkView }) {
  const { t } = useI18n()

  const verifiedDate = view.byokVerifiedAt ? new Date(view.byokVerifiedAt) : null
  const verifiedTimeText =
    verifiedDate && !Number.isNaN(verifiedDate.getTime())
      ? verifiedDate.toLocaleString()
      : null

  const byokTitle = [
    view.byokModelCount != null
      ? t('accounts.kilo.byokHint', { n: view.byokModelCount })
      : null,
    verifiedTimeText
      ? t('accounts.kilo.byokVerifiedAt', { time: verifiedTimeText })
      : null,
    view.byokModelsPreview.length > 0
      ? t('accounts.kilo.byokPreview', { models: view.byokModelsPreview.join(', ') })
      : null,
  ]
    .filter(Boolean)
    .join('\n')

  const abnormalCodex = view.mode === 'codex' ? formatAbnormalCodexStatus(view.codexStatus, t) : null

  const linkTitleParts = [
    view.codexAccountId ? `Codex: ${view.codexAccountId}` : null,
    abnormalCodex ? t('accounts.kilo.linkedCodexStatusAlert', { status: abnormalCodex.label }) : null,
    view.gptEmail ? `GPT: ${view.gptEmail}` : null,
    view.gptPlan ? `Plan: ${view.gptPlan}` : null,
    view.note ? view.note : null,
  ].filter(Boolean)

  return (
    <>
      {view.hasGpt63Astra === true ? (
        <Badge
          variant="success"
          data-kilo-byok-badge="astra"
          title={byokTitle || undefined}
        >
          {t('accounts.kilo.byokAstra')}
        </Badge>
      ) : view.byokModelCount != null && view.byokModelCount > 0 ? (
        <Badge
          variant="muted"
          data-kilo-byok-badge="models"
          title={byokTitle || undefined}
        >
          {t('accounts.kilo.byokModels', { n: view.byokModelCount })}
        </Badge>
      ) : null}

      {view.mode === 'codex' && (
        <Badge
          variant="muted"
          data-kilo-gpt-link="codex"
          title={linkTitleParts.join('\n') || undefined}
          className="max-w-[14rem] gap-1"
        >
          <span
            className={cn('h-1.5 w-1.5 shrink-0 rounded-full', codexStatusDotClass(view))}
            aria-hidden="true"
          />
          <Link2 className="h-3 w-3 shrink-0 text-primary" />
          <span className="truncate">
            {view.gptEmail ?? view.codexAccountId}
          </span>
          {view.gptPlan && (
            <span className="shrink-0 font-semibold text-foreground">{view.gptPlan}</span>
          )}
        </Badge>
      )}

      {view.mode === 'codex_missing' && view.codexAccountId && (
        <Badge
          variant="warning"
          data-kilo-gpt-link="codex_missing"
          title={linkTitleParts.join('\n') || undefined}
        >
          {t('accounts.kilo.linkedCodexMissing', { id: view.codexAccountId })}
        </Badge>
      )}

      {view.mode === 'external' && (
        <Badge
          variant="muted"
          data-kilo-gpt-link="external"
          title={linkTitleParts.join('\n') || undefined}
          className="max-w-[14rem] gap-1"
        >
          <Link2 className="h-3 w-3 shrink-0 text-muted-foreground" />
          <span className="truncate">
            {view.gptEmail ?? view.note ?? t('accounts.kilo.linkedGpt')}
          </span>
          {view.gptPlan && (
            <span className="shrink-0 font-semibold text-foreground">{view.gptPlan}</span>
          )}
        </Badge>
      )}

      {view.duplicatePeerIds.length > 0 && (
        <Badge
          variant="warning"
          data-kilo-gpt-duplicate
          title={t('accounts.kilo.dupGptHint', {
            peers: view.duplicatePeerIds.join(', '),
          })}
          className="gap-1"
        >
          <AlertTriangle className="h-3 w-3 shrink-0" />
          {t('accounts.kilo.dupGptBadge', { n: view.duplicatePeerIds.length + 1 })}
        </Badge>
      )}

      {view.differsProxyFromCodex && view.codexAccountId && (
        <Badge
          variant="warning"
          data-kilo-diff-proxy
          title={t('accounts.kilo.diffProxyHint', { id: view.codexAccountId })}
          className="gap-1"
        >
          <AlertTriangle className="h-3 w-3 shrink-0" />
          {t('accounts.kilo.diffProxyBadge')}
        </Badge>
      )}
    </>
  )
}

/**
 * Kilo 账号「配额」列下方附带的关联 ChatGPT (Codex) 实时额度摘要（纯本地聚合，零上游探测）。
 * - 关联了池内 Codex 且有 5h/周窗口：并排展示 GPT 实时用量百分比与重置时间提示；
 * - 关联了池内 Codex 但尚无窗口：展示 Codex 状态或暂无快照；
 * - 未关联池内 Codex 但登记了池外 GPT：若传入 showExternal 则展示精简标签。
 */
export function KiloLinkedGptQuotaBlock({
  view,
  withDivider = false,
  align = 'right',
}: {
  view: KiloGptLinkView
  withDivider?: boolean
  align?: 'left' | 'right'
}) {
  const { t, lang } = useI18n()

  if (view.mode !== 'codex') {
    return null
  }

  const headerLabel = [
    'GPT',
    view.gptPlan,
    view.gptEmail ?? view.codexAccountId,
  ]
    .filter(Boolean)
    .join(' · ')

  const abnormalCodex = formatAbnormalCodexStatus(view.codexStatus, t)

  const titleLines = [
    `${t('accounts.kilo.linkedGpt')}: ${view.codexAccountId ?? ''}`,
    abnormalCodex ? t('accounts.kilo.linkedCodexStatusAlert', { status: abnormalCodex.label }) : null,
    view.gptEmail ? `Email: ${view.gptEmail}` : null,
    view.gptPlan ? `Plan: ${view.gptPlan}` : null,
    ...view.codexWindows.map((w) => {
      const resetText =
        w.reset_at != null ? ` · ${formatQuotaTime(w.reset_at, lang) ?? ''}` : ''
      return `${w.label} ${Math.round(w.percent_used)}%${resetText}`
    }),
    view.note ? view.note : null,
  ].filter(Boolean)

  return (
    <div
      data-kilo-linked-gpt-quota={view.codexAccountId ?? undefined}
      title={titleLines.join('\n') || undefined}
      className={cn(
        'text-xs tabular-nums',
        align === 'right' ? 'text-right' : 'text-left',
        withDivider && 'mt-1.5 border-t border-border/50 pt-1',
      )}
    >
      <div
        className={cn(
          'flex items-center gap-1 text-muted-foreground',
          align === 'right' ? 'justify-end' : 'justify-start',
        )}
      >
        <span
          className={cn('h-1.5 w-1.5 shrink-0 rounded-full', codexStatusDotClass(view))}
          aria-hidden="true"
        />
        <span className="max-w-[13rem] truncate">{headerLabel}</span>
      </div>
      {abnormalCodex && (
        <div
          data-kilo-linked-codex-status={view.codexStatus?.kind}
          className={cn(
            'text-[11px] font-medium',
            abnormalCodex.severe ? 'text-destructive' : 'text-amber-600 dark:text-amber-400',
          )}
        >
          {abnormalCodex.label}
        </div>
      )}
      {view.codexWindows.length > 0 ? (
        <div className="whitespace-nowrap">
          {view.codexWindows.map((w, idx) => (
            <span key={`${w.label}-${idx}`}>
              {idx > 0 && <span className="text-muted-foreground"> · </span>}
              <span className="text-muted-foreground">{w.label} </span>
              <span
                className={cn(
                  'font-medium',
                  w.percent_used >= 90 ? 'text-destructive' : 'text-foreground',
                )}
              >
                {Math.round(w.percent_used)}%
              </span>
            </span>
          ))}
        </div>
      ) : !abnormalCodex ? (
        <div className="text-muted-foreground">{t('accounts.kilo.linkedCodexNoWindows')}</div>
      ) : null}
    </div>
  )
}
