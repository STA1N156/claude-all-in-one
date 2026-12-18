// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import RequestLogsPage from './RequestLogsPage'

const apiGetMock = vi.fn()
vi.mock('@/lib/api', async (orig) => ({
  ...(await orig<typeof import('@/lib/api')>()),
  api: {
    get: (...args: unknown[]) => apiGetMock(...args),
  },
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function setDesktopWidth() {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: true,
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

const sampleRow = {
  id: 42,
  created_at: 1700000000,
  client_key_id: 'k1',
  account_id: 'acc-legacy',
  model: 'claude-opus-5-5',
  stream: true,
  success: false,
  status_code: 400,
  error_kind: 'ContentFiltered',
  duration_ms: 250,
  ttfb_ms: 80,
  input_tokens: 100,
  output_tokens: 0,
  cache_read_tokens: 0,
  cache_creation_tokens: 0,
  reported_tokens: 100,
  real_cache_read_tokens: 0,
  metering_credit: 0,
}

const PNG = 'iVBORw0KGgo' + 'A'.repeat(300)

async function waitFor(predicate: () => boolean, timeoutMs = 2000): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error('waitFor timed out')
    }
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10))
    })
  }
}

function renderPage() {
  const qc = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  act(() =>
    root!.render(
      <QueryClientProvider client={qc}>
        <I18nProvider>
          <RequestLogsPage />
        </I18nProvider>
      </QueryClientProvider>,
    ),
  )
}

beforeEach(() => {
  setDesktopWidth()
  apiGetMock.mockReset()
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
})

describe('请求日志页详情弹窗', () => {
  it('旧后端忽略 ?meta=true 返回完整正文与内联媒体时正常展示且不请求新按需接口', async () => {
    const legacyDetail = {
      ...sampleRow,
      client_payload: JSON.stringify({
        model: 'claude-opus-5-5',
        messages: [
          {
            role: 'user',
            content: [
              { type: 'text', text: '旧后端用户问题' },
              { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'blob:h-legacy' } },
            ],
          },
        ],
      }),
      kiro_payload: JSON.stringify({
        conversationState: {
          currentMessage: { userInputMessage: { content: 'legacy upstream payload' } },
        },
      }),
      response_payload: JSON.stringify({
        type: 'error',
        error: { message: 'legacy blocked reason' },
      }),
      blobs: [{ hash: 'h-legacy', media_type: 'image/png', bytes: PNG.length, data: PNG }],
    }

    apiGetMock.mockImplementation((url: string) => {
      if (url === '/logs') {
        return Promise.resolve({
          data: { items: [sampleRow], total: 1, page: 1, page_size: 50 },
        })
      }
      if (url === '/logs/42') {
        return Promise.resolve({ data: legacyDetail })
      }
      return Promise.reject(new Error(`unexpected url: ${url}`))
    })

    renderPage()
    await waitFor(() => (container!.textContent ?? '').includes('acc-legacy'))

    const row = Array.from(container!.querySelectorAll('tbody tr')).find((tr) =>
      tr.textContent?.includes('acc-legacy'),
    ) as HTMLTableRowElement | undefined
    expect(row).toBeDefined()
    act(() => row!.click())
    await waitFor(() => (document.body.textContent ?? '').includes('legacy blocked reason'))

    const modalText = document.body.textContent ?? ''
    expect(modalText).toContain('legacy blocked reason')
    expect(modalText).toContain('旧后端用户问题')
    expect(modalText).toContain('legacy upstream payload')
    expect(document.body.innerHTML).toContain(`data:image/png;base64,${PNG}`)

    const calledUrls = apiGetMock.mock.calls.map((c) => c[0])
    expect(calledUrls).toEqual(['/logs', '/logs/42'])
  })

  it('详情元数据加载失败时展示错误与重试按钮而非永久骨架屏', async () => {
    let detailAttempts = 0
    apiGetMock.mockImplementation((url: string) => {
      if (url === '/logs') {
        return Promise.resolve({
          data: { items: [sampleRow], total: 1, page: 1, page_size: 50 },
        })
      }
      if (url === '/logs/42') {
        detailAttempts += 1
        if (detailAttempts === 1) {
          return Promise.reject(new Error('请求日志不存在'))
        }
        return Promise.resolve({
          data: {
            ...sampleRow,
            payloads: {
              client: { bytes: 0, stored_bytes: 0 },
              kiro: { bytes: 0, stored_bytes: 0 },
              response: { bytes: 0, stored_bytes: 0 },
            },
            blobs: [],
          },
        })
      }
      return Promise.reject(new Error(`unexpected url: ${url}`))
    })

    renderPage()
    await waitFor(() => (container!.textContent ?? '').includes('acc-legacy'))

    const row = Array.from(container!.querySelectorAll('tbody tr')).find((tr) =>
      tr.textContent?.includes('acc-legacy'),
    ) as HTMLTableRowElement | undefined
    expect(row).toBeDefined()
    act(() => row!.click())
    await waitFor(() => (document.body.textContent ?? '').includes('请求日志不存在'))

    expect(document.body.textContent).toContain('请求日志不存在')
    const retryBtn = Array.from(document.body.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('重新加载'),
    )
    expect(retryBtn).toBeDefined()

    act(() => retryBtn!.click())
    await waitFor(() => detailAttempts === 2 && !(document.body.textContent ?? '').includes('请求日志不存在'))

    expect(detailAttempts).toBe(2)
    expect(document.body.textContent).toContain('acc-legacy')
    expect(document.body.textContent).not.toContain('请求日志不存在')
  })
})
