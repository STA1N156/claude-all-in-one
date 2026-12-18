import { api } from '@/lib/api'

import type { PoolBreakerScope, PoolBreakerStatus } from './types'

const pathFor = (scope: PoolBreakerScope) =>
  scope === 'google-plan' ? '/pool-breaker/google-plan' : '/pool-breaker'

/** GET /admin/api/pool-breaker → 号池熔断状态(库内真值,worker 判定后 30 秒内落库)。 */
export async function fetchPoolBreaker(
  scope: PoolBreakerScope = 'default',
): Promise<PoolBreakerStatus> {
  const response = await api.get<PoolBreakerStatus>(pathFor(scope))
  return response.data
}

/** POST /admin/api/pool-breaker/reset → 手动恢复接单(worker 30 秒内生效)。 */
export async function resetPoolBreaker(
  scope: PoolBreakerScope = 'default',
): Promise<PoolBreakerStatus> {
  const response = await api.post<PoolBreakerStatus>(`${pathFor(scope)}/reset`)
  return response.data
}
