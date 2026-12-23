// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import { formatQuotaTime } from '../quota'
import type { KiloGptLinkView } from '../kilo-link'
import type { AccountRow, AccountRuntimeEntry } from '../types'
import { AccountTableRow } from './AccountTableRow'

let root: Root | null = null
let container: HTMLDivElement | null = null

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

function renderRow(
  row: AccountRow,
  runtime: AccountRuntimeEntry,
  handlers: {
    onTestChat?: () => void
    onResetCredit?: () => void
    onFetchQuota?: (id: string) => void
    kiloGptLink?: KiloGptLinkView
  } = {},
) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => root!.render(
    <I18nProvider>
      <table><tbody>
        <AccountTableRow
          row={row}
          runtime={runtime}
          runtimeState="ready"
          groupColors={new Map()}
          quotaKind="windows"
          showOnDemand={false}
          loggedCredits={undefined}
          busy={false}
          onToggleDisabled={vi.fn()}
          onEdit={vi.fn()}
          onDelete={vi.fn()}
          onReset={vi.fn()}
          onRefresh={vi.fn()}
          onFetchQuota={handlers.onFetchQuota}
          onViewModels={vi.fn()}
          onEditOnDemand={vi.fn()}
          onTestChat={handlers.onTestChat ?? vi.fn()}
          onResetCredit={handlers.onResetCredit ?? vi.fn()}
          kiloGptLink={handlers.kiloGptLink}
        />
      </tbody></table>
    </I18nProvider>,
  ))
}

describe('账号桌面行档位', () => {
  it('Codex plan_tier 为 null 时从 quota.label 显示短档名', () => {
    const row: AccountRow = {
      account_id: 'codex-1', group_name: 'CODEX', provider: 'codex', max_concurrency: 2,
      priority: 100, disabled: false, extra: { plan_type: 'chatgpt_team' }, created_at: 1,
      groups: [],
    }
    const runtime: AccountRuntimeEntry = {
      online: true,
      status: {
        account_id: row.account_id, priority: 100, disabled: false, reason: '',
        cooldown_remaining_secs: 0, failure_count: 0, available_permits: 2, max_concurrency: 2,
        quota: {
          used: 0, limit: 0, remaining: 0, percent_used: 0,
          plan_tier: null, label: 'SELF_SERVE_BUSINESS_PROLITE',
          windows: [{ label: '5h', percent_used: 12 }, { label: '7d', percent_used: 34 }],
        },
      },
    }
    renderRow(row, runtime)
    expect(container!.textContent).toContain('PRO LITE')
    expect(container!.textContent).not.toContain('SELF_SERVE_BUSINESS_PROLITE')
  })

  it.each([false, true])('Codex online=%s 且没有窗口时仍显示 extra 兜底档位', (online) => {
    const row: AccountRow = {
      account_id: `codex-empty-${online}`, group_name: 'CODEX', provider: 'codex', max_concurrency: 2,
      priority: 100, disabled: false, extra: { plan_type: 'chatgpt_team' }, created_at: 1,
      groups: [],
    }
    const runtime: AccountRuntimeEntry = {
      online,
      status: {
        account_id: row.account_id, priority: 100, disabled: false, reason: '',
        cooldown_remaining_secs: 0, failure_count: 0, available_permits: 2, max_concurrency: 2,
        quota: {
          used: 0, limit: 0, remaining: 0, percent_used: 0,
          plan_tier: null, label: null, windows: [],
        },
      },
    }
    renderRow(row, runtime)
    expect(container!.textContent).toContain('BUSINESS')
  })
})

describe('重置卡与对话测试入口', () => {
  const row: AccountRow = {
    account_id: 'codex-rc', group_name: 'CODEX', provider: 'codex', max_concurrency: 5,
    priority: 100, disabled: false, extra: { plan_type: 'self_serve_business_prolite' }, created_at: 1,
    groups: [],
  }
  const runtimeWith = (resetCredits: number | null): AccountRuntimeEntry => ({
    online: true,
    status: {
      account_id: row.account_id, priority: 100, disabled: true, reason: 'quota_window',
      cooldown_remaining_secs: 0, failure_count: 0, available_permits: 5, max_concurrency: 5,
      quota: {
        used: 0, limit: 0, remaining: 0, percent_used: 100, plan_tier: 'Self Serve Business ProLite',
        label: 'SELF_SERVE_BUSINESS_PROLITE', reset_credits: resetCredits,
        windows: [{ label: '7d', percent_used: 100, window_secs: 604800, model_prefixes: ['gpt-'] }],
      },
    },
  })

  it('有卡时显示张数并给出使用入口,点击回调 onResetCredit', () => {
    const onResetCredit = vi.fn()
    renderRow(row, runtimeWith(2), { onResetCredit })
    expect(container!.textContent).toContain('重置卡 2')
    const btn = container!.querySelector('button[title^="使用重置卡"]') as HTMLButtonElement
    expect(btn).not.toBeNull()
    act(() => btn.click())
    expect(onResetCredit).toHaveBeenCalledTimes(1)
  })

  it('0 张只显示张数不给入口;上游没给(null)两者都不显示', () => {
    renderRow(row, runtimeWith(0))
    expect(container!.textContent).toContain('重置卡 0')
    expect(container!.querySelector('button[title^="使用重置卡"]')).toBeNull()
    act(() => root!.unmount())
    root = null
    container?.remove()
    renderRow(row, runtimeWith(null))
    expect(container!.textContent).not.toContain('重置卡')
  })

  it('对话测试入口对所有行可用', () => {
    const onTestChat = vi.fn()
    renderRow(row, runtimeWith(null), { onTestChat })
    const btn = container!.querySelector('button[title^="对话测试"]') as HTMLButtonElement
    expect(btn).not.toBeNull()
    act(() => btn.click())
    expect(onTestChat).toHaveBeenCalledTimes(1)
  })

  it('google-plan 桌面行展示 ULTRA 3P 档位、7d 授权寿命进度条与到期文案', () => {
    const exp = 1_794_441_600
    const gpRow: AccountRow = {
      account_id: 'gp-desktop-1', group_name: 'GOOGLE_PLAN', provider: 'google-plan',
      max_concurrency: 2, priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
    }
    const gpRuntime: AccountRuntimeEntry = {
      online: true,
      status: {
        account_id: gpRow.account_id, priority: 100, disabled: false, reason: '',
        cooldown_remaining_secs: 0, failure_count: 0, available_permits: 2, max_concurrency: 2,
        quota: {
          used: 72, limit: 168, remaining: 96, percent_used: 42.857,
          plan_tier: 'Ultra 3P',
          windows: [{ label: '7d 授权寿命', percent_used: 42.857, reset_at: exp, window_secs: 604800 }],
        },
      },
    }
    renderRow(gpRow, gpRuntime)
    expect(container!.textContent).toContain('ULTRA 3P')
    expect(container!.textContent).toContain('7d 授权寿命')
    expect(container!.textContent).toContain('43%')
    expect(container!.textContent).toContain(`到期：${formatQuotaTime(exp, 'zh')}`)
    expect(container!.textContent).not.toContain('重置：')
    const bar = container!.querySelector('[role="progressbar"]')
    expect(bar).not.toBeNull()
    expect(bar!.getAttribute('aria-label')).toBe('7d 授权寿命')
    expect(container!.innerHTML).toContain('到期于')
    expect(container!.innerHTML).not.toContain('重置于')
  })

  it('L1: 纯 3P AGY 与 agy_disabled 账号隐藏必报 400 的 AGY 刷新与对话测试按钮；正常 AGY 与独立 google-plan 保留', () => {
    const baseRuntime = (id: string): AccountRuntimeEntry => ({
      online: true,
      status: {
        account_id: id, priority: 100, disabled: false, reason: '',
        cooldown_remaining_secs: 0, failure_count: 0, available_permits: 2, max_concurrency: 2,
      },
    })

    // 1) 纯 3P AGY（agy_has_credentials === false）：同时隐藏对话测试与刷新 token
    const pure3p: AccountRow = {
      account_id: 'agy-pure-3p', group_name: 'AGY', provider: 'agy', max_concurrency: 2,
      priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
      agy_has_credentials: false, agy_disabled: true, google_plan_bound: true, google_plan_enabled: true,
    }
    renderRow(pure3p, baseRuntime(pure3p.account_id))
    expect(container!.querySelector('button[title^="对话测试"]')).toBeNull()
    expect(container!.querySelector('button[title^="强制刷新"]')).toBeNull()

    // 2) 有 AGY 凭据但手动关闭 AGY 通道（agy_disabled === true）：同样隐藏对话测试与刷新 token
    act(() => root!.unmount())
    root = null
    container?.remove()
    const agyDisabledRow: AccountRow = {
      account_id: 'agy-off-1', group_name: 'AGY', provider: 'agy', max_concurrency: 2,
      priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
      agy_has_credentials: true, agy_disabled: true, google_plan_bound: true, google_plan_enabled: true,
    }
    renderRow(agyDisabledRow, baseRuntime(agyDisabledRow.account_id))
    expect(container!.querySelector('button[title^="对话测试"]')).toBeNull()
    expect(container!.querySelector('button[title^="强制刷新"]')).toBeNull()

    // 3) 正常 AGY 账号：两者均可见
    act(() => root!.unmount())
    root = null
    container?.remove()
    const normalAgy: AccountRow = {
      account_id: 'agy-normal', group_name: 'AGY', provider: 'agy', max_concurrency: 2,
      priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
      agy_has_credentials: true, agy_disabled: false,
    }
    renderRow(normalAgy, baseRuntime(normalAgy.account_id))
    expect(container!.querySelector('button[title^="对话测试"]')).not.toBeNull()
    expect(container!.querySelector('button[title^="强制刷新"]')).not.toBeNull()

    // 4) 独立 google-plan 账号（走 google-plan worker，非 AGY）：两者均可见
    act(() => root!.unmount())
    root = null
    container?.remove()
    const standaloneGp: AccountRow = {
      account_id: 'gp-standalone', group_name: 'GOOGLE_PLAN', provider: 'google-plan', max_concurrency: 2,
      priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
    }
    renderRow(standaloneGp, baseRuntime(standaloneGp.account_id))
    expect(container!.querySelector('button[title^="对话测试"]')).not.toBeNull()
    expect(container!.querySelector('button[title^="强制刷新"]')).not.toBeNull()
  })

  it('AGY 已关且 3P 月度额度耗尽时，主状态列标明「3P 额度耗尽」且不展示窗口恢复倒计时', () => {
    const row: AccountRow = {
      account_id: 'agy-gp-monthly-empty', group_name: 'AGY', provider: 'agy', max_concurrency: 5,
      priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
      agy_has_credentials: true, agy_disabled: true, google_plan_bound: true, google_plan_enabled: true,
    }
    const runtime: AccountRuntimeEntry = {
      online: true,
      status: {
        account_id: row.account_id, priority: 100, disabled: false, reason: '',
        cooldown_remaining_secs: 0, failure_count: 0, available_permits: 5, max_concurrency: 5,
        google_plan: {
          bound: true, enabled: true, priority: 'inherit', agy_disabled: true,
          disabled: true, reason: 'quota_exhausted', cooldown_remaining_secs: 0,
          in_flight: 0, effective_routable: false, blocked_reason: null, quota: null,
        },
      },
    }
    renderRow(row, runtime)
    expect(container!.textContent).toContain('3P 额度耗尽')
    expect(container!.textContent).toContain('3P 已耗尽 · 双通道停用')
    expect(container!.textContent).not.toContain('窗口额度用完')
  })

  it('单行查额度按钮：启用 Codex 可查自身，禁用 Codex 隐藏，Kilo 关联启用 Codex 时代理查关联号额度', () => {
    const baseRt = (id: string): AccountRuntimeEntry => ({
      online: true,
      status: {
        account_id: id, priority: 100, disabled: false, reason: '',
        cooldown_remaining_secs: 0, failure_count: 0, available_permits: 2, max_concurrency: 2,
      },
    })
    const onFetchQuota = vi.fn()

    // 1) 启用中的 Codex 号：显示查额度并传自身 ID
    const codexRow: AccountRow = {
      account_id: 'codex-obs-1', group_name: 'CODEX', provider: 'codex', max_concurrency: 2,
      priority: 100, disabled: false, extra: {}, created_at: 1, groups: [{ name: 'codex-quota', priority: 100 }],
    }
    renderRow(codexRow, baseRt(codexRow.account_id), { onFetchQuota })
    const btn = container!.querySelector<HTMLButtonElement>('button[data-account-action="fetch-quota"]')
    expect(btn).not.toBeNull()
    expect(btn!.dataset.quotaTarget).toBe('codex-obs-1')
    act(() => { btn!.click() })
    expect(onFetchQuota).toHaveBeenCalledWith('codex-obs-1')

    // 2) 停用中的 Codex 号：隐藏按钮（避免触发后端 reject_disabled_codex_manual_op）
    act(() => root!.unmount())
    root = null
    container?.remove()
    onFetchQuota.mockReset()
    renderRow({ ...codexRow, disabled: true }, baseRt(codexRow.account_id), { onFetchQuota })
    expect(container!.querySelector('button[data-account-action="fetch-quota"]')).toBeNull()

    // 3) Kilo 关联启用中 Codex 号：按钮代理查关联 Codex 额度
    act(() => root!.unmount())
    root = null
    container?.remove()
    const kiloRow: AccountRow = {
      account_id: 'kilo-1', group_name: 'KILO', provider: 'kilo', max_concurrency: 2,
      priority: 100, disabled: false, extra: {}, created_at: 1, groups: [{ name: 'KILO', priority: 100 }],
      kilo_linked_codex_account_id: codexRow.account_id,
    }
    const linkedView: KiloGptLinkView = {
      mode: 'codex',
      codexAccountId: codexRow.account_id,
      codexRow,
      codexRuntime: baseRt(codexRow.account_id),
      codexStatus: { kind: 'ok' },
      codexTier: 'PRO LITE',
      gptEmail: 'u@example.com',
      gptPlan: 'PRO LITE',
      codexWindows: [],
      note: null,
      duplicatePeerIds: [],
      differsProxyFromCodex: false,
      kiloEmail: 'k@example.com',
      byokModelCount: 33,
      hasGpt63Astra: true,
      byokModelsPreview: ['gpt-6.3-astra'],
      byokVerifiedAt: null,
      authExpiresAtSec: null,
    }
    renderRow(kiloRow, baseRt(kiloRow.account_id), { onFetchQuota, kiloGptLink: linkedView })
    const kiloBtn = container!.querySelector<HTMLButtonElement>('button[data-account-action="fetch-quota"]')
    expect(kiloBtn).not.toBeNull()
    expect(kiloBtn!.dataset.quotaTarget).toBe('codex-obs-1')
    act(() => { kiloBtn!.click() })
    expect(onFetchQuota).toHaveBeenCalledWith('codex-obs-1')

    // 4) Kilo 关联停用 Codex 号：隐藏按钮
    act(() => root!.unmount())
    root = null
    container?.remove()
    renderRow(kiloRow, baseRt(kiloRow.account_id), {
      onFetchQuota,
      kiloGptLink: { ...linkedView, codexRow: { ...codexRow, disabled: true } },
    })
    expect(container!.querySelector('button[data-account-action="fetch-quota"]')).toBeNull()
  })
})
