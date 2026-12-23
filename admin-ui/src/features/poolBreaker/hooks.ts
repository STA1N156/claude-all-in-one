import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'

import { queryKeys } from '@/lib/query-keys'

import { fetchKiloGuard, fetchPoolBreaker, resetKiloGuard, resetPoolBreaker } from './api'
import type { PoolBreakerScope } from './types'

/** 15 秒轮询:熔断是要人马上看到的事,每个页面顶上都在用。 */
export function usePoolBreaker(scope: PoolBreakerScope = 'default') {
  return useQuery({
    queryKey: queryKeys.poolBreaker.status(scope),
    queryFn: () => fetchPoolBreaker(scope),
    refetchInterval: 15_000,
  })
}

export function useResetPoolBreaker(scope: PoolBreakerScope = 'default') {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: () => resetPoolBreaker(scope),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.poolBreaker.root })
    },
  })
}

/** Kilo 三层协议守卫 15 秒轮询（仅在 Kilo worker 触发锁池或局部隔离时展示横幅）。 */
export function useKiloGuard() {
  return useQuery({
    queryKey: queryKeys.poolBreaker.kiloGuard(),
    queryFn: fetchKiloGuard,
    refetchInterval: 15_000,
  })
}

export function useResetKiloGuard() {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: resetKiloGuard,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.poolBreaker.root })
      void queryClient.invalidateQueries({ queryKey: queryKeys.accounts.root })
    },
  })
}
