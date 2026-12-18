// @vitest-environment happy-dom
import { act, useState } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import {
  countAccountHealth,
  matchesAccountHealth,
  matchesAccountStatus,
  type AccountConcurrencyFilter,
  type AccountStatusFilter,
} from '../lib'
import { formatQuotaTime } from '../quota'
import type { AccountRow, AccountRuntimeEntry } from '../types'
import { AccountMobileRow } from './AccountMobileRow'
import { AccountsHealthBar } from './AccountsHealthBar'
import { AccountsTable } from './AccountsTable'

let root: Root | null = null
let container: HTMLDivElement | null = null

const account: AccountRow = {
  account_id: 'agy-inspection-001', group_name: 'AGY', provider: 'agy', max_concurrency: 10,
  priority: 100, disabled: false, extra: {}, created_at: 1,
  groups: [{ name: 'AGY', priority: 0 }, { name: 'BACKUP', priority: 100 }],
  success_count: 20, failure_count: 2,
}
const live: AccountRuntimeEntry = {
  online: true,
  status: {
    account_id: account.account_id, priority: 100, disabled: false, reason: '',
    cooldown_remaining_secs: 0, failure_count: 0, available_permits: 0, max_concurrency: 10,
    rpm_used: 3, rpm_limit: 20,
    quota: {
      used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'PRO',
      windows: [{ label: 'Gemini 5h', percent_used: 17 }, { label: 'Gemini 周', percent_used: 42 }],
    },
  },
}

function render(element: React.ReactNode) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => root!.render(<I18nProvider>{element}</I18nProvider>))
}

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
})

describe('账号手机紧凑行', () => {
  it('渲染档位徽标、满载并发状态，并可就地展开完整信息', () => {
    render(<AccountMobileRow row={account} runtime={live} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    expect(container?.textContent).toContain('PRO')
    expect(container?.textContent).toContain('10/10')
    expect(container?.querySelector('[data-account-concurrency="full"]')).not.toBeNull()
    expect(container?.querySelectorAll('[data-quota-slot]')).toHaveLength(2)
    expect(container?.textContent).toContain('17%')
    expect(container?.textContent).toContain('42%')
    expect(container?.textContent).not.toContain('Gem 17/42')
    expect(container?.textContent).not.toContain('BACKUP: 低')
    expect(container!.querySelector('[data-account-status-dot="ok"]')).not.toBeNull()
    expect(container!.querySelector('[data-account-status-badge]')!.textContent).toBe('')

    const button = container!.querySelector<HTMLButtonElement>('article > button')!
    act(() => button.click())
    expect(button.getAttribute('aria-expanded')).toBe('true')
    expect(container?.textContent).toContain('Gemini 周 42%')
    expect(container?.textContent).toContain('BACKUP: 低')
    expect(container?.textContent).toContain('20 / 2')
    act(() => button.click())
    expect(button.getAttribute('aria-expanded')).toBe('false')
  })

  it('窗口冷却徽章只显示短类别，详细原因和恢复时间留在原因行', () => {
    const cooling = {
      ...live,
      status: { ...live.status, disabled: true, reason: 'quota_window' as const, cooldown_remaining_secs: 3000, available_permits: 10 },
    }
    render(<AccountMobileRow row={account} runtime={cooling} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    const badge = container!.querySelector('[data-account-status-badge]')!
    expect(badge.textContent).toBe('冷却')
    expect(badge.querySelector('.bg-amber-100')).not.toBeNull()
    expect(container!.querySelector('[data-account-status-reason]')!.textContent).toBe('额度窗口用完 · 50m 后恢复')
  })

  it.each([
    { label: '异常', reason: 'invalid_refresh_token', rowDisabled: false, online: true },
    { label: '用完', reason: 'quota_exhausted', rowDisabled: false, online: true },
    { label: '禁用', reason: '', rowDisabled: true, online: true },
    { label: '退役', reason: 'suspended_retired', rowDisabled: true, online: true },
    { label: '离线', reason: '', rowDisabled: false, online: false },
  ] as const)('$label 状态只显示短类别徽章', ({ label, reason, rowDisabled, online }) => {
    const row = { ...account, disabled: rowDisabled }
    const runtime = {
      ...live,
      online,
      status: { ...live.status, disabled: rowDisabled || reason !== '', reason },
    }
    render(<AccountMobileRow row={row} runtime={runtime} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    expect(container!.querySelector('[data-account-status-badge]')!.textContent).toBe(label)
  })

  it('并发异常有红态及可读原因', () => {
    const anomaly = { ...live, status: { ...live.status, available_permits: -1 } }
    render(<AccountMobileRow row={account} runtime={anomaly} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    const value = container!.querySelector('[data-account-concurrency="anomaly"]')!
    expect(value.textContent).toBe('11/10')
    expect(value.getAttribute('title')).toContain('在途数超过并发上限')
    expect(value.getAttribute('title')).toContain('可用许可为负数')
  })

  it('available_permits 缺失显示 ?/max，不显示虚假的 0/max', () => {
    const unknown = { ...live, status: { ...live.status, available_permits: undefined } }
    render(<AccountMobileRow row={account} runtime={unknown} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    expect(container!.querySelector('[data-account-concurrency="unknown"]')!.textContent).toBe('?/10')
    expect(container?.textContent).not.toContain('0/10')
  })

  it.each(['loading', 'error'] as const)('runtimeState=%s 时行显示中性未知且不标红', (runtimeState) => {
    render(<AccountMobileRow row={account} runtimeState={runtimeState} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    const article = container!.querySelector('article')!
    expect(article.getAttribute('data-account-status')).toBe('unknown')
    expect(article.querySelector('[data-account-status-badge]')!.textContent).toBe('未知')
    expect(article.querySelector('[data-account-concurrency="unknown"]')!.textContent).toBe('?/10')
    expect(article.querySelector('[data-account-concurrency="unknown"]')!.className).toContain('bg-black/5')
    expect(article.querySelector('[data-account-concurrency="unknown"]')!.className).not.toContain('bg-rose-100')
  })

  it('⋯ 菜单不触发整行展开，菜单动作仍可用', () => {
    const onSelect = vi.fn()
    render(<AccountMobileRow row={account} runtime={live} groupColors={new Map()} providerFilter="agy" actions={[{ id: 'edit', label: '编辑', onSelect }]} />)
    const rowButton = container!.querySelector<HTMLButtonElement>('article > button')!
    const menuButton = container!.querySelector<HTMLButtonElement>('[data-account-actions] button')!
    act(() => menuButton.click())
    expect(rowButton.getAttribute('aria-expanded')).toBe('false')
    expect(menuButton.getAttribute('aria-expanded')).toBe('true')
    act(() => container!.querySelector<HTMLButtonElement>('[data-account-actions] div div button')!.click())
    expect(onSelect).toHaveBeenCalledTimes(1)
    expect(rowButton.getAttribute('aria-expanded')).toBe('false')
  })

  it('积分型显示已用比例、剩余值和 cursor 美元单位', () => {
    const cursor = { ...account, account_id: 'cursor-1', provider: 'cursor' }
    const runtime = {
      ...live,
      status: {
        ...live.status,
        account_id: cursor.account_id,
        quota: { used: 2.2, limit: 50, remaining: 47.8, percent_used: 4.4 },
      },
    }
    render(<AccountMobileRow row={cursor} runtime={runtime} groupColors={new Map()} providerFilter="cursor" actions={[]} />)
    expect(container!.querySelector('[data-mobile-credits]')!.textContent).toContain('剩 $47.80 / $50')
    expect(container!.querySelector('[data-mobile-pools]')).toBeNull()
  })

  it('同池多个周窗口在槽位显示最高用量，展开区仍列出全部窗口', () => {
    const runtime = {
      ...live,
      status: {
        ...live.status,
        quota: {
          used: 0, limit: 0, remaining: 0, percent_used: 0,
          windows: [{ label: 'Gemini 周', percent_used: 24 }, { label: 'Gemini 周', percent_used: 87 }, { label: 'Gemini 周', percent_used: 45 }],
        },
      },
    }
    render(<AccountMobileRow row={account} runtime={runtime} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    expect(container!.querySelectorAll('[data-quota-slot]')).toHaveLength(1)
    expect(container!.querySelector('[data-meter-value]')!.textContent).toBe('87%')

    act(() => container!.querySelector<HTMLButtonElement>('article > button')!.click())
    const expanded = container!.querySelector('dl')!
    expect(expanded.textContent).toContain('Gemini 周 24%')
    expect(expanded.textContent).toContain('Gemini 周 87%')
    expect(expanded.textContent).toContain('Gemini 周 45%')
  })

  it('全部提供方下 quota 为 null 的账号只显示一个未知额度占位', () => {
    const cursor = { ...account, account_id: 'cursor-no-quota', provider: 'cursor' }
    const runtime = {
      ...live,
      status: { ...live.status, account_id: cursor.account_id, quota: null },
    }
    render(<AccountMobileRow row={cursor} runtime={runtime} groupColors={new Map()} providerFilter="all" actions={[]} poolNames={['Gemini', 'Claude/GPT']} />)
    expect(container!.querySelector('[data-mobile-pools]')).toBeNull()
    expect(container!.querySelectorAll('[data-mobile-quota-unknown]')).toHaveLength(1)
    expect(container!.querySelector('[data-mobile-quota-unknown]')!.textContent).toBe('—')
    expect(container!.textContent).not.toContain('Gemini')
    expect(container!.textContent).not.toContain('Claude/GPT')
  })

  it.each([
    [Number.NaN, '—', '0%'],
    [-12, '0%', '2%'],
    [123.6, '124%', '100%'],
  ])('窗口 percent_used=%s 显示为 %s，条宽为 %s', (percentUsed, text, width) => {
    const runtime = {
      ...live,
      status: {
        ...live.status,
        quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, windows: [{ label: 'Gemini 5h', percent_used: percentUsed }] },
      },
    }
    render(<AccountMobileRow row={account} runtime={runtime} groupColors={new Map()} providerFilter="agy" actions={[]} />)
    expect(container!.querySelector('[data-meter-value]')!.textContent).toBe(text)
    expect(container!.querySelector<HTMLElement>('[data-meter-fill]')!.style.width).toBe(width)
    expect(container!.textContent).not.toContain('NaN%')
  })

  it('Codex plan_tier 为 null 时从 quota.label 显示短档名 Badge', () => {
    const codex = { ...account, account_id: 'codex-1', provider: 'codex' }
    const runtime = {
      ...live,
      status: {
        ...live.status,
        account_id: codex.account_id,
        quota: {
          used: 0, limit: 0, remaining: 0, percent_used: 0,
          plan_tier: null, label: 'SELF_SERVE_BUSINESS_PROLITE',
          windows: [{ label: '5h', percent_used: 12 }, { label: '7d', percent_used: 34 }],
        },
      },
    }
    render(<AccountMobileRow row={codex} runtime={runtime} groupColors={new Map()} providerFilter="codex" actions={[]} />)
    expect(container!.querySelector('[title="PRO LITE"]')!.textContent).toBe('PRO LITE')
    expect(container!.textContent).not.toContain('SELF_SERVE_BUSINESS_PROLITE')
    expect(container!.querySelector('[data-mobile-pool="Codex"]')).not.toBeNull()
  })

  it('google-plan 7d 授权寿命在手机卡片渲染进度条、到期时间和 Ultra 3P 档位（不显示 —）', () => {
    const gp: AccountRow = { ...account, account_id: 'gp-1', group_name: 'GOOGLE_PLAN', provider: 'google-plan' }
    const exp = Math.floor(Date.now() / 1000) + 4 * 86_400
    const runtime: AccountRuntimeEntry = {
      ...live,
      status: {
        ...live.status,
        account_id: gp.account_id,
        quota: {
          used: 72, limit: 168, remaining: 96, percent_used: 42.85,
          plan_tier: 'Ultra 3P',
          windows: [{ label: '7d 授权寿命', percent_used: 42.85, reset_at: exp }],
        },
      },
    }
    render(<AccountMobileRow row={gp} runtime={runtime} groupColors={new Map()} providerFilter="google-plan" actions={[]} />)
    expect(container!.querySelector('[data-mobile-quota-unknown]')).toBeNull()
    expect(container!.querySelector('[title="ULTRA 3P"]')!.textContent).toBe('ULTRA 3P')
    expect(container!.querySelector('[data-mobile-pool="授权寿命"]')).not.toBeNull()
    expect(container!.querySelector('[data-quota-slot="7d"]')).not.toBeNull()
    expect(container!.querySelector('[data-meter-value]')!.textContent).toBe('43%')
    expect(container!.querySelector('[data-quota-expiry]')!.textContent).toBe(`到期：${formatQuotaTime(exp, 'zh')}`)

    act(() => container!.querySelector<HTMLButtonElement>('article > button')!.click())
    const expanded = container!.querySelector('dl')!
    expect(expanded.textContent).toContain('7d 授权寿命 43%')
    expect(expanded.textContent).toContain('后到期')
    expect(expanded.textContent).not.toContain('后重置')
  })

  it('L1 移动端菜单：纯 3P AGY 与 agy_disabled 账号隐藏对话测试与刷新 token；正常 AGY 与独立 google-plan 保留', () => {
    vi.stubGlobal('matchMedia', (query: string) => ({
      matches: false, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }))
    const rows: AccountRow[] = [
      { ...account, account_id: 'agy-pure-3p', agy_has_credentials: false, agy_disabled: true, google_plan_bound: true },
      { ...account, account_id: 'agy-off', agy_has_credentials: true, agy_disabled: true, google_plan_bound: true },
      { ...account, account_id: 'agy-ok', agy_has_credentials: true, agy_disabled: false },
      { ...account, account_id: 'gp-only', provider: 'google-plan', group_name: 'GOOGLE_PLAN' },
    ]
    render(
      <AccountsTable
        data={rows}
        loading={false}
        runtimeByAccount={new Map()}
        runtimeState="ready"
        groupColors={new Map()}
        quotaKind="windows"
        showOnDemand={false}
        loggedCreditsByAccount={undefined}
        busyId={null}
        onToggleDisabled={vi.fn()}
        onEdit={vi.fn()}
        onDelete={vi.fn()}
        onReset={vi.fn()}
        onRefresh={vi.fn()}
        onViewModels={vi.fn()}
        onEditOnDemand={vi.fn()}
        onUseResetCard={vi.fn()}
        onTestChat={vi.fn()}
        onResetCredit={vi.fn()}
      />,
    )

    const menuLabelsFor = (id: string): string[] => {
      const article = container!.querySelector(`article[data-account-row="${id}"]`)!
      const menuBtn = article.querySelector<HTMLButtonElement>('[data-account-actions] button')!
      act(() => menuBtn.click())
      const items = [...article.querySelectorAll<HTMLButtonElement>('[data-account-actions] div div button')]
        .map((b) => b.textContent ?? '')
      act(() => menuBtn.click())
      return items
    }

    const pure3pLabels = menuLabelsFor('agy-pure-3p')
    expect(pure3pLabels.some((l) => l.includes('对话测试'))).toBe(false)
    expect(pure3pLabels.some((l) => l.includes('强制刷新'))).toBe(false)

    const agyOffLabels = menuLabelsFor('agy-off')
    expect(agyOffLabels.some((l) => l.includes('对话测试'))).toBe(false)
    expect(agyOffLabels.some((l) => l.includes('强制刷新'))).toBe(false)

    const agyOkLabels = menuLabelsFor('agy-ok')
    expect(agyOkLabels.some((l) => l.includes('对话测试'))).toBe(true)
    expect(agyOkLabels.some((l) => l.includes('强制刷新'))).toBe(true)

    const gpLabels = menuLabelsFor('gp-only')
    expect(gpLabels.some((l) => l.includes('对话测试'))).toBe(true)
    expect(gpLabels.some((l) => l.includes('强制刷新'))).toBe(true)
  })
})

describe('健康概览组件', () => {
  function Harness() {
    const [status, setStatus] = useState<AccountStatusFilter | 'all'>('all')
    const [concurrency, setConcurrency] = useState<AccountConcurrencyFilter | 'all'>('all')
    const idle = { ...account, account_id: 'agy-idle' }
    const rows = [account, idle]
    const runtimes = new Map([
      [account.account_id, live],
      [idle.account_id, { ...live, status: { ...live.status, account_id: idle.account_id, available_permits: 10 } }],
    ])
    const visible = rows.filter((row) =>
      matchesAccountStatus(row, runtimes.get(row.account_id), status)
      && matchesAccountHealth(row, runtimes.get(row.account_id), concurrency))
    const counts = countAccountHealth(rows, runtimes, 'ready', { status, concurrency })
    return <>
      <AccountsHealthBar
        counts={counts}
        statusValue={status}
        concurrencyValue={concurrency}
        onStatusChange={setStatus}
        onConcurrencyChange={setConcurrency}
      />
      <div data-testid="filtered-rows">{visible.map((row) => row.account_id).join(',')}</div>
    </>
  }

  it('非零标签保持正常对比度，问题类别使用警示变体', () => {
    vi.stubGlobal('matchMedia', (query: string) => ({
      matches: false, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }))
    render(<AccountsHealthBar
      counts={{ ok: 25, abnormal: 1, cooling: 59, exhausted: 0, full: 2, concurrency_anomaly: 3, disabled: 4 }}
      statusValue="all"
      concurrencyValue="all"
      onStatusChange={vi.fn()}
      onConcurrencyChange={vi.fn()}
    />)
    const badge = (filter: string) => container!.querySelector(`[data-health-filter="${filter}"] span`)!
    expect(badge('ok').className).toContain('text-foreground')
    expect(badge('ok').className).not.toContain('opacity-50')
    expect(badge('cooling').className).toContain('text-foreground')
    expect(badge('abnormal').className).toContain('bg-rose-100')
    expect(badge('full').className).toContain('bg-amber-100')
    expect(badge('concurrency_anomaly').className).toContain('bg-rose-100')
    expect(badge('exhausted').className).toContain('opacity-50')
  })

  it('点满并发筛出对应账号，再点取消', () => {
    render(<Harness />)
    const full = container!.querySelector<HTMLButtonElement>('[data-health-filter="full"]')!
    expect(full.textContent).toContain('1')
    expect(container!.querySelector('[data-testid="filtered-rows"]')!.textContent).toContain('agy-idle')
    act(() => full.click())
    expect(full.getAttribute('aria-pressed')).toBe('true')
    expect(container!.querySelector('[data-testid="filtered-rows"]')!.textContent).toBe('agy-inspection-001')
    expect(container!.querySelector<HTMLButtonElement>('[data-health-filter="ok"]')!.getAttribute('aria-pressed')).toBe('false')
    act(() => full.click())
    expect(container!.querySelector('[data-testid="filtered-rows"]')!.textContent).toContain('agy-idle')
  })

  it('状态标签与满并发可叠加，七个标签自动换行且不横滚', () => {
    render(<Harness />)
    const bar = container!.querySelector('[aria-label="健康概览"]')!
    expect(bar.querySelectorAll('[data-health-filter]')).toHaveLength(7)
    expect(bar.className).toContain('flex-wrap')
    expect(bar.className).not.toContain('overflow-x-auto')

    act(() => container!.querySelector<HTMLButtonElement>('[data-health-filter="ok"]')!.click())
    act(() => container!.querySelector<HTMLButtonElement>('[data-health-filter="full"]')!.click())
    expect(container!.querySelector<HTMLButtonElement>('[data-health-filter="ok"]')!.getAttribute('aria-pressed')).toBe('true')
    expect(container!.querySelector<HTMLButtonElement>('[data-health-filter="full"]')!.getAttribute('aria-pressed')).toBe('true')
    expect(container!.querySelector('[data-testid="filtered-rows"]')!.textContent).toBe('agy-inspection-001')
  })

  it('活跃会话上限打满时在桌面并发列与手机展开详情中醒目标注，不限时仅在提示中显示', () => {
    const codexRow: AccountRow = {
      account_id: 'codex-cap-001', group_name: 'CODEX', provider: 'codex', max_concurrency: 4,
      priority: 0, disabled: false, extra: {}, created_at: 1,
      groups: [{ name: 'CODEX', priority: 0 }],
    }
    const cappedRuntime: AccountRuntimeEntry = {
      online: true,
      status: {
        account_id: codexRow.account_id, priority: 0, disabled: false, reason: '',
        cooldown_remaining_secs: 0, failure_count: 0, available_permits: 4, max_concurrency: 4,
        rpm_used: 1, rpm_limit: 24, active_threads: 3, thread_cap: 3,
      },
    }
    const uncappedRuntime: AccountRuntimeEntry = {
      ...cappedRuntime,
      status: { ...cappedRuntime.status, thread_cap: 0 },
    }

    // 桌面视图：并发空闲 0/4，但会话 3/3 满载时必须明确标红
    vi.stubGlobal('matchMedia', (query: string) => ({
      matches: true, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }))
    render(
      <AccountsTable
        data={[codexRow]}
        loading={false}
        runtimeByAccount={new Map([[codexRow.account_id, cappedRuntime]])}
        runtimeState="ready"
        groupColors={new Map()}
        quotaKind="windows"
        showOnDemand={false}
        loggedCreditsByAccount={new Map()}
        busyId={null}
        onToggleDisabled={vi.fn()}
        onEdit={vi.fn()}
        onDelete={vi.fn()}
        onReset={vi.fn()}
        onRefresh={vi.fn()}
        onViewModels={vi.fn()}
        onEditOnDemand={vi.fn()}
        onUseResetCard={vi.fn()}
        onTestChat={vi.fn()}
        onResetCredit={vi.fn()}
      />,
    )
    const capPill = container!.querySelector('[data-account-thread-cap="full"]')!
    expect(capPill).not.toBeNull()
    expect(capPill.textContent).toBe('会话 3/3')
    expect(capPill.getAttribute('title')).toContain('活跃会话已满：3/3')

    // 切到不限（thread_cap=0）：桌面不渲染告警胶囊，提示保留活跃会话数
    act(() => root!.unmount())
    container?.remove()
    render(
      <AccountsTable
        data={[codexRow]}
        loading={false}
        runtimeByAccount={new Map([[codexRow.account_id, uncappedRuntime]])}
        runtimeState="ready"
        groupColors={new Map()}
        quotaKind="windows"
        showOnDemand={false}
        loggedCreditsByAccount={new Map()}
        busyId={null}
        onToggleDisabled={vi.fn()}
        onEdit={vi.fn()}
        onDelete={vi.fn()}
        onReset={vi.fn()}
        onRefresh={vi.fn()}
        onViewModels={vi.fn()}
        onEditOnDemand={vi.fn()}
        onUseResetCard={vi.fn()}
        onTestChat={vi.fn()}
        onResetCredit={vi.fn()}
      />,
    )
    expect(container!.querySelector('[data-account-thread-cap]')).toBeNull()
    expect(container!.querySelector('[data-account-concurrency]')!.getAttribute('title')).toContain('活跃会话：3（不限）')

    // 手机视图展开后展示活跃会话行
    act(() => root!.unmount())
    container?.remove()
    render(<AccountMobileRow row={codexRow} runtime={cappedRuntime} groupColors={new Map()} providerFilter="codex" actions={[]} />)
    act(() => container!.querySelector<HTMLButtonElement>('article > button')!.click())
    const mobileCap = container!.querySelector('[data-account-thread-cap="full"]')!
    expect(mobileCap).not.toBeNull()
    expect(mobileCap.textContent).toBe('3/3')
  })
})
