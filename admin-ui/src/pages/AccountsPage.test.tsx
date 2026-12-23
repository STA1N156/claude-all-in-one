// @vitest-environment happy-dom
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { GOOGLE_PLAN_MONTHLY_WINDOW_SECS, type WindowCostPlan } from '@/features/accounts/window-cost'
import type { WindowCostRequest } from '@/features/usage/types'
import { I18nProvider } from '@/lib/i18n'
import type { AccountRow, AccountRuntimeInstance } from '@/features/accounts/types'

import AccountsPage from './AccountsPage'

const account: AccountRow = {
  account_id: 'agy-test', group_name: 'AGY', provider: 'agy', max_concurrency: 10,
  priority: 100, disabled: false, extra: {}, created_at: 1,
}
const runtime: AccountRuntimeInstance[] = [{
  instance: '0', group: 'AGY', online: true,
  accounts_status: [{
    account_id: account.account_id, priority: 100, disabled: true,
    reason: 'invalid_refresh_token', cooldown_remaining_secs: 0, failure_count: 2,
    available_permits: 10, max_concurrency: 10,
    quota: { plan_tier: 'PRO', used: 0, limit: 100, remaining: 100, percent_used: 0 },
  }],
}]
const staleDataUpdatedAt = 1700000000000
const queryState = vi.hoisted(() => ({
  runtime: 'ready' as 'ready' | 'loading' | 'error' | 'stale',
  noAccounts: false,
  egressPoolStatus: null as {
    configured: boolean
    online: boolean
    default_exclusivity: string
    stats?: { total_proxies: number; active_leases: number; active_taints: number; needs_review_count: number }
  } | null,
  syncEgressMutate: vi.fn(),
  accountsOverride: null as AccountRow[] | null,
  runtimeOverride: null as AccountRuntimeInstance[] | null,
  lastWindowCostCall: null as {
    keys: string[]
    items: WindowCostRequest[]
    buildPlan?: (nowSec: number) => WindowCostPlan
  } | null,
}))
function mutation() {
  return { isPending: false, isError: false, error: null, variables: undefined, mutate: vi.fn() }
}

vi.mock('@/features/accounts/hooks', () => ({
  useAccounts: () => ({
    data: queryState.noAccounts ? [] : (queryState.accountsOverride ?? [account]),
    isPending: false,
    isSuccess: true,
    isError: false,
    error: null,
  }),
  useAccountsRuntime: () => queryState.runtime === 'loading'
    ? { data: undefined, dataUpdatedAt: 0, isPending: true, isError: false, error: null }
    : queryState.runtime === 'error'
      ? { data: undefined, dataUpdatedAt: 0, isPending: false, isError: true, error: new Error('500') }
      : {
        data: queryState.runtimeOverride ?? runtime,
        dataUpdatedAt: staleDataUpdatedAt,
        isPending: false,
        isSuccess: queryState.runtime === 'ready',
        isError: queryState.runtime === 'stale',
        error: queryState.runtime === 'stale' ? new Error('poll failed') : null,
      },
  useDeleteAccount: mutation,
  useFetchAccountQuota: mutation,
  useRefreshAccount: mutation,
  useResetAccount: mutation,
  useResetAccountGooglePlan: mutation,
  useUpdateAccount: mutation,
}))
vi.mock('@/features/groups/hooks', () => ({ useGroups: () => ({ data: [] }) }))
vi.mock('@/features/egress-pool/hooks', () => ({
  useEgressPoolStatus: () => ({ data: queryState.egressPoolStatus }),
  useSyncExistingEgressLeases: () => ({
    isPending: false,
    isError: false,
    error: null,
    mutate: queryState.syncEgressMutate,
  }),
}))
vi.mock('@/features/usage/hooks', () => ({
  useAccountCreditTotals: () => ({ data: undefined }),
  useWindowCosts: (
    keys: string[],
    items: WindowCostRequest[],
    buildPlan?: (nowSec: number) => WindowCostPlan,
  ) => {
    queryState.lastWindowCostCall = { keys, items, buildPlan }
    return { data: undefined }
  },
}))
vi.mock('@/features/accounts/components/AccountsTable', () => ({
  AccountsTable: ({ data, empty }: { data: AccountRow[]; empty?: ReactNode }) => <>
    <div data-testid="account-total">{data.length}</div>
    {data.length === 0 && <div data-testid="account-empty">{empty ?? '还没有账号，点击右上角「导入账号」批量导入，或用「OAuth 上号」「Cursor 上号」逐个添加'}</div>}
  </>,
}))
vi.mock('@/features/accounts/components/AccountsPagination', () => ({
  AccountsPagination: ({ total }: { total: number }) => <div data-testid="pagination-total">{total}</div>,
}))
vi.mock('@/features/accounts/components/AccountModelsDialog', () => ({ AccountModelsDialog: () => null }))
vi.mock('@/features/accounts/components/OnDemandDialog', () => ({ OnDemandDialog: () => null }))
vi.mock('@/features/accounts/components/TestChatDialog', () => ({ TestChatDialog: () => null }))
vi.mock('@/features/accounts/components/ResetCreditDialog', () => ({ ResetCreditDialog: () => null }))
vi.mock('@/features/accounts/components/CursorAccountDialog', () => ({ CursorAccountDialog: () => null }))
vi.mock('@/features/accounts/components/KiloDeviceAuthDialog', () => ({ KiloDeviceAuthDialog: () => null }))
vi.mock('@/features/accounts/components/EditAccountDialog', () => ({ EditAccountDialog: () => null }))
vi.mock('@/features/accounts/components/ImportAccountsDialog', () => ({ ImportAccountsDialog: () => null }))
vi.mock('@/features/accounts/components/OAuthAccountDialog', () => ({ OAuthAccountDialog: () => null }))

let root: Root | null = null
let container: HTMLDivElement | null = null

beforeEach(() => {
  queryState.runtime = 'ready'
  queryState.noAccounts = false
  queryState.egressPoolStatus = null
  queryState.syncEgressMutate.mockReset()
  queryState.accountsOverride = null
  queryState.runtimeOverride = null
  queryState.lastWindowCostCall = null
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: false, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }),
  })
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

function render() {
  act(() => root!.render(<I18nProvider><AccountsPage /></I18nProvider>))
}

function changeSelect(index: number, value: string) {
  const select = container!.querySelectorAll('select')[index]
  act(() => {
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!.call(select, value)
    select.dispatchEvent(new Event('change', { bubbles: true }))
  })
}

describe('账号页巡检集成', () => {
  it('顶部只汇总在线、启用且有剩余积分的 Kiro 账号', () => {
    const ids = ['available', 'exhausted', 'pending', 'disabled', 'offline', 'runtime-disabled']
    queryState.accountsOverride = [
      account,
      ...ids.map((id) => ({ ...account, account_id: id, provider: 'kiro', disabled: id === 'disabled' })),
    ]
    const status = runtime[0].accounts_status![0]
    queryState.runtimeOverride = ids.map((id, index) => ({
      ...runtime[0],
      instance: String(index),
      online: id !== 'offline',
      accounts_status: [{
        ...status,
        account_id: id,
        disabled: id === 'runtime-disabled',
        quota: id === 'pending' ? null : {
          limit: 100, used: id === 'exhausted' ? 100 : 25,
          remaining: id === 'exhausted' ? 0 : 75, percent_used: id === 'exhausted' ? 100 : 25,
        },
      }],
    }))
    render()
    const card = container!.querySelector('[role="progressbar"][aria-label="可用账号总额度"]')!.closest('section')!
    expect(card.textContent).toContain('已用 25 / 100 · 1 个账号')
    expect(card.textContent).toContain('剩余 75 点')
    expect(card.textContent).toContain('1 个账号额度待同步')
    changeSelect(1, 'agy')
    expect(container!.textContent).not.toContain('可用账号总额度')
  })

  it('手机上号按钮只显示一个加号', () => {
    render()
    expect(container!.querySelector('summary')!.textContent).toBe('＋ 上号')
    expect(container!.querySelector('summary')!.textContent).not.toContain('＋ ＋')
  })

  it('点异常标签同步状态下拉，列表与分页总数一致', () => {
    render()
    act(() => container!.querySelector<HTMLButtonElement>('[data-health-filter="abnormal"]')!.click())
    expect(container!.querySelector('select')!.value).toBe('abnormal')
    expect(container!.querySelector('[data-testid="account-total"]')!.textContent).toBe('1')
    expect(container!.querySelector('[data-testid="pagination-total"]')!.textContent).toBe('1')
  })

  it('runtime 请求失败时全部健康标签显示未知', () => {
    queryState.runtime = 'error'
    render()
    const labels = [...container!.querySelectorAll('[data-health-filter]')]
    expect(labels).toHaveLength(7)
    for (const label of labels) expect(label.textContent).toMatch(/—$/)
    expect(container!.querySelector('[data-testid="account-total"]')!.textContent).toBe('1')
  })

  it('筛选空态列出生效条件，清除后恢复提供方、状态、并发和档位', () => {
    render()
    changeSelect(1, 'kiro')
    expect(container!.querySelector('[data-filtered-empty]')!.textContent).toContain('当前筛选下没有账号')
    expect(container!.querySelector('[data-filtered-empty]')!.textContent).toContain('提供方：Kiro')
    expect(container!.querySelector('[data-testid="account-empty"]')!.textContent).not.toContain('OAuth 上号')

    act(() => container!.querySelector<HTMLButtonElement>('[data-clear-filters]')!.click())
    expect(container!.querySelectorAll('select')[1].value).toBe('all')
    expect(container!.querySelector('[data-testid="account-total"]')!.textContent).toBe('1')

    changeSelect(2, 'PRO')
    act(() => container!.querySelector<HTMLButtonElement>('[data-health-filter="ok"]')!.click())
    act(() => container!.querySelector<HTMLButtonElement>('[data-health-filter="full"]')!.click())
    const empty = container!.querySelector('[data-filtered-empty]')!
    expect(empty.textContent).toContain('订阅档：PRO')
    expect(empty.textContent).toContain('状态：正常')
    expect(empty.textContent).toContain('并发：满并发')
    act(() => container!.querySelector<HTMLButtonElement>('[data-clear-filters]')!.click())
    const selects = container!.querySelectorAll('select')
    expect(selects[0].value).toBe('all')
    expect(selects[1].value).toBe('all')
    expect(selects[2].value).toBe('all')
    expect(container!.querySelector<HTMLButtonElement>('[data-health-filter="full"]')!.getAttribute('aria-pressed')).toBe('false')
    expect(container!.querySelector('[data-testid="account-total"]')!.textContent).toBe('1')
  })

  it('确实没有账号时保留原上号提示', () => {
    queryState.noAccounts = true
    render()
    expect(container!.querySelector('[data-filtered-empty]')).toBeNull()
    expect(container!.querySelector('[data-testid="account-empty"]')!.textContent).toContain('OAuth 上号')
  })

  it.each([
    ['loading', '运行态加载中'],
    ['error', '运行态获取失败'],
  ] as const)('runtime %s 时禁用状态与并发控件，并暂停已选筛选', (state, hint) => {
    render()
    act(() => container!.querySelector<HTMLButtonElement>('[data-health-filter="ok"]')!.click())
    expect(container!.querySelector('[data-testid="account-total"]')!.textContent).toBe('0')

    queryState.runtime = state
    render()
    expect(container!.querySelector('[data-testid="account-total"]')!.textContent).toBe('1')
    expect(container!.querySelector('[data-testid="pagination-total"]')!.textContent).toBe('1')
    expect(container!.querySelectorAll('select')[0].disabled).toBe(true)
    expect(container!.querySelectorAll('select')[0].value).toBe('ok')
    for (const label of container!.querySelectorAll<HTMLButtonElement>('[data-health-filter]')) {
      expect(label.disabled).toBe(true)
    }
    expect(container!.querySelector('[data-runtime-filter-hint]')!.textContent).toContain(hint)
  })

  it('轮询失败但有旧数据时保留可用筛选并标出最后成功时间', () => {
    queryState.runtime = 'stale'
    render()
    const time = new Date(staleDataUpdatedAt).toLocaleTimeString('zh-CN', {
      hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23',
    })
    expect(container!.textContent).toContain(`数据停留在 ${time}`)
    expect(container!.textContent).not.toContain('显示为未知')
    expect(container!.querySelector('[data-runtime-filter-hint]')).toBeNull()
    expect(container!.querySelectorAll('select')[0].disabled).toBe(false)
    for (const label of container!.querySelectorAll<HTMLButtonElement>('[data-health-filter]')) {
      expect(label.disabled).toBe(false)
    }
    act(() => container!.querySelector<HTMLButtonElement>('[data-health-filter="abnormal"]')!.click())
    expect(container!.querySelector('[data-testid="account-total"]')!.textContent).toBe('1')
  })

  it('配置 gw-egress 且在线时展示代理池状态条并支持一键同步存量租约', () => {
    queryState.egressPoolStatus = {
      configured: true,
      online: true,
      default_exclusivity: 'shared',
      stats: { total_proxies: 3, active_leases: 5, active_taints: 0, needs_review_count: 0 },
    }
    queryState.syncEgressMutate.mockImplementation((_arg, opts) => {
      opts?.onSuccess?.({
        synced: 5,
        adopted: 0,
        already_synced: 0,
        unmatched: 1,
        ambiguous: 0,
        failed: 1,
        details: [
          {
            account_id: 'agy-miss',
            provider: 'agy',
            lane: 'primary',
            outcome: 'unmatched',
            reason: '代理池中未找到匹配 IP',
          },
          {
            account_id: 'agy-fail',
            provider: 'agy',
            lane: 'primary',
            outcome: 'failed',
            reason: '租约容量已满',
          },
        ],
      })
    })
    render()

    const bar = container!.querySelector('[data-testid="egress-pool-bar"]')
    expect(bar).not.toBeNull()
    expect(bar!.textContent).toContain('代理池在线')
    expect(bar!.textContent).toContain('3 节点 · 5 租约')

    const syncBtn = container!.querySelector<HTMLButtonElement>('[data-testid="egress-pool-sync-btn"]')!
    expect(syncBtn.disabled).toBe(false)
    act(() => syncBtn.click())

    expect(queryState.syncEgressMutate).toHaveBeenCalledTimes(1)
    const resultEl = container!.querySelector('[data-testid="egress-pool-sync-result"]')
    expect(resultEl).not.toBeNull()
    expect(resultEl!.textContent).toContain('补登记 5')
    const detailsEl = container!.querySelector('[data-testid="egress-pool-sync-details"]')
    expect(detailsEl).not.toBeNull()
    expect(detailsEl!.textContent).toContain('agy-miss')
    expect(detailsEl!.textContent).toContain('租约容量已满')
  })

  it('没有独立 google-plan 账号时不渲染空的 Ultra 3P (0) 渠道 tab', () => {
    render()
    const providerSelect = container!.querySelectorAll('select')[1]
    const options = [...providerSelect.options].map((o) => ({ value: o.value, text: o.textContent }))
    expect(options.some((o) => o.value === 'google-plan')).toBe(false)
    expect(container!.textContent).not.toContain('Ultra 3P (0)')
  })

  it('M6.8: 向 useWindowCosts 传递动态重算函数，长驻页面 >24h 重拉时产出新鲜 30d since', () => {
    queryState.accountsOverride = [
      { ...account, account_id: 'agy-bound-3p', google_plan_bound: true },
    ]
    render()
    const call = queryState.lastWindowCostCall
    expect(call).not.toBeNull()
    expect(call!.buildPlan).toBeTypeOf('function')

    const futureNow = Math.floor(Date.now() / 1000) + 30 * 3600
    const freshPlan = call!.buildPlan!(futureNow)
    expect(freshPlan.requests).toHaveLength(1)
    expect(freshPlan.requests[0].lane).toBe('google-plan')
    expect(freshPlan.requests[0].since).toBe(
      Math.floor((futureNow - GOOGLE_PLAN_MONTHLY_WINDOW_SECS) / 60) * 60,
    )
  })
})
