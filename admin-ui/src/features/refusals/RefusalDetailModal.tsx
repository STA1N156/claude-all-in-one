import { useEffect, useMemo, useState } from 'react'
import { Archive, ArchiveRestore, Ban, Download } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ErrorNote } from '@/components/ui/error-note'
import { Modal } from '@/components/ui/modal'
import { Segment } from '@/components/ui/segment'
import { Select } from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { PayloadView, type PayloadMode } from '@/features/logs/PayloadView'
import { useI18n } from '@/lib/i18n'

import { useDisableKey, useRefusalDetail, useSaveReview, useSetKept } from './hooks'
import { sourceLabel, stripInlineMedia, VERDICT_KEYS, verdictBadge } from './present'
import { NO_END_USER, VERDICTS, type RefusalFacets, type RefusalItem, type RefusalVerdict } from './types'

interface Props {
  name: string | null
  onClose: () => void
  /** 详情里的「同会话 / 同来源 / 同系统提示」:关闭弹窗并按该维度筛选列表。 */
  onFacet: (facets: RefusalFacets) => void
}

function Meta({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="min-w-0 rounded-2xl bg-black/5 px-3 py-2 dark:bg-white/5">
      <p className="text-xs font-semibold text-muted-foreground">{label}</p>
      <div className="mt-0.5 break-all text-sm font-semibold">{children}</div>
    </div>
  )
}

function downloadJson(filename: string, data: unknown): void {
  const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  a.click()
  URL.revokeObjectURL(url)
}

function ReviewForm({ item }: { item: RefusalItem }) {
  const { t } = useI18n()
  const save = useSaveReview()
  const [verdict, setVerdict] = useState<RefusalVerdict>(item.verdict)
  const [note, setNote] = useState(item.note)
  useEffect(() => {
    setVerdict(item.verdict)
    setNote(item.note)
  }, [item.name, item.verdict, item.note])
  const dirty = verdict !== item.verdict || note.trim() !== item.note

  return (
    <div className="space-y-2 rounded-2xl border px-3 py-3">
      <p className="text-xs font-semibold text-muted-foreground">{t('refusals.detail.review')}</p>
      <div className="flex flex-wrap gap-1.5">
        {VERDICTS.map((v) => (
          <button
            key={v}
            type="button"
            onClick={() => setVerdict(verdict === v ? '' : v)}
            className={
              verdict === v
                ? 'rounded-full bg-ink px-3 py-1 text-xs font-semibold text-white dark:bg-acid dark:text-ink'
                : 'rounded-full border px-3 py-1 text-xs text-muted-foreground hover:bg-black/5 dark:hover:bg-white/5'
            }
          >
            {t(VERDICT_KEYS[v])}
          </button>
        ))}
      </div>
      <textarea
        value={note}
        onChange={(e) => setNote(e.target.value)}
        maxLength={2000}
        rows={2}
        placeholder={t('refusals.detail.notePlaceholder')}
        className="w-full rounded-2xl border bg-input px-3 py-2 text-sm focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/40"
      />
      <div className="flex flex-wrap items-center gap-2">
        <Button
          size="sm"
          variant="primary"
          disabled={!dirty || save.isPending}
          onClick={() => save.mutate({ name: item.name, verdict, note: note.trim() })}
        >
          {t('refusals.detail.save')}
        </Button>
        {(item.verdict || item.note) && (
          <Button
            size="sm"
            variant="outline"
            disabled={save.isPending}
            onClick={() => save.mutate({ name: item.name, verdict: '', note: '' })}
          >
            {t('refusals.detail.clear')}
          </Button>
        )}
        {save.isSuccess && !dirty && <span className="text-xs text-emerald-600">{t('refusals.detail.saved')}</span>}
      </div>
      {save.isError && <ErrorNote error={save.error} labelKey="common.actionFailed" />}
    </div>
  )
}

function Actions({ item, onFacet }: { item: RefusalItem; onFacet: Props['onFacet'] }) {
  const { t } = useI18n()
  const kept = useSetKept()
  const disable = useDisableKey()
  const [confirming, setConfirming] = useState(false)
  const keyLabel = item.key?.label || item.key_hash

  return (
    <div className="space-y-2">
      <div className="flex flex-wrap gap-2">
        <Button
          size="sm"
          variant="outline"
          disabled={kept.isPending || item.broken}
          onClick={() => kept.mutate({ name: item.name, kept: !item.kept })}
          className="flex items-center gap-1.5"
        >
          {item.kept ? <ArchiveRestore className="h-3.5 w-3.5" /> : <Archive className="h-3.5 w-3.5" />}
          {item.kept ? t('refusals.detail.unkeep') : t('refusals.detail.keep')}
        </Button>
        {item.conv_key && (
          <Button size="sm" variant="outline" onClick={() => onFacet({ conv: item.conv_key })}>
            {t('refusals.detail.sameConv')}
          </Button>
        )}
        {item.key_hash && (
          <Button
            size="sm"
            variant="outline"
            onClick={() => onFacet({ key: item.key_hash, end_user: item.end_user || NO_END_USER })}
          >
            {t('refusals.detail.sameSource')}
          </Button>
        )}
        {item.system_fp && (
          <Button size="sm" variant="outline" onClick={() => onFacet({ sysfp: item.system_fp })}>
            {t('refusals.detail.sameSystem')}
          </Button>
        )}
        {item.key && !item.key.disabled && !confirming && (
          <Button
            size="sm"
            variant="outline"
            onClick={() => setConfirming(true)}
            className="flex items-center gap-1.5 text-rose-600 dark:text-rose-300"
          >
            <Ban className="h-3.5 w-3.5" />
            {t('refusals.detail.disableKey')}
          </Button>
        )}
        {item.key?.disabled && <Badge variant="destructive">{t('refusals.detail.keyDisabled')}</Badge>}
      </div>
      {confirming && (
        <div className="space-y-2 rounded-2xl border border-rose-300 bg-rose-50 px-3 py-3 text-sm text-rose-700 dark:border-rose-400/30 dark:bg-rose-500/10 dark:text-rose-200">
          <p>{t('refusals.detail.disableKeyConfirm', { label: keyLabel })}</p>
          <div className="flex gap-2">
            <Button
              size="sm"
              variant="destructive"
              disabled={disable.isPending}
              onClick={() => disable.mutate(item.name, { onSettled: () => setConfirming(false) })}
            >
              {t('refusals.detail.disableKeyYes')}
            </Button>
            <Button size="sm" variant="outline" onClick={() => setConfirming(false)}>
              {t('refusals.detail.cancel')}
            </Button>
          </div>
        </div>
      )}
      {kept.isError && <ErrorNote error={kept.error} labelKey="common.actionFailed" />}
      {disable.isError && <ErrorNote error={disable.error} labelKey="common.actionFailed" />}
    </div>
  )
}

export function RefusalDetailModal({ name, onClose, onFacet }: Props) {
  const { t } = useI18n()
  const { data, isPending, isError, error } = useRefusalDetail(name)
  const [mode, setMode] = useState<PayloadMode>('formatted')
  const raw = useMemo(() => (data ? JSON.stringify(stripInlineMedia(data.body)) : ''), [data])
  const item = data?.item

  return (
    <Modal open={name !== null} onClose={onClose} title={t('refusals.detail.title')} className="md:max-w-4xl">
      {isError ? (
        <div className="mt-4">
          <ErrorNote error={error} />
        </div>
      ) : isPending || !item ? (
        <div className="mt-4 space-y-3">
          <Skeleton className="h-24 w-full" />
          <Skeleton className="h-64 w-full" />
        </div>
      ) : (
        <div className="mt-4 space-y-4">
          <div className="flex flex-wrap items-center gap-2">
            {verdictBadge(item.verdict, t)}
            {item.kept && <Badge variant="default">{t('refusals.keptBadge')}</Badge>}
            {item.category && <Badge variant="outline">{item.category}</Badge>}
            <span className="text-xs text-muted-foreground">{new Date(item.ts_ms).toLocaleString('zh-CN')}</span>
          </div>
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-3">
            <Meta label={t('refusals.col.model')}>
              <span className="font-mono">{item.model}</span>
            </Meta>
            <Meta label={t('refusals.detail.source')}>{sourceLabel(item, t)}</Meta>
            <Meta label={t('refusals.detail.client')}>{item.client || '—'}</Meta>
            <Meta label={t('refusals.detail.account')}>
              <span className="font-mono text-xs">{item.account_id || '—'}</span>
            </Meta>
            <Meta label={t('refusals.detail.conv')}>
              <span className="font-mono text-xs">{item.conv_key || '—'}</span>
            </Meta>
            <Meta label={t('refusals.detail.sysfp')}>
              <span className="font-mono text-xs">{item.system_fp || '—'}</span>
            </Meta>
          </div>
          <p className="text-xs text-muted-foreground">
            {t('refusals.size', { messages: item.messages, tools: item.tools, system: item.system_chars })}
          </p>
          {item.client_message && (
            <div className="rounded-2xl border border-rose-300 bg-rose-50 px-4 py-3 dark:border-rose-400/30 dark:bg-rose-500/10">
              <p className="text-xs font-semibold text-rose-700 dark:text-rose-300">{t('refusals.detail.message')}</p>
              <p className="mt-1 whitespace-pre-wrap break-words text-xs text-rose-700/90 dark:text-rose-200/90">
                {item.client_message}
              </p>
            </div>
          )}
          <ReviewForm item={item} />
          <Actions item={item} onFacet={onFacet} />
          <div className="space-y-2">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <Segment
                options={[
                  { value: 'formatted' as PayloadMode, label: t('refusals.detail.viewFormatted') },
                  { value: 'raw' as PayloadMode, label: t('refusals.detail.viewRaw') },
                ]}
                value={mode}
                onChange={setMode}
                mobileSelect={false}
              />
              <button
                type="button"
                onClick={() => downloadJson(item.name.replace(/\.gz$/, ''), { ...item, body: data.body })}
                className="inline-flex items-center gap-1 rounded-lg px-2 py-1 text-xs text-muted-foreground hover:bg-black/5 dark:hover:bg-white/5"
              >
                <Download className="h-3 w-3" />
                {t('refusals.detail.download')}
              </button>
            </div>
            {item.has_media && <p className="text-xs text-muted-foreground">{t('refusals.detail.mediaNote')}</p>}
            <PayloadView raw={raw} mode={mode} />
          </div>
        </div>
      )}
    </Modal>
  )
}

/** 结论下拉(列表筛选条用)。 */
export function VerdictSelect({
  value,
  onChange,
}: {
  value: string
  onChange: (v: string) => void
}) {
  const { t } = useI18n()
  return (
    <Select value={value} onChange={(e) => onChange(e.target.value)} className="w-40" aria-label={t('refusals.col.verdict')}>
      <option value="all">{t('refusals.verdict.all')}</option>
      <option value="none">{t('refusals.verdict.none')}</option>
      {VERDICTS.map((v) => (
        <option key={v} value={v}>
          {t(VERDICT_KEYS[v])}
        </option>
      ))}
    </Select>
  )
}
