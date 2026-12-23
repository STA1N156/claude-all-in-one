import { useState } from 'react'
import { FileJson, Gauge, HeartPulse, KeyRound, ListChecks, MessageSquare, Pencil, RefreshCw, Ticket, Trash2 } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import type { ResponsiveAction } from '@/components/ui/responsive-table'
import { Skeleton } from '@/components/ui/skeleton'
import { TD, TR } from '@/components/ui/table'
import { GroupChip } from '@/features/groups/components/GroupChip'
import {
  formatEgressGeoShort,
  formatEgressGeoTooltip,
} from '@/features/egress-pool/components/EgressPoolPicker'
import type { WindowCost } from '@/features/usage/types'
import { useI18n } from '@/lib/i18n'
import { cn, formatCompact, formatUsd as formatUsdCents } from '@/lib/utils'

import {
  creditGap,
  deriveAccountStatus,
  deriveAccountTier,
  deriveConcurrency,
  formatCredits,
  formatMarkTtl,
  formatUsd,
  isAgyLaneInactive,
  isOnDemandHigh,
  isQuotaLow,
  onDemandState,
  priorityToTier,
  providerTabLabel,
  quotaKindForProvider,
  rpmLevel,
  type QuotaKind,
} from '../lib'
import type { AccountRow, AccountRuntimeEntry, QuotaWindow, UpdateAccountPayload } from '../types'
import {
  googlePlanMonthlyCostKey,
  impliedFullValue,
  roughFullValue,
  windowCostKey,
  windowScope,
} from '../window-cost'
import { AccountStatusBadge } from './AccountStatusBadge'
import {
  deriveGooglePlanLaneView,
  formatGooglePlanMonthlyCostTitle,
  formatGooglePlanMonthlySplit,
  GooglePlanSubPanel,
  GooglePlanTogglePill,
} from './GooglePlanSubPanel'
import { deriveKiloFallbackAuthWindow, type KiloGptLinkView } from '../kilo-link'
import {
  KiloLinkedGptQuotaBlock,
  KiloProviderBadges,
} from './KiloAccountInfo'
import { CollapsibleQuotaGroup, QuotaProgress, QuotaWindows, ResetCardDetails } from './QuotaDetails'
import { pendingRedeemIdOf } from './ResetCreditDialog'
import { isAuthLifetimeWindow } from '../mobile-quota'
import { pendingResetCardAttempt } from '../quota'

/** 行内小图标按钮的统一样式（编辑铅笔 / 删除等）。 */
const iconButtonClass =
  'inline-flex h-6 w-6 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-black/5 hover:text-foreground focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50 disabled:pointer-events-none disabled:opacity-50 dark:hover:bg-white/10'

/** runtime 查询的三态：初载 / 失败（无数据可用）/ 就绪。 */
export type RuntimeQueryState = 'loading' | 'error' | 'ready'

export interface QuotaFetchTarget {
  targetId: string
  linkedCodex: boolean
}

const QUOTA_FETCHABLE_PROVIDERS = new Set([
  'kiro',
  'cursor',
  'agy',
  'claude-dario',
  'codex',
  'quick',
])

/** 判定当前账号行是否可触发单行只读查额度（Kilo 仅在其关联了启用中 Codex 号时代理查关联号额度）。 */
export function resolveQuotaFetchTarget(
  row: AccountRow,
  agyLaneInactive: boolean,
  kiloGptLink?: KiloGptLinkView,
): QuotaFetchTarget | null {
  if (row.provider === 'kilo') {
    if (
      kiloGptLink?.mode === 'codex' &&
      kiloGptLink.codexAccountId &&
      kiloGptLink.codexRow &&
      !kiloGptLink.codexRow.disabled
    ) {
      return { targetId: kiloGptLink.codexAccountId, linkedCodex: true }
    }
    return null
  }
  if (!QUOTA_FETCHABLE_PROVIDERS.has(row.provider)) return null
  if (agyLaneInactive) return null
  if (row.provider === 'codex' && row.disabled) return null
  return { targetId: row.account_id, linkedCodex: false }
}

interface AccountTableRowProps {
  row: AccountRow
  /** 按 account_id merge 出的运行态；worker 未上报时为 undefined。 */
  runtime: AccountRuntimeEntry | undefined
  runtimeState: RuntimeQueryState
  /** 分组名 -> 颜色（来自 /groups）。一个号可属多个组，所以传整张表而不是单个颜色。 */
  groupColors: Map<string, string>
  quotaKind?: QuotaKind
  /** 是否渲染超额（on-demand）列 —— 与表头一致，仅支持的 provider 为 true。 */
  showOnDemand: boolean
  showResetCards?: boolean
  /** 全时段日志累计积分(仅 kiro 行;undefined = 未查到/非 kiro,不显示对账)。 */
  loggedCredits: number | undefined
  /** 额度窗口按 API 标准价折算结果(整页共用一张表,按 windowCostKey 取本行);undefined = 未查到。 */
  windowCosts?: Map<string, WindowCost>
  /** 本行是否有进行中的 mutation（按钮置灰防连点）。 */
  busy: boolean
  copyActions?: ResponsiveAction[]
  onToggleDisabled: (row: AccountRow) => void
  onEdit: (row: AccountRow) => void
  onDelete: (id: string) => void
  onReset: (id: string) => void
  onRefresh: (id: string) => void
  /** 单行只读查额度（调 POST /accounts/{id}/quota，不发 chat）。 */
  onFetchQuota?: (id: string) => void
  /** 打开「查看模型」弹窗（仅 kiro 行会渲染入口，纯本地零上游）。 */
  onViewModels: (row: AccountRow) => void
  /** 打开超额额度设置弹窗。 */
  onEditOnDemand: (row: AccountRow) => void
  onUseResetCard?: (row: AccountRow, anchor: HTMLButtonElement) => void
  /** 打开单号对话测试弹窗（所有 provider）。 */
  onTestChat: (row: AccountRow) => void
  /** 打开「使用重置卡」确认弹窗（仅 codex 且有卡时渲染入口）。 */
  onResetCredit: (row: AccountRow) => void
  /** 打开原位 OAuth 续签弹窗（仅 google-plan 行会渲染入口）。 */
  onReauth?: (row: AccountRow) => void
  /** 桌面表总列数，用于展开 3P 子行时的 colSpan。 */
  colSpan?: number
  /** 更新 AGY 账号的 3P 通道开关/优先级/AGY 通道/解绑。返回 Promise 并在失败时 reject 可保留内联草稿。 */
  onUpdateGooglePlan?: (id: string, patch: UpdateAccountPayload) => unknown | Promise<unknown>
  /** 仅重置 AGY 账号的 3P 通道运行态。 */
  onResetGooglePlan?: (id: string) => void
  /** 在 AGY 账号上发起 3P 绑定或 7 天续签。 */
  onBindGooglePlan?: (row: AccountRow) => void
  /** Kilo 账号的 BYOK 快照与关联 ChatGPT/Codex 聚合视图（纯本地聚合）。 */
  kiloGptLink?: KiloGptLinkView
}

export function AccountTableRow({
  row,
  runtime,
  runtimeState,
  groupColors,
  showOnDemand,
  showResetCards = false,
  loggedCredits,
  windowCosts,
  busy,
  copyActions = [],
  onToggleDisabled,
  onEdit,
  onDelete,
  onReset,
  onRefresh,
  onFetchQuota,
  onViewModels,
  onEditOnDemand,
  onUseResetCard,
  onTestChat,
  onResetCredit,
  onReauth,
  colSpan,
  onUpdateGooglePlan,
  onResetGooglePlan,
  onBindGooglePlan,
  kiloGptLink,
}: AccountTableRowProps) {
  const { t } = useI18n()
  const [confirmingDelete, setConfirmingDelete] = useState(false)
  const [gpExpanded, setGpExpanded] = useState(false)

  const isAgyRow = row.provider === 'agy'
  const agyLaneInactive = isAgyLaneInactive(row, runtime)
  const gpView = isAgyRow ? deriveGooglePlanLaneView(row, runtime) : null
  const gpMonthlyCost =
    row.provider === 'google-plan' || gpView?.bound
      ? windowCosts?.get(googlePlanMonthlyCostKey(row.account_id))
      : undefined
  const effectiveColSpan = colSpan ?? (12 + (showOnDemand ? 1 : 0) + (showResetCards ? 1 : 0))

  const failureCount = runtime?.status.failure_count ?? 0
  const resetCredits = runtime?.online ? (runtime.status.quota?.reset_credits ?? null) : null
  const accountTier = deriveAccountTier(row, runtime)
  // (账号,模型) 不可用标记:号整体"正常"但被上游逐模型拒绝(INVALID_MODEL_ID)时,
  // 状态徽章旁必须能看出"半死",否则面板上显示正常却不吃流量(2026-08-10 排障实录)。
  const modelMarks = runtime?.online === true ? (runtime.status.model_unavailable ?? []) : []
  // 救号按钮：worker 在线且账号处于「运行时」禁用（冷却/封禁,非 admin 配置开关）,
  // 或攒了失败计数,或挂着模型不可用标记 —— reset 可立即清掉,不必等冷却/TTL 自然到期。
  const runtimeReason = runtime?.online === true ? runtime.status.reason : ''
  const canReset =
    runtime?.online === true &&
    ((runtime.status.disabled && runtimeReason !== '' && runtimeReason !== 'config') ||
      failureCount > 0 ||
      modelMarks.length > 0)
  /** 并发列只在 worker 在线上报时显示「空闲/上限」，否则回落到配置值。 */
  const hasLivePermits = runtimeState === 'ready' && runtime !== undefined && runtime.online
  const concurrency = deriveConcurrency(row, runtime, runtimeState)
  const activeThreads = hasLivePermits && typeof runtime.status.active_threads === 'number'
    ? runtime.status.active_threads
    : null
  const threadCap = hasLivePermits && typeof runtime.status.thread_cap === 'number'
    ? runtime.status.thread_cap
    : null
  const threadCapActive = threadCap !== null && threadCap > 0
  const threadCapFull = threadCapActive && activeThreads !== null && activeThreads >= threadCap
  const threadCapHint = threadCapActive
    ? t(threadCapFull ? 'table.activeThreadsFullHint' : 'table.activeThreadsCapHint', {
      active: activeThreads ?? 0,
      cap: threadCap,
    })
    : activeThreads !== null && activeThreads > 0
      ? t('table.activeThreadsUnlimitedHint', { active: activeThreads })
      : null
  const concurrencyTitle = [
    t('table.concurrencyHint'),
    ...(threadCapHint ? [threadCapHint] : []),
    ...concurrency.anomalyReasons.map((reason) => t(`accounts.concurrency.${reason}`)),
  ].join('\n')
  /**
   * 成员边（决定谁能用它 + 组内排第几）。
   * `undefined` = 旧缓存响应还没带这个字段（**未知**，不是"没有"）——此时显示 —，
   * 绝不能报红"无分组"，那是在拿一次升级窗口期的空档吓运维。
   */
  const memberships = row.groups
  const membershipsUnknown = memberships === undefined
  const highTierCount = (memberships ?? []).filter(
    (m) => priorityToTier(m.priority) === 'high',
  ).length
  const lowTierCount = (memberships ?? []).length - highTierCount
  // 超额快照只有在线 worker 才有（离线时 status 无配额缓存）→ 显示「—」而非假的 0。
  const onDemand = runtime?.online ? runtime.status.quota?.on_demand : undefined
  // 只有 cursor 支持超额（与后端 on_demand_supported() 一致）。混部机器上这一列会
  // 同时出现 kiro 行，它们不该是可点的。
  const onDemandSupported = row.provider === 'cursor'
  /** `extra.dario_node`:号所属子机;空/缺失 = 本机。 */
  const darioNode =
    typeof row.extra?.dario_node === 'string' && row.extra.dario_node.trim() !== ''
      ? row.extra.dario_node.trim()
      : null

  return (
    <>
    <TR className={cn(isAgyRow && gpExpanded && 'border-b-0')}>
      {/* account_id：代码字体 */}
      <TD>
        <code className="rounded-md bg-muted px-2 py-0.5 font-mono text-xs">
          {row.account_id}
        </code>
      </TD>

      {/* 分组：**成员边**（谁能用到它），一个号可属多个组。归属组见编辑弹窗。
          一条边都没有 = 库里有号但永远选不中，必须一眼可见。 */}
      <TD>
        {membershipsUnknown ? (
          <span className="text-muted-foreground">—</span>
        ) : memberships.length === 0 ? (
          <span className="text-xs font-medium text-destructive" title={t('table.groupNoneHint')}>
            {t('table.groupNone')}
          </span>
        ) : (
          <span className="flex flex-wrap items-center gap-1">
            {memberships.map((m) => (
              <GroupChip key={m.name} name={m.name} color={groupColors.get(m.name)} />
            ))}
          </span>
        )}
      </TD>

      {/* provider：走 providerTabLabel,与筛选器选项同一处维护(kiro→Kiro / claude-dario→ccmax / cursor→Cursor)
          非默认驱动的号在这里挂徽章 —— 同一个 provider 下多种上游形态,
          出问题时第一件要分辨的就是"这号走的哪条路",不该只能进弹窗才看得到。
          2026-09-03 起默认 = Inference 直连(无徽章),cli/wire 是回退项(挂徽章)。 */}
      <TD className="text-muted-foreground">
        <span className="flex flex-wrap items-center gap-1.5">
          {providerTabLabel(row.provider)}
          {row.driver === 'cli' && (
            <Badge variant="muted" title={t('table.driverCliHint')}>
              {t('table.driverCli')}
            </Badge>
          )}
          {row.driver === 'wire' && (
            <Badge variant="warning" title={t('table.driverWireHint')}>
              {t('table.driverWire')}
            </Badge>
          )}
          {/* 外部代理池出口地理徽章：已登记 egress_geo 时紧凑展示国家与 IP 类型 */}
          {row.egress_geo && (
            <Badge
              variant="muted"
              data-egress-geo-badge
              title={formatEgressGeoTooltip(row.egress_geo)}
            >
              {formatEgressGeoShort(row.egress_geo, t)}
            </Badge>
          )}
          {/* 子机徽章:号固定在别的机器上(用那台机器的真实 IP 出网)。排查「这号为什么
              选不中」时,第一件要知道的就是它在不在一台可能离线的子机上。 */}
          {darioNode !== null && (
            <Badge variant="muted" title={t('accounts.field.nodeHint')}>
              {t('accounts.col.node')} {darioNode}
            </Badge>
          )}
          {/* 池钉徽章:bot/api 钉死后该号只烧对应的池,出问题时第二件要分辨的事。 */}
          {row.pool === 'bot' && (
            <Badge variant="muted" title={t('table.poolBotHint')}>
              {t('table.poolBot')}
            </Badge>
          )}
          {row.pool === 'api' && (
            <Badge variant="muted" title={t('table.poolApiHint')}>
              {t('table.poolApi')}
            </Badge>
          )}
          {/* Kiro 端点 / 中档优先徽章:这两个开关会改变号的落点和接单量,列表上要一眼看得到。 */}
          {row.provider === 'kiro' && row.kiro_endpoint === 'responses' && (
            <Badge variant="muted" title={t('table.kiroEndpointResponsesHint')}>
              {t('table.kiroEndpointResponses')}
            </Badge>
          )}
          {row.provider === 'kiro' &&
            typeof row.kiro_endpoint === 'string' &&
            row.kiro_endpoint !== 'responses' && (
              <Badge variant="warning" title={t('table.kiroEndpointOtherHint')}>
                {row.kiro_endpoint}
              </Badge>
            )}
          {typeof row.preferred_load === 'number' && row.preferred_load > 0 && (
            <Badge variant="muted" title={t('table.preferredLoadHint')}>
              {t('table.preferredLoad')} {row.preferred_load}
            </Badge>
          )}
          {gpView !== null && (
            <GooglePlanTogglePill
              row={row}
              view={gpView}
              expanded={gpExpanded}
              onToggle={() => setGpExpanded((v) => !v)}
            />
          )}
          {gpView?.agyDisabled && (
            <Badge variant="muted" data-agy-channel-off>
              {t('accounts.gp.laneAgyOffBadge')}
            </Badge>
          )}
          {row.provider === 'kilo' && kiloGptLink && <KiloProviderBadges view={kiloGptLink} />}
        </span>
      </TD>

      {/* 运行状态徽章（merge 配置 + runtime） */}
      <TD>
        {runtimeState === 'loading' ? (
          <Skeleton className="h-4 w-14" />
        ) : runtimeState === 'error' ? (
          // runtime 加载失败时不妄断「离线」，只按配置展示已停用，其余显示 —
          row.disabled ? (
            <Badge variant="muted">{t('accounts.status.disabled')}</Badge>
          ) : (
            <span className="text-muted-foreground">—</span>
          )
        ) : (
          <span className="inline-flex flex-wrap items-center gap-1">
            <AccountStatusBadge
              status={deriveAccountStatus(row, runtime)}
              lanePrefix={agyLaneInactive ? '3P' : undefined}
            />
            {modelMarks.length > 0 && (
              <Badge
                variant="warning"
                title={`${t('accounts.status.modelMarkedHint')}\n${modelMarks
                  .map((m) => `${m.model} · ${formatMarkTtl(m.remaining_secs)}`)
                  .join('\n')}`}
              >
                {t('accounts.status.modelMarked')}×{modelMarks.length}
              </Badge>
            )}
          </span>
        )}
      </TD>

      {/* 配额列:口径随所属 tab。
          - windows(ccmax/dario):5h/7d 滚动窗口利用率%;无数据(未跑过流量/查询中)显示 —
          - credits(Kiro·Cursor):积分/美元剩余/上限。Cursor 额外带 auto(自家模型)/
            api(第三方模型)两条百分比窗口 —— 上游只给 %、不给金额拆分,
            与美元账期并排展示(用户点名要三条用量齐:auto、api、超额)
          - none:订阅制无配额概念、后端不采集,恒为 — */}
      <TD className="text-right">
        {(() => {
          if (runtimeState === 'loading') return <Skeleton className="ml-auto h-4 w-16" />
          // 口径按**这一行自己的 provider** 定,而不是按 tab:「全部」tab 的表头随第一个有号的
          // provider(通常是 kiro=积分),以前 agy 行在这里被当积分渲染成「剩余/上限」,
          // 而切到反重力 tab 又整列「—」(2026-11-15 用户报障)。
          const rowQuotaKind = quotaKindForProvider(row.provider)
          if (rowQuotaKind === 'none') {
            return <span className="text-muted-foreground">—</span>
          }
          const quota = runtime?.online ? runtime.status.quota : undefined
          const quotaShare = runtime?.online
            ? (quota?.quota_share ?? runtime.status.quota_share ?? null)
            : null
          const shareHint = quotaShare != null ? t('table.quotaShare', { share: quotaShare }) : null
          const tierBadge = accountTier && (
            <Badge
              variant={
                accountTier === 'FREE'
                  ? 'destructive'
                  : accountTier === 'ULTRA' || accountTier.startsWith('ULTRA ')
                    ? 'default'
                    : 'success'
              }
              title={shareHint ?? undefined}
              className="mr-1.5"
            >
              {accountTier}
            </Badge>
          )

          if (rowQuotaKind === 'windows') {
            const renderGpMonthlyBlock = (withDivider: boolean) => {
              if (gpMonthlyCost === undefined) return null
              const split = formatGooglePlanMonthlySplit(gpMonthlyCost, t)
              return (
                <div
                  data-gp-monthly-cost={row.account_id}
                  title={formatGooglePlanMonthlyCostTitle(gpMonthlyCost, t)}
                  className={cn(
                    'text-right tabular-nums',
                    withDivider && 'mt-1.5 border-t border-border/50 pt-1',
                  )}
                >
                  <div className="flex items-baseline justify-end gap-1.5 whitespace-nowrap text-xs">
                    <span className="text-muted-foreground">
                      {t('table.gpMonthlyLabel')} {t('table.gpMonthlyTotal')}
                    </span>
                    <span className="font-medium text-foreground">
                      {formatUsdCents(gpMonthlyCost.cost_real_usd)}
                    </span>
                  </div>
                  {split !== null && (
                    <div
                      data-gp-monthly-split={row.account_id}
                      className="whitespace-nowrap text-xs text-muted-foreground"
                    >
                      {split}
                    </div>
                  )}
                  <div className="whitespace-nowrap text-xs text-muted-foreground">
                    {t('table.gpMonthlySummary', { n: formatCompact(gpMonthlyCost.requests) })}
                  </div>
                </div>
              )
            }
            // ccmax:只展示利用率窗口;Anthropic 无只读用量接口,须先跑过流量才有数。
            // 仅走 3P 的 AGY 账号（或尚未拉到 AGY 窗口快照时）若有近 30 天 3P 等效 API 统计，直接展示。
            const isKilo = row.provider === 'kilo'
            const fallbackKiloAuthWindow =
              isKilo && (!quota?.windows || quota.windows.length === 0)
                ? deriveKiloFallbackAuthWindow(kiloGptLink)
                : null
            const effectiveWindows =
              quota?.windows && quota.windows.length > 0
                ? quota.windows
                : fallbackKiloAuthWindow !== null
                  ? [fallbackKiloAuthWindow]
                  : []
            if (effectiveWindows.length === 0) {
              const fallbackBadge = tierBadge ?? (quotaShare != null ? (
                <Badge variant="muted" title={shareHint ?? undefined} className="mr-1.5">
                  {quotaShare}× Pro
                </Badge>
              ) : null)
              if (gpMonthlyCost !== undefined) {
                return (
                  <div>
                    {fallbackBadge}
                    {renderGpMonthlyBlock(false)}
                  </div>
                )
              }
              if (isKilo && kiloGptLink && kiloGptLink.mode === 'codex') {
                return (
                  <div>
                    {fallbackBadge}
                    <KiloLinkedGptQuotaBlock view={kiloGptLink} />
                  </div>
                )
              }
              return <>{fallbackBadge}<span className="text-muted-foreground">—</span></>
            }
            const windows = effectiveWindows
            const isAgy = row.provider === 'agy'
            const isClaude = row.provider === 'claude-dario'
            const isGooglePlan = row.provider === 'google-plan'
            const labelOf = (w: QuotaWindow) => {
              if (isAgy) return w.label.replace(/ 周$/, ' 7d')
              if (isKilo && w.label === '30d_auth') return t('accounts.kilo.authLifetime')
              return w.label
            }
            const costOf = (w: QuotaWindow) =>
              windowCosts?.get(windowCostKey(row.account_id, w.label, isClaude ? w : undefined))
            // 悬停明细:每个窗口的利用率、重置/到期时间,有折算结果时再附金额与「整个窗口约值」。
            const windowDetail = (w: QuotaWindow): string => {
              const isExpiry = isAuthLifetimeWindow(row.provider, w)
              const pctText = Number(w.percent_used.toFixed(1))
              const parts = [`${labelOf(w)} ${t('table.windowUsed')} ${pctText}%`]
              if (w.reset_at) {
                parts.push(`${t(isExpiry ? 'table.windowExpire' : 'table.windowReset')} ${new Date(w.reset_at * 1000).toLocaleString()}`)
              }
              const c = costOf(w)
              if (c) {
                if (isClaude && c.reset_adjusted) parts.push(t(c.reset_estimated
                  ? 'table.claudeWindowResetEstimated' : 'table.claudeWindowResetAdjusted'))
                parts.push(
                  t(isClaude ? 'table.claudeWindowCost' : 'table.windowCost', {
                    requests: formatCompact(c.requests),
                    input: formatCompact(c.input_tokens),
                    hit: formatCompact(c.real_cache_read_tokens),
                    output: formatCompact(c.output_tokens),
                    real: formatUsdCents(c.cost_real_usd),
                    billed: formatUsdCents(c.cost_billed_usd),
                  }),
                )
                const full = isClaude ? roughFullValue(c.cost_real_usd, w.percent_used)
                  : impliedFullValue(c.cost_real_usd, w.percent_used)
                if (isClaude) {
                  if (full !== null) parts.push(t('table.claudeWindowEstimate', {
                    full: formatUsdCents(full), cost: formatUsdCents(c.cost_real_usd),
                    percent: String(Number(w.percent_used.toFixed(2))),
                  }))
                } else parts.push(
                  full !== null
                    ? t('table.windowFullValue', { full: formatUsdCents(full) })
                    : t('table.windowNoEstimate'),
                )
                if (c.unpriced_requests > 0) {
                  parts.push(t('table.windowUnpriced', { n: formatCompact(c.unpriced_requests) }))
                }
              }
              return parts.join(' · ')
            }
            const anyCost = windows.some((w) => costOf(w) !== undefined)
            const title = [quota?.label, shareHint, ...windows.map(windowDetail),
              anyCost && t(isClaude ? 'table.claudeWindowCostNote' : 'table.windowCostNote')]
              .filter(Boolean)
              .join('\n')
            const costSummary = (w: QuotaWindow): string[] | null => {
              const c = costOf(w)
              if (isClaude) {
                if (!windowScope(w, row.provider)) return null
                const estimate = c ? roughFullValue(c.cost_real_usd, w.percent_used) : null
                const amount = c ? `${c.reset_estimated ? '≈' : ''}${formatUsdCents(c.cost_real_usd)}` : '—'
                return [`${t('table.windowSpent')} ${amount} · ${t('table.windowEstTotal')} ${estimate === null ? '—' : `≈${formatUsdCents(estimate)}`}`]
              }
              if (!c) return null
              const full = impliedFullValue(c.cost_real_usd, w.percent_used)
              return [`${t('table.windowSpent')} ${formatUsdCents(c.cost_real_usd)} · ${t('table.windowEstTotal')} ${full !== null ? formatUsdCents(full) : '—'}`]
            }
            if (isAgy || isClaude || isGooglePlan || isKilo) {
              const renderDetails = isGooglePlan || isKilo ? undefined : (w: QuotaWindow) => {
                const lines = costSummary(w)
                return lines && lines.map((line, idx) => (
                  <div key={idx} className="whitespace-nowrap text-xs text-muted-foreground">{line}</div>
                ))
              }
              const primaryWindows = isAgy ? windows.filter((w) => !w.label.startsWith('Claude/GPT')) : windows
              const claudeGptWindows = isAgy ? windows.filter((w) => w.label.startsWith('Claude/GPT')) : []
              return (
                <div title={title || undefined}>
                  {tierBadge}
                  {primaryWindows.length > 0 && (
                    <QuotaWindows
                      windows={primaryWindows}
                      windowLabel={labelOf}
                      timeMode={(w) => (isAuthLifetimeWindow(row.provider, w) ? 'expire' : 'reset')}
                      renderDetails={renderDetails}
                    />
                  )}
                  {claudeGptWindows.length > 0 && (
                    <CollapsibleQuotaGroup
                      label="Claude/GPT"
                      windows={claudeGptWindows}
                      windowLabel={labelOf}
                      renderDetails={renderDetails}
                      className={primaryWindows.length > 0 ? 'mt-1.5 border-t border-border/50 pt-1' : undefined}
                    />
                  )}
                  {renderGpMonthlyBlock(primaryWindows.length > 0 || claudeGptWindows.length > 0)}
                  {isKilo && kiloGptLink && (
                    <KiloLinkedGptQuotaBlock
                      view={kiloGptLink}
                      withDivider={primaryWindows.length > 0}
                    />
                  )}
                </div>
              )
            }
            const pct = (w: QuotaWindow) => (
              <span className={cn('font-medium', w.percent_used >= 90 && 'text-destructive')}>
                {Math.round(w.percent_used)}%
              </span>
            )
            // 声明了窗口范围(能按标准价折算)的号逐窗口一行并附金额,如 Codex 的 5h/周。
            const stacked = windows.some((w) => windowScope(w) !== null)
            if (!stacked) {
              // 未声明模型范围的其他窗口一行内并列。
              return (
                <span className="tabular-nums" title={title || undefined}>
                  {tierBadge}
                  {windows.map((w, i) => (
                    <span key={`${i}-${w.label}`}>
                      {i > 0 && <span className="text-muted-foreground"> · </span>}
                      <span className="text-muted-foreground">
                        {w.label} {t('table.windowUsed')}{' '}
                      </span>
                      {pct(w)}
                    </span>
                  ))}
                </span>
              )
            }
            // 每个窗口一行,附两个口径:已耗(本窗口按 API 标准价累计)与估总(已耗 ÷ 已用% × 100)。
            return (
              <span
                className="inline-flex flex-col items-end gap-0.5 tabular-nums"
                title={title || undefined}
              >
                {windows.map((w, i) => {
                  const summary = costSummary(w)
                  return (
                    <span key={`${i}-${w.label}`} className="whitespace-nowrap">
                      {i === 0 && tierBadge}
                      <span className="text-muted-foreground">
                        {w.label} {t('table.windowUsed')}{' '}
                      </span>
                      {pct(w)}
                      {summary && <span className="text-muted-foreground">{` · ${summary}`}</span>}
                    </span>
                  )
                })}
                {resetCredits !== null && (
                  <span
                    className={cn(
                      'whitespace-nowrap',
                      resetCredits > 0 ? 'font-medium text-primary' : 'text-muted-foreground',
                    )}
                  >
                    {t('accounts.resetCredit.badge', { n: resetCredits })}
                  </span>
                )}
              </span>
            )
          }

          // credits(Kiro·Cursor):剩余/上限;Cursor 附带 auto/api 两条百分比窗口。
          if (quota === undefined || quota === null) {
            return <span className="text-muted-foreground">—</span>
          }
          // 被上游**降级成 FREE**:免费号没有套餐内额度字段,used/limit 全 0,
          // 只显示 "0 / 0" 会和"查询失败"长得一样。直接把档位打出来。
          if (quota.plan_tier === 'FREE') {
            return (
              <span className="tabular-nums" title={t('table.tierFreeHint')}>
                <Badge variant="destructive">{t('table.tierFree')}</Badge>
                {quota.windows && quota.windows.length > 0 && (
                  <span className="block text-xs">
                    {quota.windows.map((w, i) => (
                      <span key={`${i}-${w.label}`}>
                        {i > 0 && <span className="text-muted-foreground"> · </span>}
                        <span
                          className={cn(
                            'text-muted-foreground',
                            row.pool === w.label && 'font-semibold text-foreground',
                          )}
                        >
                          {w.label}{' '}
                        </span>
                        <span
                          className={cn(
                            w.percent_used >= 90 && 'text-destructive',
                            row.pool === w.label && 'font-semibold text-foreground',
                          )}
                        >
                          {Math.round(w.percent_used)}%
                        </span>
                      </span>
                    ))}
                  </span>
                )}
              </span>
            )
          }
          const low = isQuotaLow(quota.remaining, quota.limit)
          // 积分对账(仅 kiro):Kiro 实时已用 vs 我们日志累计,悬停看明细,对不上标黄。
          const reconcile =
            loggedCredits === undefined ? null : creditGap(quota.used, loggedCredits)
          const title = [
            quota.label,
            reconcile &&
              t('accounts.credits.reconcile', {
                logged: formatCredits(loggedCredits ?? 0),
                used: formatCredits(quota.used),
                gap: `${reconcile.gap >= 0 ? '+' : ''}${formatCredits(reconcile.gap)}`,
              }),
            reconcile?.mismatch && t('accounts.credits.mismatchHint'),
          ]
            .filter(Boolean)
            .join('\n')
          return (
            <span className="tabular-nums" title={title || undefined}>
              <span className={cn('font-medium', low && 'text-destructive')}>
                {formatCredits(quota.remaining)}
              </span>
              <span className="text-muted-foreground"> / {formatCredits(quota.limit)}</span>
              <QuotaProgress percent={quota.percent_used} label={t('table.credits')} />
              {reconcile?.mismatch && (
                <Badge variant="warning" className="ml-1.5">
                  {t('accounts.credits.mismatch')}
                </Badge>
              )}
              {/* Cursor 的 auto(自家模型)/api(第三方模型)用量 —— 上游只给 %。
                  缺省(kiro / 旧快照)不渲染,不出空条。 */}
              {quota.windows && quota.windows.length > 0 && (
                <span className="block text-xs">
                  {quota.windows.map((w, i) => (
                    <span key={`${i}-${w.label}`}>
                      {i > 0 && <span className="text-muted-foreground"> · </span>}
                      {/* 池钉高亮:该号钉了哪个池(bot/api),对应窗口加粗提亮,
                          双池号一眼看出用量该看哪条。 */}
                      <span
                        className={cn(
                          'text-muted-foreground',
                          row.pool === w.label && 'font-semibold text-foreground',
                        )}
                      >
                        {w.label}{' '}
                      </span>
                      <span
                        className={cn(
                          'font-medium',
                          w.percent_used >= 90 && 'text-destructive',
                          row.pool === w.label && 'font-semibold text-foreground',
                        )}
                      >
                        {Math.round(w.percent_used)}%
                      </span>
                    </span>
                  ))}
                </span>
              )}
            </span>
          )
        })()}
      </TD>

      {/* 超额(on-demand)列:「已用超额 / 超额上限」(美元)。
          - 该 provider 不支持(非 cursor)→ 不可点的「—」(点开弹窗只会被后端回 400)
          - 未查到(worker 离线/该号未采集)→ —
          - 未开启 → 灰「关」+ 点击可开
          - 已开启不限额 → 已用 / 不限
          - 已开启有上限 → 已用 / 上限,到 80% 标黄 */}
      {showOnDemand && (
        <TD className="text-right">
          {runtimeState === 'loading' ? (
            <Skeleton className="ml-auto h-4 w-16" />
          ) : !onDemandSupported ? (
            <span className="text-muted-foreground" title={t('accounts.onDemand.unsupported')}>
              —
            </span>
          ) : (
            <button
              type="button"
              onClick={() => onEditOnDemand(row)}
              disabled={busy}
              title={t('accounts.onDemand.editHint')}
              className="tabular-nums underline-offset-2 hover:underline focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50 disabled:pointer-events-none disabled:opacity-50"
            >
              {onDemand == null ? (
                <span className="text-muted-foreground">—</span>
              ) : onDemandState(onDemand) === 'off' ? (
                <span className="text-xs text-muted-foreground">{t('accounts.onDemand.off')}</span>
              ) : (
                <>
                  <span className={cn('font-medium', isOnDemandHigh(onDemand) && 'text-warning')}>
                    {formatUsd(onDemand.used)}
                  </span>
                  <span className="text-muted-foreground">
                    {' / '}
                    {onDemandState(onDemand) === 'unlimited'
                      ? t('accounts.onDemand.unlimited')
                      : formatUsd(onDemand.limit ?? 0)}
                  </span>
                </>
              )}
            </button>
          )}
        </TD>
      )}

      {showResetCards && <TD className="text-right">
        {runtimeState === 'loading' ? <Skeleton className="ml-auto h-4 w-16" />
          : row.provider === 'claude-dario'
            ? <ResetCardDetails cards={runtime?.online ? runtime.status.quota?.reset_cards : null}
                pendingAttempt={pendingResetCardAttempt(row.account_id) !== null}
                onUse={(anchor) => onUseResetCard?.(row, anchor)} />
            : <span className="text-muted-foreground">—</span>}
      </TD>}

      {/* 并发：在用/上限（runtime）。available_permits 是空闲槽，在用 = 上限 - 空闲，
          故空闲账号显示 0/N(而非反直觉的 N/N)。无 runtime 数据时只显示配置上限。 */}
      <TD className="text-right">
        {runtimeState === 'loading' ? (
          <Skeleton className="ml-auto h-4 w-10" />
        ) : hasLivePermits ? (
          <div className="inline-flex flex-col items-end gap-0.5">
            <span
              data-account-concurrency={concurrency.level}
              className={cn(
                'rounded px-1.5 py-0.5 tabular-nums',
                (concurrency.level === 'anomaly' || concurrency.level === 'full') && 'bg-rose-100 font-semibold text-rose-700 dark:bg-rose-400/15 dark:text-rose-300',
                concurrency.level === 'high' && 'bg-amber-100 text-amber-700 dark:bg-amber-400/15 dark:text-amber-300',
              )}
              title={concurrencyTitle}
            >
              {concurrency.inFlight ?? '?'}/{concurrency.max}
            </span>
            {threadCapActive && (
              <span
                data-account-thread-cap={threadCapFull ? 'full' : 'active'}
                title={threadCapHint ?? undefined}
                className={cn(
                  'rounded px-1 py-0.5 text-[11px] leading-none tabular-nums',
                  threadCapFull
                    ? 'bg-rose-100 font-semibold text-rose-700 dark:bg-rose-400/15 dark:text-rose-300'
                    : 'text-muted-foreground',
                )}
              >
                {t('table.activeThreadsShort')} {activeThreads ?? 0}/{threadCap}
              </span>
            )}
          </div>
        ) : (
          <span className="tabular-nums text-muted-foreground">{row.max_concurrency}</span>
        )}
      </TD>

      {/* RPM：近 60 秒真实发出的调用数（worker 滑动窗口）。只显示不限速；
          ≥7 标黄、≥10 标红 —— 取自 10-13 封号潮被封号的峰值分布，见 lib.ts 的 rpmLevel。 */}
      <TD className="text-right">
        {runtimeState === 'loading' ? (
          <Skeleton className="ml-auto h-4 w-8" />
        ) : runtime?.online && typeof runtime.status.rpm_used === 'number' ? (
          (() => {
            const rpm = runtime.status.rpm_used
            const limit = runtime.status.rpm_limit
            const level = rpmLevel(rpm)
            return (
              <span
                className={cn(
                  'tabular-nums',
                  level === 'high' && 'font-semibold text-destructive',
                  level === 'warn' && 'font-medium text-amber-600 dark:text-amber-400',
                  level === 'normal' && rpm === 0 && 'text-muted-foreground',
                )}
                title={t('table.rpmHint')}
              >
                {rpm}
                {typeof limit === 'number' ? `/${limit}` : ''}
              </span>
            )
          })()
        ) : (
          <span className="text-muted-foreground">—</span>
        )}
      </TD>

      {/* 排队开关：runtime 值优先（worker 侧实时），回落到列表行的配置值。
          关着的号显示灰「关」而不是空白 —— 空白会被误读成"这列还没加载"。 */}
      <TD className="text-right">
        {(() => {
          const on = runtime?.online
            ? (runtime.status.queue_enabled ?? row.queue_enabled ?? false)
            : (row.queue_enabled ?? false)
          return on ? (
            <Badge variant="success" title={t('table.queueOnHint')}>
              {t('table.queueOn')}
            </Badge>
          ) : (
            <span className="text-xs text-muted-foreground" title={t('table.queueOffHint')}>
              {t('table.queueOff')}
            </span>
          )
        })()}
      </TD>

      {/* 调度优先级:**按组**两档(高/低) —— 同一个号在 A 组可以是主力、B 组是兜底,
          所以这里只给个汇总,逐组明细在 title 里(以及编辑弹窗)。 */}
      <TD className="text-right">
        {membershipsUnknown || memberships.length === 0 ? (
          <span className="text-muted-foreground">—</span>
        ) : (
          <span
            className={cn(highTierCount > 0 && 'font-medium text-primary')}
            title={`${t('table.priorityHint')}\n${memberships
              .map((m) => `${m.name}: ${t(`accounts.priorityTier.${priorityToTier(m.priority)}`)}`)
              .join('\n')}`}
          >
            {[
              highTierCount > 0 ? `${t('accounts.priorityTier.high')}×${highTierCount}` : null,
              lowTierCount > 0 ? `${t('accounts.priorityTier.low')}×${lowTierCount}` : null,
            ]
              .filter(Boolean)
              .join(' · ')}
          </span>
        )}
      </TD>

      {/* 连续失败次数：> 0 才显示 */}
      <TD className="text-right">
        {runtimeState === 'loading' ? (
          <Skeleton className="ml-auto h-4 w-8" />
        ) : failureCount > 0 ? (
          <span className="font-medium tabular-nums text-destructive">{failureCount}</span>
        ) : (
          <span className="text-muted-foreground">—</span>
        )}
      </TD>

      {/* 累计成功/失败：来自账号行的 success_count / failure_count（后端新增，旧数据视为 0）。
          与「连续失败」列不同：这里是生命周期累计值，连续失败列是当前冷却期连续失败计数。 */}
      <TD className="text-right">
        <span className="tabular-nums">
          <span className="text-success">{row.success_count ?? 0}</span>
          <span className="text-muted-foreground"> / </span>
          <span className={cn((row.failure_count ?? 0) > 0 ? 'text-destructive' : 'text-muted-foreground')}>
            {row.failure_count ?? 0}
          </span>
        </span>
      </TD>

      {/* 操作：启停 + 编辑 + 删除（二次确认） */}
      <TD className="text-right">
        {confirmingDelete ? (
          <span className="inline-flex items-center gap-2">
            <span className="text-xs text-muted-foreground">{t('accounts.delete.hint')}</span>
            <Button
              variant="destructive"
              size="sm"
              disabled={busy}
              onClick={() => onDelete(row.account_id)}
            >
              {t('accounts.delete.confirm')}
            </Button>
            <Button variant="ghost" size="sm" onClick={() => setConfirmingDelete(false)}>
              {t('common.cancel')}
            </Button>
          </span>
        ) : (
          <span className="inline-flex items-center gap-1.5">
            {/* 查看模型：kiro / cursor / agy / google-plan / kilo 均支持本地模型可用性与白名单视图。纯本地零上游,不依赖 runtime.online。 */}
            {['kiro', 'cursor', 'agy', 'google-plan', 'kilo'].includes(row.provider) && (
              <button
                type="button"
                onClick={() => onViewModels(row)}
                title={t('accounts.action.viewModels')}
                disabled={busy}
                className={iconButtonClass}
              >
                <ListChecks className="h-3.5 w-3.5" />
              </button>
            )}
            {/* 原位续签：google-plan（7 天 OAuth）、codex（OAuth 沿用原出口）与 kilo（30 天 Device Code）。 */}
            {(row.provider === 'google-plan' ||
              row.provider === 'codex' ||
              row.provider === 'kilo') && (
              <button
                type="button"
                onClick={() => onReauth?.(row)}
                title={
                  row.provider === 'codex'
                    ? t('accounts.action.reauthCodex')
                    : row.provider === 'kilo'
                      ? t('accounts.action.reauthKilo')
                      : t('accounts.action.reauth')
                }
                disabled={busy}
                className={cn(iconButtonClass, 'text-primary hover:text-primary')}
              >
                <KeyRound className="h-3.5 w-3.5" />
              </button>
            )}
            {/* 对话测试:所有 provider,经 caio 自己的上游通道真发一条；纯 3P 或 AGY 通道已关闭的 AGY 账号隐藏必报 400 的 AGY 对话测试入口。 */}
            {!agyLaneInactive && (
              <button
                type="button"
                onClick={() => onTestChat(row)}
                title={t('accounts.testChat.action')}
                disabled={busy}
                className={iconButtonClass}
              >
                <MessageSquare className="h-3.5 w-3.5" />
              </button>
            )}
            {/* 重置卡:有卡或存在上次结果未知的待定幂等键时给入口(不可逆,点开是确认弹窗)。 */}
            {((resetCredits !== null && resetCredits > 0) || pendingRedeemIdOf(row.account_id) !== undefined) && (
              <button
                type="button"
                onClick={() => onResetCredit(row)}
                title={t('accounts.resetCredit.action', { n: resetCredits ?? 0 })}
                disabled={busy}
                className={cn(iconButtonClass, 'text-primary hover:text-primary')}
              >
                <Ticket className="h-3.5 w-3.5" />
              </button>
            )}
            {/* 单行只读查额度：支持主动拉取配额的渠道；Kilo 行若关联了启用中的 Codex 号则快捷拉关联 GPT 额度。 */}
            {onFetchQuota && (() => {
              const quotaTarget = resolveQuotaFetchTarget(row, agyLaneInactive, kiloGptLink)
              if (quotaTarget === null) return null
              return (
                <button
                  type="button"
                  data-account-action="fetch-quota"
                  data-quota-target={quotaTarget.targetId}
                  onClick={() => onFetchQuota(quotaTarget.targetId)}
                  title={t(
                    quotaTarget.linkedCodex
                      ? 'accounts.action.fetchLinkedCodexQuota'
                      : 'accounts.action.fetchQuota',
                  )}
                  disabled={busy}
                  className={cn(iconButtonClass, 'text-primary hover:text-primary')}
                >
                  <Gauge className="h-3.5 w-3.5" />
                </button>
              )
            })()}
            {/* 刷新 token 始终可用(与编辑/删除一致)，但纯 3P 或 AGY 已关闭的 AGY 账号打原生 AGY 刷新必回 400，直接隐藏。 */}
            {!agyLaneInactive && (
              <button
                type="button"
                onClick={() => onRefresh(row.account_id)}
                title={t('accounts.action.refresh')}
                disabled={busy}
                className={cn(iconButtonClass, 'text-primary hover:text-primary')}
              >
                <RefreshCw className="h-3.5 w-3.5" />
              </button>
            )}
            {canReset && (
              <button
                type="button"
                onClick={() => onReset(row.account_id)}
                title={t('accounts.action.reset')}
                disabled={busy}
                className={cn(iconButtonClass, 'text-warning hover:text-warning')}
              >
                <HeartPulse className="h-3.5 w-3.5" />
              </button>
            )}
            <Button
              variant="outline"
              size="sm"
              disabled={busy}
              onClick={() => onToggleDisabled(row)}
            >
              {row.disabled ? t('accounts.action.enable') : t('accounts.action.disable')}
            </Button>
            {copyActions.map((action) => (
              <button
                key={action.id}
                type="button"
                onClick={action.onSelect}
                title={action.label}
                aria-label={action.label}
                disabled={action.disabled}
                className={iconButtonClass}
              >
                {action.id === 'copy-key' ? <KeyRound className="h-3.5 w-3.5" /> : <FileJson className="h-3.5 w-3.5" />}
              </button>
            ))}
            <button
              type="button"
              onClick={() => onEdit(row)}
              title={t('accounts.action.edit')}
              disabled={busy}
              className={iconButtonClass}
            >
              <Pencil className="h-3 w-3" />
            </button>
            <button
              type="button"
              onClick={() => setConfirmingDelete(true)}
              title={t('accounts.action.delete')}
              disabled={busy}
              className={cn(iconButtonClass, 'hover:text-rose-600 dark:hover:text-rose-300')}
            >
              <Trash2 className="h-3.5 w-3.5" />
            </button>
          </span>
        )}
      </TD>
    </TR>
    {gpView !== null && gpExpanded && (
      <tr
        data-gp-subrow={row.account_id}
        className="border-b border-black/5 bg-muted/25 dark:border-white/5 dark:bg-white/[0.02]"
      >
        <td colSpan={effectiveColSpan} className="px-4 py-3">
          <GooglePlanSubPanel
            row={row}
            view={gpView}
            monthlyCost={gpMonthlyCost}
            busy={busy}
            layout="desktop"
            onUpdateGooglePlan={onUpdateGooglePlan}
            onResetGooglePlan={onResetGooglePlan}
            onBindGooglePlan={onBindGooglePlan}
          />
        </td>
      </tr>
    )}
    </>
  )
}
