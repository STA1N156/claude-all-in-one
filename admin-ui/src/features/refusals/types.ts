/** 审核结论(与后端 `admin::refusals::VERDICTS` 对应;空串 = 未审核)。 */
export type RefusalVerdict = '' | 'violation' | 'template' | 'false_positive' | 'pending'

export const VERDICTS: Exclude<RefusalVerdict, ''>[] = ['violation', 'template', 'false_positive', 'pending']

/** 一份拒答证据的摘要(列表行)。 */
export interface RefusalItem {
  name: string
  ts_ms: number
  model: string
  account_id: string
  end_user: string
  key_hash: string
  conv_key: string
  client_message: string
  category: string
  messages: number
  tools: number
  system_chars: number
  body_bytes: number
  has_media: boolean
  preview: string
  system_fp: string
  client: string
  broken: boolean
  kept: boolean
  verdict: RefusalVerdict
  note: string
  reviewed_at: number | null
  /** 客户 key 的显示信息;库里找不到(已删除)为 null。key 原文不下发。 */
  key: { label: string; group: string; disabled: boolean } | null
}

export interface RefusalSourceAgg {
  key_hash: string
  end_user: string
  label: string
  count: number
}

export interface RefusalSystemAgg {
  system_fp: string
  count: number
  convs: number
  sources: number
  client: string
  suspect_template: boolean
}

export interface RefusalsPage {
  enabled: boolean
  total: number
  page: number
  page_size: number
  items: RefusalItem[]
  aggregates: {
    by_source: RefusalSourceAgg[]
    by_system: RefusalSystemAgg[]
    by_client: { client: string; count: number; convs: number }[]
    by_model: { model: string; count: number }[]
    by_verdict: Record<string, number>
  }
  stats: { files: number; kept: number; kept_max: number }
}

export interface RefusalDetail {
  item: RefusalItem
  body: unknown
}

export type RefusalRange = 24 | 48 | 'all'
export type RefusalKeptFilter = 'all' | 'kept' | 'temp'
/** 结论筛选:'all' 不限、'none' 未审核,其余为具体结论。 */
export type RefusalVerdictFilter = 'all' | 'none' | Exclude<RefusalVerdict, ''>

/** 可叠加的维度筛选(点聚合卡 / 详情里的「同会话」等设置)。 */
export interface RefusalFacets {
  key?: string
  /** `'-'` = 只看没有终端用户的(与后端约定的哨兵)。 */
  end_user?: string
  conv?: string
  sysfp?: string
  client?: string
}

export interface RefusalsFilter {
  range: RefusalRange
  verdict: RefusalVerdictFilter
  kept: RefusalKeptFilter
  model?: string
  facets: RefusalFacets
}

export const REFUSALS_PAGE_SIZE = 50

/** 筛选「没有终端用户」时发给后端的哨兵值。 */
export const NO_END_USER = '-'
