// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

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
  handlers: { onTestChat?: () => void; onResetCredit?: () => void } = {},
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
          onViewModels={vi.fn()}
          onEditOnDemand={vi.fn()}
          onTestChat={handlers.onTestChat ?? vi.fn()}
          onResetCredit={handlers.onResetCredit ?? vi.fn()}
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
})
