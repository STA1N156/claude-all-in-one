import type { LogsFilter } from '@/features/logs/types'
import type { RefusalsFilter } from '@/features/refusals/types'
import type { UsageFilter, WindowCostRequest } from '@/features/usage/types'

export const queryKeys = {
  usage: {
    /** 用量域根 key，用于整域 invalidate。 */
    root: ['usage'] as const,
    summary: (filter: UsageFilter) => ['usage', 'summary', filter] as const,
    byModel: (filter: UsageFilter) => ['usage', 'by-model', filter] as const,
    byKey: (filter: UsageFilter) => ['usage', 'by-key', filter] as const,
    byAccount: (filter: UsageFilter) => ['usage', 'by-account', filter] as const,
    accountCredits: (ids: string[]) => ['usage', 'account-credits', ids] as const,
    windowCost: (keys: string[], items: WindowCostRequest[]) =>
      ['usage', 'window-cost', keys, items] as const,
  },
  keys: {
    /** API Key 域根 key，mutation 成功后整域 invalidate。 */
    root: ['keys'] as const,
    list: () => ['keys', 'list'] as const,
  },
  groups: {
    /** 分组域根 key；账号/Key 的分组归属变化也会 invalidate（计数列）。 */
    root: ['groups'] as const,
    list: () => ['groups', 'list'] as const,
  },
  accounts: {
    /** 账号域根 key；invalidate 时连带 runtime 一起刷新。 */
    root: ['accounts'] as const,
    list: () => ['accounts', 'list'] as const,
    /** worker 运行态，15s 轮询。 */
    runtime: () => ['accounts', 'runtime'] as const,
    /** 账号可用模型清单（models/local 弹窗）。 */
    modelsLocal: (id: string) => ['accounts', 'models-local', id] as const,
  },
  settings: {
    /** 系统设置域根 key。 */
    root: ['settings'] as const,
    detail: () => ['settings', 'detail'] as const,
  },
  poolBreaker: {
    /** 号池熔断域根 key;恢复后整域 invalidate。 */
    root: ['pool-breaker'] as const,
    status: (scope = 'default') => ['pool-breaker', 'status', scope] as const,
    /** Kilo 独立协议守卫（GET /guard/kilo）。 */
    kiloGuard: () => ['pool-breaker', 'kilo-guard'] as const,
  },
  nodes: {
    /** 子机域根 key;吊销/排空后整域 invalidate。 */
    root: ['nodes'] as const,
    list: () => ['nodes', 'list'] as const,
  },
  logs: {
    /** 请求日志域根 key。 */
    root: ['logs'] as const,
    list: (filter: LogsFilter, page: number) => ['logs', 'list', filter, page] as const,
    detail: (id: number) => ['logs', 'detail', id] as const,
    payload: (id: number, kind: string) => ['logs', 'payload', id, kind] as const,
    blob: (id: number, hash: string) => ['logs', 'blob', id, hash] as const,
  },
  refusals: {
    /** 拦截审核域根 key;下结论/保留/禁用 key 后整域 invalidate。 */
    root: ['refusals'] as const,
    list: (filter: RefusalsFilter, page: number) => ['refusals', 'list', filter, page] as const,
    detail: (name: string) => ['refusals', 'detail', name] as const,
  },
  egressPool: {
    /** 外部代理池 (gw-egress) 控制面域根 key。 */
    root: ['egress-pool'] as const,
    status: () => ['egress-pool', 'status'] as const,
    proxies: () => ['egress-pool', 'proxies'] as const,
  },
} as const
