import type { EgressPoolStatus } from './types'

/**
 * 外部代理池（gw-egress）前端五态状态机（P1-14）：
 * - `unconfigured`：后端确认未接入代理池、**或状态查询失败 / 回包不像状态**（旧 router 404、网络错误、
 *   缺少布尔 `configured`）——一律保持旧下拉（直连 / 自动随机 / 指定网关），不锁死上号（审查 PR #4 F3）
 * - `loading`：状态探测中，严禁回退到旧下拉或静默提交 `auto`
 * - `online`：后端明确 `configured: true` 且在线，必须手动选择 `pool:<id>` 或显式选择 `direct`
 * - `offline`：后端明确 `configured: true` 但代理池不可达，禁止静默 `auto`，仅允许显式选择 `direct`
 * - `error`：后端明确 `configured: true` 但 `online` 字段异常，同样只允许显式选择 `direct`
 *
 * 只有后端明确回 `configured: true` 才启用上述限制：前端由 nginx 独立托管、可能先于 router 发版，
 * 旧 router 对 `/egress-pool/status` 回 404 时若锁成「只能直连」，批量导入会全落在 worker 本机 IP 上。
 */
export type EgressPoolMode = 'unconfigured' | 'loading' | 'online' | 'offline' | 'error'

export function deriveEgressPoolMode(statusQuery: {
  data?: EgressPoolStatus | unknown
  isPending?: boolean
  isError?: boolean
  egressPoolDisabledByTestEnv?: boolean
}): EgressPoolMode {
  if (statusQuery.egressPoolDisabledByTestEnv) return 'unconfigured'
  if (statusQuery.isError) return 'unconfigured'
  if (statusQuery.data !== undefined) {
    if (typeof statusQuery.data !== 'object' || statusQuery.data === null) {
      return 'unconfigured'
    }
    const candidate = statusQuery.data as { configured?: unknown; online?: unknown }
    if (candidate.configured !== true) return 'unconfigured'
    if (typeof candidate.online !== 'boolean') {
      return 'error'
    }
    return candidate.online ? 'online' : 'offline'
  }
  if (statusQuery.isPending) return 'loading'
  return 'unconfigured'
}
