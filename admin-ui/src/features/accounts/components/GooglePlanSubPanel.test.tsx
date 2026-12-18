// @vitest-environment happy-dom
import { AxiosError, type InternalAxiosRequestConfig } from 'axios'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'

import type { WindowCost } from '@/features/usage/types'
import { I18nProvider } from '@/lib/i18n'

import type { AccountRow, AccountRuntimeEntry, UpdateAccountPayload } from '../types'
import { googlePlanMonthlyCostKey } from '../window-cost'
import { AccountMobileRow } from './AccountMobileRow'
import { AccountTableRow } from './AccountTableRow'
import { deriveGooglePlanLaneView } from './GooglePlanSubPanel'

let root: Root | null = null
let container: HTMLDivElement | null = null

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  localStorage.clear()
})

function mount(node: React.ReactNode) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => root!.render(<I18nProvider>{node}</I18nProvider>))
}

function makeAgyRow(overrides: Partial<AccountRow> = {}): AccountRow {
  return {
    account_id: 'agy-3p-1',
    group_name: 'AGY',
    provider: 'agy',
    max_concurrency: 5,
    priority: 100,
    disabled: false,
    extra: {},
    created_at: 1,
    groups: [{ name: 'AGY', priority: 0 }],
    ...overrides,
  }
}

function makeAgyRuntime(
  overrides: Partial<AccountRuntimeEntry['status']> = {},
  online = true,
): AccountRuntimeEntry {
  return {
    online,
    status: {
      account_id: 'agy-3p-1',
      priority: 100,
      disabled: false,
      reason: '',
      cooldown_remaining_secs: 0,
      failure_count: 0,
      available_permits: 5,
      max_concurrency: 5,
      ...overrides,
    },
  }
}

function renderDesktopRow(
  row: AccountRow,
  runtime: AccountRuntimeEntry,
  handlers: {
    windowCosts?: Map<string, WindowCost>
    onUpdateGooglePlan?: (id: string, patch: UpdateAccountPayload) => unknown | Promise<unknown>
    onResetGooglePlan?: (id: string) => void
    onBindGooglePlan?: (row: AccountRow) => void
  } = {},
) {
  mount(
    <table>
      <tbody>
        <AccountTableRow
          row={row}
          runtime={runtime}
          runtimeState="ready"
          groupColors={new Map()}
          quotaKind="windows"
          showOnDemand={false}
          loggedCredits={undefined}
          windowCosts={handlers.windowCosts}
          busy={false}
          colSpan={12}
          onToggleDisabled={vi.fn()}
          onEdit={vi.fn()}
          onDelete={vi.fn()}
          onReset={vi.fn()}
          onRefresh={vi.fn()}
          onViewModels={vi.fn()}
          onEditOnDemand={vi.fn()}
          onTestChat={vi.fn()}
          onResetCredit={vi.fn()}
          onUpdateGooglePlan={handlers.onUpdateGooglePlan}
          onResetGooglePlan={handlers.onResetGooglePlan}
          onBindGooglePlan={handlers.onBindGooglePlan}
        />
      </tbody>
    </table>,
  )
}

describe('AGY 折叠 3P 通道面板（桌面端）', () => {
  it('非 AGY 行不渲染 3P 折叠胶囊', () => {
    const kiroRow = makeAgyRow({ account_id: 'kiro-1', provider: 'kiro' })
    renderDesktopRow(kiroRow, makeAgyRuntime({ account_id: 'kiro-1' }))
    expect(container!.querySelector('[data-gp-toggle]')).toBeNull()
  })

  it('未绑定状态默认折叠显示「3P 未绑定」，展开后 3P 开关置灰，点击绑定触发回调', () => {
    const onBindGooglePlan = vi.fn()
    const onUpdateGooglePlan = vi.fn()
    const row = makeAgyRow({ google_plan_bound: false })
    renderDesktopRow(row, makeAgyRuntime(), { onBindGooglePlan, onUpdateGooglePlan })

    const toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle).not.toBeNull()
    expect(toggle.getAttribute('aria-expanded')).toBe('false')
    expect(toggle.getAttribute('data-gp-pill-state')).toBe('unbound')
    expect(toggle.textContent).toContain('3P 未绑定')
    expect(container!.querySelector('[data-gp-subrow]')).toBeNull()

    act(() => toggle.click())
    expect(toggle.getAttribute('aria-expanded')).toBe('true')
    const subrow = container!.querySelector('[data-gp-subrow="agy-3p-1"]')!
    expect(subrow).not.toBeNull()
    expect(subrow.querySelector('td')!.getAttribute('colspan')).toBe('12')

    const thirdPartySwitch = subrow.querySelector<HTMLButtonElement>('[data-gp-toggle-enabled]')!
    expect(thirdPartySwitch.disabled).toBe(true)
    const agySwitch = subrow.querySelector<HTMLButtonElement>('[data-gp-toggle-agy]')!
    expect(agySwitch.disabled).toBe(false)
    expect(agySwitch.getAttribute('aria-checked')).toBe('true')

    expect(subrow.querySelector('[data-gp-action="reset"]')).toBeNull()
    expect(subrow.querySelector('[data-gp-action="unbind"]')).toBeNull()

    const bindBtn = subrow.querySelector<HTMLButtonElement>('[data-gp-action="bind"]')!
    expect(bindBtn.textContent).toContain('绑定 3P 授权')
    act(() => bindBtn.click())
    expect(onBindGooglePlan).toHaveBeenCalledWith(row)
  })

  it('已绑定且健康状态显示剩余天数，展开支持双开关、优先级、续签、重置与解绑确认', () => {
    const nowSec = Math.floor(Date.now() / 1000)
    const expSec = nowSec + Math.round(5.2 * 86_400)
    const onUpdateGooglePlan = vi.fn()
    const onResetGooglePlan = vi.fn()
    const onBindGooglePlan = vi.fn()

    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      google_plan_priority: 'inherit',
      google_plan_email: 'alice@example.com',
      agy_disabled: false,
    })
    const runtime = makeAgyRuntime({
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'inherit',
        agy_disabled: false,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        in_flight: 2,
        quota: {
          used: 43,
          limit: 168,
          remaining: 125,
          percent_used: 25.7,
          windows: [{ label: '7d 授权寿命', percent_used: 25.7, reset_at: expSec, window_secs: 604800 }],
        },
      },
    })

    renderDesktopRow(row, runtime, { onUpdateGooglePlan, onResetGooglePlan, onBindGooglePlan })
    const toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-pill-state')).toBe('healthy')
    expect(toggle.textContent).toContain('3P · 5.2d')
    expect(toggle.getAttribute('data-gp-serving-fallback')).toBeNull()

    act(() => toggle.click())
    const panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panel.textContent).toContain('alice@example.com')
    expect(panel.textContent).toContain('在途 2')
    const bar = panel.querySelector('[role="progressbar"]')!
    expect(bar.getAttribute('aria-label')).toBe('7 天授权寿命')

    // 关 3P 通道
    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-toggle-enabled]')!.click())
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', { google_plan_enabled: false })

    // 关 AGY 通道
    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-toggle-agy]')!.click())
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', { agy_disabled: true })

    // 切优先级
    const select = panel.querySelector<HTMLSelectElement>('[data-gp-priority-select]')!
    expect(select.getAttribute('title')).toContain('新会话遵循主号分组优先级分层')
    expect(select.getAttribute('title')).toContain('保留原亲和账号')
    expect(select.getAttribute('title')).toContain('同优先级 / 同号内')
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!.call(select, 'third_party_first')
      select.dispatchEvent(new Event('change', { bubbles: true }))
    })
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', { google_plan_priority: 'third_party_first' })

    // 7 天续签
    const reauthBtn = panel.querySelector<HTMLButtonElement>('[data-gp-action="reauth"]')!
    expect(reauthBtn.textContent).toContain('7 天续签')
    act(() => reauthBtn.click())
    expect(onBindGooglePlan).toHaveBeenCalledWith(row)

    // 重置 3P
    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-action="reset"]')!.click())
    expect(onResetGooglePlan).toHaveBeenCalledWith('agy-3p-1')

    // 解绑 3P（需二次确认）
    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-action="unbind"]')!.click())
    expect(onUpdateGooglePlan).not.toHaveBeenCalledWith('agy-3p-1', { unbind_google_plan: true })
    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-action="unbind-confirm"]')!.click())
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', { unbind_google_plan: true })
  })

  it('AGY 被封禁或手动关闭但 3P 健康时，高亮翠绿「服务中」并展示接管提示', () => {
    const nowSec = Math.floor(Date.now() / 1000)
    const expSec = nowSec + Math.round(4.5 * 86_400)
    const onUpdateGooglePlan = vi.fn()
    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      google_plan_email: 'survivor@example.com',
      agy_disabled: true,
    })
    const runtime = makeAgyRuntime({
      disabled: true,
      reason: 'temporarily_suspended',
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'third_party_first',
        agy_disabled: true,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        in_flight: 1,
        quota: {
          used: 60,
          limit: 168,
          remaining: 108,
          percent_used: 35.7,
          windows: [{ label: '7d 授权寿命', percent_used: 35.7, reset_at: expSec, window_secs: 604800 }],
        },
      },
    })

    renderDesktopRow(row, runtime, { onUpdateGooglePlan })
    const toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-serving-fallback')).toBe('true')
    expect(toggle.textContent).toContain('3P · 4.5d · 服务中')
    expect(toggle.className).toContain('emerald')
    expect(container!.querySelector('[data-agy-channel-off]')!.textContent).toBe('AGY 已关')

    act(() => toggle.click())
    const panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panel.querySelector('[data-gp-fallback-notice]')!.textContent).toContain('继续服务')
    const agySwitch = panel.querySelector<HTMLButtonElement>('[data-gp-toggle-agy]')!
    expect(agySwitch.getAttribute('aria-checked')).toBe('false')
    act(() => agySwitch.click())
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', { agy_disabled: false })
  })

  it('3P 冷却、已过期、已关三种状态分别渲染对应颜色与文案', () => {
    const row = makeAgyRow({ google_plan_bound: true, google_plan_enabled: true })
    // 冷却
    renderDesktopRow(
      row,
      makeAgyRuntime({
        google_plan: {
          bound: true,
          enabled: true,
          priority: 'inherit',
          agy_disabled: false,
          disabled: true,
          reason: 'rate_limited',
          cooldown_remaining_secs: 600,
          in_flight: 0,
          quota: null,
        },
      }),
    )
    let toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-pill-state')).toBe('cooling')
    expect(toggle.textContent).toContain('3P 冷却 · 10m')
    expect(toggle.className).toContain('amber')

    // 过期
    act(() => root!.unmount())
    root = null
    container?.remove()
    renderDesktopRow(
      row,
      makeAgyRuntime({
        google_plan: {
          bound: true,
          enabled: true,
          priority: 'inherit',
          agy_disabled: false,
          disabled: true,
          reason: 'invalid_refresh_token',
          cooldown_remaining_secs: 0,
          in_flight: 0,
          quota: null,
        },
      }),
    )
    toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-pill-state')).toBe('expired')
    expect(toggle.textContent).toContain('3P 已过期')
    expect(toggle.className).toContain('rose')

    // 已关
    act(() => root!.unmount())
    root = null
    container?.remove()
    renderDesktopRow(
      makeAgyRow({ google_plan_bound: true, google_plan_enabled: false }),
      makeAgyRuntime({
        google_plan: {
          bound: true,
          enabled: false,
          priority: 'inherit',
          agy_disabled: false,
          disabled: false,
          reason: '',
          cooldown_remaining_secs: 0,
          in_flight: 0,
          quota: null,
        },
      }),
    )
    toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-pill-state')).toBe('disabled')
    expect(toggle.textContent).toContain('3P 已关')
  })
})

describe('AGY 折叠 3P 通道面板（移动端）', () => {
  it('移动端默认折叠，点击 3P 胶囊独立展开子面板且不误展开主详情', () => {
    const nowSec = Math.floor(Date.now() / 1000)
    const expSec = nowSec + Math.round(3.1 * 86_400)
    const onUpdateGooglePlan = vi.fn()
    const onBindGooglePlan = vi.fn()
    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      google_plan_priority: 'agy_first',
      google_plan_email: 'mobile@example.com',
      agy_disabled: false,
    })
    const runtime = makeAgyRuntime({
      disabled: true,
      reason: 'quota_exhausted',
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'agy_first',
        agy_disabled: false,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        in_flight: 0,
        quota: {
          used: 93,
          limit: 168,
          remaining: 75,
          percent_used: 55.3,
          windows: [{ label: '7d 授权寿命', percent_used: 55.3, reset_at: expSec, window_secs: 604800 }],
        },
      },
    })

    mount(
      <AccountMobileRow
        row={row}
        runtime={runtime}
        groupColors={new Map()}
        providerFilter="agy"
        actions={[]}
        onUpdateGooglePlan={onUpdateGooglePlan}
        onBindGooglePlan={onBindGooglePlan}
      />,
    )

    const mainBtn = container!.querySelector<HTMLButtonElement>('article > button')!
    const gpToggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(gpToggle.getAttribute('aria-expanded')).toBe('false')
    expect(gpToggle.getAttribute('data-gp-serving-fallback')).toBe('true')
    expect(gpToggle.textContent).toContain('3P · 3.1d · 服务中')
    expect(container!.querySelector('[data-gp-panel]')).toBeNull()

    act(() => gpToggle.click())
    expect(gpToggle.getAttribute('aria-expanded')).toBe('true')
    expect(mainBtn.getAttribute('aria-expanded')).toBe('false')

    const panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panel.textContent).toContain('mobile@example.com')

    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-toggle-agy]')!.click())
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', { agy_disabled: true })

    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-action="reauth"]')!.click())
    expect(onBindGooglePlan).toHaveBeenCalledWith(row)
  })
})

describe('GooglePlanSubPanel 边界状态与容错', () => {
  it('invalid_config 原因在 zh/en 下分别渲染翻译文案而非裸键名', () => {
    const row = makeAgyRow({ google_plan_bound: true, google_plan_enabled: true })
    const runtime = makeAgyRuntime({
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'inherit',
        agy_disabled: false,
        disabled: true,
        reason: 'invalid_config',
        cooldown_remaining_secs: 0,
        in_flight: 0,
        quota: null,
      },
    })

    renderDesktopRow(row, runtime)
    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    const panelZh = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panelZh.textContent).toContain('第三方配置无效')
    expect(panelZh.textContent).not.toContain('invalid_config')

    act(() => root!.unmount())
    root = null
    container?.remove()
    localStorage.setItem('caioLang', 'en')

    renderDesktopRow(row, runtime)
    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    const panelEn = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panelEn.textContent).toContain('Invalid 3P config')
    expect(panelEn.textContent).not.toContain('invalid_config')
  })

  it('row.disabled 为 true 时返回 disabled 灰态而非绿色 healthy', () => {
    const row = makeAgyRow({
      disabled: true,
      google_plan_bound: true,
      google_plan_enabled: true,
    })
    const runtime = makeAgyRuntime({
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'inherit',
        agy_disabled: false,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        in_flight: 0,
        quota: null,
      },
    })

    const view = deriveGooglePlanLaneView(row, runtime)
    expect(view.pillState).toBe('disabled')
    expect(view.bothLanesInactive).toBe(false)

    renderDesktopRow(row, runtime)
    const toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-pill-state')).toBe('disabled')
    expect(toggle.className).not.toContain('emerald')
  })

  it('runtime 离线或缺失 google_plan 时返回 unknown 灰态而非假绿 healthy', () => {
    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      google_plan_email: 'offline@example.com',
    })

    expect(deriveGooglePlanLaneView(row, undefined).pillState).toBe('unknown')
    expect(deriveGooglePlanLaneView(row, makeAgyRuntime({}, false)).pillState).toBe('unknown')
    expect(deriveGooglePlanLaneView(row, makeAgyRuntime({ google_plan: null }, true)).pillState).toBe('unknown')

    renderDesktopRow(row, makeAgyRuntime({}, false))
    const toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-pill-state')).toBe('unknown')
    expect(toggle.textContent).toContain('3P 未知')
    expect(toggle.className).not.toContain('emerald')

    act(() => toggle.click())
    const panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panel.textContent).toContain('运行态未知')
  })

  it('agy_has_credentials === false 时禁用 AGY 通道开关并展示清晰提示', () => {
    const onUpdateGooglePlan = vi.fn()
    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      agy_disabled: true,
      agy_has_credentials: false,
    })
    const runtime = makeAgyRuntime({
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'inherit',
        agy_disabled: true,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        in_flight: 0,
        quota: null,
      },
    })

    renderDesktopRow(row, runtime, { onUpdateGooglePlan })
    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    const panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    const agySwitch = panel.querySelector<HTMLButtonElement>('[data-gp-toggle-agy]')!
    expect(agySwitch.disabled).toBe(true)
    expect(agySwitch.getAttribute('aria-checked')).toBe('false')
    expect(agySwitch.getAttribute('title')).toBe('未绑定 AGY 凭证')
    expect(panel.textContent).toContain('未绑定 AGY 凭证')
    act(() => agySwitch.click())
    expect(onUpdateGooglePlan).not.toHaveBeenCalled()
  })

  it('DB 权威配置字段优先于过期的 runtimeLane 回显，同时保留实时运行态与过期信息', () => {
    const nowSec = Math.floor(Date.now() / 1000)
    const expSec = nowSec + 3 * 86_400
    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: false,
      google_plan_priority: 'agy_first',
      agy_disabled: true,
    })
    const staleRuntime = makeAgyRuntime({
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'third_party_first',
        agy_disabled: false,
        disabled: false,
        reason: 'rate_limited',
        cooldown_remaining_secs: 120,
        in_flight: 3,
        quota: {
          used: 96,
          limit: 168,
          remaining: 72,
          percent_used: 57,
          windows: [{ label: '7d 授权寿命', percent_used: 57, reset_at: expSec, window_secs: 604800 }],
        },
      },
    })

    const view = deriveGooglePlanLaneView(row, staleRuntime, nowSec)
    expect(view.bound).toBe(true)
    expect(view.enabled).toBe(false)
    expect(view.priority).toBe('agy_first')
    expect(view.agyDisabled).toBe(true)
    expect(view.pillState).toBe('disabled')
    // 实时字段仍从 runtimeLane 保留
    expect(view.inFlight).toBe(3)
    expect(view.reason).toBe('rate_limited')
    expect(view.cooldownRemainingSecs).toBe(120)
    expect(view.expiresAtSec).toBe(expSec)
  })

  it('账号启用但 AGY 与 3P 双通道均关闭/未激活时，胶囊与子面板均展示告警提示，且邮箱使用标准冒号与 break-all', () => {
    const row = makeAgyRow({
      disabled: false,
      google_plan_bound: true,
      google_plan_enabled: false,
      google_plan_email: 'very.long.email.address@example.com',
      agy_disabled: true,
    })
    const runtime = makeAgyRuntime({
      google_plan: {
        bound: true,
        enabled: false,
        priority: 'inherit',
        agy_disabled: true,
        disabled: true,
        reason: 'config',
        cooldown_remaining_secs: 0,
        in_flight: 0,
        quota: null,
      },
    })

    renderDesktopRow(row, runtime)
    const toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
    expect(toggle.getAttribute('data-gp-both-lanes-off')).toBe('true')
    expect(toggle.textContent).toContain('双通道停用')
    expect(toggle.className).toContain('amber')

    act(() => toggle.click())
    const panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    const notice = panel.querySelector('[data-gp-both-lanes-off]')!
    expect(notice).not.toBeNull()
    expect(notice.textContent).toContain('不会接收流量')
    expect(panel.textContent).not.toContain('绑定邮箱：')
    expect(panel.textContent).toContain('绑定邮箱: very.long.email.address@example.com')
    const emailEl = [...panel.querySelectorAll('span')].find((el) =>
      el.textContent === 'very.long.email.address@example.com',
    )!
    expect(emailEl.className).toContain('break-all')
    // 人工关闭 3P 且 reason === 'config' 时，不以红色 text-destructive 展示“配置已关”
    expect(panel.querySelector('[data-gp-runtime-reason]')).toBeNull()
    expect(panel.querySelector('.text-destructive')).toBeNull()
  })

  it('reason === "config" 在 3P 已关、账号停用或配置滞后时均不使用红色 text-destructive', () => {
    // 1) 账号本身停用且 runtime 报 reason='config' -> 隐藏冗余提示，无红色
    renderDesktopRow(
      makeAgyRow({ disabled: true, google_plan_bound: true, google_plan_enabled: true }),
      makeAgyRuntime({
        google_plan: {
          bound: true,
          enabled: true,
          priority: 'inherit',
          agy_disabled: false,
          disabled: true,
          reason: 'config',
          cooldown_remaining_secs: 0,
          in_flight: 0,
          quota: null,
        },
      }),
    )
    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    let panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panel.querySelector('[data-gp-runtime-reason]')).toBeNull()
    expect(panel.querySelector('.text-destructive')).toBeNull()

    // 2) DB 已启用但 runtime 仍报 reason='config' -> 灰字 text-muted-foreground 而非红字
    act(() => root!.unmount())
    root = null
    container?.remove()
    renderDesktopRow(
      makeAgyRow({ disabled: false, google_plan_bound: true, google_plan_enabled: true }),
      makeAgyRuntime({
        google_plan: {
          bound: true,
          enabled: true,
          priority: 'inherit',
          agy_disabled: false,
          disabled: true,
          reason: 'config',
          cooldown_remaining_secs: 0,
          in_flight: 0,
          quota: null,
        },
      }),
    )
    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    const reasonEl = panel.querySelector('[data-gp-runtime-reason]')!
    expect(reasonEl).not.toBeNull()
    expect(reasonEl.textContent).toBe('配置已关')
    expect(reasonEl.className).toContain('text-muted-foreground')
    expect(reasonEl.className).not.toContain('text-destructive')
  })

  it('blocked_reason 为 global_disabled / pool_breaker / protocol_guard 或 effective_routable === false 时禁止假绿服务中并在中英文下展示准确拦截文案', () => {
    const nowSec = Math.floor(Date.now() / 1000)
    const expSec = nowSec + 4 * 86_400
    const baseRow = makeAgyRow({
      disabled: false,
      google_plan_bound: true,
      google_plan_enabled: true,
      google_plan_email: 'blocked@example.com',
      agy_disabled: true,
    })

    const cases = [
      {
        blocked_reason: 'global_disabled',
        effective_routable: false,
        pillState: 'global_disabled',
        zhLabel: '全局 3P 已关',
        enLabel: 'Global 3P Off',
        noticeCode: 'global_disabled',
      },
      {
        blocked_reason: 'pool_breaker',
        effective_routable: false,
        pillState: 'pool_breaker',
        zhLabel: '3P 熔断中',
        enLabel: '3P Breaker Tripped',
        noticeCode: 'pool_breaker',
      },
      {
        blocked_reason: 'protocol_guard',
        effective_routable: false,
        pillState: 'protocol_guard',
        zhLabel: '3P 守卫已拦截',
        enLabel: '3P Guard Blocked',
        noticeCode: 'protocol_guard',
      },
      {
        blocked_reason: null,
        effective_routable: false,
        pillState: 'blocked',
        zhLabel: '3P 不可路由',
        enLabel: '3P Not Routable',
        noticeCode: 'not_routable',
      },
    ] as const

    for (const item of cases) {
      const runtime = makeAgyRuntime({
        disabled: true,
        reason: 'temporarily_suspended',
        google_plan: {
          bound: true,
          enabled: true,
          priority: 'third_party_first',
          agy_disabled: true,
          disabled: false,
          reason: '',
          cooldown_remaining_secs: 0,
          in_flight: 0,
          effective_routable: item.effective_routable,
          blocked_reason: item.blocked_reason,
          quota: {
            used: 48,
            limit: 168,
            remaining: 120,
            percent_used: 28.5,
            windows: [{ label: '7d 授权寿命', percent_used: 28.5, reset_at: expSec, window_secs: 604800 }],
          },
        },
      })

      // 纯函数推导校验
      const view = deriveGooglePlanLaneView(baseRow, runtime, nowSec)
      expect(view.pillState).toBe(item.pillState)
      expect(view.agyUnavailableWhileGpHealthy).toBe(false)
      expect(view.bothLanesInactive).toBe(true)

      // 中文渲染校验
      localStorage.setItem('caioLang', 'zh')
      renderDesktopRow(baseRow, runtime)
      let toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
      expect(toggle.getAttribute('data-gp-pill-state')).toBe(item.pillState)
      expect(toggle.getAttribute('data-gp-serving-fallback')).toBeNull()
      expect(toggle.className).not.toContain('emerald')
      expect(toggle.textContent).toContain(item.zhLabel)
      expect(toggle.textContent).not.toContain('服务中')

      act(() => toggle.click())
      let panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
      expect(panel.querySelector('[data-gp-fallback-notice]')).toBeNull()
      expect(panel.textContent).not.toContain('当前由 3P 通道继续服务')
      expect(panel.textContent).toContain(item.zhLabel)
      expect(panel.querySelector(`[data-gp-blocked-notice="${item.noticeCode}"]`)).not.toBeNull()
      // 单账号 DB 开关仍忠实回显为开启状态
      expect(
        panel.querySelector<HTMLButtonElement>('[data-gp-toggle-enabled]')!.getAttribute('aria-checked'),
      ).toBe('true')

      act(() => root!.unmount())
      root = null
      container?.remove()

      // 英文渲染校验
      localStorage.setItem('caioLang', 'en')
      renderDesktopRow(baseRow, runtime)
      toggle = container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!
      expect(toggle.getAttribute('data-gp-pill-state')).toBe(item.pillState)
      expect(toggle.className).not.toContain('emerald')
      expect(toggle.textContent).toContain(item.enLabel)
      expect(toggle.textContent).not.toContain('Serving')

      act(() => toggle.click())
      panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
      expect(panel.querySelector('[data-gp-fallback-notice]')).toBeNull()
      expect(panel.textContent).not.toContain('3P lane is still serving')
      expect(panel.textContent).toContain(item.enLabel)
      expect(panel.querySelector(`[data-gp-blocked-notice="${item.noticeCode}"]`)).not.toBeNull()

      act(() => root!.unmount())
      root = null
      container?.remove()
    }
  })

  it('3P 子面板展示并支持内联编辑与清除 google_plan_proxy，且纯 3P 行隐藏对话测试按钮，熔断/守卫状态不误报连续失败', () => {
    const onUpdateGooglePlan = vi.fn()
    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      agy_disabled: true,
      agy_has_credentials: false,
      extra: {
        google_plan_proxy: 'http://u:***@gp-exit:8080',
      },
    })
    const runtime = makeAgyRuntime({
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'inherit',
        agy_disabled: true,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        in_flight: 0,
        blocked_reason: 'pool_breaker',
        effective_routable: false,
        quota: null,
      },
    })

    renderDesktopRow(row, runtime, { onUpdateGooglePlan })
    // 纯 3P 账号隐藏 AGY 对话测试按钮
    expect(container!.querySelector('button[title*="对话测试"]')).toBeNull()
    // 状态列显示 3P 熔断中，而非“连续失败”
    expect(container!.textContent).toContain('3P 熔断中')
    expect(container!.textContent).not.toContain('连续失败')

    // 展开 3P 子面板：显示 3P 代理并可编辑/清除
    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    const panel = container!.querySelector('[data-gp-panel="agy-3p-1"]')!
    expect(panel.querySelector('[data-gp-proxy-value]')!.textContent).toBe('http://u:***@gp-exit:8080')

    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-proxy-edit]')!.click())
    const input = panel.querySelector<HTMLInputElement>('[data-gp-proxy-input]')!
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
    act(() => {
      setter.call(input, 'socks5://new-gp:1080')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-proxy-save]')!.click())
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', {
      google_plan_proxy_url: 'socks5://new-gp:1080',
    })

    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-proxy-edit]')!.click())
    act(() => panel.querySelector<HTMLButtonElement>('[data-gp-proxy-clear]')!.click())
    expect(onUpdateGooglePlan).toHaveBeenCalledWith('agy-3p-1', {
      google_plan_proxy_url: '',
    })
  })

  it('L1: 保存 3P 代理失败时保留用户输入草稿并展示内联错误，修正后保存成功再关闭编辑框', async () => {
    const err400 = new AxiosError('Bad Request', 'ERR_BAD_REQUEST', undefined, undefined, {
      status: 400,
      statusText: 'Bad Request',
      headers: {},
      config: {} as InternalAxiosRequestConfig,
      data: { error: { message: '代理 URL 协议不合法' } },
    })
    const onUpdateGooglePlan = vi
      .fn()
      .mockRejectedValueOnce(err400)
      .mockResolvedValueOnce({})

    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      agy_disabled: true,
      agy_has_credentials: false,
      extra: {
        google_plan_proxy: 'http://u:***@old-exit:8080',
      },
    })
    renderDesktopRow(row, makeAgyRuntime(), { onUpdateGooglePlan })

    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    const panel = () => container!.querySelector('[data-gp-panel="agy-3p-1"]')!

    act(() => panel().querySelector<HTMLButtonElement>('[data-gp-proxy-edit]')!.click())
    const input = () => panel().querySelector<HTMLInputElement>('[data-gp-proxy-input]')
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
    act(() => {
      setter.call(input()!, 'ftp://bad-proxy:9999')
      input()!.dispatchEvent(new Event('input', { bubbles: true }))
    })

    await act(async () => {
      panel().querySelector<HTMLButtonElement>('[data-gp-proxy-save]')!.click()
      await Promise.resolve()
    })

    // 失败后编辑框仍保持打开，用户输入的草稿没有丢失，且展示后端错误
    expect(input()).not.toBeNull()
    expect(input()!.value).toBe('ftp://bad-proxy:9999')
    expect(panel().querySelector('[data-gp-proxy-error]')?.textContent).toContain('代理 URL 协议不合法')

    // 修正输入后再次保存成功 -> 关闭编辑框并清除错误
    act(() => {
      setter.call(input()!, 'socks5://good-proxy:1080')
      input()!.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(panel().querySelector('[data-gp-proxy-error]')).toBeNull()

    await act(async () => {
      panel().querySelector<HTMLButtonElement>('[data-gp-proxy-save]')!.click()
      await Promise.resolve()
    })
    expect(input()).toBeNull()
    expect(onUpdateGooglePlan).toHaveBeenNthCalledWith(2, 'agy-3p-1', {
      google_plan_proxy_url: 'socks5://good-proxy:1080',
    })
  })

  it('桌面端与移动端均按现有配额风格展示 3P 30 天等效 API 额度（分开展示 Hydrogen/Neon、Carbon 与汇总）', () => {
    const monthlyCost: WindowCost = {
      requests: 12,
      input_tokens: 1_200_000,
      output_tokens: 80_000,
      cache_read_tokens: 900_000,
      real_cache_read_tokens: 900_000,
      cost_real_usd: 18.45,
      cost_billed_usd: 18.45,
      unpriced_requests: 0,
      models: [
        {
          model: 'gemini-4-hydrogen-medium',
          requests: 4,
          input_tokens: 400_000,
          output_tokens: 20_000,
          cache_read_tokens: 300_000,
          real_cache_read_tokens: 300_000,
          cost_real_usd: 3.1,
          cost_billed_usd: 3.1,
          unpriced_requests: 0,
        },
        {
          model: 'gemini-4-neon-high',
          requests: 5,
          input_tokens: 500_000,
          output_tokens: 30_000,
          cache_read_tokens: 400_000,
          real_cache_read_tokens: 400_000,
          cost_real_usd: 7.1,
          cost_billed_usd: 7.1,
          unpriced_requests: 0,
        },
        {
          model: 'gemini-4-carbon-high',
          requests: 3,
          input_tokens: 300_000,
          output_tokens: 30_000,
          cache_read_tokens: 200_000,
          real_cache_read_tokens: 200_000,
          cost_real_usd: 8.25,
          cost_billed_usd: 8.25,
          unpriced_requests: 0,
        },
      ],
    }
    const windowCosts = new Map<string, WindowCost>([
      [googlePlanMonthlyCostKey('agy-3p-1'), monthlyCost],
    ])
    const row = makeAgyRow({
      google_plan_bound: true,
      google_plan_enabled: true,
      agy_disabled: true,
      agy_has_credentials: false,
      google_plan_email: 'ultra3p@example.com',
    })
    const runtime = makeAgyRuntime({
      quota: null,
      google_plan: {
        bound: true,
        enabled: true,
        priority: 'inherit',
        agy_disabled: true,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        in_flight: 0,
        quota: null,
      },
    })

    // 桌面端：配额列直接展示 3P 30d 汇总、Hydrogen/Neon 与 Carbon 拆分，展开子面板同步展示
    renderDesktopRow(row, runtime, { windowCosts })
    const desktopCell = container!.querySelector('[data-gp-monthly-cost="agy-3p-1"]')!
    expect(desktopCell).not.toBeNull()
    expect(desktopCell.textContent).toContain('3P 30d 汇总')
    expect(desktopCell.textContent).toContain('$18.45')
    expect(desktopCell.textContent).toContain('Hydrogen/Neon $10.20 · Carbon $8.25')
    expect(desktopCell.textContent).toContain('等效 API · 12 次请求')
    expect(desktopCell.getAttribute('title')).toContain('Hydrogen/Neon $10.20（Hydrogen $3.10 · Neon $7.10）· Carbon $8.25')

    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    const subpanelCost = container!.querySelector('[data-gp-subpanel-monthly-cost]')!
    expect(subpanelCost).not.toBeNull()
    expect(subpanelCost.textContent).toContain('30 天等效 API')
    expect(subpanelCost.textContent).toContain('$18.45')
    expect(subpanelCost.textContent).toContain('Hydrogen/Neon $10.20 · Carbon $8.25')
    expect(subpanelCost.textContent).toContain('12 次请求')

    // 移动端：无 AGY 窗口时展示 3P 30d 汇总与 Hydrogen/Neon / Carbon 拆分，展开子面板同步展示
    act(() => root!.unmount())
    root = null
    container?.remove()
    mount(
      <AccountMobileRow
        row={row}
        runtime={runtime}
        runtimeState="ready"
        groupColors={new Map()}
        providerFilter="agy"
        actions={[]}
        windowCosts={windowCosts}
      />,
    )
    const mobileBar = container!.querySelector('[data-mobile-gp-monthly-cost="agy-3p-1"]')!
    expect(mobileBar).not.toBeNull()
    expect(mobileBar.textContent).toContain('3P 30d 汇总')
    expect(mobileBar.textContent).toContain('$18.45')
    expect(mobileBar.textContent).toContain('Hydrogen/Neon $10.20 · Carbon $8.25')
    expect(mobileBar.textContent).toContain('等效 API · 12 次请求')

    act(() => container!.querySelector<HTMLButtonElement>('[data-gp-toggle="agy-3p-1"]')!.click())
    const mobileSub = container!.querySelector('[data-gp-subpanel-monthly-cost]')!
    expect(mobileSub.textContent).toContain('$18.45')
    expect(mobileSub.textContent).toContain('Hydrogen/Neon $10.20 · Carbon $8.25')
  })
})
