import { api } from '@/lib/api'

import {
  LOGS_PAGE_SIZE,
  type LogBlob,
  type LogPayloadKind,
  type LogPayloadSize,
  type LogsFilter,
  type LogsPage,
  type RequestLogDetail,
  type RequestLogRow,
} from './types'

function filterParams(filter: LogsFilter): Record<string, string | number | boolean> {
  const params: Record<string, string | number | boolean> = {}

  // Time range: 'all' → all=true, otherwise days=N
  if (filter.timeRange === 'all') {
    params.all = true
  } else {
    params.days = filter.timeRange
  }

  // Success filter: 'ok' → success=true, 'fail' → success=false, 'all' → omit
  if (filter.success === 'ok') {
    params.success = true
  } else if (filter.success === 'fail') {
    params.success = false
  }

  if (filter.lane) {
    params.lane = filter.lane
  }
  if (filter.account) {
    params.account = filter.account
  }
  if (filter.model) {
    params.model = filter.model
  }

  return params
}

export async function fetchLogs(filter: LogsFilter, page: number): Promise<LogsPage> {
  const response = await api.get<LogsPage>('/logs', {
    params: { ...filterParams(filter), page, page_size: LOGS_PAGE_SIZE },
  })
  return response.data
}

/** 后端可能返回的新版轻量详情或旧版完整详情(滚动发布/后端回滚兼容)。 */
export interface RawLogDetail extends RequestLogRow {
  payloads?: Partial<Record<LogPayloadKind, LogPayloadSize>>
  client_payload?: string
  kiro_payload?: string
  response_payload?: string
  blobs?: LogBlob[]
}

const textEncoder = new TextEncoder()

function payloadSizeOfText(text: string): LogPayloadSize {
  const bytes = textEncoder.encode(text).length
  return { bytes, stored_bytes: bytes }
}

/**
 * 归一化详情响应:
 * - 新后端(`payloads` 存在):补齐默认体积并原样返回;
 * - 旧后端(无 `payloads`,带 `client_payload` / `kiro_payload` / `response_payload` 与内联 `blobs[].data`):
 *   合成 `payloads` 体积元数据并保留 `inlinePayloads`,防止前端静默隐藏报文或向旧后端请求不存在的新端点。
 */
export function normalizeLogDetail(raw: RawLogDetail): RequestLogDetail {
  const blobs = Array.isArray(raw.blobs) ? raw.blobs : []
  if (raw.payloads) {
    return {
      ...raw,
      payloads: {
        client: raw.payloads.client ?? { bytes: 0, stored_bytes: 0 },
        kiro: raw.payloads.kiro ?? { bytes: 0, stored_bytes: 0 },
        response: raw.payloads.response ?? { bytes: 0, stored_bytes: 0 },
      },
      blobs,
    }
  }
  const { client_payload, kiro_payload, response_payload, payloads: _ignored, ...row } = raw
  const client = typeof client_payload === 'string' ? client_payload : ''
  const kiro = typeof kiro_payload === 'string' ? kiro_payload : ''
  const response = typeof response_payload === 'string' ? response_payload : ''
  return {
    ...row,
    payloads: {
      client: payloadSizeOfText(client),
      kiro: payloadSizeOfText(kiro),
      response: payloadSizeOfText(response),
    },
    blobs,
    inlinePayloads: { client, kiro, response },
  }
}

export async function fetchLogDetail(id: number): Promise<RequestLogDetail> {
  const response = await api.get<RawLogDetail>(`/logs/${id}`, {
    params: { meta: true },
  })
  return normalizeLogDetail(response.data)
}

/** 取纯文本响应,不让 axios 按 JSON 解析(报文可能已截断或非 JSON,原样展示)。 */
async function getText(url: string): Promise<string> {
  const response = await api.get<string>(url, {
    responseType: 'text',
    transformResponse: (data: unknown) => data,
  })
  return response.data
}

export function fetchLogPayload(id: number, kind: LogPayloadKind): Promise<string> {
  return getText(`/logs/${id}/payload/${kind}`)
}

/** 取本条日志引用的一个媒体的 base64 正文。 */
export function fetchLogBlob(id: number, hash: string): Promise<string> {
  return getText(`/logs/${id}/blobs/${encodeURIComponent(hash)}`)
}
