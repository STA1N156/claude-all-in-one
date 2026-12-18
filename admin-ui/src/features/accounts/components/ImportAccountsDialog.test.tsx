// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { ImportAccountsResult } from '../types'
import { ImportAccountsDialog } from './ImportAccountsDialog'

const { mutateImport, mutateApiKeys, fetchAccountQuotaNow, deleteAccount } = vi.hoisted(() => ({
  mutateImport: vi.fn(),
  mutateApiKeys: vi.fn(),
  fetchAccountQuotaNow: vi.fn(),
  deleteAccount: vi.fn(),
}))

vi.mock('../hooks', () => ({
  useImportAccounts: () => ({ mutate: mutateImport, isPending: false }),
  useImportApiKeys: () => ({ mutate: mutateApiKeys, isPending: false }),
}))

vi.mock('../api', () => ({
  fetchAccountQuotaNow,
  deleteAccount,
}))

vi.mock('@/features/groups/hooks', () => ({
  useGroups: () => ({ data: [{ name: 'AGY', color: '' }] }),
}))

vi.mock('@/features/settings/hooks', () => ({
  useSettings: () => ({ data: { egress_pool: [] } }),
}))

// 外部代理池(gw-egress)未接入:保持旧下拉与 `auto`(#4 的五态状态机在这里固定为 unconfigured)。
vi.mock('@/features/egress-pool/hooks', () => ({
  useEgressPoolStatus: () => ({
    data: { configured: false, online: false, default_exclusivity: 'shared' },
    isPending: false,
    isError: false,
    egressPoolDisabledByTestEnv: false,
  }),
  useEgressPoolProxies: () => ({ data: { items: [], total: 0 }, isPending: false, isError: false }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function renderDialog() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <QueryClientProvider client={queryClient}>
        <I18nProvider>
          <ImportAccountsDialog open onClose={vi.fn()} />
        </I18nProvider>
      </QueryClientProvider>,
    )
  })
}

async function submitImport(result: ImportAccountsResult) {
  mutateImport.mockImplementation((_payload, opts) => {
    opts?.onSuccess?.(result)
  })
  const textarea = document.querySelector<HTMLTextAreaElement>('#import-json')!
  const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
  act(() => {
    setValue.call(textarea, '[{"email":"a@example.com"}]')
    textarea.dispatchEvent(new Event('input', { bubbles: true }))
  })
  const form = document.querySelector('form')!
  await act(async () => {
    form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
  })
}

beforeEach(() => {
  localStorage.clear()
  mutateImport.mockReset()
  mutateApiKeys.mockReset()
  fetchAccountQuotaNow.mockReset()
  deleteAccount.mockReset().mockResolvedValue(undefined)
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('ImportAccountsDialog 3P (google-plan) 导入跳过 AGY 验活', () => {
  it('纯 3P 批次展示「3P 已导入（跳过 AGY 验活）」徽标，不展示验活按钮也不调用 /quota', async () => {
    renderDialog()
    await submitImport({
      created: 1,
      merged: 1,
      skipped: 0,
      items: [
        { account_id: 'agy-gp-new', action: 'created', import_lane: 'google-plan' },
        { account_id: 'agy-gp-merged', action: 'merged', import_lane: 'google-plan' },
      ],
    })

    const badges = [...document.querySelectorAll('[data-import-gp-badge]')]
    expect(badges).toHaveLength(2)
    for (const badge of badges) {
      expect(badge.textContent).toContain('3P 已导入（跳过 AGY 验活）')
    }
    const verifyBtn = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('验活'),
    )
    expect(verifyBtn).toBeUndefined()
    expect(fetchAccountQuotaNow).not.toHaveBeenCalled()
    expect(deleteAccount).not.toHaveBeenCalled()
  })

  it('英文界面展示 3P imported (AGY verify skipped) 徽标', async () => {
    localStorage.setItem('caioLang', 'en')
    renderDialog()
    await submitImport({
      created: 1,
      merged: 0,
      skipped: 0,
      items: [{ account_id: 'agy-gp-en', action: 'created', import_lane: 'google-plan' }],
    })

    const badge = document.querySelector('[data-import-gp-badge]')!
    expect(badge).not.toBeNull()
    expect(badge.textContent).toContain('3P imported (AGY verify skipped)')
  })

  it('混合批次仅对非 3P 账号执行 AGY 验活与失败删号，绝不误验或误删 3P 新建账号', async () => {
    fetchAccountQuotaNow.mockRejectedValue(new Error('invalid_grant'))
    renderDialog()
    await submitImport({
      created: 2,
      merged: 1,
      skipped: 0,
      items: [
        { account_id: 'agy-native-1', action: 'created' },
        { account_id: 'agy-gp-created', action: 'created', import_lane: 'google-plan' },
        { account_id: 'agy-gp-merged', action: 'merged', import_lane: 'google-plan' },
      ],
    })

    // 3P 条目立即展示非报错徽标，验活按钮只计 1 个原生 AGY 账号
    expect(document.querySelectorAll('[data-import-gp-badge]')).toHaveLength(2)
    const verifyBtn = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('(1)'),
    )!
    expect(verifyBtn).toBeDefined()
    expect(verifyBtn.textContent).toContain('验活')

    await act(async () => {
      verifyBtn.click()
    })

    // 只验活原生 AGY 账号，不碰任何 3P 账号
    expect(fetchAccountQuotaNow).toHaveBeenCalledTimes(1)
    expect(fetchAccountQuotaNow).toHaveBeenCalledWith('agy-native-1')

    // 一键删除失败账号只含原生 AGY 新建账号，不含 3P 新建账号
    const removeBtn = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('删除验活失败的新建账号'),
    )!
    expect(removeBtn).toBeDefined()
    expect(removeBtn.textContent).toContain('(1)')

    await act(async () => {
      removeBtn.click()
    })

    expect(deleteAccount).toHaveBeenCalledTimes(1)
    expect(deleteAccount).toHaveBeenCalledWith('agy-native-1')
    expect(document.querySelectorAll('[data-import-gp-badge]')).toHaveLength(2)
  })
})
