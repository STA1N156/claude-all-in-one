import axios from 'axios'

import { api } from '@/lib/api'

import {
  REFUSALS_PAGE_SIZE,
  type RefusalDetail,
  type RefusalsFilter,
  type RefusalsPage,
  type RefusalVerdict,
} from './types'

/** 筛选 → 查询参数(列表与导出共用)。`nowSec` 便于测试注入。 */
export function refusalParams(
  filter: RefusalsFilter,
  nowSec: number = Math.floor(Date.now() / 1000),
): Record<string, string | number | boolean> {
  const p: Record<string, string | number | boolean> = {}
  // 长期保留的意义就是超过 48 小时还能看,所以「长期保留」视图不按时间裁
  if (filter.range !== 'all' && filter.kept !== 'kept') p.from = nowSec - filter.range * 3600
  if (filter.verdict !== 'all') p.verdict = filter.verdict
  if (filter.kept !== 'all') p.kept = filter.kept === 'kept'
  if (filter.model) p.model = filter.model
  for (const [k, v] of Object.entries(filter.facets)) {
    if (v !== undefined && v !== '') p[k] = v
  }
  return p
}

export async function fetchRefusals(filter: RefusalsFilter, page: number): Promise<RefusalsPage> {
  const r = await api.get<RefusalsPage>('/refusals', {
    params: { ...refusalParams(filter), page, page_size: REFUSALS_PAGE_SIZE },
  })
  return r.data
}

export async function fetchRefusalDetail(name: string): Promise<RefusalDetail> {
  const r = await api.get<RefusalDetail>(`/refusals/${encodeURIComponent(name)}`)
  return r.data
}

export async function saveRefusalReview(name: string, verdict: RefusalVerdict, note: string): Promise<void> {
  await api.put(`/refusals/${encodeURIComponent(name)}/review`, { verdict, note })
}

export async function setRefusalKept(name: string, kept: boolean): Promise<void> {
  const url = `/refusals/${encodeURIComponent(name)}/keep`
  if (kept) await api.post(url)
  else await api.delete(url)
}

export async function disableRefusalKey(name: string): Promise<void> {
  await api.post(`/refusals/${encodeURIComponent(name)}/disable-key`)
}

/** 按筛选导出 jsonl.gz 并触发浏览器下载(要带管理密钥头,不能用裸链接)。 */
export async function exportRefusals(filter: RefusalsFilter): Promise<void> {
  let r
  try {
    r = await api.get<Blob>('/refusals/export', { params: refusalParams(filter), responseType: 'blob' })
  } catch (e) {
    // responseType=blob 时错误体也是 Blob,取出网关的中文错误信息再抛
    const data: unknown = axios.isAxiosError(e) ? e.response?.data : undefined
    if (data instanceof Blob) {
      const text = await data.text()
      let msg = text
      try {
        msg = (JSON.parse(text) as { error?: { message?: string } }).error?.message ?? text
      } catch {
        /* 不是 JSON,原样用 */
      }
      throw new Error(msg)
    }
    throw e
  }
  const url = URL.createObjectURL(r.data)
  const a = document.createElement('a')
  a.href = url
  a.download = `refusals-${new Date().toISOString().slice(0, 16).replace(/[:T]/g, '')}.jsonl.gz`
  a.click()
  URL.revokeObjectURL(url)
}
