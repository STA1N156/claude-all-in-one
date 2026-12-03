import { useState } from 'react'
import { KeyRound } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { Modal } from '@/components/ui/modal'
import { ResponsiveTable } from '@/components/ui/responsive-table'
import { GroupChip } from '@/features/groups/components/GroupChip'
import type { KeyUsage } from '@/features/usage/types'
import { useI18n } from '@/lib/i18n'
import { formatCompact, formatInt, maskKey } from '@/lib/utils'

import type { ApiKeyRow } from '../types'
import { CopyKeyButton } from './CopyKeyButton'
import { KeyRow } from './KeyRow'

interface KeysTableProps {
  data: ApiKeyRow[] | undefined
  loading: boolean
  usageByKey: Map<string, KeyUsage>
  usageLoading: boolean
  groupColors: Map<string, string>
  busyKey: string | null
  onToggleDisabled: (row: ApiKeyRow) => void
  onDelete: (key: string) => void
  onSaveLabel: (key: string, label: string) => void
  onManage: (row: ApiKeyRow) => void
}

export function KeysTable({
  data, loading, usageByKey, usageLoading, groupColors, busyKey,
  onToggleDisabled, onDelete, onSaveLabel, onManage,
}: KeysTableProps) {
  const { t, lang } = useI18n()
  const [labelRow, setLabelRow] = useState<ApiKeyRow | null>(null)
  const [labelDraft, setLabelDraft] = useState('')
  const rows = data ?? []
  const desktopColumns = [
    { id: 'key', label: t('table.key') }, { id: 'label', label: t('table.label') },
    { id: 'group', label: t('table.group') }, { id: 'status', label: t('table.status') },
    { id: 'quota', label: t('table.quota') }, { id: 'created', label: t('table.createdAt') },
    { id: 'requests', label: t('table.requests'), right: true }, { id: 'tokens', label: t('table.tokens'), right: true },
    { id: 'actions', label: t('table.actions'), right: true },
  ].map((column) => ({ ...column, render: () => null }))

  return (
    <Card className="overflow-visible md:overflow-hidden">
      <div className="flex items-center justify-between border-b border-black/5 px-5 py-4 dark:border-white/5">
        <div className="flex items-center gap-2"><KeyRound className="h-4 w-4 text-primary" /><h2 className="text-sm font-semibold">{t('keys.listTitle')}</h2></div>
        {!loading && <Badge variant="muted">{rows.length}</Badge>}
      </div>
      <ResponsiveTable
        rows={rows}
        rowKey={(row) => row.key}
        loading={loading}
        empty={t('keys.empty')}
        desktopColumns={desktopColumns}
        desktopRows={rows.map((row) => (
          <KeyRow key={row.key} row={row} usage={usageByKey.get(row.key)} usageLoading={usageLoading}
            groupColor={groupColors.get(row.group_name)} busy={busyKey === row.key}
            onToggleDisabled={onToggleDisabled} onDelete={onDelete} onSaveLabel={onSaveLabel} onManage={onManage} />
        ))}
        mobileStatus={(row) => <Badge variant={row.disabled ? 'destructive' : 'success'}>{row.disabled ? t('keys.status.disabled') : t('keys.status.enabled')}</Badge>}
        actions={(row) => [
          { id: 'manage', label: t('keys.action.quota'), onSelect: () => onManage(row), disabled: busyKey === row.key },
          { id: 'label', label: t('keys.action.editLabel'), onSelect: () => { setLabelRow(row); setLabelDraft(row.label ?? '') }, disabled: busyKey === row.key },
          { id: 'toggle', label: row.disabled ? t('keys.action.enable') : t('keys.action.disable'), onSelect: () => onToggleDisabled(row), disabled: busyKey === row.key },
          { id: 'delete', label: t('keys.action.delete'), onSelect: () => onDelete(row.key), disabled: busyKey === row.key, destructive: true, confirmLabel: t('keys.delete.hint') },
        ]}
        columns={[
          { id: 'key', label: t('table.key'), priority: 'primary', render: (row) => <span className="inline-flex max-w-full items-center gap-1"><code className="break-all rounded bg-muted px-2 py-1 font-mono text-xs">{maskKey(row.key)}</code><CopyKeyButton value={row.key} /></span> },
          { id: 'label', label: t('table.label'), render: (row) => row.label || '—' },
          { id: 'group', label: t('table.group'), render: (row) => <GroupChip name={row.group_name} color={groupColors.get(row.group_name)} /> },
          { id: 'quota', label: t('table.quota'), render: (row) => row.quota_tokens === null ? t('keys.quota.unlimited') : `${formatCompact(row.used_tokens)}/${formatCompact(row.quota_tokens)}` },
          { id: 'requests', label: t('table.requests'), render: (row) => usageLoading ? '…' : usageByKey.has(row.key) ? formatInt(usageByKey.get(row.key)!.requests) : '—' },
          { id: 'tokens', label: t('table.tokens'), render: (row) => { const usage = usageByKey.get(row.key); return usage ? formatCompact(usage.input_tokens + usage.output_tokens) : '—' } },
          { id: 'created', label: t('table.createdAt'), render: (row) => new Date(row.created_at * 1000).toLocaleDateString(lang === 'zh' ? 'zh-CN' : 'en-US') },
        ]}
      />
      <Modal open={labelRow !== null} onClose={() => setLabelRow(null)} title={t('keys.action.editLabel')}>
        <form className="mt-4 space-y-4" onSubmit={(event) => {
          event.preventDefault()
          if (labelRow && labelDraft.trim() !== (labelRow.label ?? '')) onSaveLabel(labelRow.key, labelDraft.trim())
          setLabelRow(null)
        }}>
          <input autoFocus value={labelDraft} onChange={(event) => setLabelDraft(event.target.value)} placeholder={t('keys.label.placeholder')} className="w-full rounded-2xl border bg-input px-4 py-2.5 text-sm" />
          <div className="flex justify-end gap-2">
            <Button type="button" variant="ghost" onClick={() => setLabelRow(null)}>{t('common.cancel')}</Button>
            <Button type="submit">{t('keys.label.save')}</Button>
          </div>
        </form>
      </Modal>
    </Card>
  )
}
