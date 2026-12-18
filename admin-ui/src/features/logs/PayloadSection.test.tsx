// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'
import { queryKeys } from '@/lib/query-keys'

import { normalizeLogDetail } from './api'
import { AUTO_LOAD_PAYLOAD_BYTES, ClassifierBanner, PayloadSection } from './PayloadSection'
import type { LogBlob } from './types'

const fetchLogPayloadMock = vi.fn()
const fetchLogBlobMock = vi.fn()
vi.mock('./api', async (orig) => ({
  ...(await orig<typeof import('./api')>()),
  fetchLogPayload: (...args: unknown[]) => fetchLogPayloadMock(...args),
  fetchLogBlob: (...args: unknown[]) => fetchLogBlobMock(...args),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null
afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  fetchLogPayloadMock.mockReset()
  fetchLogBlobMock.mockReset()
})

const LOG_ID = 7
const PNG = 'iVBORw0KGgo' + 'A'.repeat(300)
const blob: LogBlob = { hash: 'h1', media_type: 'image/png', bytes: PNG.length }
const clientBody = JSON.stringify({
  model: 'claude-opus-5-5',
  messages: [
    {
      role: 'user',
      content: [
        { type: 'text', text: 'hello from log' },
        { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'blob:h1' } },
      ],
    },
  ],
})

function render(node: ReactNode, seed?: (qc: QueryClient) => void): string {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  seed?.(qc)
  return renderToStaticMarkup(
    <QueryClientProvider client={qc}>
      <I18nProvider>{node}</I18nProvider>
    </QueryClientProvider>,
  )
}

const size = (bytes: number) => ({ bytes, stored_bytes: Math.ceil(bytes / 8) })

describe('请求日志报文按需加载', () => {
  it('大报文不自动取,只显示体积与加载按钮', () => {
    const html = render(
      <PayloadSection logId={LOG_ID} kind="client" size={size(8 * 1024 * 1024)} mode="formatted"
        blobs={[blob]} title={() => 'Client'} />,
    )
    expect(html).toContain('报文较大(8.0 MB),点击加载')
    expect(html).not.toContain('hello from log')
  })

  it('小报文取到后按对话渲染,图片正文未取到时只占位', () => {
    const html = render(
      <PayloadSection logId={LOG_ID} kind="client" size={size(clientBody.length)} mode="formatted"
        blobs={[blob]} title={() => 'Client'} />,
      (qc) => qc.setQueryData(queryKeys.logs.payload(LOG_ID, 'client'), clientBody),
    )
    expect(clientBody.length).toBeLessThan(AUTO_LOAD_PAYLOAD_BYTES)
    expect(html).toContain('hello from log')
    expect(html).toContain('加载中')
    expect(html).not.toContain('data:image/png')
  })

  it('图片正文按 hash 取到后渲染 data URI', () => {
    const html = render(
      <PayloadSection logId={LOG_ID} kind="client" size={size(clientBody.length)} mode="formatted"
        blobs={[blob]} title={() => 'Client'} />,
      (qc) => {
        qc.setQueryData(queryKeys.logs.payload(LOG_ID, 'client'), clientBody)
        qc.setQueryData(queryKeys.logs.blob(LOG_ID, 'h1'), PNG)
      },
    )
    expect(html).toContain(`data:image/png;base64,${PNG}`)
  })

  it('未登记在本条日志的 blob 引用只占位,不去取', () => {
    const html = render(
      <PayloadSection logId={LOG_ID} kind="client" size={size(clientBody.length)} mode="formatted"
        blobs={[]} title={() => 'Client'} />,
      (qc) => qc.setQueryData(queryKeys.logs.payload(LOG_ID, 'client'), clientBody),
    )
    expect(html).toContain('[图片]')
    expect(html).not.toContain('加载中')
  })

  it('空报文不发请求,标题可按正文变化', () => {
    const html = render(
      <PayloadSection logId={LOG_ID} kind="kiro" size={size(0)} mode="raw" blobs={[]}
        title={(text) => (text === undefined ? 'pending' : `loaded:${text.length}`)} />,
    )
    expect(html).toContain('loaded:0')
  })

  it('分类器横幅区分已加载错误、加载中、超大未加载与空回复中途拦截', () => {
    const err = JSON.stringify({ type: 'error', error: { message: 'blocked by policy' } })
    const loaded = render(<ClassifierBanner logId={LOG_ID} responseBytes={err.length} />, (qc) =>
      qc.setQueryData(queryKeys.logs.payload(LOG_ID, 'response'), err),
    )
    expect(loaded).toContain('blocked by policy')

    // 空回复:确认无错误体,显示中途拦截说明。
    const none = render(<ClassifierBanner logId={LOG_ID} responseBytes={0} />)
    expect(none).toContain('stop_reason=refusal')

    // 小回复尚未取回:显示加载中,不误判成中途拦截。
    const loading = render(<ClassifierBanner logId={LOG_ID} responseBytes={128} />)
    expect(loading).toContain('正在加载回复详情')
    expect(loading).not.toContain('stop_reason=refusal')

    // 超大回复(>512 KiB)未手动加载:遵守按需门槛,不自动拉取、不误判成中途拦截。
    const large = render(<ClassifierBanner logId={LOG_ID} responseBytes={2 * 1024 * 1024} />)
    expect(large).toContain('回复体较大(2.0 MB)')
    expect(large).not.toContain('stop_reason=refusal')
  })

  it('超大分类器回复不自动发起请求;下载失败向页面展示错误', async () => {
    fetchLogPayloadMock.mockRejectedValueOnce(new Error('log trimmed 404'))
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    act(() =>
      root!.render(
        <QueryClientProvider client={qc}>
          <I18nProvider>
            <ClassifierBanner logId={LOG_ID} responseBytes={2 * 1024 * 1024} />
            <PayloadSection
              logId={LOG_ID}
              kind="response"
              size={size(2 * 1024 * 1024)}
              mode="raw"
              blobs={[]}
              title={() => 'Response'}
            />
          </I18nProvider>
        </QueryClientProvider>,
      ),
    )
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0))
    })
    // 超大回复不自动触发 fetchLogPayload。
    expect(fetchLogPayloadMock).not.toHaveBeenCalled()

    // 点击下载触发按需拉取;失败时把错误渲染出来,而不是静默吞掉。
    const dlBtn = Array.from(container.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('下载完整报文'),
    )
    expect(dlBtn).toBeDefined()
    await act(async () => {
      dlBtn!.click()
      await new Promise((r) => setTimeout(r, 0))
    })
    expect(fetchLogPayloadMock).toHaveBeenCalledWith(LOG_ID, 'response')
    expect(container.textContent).toContain('log trimmed 404')
  })

  it('超大媒体 blob(>512 KiB)默认显示点击加载按钮而不自动拉取', () => {
    const bigBlob: LogBlob = { hash: 'h1', media_type: 'image/png', bytes: 2 * 1024 * 1024 }
    const html = render(
      <PayloadSection
        logId={LOG_ID}
        kind="client"
        size={size(clientBody.length)}
        mode="formatted"
        blobs={[bigBlob]}
        title={() => 'Client'}
      />,
      (qc) => qc.setQueryData(queryKeys.logs.payload(LOG_ID, 'client'), clientBody),
    )
    expect(html).toContain('点击加载')
    expect(html).not.toContain('加载中')
    expect(html).not.toContain('data:image/png')
  })

  it('兼容旧后端详情响应:合成 payloads 字节数并直接展示内联正文与媒体,不请求新接口', async () => {
    const legacyClient = JSON.stringify({
      model: 'claude-opus-5-5',
      messages: [
        {
          role: 'user',
          content: [
            { type: 'text', text: '旧后端中文消息' },
            { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'blob:h1' } },
          ],
        },
      ],
    })
    const legacyKiro = JSON.stringify({
      conversationState: {
        currentMessage: { userInputMessage: { content: 'legacy kiro body' } },
      },
    })
    const legacyResp = JSON.stringify({
      type: 'error',
      error: { message: 'legacy classifier rejected' },
    })
    const normalized = normalizeLogDetail({
      id: LOG_ID,
      created_at: 1700000000,
      client_key_id: 'k1',
      account_id: 'acc1',
      model: 'claude-opus-5-5',
      stream: true,
      success: false,
      status_code: 400,
      error_kind: 'ContentFiltered',
      duration_ms: 120,
      ttfb_ms: 50,
      input_tokens: 10,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_creation_tokens: 0,
      reported_tokens: 10,
      real_cache_read_tokens: 0,
      metering_credit: 0,
      client_payload: legacyClient,
      kiro_payload: legacyKiro,
      response_payload: legacyResp,
      blobs: [{ hash: 'h1', media_type: 'image/png', bytes: PNG.length, data: PNG }],
    })

    // 中文按 UTF-8 字节计,大于 UTF-16 字符串长度。
    expect(normalized.payloads.client.bytes).toBe(new TextEncoder().encode(legacyClient).length)
    expect(normalized.payloads.client.bytes).toBeGreaterThan(legacyClient.length)
    expect(normalized.payloads.kiro.bytes).toBe(new TextEncoder().encode(legacyKiro).length)
    expect(normalized.payloads.response.bytes).toBe(new TextEncoder().encode(legacyResp).length)
    expect(normalized.inlinePayloads).toEqual({
      client: legacyClient,
      kiro: legacyKiro,
      response: legacyResp,
    })

    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    act(() =>
      root!.render(
        <QueryClientProvider client={qc}>
          <I18nProvider>
            <ClassifierBanner
              logId={normalized.id}
              responseBytes={normalized.payloads.response.bytes}
              inlineText={normalized.inlinePayloads?.response}
            />
            <PayloadSection
              logId={normalized.id}
              kind="client"
              size={normalized.payloads.client}
              mode="formatted"
              blobs={normalized.blobs}
              inlineText={normalized.inlinePayloads?.client}
              title={() => 'Client'}
            />
            <PayloadSection
              logId={normalized.id}
              kind="kiro"
              size={normalized.payloads.kiro}
              mode="formatted"
              blobs={normalized.blobs}
              inlineText={normalized.inlinePayloads?.kiro}
              title={() => 'Kiro'}
            />
          </I18nProvider>
        </QueryClientProvider>,
      ),
    )
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0))
    })

    expect(container.textContent).toContain('legacy classifier rejected')
    expect(container.textContent).toContain('旧后端中文消息')
    expect(container.textContent).toContain('legacy kiro body')
    expect(container.innerHTML).toContain(`data:image/png;base64,${PNG}`)
    expect(fetchLogPayloadMock).not.toHaveBeenCalled()
    expect(fetchLogBlobMock).not.toHaveBeenCalled()
  })
})
