// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import { resolveKiloGptLinks } from '../kilo-link'
import type { AccountRow, AccountRuntimeEntry } from '../types'
import { EditAccountDialog } from './EditAccountDialog'
import { KiloLinkedGptQuotaBlock, KiloProviderBadges } from './KiloAccountInfo'

const mocks = vi.hoisted(() => ({
  accounts: [] as AccountRow[],
  groups: [{ name: 'KILO', color: '#f97316', note: '' }],
  updateMutateAsync: vi.fn(),
  saveMembershipsAsync: vi.fn(),
}))

vi.mock('../hooks', () => ({
  useUpdateAccount: () => ({ mutateAsync: mocks.updateMutateAsync, isPending: false }),
}))

vi.mock('@/features/groups/hooks', () => ({
  useGroups: () => ({ data: mocks.groups }),
  useSaveMemberships: () => ({ mutateAsync: mocks.saveMembershipsAsync, isPending: false }),
}))

vi.mock('@/features/egress-pool/hooks', () => ({
  useEgressPoolStatus: () => ({ data: { configured: false, online: false }, isPending: false, isError: false }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function mount(node: React.ReactNode) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(<I18nProvider>{node}</I18nProvider>)
  })
}

beforeEach(() => {
  mocks.accounts = [
    {
      account_id: 'codex-pro-1',
      group_name: 'CODEX',
      provider: 'codex',
      max_concurrency: 1,
      priority: 100,
      disabled: false,
      extra: { email: 'pro@example.com', plan_type: 'pro' },
      created_at: 1,
    },
  ]
  mocks.updateMutateAsync.mockReset()
  mocks.saveMembershipsAsync.mockReset().mockResolvedValue({ failures: [] })
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  vi.restoreAllMocks()
})

describe('Kilo 账号徽章与关联 GPT 实时额度块', () => {
  it('展示 BYOK Astra 徽章、关联 Codex 5h/7d 实时配额及重复绑定告警', () => {
    const codex: AccountRow = mocks.accounts[0]
    const kilo1: AccountRow = {
      account_id: 'kilo-1',
      group_name: 'KILO',
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: {},
      created_at: 10,
      kilo_byok_model_count: 10,
      kilo_has_gpt_6_3_astra: true,
      kilo_linked_codex_account_id: 'codex-pro-1',
    }
    const kilo2: AccountRow = {
      ...kilo1,
      account_id: 'kilo-2',
    }
    const runtime = new Map<string, AccountRuntimeEntry>([
      [
        'codex-pro-1',
        {
          online: true,
          status: {
            account_id: 'codex-pro-1',
            priority: 100,
            disabled: false,
            reason: '',
            cooldown_remaining_secs: 0,
            failure_count: 0,
            max_concurrency: 1,
            quota: {
              used: 0,
              limit: 0,
              remaining: 0,
              percent_used: 0,
              plan_tier: 'PRO',
              windows: [
                { label: '5h', percent_used: 18, reset_at: 1_797_870_000 },
                { label: '7d', percent_used: 92, reset_at: 1_798_400_000 },
              ],
            },
          },
        },
      ],
    ])
    const view = resolveKiloGptLinks([codex, kilo1, kilo2], runtime).get('kilo-1')!

    mount(
      <div>
        <KiloProviderBadges view={view} />
        <KiloLinkedGptQuotaBlock view={view} withDivider />
      </div>,
    )

    expect(container!.querySelector('[data-kilo-byok-badge="astra"]')).not.toBeNull()
    expect(container!.querySelector('[data-kilo-gpt-link="codex"]')?.textContent).toContain('pro@example.com')
    expect(container!.querySelector('[data-kilo-gpt-duplicate]')?.textContent).toContain('2')
    const quotaEl = container!.querySelector('[data-kilo-linked-gpt-quota="codex-pro-1"]')!
    expect(quotaEl.textContent).toContain('5h 18%')
    expect(quotaEl.textContent).toContain('7d 92%')
  })

  it('展示关联 Codex 异常状态文案与非同出口告警徽章', () => {
    const codex: AccountRow = {
      ...mocks.accounts[0],
      extra: { email: 'pro@example.com', plan_type: 'pro', proxy: 'http://u1:***@203.0.113.10:443' },
    }
    const kilo: AccountRow = {
      account_id: 'kilo-diff-ip',
      group_name: 'KILO',
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { proxy: 'http://***@198.51.100.2:8080' },
      created_at: 10,
      kilo_linked_codex_account_id: 'codex-pro-1',
    }
    const runtime = new Map<string, AccountRuntimeEntry>([
      [
        'codex-pro-1',
        {
          online: true,
          status: {
            account_id: 'codex-pro-1',
            priority: 100,
            disabled: true,
            reason: 'rate_limited',
            cooldown_remaining_secs: 45,
            failure_count: 1,
            max_concurrency: 1,
            quota: null,
          },
        },
      ],
    ])
    const view = resolveKiloGptLinks([codex, kilo], runtime).get('kilo-diff-ip')!
    mount(
      <div>
        <KiloProviderBadges view={view} />
        <KiloLinkedGptQuotaBlock view={view} />
      </div>,
    )

    expect(container!.querySelector('[data-kilo-diff-proxy]')).not.toBeNull()
    const statusEl = container!.querySelector('[data-kilo-linked-codex-status="rate_limited"]')
    expect(statusEl).not.toBeNull()
    expect(statusEl!.textContent).toContain('45s')
  })
})

describe('EditAccountDialog (Kilo 专属行为)', () => {
  it('禁用单字段 refresh_token 手换并支持增量 PATCH 修改关联 GPT/Codex 字段', async () => {
    const kiloRow: AccountRow = {
      account_id: 'kilo-edit-1',
      group_name: 'KILO',
      groups: [{ name: 'KILO', priority: 100 }],
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { refresh_token: '***abcd', dpop_key: '***1234' },
      created_at: 10,
      kilo_linked_codex_account_id: null,
      kilo_linked_gpt_email: null,
      kilo_linked_gpt_plan: null,
      kilo_linked_gpt_note: null,
    }
    const onClose = vi.fn()
    mocks.updateMutateAsync.mockResolvedValue({
      ...kiloRow,
      kilo_linked_codex_account_id: 'codex-pro-1',
      kilo_linked_gpt_note: '测试备注',
    })

    mount(<EditAccountDialog open row={kiloRow} codexAccounts={mocks.accounts} onClose={onClose} />)

    // 必须展示禁用单字段手换凭据提示，且无 textarea
    expect(document.querySelector('[data-google-plan-rotate-note]')?.textContent).toContain('DPoP')
    expect(document.querySelector('textarea')).toBeNull()
    expect(document.querySelector('[data-edit-kilo-gpt-link]')).not.toBeNull()

    const codexSelect = document.querySelector<HTMLSelectElement>('#edit-kilo-linked-codex')!
    const noteInput = document.querySelector<HTMLInputElement>('#edit-kilo-linked-note')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!.call(codexSelect, 'codex-pro-1')
      codexSelect.dispatchEvent(new Event('change', { bubbles: true }))
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(noteInput, '测试备注')
      noteInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    await act(async () => {
      document.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      await Promise.resolve()
    })

    expect(mocks.updateMutateAsync).toHaveBeenCalledWith({
      id: 'kilo-edit-1',
      patch: {
        extra: {
          linked_codex_account_id: 'codex-pro-1',
          linked_gpt_note: '测试备注',
        },
        extra_merge: true,
      },
    })
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('PATCH 返回服务端 null 或 undefined 时基线安全同步不崩溃，且清空 Kilo 代理时给出直连提醒', async () => {
    const kiloRow: AccountRow = {
      account_id: 'kilo-edit-2',
      group_name: 'KILO',
      groups: [{ name: 'KILO', priority: 100 }],
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: {
        refresh_token: '***abcd',
        dpop_key: '***1234',
        proxy: 'http://***@203.0.113.10:443',
      },
      created_at: 10,
      kilo_linked_codex_account_id: 'codex-pro-1',
      kilo_linked_gpt_email: null,
      kilo_linked_gpt_plan: null,
      kilo_linked_gpt_note: '旧备注',
    }
    const onClose = vi.fn()
    // 模拟 PATCH 成功返回已清空 null，但随后成员边保存失败（使弹窗保持打开）
    mocks.updateMutateAsync.mockResolvedValue({
      ...kiloRow,
      kilo_linked_codex_account_id: null,
      kilo_linked_gpt_note: null,
    })
    mocks.saveMembershipsAsync.mockRejectedValueOnce(new Error('save memberships failed'))

    mount(<EditAccountDialog open row={kiloRow} codexAccounts={mocks.accounts} onClose={onClose} />)

    // 清空代理输入框 -> 展示直连告警
    const proxyInput = document.querySelector<HTMLInputElement>('#edit-account-proxy')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(proxyInput, '')
      proxyInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(document.querySelector('[data-edit-kilo-clear-proxy-warning]')).not.toBeNull()

    // 还原代理，修改备注并清空关联 Codex
    const codexSelect = document.querySelector<HTMLSelectElement>('#edit-kilo-linked-codex')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(
        proxyInput,
        'http://***@203.0.113.10:443',
      )
      proxyInput.dispatchEvent(new Event('input', { bubbles: true }))
      Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!.call(codexSelect, '')
      codexSelect.dispatchEvent(new Event('change', { bubbles: true }))
    })
    await act(async () => {
      document.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      await Promise.resolve()
    })

    // 即使后端返回 null 且后续 saveMemberships 失败弹窗保持打开，输入框与基线也已同步为 ''，绝不回填旧值
    expect(codexSelect.value).toBe('')
    expect(document.querySelector<HTMLInputElement>('#edit-kilo-linked-note')!.value).toBe('')
    expect(onClose).not.toHaveBeenCalled()

    // 再次提交（此时 saveMemberships 成功，且由于基线已同步不会重复发送 PATCH）
    mocks.updateMutateAsync.mockClear()
    mocks.saveMembershipsAsync.mockResolvedValueOnce({ failures: [] })
    await act(async () => {
      document.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      await Promise.resolve()
    })
    expect(mocks.updateMutateAsync).not.toHaveBeenCalled()
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('PATCH 返回 undefined 时基线同步不抛 TypeError，仍正常完成关闭', async () => {
    const kiloRow: AccountRow = {
      account_id: 'kilo-edit-undef',
      group_name: 'KILO',
      groups: [{ name: 'KILO', priority: 100 }],
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: {},
      created_at: 10,
      kilo_linked_gpt_note: null,
    }
    const onClose = vi.fn()
    mocks.updateMutateAsync.mockResolvedValueOnce(undefined)
    mocks.saveMembershipsAsync.mockResolvedValueOnce({ failures: [] })

    mount(<EditAccountDialog open row={kiloRow} codexAccounts={mocks.accounts} onClose={onClose} />)
    const noteInput = document.querySelector<HTMLInputElement>('#edit-kilo-linked-note')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(noteInput, 'ok')
      noteInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      document.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      await Promise.resolve()
    })
    expect(mocks.saveMembershipsAsync).toHaveBeenCalledTimes(1)
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('启用中 Kilo 清空代理或并发超过 64 时在前端拦截提交', async () => {
    const kiloRow: AccountRow = {
      account_id: 'kilo-guard-ui',
      group_name: 'KILO',
      groups: [{ name: 'KILO', priority: 100 }],
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { proxy: 'http://***@203.0.113.10:443' },
      created_at: 10,
    }
    const onClose = vi.fn()
    mount(<EditAccountDialog open row={kiloRow} codexAccounts={mocks.accounts} onClose={onClose} />)

    const proxyInput = document.querySelector<HTMLInputElement>('#edit-account-proxy')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(proxyInput, '')
      proxyInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      document.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      await Promise.resolve()
    })
    expect(mocks.updateMutateAsync).not.toHaveBeenCalled()
    expect(document.body.textContent).toContain('禁止清空出口代理')

    // 还原代理，输入非法并发 65 -> 前端拦截
    const concInput = document.querySelector<HTMLInputElement>('#edit-account-concurrency')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(
        proxyInput,
        'http://***@203.0.113.10:443',
      )
      proxyInput.dispatchEvent(new Event('input', { bubbles: true }))
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(concInput, '65')
      concInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      document.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      await Promise.resolve()
    })
    expect(mocks.updateMutateAsync).not.toHaveBeenCalled()
    expect(onClose).not.toHaveBeenCalled()
  })
})
