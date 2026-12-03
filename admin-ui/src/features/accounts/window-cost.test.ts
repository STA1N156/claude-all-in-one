import { describe, expect, it } from 'vitest'

import type { QuotaWindow } from './types'
import {
  impliedFullValue,
  planWindowCosts,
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

  it('skips windows whose models cannot be known (dario 5h/7d, cursor auto/api)', () => {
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

describe('impliedFullValue', () => {
  it('scales spend by the used share', () => {
    expect(impliedFullValue(12, 40)).toBeCloseTo(30)
  })

  it('refuses to extrapolate from tiny usage or zero spend', () => {
    expect(impliedFullValue(0.5, 0.5)).toBeNull()
    expect(impliedFullValue(0, 50)).toBeNull()
  })
})
