import { useEffect, useState } from 'react'

import { Button } from '@/components/ui/button'
import { ErrorNote } from '@/components/ui/error-note'
import { Modal } from '@/components/ui/modal'
import { useI18n } from '@/lib/i18n'

import { useTestChatAccount } from '../hooks'
import type { AccountRow } from '../types'

interface TestChatDialogProps {
  open: boolean
  row: AccountRow | null
  onClose: () => void
}

/** 按 provider 给的默认测试模型（可改）。 */
export function defaultTestModel(provider: string | undefined): string {
  switch (provider) {
    case 'codex':
      return 'gpt-6.2-astra'
    case 'kilo':
      return 'gpt-6.3-astra'
    case 'agy':
    case 'google-plan':
      return 'gemini-4-hydrogen'
    case 'kiro':
      return 'claude-haiku-5-5'
    default:
      return ''
  }
}

const inputClass =
  'mt-1 w-full rounded-lg border border-black/10 bg-transparent px-3 py-1.5 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring/50 disabled:opacity-50 dark:border-white/10'

/**
 * 单号对话测试弹窗：钉住该号、经 caio 自己的上游通道发一条消息（同号同出口、
 * 报文与身份规整和真实流量一致），显示回复、首字时间、总耗时与用量。
 *
 * 会消耗该号真实额度，且不是「探活」：后端串行并受 RPM 闸门约束，别连点。
 */
export function TestChatDialog({ open, row, onClose }: TestChatDialogProps) {
  const { t } = useI18n()
  const testChat = useTestChatAccount()
  const [model, setModel] = useState('')
  const [prompt, setPrompt] = useState('')

  useEffect(() => {
    // 在途时重开:保留原请求与输入,不 reset(否则会误以为已取消、再发一条)。
    if (!open || testChat.isPending) return
    setModel(defaultTestModel(row?.provider))
    setPrompt('')
    testChat.reset()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, row?.account_id])

  const result = testChat.data
  const guardedClose = () => {
    if (!testChat.isPending) onClose()
  }
  const canSend = !!row && model.trim() !== '' && prompt.trim() !== '' && !testChat.isPending

  return (
    <Modal
      open={open}
      onClose={guardedClose}
      title={`${t('accounts.testChat.title')} · ${row?.account_id ?? ''}`}
      className="max-w-2xl"
    >
      <p className="mt-2 text-xs text-muted-foreground">{t('accounts.testChat.hint')}</p>
      <label className="mt-3 block">
        <span className="text-xs font-medium">{t('accounts.testChat.model')}</span>
        <input
          type="text"
          value={model}
          onChange={(e) => setModel(e.target.value)}
          disabled={testChat.isPending}
          className={inputClass}
        />
      </label>
      <label className="mt-3 block">
        <span className="text-xs font-medium">{t('accounts.testChat.prompt')}</span>
        <textarea
          value={prompt}
          onChange={(e) => setPrompt(e.target.value)}
          rows={4}
          maxLength={20000}
          disabled={testChat.isPending}
          placeholder={t('accounts.testChat.placeholder')}
          className={inputClass}
        />
      </label>

      {testChat.isError && (
        <div className="mt-3">
          <ErrorNote error={testChat.error} />
        </div>
      )}
      {result && (
        <div className="mt-3 space-y-2">
          <div className="text-xs text-muted-foreground tabular-nums">
            {result.ok ? t('accounts.testChat.ok') : t('accounts.testChat.failed')}
            {result.ttfb_ms != null && ` · ${t('accounts.testChat.ttfb')} ${(result.ttfb_ms / 1000).toFixed(1)}s`}
            {` · ${t('accounts.testChat.elapsed')} ${(result.elapsed_ms / 1000).toFixed(1)}s`}
            {(result.input_tokens > 0 || result.output_tokens > 0) &&
              ` · ${t('accounts.testChat.tokens', { input: result.input_tokens, output: result.output_tokens })}`}
          </div>
          {result.error && (
            <div className="rounded-lg border border-rose-200 bg-rose-50 px-3 py-2 text-sm text-rose-700 dark:border-rose-400/20 dark:bg-rose-400/10 dark:text-rose-300">
              {[result.stage, result.error_kind].filter(Boolean).join(' / ')}
              {': '}
              {result.error}
            </div>
          )}
          {result.text && (
            <pre className="max-h-80 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-muted/50 px-3 py-2 text-sm">
              {result.text}
              {result.truncated && `\n${t('accounts.testChat.truncated')}`}
            </pre>
          )}
        </div>
      )}

      <div className="mt-5 flex items-center justify-end gap-2">
        <Button variant="ghost" size="sm" onClick={guardedClose} disabled={testChat.isPending}>
          {t('common.close')}
        </Button>
        <Button
          size="sm"
          disabled={!canSend}
          onClick={() => row && testChat.mutate({ id: row.account_id, model: model.trim(), prompt })}
        >
          {testChat.isPending ? t('accounts.testChat.sending') : t('accounts.testChat.send')}
        </Button>
      </div>
    </Modal>
  )
}
