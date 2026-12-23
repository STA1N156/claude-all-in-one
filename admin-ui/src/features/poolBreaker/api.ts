import axios from 'axios'

import { api } from '@/lib/api'

import type {
  KiloGuardResetResult,
  KiloGuardStatus,
  PoolBreakerScope,
  PoolBreakerStatus,
} from './types'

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

const EMPTY_KILO_GUARD: KiloGuardStatus = {
  scope: 'kilo',
  tripped: false,
  workers: [],
  unreachable: [],
}

/** GET /admin/api/guard/kilo → Kilo 三层协议守卫实况；旧后端未挂载路由（404）时静默视为空闲。 */
export async function fetchKiloGuard(): Promise<KiloGuardStatus> {
  try {
    const response = await api.get<KiloGuardStatus>('/guard/kilo')
    return response.data
  } catch (err) {
    if (axios.isAxiosError(err) && err.response?.status === 404) {
      return EMPTY_KILO_GUARD
    }
    throw err
  }
}

/** POST /admin/api/guard/kilo/reset → 两阶段预探活 + CAS 扇出解除所有 Kilo worker 的协议守卫。 */
export async function resetKiloGuard(): Promise<KiloGuardResetResult> {
  const response = await api.post<KiloGuardResetResult>('/guard/kilo/reset')
  return response.data
}
