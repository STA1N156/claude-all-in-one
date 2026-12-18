// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'

import {
  GOOGLE_PLAN_MONTHLY_WINDOW_SECS,
  MAX_WINDOW_LOOKBACK_SECS,
  googlePlanMonthlyCostKey,
  planWindowCosts,
} from '@/features/accounts/window-cost'
import type { WindowCost, WindowCostRequest } from './types'
import {
  ACCOUNT_IDS_CHUNK_SIZE,
  WINDOW_COST_CHUNK_SIZE,
  fetchAccountCreditTotals,
  fetchWindowCosts,
} from './api'
import { useWindowCosts } from './hooks'

const apiMock = vi.hoisted(() => ({
  get: vi.fn(),
  post: vi.fn(),
}))

vi.mock('@/lib/api', () => ({
  api: {
    get: (...args: unknown[]) => apiMock.get(...args),
    post: (...args: unknown[]) => apiMock.post(...args),
  },
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  apiMock.get.mockReset()
  apiMock.post.mockReset()
  vi.useRealTimers()
})

const makeCost = (requests: number): WindowCost => ({
  requests,
  input_tokens: 0,
  output_tokens: 0,
  cache_read_tokens: 0,
  real_cache_read_tokens: 0,
  cost_real_usd: requests,
  cost_billed_usd: requests,
  unpriced_requests: 0,
})

describe('M6.8 window-cost 分片与 >24h 新鲜 since 刷新', () => {
  it('fetchWindowCosts 超过 WINDOW_COST_CHUNK_SIZE (500) 时按 500 分片并保持返回顺序', async () => {
    const total = WINDOW_COST_CHUNK_SIZE * 2 + 123
    const items: WindowCostRequest[] = Array.from({ length: total }, (_, i) => ({
      account_id: `acct-${i}`,
      lane: 'google-plan',
      since: 1_800_000_000,
      include: [],
      exclude: [],
      include_models: true,
    }))
    let offset = 0
    apiMock.post.mockImplementation(async (_path: string, chunk: WindowCostRequest[]) => {
      const start = offset
      offset += chunk.length
      return { data: chunk.map((_, idx) => makeCost(start + idx)) }
    })

    const result = await fetchWindowCosts(items)
    expect(apiMock.post).toHaveBeenCalledTimes(3)
    expect((apiMock.post.mock.calls[0][1] as WindowCostRequest[]).length).toBe(WINDOW_COST_CHUNK_SIZE)
    expect((apiMock.post.mock.calls[1][1] as WindowCostRequest[]).length).toBe(WINDOW_COST_CHUNK_SIZE)
    expect((apiMock.post.mock.calls[2][1] as WindowCostRequest[]).length).toBe(123)
    expect(result).toHaveLength(total)
    expect(result[0].requests).toBe(0)
    expect(result[500].requests).toBe(500)
    expect(result[total - 1].requests).toBe(total - 1)
  })

  it('fetchAccountCreditTotals 超过 ACCOUNT_IDS_CHUNK_SIZE (200) 时分片查询并合并结果', async () => {
    const ids = Array.from({ length: ACCOUNT_IDS_CHUNK_SIZE + 35 }, (_, i) => `kiro-${i}`)
    apiMock.get.mockImplementation(async (_path: string, opts: { params: { ids: string } }) => ({
      data: opts.params.ids.split(',').map((id) => ({
        account_id: id,
        requests: 1,
        success_requests: 1,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        metering_credit: 1,
        last_used_at: 1,
        provider: 'kiro',
        group_name: 'K',
        disabled: false,
        subscription_title: null,
      })),
    }))

    const rows = await fetchAccountCreditTotals(ids)
    expect(apiMock.get).toHaveBeenCalledTimes(2)
    expect(rows).toHaveLength(ACCOUNT_IDS_CHUNK_SIZE + 35)
    expect(rows[0].account_id).toBe('kiro-0')
    expect(rows[rows.length - 1].account_id).toBe(`kiro-${ACCOUNT_IDS_CHUNK_SIZE + 34}`)
  })

  it('useWindowCosts 在页面打开 26 小时后重拉时重算新鲜 30d since，绝不触发后端 31 天上限 400', async () => {
    const baseMs = 1_800_000_000_000
    vi.useFakeTimers()
    vi.setSystemTime(baseMs)

    const accounts = [{ accountId: 'gp-stay-open', provider: 'google-plan', windows: [] }]
    const initialPlan = planWindowCosts(accounts, Math.floor(baseMs / 1000))
    apiMock.post.mockResolvedValue({ data: [makeCost(7)] })

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    let refetchFn: (() => Promise<unknown>) | undefined

    function Harness() {
      const q = useWindowCosts(
        initialPlan.keys,
        initialPlan.requests,
        (nowSec) => planWindowCosts(accounts, nowSec),
      )
      refetchFn = q.refetch
      return <div data-val={q.data?.get(googlePlanMonthlyCostKey('gp-stay-open'))?.requests ?? ''} />
    }

    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

    await act(async () => {
      root!.render(
        <QueryClientProvider client={qc}>
          <Harness />
        </QueryClientProvider>,
      )
      await Promise.resolve()
    })

    expect(apiMock.post).toHaveBeenCalledTimes(1)
    const firstItems = apiMock.post.mock.calls[0][1] as WindowCostRequest[]
    const firstSince = firstItems[0].since

    // 模拟页面停留在后台 26 小时（超过 31d - 30d = 24h 缓冲）
    const laterMs = baseMs + 26 * 3600 * 1000
    vi.setSystemTime(laterMs)
    const laterSec = Math.floor(laterMs / 1000)
    // 确认旧 since 若直接发送必然越过 31 天上限
    expect(firstSince).toBeLessThan(laterSec - MAX_WINDOW_LOOKBACK_SECS)

    await act(async () => {
      await refetchFn?.()
    })

    expect(apiMock.post).toHaveBeenCalledTimes(2)
    const secondItems = apiMock.post.mock.calls[1][1] as WindowCostRequest[]
    const expectedFreshSince = Math.floor((laterSec - GOOGLE_PLAN_MONTHLY_WINDOW_SECS) / 60) * 60
    expect(secondItems[0].since).toBe(expectedFreshSince)
    expect(secondItems[0].since).toBeGreaterThan(laterSec - MAX_WINDOW_LOOKBACK_SECS)
  })
})
