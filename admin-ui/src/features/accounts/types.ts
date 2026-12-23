import type { AccountEgressGeo } from '@/features/egress-pool/types'

/**
 * 该账号在某个分组里的成员边：**决定谁能用它 + 在那个组里排第几**。
 * 一个号可以同时是多个组的成员，每组一个独立优先级。
 */
export interface AccountGroupMembership {
  name: string
  /** 组内优先级，数值越小越优先（前端只暴露高=0 / 低=100 两档）。 */
  priority: number
}

/**
 * GET /admin/api/accounts 单行。
 * extra 中含 token/secret/password 的字段已由后端脱敏为 `***xxxx`（尾 4 位）。
 */
export interface AccountRow {
  account_id: string
  /**
   * **归属**分组名；'' = 未分组。只表示哪个 worker 独占管它的运行态，
   * **不是权限** —— 谁能用它由 `groups`（成员边）决定。
   */
  group_name: string
  provider: string
  max_concurrency: number
  /**
   * `extra.priority`，缺省 100。**调度不读它** —— 重构后组内排序在成员边上（见 `groups`），
   * 这里只是导入时的默认种子。别拿它当排序依据展示。
   */
  priority: number
  disabled: boolean
  extra: Record<string, unknown>
  /**
   * 该号的全部成员边，后端按组名升序返回（顺序稳定，可直接与编辑草稿做差集）。
   * 旧缓存响应可能缺失 —— 缺失视为“未知”，空数组才是“不在任何组”。
   */
  groups?: AccountGroupMembership[]
  /** 创建时间，Unix 秒。 */
  created_at: number
  /** 累计成功请求数（后端新增；旧缓存响应可能缺失，缺省视为 0）。 */
  success_count?: number
  /** 累计失败请求数（后端新增；旧缓存响应可能缺失，缺省视为 0）。 */
  failure_count?: number
  /**
   * 是否开启「排队等冷却」（`extra.queue_enabled`）。
   * 开了以后，该号在 429 冷却中时请求会**等它自愈**而不是立刻 503。
   * 逐号开关：企业号的上游并发跨租户共享，429 是跟别人抢、等一下就有；
   * 社交号的 429 常伴额度见底，等待只会把客户多挂几秒。
   * 旧缓存响应可能缺失 → 缺省视为 false（关）。
   */
  queue_enabled?: boolean
  /**
   * 模型白名单（`extra.model_allowlist`，后端顶层回显）。
   * 规范化后的字符串数组（小写，条目为 Run 侧模型名或「前缀*」）；
   * null / 缺失 = 不限。旧缓存响应可能缺失 → 视为不限。
   */
  model_allowlist?: string[] | null
  /**
   * 上游驱动形态（`extra.driver`，后端顶层回显）。
   * - `'cli'` = 子进程驱动官方 cursor-agent（usage 是上游真实值、含 cacheRead；
   *   工具经 MCP 桥回路）
   * - null / 缺失 = 默认的线协议形态（自己拼 protobuf 打 agent.v1.AgentService/Run）
   *
   * **只对 cursor 家族有意义**：别的 provider 读不到这个键。
   * 旧缓存响应可能缺失 → 视为线协议。
   */
  driver?: string | null
  /**
   * 池钉（`extra.pool`，后端顶层回显）。
   * - `'bot'` = 只走 sand 身份（InferenceService 面，含门面），只烧 Bot 周池
   * - `'api'` = 只走 cli 身份（clidrv/wire），只烧月池（auto/api）
   * - null / 缺失 = 缺省混合（推理面为主，驱动级故障兜底 clidrv）
   *
   * **只对 cursor 家族有意义**。旧缓存响应可能缺失 → 视为缺省混合。
   */
  pool?: string | null
  /**
   * Kiro 上游端点（`extra.kiro_endpoint`，后端顶层回显，已规范成小写）。
   * - `'responses'` = Kiro IDE 1.6.42 的 /v1/responses 协议
   * - `'auto'` / `'generate'` = 只对 ksk_ API Key 号有意义的 1.6.42 取值
   * - `'runtime'` / `'q'` / `'q-rest'` = 残留旧取值（已不可写；普通号一律按 responses 处理）
   * - null / 缺失 = 未指定（普通号按 responses 处理）
   *
   * **只对 kiro 号有意义**。旧缓存响应可能缺失 → 视为默认。
   */
  kiro_endpoint?: string | null
  kiro_effective_profile?: string | null
  /**
   * 中档优先目标负载（`extra.preferred_load`，单位 = 同时在跑的请求数）。
   * 号的忙碌度低于它时，新会话越过组内优先级先派给它；忙了就退回原优先级。
   * null / 缺失 = 没开。
   */
  preferred_load?: number | null
  /** FREE 号也派付费模型（`extra.allow_paid_models`）。旧缓存响应可能缺失 → 视为关。 */
  allow_paid_models?: boolean
  /** 外部代理池 (`gw-egress`) 主出口永久租约 ID。 */
  egress_lease_id?: string | null
  /** 外部代理池 (`gw-egress`) 主出口代理节点 ID。 */
  egress_proxy_id?: string | null
  /** 外部代理池主出口客观地理/属性快照（无凭据）。 */
  egress_geo?: AccountEgressGeo | null
  /** 外部代理池 AGY 3P 独立出口永久租约 ID。 */
  google_plan_egress_lease_id?: string | null
  /** 外部代理池 AGY 3P 独立出口代理节点 ID。 */
  google_plan_egress_proxy_id?: string | null
  /** 外部代理池 AGY 3P 独立出口客观地理/属性快照（无凭据）。 */
  google_plan_egress_geo?: AccountEgressGeo | null
  /** 是否已在该 AGY 账号上绑定第三方 Agent（Google Plan 3P）授权。 */
  google_plan_bound?: boolean
  /** 该 AGY 账号的第三方通道是否开启。 */
  google_plan_enabled?: boolean
  /** 该 AGY 账号的第三方通道优先级：inherit / third_party_first / agy_first。 */
  google_plan_priority?: GooglePlanPriority
  /** 已绑定的 Google Plan 3P 邮箱。 */
  google_plan_email?: string | null
  /** 已绑定的 Google Plan 3P 授权签发时间（RFC3339 或 Unix 秒字符串）。 */
  google_plan_auth_issued_at?: string | null
  /** 是否关闭该 AGY 账号的原 AGY 通道（true = 仅停 AGY，保留 3P 服务）。 */
  agy_disabled?: boolean
  /** 该 AGY 账号是否拥有可用的原生 AGY 凭证（false = 仅绑定 3P，无法开启 AGY 通道；旧后端缺失视为 true）。 */
  agy_has_credentials?: boolean
  /** Kilo 账号邮箱（Profile 快照，仅 provider='kilo' 非空）。 */
  kilo_email?: string | null
  /** Kilo 30 天 Refresh Token 签发时间（RFC3339）。 */
  kilo_auth_issued_at?: string | null
  /** Kilo 锁定的组织 ID（存在时作为 x-kilocode-organizationid）。 */
  kilo_organization_id?: string | null
  /** 最近一次实测 `/api/v1/models` BYOK 核验时间（RFC3339）。 */
  kilo_byok_verified_at?: string | null
  /** 最近一次核验确认的 ChatGPT BYOK 模型数量。 */
  kilo_byok_model_count?: number | null
  /** 最近一次核验是否确认支持 `gpt-6.3-astra`。 */
  kilo_has_gpt_6_3_astra?: boolean | null
  /** 最近一次核验确认的 BYOK 模型预览清单（最多 12 个）。 */
  kilo_byok_models_preview?: string[] | null
  /** 关联的池内 Codex (ChatGPT) 账号 ID（用于在面板实时展示 GPT 套餐与 5h/周额度）。 */
  kilo_linked_codex_account_id?: string | null
  /** 池外登记的关联 ChatGPT 邮箱。 */
  kilo_linked_gpt_email?: string | null
  /** 池外登记的关联 ChatGPT 套餐档位（pro / plus / go / team）。 */
  kilo_linked_gpt_plan?: KiloGptPlan | null
  /** 关联 ChatGPT 账号备注。 */
  kilo_linked_gpt_note?: string | null
}

export type KiloGptPlan = 'pro' | 'plus' | 'go' | 'team'

export type GooglePlanPriority = 'inherit' | 'third_party_first' | 'agy_first'

export type GooglePlanBlockedReason =
  | 'global_disabled'
  | 'pool_breaker'
  | 'protocol_guard'

/** AGY 账号内嵌第三方 Agent（Google Plan 3P）通道运行态。 */
export interface GooglePlanLaneStatus {
  bound: boolean
  enabled: boolean
  priority: GooglePlanPriority
  agy_disabled: boolean
  disabled: boolean
  reason: AccountUnavailableReason | string
  cooldown_remaining_secs: number
  in_flight: number
  quota: AccountQuota | null
  /** 综合单账号开关、全局开关、池熔断与协议守卫后的最终可路由状态；旧 worker 可能缺失。 */
  effective_routable?: boolean
  /** 全局/池级拦截原因（global_disabled / pool_breaker / protocol_guard）；null/缺失表示未被池级拦截。 */
  blocked_reason?: GooglePlanBlockedReason | string | null
}

/** POST /accounts 请求体（注意：这里的分组字段叫 `group`，PATCH 才是 `group_name`）。 */
export interface CreateAccountPayload {
  account_id: string
  group?: string
  provider?: string
  max_concurrency?: number
  /** 调度优先级：数值越小越优先，缺省 100（不传则由后端按 100 处理）。 */
  priority?: number
  extra?: Record<string, unknown>
  /** 出口网关选择：''/'direct'=直连；'auto'=自动随机分配；数字字符串=egress_pool 索引。 */
  egress?: string
  /**
   * claude-dario 专用：粘贴 CC .credentials.json 全文。
   * 后端解析 claudeAiOauth 块并并入 extra（access_token / refresh_token / expires_at）。
   */
  credentials_json?: string
  /**
   * claude-dario 专用:把号放到哪台子机(`extra.dario_node`)。
   * 只能建号时指定,之后不可改;子机号不设出口代理(用子机本机 IP 直连)。
   */
  node?: string
  /** kilo 专用：显式确认允许服务器直连（无独立出口代理）上号；缺省 false（fail-closed）。 */
  allow_direct?: boolean
}

/**
 * PATCH /accounts/{id}：extra 传了默认整体替换（凭据轮换），不传不动。
 * 替换受凭据丢失守卫：新 extra 丢掉已有的 access_token/refresh_token 会被 400，
 * 除非同时传 `allow_credential_drop: true`；只想改个别字段用 `extra_merge: true`。
 */
export interface UpdateAccountPayload {
  /** '' = 移出分组。 */
  group_name?: string
  max_concurrency?: number
  disabled?: boolean
  /** 调度优先级：数值越小越优先，缺省 100。不传=不动；走后端定点合并，绝不碰凭据。 */
  priority?: number
  extra?: Record<string, unknown>
  /** true = extra 按键合并（未传字段保留）；缺省 = 整体替换。 */
  extra_merge?: boolean
  /** 替换模式下确认丢弃凭据（守卫要求）。 */
  allow_credential_drop?: boolean
  /**
   * 出口代理 URL。
   * - 非空字符串 = 设置该账号代理
   * - 空字符串 `""` = 清除（走全局默认）
   * - 不传 = 不动
   * 注意：不要传 null，后端以 null 表示"不修改"。
   */
  proxy_url?: string
  /** 排队开关。不传=不动；走后端定点合并，绝不碰凭据。 */
  queue_enabled?: boolean
  /**
   * 模型白名单（逗号分隔串，UI 输入形态）。
   * - 非空 = 设置（后端校验：通配符只许末尾、非法字符 400；规范化成 JSON 数组落库）
   * - 空字符串 `""` = 清除（不限）
   * - 不传 = 不动
   * 走后端定点合并，绝不碰凭据。
   */
  model_allowlist?: string
  /**
   * 上游驱动形态（cursor 专用）。
   * - `'cli'` = 子进程驱动 cursor-agent
   * - 空字符串 `""` = 清除（回默认线协议）
   * - 不传 = 不动
   * 走后端定点合并，绝不碰凭据；认不出的值后端 400。
   */
  driver?: string
  /**
   * 池钉（cursor 专用）。
   * - `'bot'` = 只烧 Bot 周池；`'api'` = 只烧月池（auto/api）
   * - 空字符串 `""` = 清除（回缺省混合）
   * - 不传 = 不动
   * 走后端定点合并，绝不碰凭据；认不出的值后端 400。
   */
  pool?: string
  /**
   * Kiro 上游端点。空字符串 `""` = 清除（回未指定）；不传 = 不动。
   * 可写取值只有 responses / auto / generate，旧端点 q 等旧取值后端 400。
   * 走后端定点合并，绝不碰凭据；认不出的值后端 400。
   */
  kiro_endpoint?: string
  /**
   * 中档优先目标负载。正数 = 开启；`0` = 关闭；不传 = 不动。
   * 后端只收 (0, 64]，超出 400。
   */
  preferred_load?: number
  /** FREE 号也派付费模型。不传 = 不动。 */
  allow_paid_models?: boolean
  /** 从外部 `gw-egress` 手动选定/更换主出口代理节点（传 `proxy_id`；与 `proxy_url` 互斥）。 */
  egress_proxy_id?: string
  /** 开启/关闭 AGY 账号内嵌的第三方 Agent（3P）通道。 */
  google_plan_enabled?: boolean
  /** 设置 AGY 账号的第三方通道优先级。 */
  google_plan_priority?: GooglePlanPriority
  /** 开启/关闭 AGY 账号的原 AGY 通道（true = 关闭 AGY）。 */
  agy_disabled?: boolean
  /** 定点更新 AGY 账号内置 3P 通道独立代理：空字符串清除，掩码哨兵保留，非空合法 URL 设置。 */
  google_plan_proxy_url?: string
  /** 解绑该 AGY 账号的第三方 3P 授权。 */
  unbind_google_plan?: boolean
  /** 从外部 `gw-egress` 手动选定/更换 AGY 内置 3P 独立出口代理节点（传 `proxy_id`；与 `google_plan_proxy_url` 互斥）。 */
  google_plan_egress_proxy_id?: string
}

/** worker 侧账号不可用原因枚举（'' = 无）。 */
export type AccountUnavailableReason =
  | ''
  | 'rate_limited'
  | 'empty_response'
  | 'quota_exhausted'
  | 'quota_window'
  | 'invalid_refresh_token'
  | 'too_many_failures'
  | 'temporarily_suspended'
  | 'suspended_retired'
  | 'config'

/** 一个用量窗口(如 dario 的 5h / 7d 滚动窗口),利用率%。 */
export interface QuotaWindow {
  /** 窗口标签,如 "5h" / "7d"。 */
  label: string
  /** 已用利用率(0–100+,可超 100 = 已进 overage)。 */
  percent_used: number
  /** 该窗口重置的 unix 秒(可空)。 */
  reset_at?: number | null
  /** 窗口长度(秒);reset_at - window_secs = 窗口起点。缺省 = provider 未声明。 */
  window_secs?: number | null
  /** 本窗口额度管哪些模型(落库模型名前缀,如 "gemini-");缺省 = 未声明。 */
  model_prefixes?: string[]
  /** 在 model_prefixes 里再排除的前缀(Pro 号 Gemini 池不含独立额度的 argon)。 */
  exclude_prefixes?: string[]
  /** 上游配额的实际观测时间；读取 Worker 缓存不会刷新这个时间。 */
  observed_at?: number | null
}

/** 账号配额只读快照;尚未查到时为 null。Kiro=积分(used/limit);Cursor=官方账期美元;dario=利用率窗口(windows)。 */
export interface AccountQuota {
  /** 已用额度(Credits)。 */
  used: number
  /** 额度上限。 */
  limit: number
  /** 剩余 = limit - used(可为负:超额账号显示已超出多少)。 */
  remaining: number
  /** 已用百分比(可超 100 = 已进 overage)。 */
  percent_used: number
  /** 订阅/单位标签(如 KIRO PRO),可空。 */
  label?: string | null
  /** 多窗口利用率(dario 的 5h/7d);空/缺省 = 基于积分的 provider(Kiro),走 remaining/limit 显示。 */
  windows?: QuotaWindow[]
  /** Claude 重置卡；null/缺省表示未知，不等于没有。 */
  reset_cards?: ResetCards | null
  /** 超额(on-demand)额度;null/缺省 = 该 provider 无此概念或未查到。 */
  on_demand?: OnDemandQuota | null
  /**
   * 账号档位('FREE' / 'PAID' / provider 档位名);null/缺省 = 判不出来。
   *
   * 为什么要单列一栏:被上游**降级成 FREE** 的号,`used`/`limit` 会一起变成 0
   * (免费号没有套餐内额度字段),面板上和"配额查询失败"长得一模一样。
   * 有这一栏才能一眼分清"降级"和"查不到"。
   */
  plan_tier?: string | null
  /** 等效 Pro 额度份数(仅 AGY 精确档位:PRO=1, ULTRA 5X=5, ULTRA 20X=20;未知/裸 ULTRA 为 null)。 */
  quota_share?: number | null
  /** 可用重置卡张数(Codex);null/缺省 = 该 provider 无此概念或上游没给。 */
  reset_credits?: number | null
}

export interface ResetCards {
  eligible: boolean
  ineligible_reason: string | null
  checked_at: number
  next_grant_id: string | null
  grants: ResetGrant[]
}

export interface ResetGrant {
  id: string
  clears: string[]
  label: string | null
  resets_left: number
  starts_at: number | null
  expires_at: number | null
  paused: boolean
  usable_now: boolean
}

/**
 * 超额(on-demand / usage-based)额度快照。金额单位**美元**。
 *
 * 与 `AccountQuota.used/limit`(套餐内额度)是两笔独立的账:套餐用尽后才吃超额。
 * 目前只有 Cursor 有(`DashboardService/GetHardLimit` + `spendLimitUsage`)。
 */
export interface OnDemandQuota {
  /** 是否已开启超额。 */
  enabled: boolean
  /** 超额上限(美元);null = 未开启 / 不限额 / 上游未给。 */
  limit?: number | null
  /** 本账期已用超额(美元)。0 是正常值(未产生超额消费),不是"未知"。 */
  used: number
  /** 是否不限额(上游用 i32 上限表示)。 */
  unlimited: boolean
}

/** 一条 (账号,模型) 不可用标记(INVALID_MODEL_ID)的运行时快照。 */
export interface ModelUnavailableMark {
  model: string
  /** 标记剩余存活秒数(到期自动重探)。 */
  remaining_secs: number
}

/** GET /accounts/{id}/models/local 单个模型条目(静态目录 + 档位支持判断 + 已学标记)。 */
export interface AccountModelEntry {
  id: string
  /** 目录显示名；上游未给时为 null。 */
  display_name: string | null
  /** 该账号订阅档位是否静态支持此模型。 */
  supported: boolean
  /** 已学 INVALID_MODEL_ID 标记的剩余秒数（查询时快照）；无标记为 null（0 = 即将到期,仍算标记中）。 */
  mark_remaining_secs: number | null
  /** 后端结论:supported 且无标记。三态细分用 deriveModelAvailability 重算。 */
  available: boolean
}

/**
 * GET /accounts/{id}/models/local 响应：账号可用模型清单。
 * **纯本地认知**(未观察到拒绝 ≠ 上游保证),全程零上游调用。
 */
export interface AccountModelsLocalResult {
  account_id: string
  models: AccountModelEntry[]
  /** 目录外的标记(上游新模型/请求变体名打不中目录行),单独透出。 */
  off_catalog_marks: ModelUnavailableMark[]
}

export interface AccountRuntimeStatus {
  account_id: string
  priority: number
  disabled: boolean
  reason: AccountUnavailableReason
  cooldown_remaining_secs: number
  failure_count: number
  /** 旧 worker 或尚未采集时可能缺失；缺失是未知，不能折算成在途 0。 */
  available_permits?: number
  max_concurrency: number
  /** 配额(积分);null = 后台查询中/未取到。 */
  quota?: AccountQuota | null
  /** 等效 Pro 额度份数(仅 AGY 精确档位)。 */
  quota_share?: number | null
  /** 该号是否开了排队（worker 侧实时值；旧 worker 可能缺失 → 视为 false）。 */
  queue_enabled?: boolean
  /** 连续 suspend 退避档位；旧 worker 缺失 → undefined。 */
  suspend_streak?: number
  /** 是否处于复活观察期（单飞）；旧 worker 缺失 → undefined/false。 */
  probation?: boolean
  /** 当前生效的 (账号,模型) 不可用标记；旧 worker 缺失 → undefined（视为无标记）。 */
  model_unavailable?: ModelUnavailableMark[]
  /** 近 60 秒真实发出的调用数（滑动窗口 RPM）；旧 worker 缺失 → undefined。 */
  rpm_used?: number
  /** 当前生效的每分钟上限（账号 rpm_limit 与暖机上限取小）；null = 不限。 */
  rpm_limit?: number | null
  /** 活跃会话数（AGY 按缓存 TTL、Codex 按 30 分钟亲和窗口统计）；旧 worker 缺失 → undefined。 */
  active_threads?: number
  /** 该号生效的同时活跃会话上限（账号 extra.max_active_threads 优先，否则全局默认）；0 = 不限。 */
  thread_cap?: number
  /** AGY 账号内嵌第三方 Agent（Google Plan 3P）通道运行态。 */
  google_plan?: GooglePlanLaneStatus | null
}

/** 批量任务拦截里一条已判定的提示词模板（与后端 `gw_core::batch_guard::FlaggedView` 一致）。 */
export interface BatchGuardFlagged {
  /** 模板开头（前 40 字符）。 */
  head: string
  /** `rate` = 窗口内单轮请求数达到阈值；`manual` = 命中手动拉黑前缀。 */
  reason: 'rate' | 'manual'
  /** 判定时窗口内的单轮请求数（手动拉黑为 0）。 */
  count: number
  /** 判定后又来了多少条（含被拦的）。 */
  since: number
  remaining_secs: number
}

/** worker `/health` 的批量任务拦截实况。 */
export interface BatchGuardSnapshot {
  mode: 'off' | 'observe' | 'enforce'
  window_secs: number
  threshold: number
  batch_total: number
  blocked_total: number
  tracked: number
  /** 当前有效的已判定模板总数（`flagged` 最多列 50 条）。 */
  flagged_total: number
  flagged: BatchGuardFlagged[]
}

/**
 * 一个 worker 的排队实况。
 *
 * `capacity` 只统计**开了排队且当前可服务**的号的并发之和 —— 额度跑干/禁用的不计入。
 * 所以 `waiting/capacity` 是真实的拥挤度，不会因为库里躺着一堆跑干的号而虚高。
 */
export interface QueueStats {
  /** 此刻正在排队等冷却的请求数。 */
  waiting: number
  /** 队列容量（准入阈值）；`waiting` 触到它，新请求立刻 503 而不是排进来陪跑。 */
  capacity: number
  /** 开了排队开关的号数（不论当前是否可用）。 */
  enabled_accounts: number
  /**
   * **累计**进过排队的请求数（worker 启动以来）。
   * `waiting` 是瞬时值、几乎恒为 0（排队只在全组不可用时触发），看不出机制有没有在工作；
   * 累计值才能回答"这个开关到底救到人没有"。旧 worker 不返回 → 缺省视为 0。
   */
  queued_total?: number
  /**
   * **累计**被节流吸收的 429 次数。节流日志是 debug 级、线上看不到，这是它唯一的可观测面。
   */
  paced_total?: number
}

/** POST /accounts/import 请求体。 */
export interface ImportAccountsPayload {
  group_name?: string
  /** KiroManager 导出内容(原文字符串或已解析对象均可)。 */
  json: string
  /** 批量出口代理：非空时应用到本次导入的所有账号(API 直连用;UI 走 egress)。 */
  batch_proxy?: string
  /** 出口网关选择：''/'direct'=直连；'auto'=自动随机分配；数字字符串=egress_pool 索引。 */
  egress?: string
  /** Google Ultra 3P 导入解析不出任何出口代理时，显式确认直连风险才放行（缺省跳过）。 */
  allow_direct?: boolean
  /** 重新导入已绑定 3P 出口的号时，是否覆盖已有 google_plan_proxy（缺省不覆盖）。 */
  overwrite_google_plan_proxy?: boolean
}

/** POST /accounts/import-apikeys 请求体：粘贴的官方 API Key（ksk_）列表。 */
export interface ImportApiKeysPayload {
  group_name?: string
  /** 粘贴文本，每行一个 ksk_...（空白/逗号分隔均可）。 */
  keys: string
  /** 出口网关选择：''/'direct'=直连；'auto'=自动随机分配；数字字符串=egress_pool 索引。 */
  egress?: string
}

/** POST /accounts/import 单条结果。 */
export interface ImportAccountsItem {
  account_id: string
  action: 'created' | 'merged' | 'duplicate' | 'skipped'
  has_machine_id?: boolean
  machine_id_conflict?: boolean
  reason?: string
  /** 同邮箱撞 ID 而改了名的号:原本要用的 ID。 */
  derived_from?: string | null
  /** 导入通道标记；3P（Google Plan）导入的账号为 `'google-plan'`，跳过 AGY `/quota` 验活。 */
  import_lane?: string
}

/** POST /accounts/import 响应。 */
export interface ImportAccountsResult {
  created: number
  merged: number
  /** 库里已有、且这份导出没有任何可补字段 = 纯重复上号。老版本把它算进 skipped。 */
  duplicate?: number
  /** 真的没收下:非法 account_id / 并发已存在 / 同邮箱派生 ID 耗尽。 */
  skipped: number
  items: ImportAccountsItem[]
}

/** GET /accounts/runtime 单条：一个 worker 实例（按 group 服务）。 */
export interface AccountRuntimeInstance {
  instance: string
  group: string
  online: boolean
  accounts_status?: AccountRuntimeStatus[]
  /** 排队实况；旧 worker 不返回 → null/缺失，UI 需按“未知”降级而不是显示 0。 */
  queue?: QueueStats | null
  /** 批量任务拦截实况；旧 worker 不返回 → null/缺失。 */
  batch_guard?: BatchGuardSnapshot | null
}

/** 按 account_id 合并后的运行态条目。 */
export interface AccountRuntimeEntry {
  status: AccountRuntimeStatus
  online: boolean
}

/** 表格展示用的状态归一（配置 + 运行态 merge 的结果）。 */
export type AccountDisplayStatus =
  | { kind: 'disabled' }
  | { kind: 'offline' }
  | { kind: 'ok' }
  | { kind: 'probation' }
  | { kind: 'lane_blocked'; reason: string }
  | { kind: 'rate_limited'; secs: number }
  | { kind: 'empty_response'; secs: number }
  | { kind: 'suspended'; secs: number }
  | { kind: 'retired' }
  | { kind: 'quota_exhausted' }
  | { kind: 'quota_window'; secs: number }
  | { kind: 'invalid_refresh_token' }
  | { kind: 'too_many_failures' }

/**
 * 账号 ID 规则（与后端一致）：1–64 个 URL-safe 字符 [A-Za-z0-9._~-]。
 * 提交前先在客户端校验，避免一次必然 400 的请求。
 */
export const ACCOUNT_ID_PATTERN = /^[A-Za-z0-9._~-]{1,64}$/
