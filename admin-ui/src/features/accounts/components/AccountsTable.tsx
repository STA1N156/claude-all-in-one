import { useState, type ReactNode } from 'react'
import { Users } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Card } from '@/components/ui/card'
import { ResponsiveTable, type ResponsiveAction } from '@/components/ui/responsive-table'
import type { WindowCost } from '@/features/usage/types'
import { copyText } from '@/lib/clipboard'
import { useI18n } from '@/lib/i18n'
import { useMediaQuery } from '@/lib/useMediaQuery'

import { exportAccount, type AccountExportFormat } from '../api'
import type { KiloGptLinkView } from '../kilo-link'
import { isAgyLaneInactive, type QuotaKind } from '../lib'
import { collectMobilePoolNames, mobilePoolGridStyle, shouldShowMobilePoolHeader } from '../mobile-quota'
import type { AccountRow, AccountRuntimeEntry, UpdateAccountPayload } from '../types'
import { AccountMobileRow } from './AccountMobileRow'
import { AccountTableRow, resolveQuotaFetchTarget, type RuntimeQueryState } from './AccountTableRow'
import { pendingRedeemIdOf } from './ResetCreditDialog'

interface AccountsTableProps {
  data: AccountRow[] | undefined
  loading: boolean
  empty?: ReactNode
  runtimeByAccount: Map<string, AccountRuntimeEntry>
  runtimeState: RuntimeQueryState
  groupColors: Map<string, string>
  providerFilter?: string
  quotaKind: QuotaKind
  showOnDemand: boolean
  loggedCreditsByAccount: Map<string, number> | undefined
  windowCosts?: Map<string, WindowCost> | undefined
  busyId: string | null
  onToggleDisabled: (row: AccountRow) => void
  onEdit: (row: AccountRow) => void
  onDelete: (id: string) => void
  onReset: (id: string) => void
  onRefresh: (id: string) => void
  onFetchQuota?: (id: string) => void
  onViewModels: (row: AccountRow) => void
  onEditOnDemand: (row: AccountRow) => void
  onUseResetCard?: (row: AccountRow, anchor: HTMLButtonElement) => void
  onTestChat: (row: AccountRow) => void
  onResetCredit: (row: AccountRow) => void
  onReauth?: (row: AccountRow) => void
  onUpdateGooglePlan?: (id: string, patch: UpdateAccountPayload) => unknown | Promise<unknown>
  onResetGooglePlan?: (id: string) => void
  onBindGooglePlan?: (row: AccountRow) => void
  kiloGptLinks?: Map<string, KiloGptLinkView>
}

export function AccountsTable(props: AccountsTableProps) {
  const {
    data, loading, empty, runtimeByAccount, runtimeState, groupColors, providerFilter = 'all', quotaKind, showOnDemand,
    loggedCreditsByAccount, windowCosts, busyId, onToggleDisabled, onEdit, onDelete,
    onReset, onRefresh, onFetchQuota, onViewModels, onEditOnDemand, onUseResetCard, onTestChat, onResetCredit, onReauth,
    onUpdateGooglePlan, onResetGooglePlan, onBindGooglePlan, kiloGptLinks,
  } = props
  const { t } = useI18n()
  const [copyState, setCopyState] = useState<'idle' | 'pending' | 'copied' | 'failed'>('idle')
  const desktop = useMediaQuery('(min-width: 768px)')
  const showResetCards = (data ?? []).some((r) => r.provider === 'claude-dario')
  const rows = data ?? []
  const runtimeFor = (row: AccountRow) => runtimeByAccount.get(row.account_id)
  const poolNames = collectMobilePoolNames(rows, runtimeByAccount)
  const showPoolHeader = shouldShowMobilePoolHeader(providerFilter, rows) && poolNames.length > 0
  const labels = {
    id: t('table.accountId'), group: t('table.group'), provider: t('table.provider'),
    status: t('table.status'), concurrency: t('table.concurrency'), rpm: t('table.rpm'),
  }

  const desktopColumns = [
    { id: 'account', label: labels.id }, { id: 'group', label: labels.group },
    { id: 'provider', label: labels.provider }, { id: 'status', label: labels.status },
    { id: 'quota', label: quotaKind === 'windows' ? t('table.quotaWindows') : quotaKind === 'credits' ? t('table.credits') : t('table.quota'), right: true },
    ...(showOnDemand ? [{ id: 'ondemand', label: t('table.onDemand'), right: true }] : []),
    ...(showResetCards ? [{ id: 'resetCards', label: t('table.resetCards'), right: true }] : []),
    { id: 'concurrency', label: labels.concurrency, right: true }, { id: 'rpm', label: labels.rpm, right: true },
    { id: 'queue', label: t('table.queue'), right: true }, { id: 'priority', label: t('table.priority'), right: true },
    { id: 'failures', label: t('table.failures'), right: true }, { id: 'totals', label: t('table.totalSuccessFail'), right: true },
    { id: 'actions', label: t('table.actions'), right: true },
  ].map((column) => ({ ...column, render: () => null }))

  const copyAccount = async (id: string, format: AccountExportFormat) => {
    setCopyState('pending')
    try {
      setCopyState(await copyText(await exportAccount(id, format)) ? 'copied' : 'failed')
    } catch {
      setCopyState('failed')
    }
  }

  const copyActions = (row: AccountRow): ResponsiveAction[] => {
    if (row.provider !== 'kiro') return []
    const disabled = copyState === 'pending' || busyId === row.account_id
    const actions: ResponsiveAction[] = [{
      id: 'copy-json',
      label: t('accounts.action.copyJson'),
      onSelect: () => { void copyAccount(row.account_id, 'json') },
      disabled,
    }]
    if (row.kiro_effective_profile === 'cli_api_key_39') {
      actions.push({
        id: 'copy-key',
        label: t('accounts.action.copyKey'),
        onSelect: () => { void copyAccount(row.account_id, 'key') },
        disabled,
      })
    }
    return actions
  }

  const isRowBusy = (row: AccountRow) => {
    if (busyId === row.account_id) return true
    const kiloLink = kiloGptLinks?.get(row.account_id)
    return Boolean(kiloLink?.mode === 'codex' && kiloLink.codexAccountId && busyId === kiloLink.codexAccountId)
  }

  const mobileActions = (row: AccountRow): ResponsiveAction[] => {
    const runtime = runtimeFor(row)
    const busy = isRowBusy(row)
    const agyLaneInactive = isAgyLaneInactive(row, runtime)
    const kiloLink = kiloGptLinks?.get(row.account_id)
    const quotaTarget = onFetchQuota ? resolveQuotaFetchTarget(row, agyLaneInactive, kiloLink) : null
    const actions: ResponsiveAction[] = []
    if (['kiro', 'cursor', 'agy', 'google-plan', 'kilo'].includes(row.provider)) actions.push({ id: 'models', label: t('accounts.action.viewModels'), onSelect: () => onViewModels(row), disabled: busy })
    if (row.provider === 'google-plan' || row.provider === 'codex' || row.provider === 'kilo') {
      actions.push({
        id: 'reauth',
        label:
          row.provider === 'kilo'
            ? t('accounts.kilo.dialog.reauthTitle')
            : row.provider === 'codex'
              ? t('accounts.action.reauthCodex')
              : t('accounts.action.reauth'),
        onSelect: () => onReauth?.(row),
        disabled: busy,
      })
    }
    if (row.provider === 'cursor') actions.push({ id: 'ondemand', label: t('table.onDemand'), onSelect: () => onEditOnDemand(row), disabled: busy })
    if (!agyLaneInactive) {
      actions.push({ id: 'testchat', label: t('accounts.testChat.title'), onSelect: () => onTestChat(row), disabled: busy })
    }
    const credits = runtime?.online ? (runtime.status.quota?.reset_credits ?? 0) : 0
    if (credits > 0 || pendingRedeemIdOf(row.account_id) !== undefined) {
      actions.push({ id: 'resetcredit', label: t('accounts.resetCredit.action', { n: credits }), onSelect: () => onResetCredit(row), disabled: busy })
    }
    if (quotaTarget && onFetchQuota) {
      actions.push({
        id: 'quota',
        label: t(
          quotaTarget.linkedCodex
            ? 'accounts.action.fetchLinkedCodexQuotaShort'
            : 'accounts.action.fetchQuotaShort',
        ),
        onSelect: () => onFetchQuota(quotaTarget.targetId),
        disabled: busy,
      })
    }
    if (!agyLaneInactive) {
      actions.push({ id: 'refresh', label: t('accounts.action.refresh'), onSelect: () => onRefresh(row.account_id), disabled: busy })
    }
    actions.push(
      { id: 'toggle', label: row.disabled ? t('accounts.action.enable') : t('accounts.action.disable'), onSelect: () => onToggleDisabled(row), disabled: busy },
      ...copyActions(row),
      { id: 'edit', label: t('accounts.action.edit'), onSelect: () => onEdit(row), disabled: busy },
      { id: 'delete', label: t('accounts.action.delete'), onSelect: () => onDelete(row.account_id), disabled: busy, destructive: true, confirmLabel: t('accounts.delete.hint') },
    )
    const canReset = runtime?.online === true && ((runtime.status.disabled && runtime.status.reason !== '' && runtime.status.reason !== 'config') || runtime.status.failure_count > 0 || (runtime.status.model_unavailable?.length ?? 0) > 0)
    if (canReset) actions.splice(1, 0, { id: 'reset', label: t('accounts.action.reset'), onSelect: () => onReset(row.account_id), disabled: busy })
    return actions
  }

  const copyNotice = (copyState === 'copied' || copyState === 'failed') && (
    <p role="status" className="px-3 py-2 text-xs text-muted-foreground">
      {t(copyState === 'copied' ? 'keys.action.copied' : 'accounts.action.copyFailed')}
    </p>
  )

  const table = (
    <ResponsiveTable
      rows={rows}
      rowKey={(row) => row.account_id}
      loading={loading}
      empty={empty ?? t('accounts.empty')}
      columns={desktopColumns}
      desktopColumns={desktopColumns}
      mobileRow={(row) => (
        <AccountMobileRow
          row={row}
          runtime={runtimeFor(row)}
          runtimeState={runtimeState}
          groupColors={groupColors}
          providerFilter={providerFilter}
          actions={mobileActions(row)}
          poolNames={poolNames}
          windowCosts={windowCosts}
          busy={isRowBusy(row)}
          onUpdateGooglePlan={onUpdateGooglePlan}
          onResetGooglePlan={onResetGooglePlan}
          onBindGooglePlan={onBindGooglePlan}
          kiloGptLink={kiloGptLinks?.get(row.account_id)}
        />
      )}
      desktopRows={rows.map((row) => (
        <AccountTableRow key={row.account_id} row={row} runtime={runtimeFor(row)} runtimeState={runtimeState}
          groupColors={groupColors} quotaKind={quotaKind} showOnDemand={showOnDemand} showResetCards={showResetCards}
          loggedCredits={loggedCreditsByAccount === undefined || row.provider !== 'kiro' ? undefined : (loggedCreditsByAccount.get(row.account_id) ?? 0)}
          windowCosts={windowCosts} busy={isRowBusy(row)} onToggleDisabled={onToggleDisabled}
          copyActions={copyActions(row)} onEdit={onEdit} onDelete={onDelete} onReset={onReset} onRefresh={onRefresh} onFetchQuota={onFetchQuota}
          onViewModels={onViewModels} onEditOnDemand={onEditOnDemand} onUseResetCard={onUseResetCard}
          onTestChat={onTestChat} onResetCredit={onResetCredit} onReauth={onReauth}
          colSpan={desktopColumns.length} onUpdateGooglePlan={onUpdateGooglePlan}
          onResetGooglePlan={onResetGooglePlan} onBindGooglePlan={onBindGooglePlan}
          kiloGptLink={kiloGptLinks?.get(row.account_id)} />
      ))}
    />
  )

  if (!desktop) {
    return (
      <Card data-account-list className="overflow-visible">
        {showPoolHeader && (
          <div
            data-mobile-pool-header
            className="sticky top-0 z-10 grid gap-2 rounded-t-2xl border-b border-border bg-card px-3 py-2 text-xs text-muted-foreground"
            style={mobilePoolGridStyle(poolNames.length)}
          >
            {poolNames.map((name) => <span key={name} className="truncate" data-mobile-pool-heading={name}>{name}</span>)}
          </div>
        )}
        {copyNotice}
        {table}
      </Card>
    )
  }

  return (
    <Card className="overflow-visible md:overflow-hidden">
      <div className="flex items-center justify-between border-b border-black/5 px-3 py-2 dark:border-white/5 md:px-5 md:py-4">
        <div className="flex items-center gap-2"><Users className="h-4 w-4 text-primary" /><h2 className="text-sm font-semibold">{t('accounts.listTitle')}</h2></div>
        {!loading && <Badge variant="muted">{rows.length}</Badge>}
      </div>
      {copyNotice}
      <div data-account-list>{table}</div>
    </Card>
  )
}
