// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import type { RefusalItem, RefusalsPage as Data } from '@/features/refusals/types'
import { I18nProvider } from '@/lib/i18n'

import RefusalsPage from './RefusalsPage'

const item: RefusalItem = {
  name: '1796000000000-gemini-4-neon-agy-a.json.gz', ts_ms: 1796000000000, model: 'gemini-4-neon',
  account_id: 'agy-a', end_user: '', key_hash: 'e920e16befe5', conv_key: 'c1', client_message: '拒绝',
  category: 'PROMPT_BLOCKED', messages: 21, tools: 0, system_chars: 398, body_bytes: 1000, has_media: false,
  preview: '继续讲故事', system_fp: 'aa11bb22cc33', client: 'Chatbox', broken: false, kept: true,
  verdict: 'violation', note: '', reviewed_at: 1, key: { label: 'yapi 渠道', group: '', disabled: false },
}
const data: Data = {
  enabled: true, total: 1, page: 1, page_size: 50, items: [item],
  aggregates: {
    by_source: [{ key_hash: 'e920e16befe5', end_user: '', label: 'yapi 渠道', count: 44 }],
    by_system: [{ system_fp: 'aa11bb22cc33', count: 20, convs: 9, sources: 1, client: 'Chatbox', suspect_template: true }],
    by_client: [{ client: 'Chatbox', count: 4, convs: 4 }],
    by_model: [], by_verdict: {},
  },
  stats: { files: 51, kept: 8, kept_max: 2000 },
}
const calls = vi.hoisted(() => ({ filters: [] as unknown[] }))
vi.mock('@/features/refusals/hooks', () => ({
  useRefusals: (filter: unknown) => {
    calls.filters.push(filter)
    return { data, isPending: false, isError: false, error: null, refetch: vi.fn() }
  },
  useRefusalDetail: () => ({ data: undefined, isPending: false, isError: false, error: null }),
  useSaveReview: () => ({ mutate: vi.fn(), isPending: false }),
  useSetKept: () => ({ mutate: vi.fn(), isPending: false }),
  useDisableKey: () => ({ mutate: vi.fn(), isPending: false }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function setWidth(desktop: boolean) {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: desktop, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }),
  })
}

beforeEach(() => {
  calls.filters = []
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
})

function render() {
  act(() => root!.render(<I18nProvider><RefusalsPage /></I18nProvider>))
}

describe('拦截审核页', () => {
  it('桌面:表格、结论与保留徽标、聚合卡疑似模板', () => {
    setWidth(true)
    render()
    const text = container!.textContent!
    expect(container!.querySelector('table')).not.toBeNull()
    expect(text).toContain('违规')
    expect(text).toContain('长期保留')
    expect(text).toContain('疑似客户端模板')
    expect(text).toContain('共 51 份 · 长期保留 8/2000')
    expect(text).toContain('Chatbox · 4 次 · 4 个会话')
  })

  it('手机:卡片而非表格', () => {
    setWidth(false)
    render()
    expect(container!.querySelector('table')).toBeNull()
    expect(container!.textContent).toContain('gemini-4-neon')
  })

  it('点聚合卡按系统提示筛选,出现可清除的筛选条', () => {
    setWidth(true)
    render()
    const btn = [...container!.querySelectorAll('button')].find((b) => b.textContent?.includes('aa11bb22cc33'))!
    act(() => btn.click())
    const last = calls.filters.at(-1) as { facets: Record<string, string> }
    expect(last.facets).toEqual({ sysfp: 'aa11bb22cc33' })
    expect(container!.textContent).toContain('清除筛选')
  })
})
