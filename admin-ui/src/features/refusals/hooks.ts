import { keepPreviousData, useMutation, useQuery, useQueryClient } from '@tanstack/react-query'

import { queryKeys } from '@/lib/query-keys'

import {
  disableRefusalKey,
  fetchRefusalDetail,
  fetchRefusals,
  saveRefusalReview,
  setRefusalKept,
} from './api'
import type { RefusalsFilter, RefusalVerdict } from './types'

export function useRefusals(filter: RefusalsFilter, page: number) {
  return useQuery({
    queryKey: queryKeys.refusals.list(filter, page),
    queryFn: () => fetchRefusals(filter, page),
    placeholderData: keepPreviousData,
    refetchInterval: 30_000,
  })
}

export function useRefusalDetail(name: string | null) {
  return useQuery({
    queryKey: queryKeys.refusals.detail(name ?? ''),
    queryFn: () => fetchRefusalDetail(name!),
    enabled: name !== null,
  })
}

/** 审核动作成功后刷新列表与详情(结论、保留状态都会变)。 */
function useRefusalMutation<V>(fn: (v: V) => Promise<void>, alsoKeys = false) {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: fn,
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: queryKeys.refusals.root })
      if (alsoKeys) void qc.invalidateQueries({ queryKey: queryKeys.keys.root })
    },
  })
}

export function useSaveReview() {
  return useRefusalMutation((v: { name: string; verdict: RefusalVerdict; note: string }) =>
    saveRefusalReview(v.name, v.verdict, v.note),
  )
}

export function useSetKept() {
  return useRefusalMutation((v: { name: string; kept: boolean }) => setRefusalKept(v.name, v.kept))
}

export function useDisableKey() {
  return useRefusalMutation((name: string) => disableRefusalKey(name), true)
}
