import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { Button } from '@/components/ui/button'
import { ErrorNote } from '@/components/ui/error-note'
import { useI18n } from '@/lib/i18n'
import { useRedeemResetCard } from '../hooks'
import { beginResetCardAttempt, finishResetCardAttempt, formatQuotaTime, formatResetCardName, formatResetCardScope, isFableResetCard, pendingResetCardAttempt, redeemableResetCards, summarizeResetCards } from '../quota'
import type { ResetCards, ResetGrant } from '../types'

export function ResetCardPopover({ accountId, anchor, cards, onClose }: {
  accountId: string; anchor: HTMLButtonElement; cards: ResetCards | null | undefined; onClose: () => void
}) {
  const { t, lang } = useI18n()
  const mutation = useRedeemResetCard()
  const [storageError, setStorageError] = useState<Error | null>(null)
  const panel = useRef<HTMLDivElement>(null)
  const cancel = useRef<HTMLButtonElement>(null)
  const submitting = useRef(false)
  const id = useId()
  const [position, setPosition] = useState({ left: 0, top: 0, arrow: 24, above: true })
  const now = Math.floor(Date.now() / 1000)
  const usable = redeemableResetCards(cards, now)
  const [selectedId, setSelectedId] = useState<string | null>(() => usable.length === 1 ? usable[0].id : null)
  const [selectionChanged, setSelectionChanged] = useState(false)
  const pending = pendingResetCardAttempt(accountId)
  const selectedGrant = usable.find((g) => g.id === selectedId)
  const grant = pending ? cards?.grants.find((g) => g.id === pending.grant_id) : selectedGrant
  const unresolved = mutation.data && ['unconfirmed', 'unavailable'].includes(mutation.data.result)
  const settled = mutation.data && !unresolved
  const messages: Record<string, string> = {
    reset: t('quota.resultReset'), already_used: t('quota.resultUsed'),
    not_limited: t('quota.resultNotLimited'), cooldown: t('quota.resultCooldown'),
    ineligible: t('quota.resultIneligible'), unavailable: t('quota.resultUnknown'),
    unconfirmed: t('quota.resultUnknown'), rate_limited: t('quota.resultRateLimited'),
    signed_out: t('quota.resultSignedOut'), profile_unavailable: t('quota.resultProfile'),
  }
  const submit = () => {
    if (submitting.current || mutation.isPending || settled) return
    if (!pending && !redeemableResetCards(cards, Math.floor(Date.now() / 1000)).some((g) => g.id === selectedId)) {
      setSelectedId(null)
      setSelectionChanged(true)
      return
    }
    let attempt
    setStorageError(null)
    try { attempt = beginResetCardAttempt(accountId, pending?.grant_id ?? selectedId!) }
    catch (error) { setStorageError(error as Error); return }
    submitting.current = true
    mutation.mutate({ id: accountId, ...attempt }, { onSuccess: (result) => {
      if (!['unconfirmed', 'unavailable'].includes(result.result)) finishResetCardAttempt(accountId)
    }, onSettled: () => { submitting.current = false } })
  }
  const close = () => { if (!mutation.isPending) onClose() }

  useEffect(() => {
    if (selectedId !== null && !selectedGrant && !pending && !mutation.isPending && !settled) {
      setSelectedId(null)
      setSelectionChanged(true)
    }
  }, [selectedId, selectedGrant, pending, mutation.isPending, settled])

  useLayoutEffect(() => {
    const place = () => {
      if (!anchor.isConnected) { onClose(); return }
      const button = anchor.getBoundingClientRect()
      const box = panel.current!.getBoundingClientRect()
      const left = Math.max(12, Math.min(button.right - box.width, window.innerWidth - box.width - 12))
      const above = button.top >= box.height + 22
      const top = Math.max(12, above ? button.top - box.height - 10
        : Math.min(button.bottom + 10, window.innerHeight - box.height - 12))
      const arrow = Math.max(20, Math.min(button.left + button.width / 2 - left, box.width - 20))
      setPosition({ left, top, arrow, above })
    }
    place()
    window.addEventListener('resize', place)
    window.addEventListener('scroll', place, true)
    return () => {
      window.removeEventListener('resize', place)
      window.removeEventListener('scroll', place, true)
    }
  }, [anchor, onClose, cards, selectedId, selectionChanged, mutation.data, mutation.isPending, mutation.error, storageError, lang])

  useEffect(() => {
    cancel.current?.focus()
    anchor.setAttribute('aria-expanded', 'true')
    anchor.setAttribute('aria-controls', id)
    return () => {
      anchor.setAttribute('aria-expanded', 'false')
      anchor.removeAttribute('aria-controls')
    }
  }, [anchor, id])

  useEffect(() => {
    const outside = (event: PointerEvent) => {
      if (!mutation.isPending && !panel.current?.contains(event.target as Node)
        && !anchor.contains(event.target as Node)) onClose()
    }
    const escape = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !mutation.isPending) { onClose(); anchor.focus() }
    }
    document.addEventListener('pointerdown', outside)
    document.addEventListener('keydown', escape)
    return () => {
      document.removeEventListener('pointerdown', outside)
      document.removeEventListener('keydown', escape)
    }
  }, [anchor, onClose, mutation.isPending])

  const details = (card: ResetGrant) => <>
    <p className="font-medium" title={card.label ?? undefined}>{formatResetCardName(card, t)}</p>
    <p>{t('quota.cardExpires', { n: card.resets_left, time: formatQuotaTime(card.expires_at, lang) ?? t('quota.unknown') })}</p>
    <p title={isFableResetCard(card) ? t('quota.fableResetHint') : undefined}>{t('quota.confirmScope', { scope: formatResetCardScope(card, t) })}</p>
  </>

  return createPortal(<div ref={panel} id={id} role="region" aria-labelledby={`${id}-title`}
    data-reset-card-popover className="fixed z-50 w-80 max-w-[calc(100vw-24px)] rounded-2xl border border-border bg-popover text-left text-popover-foreground shadow-xl"
    style={{ left: position.left, top: position.top }}>
    <span aria-hidden="true" className={`absolute h-3 w-3 rotate-45 border-border bg-popover ${position.above
      ? '-bottom-1.5 border-b border-r' : '-top-1.5 border-l border-t'}`}
      style={{ left: position.arrow - 6 }} />
    <div className="relative max-h-[calc(100vh-24px)] space-y-2 overflow-y-auto rounded-2xl bg-popover p-4 text-xs">
      <h3 id={`${id}-title`} className="text-sm font-semibold">{t('quota.confirmTitle')}</h3>
      <p>{t('quota.confirmAccount')} <strong>{accountId}</strong></p>
      <p>{pending ? t('quota.retryOriginal') : t('quota.confirmWarning')}</p>
      {pending ? <div className="rounded-xl bg-muted/60 p-3 text-xs text-muted-foreground">
        {grant ? details(grant) : <p>{t('quota.genericReset')} <code>{pending.grant_id}</code></p>}
      </div> : <fieldset disabled={mutation.isPending || !!settled} className="space-y-2">
        <legend className="mb-2 font-medium">{t('quota.selectCard')}</legend>
        {summarizeResetCards(cards, now).grants.map((card, index) => {
          const available = usable.some((g) => g.id === card.id)
          return <label key={card.id || index} title={card.id}
            className={`flex gap-2 rounded-xl border p-3 ${!available ? 'cursor-not-allowed opacity-50'
              : selectedGrant?.id === card.id ? 'border-foreground bg-muted/60' : 'cursor-pointer border-border'}`}>
            <input type="radio" name={`${id}-card`} value={card.id} checked={selectedGrant?.id === card.id}
              disabled={!available} className="mt-0.5 shrink-0 accent-current"
              onChange={() => { setSelectedId(card.id); setSelectionChanged(false) }} />
            <div className="min-w-0 text-muted-foreground">
              {details(card)}
              {card.paused ? <p>{t('quota.cardPaused')}</p>
                : card.starts_at !== null && card.starts_at > now
                  ? <p>{t('quota.cardStarts', { time: formatQuotaTime(card.starts_at, lang)! })}</p>
                  : !available && <p>{t('quota.cardConditional')}</p>}
            </div>
          </label>
        })}
        {selectionChanged && !settled && <p role="status" className="text-amber-600">{t('quota.cardSelectionChanged')}</p>}
      </fieldset>}
      {mutation.data && <p role="status" className={mutation.data.result === 'reset' ? 'text-emerald-600' : 'text-amber-600'}>
        {messages[mutation.data.result] ?? t('quota.resultUnknown')}
      </p>}
      {(mutation.isError || storageError) && <><ErrorNote error={storageError ?? mutation.error} />
        <p className="text-xs text-muted-foreground">{t('quota.retryOriginal')}</p></>}
      <div className="flex justify-end gap-2 pt-1">
        <Button ref={cancel} size="sm" variant="ghost" onClick={() => { close(); anchor.focus() }} disabled={mutation.isPending}>{t('common.cancel')}</Button>
        {!settled && <Button size="sm" onClick={submit} disabled={mutation.isPending || (!selectedGrant && !pending)}>
          {mutation.isPending ? t('quota.usingCard') : pending ? t('quota.confirmResult') : t('quota.confirmUse')}
        </Button>}
      </div>
    </div>
  </div>, document.body)
}
