// @vitest-environment happy-dom
import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import { I18nProvider } from '@/lib/i18n'
import { QuotaWindows, ResetCardDetails } from './components/QuotaDetails'
import { AccountsTable } from './components/AccountsTable'
import { formatQuotaTime, formatResetCardScope, redeemableResetCards, summarizeResetCards } from './quota'
import type { WindowCost } from '@/features/usage/types'
import type { AccountRow, AccountRuntimeEntry, QuotaWindow, ResetCards, ResetGrant } from './types'
import { planWindowCosts, windowCostKey } from './window-cost'

const grant = (over: Partial<ResetGrant> = {}): ResetGrant => ({
  id: 'gift', clears: ['five_hour'],
  label: 'Gift', resets_left: 1, starts_at: 10, expires_at: 1000, paused: false,
  usable_now: false, ...over,
})

describe('Claude 账号额度粗估', () => {
  function fixture() {
    const accountId = 'demo-claude'
    const now = Math.floor(Date.now() / 1000)
    const windows: QuotaWindow[] = [
      { label: '5h', percent_used: 25, reset_at: now + 3600, observed_at: now - 10 },
      { label: '7d', percent_used: 10, reset_at: now + 86_400, observed_at: now - 100 },
      { label: '7d Fable', percent_used: 20, reset_at: now + 86_500, observed_at: now - 200 },
    ]
    const row: AccountRow = {
      account_id: accountId, provider: 'claude-dario', group_name: 'DARIO', max_concurrency: 1,
      priority: 100, disabled: false, extra: {}, created_at: 100, groups: [],
    }
    const runtime: AccountRuntimeEntry = { online: true, status: {
      account_id: accountId, priority: 100, disabled: false, reason: '',
      cooldown_remaining_secs: 0, failure_count: 0, available_permits: 1, max_concurrency: 1,
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 25, windows,
        reset_cards: cards([grant({ resets_left: 2, expires_at: now + 86_400 })]),
      },
    } }
    const cost: WindowCost = {
      requests: 12, input_tokens: 2000, output_tokens: 1000, cache_read_tokens: 300,
      real_cache_read_tokens: 300, cost_real_usd: 3, cost_billed_usd: 999, unpriced_requests: 1,
    }
    const plan = planWindowCosts([{ accountId, provider: row.provider, windows }], now)
    const costs = new Map(plan.keys.map((key, i) =>
      [key, { ...cost, cost_real_usd: [3, 8, 2][i] }]))
    const noop = () => {}
    const render = () => renderToStaticMarkup(<I18nProvider><AccountsTable data={[row]}
      loading={false} runtimeByAccount={new Map([[accountId, runtime]])}
      runtimeState="ready" groupColors={new Map()} quotaKind="windows" showOnDemand={false}
      loggedCreditsByAccount={undefined} windowCosts={costs} busyId={null}
      onToggleDisabled={noop} onEdit={noop} onDelete={noop} onReset={noop} onRefresh={noop}
      onViewModels={noop} onEditOnDemand={noop} onUseResetCard={noop} onTestChat={noop} onResetCredit={noop} /></I18nProvider>)
    return { windows, costs, cost, accountId, runtime, render }
  }

  it('逐窗显示已耗与粗估，保留进度条、独立重置时间和重置卡', () => {
    const { windows, render } = fixture()
    const html = render()
    const visible = html.replace(/<[^>]*>/g, '')
    expect(visible).toContain('已耗 $3.00 · 估总 ≈$12.00')
    expect(visible).toContain('已耗 $8.00 · 估总 ≈$80.00')
    expect(visible).toContain('已耗 $2.00 · 估总 ≈$10.00')
    expect(visible).toContain('Fable 周额度')
    expect(visible).toContain('重置卡 · 2 次')
    for (const window of windows) expect(visible).toContain(formatQuotaTime(window.reset_at, 'zh')!)
    const bars = [...html.matchAll(/role="progressbar" aria-label="([^"]+)"[^>]+aria-valuenow="([^"]+)"/g)]
    expect(bars.map(([, label, value]) => [label, value])).toEqual([
      ['5h', '25'], ['7d', '10'], ['Fable 周额度', '20'],
    ])
    expect(html).toContain('未缓存输入 2K')
    expect(html).toContain('本站粗估 $12.00')
    expect(html).toContain('不是订阅实扣')
    expect(html).toContain('1 次请求的模型没有价目')
    expect(html).not.toContain('$999.00')
    expect(html).not.toContain('采样中')
  })

  it('不到 1% 也给粗估，无金额、零用量或尚无查询结果时显示横线', () => {
    const { windows, costs, cost, accountId, render } = fixture()
    windows[0].percent_used = 0.1
    costs.set(windowCostKey(accountId, '5h', windows[0]), { ...cost, cost_real_usd: 0.02 })
    expect(render().replace(/<[^>]*>/g, '')).toContain('已耗 $0.02 · 估总 ≈$20.00')
    windows[0].percent_used = 0
    costs.set(windowCostKey(accountId, '5h', windows[0]), cost)
    expect(render().replace(/<[^>]*>/g, '')).toContain('已耗 $3.00 · 估总 —')
    costs.set(windowCostKey(accountId, '5h', windows[0]), { ...cost, cost_real_usd: 0 })
    expect(render().replace(/<[^>]*>/g, '')).toContain('已耗 $0.00 · 估总 —')
    costs.clear()
    const empty = render()
    expect(empty.replace(/<[^>]*>/g, '')).toContain('已耗 — · 估总 —')
    expect(empty).not.toContain('采样中')
    expect(empty).not.toContain('暂不估算')
  })

  it('新快照不沿用旧窗口金额，离线时也不展示旧额度', () => {
    const { windows, runtime, render } = fixture()
    windows[0].reset_at! += 18_000
    windows[0].percent_used = 0.1
    const refreshed = render().replace(/<[^>]*>/g, '')
    expect(refreshed).not.toContain('估总 ≈$12.00')
    expect(refreshed).toContain('已耗 — · 估总 —')
    runtime.online = false
    expect(render()).not.toContain('role="progressbar"')
    expect(render()).not.toContain('估总')
  })

  it('重置调整说明只放在明细里，仍直接显示粗估和进度条', () => {
    const { costs, cost, windows, accountId, render } = fixture()
    costs.set(windowCostKey(accountId, '5h', windows[0]), { ...cost, reset_adjusted: true })
    const html = render()
    expect(html).toContain('已按重置卡实际影响范围扣除重置前用量')
    const visible = html.replace(/<[^>]*>/g, '')
    expect(visible).toContain('已耗 $3.00 · 估总 ≈$12.00')
    expect(visible).not.toContain('其他模型的历史消费保留')
    expect(html).toContain('role="progressbar"')
    costs.set(windowCostKey(accountId, '5h', windows[0]), {
      ...cost, reset_adjusted: true, reset_estimated: true,
    })
    const estimated = render()
    expect(estimated.replace(/<[^>]*>/g, '')).toContain('已耗 ≈$3.00 · 估总 ≈$12.00')
    expect(estimated).toContain('重置时间仅按日期补录')
    expect(estimated).not.toContain('已按重置卡实际影响范围扣除')
  })
})
const cards = (grants: ResetGrant[], over: Partial<ResetCards> = {}): ResetCards => ({
  eligible: true, ineligible_reason: null, checked_at: 100, next_grant_id: 'gift', grants, ...over,
})

describe('重置卡持有量', () => {
  it('所有可用 campaign 都可选择，next_grant_id 不是使用限制', () => {
    const grants = [grant({ id: 'first', usable_now: true }), grant({ id: 'second', usable_now: true })]
    expect(redeemableResetCards(cards(grants, { next_grant_id: 'first' }), 100).map((g) => g.id))
      .toEqual(['first', 'second'])
    expect(redeemableResetCards(cards(grants, { next_grant_id: null }), 100)).toEqual(grants)
    expect(redeemableResetCards(cards(grants, { eligible: false }), 100)).toEqual([])
    expect(redeemableResetCards(null, 100)).toEqual([])
  })

  it('可选卡同时满足余量、标识、可用性、暂停、开始与到期条件', () => {
    const usable = grant({ usable_now: true })
    expect(redeemableResetCards(cards([
      usable, { ...usable, id: '' }, { ...usable, resets_left: 0 }, { ...usable, paused: true },
      { ...usable, usable_now: false }, { ...usable, starts_at: 101 }, { ...usable, expires_at: 100 },
    ]), 100)).toEqual([usable])
  })

  it('Fable 范围不误写为全模型周重置，未知范围不直出接口代码', () => {
    const t = (key: string) => key
    expect(formatResetCardScope(grant({ label: 'Fable launch reset', clears: ['seven_day'] }), t))
      .toBe('quota.scopeFableWeekly')
    expect(formatResetCardScope(grant({ clears: ['seven_day'] }), t)).toBe('quota.scopeWeekly')
    expect(formatResetCardScope(grant({ clears: ['future_scope', 'another_scope'] }), t)).toBe('quota.scopeOther')
    expect(formatResetCardScope(grant({ clears: [] }), t)).toBe('quota.scopeUpstream')
  })

  it('未知、无卡和接口不支持不能混为一谈', () => {
    expect(summarizeResetCards(null, 100).state).toBe('unknown')
    expect(summarizeResetCards(cards([]), 100).state).toBe('none')
    expect(summarizeResetCards(cards([], { eligible: false, ineligible_reason: 'surface' }), 100).state).toBe('unknown')
    expect(summarizeResetCards(cards([], { eligible: false, ineligible_reason: 'no_grant' }), 100).state).toBe('none')
    expect(summarizeResetCards(cards([], { eligible: false, ineligible_reason: 'plan' }), 100).state).toBe('ineligible')
  })

  it('排除已花掉和到期的卡，暂不能用、暂停或未开始不误报成无卡', () => {
    const result = summarizeResetCards(cards([
      grant({ resets_left: 0 }), grant({ expires_at: 100 }),
      grant({ resets_left: 2, paused: true, expires_at: 300 }),
      grant({ starts_at: 200, expires_at: 2000 }), grant({ expires_at: null }),
    ]), 100)
    expect(result.remaining).toBe(4)
    expect(result.grants.map((g) => g.expires_at)).toEqual([300, 2000, null])
    expect(result.state).toBe('available')
    expect(summarizeResetCards(cards([grant()]), 1000).state).toBe('none')
  })
})

describe('额度与重置卡展示', () => {
  it('Fable 周进度保留独立百分比，50% 规则仅在悬浮提示里', () => {
    const html = renderToStaticMarkup(<I18nProvider><QuotaWindows windows={[
      { label: '7d', percent_used: 40, reset_at: 1794441600 },
      { label: '7d Fable', percent_used: 84, reset_at: 1794441600 },
    ]} /></I18nProvider>)
    expect(html).toContain('84%')
    expect(html).toContain('Fable 周额度')
    const visible = html.replace(/<[^>]*>/g, '')
    expect(visible).not.toContain('50%')
    expect(visible).not.toContain('子限额')
    expect(html).toContain('title="Fable 最多占周总额度的 50%"')
  })

  it('表格只显示短卡名、次数和期限，不铺规则、长活动名或接口范围', () => {
    const label = 'New model launch: one Fable reset for Pro and Team Standard, launch week only'
    const html = renderToStaticMarkup(<I18nProvider><ResetCardDetails cards={cards([
      grant({ label, clears: ['five_hour', 'seven_day_overage_included', 'seven_day_fable'], expires_at: null }),
    ])} /></I18nProvider>)
    const visible = html.replace(/<[^>]*>/g, '')
    expect(visible).toContain('Fable 重置卡 · 1 次')
    expect(visible).toContain('到期：未知')
    expect(visible).not.toContain(label)
    expect(visible).not.toContain('影响范围')
    expect(visible).not.toContain('seven_day')
    expect(visible).not.toContain('周额度仅')
    expect(visible).not.toContain('上次查询')
    expect(html).toContain(label)
  })

  it('每个窗口展示自己的时间，未知时间不推算', () => {
    const html = renderToStaticMarkup(<I18nProvider><QuotaWindows windows={[
      { label: '5h', percent_used: 25, reset_at: 1793854800 },
      { label: '7d', percent_used: 40, reset_at: 1794441600 },
      { label: '7d Opus', percent_used: 0, reset_at: null },
    ]} /></I18nProvider>)
    expect(html).toContain('25%')
    expect(html).toContain('40%')
    expect(html).toContain(formatQuotaTime(1793854800, 'zh')!)
    expect(html).toContain(formatQuotaTime(1794441600, 'zh')!)
    expect(html).toContain('重置：未知')
    expect(formatQuotaTime(null, 'zh')).toBeNull()
    expect(formatQuotaTime(NaN, 'zh')).toBeNull()
  })

  it('AGY 行默认展开 Gemini/Argon 进度条并折叠 Claude/GPT，悬停提示保留完整明细', () => {
    const accountId = 'demo-agy'
    const row: AccountRow = {
      account_id: accountId, provider: 'agy', group_name: 'AGY', max_concurrency: 3,
      priority: 100, disabled: false, extra: { agy_driver: 'acp' }, created_at: 100, groups: [],
    }
    const resetAt = 1794441600
    const runtime: AccountRuntimeEntry = { online: true, status: {
      account_id: accountId, priority: 100, disabled: false, reason: '',
      cooldown_remaining_secs: 0, failure_count: 0, available_permits: 3, max_concurrency: 3,
      quota: { used: 25, limit: 100, remaining: 75, percent_used: 25,
        label: 'Google AI Pro', plan_tier: 'PRO',
        windows: [
          { label: 'Gemini 5h', percent_used: 25, reset_at: resetAt },
          { label: 'Gemini 周', percent_used: 18, reset_at: resetAt },
          { label: 'Argon 周', percent_used: 0, reset_at: resetAt },
          { label: 'Claude/GPT 5h', percent_used: 92, reset_at: resetAt },
          { label: 'Claude/GPT 周', percent_used: 50, reset_at: resetAt },
        ],
      },
    } }
    const costs = new Map([[windowCostKey(accountId, 'Claude/GPT 周'), {
      requests: 12, input_tokens: 2000, output_tokens: 1000, cache_read_tokens: 500,
      real_cache_read_tokens: 300, cost_real_usd: 2, cost_billed_usd: 3, unpriced_requests: 1,
    }]])
    const noop = () => {}
    const html = renderToStaticMarkup(<I18nProvider><AccountsTable data={[row]}
      loading={false} runtimeByAccount={new Map([[accountId, runtime]])}
      runtimeState="ready" groupColors={new Map()} quotaKind="windows" showOnDemand={false}
      loggedCreditsByAccount={undefined} windowCosts={costs} busyId={null}
      onToggleDisabled={noop} onEdit={noop} onDelete={noop} onReset={noop} onRefresh={noop}
      onViewModels={noop} onEditOnDemand={noop} onUseResetCard={noop} onTestChat={noop} onResetCredit={noop} /></I18nProvider>)
    const bars = [...html.matchAll(/role="progressbar" aria-label="([^"]+)"[^>]+aria-valuenow="([^"]+)"/g)]
    expect(bars.map(([, label, value]) => [label, value])).toEqual([
      ['Gemini 5h', '25'], ['Gemini 7d', '18'], ['Argon 7d', '0'],
    ])
    expect(html).toContain('aria-expanded="false"')
    const visible = html.replace(/<[^>]*>/g, '')
    expect(visible).toContain('PRO')
    expect(visible).toContain(formatQuotaTime(resetAt, 'zh')!)
    expect(visible).toContain('Claude/GPT· 92% / 50%')
    expect(visible).not.toContain('已耗 $2.00 · 估总 $4.00')
    expect(html).toContain('Google AI Pro')
    expect(html).toContain('12 次请求')
    expect(html).toContain('计费口径 $3.00')
  })

  it('卡余量和期限直接可见，查询时间收进提示，暂不可用不误报无卡', () => {
    const expiry = Math.floor(Date.now() / 1000) + 86400
    const html = renderToStaticMarkup(<I18nProvider><ResetCardDetails
      cards={cards([grant({ resets_left: 2, expires_at: expiry })])} /></I18nProvider>)
    expect(html).toContain('重置卡 · 2 次')
    expect(html).toContain('到期：')
    expect(html).toContain(formatQuotaTime(expiry, 'zh')!)
    expect(html).toContain('上次查询：')
    expect(html).toContain('暂不可用')
    expect(html).not.toContain('<button')
  })

  it('混合账号列表按每行 provider 展示额度，并保持表头和单元格列数一致', () => {
    const rows: AccountRow[] = ['kiro', 'claude-dario'].map((provider) => ({
      account_id: `demo-${provider}`, provider, group_name: 'demo', max_concurrency: 1,
      priority: 100, disabled: false, extra: {}, created_at: 100, groups: [],
    }))
    const runtime: AccountRuntimeEntry = { online: true, status: {
      account_id: 'demo-claude-dario', priority: 100, disabled: false, reason: '',
      cooldown_remaining_secs: 0, failure_count: 0, available_permits: 1, max_concurrency: 1,
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 25,
        windows: [{ label: '5h', percent_used: 25, reset_at: 1793854800 }],
        reset_cards: cards([]),
      },
    } }
    const noop = () => {}
    const html = renderToStaticMarkup(<I18nProvider><AccountsTable data={rows}
      loading={false} runtimeByAccount={new Map([['demo-claude-dario', runtime]])}
      runtimeState="ready" groupColors={new Map()} quotaKind="credits" showOnDemand={false}
      loggedCreditsByAccount={undefined} busyId={null} onToggleDisabled={noop}
      onEdit={noop} onDelete={noop} onReset={noop} onRefresh={noop}
      onViewModels={noop} onEditOnDemand={noop} onUseResetCard={noop} onTestChat={noop} onResetCredit={noop} /></I18nProvider>)
    const headers = (html.match(/<th\b/g) ?? []).length
    const bodyRows = [...html.matchAll(/<tr\b[^>]*>([\s\S]*?)<\/tr>/g)]
      .map((match) => match[1]).filter((row) => row.includes('<td'))
    expect(bodyRows).toHaveLength(2)
    expect(bodyRows.every((row) => (row.match(/<td\b/g) ?? []).length === headers)).toBe(true)
    const dario = bodyRows.find((row) => row.includes('demo-claude-dario'))!
    expect(dario).toContain('25%')
    expect(dario).toContain('重置：')
    expect(dario).toContain('无剩余重置卡')
    expect(bodyRows.find((row) => row.includes('demo-kiro'))).not.toContain('重置：')
  })
})
