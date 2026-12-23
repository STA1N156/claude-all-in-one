import { api } from '@/lib/api'

import type {
  AccountModelsLocalResult,
  AccountQuota,
  AccountRow,
  AccountRuntimeInstance,
  CreateAccountPayload,
  ImportAccountsPayload,
  ImportAccountsResult,
  ImportApiKeysPayload,
  UpdateAccountPayload,
} from './types'

export async function fetchAccounts(): Promise<AccountRow[]> {
  const response = await api.get<AccountRow[]>('/accounts')
  return response.data
}

export async function fetchAccountsRuntime(): Promise<AccountRuntimeInstance[]> {
  const response = await api.get<AccountRuntimeInstance[]>('/accounts/runtime')
  return response.data
}

export async function redeemAccountResetCard(id: string, attempt: { grant_id: string; request_id: string }) {
  const response = await api.post<{ account_id: string; result: string }>(
    `/accounts/${encodeURIComponent(id)}/reset-card`, { ...attempt, confirmed: true }, { timeout: 65_000 },
  )
  if (typeof response.data.result !== 'string') throw new Error('Reset result was not confirmed')
  return response.data
}

export async function createAccount(payload: CreateAccountPayload): Promise<AccountRow> {
  const response = await api.post<AccountRow>('/accounts', payload)
  return response.data
}

export async function updateAccount(
  id: string,
  patch: UpdateAccountPayload,
): Promise<AccountRow> {
  const response = await api.patch<AccountRow>(`/accounts/${encodeURIComponent(id)}`, patch)
  return response.data
}

export async function deleteAccount(id: string): Promise<void> {
  await api.delete(`/accounts/${encodeURIComponent(id)}`)
}

export type AccountExportFormat = 'json' | 'key'

export async function exportAccount(id: string, format: AccountExportFormat): Promise<string> {
  const response = await api.post<{ data: string }>(`/accounts/${encodeURIComponent(id)}/export`, { format })
  if (typeof response.data.data !== 'string' || response.data.data === '') throw new Error('Empty account export')
  return response.data.data
}

export async function importAccounts(
  payload: ImportAccountsPayload,
): Promise<ImportAccountsResult> {
  const response = await api.post<ImportAccountsResult>('/accounts/import', payload)
  return response.data
}

export type OAuthProvider = 'claude-dario' | 'google-plan' | 'codex'

/** `POST /accounts/oauth/start` 入参：生成 authorize URL 并登记待完成会话。 */
export interface OAuthStartPayload {
  /** 新建预览模式可留空（刷出凭据后按邮箱自动推荐）；原位续签必填。 */
  account_id?: string
  group?: string
  /** 出口网关选择：""/"direct"=直连；"auto"=自动随机分配；数字=egress_pool 索引；"pool:<id|auto>"=外部代理池。 */
  egress?: string
  /** 可选显式手动代理 URL（与 node / 非 direct egress 互斥；Codex 仅支持 http:// 或 https://）。 */
  proxy?: string
  max_concurrency?: number
  /**
   * 放到哪台子机(空=本机)。给了就不选出口:换码由那台子机用它自己的 IP 发出,
   * 该号之后的刷新与对话也都在那台机器上。上号后不可改。
   */
  node?: string
  /** 对已有账号原位续签（沿用原组与原 proxy）。 */
  reauth?: boolean
  /** 目标 OAuth 提供方（如在已有 AGY 账号上绑定/续签 3P 时传 `'google-plan'`）。 */
  provider?: OAuthProvider
  /** google-plan 客户端身份 profile（默认 opencode）。 */
  client_profile?: string
  /** 显式确认允许无专属代理直连（用于 3P fail-closed 或 Codex 仅刷 RT 二次确认）。 */
  allow_direct?: boolean
}

export interface OAuthStartResult {
  provider?: string
  authorize_url: string
  /** 会话键 + CSRF 绑定；complete 时原样回传。 */
  state: string
  expires_in_sec: number
  reauth?: boolean
  direct_mint_only?: boolean
  max_concurrency?: number
  /** 后端解析并脱敏后的本次实际出口代理（若返回则优先展示）。 */
  proxy?: string | null
  resolved_proxy?: string | null
}

/** `POST /accounts/oauth/complete { preview: true }` 返回的凭据预览负载（暂存内存，尚未落库）。 */
export interface OAuthPreviewCredentials {
  refresh_token: string
  access_token?: string | null
  id_token?: string | null
  expires_at?: string | number | null
  last_refresh?: string | null
  chatgpt_account_id?: string | null
  email?: string | null
  plan_type?: string | null
  subscription_title?: string | null
  sub?: string | null
  auth_json?: Record<string, unknown> | null
}

export interface OAuthPreviewResult {
  preview: true
  commit_token: string
  expires_in_sec: number
  provider: string
  group: string
  account_id: string
  suggested_account_id?: string | null
  max_concurrency: number
  can_commit: boolean
  commit_block_reason?: string | null
  direct_mint_only?: boolean
  proxy?: string | null
  node?: string | null
  egress_from_pool?: boolean
  credentials: OAuthPreviewCredentials
}

export interface OAuthCommitPayload {
  commit_token: string
  account_id?: string
  max_concurrency?: number
}

export interface OAuthDiscardPayload {
  commit_token?: string
  state?: string
}

/** 生成 PKCE + authorize URL（不发任何网络），登记待完成上号会话。 */
export async function oauthStart(payload: OAuthStartPayload): Promise<OAuthStartResult> {
  const response = await api.post<OAuthStartResult>('/accounts/oauth/start', payload)
  return response.data
}

/** 用 code 换 token（扇给目标组 worker，走该组 egress）并直接落库/原位续签，返回账号（脱敏）。 */
export async function oauthComplete(state: string, code: string): Promise<AccountRow> {
  const response = await api.post<AccountRow>(
    '/accounts/oauth/complete',
    { state, code },
    { timeout: 90_000 },
  )
  return response.data
}

/** 两段式换码预览：换出 RT 与凭据后先展示给操作员，暂不落库，由其选择上号或放弃关闭。 */
export async function oauthCompletePreview(
  state: string,
  code: string,
): Promise<OAuthPreviewResult> {
  const response = await api.post<OAuthPreviewResult>(
    '/accounts/oauth/complete',
    { state, code, preview: true },
    { timeout: 90_000 },
  )
  return response.data
}

/** 确认将预览中的 OAuth 凭据正式上号落库，返回新账号（脱敏）。 */
export async function oauthCommit(payload: OAuthCommitPayload): Promise<AccountRow> {
  const response = await api.post<AccountRow>('/accounts/oauth/commit', payload)
  return response.data
}

/** 放弃待授权或待确认预览会话，立即清空内存凭据并释放暂持代理池租约。 */
export async function oauthDiscard(payload: OAuthDiscardPayload): Promise<{ discarded: boolean }> {
  const response = await api.post<{ discarded: boolean }>('/accounts/oauth/discard', payload)
  return response.data
}

/** `POST /accounts/cursor/login/start` 入参：登记一个 Cursor 官方登录（PKCE + 轮询）会话。 */
export interface CursorLoginStartPayload {
  account_id: string
  group?: string
  /** 出口网关选择：""/"direct"=直连；"auto"=自动随机分配；数字=egress_pool 索引。 */
  egress?: string
  max_concurrency?: number
  /** 建号时的调度优先级种子（缺省后端按 100=低）。 */
  priority?: number
}

export interface CursorLoginStartResult {
  login_url: string
  /** 会话标识，后续 poll 原样回传。不是密钥，但也不进 URL/日志。 */
  flow_id: string
  /** 会话有效期（秒），即前端轮询的上限窗口。 */
  expires_in_sec: number
  /** 后端建议的轮询间隔（秒）。 */
  poll_interval_sec: number
}

/** 生成 Cursor 登录链接并登记会话（纯本地，不发上游；重名 409 在此前置拦截）。 */
export async function cursorLoginStart(
  payload: CursorLoginStartPayload,
): Promise<CursorLoginStartResult> {
  const response = await api.post<CursorLoginStartResult>(
    '/accounts/cursor/login/start',
    payload,
  )
  return response.data
}

/**
 * `POST /accounts/cursor/login/poll` 的结果：
 * - 200 pending → `{ done: false }`（继续轮询）
 * - 201 done    → `{ done: true, account }`（账号已落库，body 即账号行）
 * 错误（502 瞬时 / 4xx 终态）走 axios 异常，由调用方按状态码决策。
 */
export type CursorLoginPollResult = { done: false } | { done: true; account: AccountRow }

/** 问一次「授权好了吗」。done 时会话随即失效，不可再 poll。 */
export async function cursorLoginPoll(flowId: string): Promise<CursorLoginPollResult> {
  const response = await api.post<AccountRow>('/accounts/cursor/login/poll', {
    flow_id: flowId,
  })
  if (response.status === 201) return { done: true, account: response.data }
  return { done: false }
}

/** `POST /kilo/device-auth/start` 入参：经绑定出口发起 Kilo Device Code 授权或原位 30 天续签。 */
export interface KiloDeviceAuthStartPayload {
  account_id?: string
  group?: string
  max_concurrency?: number
  priority?: number
  /** 显式手动代理 URL（与 egress 互斥）。 */
  proxy?: string
  /** 出口网关选择：""/"direct" / "auto" / 数字索引 / "pool:<id|auto>"。 */
  egress?: string
  /** H1 fail-closed 保护：未配置代理时必须显式确认 `allow_direct: true`。 */
  allow_direct?: boolean
  /** true = 对已有 kilo 账号执行原位续签（保留 machine_id 与既有出口，除非显式更换）。 */
  reauth?: boolean
  /** 可选关联池内 codex 账号 ID；空串表示显式清除。 */
  linked_codex_account_id?: string
  /** 可选池外登记的关联 GPT 邮箱。 */
  linked_gpt_email?: string
  /** 可选池外登记的关联 GPT 套餐（pro / plus / go / team）。 */
  linked_gpt_plan?: string
  /** 可选关联 GPT 备注。 */
  linked_gpt_note?: string
}

export interface KiloDeviceAuthStartResult {
  session_id: string
  user_code: string
  verification_uri: string
  verification_uri_complete?: string | null
  expires_in: number
  interval: number
  egress: string
  reauth: boolean
}

export interface KiloDeviceAuthPollPayload {
  session_id: string
  account_id?: string
  /** true = 两段式刷 RT 预览模式：先返还明文 RT + DPoP 私钥供复制，暂不写入号池。 */
  preview?: boolean
}

export interface KiloPreviewCredentials {
  refresh_token: string
  dpop_key: string
  machine_id: string
  access_token?: string | null
  expires_at?: string | null
  auth_issued_at?: string | null
  email?: string | null
  organization_id?: string | null
  kilo_sub?: string | null
  auth_json?: Record<string, unknown> | null
}

export interface KiloDeviceAuthPreviewResult {
  status: 'preview'
  preview: true
  commit_token: string
  expires_in_sec: number
  provider: string
  group: string
  account_id: string
  suggested_account_id?: string | null
  max_concurrency: number
  can_commit: boolean
  commit_block_reason?: string | null
  proxy?: string | null
  egress?: string | null
  egress_from_pool?: boolean
  byok_model_count: number
  has_gpt_6_3_astra: boolean
  byok_models: string[]
  credentials: KiloPreviewCredentials
}

export interface KiloDeviceAuthApprovedResult {
  status: 'approved'
  reauth: boolean
  account: AccountRow
  byok_model_count: number
  has_gpt_6_3_astra: boolean
  byok_models: string[]
}

export type KiloDeviceAuthPollResult =
  | {
      status: 'pending'
      interval: number
      expires_in_remaining: number
    }
  | {
      status: 'slow_down'
      interval: number
      expires_in_remaining: number
    }
  | KiloDeviceAuthPreviewResult
  | KiloDeviceAuthApprovedResult

export interface KiloDeviceAuthCommitPayload {
  commit_token: string
  account_id?: string
  group?: string
  max_concurrency?: number
  priority?: number
}

export interface KiloDeviceAuthDiscardPayload {
  session_id?: string
  commit_token?: string
}

/** 发起 Kilo UTS Device Authorization（走账号专属出口 + Bun 1.4.4 TLS 栈）。 */
export async function kiloDeviceAuthStart(
  payload: KiloDeviceAuthStartPayload,
): Promise<KiloDeviceAuthStartResult> {
  const response = await api.post<KiloDeviceAuthStartResult>('/kilo/device-auth/start', payload, {
    timeout: 45_000,
  })
  return response.data
}

/** 轮询 Kilo Device Code 授权；`preview: true` 时返回明文 RT+DPoP 预览，否则直接原子落库。 */
export async function kiloDeviceAuthPoll(
  payload: KiloDeviceAuthPollPayload,
): Promise<KiloDeviceAuthPollResult> {
  const response = await api.post<KiloDeviceAuthPollResult>('/kilo/device-auth/poll', payload, {
    timeout: 60_000,
  })
  return response.data
}

/** 确认将预览中的 Kilo RT + DPoP 凭据正式上号落库。 */
export async function kiloDeviceAuthCommit(
  payload: KiloDeviceAuthCommitPayload,
): Promise<KiloDeviceAuthApprovedResult> {
  const response = await api.post<KiloDeviceAuthApprovedResult>('/kilo/device-auth/commit', payload)
  return response.data
}

/** 放弃待授权或待确认的 Kilo Device Code 预览会话，立即清空内存凭据并释放代理池租约。 */
export async function kiloDeviceAuthDiscard(
  payload: KiloDeviceAuthDiscardPayload,
): Promise<{ discarded: boolean }> {
  const response = await api.post<{ discarded: boolean }>('/kilo/device-auth/discard', payload)
  return response.data
}

export async function importApiKeys(
  payload: ImportApiKeysPayload,
): Promise<ImportAccountsResult> {
  const response = await api.post<ImportAccountsResult>('/accounts/import-apikeys', payload)
  return response.data
}

/** 人工救号：清 worker 内存里的运行时禁用/冷却/失败计数（配置层 disabled 不动）。 */
export async function resetAccount(id: string): Promise<void> {
  await api.post(`/accounts/${encodeURIComponent(id)}/reset`)
}

/** 仅重置 AGY 账号内嵌第三方（3P）通道的运行时禁用/冷却/失败计数，不动原 AGY 通道。 */
export async function resetAccountGooglePlan(id: string): Promise<void> {
  await api.post(`/accounts/${encodeURIComponent(id)}/reset-google-plan`)
}

/** `POST /accounts/{id}/refresh` 的结果：强制刷新 token 成功后回新 access_token 的有效期。 */
export interface RefreshAccountResult {
  refreshed: boolean
  account_id: string
  /** 新 access_token 过期时刻（RFC3339）；上游未给则 null。绝不回传 token 明文。 */
  expires_at: string | null
}

/**
 * 人工强制刷新该账号 token（rt→at 换一次）。这是后台轮询本就在做的 OIDC 交换，
 * **不是** chat，不触发风控；可用于验证 refresh_token 仍可用 / 轮换 rt 后立即生效。
 */
export async function refreshAccount(id: string): Promise<RefreshAccountResult> {
  const response = await api.post<RefreshAccountResult>(
    `/accounts/${encodeURIComponent(id)}/refresh`,
  )
  return response.data
}

/** `POST /accounts/{id}/quota` 的结果：按需验活（刷新 token + 查配额，只读）。 */
export interface VerifyQuotaResult {
  verified: boolean
  account_id: string
  /** 配额快照；verified=false 且为 null = 账号可刷新但上游无配额数据。 */
  quota: AccountQuota | null
}

/**
 * 按需验活：让持有方 worker 确保 token 有效（必要时刷新）并查一次配额
 * （getUsageLimits）。全程只读、**绝不发 chat**；死号在此处现形（403/invalid_grant）。
 */
export async function fetchAccountQuotaNow(id: string): Promise<VerifyQuotaResult> {
  const response = await api.post<VerifyQuotaResult>(
    `/accounts/${encodeURIComponent(id)}/quota`,
  )
  return response.data
}

/** `POST /accounts/{id}/on-demand` 的结果。 */
export interface SetOnDemandResult {
  ok: boolean
  account_id: string
  /** 设置后回读的配额（含新的 on_demand）；回读失败时为 null（设置本身已成功）。 */
  quota: AccountQuota | null
}

/**
 * 设置账号的超额（on-demand）额度上限。`limitUsd = 0`/`null` = **关闭**超额。
 *
 * ⚠️ **写**操作：改的是上游账号的计费设置，开启后套餐用尽会产生真实费用。
 * 未绑支付方式的号上游会拒（"Payment method required"），错误原文会透出。
 * 目前只有 Cursor 支持。
 */
export async function setAccountOnDemand(
  id: string,
  limitUsd: number | null,
): Promise<SetOnDemandResult> {
  const response = await api.post<SetOnDemandResult>(
    `/accounts/${encodeURIComponent(id)}/on-demand`,
    { limit_usd: limitUsd },
  )
  return response.data
}

/** `POST /accounts/{id}/reset-credit` 的结果。 */
export interface ResetCreditResult {
  ok: boolean
  account_id: string
  /** 上游结果码：reset / nothing_to_reset / no_credit / already_redeemed（未知值原样）。 */
  code: string
  windows_reset: number
  /** 用卡后回读的配额；回读失败时为 null（用卡本身已完成）。 */
  quota: AccountQuota | null
}

/**
 * 用掉该号的**一张**重置卡（Codex），清空 5h/周窗口。
 *
 * ⚠️ 不可逆的写操作：卡用掉就没了。只在弹窗二次确认后调用。
 * `redeemRequestId` 是幂等键：同一次确认的所有重试必须复用同一个值，上游才会对
 * 重复提交回 already_redeemed 而不是再扣一张。
 */
export async function consumeAccountResetCredit(
  id: string,
  redeemRequestId: string,
): Promise<ResetCreditResult> {
  const response = await api.post<ResetCreditResult>(
    `/accounts/${encodeURIComponent(id)}/reset-credit`,
    { redeem_request_id: redeemRequestId },
    { timeout: 70_000 },
  )
  return response.data
}

/** `POST /accounts/{id}/test-chat` 的结果。 */
export interface TestChatResult {
  ok: boolean
  account_id: string
  model: string
  text: string
  truncated: boolean
  ttfb_ms: number | null
  elapsed_ms: number
  input_tokens: number
  output_tokens: number
  /** 失败阶段：credential / rpm_limited / connect / stream；成功为 null。 */
  stage: string | null
  error_kind: string | null
  error: string | null
}

/**
 * 单号对话测试：钉住该号、**经 caio 自己的上游通道**发一条消息（同号同出口、报文规整与真实流量一致）。
 * 会消耗该号真实额度；后端串行 + 受 RPM 闸门约束。
 */
export async function testChatAccount(id: string, model: string, prompt: string): Promise<TestChatResult> {
  const response = await api.post<TestChatResult>(
    `/accounts/${encodeURIComponent(id)}/test-chat`,
    { model, prompt },
    { timeout: 160_000 },
  )
  return response.data
}

/**
 * 账号可用模型清单（`GET /accounts/{id}/models/local`）。
 * **纯本地、零上游调用**（静态目录 × 档位支持 − 已学模型标记），可以随便点；
 * 上游真相要用「拉目录 / 探针」验证。404 = 没有 worker 持有该账号。
 */
export async function getAccountModelsLocal(id: string): Promise<AccountModelsLocalResult> {
  const response = await api.get<AccountModelsLocalResult>(
    `/accounts/${encodeURIComponent(id)}/models/local`,
  )
  return response.data
}
