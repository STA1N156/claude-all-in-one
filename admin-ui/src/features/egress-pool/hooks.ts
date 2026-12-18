import { useContext } from 'react'
import {
  QueryClient,
  QueryClientContext,
  useMutation,
  useQuery,
} from '@tanstack/react-query'

import { queryKeys } from '@/lib/query-keys'

import {
  fetchEgressPoolProxies,
  fetchEgressPoolStatus,
  reportEgressProxyTaint,
  syncExistingEgressLeases,
} from './api'
import type { CreateEgressTaintPayload } from './types'

// 兜底 QueryClient：供未包裹 QueryClientProvider 的隔离组件单测使用，启用状态恒为 false。
const fallbackQueryClient = new QueryClient({
  defaultOptions: { queries: { retry: false } },
})

export function useEgressPoolStatus() {
  const ctxClient = useContext(QueryClientContext)
  const query = useQuery(
    {
      queryKey: queryKeys.egressPool.status(),
      queryFn: fetchEgressPoolStatus,
      enabled: ctxClient !== undefined,
      staleTime: 30_000,
      retry: false,
    },
    ctxClient ?? fallbackQueryClient,
  )
  return {
    ...query,
    // 未包裹 QueryClientProvider 的隔离组件单测不会触发查询，视为未接入外部代理池以保持历史行为。
    egressPoolDisabledByTestEnv: ctxClient === undefined,
  }
}

export function useEgressPoolProxies(enabled: boolean) {
  const ctxClient = useContext(QueryClientContext)
  return useQuery(
    {
      queryKey: queryKeys.egressPool.proxies(),
      queryFn: () => fetchEgressPoolProxies({ limit: 500 }),
      enabled: ctxClient !== undefined && enabled,
      staleTime: 15_000,
      retry: false,
    },
    ctxClient ?? fallbackQueryClient,
  )
}

export function useSyncExistingEgressLeases() {
  const ctxClient = useContext(QueryClientContext)
  const client = ctxClient ?? fallbackQueryClient
  return useMutation(
    {
      mutationFn: () => syncExistingEgressLeases(),
      onSuccess: () => {
        void client.invalidateQueries({ queryKey: queryKeys.accounts.root })
        void client.invalidateQueries({ queryKey: queryKeys.egressPool.root })
      },
    },
    client,
  )
}

export function useReportEgressProxyTaint() {
  const ctxClient = useContext(QueryClientContext)
  const client = ctxClient ?? fallbackQueryClient
  return useMutation(
    {
      mutationFn: ({
        proxyId,
        payload,
      }: {
        proxyId: string
        payload: CreateEgressTaintPayload
      }) => reportEgressProxyTaint(proxyId, payload),
      onSuccess: () => {
        void client.invalidateQueries({ queryKey: queryKeys.egressPool.root })
      },
    },
    client,
  )
}
