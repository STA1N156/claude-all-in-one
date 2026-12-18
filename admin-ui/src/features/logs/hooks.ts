import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query'

import { queryKeys } from '@/lib/query-keys'

import { fetchLogBlob, fetchLogDetail, fetchLogPayload, fetchLogs } from './api'
import type { LogPayloadKind, LogsFilter } from './types'

export function useLogs(filter: LogsFilter, page: number) {
  return useQuery({
    queryKey: queryKeys.logs.list(filter, page),
    queryFn: () => fetchLogs(filter, page),
    placeholderData: keepPreviousData,
    refetchInterval: 10_000,
  })
}

export function useLogDetail(id: number | null) {
  const queryClient = useQueryClient()
  return useQuery({
    queryKey: queryKeys.logs.detail(id ?? 0),
    queryFn: async () => {
      const detail = await fetchLogDetail(id!)
      if (detail.inlinePayloads) {
        for (const kind of ['client', 'kiro', 'response'] as const) {
          const text = detail.inlinePayloads[kind]
          if (text !== undefined) {
            queryClient.setQueryData(queryKeys.logs.payload(id!, kind), text)
          }
        }
      }
      for (const blob of detail.blobs) {
        if (typeof blob.data === 'string') {
          queryClient.setQueryData(queryKeys.logs.blob(id!, blob.hash), blob.data)
        }
      }
      return detail
    },
    enabled: id !== null,
  })
}

/** 报文/媒体入库后不变;弹窗关闭后尽快释放(可达数 MB)。 */
const BODY_CACHE = { staleTime: Infinity, gcTime: 30_000 } as const

/** 按需取一份报文(`enabled=false` 时不发请求)。 */
export function useLogPayload(id: number, kind: LogPayloadKind, enabled: boolean) {
  return useQuery({
    queryKey: queryKeys.logs.payload(id, kind),
    queryFn: () => fetchLogPayload(id, kind),
    enabled,
    ...BODY_CACHE,
  })
}

/** 按需取一个媒体的 base64 正文(只在格式化视图真的渲染到它且允许加载时)。 */
export function useLogBlob(id: number | undefined, hash: string | undefined, enabled = true) {
  return useQuery({
    queryKey: queryKeys.logs.blob(id ?? 0, hash ?? ''),
    queryFn: () => fetchLogBlob(id!, hash!),
    enabled: enabled && id !== undefined && !!hash,
    ...BODY_CACHE,
  })
}
