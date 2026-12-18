import { Badge } from '@/components/ui/badge'
import { useI18n } from '@/lib/i18n'

import type { AccountDisplayStatus } from '../types'

/** 运行状态徽章：灰（停用/退役/周期额度用完）、绿（正常）、橙（冷却）、红（需人工处理）。 */
export function AccountStatusBadge({
  status,
  lanePrefix,
}: {
  status: AccountDisplayStatus
  /** 当主状态列实际展示的是子通道（如 AGY 已关、纯 3P 模式）状态时，附加通道前缀避免误判为主通道锁定。 */
  lanePrefix?: string
}) {
  const { t } = useI18n()
  const withPrefix = (text: string) => (lanePrefix ? `${lanePrefix} ${text}` : text)

  switch (status.kind) {
    case 'disabled':
      return <Badge variant="muted">{t('accounts.status.disabled')}</Badge>
    case 'offline':
      return <Badge variant="destructive">{t('accounts.status.offline')}</Badge>
    case 'ok':
      return <Badge variant="success">{t('accounts.status.normal')}</Badge>
    case 'probation':
      return <Badge variant="warning">{t('accounts.status.probation')}</Badge>
    case 'lane_blocked':
      if (status.reason === 'pool_breaker') {
        return (
          <Badge variant="destructive" title={t('accounts.gp.blockedNotice.pool_breaker')}>
            {t('accounts.gp.pillPoolBreaker')}
          </Badge>
        )
      }
      if (status.reason === 'protocol_guard') {
        return (
          <Badge variant="warning" title={t('accounts.gp.blockedNotice.protocol_guard')}>
            {t('accounts.gp.pillProtocolGuard')}
          </Badge>
        )
      }
      return (
        <Badge variant="warning" title={t('accounts.gp.blockedNotice.not_routable')}>
          {t('accounts.gp.pillBlocked')}
        </Badge>
      )
    case 'suspended':
      return (
        <Badge variant="warning">
          {withPrefix(`${t('accounts.status.suspended')} ${status.secs}s`)}
        </Badge>
      )
    case 'retired':
      return <Badge variant="muted">{t('accounts.status.retired')}</Badge>
    case 'rate_limited':
      return (
        <Badge variant="warning">
          {withPrefix(`${t('accounts.status.rateLimited')} ${status.secs}s`)}
        </Badge>
      )
    case 'empty_response':
      return (
        <Badge variant="warning">
          {withPrefix(`${t('accounts.status.emptyResponse')} ${status.secs}s`)}
        </Badge>
      )
    case 'quota_exhausted':
      return <Badge variant="muted">{withPrefix(t('accounts.status.quotaExhausted'))}</Badge>
    case 'quota_window': {
      // 冷却可能长达数小时到数天:显示恢复时刻比显示秒数直观。
      const at = new Date(Date.now() + status.secs * 1000)
      const sameDay = at.toDateString() === new Date().toDateString()
      const when = at.toLocaleString(undefined, sameDay
        ? { hour: '2-digit', minute: '2-digit' }
        : { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit' })
      return (
        <Badge variant="warning" title={t('accounts.status.quotaWindowHint')}>
          {withPrefix(t('accounts.status.quotaWindow', { when }))}
        </Badge>
      )
    }
    case 'invalid_refresh_token':
      return <Badge variant="destructive">{withPrefix(t('accounts.status.invalidToken'))}</Badge>
    case 'too_many_failures':
      return <Badge variant="destructive">{withPrefix(t('accounts.status.tooManyFailures'))}</Badge>
  }
}
