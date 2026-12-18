import { afterEach, describe, expect, it, vi } from 'vitest'

import { api } from '@/lib/api'

import { fetchLogs } from './api'

afterEach(() => {
  vi.restoreAllMocks()
})

describe('fetchLogs', () => {
  it('passes lane query param when filter.lane is set', async () => {
    const getSpy = vi.spyOn(api, 'get').mockResolvedValue({
      data: { items: [], total: 0, page: 1, page_size: 50 },
    })

    await fetchLogs({ success: 'all', timeRange: 7, lane: 'google-plan' }, 1)

    expect(getSpy).toHaveBeenCalledWith('/logs', {
      params: { days: 7, lane: 'google-plan', page: 1, page_size: 50 },
    })
  })

  it('omits lane query param when filter.lane is empty or undefined', async () => {
    const getSpy = vi.spyOn(api, 'get').mockResolvedValue({
      data: { items: [], total: 0, page: 1, page_size: 50 },
    })

    await fetchLogs({ success: 'ok', timeRange: 'all', lane: '' }, 2)

    expect(getSpy).toHaveBeenCalledWith('/logs', {
      params: { all: true, success: true, page: 2, page_size: 50 },
    })
  })
})
