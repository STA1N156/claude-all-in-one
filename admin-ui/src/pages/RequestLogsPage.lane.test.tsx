// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import type { LogsFilter, LogsPage, RequestLogDetail, RequestLogRow } from '@/features/logs/types'
import { I18nProvider } from '@/lib/i18n'

import RequestLogsPage from './RequestLogsPage'

const rows: RequestLogRow[] = [
  {
    id: 101,
    created_at: 1_794_700_000,
    client_key_id: 'key-1',
    lane: 'google-plan',
    account_id: 'gp-acct-1',
    model: 'gemini-3-pro',
    stream: true,
    success: true,
    status_code: 200,
    error_kind: null,
    duration_ms: 1200,
    ttfb_ms: 300,
    input_tokens: 1000,
    output_tokens: 200,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    reported_tokens: 0,
    real_cache_read_tokens: 0,
    metering_credit: 0,
  },
  {
    id: 102,
    created_at: 1_794_699_900,
    client_key_id: 'key-1',
    lane: 'agy',
    account_id: 'agy-acct-1',
    model: 'claude-sonnet-4-6',
    stream: false,
    success: true,
    status_code: 200,
    error_kind: null,
    duration_ms: 900,
    ttfb_ms: 200,
    input_tokens: 800,
    output_tokens: 150,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    reported_tokens: 0,
    real_cache_read_tokens: 0,
    metering_credit: 0,
  },
  {
    id: 103,
    created_at: 1_794_699_800,
    client_key_id: 'key-1',
    lane: '',
    account_id: 'legacy-acct',
    model: 'claude-sonnet-4-6',
    stream: false,
    success: true,
    status_code: 200,
    error_kind: null,
    duration_ms: 800,
    ttfb_ms: null,
    input_tokens: 500,
    output_tokens: 100,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    reported_tokens: 0,
    real_cache_read_tokens: 0,
    metering_credit: 0,
  },
  {
    id: 104,
    created_at: 1_794_699_700,
    client_key_id: 'key-1',
    lane: 'codex',
    service_tier: 'priority',
    account_id: 'codex-acct-1',
    model: 'gpt-6.3-astra',
    stream: true,
    success: true,
    status_code: 200,
    error_kind: null,
    duration_ms: 1500,
    ttfb_ms: 250,
    input_tokens: 1200,
    output_tokens: 300,
    cache_read_tokens: 600,
    cache_creation_tokens: 0,
    reported_tokens: 1500,
    real_cache_read_tokens: 600,
    metering_credit: 0,
  },
  {
    id: 105,
    created_at: 1_794_699_600,
    client_key_id: 'key-1',
    lane: 'kilo',
    account_id: 'kilo-acct-1',
    model: 'gpt-6.3-astra',
    stream: true,
    success: true,
    status_code: 200,
    error_kind: null,
    duration_ms: 1600,
    ttfb_ms: 260,
    input_tokens: 105_000,
    output_tokens: 400,
    cache_read_tokens: 50_000,
    cache_creation_tokens: 0,
    reported_tokens: 105_000,
    real_cache_read_tokens: 50_000,
    metering_credit: 0,
  },
]

const pageData: LogsPage = {
  items: rows,
  total: rows.length,
  page: 1,
  page_size: 50,
}

const detailById: Record<number, RequestLogDetail> = {
  101: {
    ...rows[0],
    // #5 起详情默认只带体积元数据,正文按需经 `/payload/{kind}` 拉取(空报文不发请求)。
    payloads: {
      client: { bytes: 0, stored_bytes: 0 },
      kiro: { bytes: 0, stored_bytes: 0 },
      response: { bytes: 0, stored_bytes: 0 },
    },
    blobs: [],
  },
  104: {
    ...rows[3],
    payloads: {
      client: { bytes: 64, stored_bytes: 64 },
      kiro: { bytes: 64, stored_bytes: 64 },
      response: { bytes: 64, stored_bytes: 64 },
    },
    inlinePayloads: {
      client: JSON.stringify({ model: 'gpt-6.3-astra', input: 'hello codex' }),
      kiro: JSON.stringify({ type: 'response.create', model: 'gpt-6.3-astra', input: { count: 1, types: ['message'] } }),
      response: JSON.stringify({
        type: 'response.completed',
        response: {
          status: 'completed',
          model: 'gpt-6.3-astra',
          output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'hi from astra' }] }],
        },
      }),
    },
    blobs: [],
  },
  105: {
    ...rows[4],
    payloads: {
      client: { bytes: 64, stored_bytes: 64 },
      kiro: { bytes: 64, stored_bytes: 64 },
      response: { bytes: 64, stored_bytes: 64 },
    },
    inlinePayloads: {
      client: JSON.stringify({ model: 'gpt-6.3-astra', input: 'hello kilo' }),
      kiro: JSON.stringify({ model: 'openai/gpt-6.3-astra', input: [{ role: 'user', content: 'hello kilo' }] }),
      response: JSON.stringify({ type: 'response.completed' }),
    },
    blobs: [],
  },
}

const calls = vi.hoisted(() => ({
  filters: [] as LogsFilter[],
  pages: [] as number[],
  detailError: null as Error | null,
}))

vi.mock('@/features/logs/hooks', () => ({
  useLogs: (filter: LogsFilter, page: number) => {
    calls.filters.push(filter)
    calls.pages.push(page)
    return { data: pageData, isPending: false, isError: false, error: null, refetch: vi.fn() }
  },
  useLogDetail: (id: number | null) => ({
    data: id !== null && !calls.detailError ? detailById[id] : undefined,
    isPending: false,
    isError: id !== null && calls.detailError !== null,
    error: id !== null ? calls.detailError : null,
    refetch: vi.fn(),
  }),
  useLogPayload: () => ({ data: undefined, isPending: false, isError: false, error: null, refetch: vi.fn() }),
  useLogBlob: () => ({ data: undefined, isPending: false, isError: false, error: null }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function setWidth(desktop: boolean) {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: desktop,
      media: query,
      onchange: null,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
      dispatchEvent: () => false,
    }),
  })
}

beforeEach(() => {
  calls.filters = []
  calls.pages = []
  calls.detailError = null
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
})

function render() {
  act(() => root!.render(<I18nProvider><RequestLogsPage /></I18nProvider>))
}

describe('RequestLogsPage lane badge & filter', () => {
  it('renders Ultra 3P and AGY lane badges in desktop table and omits badge for legacy rows', () => {
    setWidth(true)
    render()

    const badges = [...container!.querySelectorAll('[data-log-lane]')]
    expect(badges.map((el) => [el.getAttribute('data-log-lane'), el.textContent])).toEqual([
      ['google-plan', 'Ultra 3P'],
      ['agy', 'AGY'],
      ['codex', 'Codex'],
      ['kilo', 'Kilo'],
    ])
    expect(container!.textContent).toContain('legacy-acct')
    const codexTr = [...container!.querySelectorAll<HTMLTableRowElement>('tbody tr')].find((tr) =>
      tr.textContent?.includes('codex-acct-1'),
    )!
    expect(codexTr.textContent).toContain('/v1/responses · 流式')
    expect(codexTr.textContent).not.toContain('/v1/messages')
    expect(codexTr.querySelector('[data-log-service-tier="priority"]')?.textContent).toBe('Fast 2x')
    const agyTr = [...container!.querySelectorAll<HTMLTableRowElement>('tbody tr')].find((tr) =>
      tr.textContent?.includes('agy-acct-1'),
    )!
    expect(agyTr.textContent).toContain('/v1/messages')
    expect(agyTr.querySelector('[data-log-service-tier]')).toBeNull()
  })

  it('renders lane badges in mobile cards', () => {
    setWidth(false)
    render()

    expect(container!.querySelector('table')).toBeNull()
    const badges = [...container!.querySelectorAll('[data-log-lane]')]
    expect(badges.map((el) => [el.getAttribute('data-log-lane'), el.textContent])).toEqual([
      ['google-plan', 'Ultra 3P'],
      ['agy', 'AGY'],
      ['codex', 'Codex'],
      ['kilo', 'Kilo'],
    ])
  })

  it('renders Codex detail modal with Codex upstream label and formatted Responses payloads', () => {
    setWidth(true)
    render()

    const rowEl = [...container!.querySelectorAll<HTMLTableRowElement>('tbody tr')].find((tr) =>
      tr.textContent?.includes('codex-acct-1'),
    )!
    act(() => rowEl.click())

    const dialog = document.body.querySelector('[role="dialog"]') ?? container!
    expect(dialog.textContent).toContain('发 Codex 前报文')
    expect(dialog.textContent).not.toContain('发 Kiro 前报文')
    expect(dialog.textContent).toContain('hello codex')
    expect(dialog.textContent).toContain('input 共 1 项（message×1）')
    expect(dialog.textContent).toContain('hi from astra')
  })

  it('renders lane badge next to account_id inside log detail modal', () => {
    setWidth(true)
    render()

    const rowEl = [...container!.querySelectorAll<HTMLTableRowElement>('tbody tr')].find((tr) => tr.textContent?.includes('gp-acct-1'))!
    act(() => rowEl.click())

    const dialog = document.body.querySelector('[role="dialog"]') ?? container!
    const detailBadge = dialog.querySelector('[data-log-lane="google-plan"]')
    expect(detailBadge).not.toBeNull()
    expect(detailBadge?.textContent).toBe('Ultra 3P')
    expect(dialog.textContent).toContain('gp-acct-1')
  })

  it('updates lane query filter when lane select changes', () => {
    setWidth(true)
    render()

    const select = container!.querySelector<HTMLSelectElement>('select[aria-label="通道筛选"]')!
    expect(select).not.toBeNull()
    expect(calls.filters.at(-1)?.lane).toBeUndefined()

    act(() => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!
      setter.call(select, 'google-plan')
      select.dispatchEvent(new Event('change', { bubbles: true }))
    })

    expect(calls.filters.at(-1)?.lane).toBe('google-plan')

    act(() => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!
      setter.call(select, '')
      select.dispatchEvent(new Event('change', { bubbles: true }))
    })

    expect(calls.filters.at(-1)?.lane).toBeUndefined()
  })

  it('includes cursor option in lane select and renders ErrorNote when log detail errors (404)', () => {
    setWidth(true)
    render()

    const select = container!.querySelector<HTMLSelectElement>('select[aria-label="通道筛选"]')!
    const values = [...select.options].map((o) => o.value)
    expect(values).toContain('cursor')
    expect(values).toContain('kilo')

    const kiloTr = [...container!.querySelectorAll<HTMLTableRowElement>('tbody tr')].find((tr) =>
      tr.textContent?.includes('kilo-acct-1'),
    )!
    expect(kiloTr.textContent).toContain('/v1/responses · 流式')
    expect(kiloTr.textContent).toContain('10.0%')
    act(() => kiloTr.click())
    const kiloDialog = document.body.querySelector('[role="dialog"]') ?? container!
    expect(kiloDialog.textContent).toContain('发 Kilo 前报文')
    expect(kiloDialog.textContent).not.toContain('发 Kiro 前报文')
    const closeBtn = kiloDialog.querySelector<HTMLButtonElement>('button[aria-label]')
    if (closeBtn) act(() => closeBtn.click())

    act(() => {
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!
      setter.call(select, 'cursor')
      select.dispatchEvent(new Event('change', { bubbles: true }))
    })
    expect(calls.filters.at(-1)?.lane).toBe('cursor')
    expect(calls.pages.at(-1)).toBe(1)

    // Evicted 404 log detail shows ErrorNote instead of infinite Skeleton
    calls.detailError = new Error('Log entry not found (404)')
    const rowEl = [...container!.querySelectorAll<HTMLTableRowElement>('tbody tr')][0]!
    act(() => rowEl.click())
    const dialog = document.body.querySelector('[role="dialog"]') ?? container!
    expect(dialog.textContent).toContain('Log entry not found (404)')
  })
})
