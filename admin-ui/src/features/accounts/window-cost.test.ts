import { describe, expect, it } from 'vitest'

import type { QuotaWindow } from './types'
import {
  GOOGLE_PLAN_MONTHLY_WINDOW_SECS,
  MAX_WINDOW_LOOKBACK_SECS,
  googlePlanMonthlyCostKey,
  impliedFullValue,
  planWindowCosts,
  refreshWindowCostRequests,
  roughFullValue,
  summarizeGooglePlanMonthlyModels,
  windowCostKey,
  windowScope,
  windowSince,
} from './window-cost'

const NOW = 1_800_000_000

describe('windowScope', () => {
  it('prefers fields declared by the worker', () => {
    const w: QuotaWindow = {
      label: 'Gemini 周',
      percent_used: 10,
      window_secs: 604_800,
      model_prefixes: ['gemini-'],
      exclude_prefixes: ['gemini-4-argon'],
    }
    expect(windowScope(w)).toEqual({ windowSecs: 604_800, include: ['gemini-'], exclude: ['gemini-4-argon'] })
  })

  it('infers agy pools from labels when an old worker did not declare them', () => {
    expect(windowScope({ label: 'Gemini 5h', percent_used: 1 })).toEqual({
      windowSecs: 18_000,
      include: ['gemini-'],
      exclude: [],
    })
    expect(windowScope({ label: 'Argon 周', percent_used: 1 })?.include).toEqual(['gemini-4-argon'])
    expect(windowScope({ label: 'Claude/GPT 周', percent_used: 1 })?.include).toEqual(['claude-', 'gpt-'])
  })

  it('prices Codex windows from the fields the codex worker declares (label alone says nothing)', () => {
    const w: QuotaWindow = {
      label: '7d',
      percent_used: 12,
      window_secs: 604_800,
      model_prefixes: ['gpt-', 'codex'],
    }
    expect(windowScope(w)).toEqual({ windowSecs: 604_800, include: ['gpt-', 'codex'], exclude: [] })
  })

  it('does not infer unqualified windows without their provider (5h/7d, cursor auto/api)', () => {
    expect(windowScope({ label: '5h', percent_used: 50 })).toBeNull()
    expect(windowScope({ label: '7d', percent_used: 50 })).toBeNull()
    expect(windowScope({ label: 'auto', percent_used: 50 })).toBeNull()
  })
})

describe('windowSince', () => {
  it('uses reset_at minus the window length while the window is live', () => {
    expect(windowSince({ label: 'x', percent_used: 0, reset_at: NOW + 100 }, 18_000, NOW)).toBe(NOW + 100 - 18_000)
  })

  it('falls back to now minus the window length when reset_at is missing or past', () => {
    expect(windowSince({ label: 'x', percent_used: 0 }, 18_000, NOW)).toBe(NOW - 18_000)
    expect(windowSince({ label: 'x', percent_used: 0, reset_at: NOW - 5 }, 18_000, NOW)).toBe(NOW - 18_000)
  })
})

describe('planWindowCosts', () => {
  it('builds one request per priceable window, keyed by account + label, since floored to the minute', () => {
    const plan = planWindowCosts(
      [
        {
          accountId: 'agy-a',
          windows: [
            { label: 'Gemini 5h', percent_used: 30, reset_at: NOW + 3_601 },
            { label: '其它 周', percent_used: 0 },
          ],
        },
        { accountId: 'dario-b', windows: [{ label: '5h', percent_used: 10 }] },
      ],
      NOW,
    )
    expect(plan.keys).toEqual([windowCostKey('agy-a', 'Gemini 5h')])
    expect(plan.requests).toEqual([
      {
        account_id: 'agy-a',
        since: Math.floor((NOW + 3_601 - 18_000) / 60) * 60,
        include: ['gemini-'],
        exclude: [],
      },
    ])
  })
})

describe('planWindowCosts duplicate labels', () => {
  it('skips windows whose label repeats on the same account (old worker, Pro argon)', () => {
    const plan = planWindowCosts(
      [
        {
          accountId: 'agy-pro',
          windows: [
            { label: 'Gemini 5h', percent_used: 20 },
            { label: 'Gemini 周', percent_used: 7 },
            { label: 'Gemini 周', percent_used: 0.3 },
          ],
        },
      ],
      NOW,
    )
    expect(plan.keys).toEqual([windowCostKey('agy-pro', 'Gemini 5h')])
  })
})

describe('Claude quota window costs', () => {
  const windows: QuotaWindow[] = [
    { label: '5h', percent_used: 25, reset_at: NOW + 3_601, observed_at: NOW - 17 },
    { label: '7d', percent_used: 10, reset_at: NOW + 60_001, observed_at: NOW - 200 },
    { label: '7d Fable', percent_used: 20, reset_at: NOW + 60_002, observed_at: NOW - 300 },
    { label: '7d Opus', percent_used: 30, reset_at: NOW + 60_003, observed_at: NOW - 400 },
    { label: '7d Sonnet', percent_used: 40, reset_at: NOW + 60_004, observed_at: NOW - 500 },
  ]
  const plan = (items = windows) =>
    planWindowCosts([{ accountId: 'demo-claude', provider: 'claude-dario', windows: items }], NOW)

  it('uses all Claude models for shared windows and only the matching family for model windows', () => {
    expect(windows.map((w) => windowScope(w, 'claude-dario'))).toEqual([
      { windowSecs: 18_000, include: ['claude-'], exclude: [] },
      { windowSecs: 604_800, include: ['claude-'], exclude: [] },
      { windowSecs: 604_800, include: ['claude-fable-'], exclude: [] },
      { windowSecs: 604_800, include: ['claude-opus-'], exclude: [] },
      { windowSecs: 604_800, include: ['claude-sonnet-'], exclude: [] },
    ])
  })

  it('prefers explicit worker scope and leaves unknown model windows unpriced', () => {
    expect(windowScope({ ...windows[0], window_secs: 300,
      model_prefixes: ['claude-opus-'], exclude_prefixes: ['claude-opus-old'] }, 'claude-dario'))
      .toEqual({ windowSecs: 300, include: ['claude-opus-'], exclude: ['claude-opus-old'] })
    expect(plan([{ label: '7d Other', percent_used: 50 }])).toEqual({ keys: [], requests: [] })
    expect(windowScope(windows[0], 'codex')).toBeNull()
    expect(windowScope(windows[0], 'agy')).toBeNull()
  })

  it('queries the same account and exact window boundaries, stopping at each quota observation', () => {
    const result = plan()
    expect(result.keys).toEqual(windows.map((w) => windowCostKey('demo-claude', w.label, w)))
    expect(result.requests).toEqual(windows.map((w, i) => ({
      account_id: 'demo-claude', window_label: w.label,
      since: w.reset_at! - (i === 0 ? 18_000 : 604_800),
      until: w.observed_at, include: windowScope(w, 'claude-dario')!.include, exclude: [],
    })))
  })

  it('still gives a rough range when observation or reset metadata is unavailable', () => {
    const noMetadata = { label: '5h', percent_used: 0.1 }
    expect(plan([noMetadata]).requests).toEqual([{
      account_id: 'demo-claude', window_label: '5h', since: NOW - 18_000, until: NOW,
      include: ['claude-'], exclude: [],
    }])
    expect(plan([{ ...noMetadata, observed_at: NOW - 100 }]).requests[0].since)
      .toBe(NOW - 100 - 18_000)
  })

  it('keeps a historical observation paired with its original window after the reset passes', () => {
    expect(plan([{ ...windows[0], reset_at: NOW - 10, observed_at: NOW - 100 }]).requests[0])
      .toMatchObject({ since: NOW - 10 - 18_000, until: NOW - 100 })
  })

  it('does not display old amounts after a reset, observation, percentage or model scope changes', () => {
    const before = new Map([[plan().keys[2], 12]])
    for (const changed of [
      { observed_at: NOW }, { reset_at: NOW + 60_003 }, { percent_used: 21 },
      { model_prefixes: ['claude-opus-'] }, { exclude_prefixes: ['claude-fable-old'] },
      { window_secs: 300 },
    ]) {
      const next = { ...windows[2], ...changed }
      expect(before.get(plan([next]).keys[0])).toBeUndefined()
    }
  })
})

describe('AGY standard rolling window cost', () => {
  const window: QuotaWindow = {
    label: 'Gemini 5h', percent_used: 3, reset_at: NOW + 3_601, observed_at: NOW - 17,
    model_prefixes: ['gemini-'], exclude_prefixes: ['gemini-4-argon'],
  }

  it('uses standard rolling bounds and label key matching other providers', () => {
    const plan = planWindowCosts([{ accountId: 'demo', provider: 'agy', windows: [window] }], NOW)
    expect(plan.keys).toEqual([windowCostKey('demo', window.label)])
    expect(plan.requests).toEqual([{
      account_id: 'demo',
      since: Math.floor((NOW + 3_601 - 18_000) / 60) * 60,
      include: ['gemini-'],
      exclude: ['gemini-4-argon'],
    }])
  })
})

describe('impliedFullValue', () => {
  it('scales spend by the used share', () => {
    expect(impliedFullValue(12, 40)).toBeCloseTo(30)
  })

  it('refuses to extrapolate from tiny usage or zero spend', () => {
    expect(impliedFullValue(0.5, 0.5)).toBeNull()
    expect(impliedFullValue(0, 50)).toBeNull()
  })
})

describe('roughFullValue', () => {
  it('shows a ballpark total without a minimum usage percentage', () => {
    expect(roughFullValue(12, 40)).toBeCloseTo(30)
    expect(roughFullValue(0.02, 0.1)).toBeCloseTo(20)
    expect(roughFullValue(0.5, 0.5)).toBeCloseTo(100)
  })

  it('keeps unused windows and missing spend unknown rather than showing a zero-dollar limit', () => {
    expect(roughFullValue(0.5, 0)).toBeNull()
    expect(roughFullValue(0, 50)).toBeNull()
  })
})

describe('Google Plan 3P 30-day equivalent API cost planning', () => {
  it('plans a 30d google-plan lane query for bound AGY (even with no AGY windows) and standalone google-plan', () => {
    const plan = planWindowCosts(
      [
        { accountId: 'agy-pure-3p', provider: 'agy', googlePlanBound: true, windows: [] },
        { accountId: 'agy-unbound', provider: 'agy', googlePlanBound: false, windows: [] },
        { accountId: 'gp-standalone', provider: 'google-plan', windows: [] },
      ],
      NOW,
    )
    const wantSince = Math.floor((NOW - GOOGLE_PLAN_MONTHLY_WINDOW_SECS) / 60) * 60
    expect(plan.keys).toEqual([
      googlePlanMonthlyCostKey('agy-pure-3p'),
      googlePlanMonthlyCostKey('gp-standalone'),
    ])
    expect(plan.requests).toEqual([
      {
        account_id: 'agy-pure-3p',
        lane: 'google-plan',
        since: wantSince,
        include: [],
        exclude: [],
        include_models: true,
      },
      {
        account_id: 'gp-standalone',
        lane: 'google-plan',
        since: wantSince,
        include: [],
        exclude: [],
        include_models: true,
      },
    ])
  })

  it('splits 3P monthly models into Hydrogen/Neon vs Carbon without adding multipliers', () => {
    const breakdown = summarizeGooglePlanMonthlyModels({
      requests: 3,
      input_tokens: 0,
      output_tokens: 0,
      cache_read_tokens: 0,
      real_cache_read_tokens: 0,
      cost_real_usd: 18.45,
      cost_billed_usd: 18.45,
      unpriced_requests: 0,
      models: [
        { model: 'gemini-4-hydrogen-medium', requests: 1, input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, real_cache_read_tokens: 0, cost_real_usd: 3.1, cost_billed_usd: 3.1, unpriced_requests: 0 },
        { model: 'models/gemini-4-neon-high', requests: 1, input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, real_cache_read_tokens: 0, cost_real_usd: 7.1, cost_billed_usd: 7.1, unpriced_requests: 0 },
        { model: 'gemini-4-carbon-high', requests: 1, input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, real_cache_read_tokens: 0, cost_real_usd: 8.25, cost_billed_usd: 8.25, unpriced_requests: 0 },
      ],
    })
    expect(breakdown.hasModels).toBe(true)
    expect(breakdown.hydrogenUsd).toBeCloseTo(3.1)
    expect(breakdown.neonUsd).toBeCloseTo(7.1)
    expect(breakdown.hydrogenNeonUsd).toBeCloseTo(10.2)
    expect(breakdown.carbonUsd).toBeCloseTo(8.25)
    expect(breakdown.otherUsd).toBe(0)
  })

  it('M6.8: refreshWindowCostRequests 在页面滞留 >24h 后重算新鲜 30d since，避免越过后端 31 天上限', () => {
    const stalePlan = planWindowCosts(
      [
        { accountId: 'gp-1', provider: 'google-plan', windows: [] },
        {
          accountId: 'claude-1',
          provider: 'claude-dario',
          windows: [{ label: '5h', percent_used: 20, reset_at: NOW + 3600, observed_at: NOW - 10 }],
        },
      ],
      NOW,
    )
    const laterNow = NOW + 26 * 3600
    // 原始 since 距今已超过 31 天上限
    expect(stalePlan.requests[0].since).toBeLessThan(laterNow - MAX_WINDOW_LOOKBACK_SECS)

    const refreshed = refreshWindowCostRequests(stalePlan.requests, laterNow)
    const expectedSince = Math.floor((laterNow - GOOGLE_PLAN_MONTHLY_WINDOW_SECS) / 60) * 60
    expect(refreshed[0].since).toBe(expectedSince)
    expect(refreshed[0].since).toBeGreaterThan(laterNow - MAX_WINDOW_LOOKBACK_SECS)
    // 固定快照截止的 Claude 窗口不被改写
    expect(refreshed[1]).toEqual(stalePlan.requests[1])
  })
})
