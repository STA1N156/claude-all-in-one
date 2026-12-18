// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { CursorAccountDialog } from '@/features/accounts/components/CursorAccountDialog'
import { EditAccountDialog } from '@/features/accounts/components/EditAccountDialog'
import { ImportAccountsDialog } from '@/features/accounts/components/ImportAccountsDialog'
import type { AccountRow } from '@/features/accounts/types'
import { I18nProvider } from '@/lib/i18n'

import type { EgressPoolProxyItem, EgressPoolStatus } from '../types'

const {
  updateAccount,
  saveMemberships,
  importMutate,
  importApiKeysMutate,
  createAccountMutate,
  cursorStartMutate,
  cursorPollMutateAsync,
  reportTaint,
  poolStatusState,
} = vi.hoisted(() => ({
  updateAccount: vi.fn(),
  saveMemberships: vi.fn(),
  importMutate: vi.fn(),
  importApiKeysMutate: vi.fn(),
  createAccountMutate: vi.fn(),
  cursorStartMutate: vi.fn(),
  cursorPollMutateAsync: vi.fn(),
  reportTaint: vi.fn(),
  poolStatusState: {
    data: undefined as EgressPoolStatus | undefined,
    isPending: false,
    isError: false,
  },
}))

const mockProxies: EgressPoolProxyItem[] = [
  {
    id: 'p-jp',
    label: 'jp-isp',
    tags: ['tdt'],
    notes: null,
    host: '198.51.100.10',
    port: 1080,
    has_auth: true,
    redacted_url: 'socks5h://u:***@198.51.100.10:1080',
    supported_protocols: ['http', 'socks5h'],
    preferred_protocol: 'socks5h',
    status: 'active',
    exit_ip: '198.51.100.10',
    ip_type: 'isp',
    stability: 'static',
    anonymity: 'elite',
    risk_score: 0,
    confidence: 'high',
    needs_review: false,
    geo: { country_code: 'JP', city: 'Tokyo', iana_timezone: 'Asia/Tokyo' },
    latency_ms: 30,
    max_leases: 5,
    active_leases_count: 1,
    active_lease_providers: { agy: 1 },
    active_taints: [],
    bound_accounts: [],
  },
  {
    id: 'p-us',
    label: 'us-resi',
    tags: ['tdt'],
    notes: null,
    host: '203.0.113.20',
    port: 1080,
    has_auth: true,
    redacted_url: 'socks5h://u:***@203.0.113.20:1080',
    supported_protocols: ['http', 'socks5h'],
    preferred_protocol: 'socks5h',
    status: 'active',
    exit_ip: '203.0.113.20',
    ip_type: 'residential',
    stability: 'static',
    anonymity: 'elite',
    risk_score: 0,
    confidence: 'high',
    needs_review: false,
    geo: { country_code: 'US', city: 'Seattle', iana_timezone: 'America/Los_Angeles' },
    latency_ms: 95,
    max_leases: 5,
    active_leases_count: 0,
    active_lease_providers: {},
    active_taints: [],
    bound_accounts: [],
  },
]

const mockPoolStatus: EgressPoolStatus = {
  configured: true,
  online: true,
  default_exclusivity: 'shared',
  stats: {
    total_proxies: 2,
    active_leases: 1,
    active_taints: 0,
    needs_review_count: 0,
  },
}

vi.mock('../hooks', () => ({
  useEgressPoolStatus: () => ({
    data: poolStatusState.data,
    isPending: poolStatusState.isPending,
    isError: poolStatusState.isError,
    egressPoolDisabledByTestEnv: false,
  }),
  useEgressPoolProxies: () => ({
    data: { items: mockProxies, total: mockProxies.length },
    isPending: false,
    isError: false,
  }),
  useReportEgressProxyTaint: () => ({ isPending: false, mutate: reportTaint }),
}))

vi.mock('@/features/accounts/hooks', () => ({
  useUpdateAccount: () => ({ mutateAsync: updateAccount, isPending: false }),
  useImportAccounts: () => ({ mutate: importMutate, isPending: false }),
  useImportApiKeys: () => ({ mutate: importApiKeysMutate, isPending: false }),
  useCreateAccount: () => ({ mutate: createAccountMutate, isPending: false }),
  useCursorLoginStart: () => ({ mutate: cursorStartMutate, isPending: false }),
  useCursorLoginPoll: () => ({ mutateAsync: cursorPollMutateAsync, isPending: false }),
}))

vi.mock('@/features/groups/hooks', () => ({
  useGroups: () => ({ data: [{ name: 'AGY', color: '' }] }),
  useSaveMemberships: () => ({ mutateAsync: saveMemberships, isPending: false }),
}))

vi.mock('@/features/settings/hooks', () => ({
  useSettings: () => ({ data: { egress_pool: [] } }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function mount(node: React.ReactNode) {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <QueryClientProvider client={qc}>
        <I18nProvider>{node}</I18nProvider>
      </QueryClientProvider>,
    )
  })
}

beforeEach(() => {
  localStorage.clear()
  poolStatusState.data = mockPoolStatus
  poolStatusState.isPending = false
  poolStatusState.isError = false
  updateAccount.mockReset().mockResolvedValue({})
  saveMemberships.mockReset().mockResolvedValue({ failures: [] })
  importMutate.mockReset()
  importApiKeysMutate.mockReset()
  createAccountMutate.mockReset()
  cursorStartMutate.mockReset()
  cursorPollMutateAsync.mockReset()
  reportTaint.mockReset()
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('CAIO 对话框集成 gw-egress 手动节点选择器', () => {
  it('EditAccountDialog 切换代理池节点仅传 egress_proxy_id，不与 proxy_url 冲突', async () => {
    const row: AccountRow = {
      account_id: 'agy-1',
      group_name: 'AGY',
      provider: 'agy',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { refresh_token: '***1234', proxy: 'socks5h://u:***@198.51.100.10:1080' },
      created_at: 1,
      groups: [{ name: 'AGY', priority: 100 }],
      egress_proxy_id: 'p-jp',
      egress_lease_id: 'lease-1',
      egress_geo: {
        exit_ip: '198.51.100.10',
        ip_type: 'isp',
        stability: 'static',
        country_code: 'JP',
      },
    }
    mount(<EditAccountDialog open row={row} onClose={vi.fn()} />)

    // 展示当前地理画像徽章，点击按钮在右侧展开代理池管理面板
    expect(document.querySelector('[data-edit-egress-geo]')?.textContent).toContain('JP · ISP')
    expect(document.querySelector('[data-testid="modal-side-panel"]')).toBeNull()

    const openPanelBtn = document.querySelector<HTMLButtonElement>(
      '[data-testid="edit-primary-egress-open-panel"]',
    )!
    act(() => openPanelBtn.click())
    expect(document.querySelector('[data-testid="modal-side-panel"]')).not.toBeNull()

    // 在侧边面板点选 p-us 节点并提交
    const usBtn = document.querySelector<HTMLButtonElement>(
      '[data-testid="edit-primary-egress-select-p-us"]',
    )!
    act(() => usBtn.click())

    // 按 Esc 优先收起侧边面板，不关闭主弹窗
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    })
    expect(document.querySelector('[data-testid="modal-side-panel"]')).toBeNull()
    expect(document.querySelector('form')).not.toBeNull()

    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })

    expect(updateAccount).toHaveBeenCalledTimes(1)
    expect(updateAccount).toHaveBeenCalledWith({
      id: 'agy-1',
      patch: { egress_proxy_id: 'p-us' },
    })
  })

  it('ImportAccountsDialog 在 gw-egress 在线时禁止静默自动分配，必须手动选节点或显式选直连', async () => {
    mount(<ImportAccountsDialog open onClose={vi.fn()} />)

    const textarea = document.querySelector<HTMLTextAreaElement>('#import-json')!
    const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
    act(() => {
      setValue.call(textarea, '[{"email":"a@example.com"}]')
      textarea.dispatchEvent(new Event('input', { bubbles: true }))
    })

    // 未手动选择任何节点时直接提交 -> 拦截报错，绝不静默提交 auto
    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(importMutate).not.toHaveBeenCalled()
    expect(document.body.textContent).toContain('请先从代理池手动选择一个出口节点')

    // 展开侧边代理池面板，手动点选 p-jp 后再提交 -> 发送 egress: 'pool:p-jp'
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="import-egress-open-panel"]')!.click()
    })
    expect(document.querySelector('[data-testid="modal-side-panel"]')).not.toBeNull()
    const jpBtn = document.querySelector<HTMLButtonElement>(
      '[data-testid="import-egress-select-p-jp"]',
    )!
    act(() => jpBtn.click())

    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(importMutate).toHaveBeenCalledTimes(1)
    expect(importMutate.mock.calls[0][0]).toMatchObject({
      egress: 'pool:p-jp',
    })
  })

  it('ImportAccountsDialog 在 loading / offline 状态严禁回落静默 auto（P1-14）', async () => {
    // 1. loading 状态：禁用提交，不渲染旧下拉
    poolStatusState.data = undefined
    poolStatusState.isPending = true
    mount(<ImportAccountsDialog open onClose={vi.fn()} />)
    expect(document.querySelector('[data-testid="import-egress-loading"]')).not.toBeNull()
    expect(document.querySelector('#import-egress')).toBeNull()
    const submitBtn = document.querySelector<HTMLButtonElement>('button[type="submit"]')!
    expect(submitBtn.disabled).toBe(true)

    // 2. offline 状态：禁止静默提交，仅允许显式点选直连后提交 direct
    act(() => root!.unmount())
    container?.remove()
    poolStatusState.data = { configured: true, online: false, default_exclusivity: 'shared' }
    poolStatusState.isPending = false
    mount(<ImportAccountsDialog open onClose={vi.fn()} />)

    expect(document.querySelector('[data-testid="import-egress-offline"]')).not.toBeNull()
    expect(document.querySelector('#import-egress')).toBeNull()

    const textarea = document.querySelector<HTMLTextAreaElement>('#import-json')!
    const setTextarea = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
    act(() => {
      setTextarea.call(textarea, '[{"email":"a@example.com"}]')
      textarea.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(importMutate).not.toHaveBeenCalled()

    const directBtn = document.querySelector<HTMLButtonElement>('[data-testid="import-egress-direct"]')!
    act(() => directBtn.click())
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(importMutate).toHaveBeenCalledTimes(1)
    expect(importMutate.mock.calls[0][0]).toMatchObject({ egress: 'direct' })
  })

  it('审查 PR #4 F3：/egress-pool/status 查询失败（旧 router 404 / 网络错误）按未接入处理，导入对话框保留 auto 等旧下拉', async () => {
    poolStatusState.data = undefined
    poolStatusState.isPending = false
    poolStatusState.isError = true
    mount(<ImportAccountsDialog open onClose={vi.fn()} />)

    expect(document.querySelector('[data-testid="import-egress-offline"]')).toBeNull()
    expect(document.querySelector('[data-testid="import-egress-loading"]')).toBeNull()
    const select = document.querySelector<HTMLSelectElement>('#import-egress')
    expect(select).not.toBeNull()
    const values = Array.from(select!.options).map((o) => o.value)
    expect(values).toContain('auto')
    expect(values).toContain('direct')

    const textarea = document.querySelector<HTMLTextAreaElement>('#import-json')!
    const setTextarea = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
    act(() => {
      setTextarea.call(textarea, '[{"email":"a@example.com"}]')
      textarea.dispatchEvent(new Event('input', { bubbles: true }))
    })
    const setSelect = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!
    act(() => {
      setSelect.call(select!, 'auto')
      select!.dispatchEvent(new Event('change', { bubbles: true }))
    })
    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(importMutate).toHaveBeenCalledTimes(1)
    expect(importMutate.mock.calls[0][0]).toMatchObject({ egress: 'auto' })
  })

  it('CursorAccountDialog 手动填写 proxy 与代理池选择互斥，绝不同时提交（P2-04）', async () => {
    mount(<CursorAccountDialog open onClose={vi.fn()} />)

    const setInput = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
    const idInput = document.querySelector<HTMLInputElement>('#cursor-account-id')!
    act(() => {
      setInput.call(idInput, 'cursor-1')
      idInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    // 先展开侧边代理池面板并选 p-jp
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="cursor-egress-open-panel"]')!.click()
    })
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="cursor-egress-select-p-jp"]')!.click()
    })

    // 展开手动凭据 + 高级选项并填写手写代理 URL
    const manualToggle = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('手动粘贴'),
    )!
    act(() => manualToggle.click())

    const tokenInput = document.querySelector<HTMLInputElement>('#cursor-access-token')!
    act(() => {
      setInput.call(tokenInput, 'tok-abc')
      tokenInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const advToggle = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('高级选项'),
    )!
    act(() => advToggle.click())

    const proxyInput = document.querySelector<HTMLInputElement>('#cursor-proxy')!
    act(() => {
      setInput.call(proxyInput, 'http://1.2.3.4:8080')
      proxyInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const manualSubmitBtn = [...document.querySelectorAll('button')].find(
      (b) => b.textContent?.trim() === '创建账号',
    )!
    act(() => manualSubmitBtn.click())

    expect(createAccountMutate).toHaveBeenCalledTimes(1)
    expect(createAccountMutate.mock.calls[0][0]).toMatchObject({
      account_id: 'cursor-1',
      egress: undefined,
      extra: expect.objectContaining({ proxy: 'http://1.2.3.4:8080' }),
    })
  })

  it('EditAccountDialog 成员边保存失败后重试提交不得重复发送 egress_proxy_id（P2-05）与渠道约束（P2-06）', async () => {
    const row: AccountRow = {
      account_id: 'agy-retry',
      group_name: 'AGY',
      provider: 'agy',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { refresh_token: '***1234', proxy: 'socks5h://u:***@198.51.100.10:1080' },
      created_at: 1,
      groups: [],
      egress_proxy_id: 'p-jp',
    }
    updateAccount.mockResolvedValue({
      ...row,
      egress_proxy_id: 'p-us',
      extra: { ...row.extra, proxy: 'socks5h://u:***@203.0.113.20:1080' },
    })
    saveMemberships
      .mockResolvedValueOnce({ failures: ['AGY: 临时失败'] })
      .mockResolvedValueOnce({ failures: [] })

    mount(<EditAccountDialog open row={row} onClose={vi.fn()} />)

    // AGY 主通道活跃时 3P 触发按钮应被禁用（H2）
    const gpOpenBtn = document.querySelector<HTMLButtonElement>('[data-testid="edit-gp-egress-open-panel"]')!
    expect(gpOpenBtn.disabled).toBe(true)
    // 勾选成员组 + 展开主代理侧边面板切换节点到 p-us
    const groupCheckbox = document.querySelector<HTMLInputElement>('input[type="checkbox"]')!
    act(() => groupCheckbox.click())
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="edit-primary-egress-open-panel"]')!.click()
    })
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="edit-primary-egress-select-p-us"]')!.click()
    })

    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(updateAccount).toHaveBeenCalledTimes(1)
    expect(document.body.textContent).toContain('AGY: 临时失败')

    // 重试提交：只重试 saveMemberships，绝不再重复调用 updateAccount 换绑代理
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(updateAccount).toHaveBeenCalledTimes(1)
    expect(saveMemberships).toHaveBeenCalledTimes(2)
  })

  it('EditAccountDialog 强制禁用子机号出口选择器并隐藏启用 Codex 的清除代理按钮（P2-06）', () => {
    const darioOnNode: AccountRow = {
      account_id: 'dario-node-1',
      group_name: 'AGY',
      provider: 'claude-dario',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { dario_node: 'sub-jp-1' },
      created_at: 1,
      groups: [],
    }
    mount(<EditAccountDialog open row={darioOnNode} onClose={vi.fn()} />)
    expect(
      document.querySelector<HTMLButtonElement>('[data-testid="edit-primary-egress-open-panel"]')!.disabled,
    ).toBe(true)
    expect(document.querySelector<HTMLInputElement>('#edit-account-proxy')!.disabled).toBe(true)

    act(() => root!.unmount())
    container?.remove()

    const activeCodex: AccountRow = {
      account_id: 'codex-1',
      group_name: 'AGY',
      provider: 'codex',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { proxy: 'http://u:***@198.51.100.10:8080' },
      created_at: 1,
      groups: [],
      egress_proxy_id: 'p-jp',
    }
    mount(<EditAccountDialog open row={activeCodex} onClose={vi.fn()} />)
    expect(document.querySelector('[data-testid="edit-primary-egress-quick-direct"]')).toBeNull()
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="edit-primary-egress-open-panel"]')!.click()
    })
    expect(document.querySelector('[data-testid="edit-primary-egress-direct"]')).toBeNull()
  })

  it('EditAccountDialog 轮换凭据走 extra_merge 增量提交，绝不回传 egress_* 或 extra.proxy（H7）', async () => {
    const boundRow: AccountRow = {
      account_id: 'agy-bound-rotate',
      group_name: 'AGY',
      provider: 'agy',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: {
        refresh_token: '***1234',
        proxy: 'socks5h://u:***@198.51.100.10:1080',
        egress_lease_id: 'lease-1',
        egress_proxy_id: 'p-jp',
        egress_geo: { country_code: 'JP', ip_type: 'isp', stability: 'static' },
      },
      created_at: 1,
      groups: [{ name: 'AGY', priority: 100 }],
      egress_proxy_id: 'p-jp',
      egress_lease_id: 'lease-1',
      egress_geo: {
        exit_ip: '198.51.100.10',
        ip_type: 'isp',
        stability: 'static',
        country_code: 'JP',
      },
    }
    mount(<EditAccountDialog open row={boundRow} onClose={vi.fn()} />)

    // 展开更换凭据并输入新 refresh_token
    const rotateToggle = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('更换凭据'),
    )!
    act(() => rotateToggle.click())

    const textarea = document.querySelector<HTMLTextAreaElement>('textarea')!
    const setTextarea = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
    act(() => {
      setTextarea.call(textarea, '  1//fresh-token-xyz  ')
      textarea.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })

    expect(updateAccount).toHaveBeenCalledTimes(1)
    const sentPatch = updateAccount.mock.calls[0][0]
    expect(sentPatch).toEqual({
      id: 'agy-bound-rotate',
      patch: {
        extra: { refresh_token: '1//fresh-token-xyz' },
        extra_merge: true,
      },
    })
    expect(sentPatch.patch.extra).not.toHaveProperty('egress_lease_id')
    expect(sentPatch.patch.extra).not.toHaveProperty('egress_proxy_id')
    expect(sentPatch.patch.extra).not.toHaveProperty('egress_geo')
    expect(sentPatch.patch.extra).not.toHaveProperty('proxy')

    // 场景 2：已有手动代理的账号同时轮换凭据 + 改绑代理池节点，不触发 extra.proxy 与 egress_proxy_id 冲突
    act(() => root!.unmount())
    container?.remove()
    updateAccount.mockClear()

    const manualProxyRow: AccountRow = {
      account_id: 'agy-manual-rotate',
      group_name: 'AGY',
      provider: 'agy',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: {
        refresh_token: '***9999',
        proxy: 'http://u:***@198.51.100.10:8080',
      },
      created_at: 1,
      groups: [{ name: 'AGY', priority: 100 }],
    }
    mount(<EditAccountDialog open row={manualProxyRow} onClose={vi.fn()} />)

    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="edit-primary-egress-open-panel"]')!.click()
    })
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="edit-primary-egress-select-p-us"]')!.click()
    })
    const rotateToggle2 = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('更换凭据'),
    )!
    act(() => rotateToggle2.click())
    const textarea2 = document.querySelector<HTMLTextAreaElement>('textarea')!
    act(() => {
      setTextarea.call(textarea2, '1//fresh-token-rebind')
      textarea2.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const form2 = document.querySelector('form')!
    await act(async () => {
      form2.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })

    expect(updateAccount).toHaveBeenCalledTimes(1)
    expect(updateAccount).toHaveBeenCalledWith({
      id: 'agy-manual-rotate',
      patch: {
        extra: { refresh_token: '1//fresh-token-rebind' },
        extra_merge: true,
        egress_proxy_id: 'p-us',
      },
    })
  })
})
