// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { I18nProvider } from '@/lib/i18n'
import { AccountsTable } from './components/AccountsTable'
import type { WindowCost } from '@/features/usage/types'
import type { AccountRow, AccountRuntimeEntry } from './types'
import { windowCostKey } from './window-cost'

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })

let host: HTMLDivElement
let root: Root

beforeEach(() => {
  localStorage.setItem('caioLang', 'zh')
  host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
})

afterEach(async () => {
  await act(async () => root.unmount())
  host.remove()
})

function renderTable(
  row: AccountRow,
  runtime: AccountRuntimeEntry,
  windowCosts?: Map<string, WindowCost>,
) {
  const noop = () => {}
  return act(async () => {
    root.render(
      <I18nProvider>
        <AccountsTable
          data={[row]}
          loading={false}
          runtimeByAccount={new Map([[row.account_id, runtime]])}
          runtimeState="ready"
          groupColors={new Map()}
          quotaKind="windows"
          showOnDemand={false}
          loggedCreditsByAccount={undefined}
          windowCosts={windowCosts}
          busyId={null}
          onToggleDisabled={noop}
          onEdit={noop}
          onDelete={noop}
          onReset={noop}
          onRefresh={noop}
          onViewModels={noop}
          onEditOnDemand={noop}
          onUseResetCard={noop}
          onTestChat={noop}
          onResetCredit={noop}
        />
      </I18nProvider>,
    )
  })
}

function findClaudeGptToggle(): HTMLButtonElement | null {
  return (
    [...host.querySelectorAll<HTMLButtonElement>('button[aria-expanded]')].find((b) =>
      b.textContent?.includes('Claude/GPT'),
    ) ?? null
  )
}

describe('AGY Claude/GPT 用量默认折叠与 Ultra 5x/20x 档位展示', () => {
  it('默认折叠 Claude/GPT，点击展开显示完整进度条与成本，再点收起，并保留 Ultra 20x 与 quota_share 提示', async () => {
    const accountId = 'demo-agy-u20'
    const resetAt = 1794441600
    const row: AccountRow = {
      account_id: accountId,
      provider: 'agy',
      group_name: 'AGY',
      max_concurrency: 3,
      priority: 100,
      disabled: false,
      extra: { agy_driver: 'acp' },
      created_at: 100,
      groups: [{ name: 'AGY', priority: 10 }],
    }
    const runtime: AccountRuntimeEntry = {
      online: true,
      status: {
        account_id: accountId,
        priority: 100,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        failure_count: 0,
        available_permits: 3,
        max_concurrency: 3,
        quota_share: 20,
        quota: {
          used: 25,
          limit: 100,
          remaining: 75,
          percent_used: 25,
          label: 'Google AI Ultra 20x',
          plan_tier: 'ULTRA 20X',
          quota_share: 20,
          windows: [
            { label: 'Gemini 5h', percent_used: 25, reset_at: resetAt },
            { label: 'Gemini 周', percent_used: 18, reset_at: resetAt },
            { label: 'Argon 周', percent_used: 0, reset_at: resetAt },
            { label: 'Claude/GPT 5h', percent_used: 92, reset_at: resetAt },
            {
              label: 'Claude/GPT 周',
              percent_used: 50,
              reset_at: resetAt,
            },
          ],
        },
      },
    }

    const windowCosts = new Map<string, WindowCost>([
      [
        windowCostKey(accountId, 'Claude/GPT 周'),
        {
          requests: 12,
          input_tokens: 2000,
          output_tokens: 1000,
          cache_read_tokens: 500,
          real_cache_read_tokens: 300,
          cost_real_usd: 2,
          cost_billed_usd: 3,
          unpriced_requests: 0,
        },
      ],
    ])

    await renderTable(row, runtime, windowCosts)

    expect(host.textContent).toContain('ULTRA 20X')
    expect(host.innerHTML).toContain('等效 20× Pro 额度')

    const barLabels = () =>
      [...host.querySelectorAll('[role="progressbar"]')].map((el) => el.getAttribute('aria-label'))
    const toggle = findClaudeGptToggle()
    expect(toggle).not.toBeNull()
    expect(toggle!.getAttribute('aria-expanded')).toBe('false')
    expect(toggle!.textContent).toContain('Claude/GPT')
    expect(toggle!.textContent).toContain('92% / 50%')
    expect(barLabels()).toEqual(['Gemini 5h', 'Gemini 7d', 'Argon 7d'])
    expect(host.textContent).not.toContain('已耗 $2.00 · 估总 $4.00')

    await act(async () => {
      toggle!.click()
    })
    expect(toggle!.getAttribute('aria-expanded')).toBe('true')
    expect(barLabels()).toEqual(['Gemini 5h', 'Gemini 7d', 'Argon 7d', 'Claude/GPT 5h', 'Claude/GPT 7d'])
    expect(host.textContent).toContain('已耗 $2.00 · 估总 $4.00')

    await act(async () => {
      toggle!.click()
    })
    expect(toggle!.getAttribute('aria-expanded')).toBe('false')
    expect(barLabels()).toEqual(['Gemini 5h', 'Gemini 7d', 'Argon 7d'])
    expect(host.textContent).not.toContain('已耗 $2.00 · 估总 $4.00')
  })

  it('仅有 Claude/GPT 窗口时仍展示可展开折叠按钮与 ULTRA 5X 档位，不留空白', async () => {
    const accountId = 'demo-agy-only-cg'
    const row: AccountRow = {
      account_id: accountId,
      provider: 'agy',
      group_name: 'AGY',
      max_concurrency: 1,
      priority: 100,
      disabled: false,
      extra: { agy_driver: 'acp' },
      created_at: 100,
      groups: [],
    }
    const runtime: AccountRuntimeEntry = {
      online: true,
      status: {
        account_id: accountId,
        priority: 100,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        failure_count: 0,
        available_permits: 1,
        max_concurrency: 1,
        quota_share: 5,
        quota: {
          used: 10,
          limit: 100,
          remaining: 90,
          percent_used: 10,
          label: 'Google AI Ultra 5x',
          plan_tier: 'ULTRA 5X',
          quota_share: 5,
          windows: [{ label: 'Claude/GPT 周', percent_used: 10, reset_at: 1794441600 }],
        },
      },
    }

    await renderTable(row, runtime)

    expect(host.textContent).toContain('ULTRA 5X')
    expect(host.innerHTML).toContain('等效 5× Pro 额度')
    const toggle = findClaudeGptToggle()
    expect(toggle).not.toBeNull()
    expect(toggle!.getAttribute('aria-expanded')).toBe('false')
    expect(toggle!.textContent).toContain('10%')
    expect(host.querySelectorAll('[role="progressbar"]')).toHaveLength(0)

    await act(async () => {
      toggle!.click()
    })
    expect(toggle!.getAttribute('aria-expanded')).toBe('true')
    expect(host.querySelectorAll('[role="progressbar"]')).toHaveLength(1)
  })

  it('尚无配额快照但 worker 返回顶层 quota_share 时展示等效份数与提示', async () => {
    const accountId = 'demo-agy-cold-share'
    const row: AccountRow = {
      account_id: accountId,
      provider: 'agy',
      group_name: 'AGY',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { agy_driver: 'acp' },
      created_at: 100,
      groups: [],
    }
    const runtime: AccountRuntimeEntry = {
      online: true,
      status: {
        account_id: accountId,
        priority: 100,
        disabled: false,
        reason: '',
        cooldown_remaining_secs: 0,
        failure_count: 0,
        available_permits: 2,
        max_concurrency: 2,
        quota: null,
        quota_share: 20,
      },
    }

    await renderTable(row, runtime)

    expect(host.textContent).toContain('20× Pro')
    expect(host.innerHTML).toContain('等效 20× Pro 额度')
  })
})
