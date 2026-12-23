import {
  deriveAccountStatus,
  deriveAccountTier,
  parseGooglePlanIssuedAtSecs,
} from './lib'
import type {
  AccountDisplayStatus,
  AccountRow,
  AccountRuntimeEntry,
  KiloGptPlan,
  QuotaWindow,
} from './types'

export const KILO_AUTH_LIFETIME_SECS = 30 * 86_400

export const KILO_GPT_PLAN_OPTIONS: readonly KiloGptPlan[] = ['pro', 'plus', 'go', 'team']

export type KiloGptLinkMode = 'codex' | 'codex_missing' | 'external' | 'none'

/** Kilo 账号在面板上的 GPT 关联与 BYOK/RT 聚合视图（纯本地聚合，零额外上游探测）。 */
export interface KiloGptLinkView {
  mode: KiloGptLinkMode
  /** 关联的池内 Codex 账号 ID（当填写了 linked_codex_account_id 时）。 */
  codexAccountId: string | null
  /** 关联 Codex 账号行（仅 mode === 'codex' 时存在）。 */
  codexRow: AccountRow | null
  /** 关联 Codex 账号的实时运行态（来自同一个 /accounts/runtime 轮询缓存）。 */
  codexRuntime?: AccountRuntimeEntry
  /** 关联 Codex 账号的聚合展示状态。 */
  codexStatus: AccountDisplayStatus | null
  /** 关联 Codex 账号的实时套餐档位（PRO / PLUS / BUSINESS 等）。 */
  codexTier: string | null
  /** 关联的 GPT 邮箱（优先取池内 Codex 账号邮箱，回落手工登记的 linked_gpt_email）。 */
  gptEmail: string | null
  /** 展示用 GPT 套餐档位（优先取池内 Codex 实时档位，回落手工登记的 linked_gpt_plan）。 */
  gptPlan: string | null
  /** 关联 Codex 账号的实时 5h/周用量窗口（仅 mode === 'codex' 且 worker 在线时非空）。 */
  codexWindows: QuotaWindow[]
  /** 手工登记的关联 GPT 备注。 */
  note: string | null
  /** 与当前启用中 Kilo 号共享同一 GPT/Codex 绑定的其他启用中 Kilo 账号 ID 列表（用于防超额共绑提醒）。 */
  duplicatePeerIds: string[]
  /** 当前 Kilo 账号与其关联的池内 Codex 账号是否使用了不同出口代理（同一用户同时用 Kilo 与 Codex 建议保持同出口）。 */
  differsProxyFromCodex: boolean
  /** Kilo 账号邮箱（Profile 快照）。 */
  kiloEmail: string | null
  /** 最近一次 BYOK 模型目录核验快照。 */
  byokModelCount: number | null
  hasGpt63Astra: boolean | null
  byokModelsPreview: string[]
  byokVerifiedAt: string | null
  /** Kilo 30 天 Refresh Token 过期时间戳（Unix 秒）；基于 kilo_auth_issued_at + 30d。 */
  authExpiresAtSec: number | null
}

function nonEmptyString(value: unknown): string | null {
  if (typeof value !== 'string') return null
  const trimmed = value.trim()
  return trimmed !== '' ? trimmed : null
}

export function formatKiloGptPlanLabel(plan: string | null | undefined): string | null {
  const s = nonEmptyString(plan)
  if (!s) return null
  switch (s.toLowerCase()) {
    case 'pro':
      return 'PRO'
    case 'plus':
      return 'PLUS'
    case 'go':
      return 'GO'
    case 'team':
      return 'TEAM'
    default:
      return s.toUpperCase()
  }
}

export function readKiloLinkedCodexId(row: AccountRow | null | undefined): string | null {
  return (
    nonEmptyString(row?.kilo_linked_codex_account_id) ??
    nonEmptyString(row?.extra?.linked_codex_account_id)
  )
}

export function readKiloLinkedGptEmail(row: AccountRow | null | undefined): string | null {
  return nonEmptyString(row?.kilo_linked_gpt_email) ?? nonEmptyString(row?.extra?.linked_gpt_email)
}

export function readKiloLinkedGptPlan(row: AccountRow | null | undefined): string | null {
  return nonEmptyString(row?.kilo_linked_gpt_plan) ?? nonEmptyString(row?.extra?.linked_gpt_plan)
}

export function readKiloLinkedGptNote(row: AccountRow | null | undefined): string | null {
  return nonEmptyString(row?.kilo_linked_gpt_note) ?? nonEmptyString(row?.extra?.linked_gpt_note)
}

function readCodexEmail(codexRow: AccountRow): string | null {
  return nonEmptyString(codexRow.extra?.email) ?? nonEmptyString(codexRow.extra?.account_email)
}

function extractNormalizedProxyTarget(row: AccountRow): {
  proxyId: string | null
  hostPort: string | null
} {
  const proxyId =
    nonEmptyString(row.egress_proxy_id) ?? nonEmptyString(row.extra?.egress_proxy_id)
  const rawUrl = nonEmptyString(row.extra?.proxy)
  if (!rawUrl) {
    return { proxyId, hostPort: null }
  }
  const withoutScheme = rawUrl.replace(/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//, '')
  const authority = withoutScheme.split(/[/?#]/, 1)[0] ?? ''
  const atIdx = authority.lastIndexOf('@')
  const hostPort = (atIdx >= 0 ? authority.slice(atIdx + 1) : authority).trim().toLowerCase()
  return { proxyId, hostPort: hostPort !== '' ? hostPort : null }
}

function accountsDifferProxy(a: AccountRow, b: AccountRow): boolean {
  const pa = extractNormalizedProxyTarget(a)
  const pb = extractNormalizedProxyTarget(b)
  const aHas = pa.proxyId !== null || pa.hostPort !== null
  const bHas = pb.proxyId !== null || pb.hostPort !== null
  if (!aHas && !bHas) return false
  if (pa.proxyId !== null && pb.proxyId !== null && pa.proxyId === pb.proxyId) {
    return false
  }
  if (pa.hostPort !== null && pb.hostPort !== null && pa.hostPort === pb.hostPort) {
    return false
  }
  return true
}

/**
 * 为所有 Kilo 账号构建本地聚合视图：
 * - 关联池内 `codex` 账号时，直接读取其邮箱、套餐档位、运行状态与实时 5h/周用量窗口（零额外网络调用）；
 * - 关联 `codex` 已被删除时标记 `codex_missing`；
 * - 未关联池内 `codex` 但填写了池外 GPT 邮箱/套餐/备注时标记 `external`；
 * - 对所有**启用中**的 Kilo 账号检测是否重复绑定同一 Codex 账号或同一 GPT 邮箱（忽略大小写），给出共绑提醒。
 */
export function resolveKiloGptLinks(
  allAccounts: readonly AccountRow[],
  runtimeByAccount: Map<string, AccountRuntimeEntry>,
): Map<string, KiloGptLinkView> {
  const codexById = new Map<string, AccountRow>()
  const kiloRows: AccountRow[] = []
  for (const row of allAccounts) {
    if (row.provider === 'codex') {
      codexById.set(row.account_id, row)
    } else if (row.provider === 'kilo') {
      kiloRows.push(row)
    }
  }

  // 第一轮：按规范化绑定键收集启用中的 Kilo 账号，用于识别重复绑定同一 ChatGPT 额度池。
  const codexOwners = new Map<string, string[]>()
  const emailOwners = new Map<string, string[]>()
  const resolvedMeta = new Map<
    string,
    { codexId: string | null; codexRow: AccountRow | null; effectiveEmail: string | null }
  >()

  for (const row of kiloRows) {
    const codexId = readKiloLinkedCodexId(row)
    const codexRow = codexId !== null ? (codexById.get(codexId) ?? null) : null
    const manualEmail = readKiloLinkedGptEmail(row)
    const effectiveEmail = (codexRow ? readCodexEmail(codexRow) : null) ?? manualEmail
    resolvedMeta.set(row.account_id, { codexId, codexRow, effectiveEmail })

    if (row.disabled) continue
    if (codexId !== null) {
      const list = codexOwners.get(codexId) ?? []
      list.push(row.account_id)
      codexOwners.set(codexId, list)
    }
    if (effectiveEmail !== null) {
      const key = effectiveEmail.toLowerCase()
      const list = emailOwners.get(key) ?? []
      list.push(row.account_id)
      emailOwners.set(key, list)
    }
  }

  const out = new Map<string, KiloGptLinkView>()
  for (const row of kiloRows) {
    const meta = resolvedMeta.get(row.account_id)!
    const manualEmail = readKiloLinkedGptEmail(row)
    const manualPlan = readKiloLinkedGptPlan(row)
    const note = readKiloLinkedGptNote(row)

    let mode: KiloGptLinkMode = 'none'
    let codexRuntime: AccountRuntimeEntry | undefined
    let codexStatus: AccountDisplayStatus | null = null
    let codexTier: string | null = null
    let codexWindows: QuotaWindow[] = []

    if (meta.codexRow !== null) {
      mode = 'codex'
      codexRuntime = runtimeByAccount.get(meta.codexRow.account_id)
      codexStatus = deriveAccountStatus(meta.codexRow, codexRuntime)
      codexTier = deriveAccountTier(meta.codexRow, codexRuntime)
      codexWindows = codexRuntime?.online ? (codexRuntime.status.quota?.windows ?? []) : []
    } else if (meta.codexId !== null) {
      mode = 'codex_missing'
    } else if (manualEmail !== null || manualPlan !== null || note !== null) {
      mode = 'external'
    }

    const peerSet = new Set<string>()
    if (!row.disabled) {
      if (meta.codexId !== null) {
        for (const id of codexOwners.get(meta.codexId) ?? []) {
          if (id !== row.account_id) peerSet.add(id)
        }
      }
      if (meta.effectiveEmail !== null) {
        for (const id of emailOwners.get(meta.effectiveEmail.toLowerCase()) ?? []) {
          if (id !== row.account_id) peerSet.add(id)
        }
      }
    }

    const issuedAtSec = parseGooglePlanIssuedAtSecs(
      row.kilo_auth_issued_at ?? nonEmptyString(row.extra?.auth_issued_at),
    )
    const authExpiresAtSec = issuedAtSec !== null ? issuedAtSec + KILO_AUTH_LIFETIME_SECS : null

    const byokPreview = Array.isArray(row.kilo_byok_models_preview)
      ? row.kilo_byok_models_preview.filter((x): x is string => typeof x === 'string')
      : Array.isArray(row.extra?.byok_models_preview)
        ? (row.extra.byok_models_preview as unknown[]).filter(
            (x): x is string => typeof x === 'string',
          )
        : []

    const byokModelCount =
      typeof row.kilo_byok_model_count === 'number'
        ? row.kilo_byok_model_count
        : typeof row.extra?.byok_model_count === 'number'
          ? row.extra.byok_model_count
          : null

    const hasGpt63Astra =
      typeof row.kilo_has_gpt_6_3_astra === 'boolean'
        ? row.kilo_has_gpt_6_3_astra
        : typeof row.extra?.has_gpt_6_3_astra === 'boolean'
          ? row.extra.has_gpt_6_3_astra
          : null

    out.set(row.account_id, {
      mode,
      codexAccountId: meta.codexId,
      codexRow: meta.codexRow,
      codexRuntime,
      codexStatus,
      codexTier,
      gptEmail: meta.effectiveEmail,
      gptPlan: codexTier ?? formatKiloGptPlanLabel(manualPlan),
      codexWindows,
      note,
      duplicatePeerIds: [...peerSet].sort(),
      differsProxyFromCodex:
        meta.codexRow !== null ? accountsDifferProxy(row, meta.codexRow) : false,
      kiloEmail: nonEmptyString(row.kilo_email) ?? nonEmptyString(row.extra?.email),
      byokModelCount,
      hasGpt63Astra,
      byokModelsPreview: byokPreview,
      byokVerifiedAt:
        nonEmptyString(row.kilo_byok_verified_at) ?? nonEmptyString(row.extra?.byok_verified_at),
      authExpiresAtSec,
    })
  }

  return out
}

/** 构造 Kilo 30 天 RT 到期离线回落窗口（worker 暂离线但账号行已有 kilo_auth_issued_at 时展示）。 */
export function deriveKiloFallbackAuthWindow(
  view: KiloGptLinkView | undefined,
  nowSec = Math.floor(Date.now() / 1000),
): QuotaWindow | null {
  if (!view || view.authExpiresAtSec == null) return null
  const issuedAtSec = view.authExpiresAtSec - KILO_AUTH_LIFETIME_SECS
  const elapsed = Math.min(Math.max(0, nowSec - issuedAtSec), KILO_AUTH_LIFETIME_SECS)
  return {
    label: '30d_auth',
    percent_used: (elapsed / KILO_AUTH_LIFETIME_SECS) * 100,
    reset_at: view.authExpiresAtSec,
    window_secs: KILO_AUTH_LIFETIME_SECS,
  }
}

/** 直接从 AccountRow 推导 Kilo 离线 30 天 RT 回落窗口（供移动端 poolNames 聚合使用）。 */
export function deriveKiloFallbackAuthWindowFromRow(
  row: AccountRow,
  nowSec = Math.floor(Date.now() / 1000),
): QuotaWindow | null {
  if (row.provider !== 'kilo') return null
  const issuedAtSec = parseGooglePlanIssuedAtSecs(
    row.kilo_auth_issued_at ?? nonEmptyString(row.extra?.auth_issued_at),
  )
  if (issuedAtSec === null) return null
  const expiresAtSec = issuedAtSec + KILO_AUTH_LIFETIME_SECS
  const elapsed = Math.min(Math.max(0, nowSec - issuedAtSec), KILO_AUTH_LIFETIME_SECS)
  return {
    label: '30d_auth',
    percent_used: (elapsed / KILO_AUTH_LIFETIME_SECS) * 100,
    reset_at: expiresAtSec,
    window_secs: KILO_AUTH_LIFETIME_SECS,
  }
}
