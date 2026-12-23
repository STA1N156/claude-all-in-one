/** 号池熔断状态(与后端 `admin/pool_breaker.rs` 的 GET 回包一致)。 */
export type PoolBreakerScope = 'default' | 'google-plan'

export type PoolBreakerEventKind =
  | 'suspended'
  | 'downgraded'
  | 'google_plan_client_disabled'
  | (string & {})

export interface PoolBreakerWorkerStatus {
  instance?: number | string
  worker?: number | string
  group?: string
  account_group?: string
  status?: string
  ok?: boolean
  error?: string | null
  detail?: string | null
  message?: string | null
}

export interface PoolBreakerEvent {
  account: string
  kind: PoolBreakerEventKind
  /** unix 毫秒。 */
  at: number
  /** Kiro 掉模型沿用 kind='suspended' 兼容老 router，前端按此标记展示「掉模型」。 */
  model_restricted?: boolean
}

export interface PoolBreakerGuardStatus {
  tripped: boolean
  seq?: number
  code?: string
  field?: string
  tripped_at?: number | null
  pinned_client?: string
  upstream_latest_release?: string | null
  release_drift?: boolean
}

export interface PoolBreakerStatus {
  tripped: boolean
  /** unix 毫秒;从未熔断过为 null。 */
  tripped_at: number | null
  events: PoolBreakerEvent[]
  /** 上次手动恢复的时间(unix 毫秒)。 */
  reset_at: number | null
  /** false = 熔断还只在 worker 内存里,没进库(刚触发 30 秒内,或写库一直失败)。 */
  persisted?: boolean
  /** 协议守卫实况（仅 google-plan 返回）。 */
  guard?: PoolBreakerGuardStatus | null
  /** `POST /pool-breaker/google-plan/reset` 返回的逐 worker 重置明细（H6）。 */
  workers?: PoolBreakerWorkerStatus[]
  worker_results?: PoolBreakerWorkerStatus[]
}

/** `gw-kilo::guard::ProtocolGuard::snapshot()` 脱敏快照。 */
export interface KiloGuardSnapshot {
  scope: string
  pinned_client: string
  tripped: boolean
  code: string
  field: string
  tripped_at: number
  seq: number
  blocked_accounts: number
  blocked_models: string[]
  unknown_sse_types: string[]
}

export interface KiloGuardWorkerEntry {
  instance: number
  group: string
  listen: string
  control_routes_enabled: boolean
  guard: KiloGuardSnapshot | null
}

/** `GET /admin/api/guard/kilo` 聚合响应。 */
export interface KiloGuardStatus {
  scope: 'kilo'
  tripped: boolean
  workers: KiloGuardWorkerEntry[]
  unreachable: string[]
}

/** `POST /admin/api/guard/kilo/reset` 响应。 */
export interface KiloGuardResetResult {
  reset: boolean
  conflict?: boolean
  workers?: Array<{
    instance: number
    group: string
    listen: string
    expected_seq?: number | null
    reset: boolean
  }>
  errors?: string[]
}
