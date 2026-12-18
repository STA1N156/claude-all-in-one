import { describe, expect, it } from 'vitest'

import {
  buildTierOptions,
  countAccountHealth,
  deriveAccountTier,
  deriveConcurrency,
  formatAccountQuotaSummary,
  matchesAccountHealth,
  matchesTierFilter,
  normalizePlanTier,
  sortAccounts,
} from './lib'
import type {
  AccountRow,
  AccountRuntimeEntry,
  AccountRuntimeStatus,
  AccountUnavailableReason,
} from './types'

function row(id: string, provider = 'agy', disabled = false): AccountRow {
  return {
    account_id: id,
    group_name: 'G0',
    provider,
    max_concurrency: 10,
    priority: 100,
    disabled,
    extra: {},
    created_at: 1,
  }
}

function runtime(
  id: string,
  patch: Partial<AccountRuntimeStatus> = {},
  online = true,
): AccountRuntimeEntry {
  return {
    online,
    status: {
      account_id: id,
      priority: 100,
      disabled: false,
      reason: '',
      cooldown_remaining_secs: 0,
      failure_count: 0,
      available_permits: 10,
      max_concurrency: 10,
      ...patch,
    },
  }
}

function map(entries: AccountRuntimeEntry[]): Map<string, AccountRuntimeEntry> {
  return new Map(entries.map((entry) => [entry.status.account_id, entry]))
}

function reason(reason: AccountUnavailableReason): Partial<AccountRuntimeStatus> {
  return { disabled: reason !== '', reason }
}

describe('全渠道订阅档', () => {
  it('Kiro 沿用标签和 extra 的 deriveTier 归档', () => {
    expect(deriveAccountTier(row('k1', 'kiro'), runtime('k1', {
      quota: { used: 0, limit: 1, remaining: 1, percent_used: 0, label: 'Kiro Power' },
    }))).toBe('POWER')
    expect(deriveAccountTier({ ...row('k2', 'kiro'), extra: { subscription_title: 'Kiro Pro' } })).toBe('PRO')
  })

  it.each([
    ['KIRO PRO MAX', 'PRO MAX'],
    ['KIRO PRO+', 'PRO+'],
    ['KIRO PRO', 'PRO'],
    ['KIRO POWER', 'POWER'],
    ['KIRO STUDENT', 'STUDENT'],
    ['KIRO FREE', 'FREE'],
  ])('Kiro 档位 %s 单独成档 %s(PRO MAX / PRO+ 不并进 PRO)', (label, tier) => {
    expect(deriveAccountTier(row('k', 'kiro'), runtime('k', {
      quota: { used: 0, limit: 1, remaining: 1, percent_used: 0, label },
    }))).toBe(tier)
  })

  it('agy、Cursor、google-plan 读取 plan_tier，规范成大写且保留完整套餐名', () => {
    expect(deriveAccountTier(row('a'), runtime('a', {
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'ultra' },
    }))).toBe('ULTRA')
    expect(deriveAccountTier(row('c', 'cursor'), runtime('c', {
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'paid' },
    }))).toBe('PAID')
    const gpRow = row('gp1', 'google-plan')
    const gpRuntime = runtime('gp1', {
      quota: { used: 0, limit: 168, remaining: 168, percent_used: 0, plan_tier: 'Ultra 3P' },
    })
    expect(deriveAccountTier(gpRow, gpRuntime)).toBe('ULTRA 3P')
    expect(matchesTierFilter(gpRow, gpRuntime, 'ULTRA 3P')).toBe(true)
    expect(matchesTierFilter(gpRow, gpRuntime, 'PRO')).toBe(false)
    expect(buildTierOptions([gpRow], map([gpRuntime]), 'google-plan')).toEqual([
      { tier: 'ULTRA 3P', count: 1 },
    ])
  })

  it.each([
    ['SELF_SERVE_BUSINESS_PROLITE', 'PRO LITE'],
    ['business_enterprise_prolite', 'PRO LITE'],
    ['enterprise_business', 'ENTERPRISE'],
    ['SELF_SERVE_BUSINESS', 'BUSINESS'],
    ['chatgpt_team', 'BUSINESS'],
    ['ChatGPT Pro', 'PRO'],
    ['ChatGPT Plus', 'PLUS'],
    ['free', 'FREE'],
    ['custom_preview', 'CUSTOM_PREVIEW'],
  ])('Codex 套餐 %s 规范为 %s', (raw, tier) => {
    expect(normalizePlanTier(raw)).toBe(tier)
  })

  it('Codex 按 plan_tier → quota.label → extra.plan_type → subscription_title 兜底', () => {
    const codex = {
      ...row('x', 'codex'),
      extra: { plan_type: 'chatgpt_team', subscription_title: 'ChatGPT Plus' },
    }
    expect(deriveAccountTier(codex, runtime('x', {
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'PRO', label: 'FREE' },
    }))).toBe('PRO')
    expect(deriveAccountTier(codex, runtime('x', {
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: null, label: 'SELF_SERVE_BUSINESS_PROLITE' },
    }))).toBe('PRO LITE')
    expect(deriveAccountTier(codex, runtime('x', {
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: ' ', label: '' },
    }))).toBe('BUSINESS')
    expect(deriveAccountTier(codex, runtime('x', {
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 0 },
    }))).toBe('BUSINESS')
    expect(deriveAccountTier({ ...codex, extra: { subscription_title: 'ChatGPT Enterprise' } })).toBe('ENTERPRISE')
  })

  it('空值、空白和不支持的渠道归为未知', () => {
    expect(deriveAccountTier(row('a'))).toBeNull()
    expect(deriveAccountTier(row('a'), runtime('a', {
      quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: '  ' },
    }))).toBeNull()
    expect(deriveAccountTier(row('d', 'claude-dario'))).toBeNull()
  })

  it('按当前渠道动态生成带数量的档位选项，全部渠道取并集且未知最后', () => {
    const rows = [row('a1'), row('a2'), row('a3'), row('c', 'cursor')]
    const runtimes = map([
      runtime('a1', { quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'PRO' } }),
      runtime('a2', { quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'ULTRA' } }),
      runtime('c', { quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'PAID' } }),
    ])
    expect(buildTierOptions(rows, runtimes, 'agy')).toEqual([
      { tier: 'PRO', count: 1 }, { tier: 'ULTRA', count: 1 }, { tier: null, count: 1 },
    ])
    expect(buildTierOptions(rows, runtimes, 'all')).toEqual([
      { tier: 'PRO', count: 1 }, { tier: 'ULTRA', count: 1 }, { tier: 'PAID', count: 1 }, { tier: null, count: 1 },
    ])
  })

  it('Codex 兜底档同时用于筛选与选项计数', () => {
    const rows = [
      { ...row('x1', 'codex'), extra: {} },
      { ...row('x2', 'codex'), extra: { plan_type: 'self_serve_business' } },
      { ...row('x3', 'codex'), extra: { subscription_title: 'ChatGPT Plus' } },
    ]
    const runtimes = map([
      runtime('x1', { quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: null, label: 'SELF_SERVE_BUSINESS_PROLITE' } }),
      runtime('x2', { quota: { used: 0, limit: 0, remaining: 0, percent_used: 0 } }),
      runtime('x3', { quota: { used: 0, limit: 0, remaining: 0, percent_used: 0 } }),
    ])
    expect(buildTierOptions(rows, runtimes, 'codex')).toEqual([
      { tier: 'PRO LITE', count: 1 }, { tier: 'BUSINESS', count: 1 }, { tier: 'PLUS', count: 1 },
    ])
    expect(matchesTierFilter(rows[0], runtimes.get('x1'), 'PRO LITE')).toBe(true)
    expect(matchesTierFilter(rows[1], runtimes.get('x2'), 'BUSINESS')).toBe(true)
    expect(matchesTierFilter(rows[2], runtimes.get('x3'), 'PLUS')).toBe(true)
  })

  it('档位筛选对 agy 生效，也支持未知档', () => {
    const pro = runtime('a', { quota: { used: 0, limit: 0, remaining: 0, percent_used: 0, plan_tier: 'pro' } })
    expect(matchesTierFilter(row('a'), pro, 'PRO')).toBe(true)
    expect(matchesTierFilter(row('a'), pro, 'FREE')).toBe(false)
    expect(matchesTierFilter(row('a'), pro, 'unknown')).toBe(false)
    expect(matchesTierFilter(row('a'), undefined, 'unknown')).toBe(true)
  })
})

describe('并发分类', () => {
  it('max>0 且在途达到上限为满载，达到 80% 为偏高', () => {
    expect(deriveConcurrency(row('a'), runtime('a', { available_permits: 0 })).level).toBe('full')
    expect(deriveConcurrency(row('a'), runtime('a', { available_permits: 2 })).level).toBe('high')
    expect(deriveConcurrency(row('a'), runtime('a', { available_permits: 3 })).level).toBe('normal')
  })

  it('在途大于上限是并发异常并保留满载标记', () => {
    const result = deriveConcurrency(row('a'), runtime('a', { available_permits: -1 }))
    expect(result.inFlight).toBe(11)
    expect(result.full).toBe(true)
    expect(result.level).toBe('anomaly')
    expect(result.anomalyReasons).toEqual(['over_limit', 'negative_permits'])
  })

  it('available_permits<0 即使 max=0 也能报异常', () => {
    const result = deriveConcurrency(row('a'), runtime('a', { max_concurrency: 0, available_permits: -1 }))
    expect(result.anomalyReasons).toContain('negative_permits')
  })

  it('禁用、冷却、离线或异常状态仍有在途都是许可未释放异常', () => {
    expect(deriveConcurrency(row('a', 'agy', true), runtime('a', { available_permits: 9 })).anomalyReasons).toContain('unavailable_in_flight')
    expect(deriveConcurrency(row('a'), runtime('a', { ...reason('rate_limited'), available_permits: 9 })).anomalyReasons).toContain('unavailable_in_flight')
    expect(deriveConcurrency(row('a'), runtime('a', { available_permits: 9 }, false)).anomalyReasons).toContain('unavailable_in_flight')
    expect(deriveConcurrency(row('a'), runtime('a', { ...reason('invalid_refresh_token'), available_permits: 9 })).anomalyReasons).toContain('unavailable_in_flight')
  })

  it('满载和偏高只按在线运行态计算', () => {
    const result = deriveConcurrency(row('a'), runtime('a', { available_permits: 0 }, false))
    expect(result.full).toBe(false)
    expect(result.high).toBe(false)
    expect(result.level).toBe('anomaly')
    expect(result.anomalyReasons).toEqual(['unavailable_in_flight'])
  })

  it('probation 单飞在途 1 是正常探测，在途大于 1 才报许可未释放', () => {
    const probing = deriveConcurrency(row('a'), runtime('a', { probation: true, available_permits: 9 }))
    expect(probing.inFlight).toBe(1)
    expect(probing.level).toBe('normal')
    expect(probing.anomalyReasons).toEqual([])
    expect(deriveConcurrency(row('a'), runtime('a', { probation: true, available_permits: 8 })).anomalyReasons).toContain('unavailable_in_flight')
  })

  it('available_permits 缺失时在途未知，不当作空闲或满载', () => {
    const entry = runtime('a')
    delete entry.status.available_permits
    const result = deriveConcurrency(row('a'), entry)
    expect(result.inFlight).toBeNull()
    expect(result.level).toBe('unknown')
    expect(result.full).toBe(false)
    expect(result.high).toBe(false)
    expect(result.anomalyReasons).toEqual([])
  })
})

describe('健康概览', () => {
  it('分别统计异常、冷却、满并发、并发异常和禁用', () => {
    const rows = [row('bad'), row('cool'), row('full'), row('leak', 'agy', true), row('off', 'agy', true)]
    const runtimes = map([
      runtime('bad', reason('invalid_refresh_token')),
      runtime('cool', reason('rate_limited')),
      runtime('full', { available_permits: 0 }),
      runtime('leak', { available_permits: 9 }),
      runtime('off'),
    ])
    expect(countAccountHealth(rows, runtimes)).toEqual({ ok: 1, abnormal: 1, cooling: 1, exhausted: 0, full: 1, concurrency_anomaly: 1, disabled: 2 })
    expect(matchesAccountHealth(rows[3], runtimes.get('leak'), 'concurrency_anomaly')).toBe(true)
    expect(matchesAccountHealth(rows[3], runtimes.get('leak'), 'disabled')).toBe(true)
    expect(matchesAccountHealth(rows[0], runtimes.get('bad'), 'all')).toBe(true)
  })

  it('异常只含需人工处理的状态，额度用完单列，退役归入禁用', () => {
    const rows = [row('invalid'), row('failures'), row('offline'), row('quota'), row('retired', 'agy', true), row('probation')]
    const runtimes = map([
      runtime('invalid', reason('invalid_refresh_token')),
      runtime('failures', reason('too_many_failures')),
      runtime('offline', {}, false),
      runtime('quota', reason('quota_exhausted')),
      runtime('retired', reason('suspended_retired')),
      runtime('probation', { probation: true, available_permits: 9 }),
    ])
    expect(countAccountHealth(rows, runtimes)).toEqual({ ok: 0, abnormal: 3, cooling: 1, exhausted: 1, full: 0, concurrency_anomaly: 0, disabled: 1 })
    expect(matchesAccountHealth(rows[3], runtimes.get('quota'), 'abnormal')).toBe(false)
    expect(matchesAccountHealth(rows[3], runtimes.get('quota'), 'exhausted')).toBe(true)
    expect(matchesAccountHealth(rows[4], runtimes.get('retired'), 'disabled')).toBe(true)
  })

  it.each(['loading', 'error'] as const)('runtimeState=%s 时所有健康计数未知且不计入类别', (runtimeState) => {
    const rows = [row('a')]
    const runtimes = map([runtime('a')])
    expect(countAccountHealth(rows, runtimes, runtimeState)).toEqual({
      ok: null, abnormal: null, cooling: null, exhausted: null, full: null, concurrency_anomaly: null, disabled: null,
    })
    expect(matchesAccountHealth(rows[0], runtimes.get('a'), 'abnormal', runtimeState)).toBe(false)
    expect(matchesAccountHealth(rows[0], runtimes.get('a'), 'full', runtimeState)).toBe(false)
  })

  it('状态与并发标签保留另一维筛选，数字等于叠加点击后的列表数', () => {
    const rows = [row('bad'), row('full'), row('full-bad'), row('idle')]
    const runtimes = map([
      runtime('bad', reason('invalid_refresh_token')),
      runtime('full', { available_permits: 0 }),
      runtime('full-bad', { ...reason('invalid_refresh_token'), available_permits: 0 }),
      runtime('idle'),
    ])
    const counts = countAccountHealth(rows, runtimes, 'ready', { status: 'abnormal', concurrency: 'full' })
    expect(counts.abnormal).toBe(1)
    expect(counts.full).toBe(1)
    expect(counts.ok).toBe(1)
    const clicked = rows.filter((item) =>
      matchesAccountHealth(item, runtimes.get(item.account_id), 'abnormal')
      && matchesAccountHealth(item, runtimes.get(item.account_id), 'full'))
    expect(clicked.map((item) => item.account_id)).toEqual(['full-bad'])
    expect(counts.full).toBe(clicked.length)
  })

  it('每个账号只推导一次状态和并发，不逐标签重复计算', () => {
    const entry = runtime('bad', reason('invalid_refresh_token'))
    let reasonReads = 0
    Object.defineProperty(entry.status, 'reason', {
      configurable: true,
      get: () => { reasonReads += 1; return 'invalid_refresh_token' },
    })
    expect(countAccountHealth([row('bad')], map([entry])).abnormal).toBe(1)
    expect(reasonReads).toBe(1)
  })
})

describe('巡检排序', () => {
  it('问题优先按并发异常>异常>满载>冷却>偏高>正常>禁用', () => {
    const rows = ['normal', 'disabled', 'high', 'cool', 'full', 'bad', 'leak'].map((id) => row(id, 'agy', id === 'disabled'))
    const runtimes = map([
      runtime('normal'),
      runtime('disabled'),
      runtime('high', { available_permits: 2 }),
      runtime('cool', reason('rate_limited')),
      runtime('full', { available_permits: 0 }),
      runtime('bad', reason('invalid_refresh_token')),
      runtime('leak', { available_permits: -1 }),
    ])
    expect(sortAccounts(rows, 'issues_first', undefined, runtimes).map((item) => item.account_id)).toEqual([
      'leak', 'bad', 'full', 'cool', 'high', 'normal', 'disabled',
    ])
  })

  it('问题优先同级先比并发占用，再比当前失败数', () => {
    const rows = [row('low'), row('busy'), row('fail')]
    const runtimes = map([
      runtime('low', { available_permits: 5 }),
      runtime('busy', { available_permits: 1 }),
      runtime('fail', { available_permits: 1, failure_count: 4 }),
    ])
    expect(sortAccounts(rows, 'issues_first', undefined, runtimes).map((item) => item.account_id)).toEqual(['fail', 'busy', 'low'])
  })

  it('并发占用按在途数降序且不修改入参', () => {
    const rows = [row('a'), row('b'), row('c')]
    const runtimes = map([
      runtime('a', { available_permits: 8 }),
      runtime('b', { available_permits: 2 }),
      runtime('c', { available_permits: 5 }),
    ])
    expect(sortAccounts(rows, 'concurrency_desc', undefined, runtimes).map((item) => item.account_id)).toEqual(['b', 'c', 'a'])
    expect(rows.map((item) => item.account_id)).toEqual(['a', 'b', 'c'])
  })
})

describe('手机额度摘要', () => {
  it('agy 按池压缩成 5h/周百分比，并标记任一窗口 >=90%', () => {
    const result = formatAccountQuotaSummary(row('a'), runtime('a', {
      quota: {
        used: 0, limit: 0, remaining: 0, percent_used: 0,
        windows: [
          { label: 'Gemini 5h', percent_used: 17 },
          { label: 'Gemini 周', percent_used: 42 },
          { label: 'Argon 周', percent_used: 10 },
          { label: 'Claude/GPT 5h', percent_used: 0 },
          { label: 'Claude/GPT 周', percent_used: 90 },
        ],
      },
    }))
    expect(result).toEqual({ text: 'Gem 17/42 · Arg 10 · C/G 0/90', warning: true })
  })

  it('积分型显示剩余/上限，离线不伪造额度', () => {
    expect(formatAccountQuotaSummary(row('k', 'kiro'), runtime('k', {
      quota: { used: 250, limit: 1000, remaining: 750, percent_used: 25 },
    })).text).toBe('剩 750/1,000')
    expect(formatAccountQuotaSummary(row('k', 'kiro'), runtime('k', {
      quota: { used: 250, limit: 1000, remaining: 750, percent_used: 25 },
    }, false)).text).toBe('')
  })
})
