// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { AccountRow } from '../types'
import { TestChatDialog, defaultTestModel } from './TestChatDialog'

const testChatAccount = vi.fn()
vi.mock('../api', async (orig) => ({
  ...(await orig<typeof import('../api')>()),
  testChatAccount: (...args: unknown[]) => testChatAccount(...args),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null
afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  testChatAccount.mockReset()
})

const row: AccountRow = {
  account_id: 'codex-t', group_name: 'CODEX', provider: 'codex', max_concurrency: 5,
  priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
}

function setValue(el: HTMLInputElement | HTMLTextAreaElement, value: string) {
  const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype
  Object.getOwnPropertyDescriptor(proto, 'value')!.set!.call(el, value)
  el.dispatchEvent(new Event('input', { bubbles: true }))
}

describe('TestChatDialog', () => {
  it('按 provider 给默认模型', () => {
    expect(defaultTestModel('codex')).toBe('gpt-6.2-astra')
    expect(defaultTestModel('agy')).toBe('gemini-4-hydrogen')
    expect(defaultTestModel('google-plan')).toBe('gemini-4-hydrogen')
    expect(defaultTestModel('google-plan')).not.toBe('gemini-4-carbon')
    expect(defaultTestModel('google-plan')).not.toBe('gemini-3.8-flash')
    expect(defaultTestModel('kiro')).toBe('claude-haiku-5-5')
    expect(defaultTestModel('cursor')).toBe('')
  })

  it('发送后显示回复与耗时,失败显示阶段和原文', async () => {
    testChatAccount.mockResolvedValueOnce({
      ok: true, account_id: 'codex-t', model: 'gpt-6.2-astra', text: '你好,我是测试回复', truncated: false,
      ttfb_ms: 1500, elapsed_ms: 3200, input_tokens: 10, output_tokens: 8, stage: null, error_kind: null, error: null,
    })
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    const qc = new QueryClient({ defaultOptions: { mutations: { retry: false } } })
    act(() => root!.render(
      <QueryClientProvider client={qc}>
        <I18nProvider>
          <TestChatDialog open row={row} onClose={vi.fn()} />
        </I18nProvider>
      </QueryClientProvider>,
    ))
    const model = document.querySelector('input[type="text"]') as HTMLInputElement
    expect(model.value).toBe('gpt-6.2-astra')
    const send = () => Array.from(document.querySelectorAll('button')).find((b) => b.textContent === '发送')!
    expect(send().disabled).toBe(true)
    act(() => setValue(document.querySelector('textarea')!, '你好'))
    expect(send().disabled).toBe(false)
    await act(async () => { send().click() })
    await act(async () => { await new Promise((r) => setTimeout(r, 0)) })
    expect(testChatAccount).toHaveBeenCalledWith('codex-t', 'gpt-6.2-astra', '你好')
    expect(document.body.textContent).toContain('你好,我是测试回复')
    expect(document.body.textContent).toContain('首字 1.5s')

    testChatAccount.mockResolvedValueOnce({
      ok: false, account_id: 'codex-t', model: 'gpt-6.2-astra', text: '', truncated: false,
      ttfb_ms: null, elapsed_ms: 900, input_tokens: 0, output_tokens: 0,
      stage: 'stream', error_kind: 'Overloaded', error: 'Our servers are currently overloaded.',
    })
    await act(async () => { send().click() })
    await act(async () => { await new Promise((r) => setTimeout(r, 0)) })
    expect(document.body.textContent).toContain('stream / Overloaded: Our servers are currently overloaded.')
  })
})
