export type LogsSuccessFilter = 'all' | 'ok' | 'fail'
export type LogsTimeRange = 7 | 30 | 'all'

export interface LogsFilter {
  success: LogsSuccessFilter
  timeRange: LogsTimeRange
  lane?: string
  account?: string
  model?: string
}

/** 每页条数(前端固定;与后端 DEFAULT_PAGE_SIZE 对齐)。 */
export const LOGS_PAGE_SIZE = 50

/** 列表分页响应信封(后端 GET /logs 返回)。 */
export interface LogsPage {
  items: RequestLogRow[]
  total: number
  page: number
  page_size: number
}

export interface RequestLogRow {
  id: number
  created_at: number
  client_key_id: string
  /** 下游标注的终端用户(`x-gw-end-user`,如 `yapi:u123`;旧日志 / 没带 = 空串,老后端没有这个字段)。 */
  end_user?: string
  /** 实际转发通道/上游 lane(如 `google-plan`、`agy`、`kiro`、`claude-dario`;旧日志可能为空串或缺失)。 */
  lane?: string
  /** 实际生效的服务档位(如 Codex `priority` / `flex` / `default`;旧日志为空串或缺失)。 */
  service_tier?: string
  account_id: string
  model: string
  stream: boolean
  success: boolean
  status_code: number | null
  error_kind: string | null
  duration_ms: number | null
  ttfb_ms: number | null
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  reported_tokens: number
  /** 真:上游真实 cacheReadInputTokens(0=miss/无信号)。 */
  real_cache_read_tokens: number
  /** credit:Kiro meteringEvent.usage(真号本次真实计费;0=无信号)。 */
  metering_credit: number
  /**
   * 按实扣积分反推的缓存命中比例 [0,1](后端按当前积分参数算,不落库)。
   * null = 不满足反推前提(非 Kiro / 长输出 / 输入太小 / 无该模型参数);旧后端不返回 → undefined。
   */
  credit_hit_ratio?: number | null
}

/** 从报文抽出的去重媒体(图片/文档)。报文里以 `blob:<hash>` 引用;正文按 hash 单独取(`fetchLogBlob`)。 */
export interface LogBlob {
  hash: string
  media_type: string
  /** base64 文本字节数。 */
  bytes: number
  /** 兼容旧后端:旧版详情接口会直接在 blobs 里内联返回 base64 正文。 */
  data?: string
}

/** 一份报文的类型(对应 `GET /logs/{id}/payload/{kind}`)。 */
export type LogPayloadKind = 'client' | 'kiro' | 'response'

/** 一份报文的体积。 */
export interface LogPayloadSize {
  /** 解压后字节数;0 = 空报文。 */
  bytes: number
  /** 库内压缩后字节数。 */
  stored_bytes: number
}

/** 详情:元数据 + 各报文体积 + 引用媒体的 hash/大小;报文与媒体正文按需另取。 */
export interface RequestLogDetail extends RequestLogRow {
  payloads: Record<LogPayloadKind, LogPayloadSize>
  /** 本条日志报文引用到的去重媒体 blob。 */
  blobs: LogBlob[]
  /** 兼容旧后端:未实现 `?meta=true` 时详情直接携带的明文正文,避免静默隐藏或请求 404 的新端点。 */
  inlinePayloads?: Partial<Record<LogPayloadKind, string>>
}
