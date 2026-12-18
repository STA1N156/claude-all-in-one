import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'

import { queryKeys } from '@/lib/query-keys'

import { fetchPoolBreaker, resetPoolBreaker } from './api'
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
