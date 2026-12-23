import { useEffect, useMemo, useState } from 'react'
import {
  AlertTriangle,
  CheckCircle2,
  Globe2,
  KeyRound,
  Loader2,
  MousePointer2,
  RefreshCw,
  Upload,
  Users,
  Zap,
} from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ErrorNote } from '@/components/ui/error-note'
import { cn } from '@/lib/utils'
import { AccountsTable } from '@/features/accounts/components/AccountsTable'
import type { RuntimeQueryState } from '@/features/accounts/components/AccountTableRow'
import { AccountModelsDialog } from '@/features/accounts/components/AccountModelsDialog'
import { OnDemandDialog } from '@/features/accounts/components/OnDemandDialog'
import { ResetCardPopover } from '@/features/accounts/components/ResetCardPopover'
import { ResetCreditDialog } from '@/features/accounts/components/ResetCreditDialog'
import { TestChatDialog } from '@/features/accounts/components/TestChatDialog'
import {
  AccountsFilterBar,
  type StatusFilter,
  type TierFilter,
} from '@/features/accounts/components/AccountsFilterBar'
import { AccountsHealthBar } from '@/features/accounts/components/AccountsHealthBar'
import {
  AccountsPagination,
  type PageSize,
} from '@/features/accounts/components/AccountsPagination'
import { CursorAccountDialog } from '@/features/accounts/components/CursorAccountDialog'
import { EditAccountDialog } from '@/features/accounts/components/EditAccountDialog'
import { ImportAccountsDialog } from '@/features/accounts/components/ImportAccountsDialog'
import { KiloDeviceAuthDialog } from '@/features/accounts/components/KiloDeviceAuthDialog'
import { OAuthAccountDialog } from '@/features/accounts/components/OAuthAccountDialog'
import { resolveKiloGptLinks } from '@/features/accounts/kilo-link'
import {
  useAccounts,
  useAccountsRuntime,
  useDeleteAccount,
  useFetchAccountQuota,
  useRefreshAccount,
  useResetAccount,
  useResetAccountGooglePlan,
  useUpdateAccount,
} from '@/features/accounts/hooks'
import type { RefreshAccountResult, VerifyQuotaResult } from '@/features/accounts/api'
import {
  ACCOUNT_SORT_KEYS,
  buildProviderTabs,
  buildTierOptions,
  countAccountHealth,
  formatCredits,
  matchesAccountHealth,
  matchesAccountStatus,
  isFreeTier,
  matchesTierFilter,
  mergeRuntimeByAccount,
  providerTabLabel,
  quotaKindForProvider,
  sortAccounts,
  UNKNOWN_TIER_FILTER,
  type AccountConcurrencyFilter,
  type AccountSortKey,
} from '@/features/accounts/lib'
import type { AccountRow, UpdateAccountPayload } from '@/features/accounts/types'
import {
  useEgressPoolStatus,
  useSyncExistingEgressLeases,
} from '@/features/egress-pool/hooks'
import type { EgressPoolSyncResult } from '@/features/egress-pool/types'
import { useGroups } from '@/features/groups/hooks'
import {
  planWindowCosts,
  type WindowCostAccountInput,
} from '@/features/accounts/window-cost'
import { useAccountCreditTotals, useWindowCosts } from '@/features/usage/hooks'
import { useI18n } from '@/lib/i18n'
import { useMediaQuery } from '@/lib/useMediaQuery'

export default function AccountsPage() {
  const { t } = useI18n()
  const isDesktop = useMediaQuery('(min-width: 768px)')

  const accountsQuery = useAccounts()
  // worker 运行态 15s 轮询；失败不致命（状态列降级展示）
  const runtimeQuery = useAccountsRuntime()
  const groupsQuery = useGroups()
  const egressPoolStatusQuery = useEgressPoolStatus()
  const syncEgressMutation = useSyncExistingEgressLeases()
  const [egressSyncOk, setEgressSyncOk] = useState<EgressPoolSyncResult | null>(null)

  const updateMutation = useUpdateAccount()
  const deleteMutation = useDeleteAccount()
  const resetMutation = useResetAccount()
  const resetGooglePlanMutation = useResetAccountGooglePlan()
  const refreshMutation = useRefreshAccount()
  const quotaMutation = useFetchAccountQuota()

  const [importOpen, setImportOpen] = useState(false)
  const [oauthOpen, setOauthOpen] = useState(false)
  const [reauthRow, setReauthRow] = useState<AccountRow | null>(null)
  const [reauthProvider, setReauthProvider] = useState<'claude-dario' | 'google-plan' | 'codex' | undefined>(undefined)
  const [cursorOpen, setCursorOpen] = useState(false)
  const [kiloOpen, setKiloOpen] = useState(false)
  const [kiloReauthRow, setKiloReauthRow] = useState<AccountRow | null>(null)
  const [editingId, setEditingId] = useState<string | null>(null)
  // 「查看模型」弹窗目标（仅 kiro 行有入口；纯本地查询,无需 mutation/反馈条）。
  const [modelsAccountId, setModelsAccountId] = useState<string | null>(null)
  // 超额设置弹窗的目标账号 id（跟随列表数据取行，行被删则自动关闭）。
  const [onDemandId, setOnDemandId] = useState<string | null>(null)
  const [resetCardTarget, setResetCardTarget] = useState<{ id: string; anchor: HTMLButtonElement } | null>(null)
  const [testChatId, setTestChatId] = useState<string | null>(null)
  const [resetCreditId, setResetCreditId] = useState<string | null>(null)
  // 刷新 token 成功的轻量反馈（无 toast 库）：账号 + 新有效期。本地态而非派生自
  // refreshMutation.isSuccess——后者会在其它 mutation 成功后残留旧账号（审查 3 名 reviewer）。
  // 任一操作（含再次刷新）开始即清空，做到注释承诺的"下次操作自动消失"。
  const [refreshOk, setRefreshOk] = useState<RefreshAccountResult | null>(null)
  const [quotaOk, setQuotaOk] = useState<VerifyQuotaResult | null>(null)

  // 筛选状态
  const [statusFilter, setStatusFilter] = useState<StatusFilter>('all')
  const [providerFilter, setProviderFilter] = useState<string>('all')
  const [tierFilter, setTierFilter] = useState<TierFilter>('all')
  const [concurrencyFilter, setConcurrencyFilter] = useState<AccountConcurrencyFilter | 'all'>('all')

  // 排序选择只存在本机；隐私模式或禁用存储时静默回落，不影响列表。
  const [sortKey, setSortKey] = useState<AccountSortKey>(() => {
    try {
      const saved = window.localStorage.getItem('caioAccountsSort')
      if (saved && ACCOUNT_SORT_KEYS.includes(saved as AccountSortKey)) return saved as AccountSortKey
    } catch {}
    return 'created_desc'
  })
  // 「隐藏 FREE 号」同样只存本机。
  const [hideFree, setHideFree] = useState<boolean>(() => {
    try { return window.localStorage.getItem('caioAccountsHideFree') === '1' } catch { return false }
  })
  const handleHideFreeChange = (value: boolean) => {
    try { window.localStorage.setItem('caioAccountsHideFree', value ? '1' : '0') } catch {}
    setHideFree(value)
  }
  const handleSortChange = (key: AccountSortKey) => {
    try { window.localStorage.setItem('caioAccountsSort', key) } catch {}
    setSortKey(key)
  }

  // 分页状态
  const [page, setPage] = useState(1)
  const [pageSizeChoice, setPageSizeChoice] = useState<PageSize | null>(null)
  const pageSize = pageSizeChoice ?? (isDesktop ? 20 : 50)

  const groupColors = useMemo(() => {
    const map = new Map<string, string>()
    for (const group of groupsQuery.data ?? []) map.set(group.name, group.color)
    return map
  }, [groupsQuery.data])

  const runtimeByAccount = useMemo(
    () => mergeRuntimeByAccount(runtimeQuery.data),
    [runtimeQuery.data],
  )
  // Kilo ↔ GPT/Codex 本地聚合视图（含关联 Codex 实时 5h/周窗口与多 Kilo 共绑 GPT 告警，零额外请求）
  const kiloGptLinks = useMemo(
    () => resolveKiloGptLinks(accountsQuery.data ?? [], runtimeByAccount),
    [accountsQuery.data, runtimeByAccount],
  )
  const codexAccounts = useMemo(
    () => (accountsQuery.data ?? []).filter((row) => row.provider === 'codex'),
    [accountsQuery.data],
  )
  // 轮询失败但还有旧数据时继续按旧数据展示（配合下方警示条）；完全没数据才降级
  const runtimeState: RuntimeQueryState = runtimeQuery.isPending
    ? 'loading'
    : runtimeQuery.isError && runtimeQuery.data === undefined
      ? 'error'
      : 'ready'

  // provider 筛选项：已知 provider 常驻（计数 0 也列），kiro→ccmax→cursor→未知
  const providers = useMemo(() => buildProviderTabs(accountsQuery.data), [accountsQuery.data])

  const providerRows = useMemo(
    () => (accountsQuery.data ?? []).filter((row) => providerFilter === 'all' || row.provider === providerFilter),
    [accountsQuery.data, providerFilter],
  )
  const showTotalQuota = providerRows.some((row) => row.provider === 'kiro')
  const totalQuota = useMemo(() => {
    let limit = 0, remaining = 0, count = 0, pending = 0
    for (const row of providerRows) {
      const runtime = runtimeByAccount.get(row.account_id)
      if (row.provider !== 'kiro' || row.disabled || !runtime?.online || runtime.status.disabled) continue
      const quota = runtime.status.quota
      if (!quota || !Number.isFinite(quota.limit) || !Number.isFinite(quota.remaining)) {
        pending++
        continue
      }
      if (quota.limit <= 0 || quota.remaining <= 0) continue
      limit += quota.limit
      remaining += Math.min(quota.limit, quota.remaining)
      count++
    }
    const used = limit - remaining
    return { limit, remaining, used, count, pending, percent: limit > 0 ? used / limit * 100 : 0 }
  }, [providerRows, runtimeByAccount])
  const quotaReady = accountsQuery.isSuccess && runtimeQuery.isSuccess
    && (totalQuota.count > 0 || totalQuota.pending === 0)

  const tierRows = useMemo(
    () => providerRows.filter((row) => {
      const runtime = runtimeByAccount.get(row.account_id)
      return matchesTierFilter(row, runtime, tierFilter) && !(hideFree && isFreeTier(row, runtime))
    }),
    [providerRows, runtimeByAccount, tierFilter, hideFree],
  )
  const healthCounts = useMemo(
    () => countAccountHealth(tierRows, runtimeByAccount, runtimeState, {
      status: statusFilter,
      concurrency: concurrencyFilter,
    }),
    [tierRows, runtimeByAccount, runtimeState, statusFilter, concurrencyFilter],
  )
  const tierOptions = useMemo(
    () => buildTierOptions(accountsQuery.data ?? [], runtimeByAccount, providerFilter),
    [accountsQuery.data, runtimeByAccount, providerFilter],
  )
  const showTierFilter = providerRows.length > 0

  useEffect(() => {
    if (tierFilter === 'all') return
    const available = tierOptions.some(({ tier }) => (tier ?? UNKNOWN_TIER_FILTER) === tierFilter)
    if (!showTierFilter || !available) setTierFilter('all')
  }, [showTierFilter, tierFilter, tierOptions])

  const runtimeFiltersPaused = runtimeState !== 'ready'
  const effectiveStatusFilter = runtimeFiltersPaused ? 'all' : statusFilter
  const effectiveConcurrencyFilter = runtimeFiltersPaused ? 'all' : concurrencyFilter

  // 筛选后行 → 排序 → 分页行
  const filteredRows = useMemo(() => {
    const kept = tierRows.filter((row) => {
      const runtime = runtimeByAccount.get(row.account_id)
      return matchesAccountStatus(row, runtime, effectiveStatusFilter, runtimeState)
        && matchesAccountHealth(row, runtime, effectiveConcurrencyFilter, runtimeState)
    })
    // 排序放在筛选之后、分页之前:先筛后排才能让「第 1 页」始终是当前筛选下最新的号。
    // RPM 排序要运行态;其余排序键不看第三个参数。
    const rpmById = new Map<string, number>()
    for (const [id, entry] of runtimeByAccount) {
      if (typeof entry.status.rpm_used === 'number') rpmById.set(id, entry.status.rpm_used)
    }
    return sortAccounts(kept, sortKey, rpmById, runtimeByAccount, runtimeState)
  }, [tierRows, effectiveConcurrencyFilter, effectiveStatusFilter, runtimeByAccount, runtimeState, sortKey])

  const activeFilters: string[] = []
  if (providerFilter !== 'all') activeFilters.push(`${t('filter.provider')}：${providerTabLabel(providerFilter)}`)
  if (tierFilter !== 'all') {
    activeFilters.push(`${t('filter.tier')}：${tierFilter === UNKNOWN_TIER_FILTER ? t('filter.tierUnknown') : tierFilter}`)
  }
  if (!runtimeFiltersPaused && statusFilter !== 'all') {
    const statusLabels = {
      ok: t('filter.statusOk'),
      abnormal: t('filter.statusAbnormal'),
      cooling: t('filter.statusCooling'),
      exhausted: t('filter.statusExhausted'),
      disabled: t('filter.statusDisabled'),
    }
    activeFilters.push(`${t('filter.status')}：${statusLabels[statusFilter]}`)
  }
  if (hideFree) activeFilters.push(t('filter.hideFree'))
  if (!runtimeFiltersPaused && concurrencyFilter !== 'all') {
    activeFilters.push(`${t('table.concurrency')}：${t(concurrencyFilter === 'full' ? 'accounts.health.full' : 'accounts.health.concurrencyAnomaly')}`)
  }
  const clearFilters = () => {
    setProviderFilter('all')
    setStatusFilter('all')
    setConcurrencyFilter('all')
    setTierFilter('all')
    handleHideFreeChange(false)
  }
  const filteredEmpty = (accountsQuery.data?.length ?? 0) > 0 && filteredRows.length === 0 && activeFilters.length > 0
    ? (
      <div className="space-y-3 px-3" data-filtered-empty>
        <p>{t('accounts.filteredEmpty')}</p>
        <ul className="flex flex-wrap items-center justify-center gap-1.5 text-xs" aria-label={t('accounts.activeFilters')}>
          {activeFilters.map((filter) => <li key={filter} className="rounded-full bg-muted px-2.5 py-1">{filter}</li>)}
        </ul>
        <Button variant="outline" size="sm" data-clear-filters onClick={clearFilters}>{t('accounts.clearFilters')}</Button>
      </div>
    )
    : undefined

  // 任一筛选/排序变化时重置到第 1 页
  useEffect(() => {
    setPage(1)
  }, [statusFilter, providerFilter, tierFilter, concurrencyFilter, sortKey, pageSize, hideFree])

  // 页码在渲染期钳到有效范围(不写回 state):筛选变化或 15s 运行态轮询令结果集缩小时,
  // 避免停留在越界的空白页(审查 H1/M1)。故意不走 setPage——否则每次运行态轮询都会把
  // 正在翻页的用户拽回第 1 页。分页切片与分页控件都用这个 currentPage,口径一致。
  const totalPages = Math.max(1, Math.ceil(filteredRows.length / pageSize))
  const currentPage = Math.min(page, totalPages)

  // 分页切片
  const pagedRows = useMemo(() => {
    const start = (currentPage - 1) * pageSize
    return filteredRows.slice(start, start + pageSize)
  }, [filteredRows, currentPage, pageSize])

  // 当前 provider 的配额口径（按 providerFilter 决定；'all' 时回落第一个**有号**的 provider）。
  // 注意必须 count > 0：providers 现在含计数为 0 的常驻项，取 providers[0] 会恒为 kiro,
  // 于是一台只有 cursor 号的机器配额表头会误称「积分」（cursor 是订阅制、无配额数字）。
  const effectiveProviderForQuota =
    providerFilter !== 'all'
      ? providerFilter
      : (providers.find((p) => p.count > 0)?.provider ?? '')
  const quotaKind = quotaKindForProvider(effectiveProviderForQuota)
  // 超额列:**当前页里有 cursor 号就显示**,而不是看 effectiveProviderForQuota。
  // 后者在默认的 'all' 视图下会回落成「第一个有号的 provider」(混部机器上通常是
  // kiro),于是超额列默认整列不渲染 —— 运维必须先把筛选切到 Cursor 才看得见,
  // 而「每个 cursor 号超额多少」恰恰是要一眼可见的信息。
  // 非 cursor 行在该列显示「—」(见 AccountTableRow:provider 不支持则无 on_demand),
  // 这点噪音远小于默认看不见的代价。
  const showOnDemand = pagedRows.some((r) => r.provider === 'cursor')

  // 积分对账:当前页 Kiro 号的**全时段**日志累计积分,与额度格里 Kiro 实时「已用」比对。
  // 只查本页的号(后端按 id 走索引),60s 一刷,不跟 15s 运行态轮询。
  const kiroIdsOnPage = useMemo(
    () => pagedRows.filter((r) => r.provider === 'kiro').map((r) => r.account_id),
    [pagedRows],
  )
  const creditTotalsQuery = useAccountCreditTotals(kiroIdsOnPage)
  // 查到了但某号没有任何用量行 = 我们从没用过它,日志累计记 0(行组件里按 0 处理);
  // 还没查到 / 查询失败 = undefined,额度格不显示对账信息。
  const loggedCreditsByAccount = useMemo(
    () =>
      creditTotalsQuery.data === undefined
        ? undefined
        : new Map(creditTotalsQuery.data.map((r) => [r.account_id, r.metering_credit])),
    [creditTotalsQuery.data],
  )

  // 额度窗口按 API 标准价折算:本页声明了(或能从 provider、标签推断出)窗口范围的号，
  // 以及绑定了 3P（google-plan）通道的号（统计近 30 天等效 API 额度）。
  // 60s 一刷,不跟 15s 运行态轮询；每次发起查询时重算新鲜 `nowSec`（防止页面滞留 >24h 撞 31 天上限）。
  const windowCostAccounts = useMemo<WindowCostAccountInput[]>(
    () =>
      pagedRows.flatMap((r) => {
        const rt = runtimeByAccount.get(r.account_id)
        const windows = rt?.online ? (rt.status.quota?.windows ?? []) : []
        const hasGooglePlan = r.provider === 'google-plan' || Boolean(r.google_plan_bound)
        return windows.length > 0 || hasGooglePlan
          ? [{
            accountId: r.account_id,
            provider: r.provider,
            googlePlanBound: Boolean(r.google_plan_bound),
            windows,
          }]
          : []
      }),
    [pagedRows, runtimeByAccount],
  )
  const windowCostPlan = useMemo(
    () => planWindowCosts(windowCostAccounts, Math.floor(Date.now() / 1000)),
    [windowCostAccounts],
  )
  const windowCostsQuery = useWindowCosts(
    windowCostPlan.keys,
    windowCostPlan.requests,
    (nowSec) => planWindowCosts(windowCostAccounts, nowSec),
  )

  // 编辑对话框跟随列表数据（refetch 后行被删则自动关闭）
  const editingRow =
    editingId !== null
      ? (accountsQuery.data?.find((row) => row.account_id === editingId) ?? null)
      : null

  // 「查看模型」弹窗同理跟随列表数据：需要整行（provider 决定可否编辑白名单、
  // model_allowlist 决定勾选基线），行被删则自动关闭。
  const modelsRow =
    modelsAccountId !== null
      ? (accountsQuery.data?.find((row) => row.account_id === modelsAccountId) ?? null)
      : null

  // 超额弹窗同理跟随列表数据；当前快照取 runtime 里的配额缓存（与表格同一数据源，
  // 设置成功后 invalidate 会一并刷新，弹窗里的「当前」不会停在旧值）。
  const onDemandRow =
    onDemandId !== null
      ? (accountsQuery.data?.find((row) => row.account_id === onDemandId) ?? null)
      : null
  const onDemandRuntime = onDemandId !== null ? runtimeByAccount.get(onDemandId) : undefined
  const onDemandCurrent = onDemandRuntime?.online
    ? onDemandRuntime.status.quota?.on_demand
    : undefined

  // 对话测试 / 重置卡弹窗同样跟随列表数据;重置卡的「当前」取 runtime 配额缓存。
  const rowById = (id: string | null) =>
    id !== null ? (accountsQuery.data?.find((row) => row.account_id === id) ?? null) : null
  const testChatRow = rowById(testChatId)
  const resetCreditRow = rowById(resetCreditId)
  const resetCreditRuntime = resetCreditId !== null ? runtimeByAccount.get(resetCreditId) : undefined
  const resetCreditCurrent = resetCreditRuntime?.online ? resetCreditRuntime.status.quota : undefined

  // 当前有 mutation 进行中的 account_id —— 只置灰对应行的按钮
  const busyId = updateMutation.isPending
    ? (updateMutation.variables?.id ?? null)
    : deleteMutation.isPending
      ? (deleteMutation.variables ?? null)
      : resetMutation.isPending
        ? (resetMutation.variables ?? null)
        : resetGooglePlanMutation.isPending
          ? (resetGooglePlanMutation.variables ?? null)
          : refreshMutation.isPending
            ? (refreshMutation.variables ?? null)
            : quotaMutation.isPending
              ? (quotaMutation.variables ?? null)
              : null

  // 每个操作发起即清掉上一次的刷新成功提示（"下次操作自动消失"）。
  const handleToggleDisabled = (row: AccountRow) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    updateMutation.mutate({ id: row.account_id, patch: { disabled: !row.disabled } })
  }
  const handleDelete = (id: string) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    deleteMutation.mutate(id)
  }
  const handleReset = (id: string) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    resetMutation.mutate(id)
  }
  const handleRefresh = (id: string) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    refreshMutation.mutate(id, { onSuccess: (data) => setRefreshOk(data) })
  }
  const handleFetchQuota = (id: string) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    quotaMutation.mutate(id, { onSuccess: (data) => setQuotaOk(data) })
  }
  const handleSyncExistingEgress = () => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    syncEgressMutation.mutate(undefined, {
      onSuccess: (data) => setEgressSyncOk(data),
    })
  }
  const handleUpdateGooglePlan = (id: string, patch: UpdateAccountPayload) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    if (typeof updateMutation.mutateAsync === 'function') {
      return updateMutation.mutateAsync({ id, patch })
    }
    updateMutation.mutate({ id, patch })
  }
  const handleResetGooglePlan = (id: string) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    resetGooglePlanMutation.mutate(id)
  }
  const handleBindGooglePlan = (row: AccountRow) => {
    setRefreshOk(null)
    setQuotaOk(null)
    setEgressSyncOk(null)
    setReauthRow(row)
    setReauthProvider('google-plan')
    setOauthOpen(true)
  }

  const actionError = updateMutation.isError
    ? updateMutation.error
    : deleteMutation.isError
      ? deleteMutation.error
      : resetMutation.isError
        ? resetMutation.error
        : resetGooglePlanMutation.isError
          ? resetGooglePlanMutation.error
          : refreshMutation.isError
            ? refreshMutation.error
            : quotaMutation.isError
              ? quotaMutation.error
              : syncEgressMutation.isError
                ? syncEgressMutation.error
                : null

  const queueInstances = (runtimeQuery.data ?? []).filter((instance) => instance.online && instance.queue)
  const queueWaiting = queueInstances.reduce((sum, item) => sum + (item.queue?.waiting ?? 0), 0)
  const queueCapacity = queueInstances.reduce((sum, item) => sum + (item.queue?.capacity ?? 0), 0)

  return (
    <div className="-mt-1 space-y-2 md:mt-0 md:space-y-6">
      <header className="flex items-center justify-between gap-3 md:items-end md:gap-4">
        <div>
          <p className="eyebrow hidden md:block">Accounts</p>
          <h1 className="font-display text-2xl font-black tracking-[-0.04em] md:mt-2 md:text-4xl">{t('accounts.title')}</h1>
          <p className="mt-2 hidden text-sm text-muted-foreground md:block">{t('accounts.subtitle')}</p>
        </div>
        <details className="relative md:hidden">
          <summary className="flex h-8 cursor-pointer list-none items-center gap-1.5 rounded-full border px-3 text-sm font-medium">
            {t('accounts.add')}
          </summary>
          <div className="absolute right-0 top-11 z-40 w-44 rounded-xl border bg-popover p-1.5 shadow-xl" onClick={(event) => event.currentTarget.closest('details')?.removeAttribute('open')}>
            <Button variant="ghost" className="w-full justify-start" onClick={() => setImportOpen(true)}><Upload className="h-4 w-4" />{t('accounts.import')}</Button>
            <Button variant="ghost" className="w-full justify-start" onClick={() => { setReauthRow(null); setReauthProvider(undefined); setOauthOpen(true) }}><KeyRound className="h-4 w-4" />{t('accounts.oauth')}</Button>
            <Button variant="ghost" className="w-full justify-start" onClick={() => { setKiloReauthRow(null); setKiloOpen(true) }}><Zap className="h-4 w-4" />{t('accounts.kilo')}</Button>
            <Button variant="ghost" className="w-full justify-start" onClick={() => setCursorOpen(true)}><MousePointer2 className="h-4 w-4" />{t('accounts.cursor')}</Button>
          </div>
        </details>
        <div className="hidden flex-wrap items-center gap-2 md:flex">
          <Button variant="outline" onClick={() => setImportOpen(true)}>
            <Upload className="h-4 w-4" />
            {t('accounts.import')}
          </Button>
          <Button variant="outline" onClick={() => { setReauthRow(null); setReauthProvider(undefined); setOauthOpen(true) }}>
            <KeyRound className="h-4 w-4" />
            {t('accounts.oauth')}
          </Button>
          <Button variant="outline" onClick={() => { setKiloReauthRow(null); setKiloOpen(true) }}>
            <Zap className="h-4 w-4" />
            {t('accounts.kilo')}
          </Button>
          <Button variant="outline" onClick={() => setCursorOpen(true)}>
            <MousePointer2 className="h-4 w-4" />
            {t('accounts.cursor')}
          </Button>
        </div>
      </header>

      {showTotalQuota && (
        <section className="rounded-2xl border bg-card px-5 py-4">
          <div className="mb-3 flex flex-wrap items-end justify-between gap-3">
            <div>
              <h2 className="text-sm font-medium">{t('accounts.totalQuota.title')}</h2>
              <p className="mt-1 text-xs text-muted-foreground">
                {quotaReady ? t('accounts.totalQuota.used', {
                  used: formatCredits(totalQuota.used), total: formatCredits(totalQuota.limit),
                  count: totalQuota.count,
                }) : '—'}
              </p>
            </div>
            <p className="text-xl font-semibold tabular-nums tracking-tight">
              {quotaReady ? t('accounts.totalQuota.remaining', { n: formatCredits(totalQuota.remaining) }) : '—'}
            </p>
          </div>
          <div role="progressbar" aria-label={t('accounts.totalQuota.title')}
            aria-valuemin={0} aria-valuemax={100} aria-valuenow={quotaReady ? totalQuota.percent : undefined}
            className="h-2 overflow-hidden rounded-full bg-muted">
            <div className={cn('h-full rounded-full transition-[width] duration-500',
              totalQuota.percent >= 90 ? 'bg-warning' : 'bg-primary')}
              style={{ width: `${quotaReady ? totalQuota.percent : 0}%` }} />
          </div>
          {totalQuota.pending > 0 && (
            <p className="mt-2 text-xs text-muted-foreground">{t('accounts.totalQuota.pending', { n: totalQuota.pending })}</p>
          )}
        </section>
      )}

      <AccountsHealthBar
        counts={healthCounts}
        statusValue={statusFilter}
        concurrencyValue={concurrencyFilter}
        onStatusChange={setStatusFilter}
        onConcurrencyChange={setConcurrencyFilter}
        disabled={runtimeFiltersPaused}
        queue={!isDesktop && queueInstances.length > 0 ? (
          <Badge variant="muted" className="shrink-0" data-mobile-queue>
            {t('accounts.queue.short')} {queueWaiting}/{queueCapacity}
          </Badge>
        ) : undefined}
      />
      {runtimeFiltersPaused && (
        <p className="px-1 text-xs text-muted-foreground" data-runtime-filter-hint>
          {t(runtimeState === 'loading' ? 'accounts.runtimeLoading' : 'accounts.runtimeUnavailable')}
        </p>
      )}

      {/* 外部代理池 (gw-egress) 状态与存量租约一键补登记条（仅配置 egress_service 时展示） */}
      {egressPoolStatusQuery.data?.configured && (
        <div
          data-testid="egress-pool-bar"
          className="flex flex-wrap items-center justify-between gap-2 rounded-xl border bg-card/60 px-3 py-2 text-xs md:rounded-2xl md:px-4"
        >
          <div className="flex flex-wrap items-center gap-2">
            <Globe2 className="h-4 w-4 text-primary" />
            {egressPoolStatusQuery.data.online ? (
              <>
                <Badge variant="success">{t('egressPool.online')}</Badge>
                {egressPoolStatusQuery.data.stats && (
                  <span className="tabular-nums text-muted-foreground">
                    {t('egressPool.summary', {
                      proxies: egressPoolStatusQuery.data.stats.total_proxies,
                      leases: egressPoolStatusQuery.data.stats.active_leases,
                    })}
                  </span>
                )}
              </>
            ) : (
              <>
                <Badge variant="warning">{t('egressPool.offline')}</Badge>
                {egressPoolStatusQuery.data.error && (
                  <span className="text-muted-foreground">{egressPoolStatusQuery.data.error}</span>
                )}
              </>
            )}
          </div>
          <Button
            type="button"
            variant="outline"
            size="sm"
            data-testid="egress-pool-sync-btn"
            disabled={!egressPoolStatusQuery.data.online || syncEgressMutation.isPending}
            onClick={handleSyncExistingEgress}
          >
            {syncEgressMutation.isPending ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <RefreshCw className="h-3.5 w-3.5" />
            )}
            {syncEgressMutation.isPending
              ? t('egressPool.syncing')
              : t('egressPool.syncExisting')}
          </Button>
        </div>
      )}

      {egressSyncOk !== null && actionError === null && (() => {
        const problemDetails = (egressSyncOk.details ?? []).filter(
          (d) => d.outcome === 'unmatched' || d.outcome === 'ambiguous' || d.outcome === 'failed',
        )
        return (
          <div data-testid="egress-pool-sync-result" className="space-y-1.5 px-1 text-xs">
            <div className="flex flex-wrap items-center gap-1.5 text-success">
              <CheckCircle2 className="h-3.5 w-3.5 shrink-0" />
              <span>
                {t('egressPool.syncDone', {
                  synced: egressSyncOk.synced,
                  adopted: egressSyncOk.adopted,
                  already: egressSyncOk.already_synced,
                  unmatched: egressSyncOk.unmatched,
                })}
                {egressSyncOk.ambiguous > 0 &&
                  t('egressPool.syncAmbiguous', { ambiguous: egressSyncOk.ambiguous })}
                {egressSyncOk.failed > 0 &&
                  t('egressPool.syncFailed', { failed: egressSyncOk.failed })}
              </span>
            </div>
            {problemDetails.length > 0 && (
              <details
                data-testid="egress-pool-sync-details"
                className="rounded-xl border border-amber-300/60 bg-amber-50/50 px-3 py-1.5 text-muted-foreground dark:border-amber-500/30 dark:bg-amber-950/30"
              >
                <summary className="cursor-pointer font-medium text-foreground">
                  {t('egressPool.syncDetailsToggle', { n: problemDetails.length })}
                </summary>
                <ul className="mt-1.5 space-y-1">
                  {problemDetails.map((d, idx) => (
                    <li
                      key={`${d.account_id}-${d.lane}-${idx}`}
                      className="flex flex-wrap items-center gap-x-2 gap-y-0.5"
                    >
                      <code className="font-mono text-foreground">{d.account_id}</code>
                      <span className="rounded bg-muted px-1 py-0.5 font-mono text-xs">
                        {d.outcome}
                      </span>
                      {d.reason && <span>{d.reason}</span>}
                    </li>
                  ))}
                </ul>
              </details>
            )}
          </div>
        )
      })()}

      {accountsQuery.isError && <ErrorNote error={accountsQuery.error} />}
      {/* 启停/删除/刷新失败时的提示（下一次操作发起时自动清除） */}
      {actionError !== null && <ErrorNote error={actionError} labelKey="common.actionFailed" />}

      {/* 刷新 token 成功的轻量反馈：账号 + 新 token 有效期（下次操作自动消失）。
          有 actionError 时不显示，避免成功条与残留错误条同时出现自相矛盾。 */}
      {refreshOk !== null && actionError === null && (
        <div className="flex flex-wrap items-center gap-1.5 px-1 text-xs text-success">
          <CheckCircle2 className="h-3.5 w-3.5 shrink-0" />
          <span>{t('accounts.refresh.success')}</span>
          <code className="rounded bg-muted px-1 font-mono">{refreshOk.account_id}</code>
          {refreshOk.expires_at && (
            <span className="text-muted-foreground">
              {t('accounts.refresh.expiresAt')} {new Date(refreshOk.expires_at).toLocaleString()}
            </span>
          )}
        </div>
      )}

      {/* 按需查额度成功的轻量反馈（下次操作自动消失） */}
      {quotaOk !== null && actionError === null && (
        <div className="flex flex-wrap items-center gap-1.5 px-1 text-xs text-success">
          <CheckCircle2 className="h-3.5 w-3.5 shrink-0" />
          <span>
            {quotaOk.verified && quotaOk.quota
              ? t('accounts.quota.fetched')
              : t('accounts.quota.fetchedEmpty')}
          </span>
          <code className="rounded bg-muted px-1 font-mono">{quotaOk.account_id}</code>
          {quotaOk.quota?.windows && quotaOk.quota.windows.length > 0 && (
            <span className="tabular-nums text-muted-foreground">
              {quotaOk.quota.windows
                .map((w) => `${w.label} ${Math.round(w.percent_used)}%`)
                .join(' · ')}
            </span>
          )}
        </div>
      )}

      {/* 排队实况：waiting/capacity。容量只算**开了排队且当前可服务**的号的并发之和，
          所以这个比值是真实拥挤度 —— 不会因为库里躺着一堆额度跑干的号而虚高。
          waiting 触到 capacity 时新请求立刻 503（不再排进来陪跑到超时）。
          旧 worker 不返回 queue 字段 → 整块不渲染，而不是显示 0/0 误导。 */}
      {queueInstances.length > 0 && (
        <details className="hidden rounded-xl border bg-card/60 px-3 py-2 text-xs md:block md:rounded-2xl md:px-4 md:py-3">
          <summary className="flex cursor-pointer list-none flex-wrap items-center gap-2">
            <Users className="h-4 w-4 text-muted-foreground" />
            <span className="font-medium">{t('accounts.queue.title')}</span>
            <span className={cn('tabular-nums', queueWaiting >= queueCapacity && queueCapacity > 0 && 'text-destructive')}>{queueWaiting} / {queueCapacity}</span>
            <span className="text-muted-foreground">· {queueInstances.length} workers</span>
          </summary>
          <div className="mt-3 grid gap-2 sm:grid-cols-2 lg:grid-cols-3">
            {queueInstances.map((item) => {
              const q = item.queue!
              return (
                <div key={item.instance} className="rounded-xl bg-muted/50 p-3">
                  <div className="font-medium">{item.group} · {q.waiting}/{q.capacity}</div>
                  <div className="mt-1 text-muted-foreground">{t('accounts.queue.enabledAccounts', { n: q.enabled_accounts })}</div>
                  <div className="mt-1 text-muted-foreground" title={t('accounts.queue.totalsHint')}>{t('accounts.queue.totals', { queued: q.queued_total ?? 0, paced: q.paced_total ?? 0 })}</div>
                </div>
              )
            })}
          </div>
        </details>
      )}

      {/* 有旧数据时继续展示并标明快照时间；完全没有数据才按未知降级。 */}
      {runtimeQuery.isError && (
        <div className="flex items-center gap-1.5 px-1 text-xs text-warning">
          <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
          <span>{runtimeQuery.data !== undefined
            ? t('accounts.runtimeStale', {
              time: new Date(runtimeQuery.dataUpdatedAt).toLocaleTimeString('zh-CN', {
                hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23',
              }),
            })
            : t('accounts.runtimeLoadFailed')}</span>
        </div>
      )}

      {/* 筛选条（含提供方 tab，取代原来独立的 provider Segment） */}
      <AccountsFilterBar
        statusFilter={statusFilter}
        onStatusChange={setStatusFilter}
        providerFilter={providerFilter}
        onProviderChange={setProviderFilter}
        providers={providers}
        tierFilter={tierFilter}
        onTierChange={setTierFilter}
        tiers={tierOptions}
        showTierFilter={showTierFilter}
        sortKey={sortKey}
        onSortChange={handleSortChange}
        statusDisabled={runtimeFiltersPaused}
        hideFree={hideFree}
        onHideFreeChange={handleHideFreeChange}
      />

      <AccountsTable
        data={pagedRows}
        loading={accountsQuery.isPending}
        empty={filteredEmpty}
        runtimeByAccount={runtimeByAccount}
        runtimeState={runtimeState}
        groupColors={groupColors}
        providerFilter={providerFilter}
        quotaKind={quotaKind}
        showOnDemand={showOnDemand}
        loggedCreditsByAccount={loggedCreditsByAccount}
        windowCosts={windowCostsQuery.data}
        busyId={busyId}
        onToggleDisabled={handleToggleDisabled}
        onEdit={(row) => setEditingId(row.account_id)}
        onDelete={handleDelete}
        onReset={handleReset}
        onRefresh={handleRefresh}
        onFetchQuota={handleFetchQuota}
        onViewModels={(row) => setModelsAccountId(row.account_id)}
        onEditOnDemand={(row) => setOnDemandId(row.account_id)}
        onUseResetCard={(row, anchor) => setResetCardTarget({ id: row.account_id, anchor })}
        onTestChat={(row) => setTestChatId(row.account_id)}
        onResetCredit={(row) => setResetCreditId(row.account_id)}
        onReauth={(row) => {
          setRefreshOk(null)
          setQuotaOk(null)
          if (row.provider === 'kilo') {
            setKiloReauthRow(row)
            setKiloOpen(true)
            return
          }
          setReauthRow(row)
          setReauthProvider(undefined)
          setOauthOpen(true)
        }}
        onUpdateGooglePlan={handleUpdateGooglePlan}
        onResetGooglePlan={handleResetGooglePlan}
        onBindGooglePlan={handleBindGooglePlan}
        kiloGptLinks={kiloGptLinks}
      />

      {/* 分页控件 */}
      <AccountsPagination
        page={currentPage}
        pageSize={pageSize}
        total={filteredRows.length}
        onPageChange={setPage}
        onPageSizeChange={(size) => {
          setPageSizeChoice(size)
          setPage(1)
        }}
      />

      <ImportAccountsDialog open={importOpen} onClose={() => setImportOpen(false)} />
      <OAuthAccountDialog
        open={oauthOpen}
        reauthRow={reauthRow}
        reauthProvider={reauthProvider}
        onClose={() => { setOauthOpen(false); setReauthRow(null); setReauthProvider(undefined) }}
      />
      <CursorAccountDialog open={cursorOpen} onClose={() => setCursorOpen(false)} />
      <KiloDeviceAuthDialog
        open={kiloOpen}
        reauthRow={kiloReauthRow}
        onClose={() => {
          setKiloOpen(false)
          setKiloReauthRow(null)
        }}
      />
      <EditAccountDialog
        open={editingRow !== null}
        row={editingRow}
        codexAccounts={codexAccounts}
        onClose={() => setEditingId(null)}
      />
      <AccountModelsDialog
        open={modelsRow !== null}
        row={modelsRow}
        onClose={() => setModelsAccountId(null)}
      />
      <OnDemandDialog
        open={onDemandRow !== null}
        row={onDemandRow}
        current={onDemandCurrent}
        onClose={() => setOnDemandId(null)}
      />
      {resetCardTarget !== null && <ResetCardPopover key={resetCardTarget.id} accountId={resetCardTarget.id}
        anchor={resetCardTarget.anchor}
        cards={runtimeByAccount.get(resetCardTarget.id)?.online
          ? runtimeByAccount.get(resetCardTarget.id)?.status.quota?.reset_cards : null}
        onClose={() => setResetCardTarget(null)} />}
      <TestChatDialog open={testChatRow !== null} row={testChatRow} onClose={() => setTestChatId(null)} />
      <ResetCreditDialog
        open={resetCreditRow !== null}
        row={resetCreditRow}
        current={resetCreditCurrent}
        onClose={() => setResetCreditId(null)}
      />
    </div>
  )
}
