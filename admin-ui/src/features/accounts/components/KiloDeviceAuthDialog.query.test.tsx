// @vitest-environment happy-dom
import { act, StrictMode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type {
  KiloDeviceAuthApprovedResult,
  KiloDeviceAuthPreviewResult,
  KiloDeviceAuthStartResult,
} from '../api'
import { KiloDeviceAuthDialog } from './KiloDeviceAuthDialog'

const apiMocks = vi.hoisted(() => ({
  fetchAccounts: vi.fn(),
  createAccount: vi.fn(),
  kiloDeviceAuthStart: vi.fn(),
  kiloDeviceAuthPoll: vi.fn(),
  kiloDeviceAuthCommit: vi.fn(),
  kiloDeviceAuthDiscard: vi.fn(),
  fetchGroups: vi.fn(),
  fetchSettings: vi.fn(),
  fetchEgressPoolStatus: vi.fn(),
}))

vi.mock('../api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api')>()
  return {
    ...actual,
    fetchAccounts: (...args: unknown[]) => apiMocks.fetchAccounts(...args),
    createAccount: (...args: unknown[]) => apiMocks.createAccount(...args),
    kiloDeviceAuthStart: (...args: unknown[]) => apiMocks.kiloDeviceAuthStart(...args),
    kiloDeviceAuthPoll: (...args: unknown[]) => apiMocks.kiloDeviceAuthPoll(...args),
    kiloDeviceAuthCommit: (...args: unknown[]) => apiMocks.kiloDeviceAuthCommit(...args),
    kiloDeviceAuthDiscard: (...args: unknown[]) => apiMocks.kiloDeviceAuthDiscard(...args),
  }
})

vi.mock('@/features/groups/api', () => ({
  fetchGroups: (...args: unknown[]) => apiMocks.fetchGroups(...args),
}))

vi.mock('@/features/settings/api', () => ({
  fetchSettings: (...args: unknown[]) => apiMocks.fetchSettings(...args),
}))

vi.mock('@/features/egress-pool/api', () => ({
  fetchEgressPoolStatus: (...args: unknown[]) => apiMocks.fetchEgressPoolStatus(...args),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null
let queryClient: QueryClient | null = null

function mountStrict(onClose: () => void) {
  queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  })
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <StrictMode>
        <QueryClientProvider client={queryClient!}>
          <I18nProvider>
            <KiloDeviceAuthDialog open onClose={onClose} />
          </I18nProvider>
        </QueryClientProvider>
      </StrictMode>,
    )
  })
}

function setInput(el: HTMLInputElement, value: string) {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(el, value)
  el.dispatchEvent(new Event('input', { bubbles: true }))
}

beforeEach(() => {
  apiMocks.fetchAccounts.mockResolvedValue([])
  apiMocks.fetchGroups.mockResolvedValue([{ name: 'KILO', color: '#f97316', note: '' }])
  apiMocks.fetchSettings.mockResolvedValue({ egress_pool: [] })
  apiMocks.fetchEgressPoolStatus.mockResolvedValue({ configured: false, online: false })
  apiMocks.createAccount.mockReset()
  apiMocks.kiloDeviceAuthStart.mockReset()
  apiMocks.kiloDeviceAuthPoll.mockReset()
  apiMocks.kiloDeviceAuthCommit.mockReset()
  apiMocks.kiloDeviceAuthDiscard.mockReset().mockResolvedValue({ discarded: true })
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  queryClient?.clear()
  root = null
  container = null
  queryClient = null
  vi.restoreAllMocks()
})

describe('KiloDeviceAuthDialog 真实 TanStack Query v5 + StrictMode 卸载防泄漏回归', () => {
  it('StrictMode 双挂载正常发起授权；/start 在途卸载后 mutateAsync 仍触发真实 /discard 释放租约', async () => {
    let resolveStart!: (res: KiloDeviceAuthStartResult) => void
    apiMocks.kiloDeviceAuthStart.mockImplementationOnce(
      () =>
        new Promise<KiloDeviceAuthStartResult>((resolve) => {
          resolveStart = resolve
        }),
    )

    mountStrict(vi.fn())
    await act(async () => {
      await Promise.resolve()
      await Promise.resolve()
    })

    // StrictMode 双挂载不应误发 /discard
    expect(apiMocks.kiloDeviceAuthDiscard).not.toHaveBeenCalled()

    act(() => {
      setInput(
        document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
        'http://203.0.113.10:443',
      )
    })
    // 同步连续双击两次：同步防重入 ref 必须拦截第二次请求
    const startBtn = document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!
    await act(async () => {
      startBtn.click()
      startBtn.click()
      await Promise.resolve()
    })
    expect(apiMocks.kiloDeviceAuthStart).toHaveBeenCalledTimes(1)

    // 在 /start 尚未返回时直接卸载组件（模拟侧边栏路由切换）
    act(() => {
      root!.unmount()
    })
    root = null

    // 后端 /start 此时返回带新租约的 session_id -> 真实 MutationObserver 已卸载，但 mutateAsync 必须照常触发 /discard
    await act(async () => {
      resolveStart({
        session_id: 'sess-real-tq-start',
        user_code: 'TQ05-1111',
        verification_uri: 'https://app.kilo.ai/device',
        expires_in: 600,
        interval: 5,
        egress: 'http://***@203.0.113.10:443',
        reauth: false,
      })
      await Promise.resolve()
      await Promise.resolve()
    })

    expect(apiMocks.kiloDeviceAuthDiscard).toHaveBeenCalledWith({
      session_id: 'sess-real-tq-start',
    })
  })

  it('真实 TanStack Query v5 下 /commit 在途卸载且后端返回 409 回插预览时，mutateAsync 仍补发 /discard', async () => {
    apiMocks.kiloDeviceAuthStart.mockResolvedValueOnce({
      session_id: 'sess-real-tq-commit',
      user_code: 'TQ05-2222',
      verification_uri: 'https://app.kilo.ai/device',
      expires_in: 600,
      interval: 5,
      egress: 'http://***@203.0.113.10:443',
      reauth: false,
    } satisfies KiloDeviceAuthStartResult)
    apiMocks.kiloDeviceAuthPoll.mockResolvedValueOnce({
      status: 'preview',
      preview: true,
      commit_token: 'ct-real-tq-unmount',
      expires_in_sec: 600,
      provider: 'kilo',
      group: 'KILO',
      account_id: 'kilo-tq',
      suggested_account_id: 'kilo-tq',
      max_concurrency: 2,
      can_commit: true,
      commit_block_reason: null,
      proxy: 'http://***@203.0.113.10:443',
      egress: 'http://***@203.0.113.10:443',
      egress_from_pool: true,
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra'],
      credentials: {
        refresh_token: 'kilo_rt_tq',
        dpop_key: 'dpop_tq',
        machine_id: '00000000-0000-4000-8000-000000000009',
      },
    } satisfies KiloDeviceAuthPreviewResult)
    let rejectCommit!: (err: unknown) => void
    apiMocks.kiloDeviceAuthCommit.mockImplementationOnce(
      () =>
        new Promise<KiloDeviceAuthApprovedResult>((_resolve, reject) => {
          rejectCommit = reject
        }),
    )

    mountStrict(vi.fn())
    await act(async () => {
      await Promise.resolve()
      await Promise.resolve()
    })

    act(() => {
      setInput(
        document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
        'http://203.0.113.10:443',
      )
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
      await Promise.resolve()
      await Promise.resolve()
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(document.querySelector('[data-kilo-commit-btn]')).not.toBeNull()

    // 同步双击提交 -> 仅发出一次 /commit，且同 tick 按 Escape 不可关闭
    const commitBtn = document.querySelector<HTMLButtonElement>('[data-kilo-commit-btn]')!
    await act(async () => {
      commitBtn.click()
      commitBtn.click()
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
      await Promise.resolve()
    })
    expect(apiMocks.kiloDeviceAuthCommit).toHaveBeenCalledTimes(1)
    expect(apiMocks.kiloDeviceAuthDiscard).not.toHaveBeenCalled()

    // 在 /commit 在途时强行卸载组件 -> unmount 清理先打一次 discard（模拟在后端已 take 期间扑空）
    act(() => {
      root!.unmount()
    })
    root = null
    apiMocks.kiloDeviceAuthDiscard.mockClear()

    // 随后 /commit 遇 409 冲突回插预览 -> mutateAsync catch 必须再次触发真实 /discard
    await act(async () => {
      rejectCommit(new Error('409 conflict'))
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(apiMocks.kiloDeviceAuthDiscard).toHaveBeenCalledWith({
      commit_token: 'ct-real-tq-unmount',
    })
  })
})
