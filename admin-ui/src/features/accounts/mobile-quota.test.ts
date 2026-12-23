import { describe, expect, it } from 'vitest'

import type { AccountQuota, AccountRow, QuotaWindow } from './types'
import {
  collectMobilePoolNames,
  formatMobileQuotaPercent,
  groupMobileQuotaPools,
  isAuthLifetimeWindow,
  mobileCreditDisplay,
  mobilePoolGridStyle,
  mobileQuotaBarWidth,
  normalizeMobileQuotaPercent,
  shouldShowMobilePoolHeader,
  splitWindowLabel,
} from './mobile-quota'

const win = (label: string, percentUsed = 0): QuotaWindow => ({ label, percent_used: percentUsed })
const row = (provider: string): AccountRow => ({
  account_id: `${provider}-1`, group_name: '', provider, max_concurrency: 1,
  priority: 100, disabled: false, extra: {}, created_at: 1,
})

describe('手机额度窗口分池与槽位', () => {
  it('agy 四窗口按标签动态分池，缺 5h 的池保留下方周槽', () => {
    const pools = groupMobileQuotaPools([
      win('Gemini 5h', 16), win('Gemini 周', 48),
      win('Argon 周', 4), win('Claude/GPT 5h'), win('Claude/GPT 周'),
    ], 'Antigravity')
    expect(pools.map((pool) => pool.name)).toEqual(['Gemini', 'Argon', 'Claude/GPT'])
    expect(pools[0].fiveHour?.percent_used).toBe(16)
    expect(pools[0].weekly?.percent_used).toBe(48)
    expect(pools[1].fiveHour).toBeUndefined()
    expect(pools[1].weekly?.percent_used).toBe(4)
    expect(pools[2].fiveHour).toBeDefined()
  })

  it('agy 五窗口同样只生成三个池，不为 Argon 增加 5h', () => {
    const pools = groupMobileQuotaPools([
      win('Gemini 5h'), win('Gemini 周'), win('Argon 周'),
      win('Claude/GPT 5h'), win('Claude/GPT 周'),
    ], 'Antigravity')
    expect(pools).toHaveLength(3)
    expect(Object.keys(pools[1])).toEqual(['name', 'weekly'])
  })

  it('codex 7d 进入周槽，纯 5h/7d 标签使用提供方作池名', () => {
    expect(splitWindowLabel('Codex 7d')).toEqual({ poolName: 'Codex', slot: 'weekly' })
    const pools = groupMobileQuotaPools([win('5h', 12), win('7d', 34)], 'Codex')
    expect(pools).toHaveLength(1)
    expect(pools[0].name).toBe('Codex')
    expect(pools[0].fiveHour?.percent_used).toBe(12)
    expect(pools[0].weekly?.percent_used).toBe(34)
  })

  it('同池同槽有多个窗口时保留用量最高的窗口', () => {
    const pools = groupMobileQuotaPools([
      win('Gemini 周', 24), win('Gemini 5h', 18), win('Gemini 周', 87), win('Gemini 周', 45),
    ], 'Antigravity')
    expect(pools).toHaveLength(1)
    expect(pools[0].fiveHour?.percent_used).toBe(18)
    expect(pools[0].weekly).toEqual(win('Gemini 周', 87))
  })

  it('比较重复窗口时负数按 0、NaN 不超过已知用量', () => {
    expect(normalizeMobileQuotaPercent(groupMobileQuotaPools([win('Gemini 周', -4), win('Gemini 周', 0)], 'Antigravity')[0].weekly!.percent_used)).toBe(0)
    expect(groupMobileQuotaPools([win('Gemini 周', Number.NaN), win('Gemini 周', 3)], 'Antigravity')[0].weekly?.percent_used).toBe(3)
  })

  it('首个账号缺池时按最完整账号保留池列顺序', () => {
    const sparse = row('agy')
    const complete = { ...row('agy'), account_id: 'agy-2' }
    const runtime = new Map([
      [sparse.account_id, { online: true, status: { quota: { windows: [win('Gemini 5h'), win('Claude/GPT 周')] } } } as never],
      [complete.account_id, { online: true, status: { quota: { windows: [win('Gemini 5h'), win('Argon 周'), win('Claude/GPT 周')] } } } as never],
    ])
    expect(collectMobilePoolNames([sparse, complete], runtime)).toEqual(['Gemini', 'Argon', 'Claude/GPT'])
    expect(collectMobilePoolNames([], new Map())).toEqual([])
  })

  it('只有周窗口的池没有 5h 槽，收集池名时不写死名称', () => {
    const pools = groupMobileQuotaPools([win('New Model weekly', 61)], 'Other')
    expect(pools).toEqual([{ name: 'New Model', weekly: win('New Model weekly', 61) }])
    const account = row('other')
    const runtime = new Map([[account.account_id, {
      online: true,
      status: { quota: { windows: [win('New Model 周')] } },
    } as never]])
    expect(collectMobilePoolNames([account], runtime)).toEqual(['New Model'])
  })

  it('前导 7d 标签（如 google-plan 的「7d 授权寿命」）正确归入周槽，不再退化成 —', () => {
    expect(splitWindowLabel('7d 授权寿命')).toEqual({ poolName: '授权寿命', slot: 'weekly' })
    expect(splitWindowLabel('7d: 授权寿命')).toEqual({ poolName: '授权寿命', slot: 'weekly' })
    expect(splitWindowLabel('7d Fable')).toEqual({ poolName: 'Fable', slot: 'weekly' })
    expect(splitWindowLabel('5h Burst')).toEqual({ poolName: 'Burst', slot: 'fiveHour' })

    const authWin: QuotaWindow = { label: '7d 授权寿命', percent_used: 43.2, reset_at: 1_800_000_000 }
    const pools = groupMobileQuotaPools([authWin], 'Ultra 3P')
    expect(pools).toEqual([{ name: '授权寿命', weekly: authWin }])

    const gp = row('google-plan')
    const runtime = new Map([[gp.account_id, {
      online: true,
      status: { quota: { windows: [authWin] } },
    } as never]])
    expect(collectMobilePoolNames([gp], runtime)).toEqual(['授权寿命'])
    expect(shouldShowMobilePoolHeader('google-plan', [gp])).toBe(true)
    expect(isAuthLifetimeWindow('google-plan', authWin)).toBe(true)
    expect(isAuthLifetimeWindow('agy', win('Gemini 周'))).toBe(false)

    const kiloWin: QuotaWindow = { label: '30d_auth', percent_used: 15, reset_at: 1_802_000_000 }
    expect(splitWindowLabel('30d_auth')).toEqual({ poolName: '30d Auth', slot: 'weekly' })
    expect(groupMobileQuotaPools([kiloWin], 'Kilo')).toEqual([{ name: '30d Auth', weekly: kiloWin }])
    expect(isAuthLifetimeWindow('kilo', kiloWin)).toBe(true)
    expect(shouldShowMobilePoolHeader('kilo', [row('kilo')])).toBe(true)

    // P1-6 回归：Kilo worker 离线时 collectMobilePoolNames 仍能基于 kilo_auth_issued_at 推导 30d Auth
    const offlineKilo: AccountRow = {
      ...row('kilo'),
      kilo_auth_issued_at: '2026-12-21T00:00:00Z',
    }
    expect(collectMobilePoolNames([offlineKilo], new Map())).toEqual(['30d Auth'])
    const onlineCodex = row('codex')
    const mixedRuntime = new Map([
      [
        onlineCodex.account_id,
        {
          online: true,
          status: { quota: { windows: [win('5h', 10), win('7d', 20)] } },
        } as never,
      ],
    ])
    expect(collectMobilePoolNames([onlineCodex, offlineKilo], mixedRuntime)).toEqual([
      'Codex',
      '30d Auth',
    ])
  })
})

describe('手机积分格', () => {
  it('kiro 显示积分，cursor 显示美元单位', () => {
    const quota = { used: 2.2, remaining: 47.8, limit: 50, percent_used: 4.4 } as AccountQuota
    expect(mobileCreditDisplay('kiro', quota)).toEqual({ usedPercent: 4.4, remaining: '47.80', limit: '50' })
    expect(mobileCreditDisplay('cursor', quota)).toEqual({ usedPercent: 4.4, remaining: '$47.80', limit: '$50' })
  })
})

describe('手机异常百分比与共享池网格', () => {
  it.each([
    [Number.NaN, null, '—', 0],
    [-12, 0, '0%', 2],
    [0, 0, '0%', 2],
    [59.6, 59.6, '60%', 59.6],
    [100, 100, '100%', 100],
    [123.6, 123.6, '124%', 100],
  ])('percent_used=%s 的显示和条宽正确', (value, normalized, text, width) => {
    expect(normalizeMobileQuotaPercent(value)).toBe(normalized)
    expect(formatMobileQuotaPercent(value)).toBe(text)
    expect(mobileQuotaBarWidth(value)).toBe(width)
  })

  it('表头和行可由同一个池数得到相同网格定义', () => {
    expect(mobilePoolGridStyle(3)).toEqual({ gridTemplateColumns: 'repeat(3, minmax(0, 1fr))' })
  })
})

describe('手机池名表头条件', () => {
  it('明确筛选且列表只有一个窗口型提供方时显示', () => {
    expect(shouldShowMobilePoolHeader('agy', [row('agy'), row('agy')])).toBe(true)
    expect(shouldShowMobilePoolHeader('codex', [row('codex')])).toBe(true)
  })

  it('全部提供方、混合提供方、积分型或空列表不显示', () => {
    expect(shouldShowMobilePoolHeader('all', [row('agy')])).toBe(false)
    expect(shouldShowMobilePoolHeader('agy', [row('agy'), row('codex')])).toBe(false)
    expect(shouldShowMobilePoolHeader('kiro', [row('kiro')])).toBe(false)
    expect(shouldShowMobilePoolHeader('agy', [])).toBe(false)
  })
})
