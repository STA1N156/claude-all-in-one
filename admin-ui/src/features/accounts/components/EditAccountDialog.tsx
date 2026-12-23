import { useEffect, useState, type FormEvent } from 'react'
import { ChevronRight, Info, Link2, Loader2 } from 'lucide-react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Modal } from '@/components/ui/modal'
import { Segment } from '@/components/ui/segment'
import { Select } from '@/components/ui/select'
import {
  EgressPoolSidePanel,
  EgressPoolTriggerCard,
  formatEgressGeoShort,
  formatEgressGeoTooltip,
} from '@/features/egress-pool/components/EgressPoolPicker'
import { useEgressPoolStatus } from '@/features/egress-pool/hooks'
import { deriveEgressPoolMode } from '@/features/egress-pool/mode'
import { useGroups, useSaveMemberships } from '@/features/groups/hooks'
import { extractErrorMessage } from '@/lib/api'
import { useI18n } from '@/lib/i18n'
import { cn } from '@/lib/utils'

import { useUpdateAccount } from '../hooks'
import {
  KILO_GPT_PLAN_OPTIONS,
  readKiloLinkedCodexId,
  readKiloLinkedGptEmail,
  readKiloLinkedGptNote,
  readKiloLinkedGptPlan,
} from '../kilo-link'
import {
  diffMemberships,
  getMaskedRefreshToken,
  kiroEndpointValue,
  LOW_PRIORITY,
  parseConcurrency,
  parsePreferredLoad,
  preferredLoadText,
  priorityToTier,
  tierToPriority,
  type PriorityTier,
} from '../lib'
import type { AccountGroupMembership, AccountRow, UpdateAccountPayload } from '../types'
import { KiroRoutingFields } from './KiroRoutingFields'

const inputClass =
  'w-full rounded-2xl border bg-input px-4 py-2.5 text-sm outline-none transition-colors placeholder:text-muted-foreground'

interface EditAccountDialogProps {
  open: boolean
  /** 被编辑的账号行；open 为 true 时必有值。 */
  row: AccountRow | null
  /** 池内全部 Codex 账号（用于 Kilo 账号选择关联 GPT/Codex，复用 AccountsPage 已有列表零额外请求）。 */
  codexAccounts?: AccountRow[]
  onClose: () => void
}

/**
 * 编辑账号对话框：归属分组、**成员分组（每组独立优先级）**、并发数，
 * 以及可选的「更换凭据」折叠区。
 *
 * 归属（`group_name`）与成员边（`account_groups`）是两件事：前者只决定哪个 worker
 * 独占管它的运行态，后者才决定谁能用到它、在那个组里排第几。调度读的是**后者**。
 *
 * 凭据 textarea 留空 = 不动 extra；填了 = 增量合并（`extra_merge: true`，仅提交
 * `{ refresh_token }`，避免回传脱敏快照、`extra.proxy`、3P 配置或服务端独占 `egress_*` 字段）。
 */
export function EditAccountDialog({
  open,
  row,
  codexAccounts = [],
  onClose,
}: EditAccountDialogProps) {
  const { t } = useI18n()
  const groupsQuery = useGroups()
  const egressPoolStatus = useEgressPoolStatus()
  const egressPoolMode = deriveEgressPoolMode(egressPoolStatus)
  const egressPoolActive = egressPoolMode === 'online'
  const mutation = useUpdateAccount()
  const saveMemberships = useSaveMemberships()

  const [group, setGroup] = useState('')
  const [concurrency, setConcurrency] = useState('1')
  /**
   * 勾选的成员分组 → 组内优先级**原始数值**。键不存在 = 没勾。
   *
   * 存数值而不是高/低两档:后端 priority 是任意 i64,而 UI 只暴露两档。若草稿存档位、
   * 提交时再映射回 0/100,一条实际优先级 50 的边会在运维只改并发时被静默改写成 0。
   * 存原值 → 没碰过的组数值原样,差集判定"没变",一个请求都不发。
   */
  const [memberships, setMemberships] = useState<Record<string, number>>({})
  const [rotateOpen, setRotateOpen] = useState(false)
  const [token, setToken] = useState('')
  const [queueEnabled, setQueueEnabled] = useState(false)
  const [proxyUrl, setProxyUrl] = useState('')
  const [initialProxyUrl, setInitialProxyUrl] = useState('')
  const [selectedEgressProxyId, setSelectedEgressProxyId] = useState<string | null>(null)
  const [initialEgressProxyId, setInitialEgressProxyId] = useState<string | null>(null)
  const [googlePlanProxyUrl, setGooglePlanProxyUrl] = useState('')
  const [initialGooglePlanProxyUrl, setInitialGooglePlanProxyUrl] = useState('')
  const [selectedGpEgressProxyId, setSelectedGpEgressProxyId] = useState<string | null>(null)
  const [initialGpEgressProxyId, setInitialGpEgressProxyId] = useState<string | null>(null)
  // 模型白名单(extra.model_allowlist):UI 层是逗号分隔串;后端写侧校验并
  // 规范化成 JSON 数组落库。空串 = 清除(不限)。
  const [modelAllowlist, setModelAllowlist] = useState('')
  const [initialModelAllowlist, setInitialModelAllowlist] = useState('')
  // 上游驱动形态(extra.driver,cursor 专用)。2026-09-03 起 **Inference 直连是默认**:
  // '' = 默认(InferenceService 直连),'cli' = 退回 CLI 子进程,'wire' = 退回线协议。
  // 历史值 'inference' 与 '' 等价(都是默认),回填时归一成 ''。
  const [driver, setDriver] = useState('')
  // 池钉(extra.pool,cursor 专用):'' = 缺省混合(推理面为主),'bot' = 只烧
  // Bot 周池,'api' = 只烧月池(auto/api)。
  const [pool, setPool] = useState('')
  // Kiro 专属:上游端点(extra.kiro_endpoint,'' = 未指定,普通号一律走 responses)与
  // 中档优先目标负载(extra.preferred_load,输入框文本,空 = 关闭)。
  const [kiroEndpoint, setKiroEndpoint] = useState('')
  const [preferredLoad, setPreferredLoad] = useState('')
  const [initialPreferredLoad, setInitialPreferredLoad] = useState('')
  const [allowPaidModels, setAllowPaidModels] = useState(false)
  // Kilo 专属：可选关联池内 Codex 账号或登记池外 GPT 邮箱/套餐/备注（纯本地看板聚合，零上游探测）。
  const [kiloLinkedCodexId, setKiloLinkedCodexId] = useState('')
  const [initialKiloLinkedCodexId, setInitialKiloLinkedCodexId] = useState('')
  const [kiloLinkedGptEmail, setKiloLinkedGptEmail] = useState('')
  const [initialKiloLinkedGptEmail, setInitialKiloLinkedGptEmail] = useState('')
  const [kiloLinkedGptPlan, setKiloLinkedGptPlan] = useState('')
  const [initialKiloLinkedGptPlan, setInitialKiloLinkedGptPlan] = useState('')
  const [kiloLinkedGptNote, setKiloLinkedGptNote] = useState('')
  const [initialKiloLinkedGptNote, setInitialKiloLinkedGptNote] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const [pickerTarget, setPickerTarget] = useState<'primary' | 'gp' | null>(null)

  // 打开时预填当前值；编辑过程中列表 refetch 换引用不打断草稿
  useEffect(() => {
    if (open && row) {
      setGroup(row.group_name)
      setConcurrency(String(row.max_concurrency))
      setMemberships(Object.fromEntries((row.groups ?? []).map((m) => [m.name, m.priority])))
      setQueueEnabled(row.queue_enabled ?? false)
      setRotateOpen(false)
      setToken('')
      const currentProxy = typeof row.extra.proxy === 'string' ? row.extra.proxy : ''
      setProxyUrl(currentProxy)
      setInitialProxyUrl(currentProxy)
      const currentEgressProxyId =
        typeof row.egress_proxy_id === 'string' && row.egress_proxy_id.trim() !== ''
          ? row.egress_proxy_id.trim()
          : null
      setSelectedEgressProxyId(currentEgressProxyId)
      setInitialEgressProxyId(currentEgressProxyId)
      const currentGpProxy =
        typeof row.extra.google_plan_proxy === 'string' ? row.extra.google_plan_proxy : ''
      setGooglePlanProxyUrl(currentGpProxy)
      setInitialGooglePlanProxyUrl(currentGpProxy)
      const currentGpEgressProxyId =
        typeof row.google_plan_egress_proxy_id === 'string' &&
        row.google_plan_egress_proxy_id.trim() !== ''
          ? row.google_plan_egress_proxy_id.trim()
          : null
      setSelectedGpEgressProxyId(currentGpEgressProxyId)
      setInitialGpEgressProxyId(currentGpEgressProxyId)
      // 顶层回显是规范化后的 JSON 数组(或 null=不限);UI 层展示成逗号串。
      const currentAllowlist = Array.isArray(row.model_allowlist)
        ? row.model_allowlist.join(', ')
        : ''
      setModelAllowlist(currentAllowlist)
      setInitialModelAllowlist(currentAllowlist)
      setDriver(row.driver === 'wire' || row.driver === 'cli' ? row.driver : '')
      setPool(row.pool === 'bot' || row.pool === 'api' ? row.pool : '')
      setKiroEndpoint(kiroEndpointValue(row.kiro_endpoint))
      const currentPreferred = preferredLoadText(row.preferred_load)
      setPreferredLoad(currentPreferred)
      setInitialPreferredLoad(currentPreferred)
      setAllowPaidModels(row.allow_paid_models ?? false)
      const currentLinkedCodex = row.provider === 'kilo' ? (readKiloLinkedCodexId(row) ?? '') : ''
      const currentLinkedEmail = row.provider === 'kilo' ? (readKiloLinkedGptEmail(row) ?? '') : ''
      const currentLinkedPlan = row.provider === 'kilo' ? (readKiloLinkedGptPlan(row) ?? '') : ''
      const currentLinkedNote = row.provider === 'kilo' ? (readKiloLinkedGptNote(row) ?? '') : ''
      setKiloLinkedCodexId(currentLinkedCodex)
      setInitialKiloLinkedCodexId(currentLinkedCodex)
      setKiloLinkedGptEmail(currentLinkedEmail)
      setInitialKiloLinkedGptEmail(currentLinkedEmail)
      setKiloLinkedGptPlan(currentLinkedPlan)
      setInitialKiloLinkedGptPlan(currentLinkedPlan)
      setKiloLinkedGptNote(currentLinkedNote)
      setInitialKiloLinkedGptNote(currentLinkedNote)
      setError(null)
      setSaving(false)
      setPickerTarget(null)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open])

  const maskedToken = row ? getMaskedRefreshToken(row.extra) : null
  const busy = saving || mutation.isPending || saveMemberships.isPending

  const toggleMembership = (name: string) => {
    setMemberships((prev) => {
      if (name in prev) {
        const { [name]: _removed, ...rest } = prev
        return rest
      }
      // 新勾选默认「低」——和后端 default_member_priority 一致，也是更安全的一档：
      // 新号直接进高优先层会一上来吃掉全部新会话（2026-07-29 五个号 22 分钟被封的配置）。
      return { ...prev, [name]: LOW_PRIORITY }
    })
  }

  /** 只有用户**真的点了**高/低才写 0/100；没点过的组保持库里的原始数值。 */
  const setMembershipTier = (name: string, tier: PriorityTier) => {
    setMemberships((prev) => (name in prev ? { ...prev, [name]: tierToPriority(tier) } : prev))
  }

  const handleSubmit = (event: FormEvent) => {
    event.preventDefault()
    if (!row || busy) return

    const parsedConcurrency = parseConcurrency(concurrency)
    if (parsedConcurrency === null || (row.provider === 'kilo' && parsedConcurrency > 64)) {
      setError(
        t(
          row.provider === 'kilo'
            ? 'accounts.error.invalidKiloConcurrency'
            : 'accounts.error.invalidConcurrency',
        ),
      )
      return
    }
    if (
      row.provider === 'kilo' &&
      !row.disabled &&
      selectedEgressProxyId === null &&
      proxyUrl.trim() === '' &&
      (initialProxyUrl.trim() !== '' || initialEgressProxyId !== null)
    ) {
      setError(t('accounts.edit.kiloEnabledProxyRequired'))
      return
    }
    // 只有改过才校验:库里可能存着上限外的旧值(比如经 API 写的 100),没动它就不该拦住
    // 改别的字段的保存。
    const preferredChanged = preferredLoad.trim() !== initialPreferredLoad
    const parsedPreferredLoad = preferredChanged ? parsePreferredLoad(preferredLoad) : 0
    if (parsedPreferredLoad === null) {
      setError(t('accounts.error.invalidPreferredLoad'))
      return
    }
    setError(null)

    // 只 PATCH 变化的字段；凭据留空 = 不传 extra
    const patch: UpdateAccountPayload = {}
    if (group !== row.group_name) patch.group_name = group
    if (parsedConcurrency !== row.max_concurrency) patch.max_concurrency = parsedConcurrency
    const isPure3pAgy = row.provider === 'agy' && row.agy_has_credentials === false
    // Kilo 的 RT 绑定 DPoP 私钥，禁止单字段 RT 替换（需通过 Device Code 续签）。
    const trimmedToken =
      row.provider === 'google-plan' || row.provider === 'kilo' || isPure3pAgy
        ? ''
        : token.trim()
    if (trimmedToken !== '') {
      // 只提交新的 refresh_token(同 main):现有 access_token / expires_at 保留,由 worker 到期再刷。
      // 能走到这里的都是非 3P 凭据(google-plan / 纯 3P AGY / kilo 不展示更换凭据),无需清 AT(审查 S4)。
      patch.extra = { refresh_token: trimmedToken }
      patch.extra_merge = true
    }
    if (row.provider === 'kilo') {
      const nextCodex = kiloLinkedCodexId.trim()
      const nextEmail = kiloLinkedGptEmail.trim()
      const nextPlan = kiloLinkedGptPlan.trim()
      const nextNote = kiloLinkedGptNote.trim()
      const kiloExtra: Record<string, unknown> = {}
      if (nextCodex !== initialKiloLinkedCodexId) kiloExtra.linked_codex_account_id = nextCodex
      if (nextEmail !== initialKiloLinkedGptEmail) kiloExtra.linked_gpt_email = nextEmail
      if (nextPlan !== initialKiloLinkedGptPlan) kiloExtra.linked_gpt_plan = nextPlan
      if (nextNote !== initialKiloLinkedGptNote) kiloExtra.linked_gpt_note = nextNote
      if (Object.keys(kiloExtra).length > 0) {
        patch.extra = { ...(patch.extra ?? {}), ...kiloExtra }
        patch.extra_merge = true
      }
    }
    // 出口代理：在代理池手动点选了新节点时传 egress_proxy_id；否则沿用手动 proxy_url（''=清除，非空=设置）
    if (selectedEgressProxyId !== null && selectedEgressProxyId !== initialEgressProxyId) {
      patch.egress_proxy_id = selectedEgressProxyId
    } else if (proxyUrl !== initialProxyUrl) {
      patch.proxy_url = proxyUrl
    }
    // google_plan 独立代理：同理互斥发送 google_plan_egress_proxy_id 或 google_plan_proxy_url
    if (row.provider === 'agy') {
      if (selectedGpEgressProxyId !== null && selectedGpEgressProxyId !== initialGpEgressProxyId) {
        patch.google_plan_egress_proxy_id = selectedGpEgressProxyId
      } else if (googlePlanProxyUrl !== initialGooglePlanProxyUrl) {
        patch.google_plan_proxy_url = googlePlanProxyUrl
      }
    }
    // 排队开关：与原值比较，没动就不带 —— 否则对着不认这个字段的旧后端，
    // 只改并发也会让**整个保存**被判 400。
    if (queueEnabled !== (row.queue_enabled ?? false)) patch.queue_enabled = queueEnabled
    // model_allowlist: 不传=不动，'' = 清除（不限），非空 = 逗号分隔条目
    //（后端写侧校验：通配符只许末尾、非法字符 400，规范化成 JSON 数组落库）。
    if (modelAllowlist !== initialModelAllowlist) patch.model_allowlist = modelAllowlist
    // 驱动形态：与原值比较，没动就不带（同 queue_enabled 的理由：对着不认这个字段的
    // 旧后端，只改并发也会让整个保存被判 400）。'' = 清除回默认(inference 直连)。
    const currentDriver = row.driver === 'wire' || row.driver === 'cli' ? row.driver : ''
    if (driver !== currentDriver) patch.driver = driver
    // 池钉:与原值比较,没动就不带(同上的旧后端兼容理由)。'' = 清除回缺省混合。
    const currentPool = row.pool === 'bot' || row.pool === 'api' ? row.pool : ''
    if (pool !== currentPool) patch.pool = pool
    // Kiro 端点 / 中档优先:同样只在变了时才带(旧后端不认这两个字段,没动就别让整单 400)。
    if (kiroEndpoint !== kiroEndpointValue(row.kiro_endpoint)) patch.kiro_endpoint = kiroEndpoint
    if (preferredChanged) patch.preferred_load = parsedPreferredLoad
    if (allowPaidModels !== (row.allow_paid_models ?? false)) {
      patch.allow_paid_models = allowPaidModels
    }

    const draft: AccountGroupMembership[] = Object.entries(memberships).map(
      ([name, priority]) => ({ name, priority }),
    )
    const { upserts, removals } = diffMemberships(row.groups ?? [], draft)

    if (Object.keys(patch).length === 0 && upserts.length === 0 && removals.length === 0) {
      onClose()
      return
    }

    void (async () => {
      setSaving(true)
      try {
        // 账号字段先落：它失败(如改归属触发 CrossOwner 400)就整单中止，
        // 一条成员边都不动，不留半成品。
        if (Object.keys(patch).length > 0) {
          const updated = await mutation.mutateAsync({ id: row.account_id, patch })
          // 立即推进本地代理/租约基线：即使后续 saveMemberships 失败，重试时也不会重复触发 egress_proxy_id 换绑。
          const nextProxy = typeof updated?.extra?.proxy === 'string' ? updated.extra.proxy : proxyUrl
          const nextEgressId =
            typeof updated?.egress_proxy_id === 'string' && updated.egress_proxy_id.trim() !== ''
              ? updated.egress_proxy_id.trim()
              : patch.egress_proxy_id ?? (patch.proxy_url !== undefined ? null : selectedEgressProxyId)
          setProxyUrl(nextProxy)
          setInitialProxyUrl(nextProxy)
          setSelectedEgressProxyId(nextEgressId)
          setInitialEgressProxyId(nextEgressId)
          if (row.provider === 'agy') {
            const nextGpProxy =
              typeof updated?.extra?.google_plan_proxy === 'string'
                ? updated.extra.google_plan_proxy
                : googlePlanProxyUrl
            const nextGpEgressId =
              typeof updated?.google_plan_egress_proxy_id === 'string' &&
              updated.google_plan_egress_proxy_id.trim() !== ''
                ? updated.google_plan_egress_proxy_id.trim()
                : patch.google_plan_egress_proxy_id ??
                  (patch.google_plan_proxy_url !== undefined ? null : selectedGpEgressProxyId)
            setGooglePlanProxyUrl(nextGpProxy)
            setInitialGooglePlanProxyUrl(nextGpProxy)
            setSelectedGpEgressProxyId(nextGpEgressId)
            setInitialGpEgressProxyId(nextGpEgressId)
          }
          if (row.provider === 'kilo') {
            const hasRow = updated != null && typeof updated === 'object'
            const nextCodex = hasRow ? (readKiloLinkedCodexId(updated) ?? '') : kiloLinkedCodexId.trim()
            const nextEmail = hasRow ? (readKiloLinkedGptEmail(updated) ?? '') : kiloLinkedGptEmail.trim()
            const nextPlan = hasRow ? (readKiloLinkedGptPlan(updated) ?? '') : kiloLinkedGptPlan.trim()
            const nextNote = hasRow ? (readKiloLinkedGptNote(updated) ?? '') : kiloLinkedGptNote.trim()
            setKiloLinkedCodexId(nextCodex)
            setInitialKiloLinkedCodexId(nextCodex)
            setKiloLinkedGptEmail(nextEmail)
            setInitialKiloLinkedGptEmail(nextEmail)
            setKiloLinkedGptPlan(nextPlan)
            setInitialKiloLinkedGptPlan(nextPlan)
            setKiloLinkedGptNote(nextNote)
            setInitialKiloLinkedGptNote(nextNote)
          }
          if (trimmedToken !== '') setToken('')
        }
        const { failures } = await saveMemberships.mutateAsync({
          accountId: row.account_id,
          upserts,
          removals,
        })
        if (failures.length > 0) {
          // 不关弹窗。mutation 的 onSettled 已经失效了账号查询，重新拉到的 row.groups
          // 就是新基线，用户改掉出错的那几个再提交时差集自动跳过已成功的部分。
          setError(`${t('accounts.memberships.failed')} ${failures.join('；')}`)
          return
        }
        onClose()
      } catch (err) {
        setError(extractErrorMessage(err))
      } finally {
        setSaving(false)
      }
    })()
  }

  const hasDarioNode =
    row !== null && typeof row.extra.dario_node === 'string' && row.extra.dario_node.trim() !== ''
  const primaryRequiredProtocol: 'http' | undefined =
    row !== null &&
    (row.provider === 'codex' || row.provider === 'claude-dario' || row.provider === 'quick')
      ? 'http'
      : undefined
  const allowPrimaryDirect =
    row === null || (row.provider !== 'codex' && row.provider !== 'kilo') || row.disabled
  const agyPrimaryActive =
    row !== null &&
    row.provider === 'agy' &&
    row.agy_disabled !== true &&
    row.agy_has_credentials !== false

  const activeSidePanel =
    egressPoolActive && row !== null && pickerTarget === 'primary' && !hasDarioNode ? (
      <EgressPoolSidePanel
        key="primary"
        title={t('egressPool.panelTitle')}
        selectedProxyId={selectedEgressProxyId}
        directSelected={selectedEgressProxyId === null && proxyUrl === ''}
        allowDirect={allowPrimaryDirect}
        requiredProtocol={primaryRequiredProtocol}
        directLabelMode="clear"
        showTaintAction
        defaultProvider={row.provider}
        testIdPrefix="edit-primary-egress"
        onClose={() => setPickerTarget(null)}
        onSelectProxy={(proxyId) => {
          setSelectedEgressProxyId(proxyId)
          setProxyUrl(initialProxyUrl)
        }}
        onSelectDirect={() => {
          setSelectedEgressProxyId(null)
          setProxyUrl('')
        }}
      />
    ) : egressPoolActive && row !== null && row.provider === 'agy' && pickerTarget === 'gp' && !agyPrimaryActive ? (
      <EgressPoolSidePanel
        key="gp"
        title={t('egressPool.panelTitleGp')}
        selectedProxyId={selectedGpEgressProxyId}
        directSelected={selectedGpEgressProxyId === null && googlePlanProxyUrl === ''}
        directLabelMode="clearGp"
        showTaintAction
        defaultProvider="google-plan"
        testIdPrefix="edit-gp-egress"
        onClose={() => setPickerTarget(null)}
        onSelectProxy={(proxyId) => {
          setSelectedGpEgressProxyId(proxyId)
          setGooglePlanProxyUrl(initialGooglePlanProxyUrl)
        }}
        onSelectDirect={() => {
          setSelectedGpEgressProxyId(null)
          setGooglePlanProxyUrl('')
        }}
      />
    ) : null

  return (
    <Modal
      open={open && row !== null}
      onClose={onClose}
      title={t('accounts.edit.title')}
      sidePanel={activeSidePanel}
      onCloseSidePanel={() => setPickerTarget(null)}
    >
      {row !== null && (
        <form onSubmit={handleSubmit} className="mt-4 space-y-4">
          {/* 账号 ID（只读） */}
          <div className="space-y-1.5">
            <span className="text-xs font-medium text-muted-foreground">
              {t('accounts.field.id')}
            </span>
            <p>
              <code className="rounded-md bg-muted px-2 py-0.5 font-mono text-xs">
                {row.account_id}
              </code>
            </p>
          </div>

          {/* 归属分组（owner）——只管运行态归哪个 worker，不是权限 */}
          <div className="space-y-1.5">
            <label
              htmlFor="edit-account-group"
              className="text-xs font-medium text-muted-foreground"
            >
              {t('accounts.field.owner')}
            </label>
            <Select
              id="edit-account-group"
              value={group}
              onChange={(event) => setGroup(event.target.value)}
              className="w-full"
            >
              <option value="">{t('groups.ungrouped')}</option>
              {(groupsQuery.data ?? []).map((g) => (
                <option key={g.name} value={g.name}>
                  {g.name}
                </option>
              ))}
            </Select>
            <p className="text-xs text-muted-foreground">{t('accounts.field.ownerHint')}</p>
          </div>

          {/* 成员分组：谁能用这个号 + 组内排第几（调度真正读的就是这里） */}
          <div className="space-y-1.5">
            <span className="text-xs font-medium text-muted-foreground">
              {t('accounts.field.memberships')}
            </span>
            <div className="space-y-1 rounded-2xl border p-2">
              {(groupsQuery.data ?? []).map((g) => {
                const priority = memberships[g.name]
                const checked = priority !== undefined
                const tier = checked ? priorityToTier(priority) : undefined
                return (
                  <div key={g.name} className="flex items-center gap-2 px-1 py-0.5">
                    <label className="flex flex-1 items-center gap-2 text-sm">
                      <input
                        type="checkbox"
                        checked={checked}
                        onChange={() => toggleMembership(g.name)}
                        className="h-4 w-4 rounded border accent-primary"
                      />
                      <span className={cn(!checked && 'text-muted-foreground')}>{g.name}</span>
                    </label>
                    <div
                      className={cn(
                        'inline-flex rounded-xl bg-muted p-0.5 text-xs font-medium transition-opacity',
                        !checked && 'pointer-events-none opacity-40',
                      )}
                    >
                      {(['high', 'low'] as const).map((value) => (
                        <button
                          key={value}
                          type="button"
                          disabled={!checked}
                          onClick={() => setMembershipTier(g.name, value)}
                          className={cn(
                            'rounded-lg px-2.5 py-1 transition-colors',
                            tier === value
                              ? 'bg-background shadow-sm'
                              : 'text-muted-foreground',
                          )}
                        >
                          {t(`accounts.priorityTier.${value}`)}
                        </button>
                      ))}
                    </div>
                  </div>
                )
              })}
            </div>
            <p className="text-xs text-muted-foreground">{t('accounts.field.membershipsHint')}</p>
            {Object.keys(memberships).length === 0 && (
              <p className="text-xs text-destructive">{t('accounts.memberships.empty')}</p>
            )}
          </div>

          {/* 并发上限 */}
          <div className="space-y-1.5">
            <label
              htmlFor="edit-account-concurrency"
              className="text-xs font-medium text-muted-foreground"
            >
              {t('accounts.field.concurrency')}
            </label>
            <input
              id="edit-account-concurrency"
              type="number"
              min={1}
              max={row.provider === 'kilo' ? 64 : undefined}
              step={1}
              value={concurrency}
              onChange={(event) => setConcurrency(event.target.value)}
              className={inputClass}
            />
          </div>

          {/* 排队等冷却：逐号开关。
              企业号（ksk_/IdC）的上游并发跨租户共享，429 是跟别的买家抢同一个池子，
              等一下真的就有 —— 开了以后客户感知不到限速，只是变慢。
              社交号的 429 常伴额度见底，等待只会把客户多挂几秒后照样报错，别开。 */}
          <div className="space-y-1.5">
            <span className="text-xs font-medium text-muted-foreground">
              {t('accounts.field.queue')}
            </span>
            <div className="flex flex-wrap items-center gap-2">
              <Segment
                options={[
                  { value: 'off', label: t('accounts.queue.off') },
                  { value: 'on', label: t('accounts.queue.on') },
                ]}
                value={queueEnabled ? 'on' : 'off'}
                onChange={(v) => setQueueEnabled(v === 'on')}
              />
            </div>
            <p className="text-xs text-muted-foreground">{t('accounts.field.queueHint')}</p>
          </div>

          {/* 上游驱动形态：只对 cursor 家族有意义（别的 provider 读不到 extra.driver，
              露出来只会误导）。inference = 纯协议直连 InferenceService（默认：无进程校验、
              真实服务端缓存）；CLI = 子进程驱动官方 cursor-agent（回退项）；
              线协议 = 自己拼 protobuf 打 agent.v1.AgentService/Run（历史遗留）。
              切换约 30s 内经 worker sync 生效，不用重启。 */}
          {row?.provider === 'cursor' && (
            <div className="space-y-1.5">
              <span className="text-xs font-medium text-muted-foreground">
                {t('accounts.field.driver')}
              </span>
              <div className="flex flex-wrap items-center gap-2">
                <Segment
                  options={[
                    { value: '', label: t('accounts.driver.inference') },
                    { value: 'cli', label: t('accounts.driver.cli') },
                    { value: 'wire', label: t('accounts.driver.wire') },
                  ]}
                  value={driver}
                  onChange={(v) => setDriver(v)}
                />
              </div>
              <p className="text-xs text-muted-foreground">{t('accounts.field.driverHint')}</p>
            </div>
          )}

          {/* 池钉：只对 cursor 家族有意义。sand 身份（推理面）烧 Bot 周池，
              cli 身份（clidrv/wire）烧月池（auto/api）；钉死后绝不跨池。
              与驱动闸冲突时驱动优先（回滚命门）。约 30s 内经 worker sync 生效。 */}
          {row?.provider === 'cursor' && (
            <div className="space-y-1.5">
              <span className="text-xs font-medium text-muted-foreground">
                {t('accounts.field.pool')}
              </span>
              <div className="flex flex-wrap items-center gap-2">
                <Segment
                  options={[
                    { value: '', label: t('accounts.pool.mixed') },
                    { value: 'bot', label: t('accounts.pool.bot') },
                    { value: 'api', label: t('accounts.pool.api') },
                  ]}
                  value={pool}
                  onChange={(v) => setPool(v)}
                />
              </div>
              <p className="text-xs text-muted-foreground">{t('accounts.field.poolHint')}</p>
            </div>
          )}

          {/* Kiro 号专属：上游端点 + 中档优先。热改，约 30s 内经 worker sync 生效。 */}
          {row?.provider === 'kiro' && (
            <KiroRoutingFields
              endpoint={kiroEndpoint}
              originalEndpoint={kiroEndpointValue(row.kiro_endpoint)}
              onEndpointChange={setKiroEndpoint}
              allowPaidModels={allowPaidModels}
              onAllowPaidModelsChange={setAllowPaidModels}
              preferredLoad={preferredLoad}
              onPreferredLoadChange={setPreferredLoad}
            />
          )}

          {/* Kilo 号专属：关联 ChatGPT / Codex 账号元数据（面板本地聚合展示 GPT 套餐与实时 5h/周额度） */}
          {row?.provider === 'kilo' && (
            <div
              data-edit-kilo-gpt-link
              className="space-y-3 rounded-2xl border border-border bg-muted/20 p-3"
            >
              <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
                <Link2 className="h-3.5 w-3.5 text-primary" />
                <span>{t('accounts.edit.kiloGptLinkTitle')}</span>
              </div>
              <p className="text-xs text-muted-foreground">{t('accounts.edit.kiloGptLinkHint')}</p>

              <div className="space-y-1.5">
                <label
                  htmlFor="edit-kilo-linked-codex"
                  className="text-xs font-medium text-muted-foreground"
                >
                  {t('accounts.edit.kiloLinkedCodex')}
                </label>
                <Select
                  id="edit-kilo-linked-codex"
                  value={kiloLinkedCodexId}
                  onChange={(event) => setKiloLinkedCodexId(event.target.value)}
                  className="w-full"
                >
                  <option value="">{t('accounts.edit.kiloLinkedCodexNone')}</option>
                  {initialKiloLinkedCodexId !== '' &&
                    !codexAccounts.some((c) => c.account_id === initialKiloLinkedCodexId) && (
                      <option value={initialKiloLinkedCodexId}>
                        {t('accounts.edit.kiloLinkedCodexDeleted', {
                          id: initialKiloLinkedCodexId,
                        })}
                      </option>
                    )}
                  {codexAccounts.map((c) => {
                    const email =
                      typeof c.extra?.email === 'string' && c.extra.email.trim() !== ''
                        ? c.extra.email.trim()
                        : null
                    const plan =
                      typeof c.extra?.plan_type === 'string' && c.extra.plan_type.trim() !== ''
                        ? c.extra.plan_type.trim().toUpperCase()
                        : null
                    return (
                      <option key={c.account_id} value={c.account_id}>
                        {[c.account_id, email, plan].filter(Boolean).join(' · ')}
                      </option>
                    )
                  })}
                </Select>
              </div>

              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <label
                    htmlFor="edit-kilo-linked-email"
                    className="text-xs font-medium text-muted-foreground"
                  >
                    {t('accounts.edit.kiloLinkedGptEmail')}
                  </label>
                  <input
                    id="edit-kilo-linked-email"
                    value={kiloLinkedGptEmail}
                    onChange={(event) => setKiloLinkedGptEmail(event.target.value)}
                    placeholder={t('accounts.edit.kiloLinkedGptEmailPlaceholder')}
                    spellCheck={false}
                    autoComplete="off"
                    className={inputClass}
                  />
                </div>
                <div className="space-y-1.5">
                  <label
                    htmlFor="edit-kilo-linked-plan"
                    className="text-xs font-medium text-muted-foreground"
                  >
                    {t('accounts.edit.kiloLinkedGptPlan')}
                  </label>
                  <Select
                    id="edit-kilo-linked-plan"
                    value={kiloLinkedGptPlan}
                    onChange={(event) => setKiloLinkedGptPlan(event.target.value)}
                    className="w-full"
                  >
                    <option value="">{t('accounts.edit.kiloLinkedGptPlanNone')}</option>
                    {KILO_GPT_PLAN_OPTIONS.map((p) => (
                      <option key={p} value={p}>
                        {p.toUpperCase()}
                      </option>
                    ))}
                  </Select>
                </div>
              </div>

              <div className="space-y-1.5">
                <label
                  htmlFor="edit-kilo-linked-note"
                  className="text-xs font-medium text-muted-foreground"
                >
                  {t('accounts.edit.kiloLinkedGptNote')}
                </label>
                <input
                  id="edit-kilo-linked-note"
                  value={kiloLinkedGptNote}
                  onChange={(event) => setKiloLinkedGptNote(event.target.value)}
                  placeholder={t('accounts.edit.kiloLinkedGptNotePlaceholder')}
                  className={inputClass}
                />
              </div>
            </div>
          )}

          {/* 出口代理（可选）：代理池在线时表单内展示摘要卡，点按钮在主弹窗右侧展开代理池管理面板 */}
          <div className="space-y-2">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <label
                htmlFor="edit-account-proxy"
                className="text-xs font-medium text-muted-foreground"
              >
                {t('accounts.field.proxy')}
              </label>
              {row.egress_geo && (
                <Badge
                  variant="muted"
                  data-edit-egress-geo
                  title={formatEgressGeoTooltip(row.egress_geo)}
                >
                  {formatEgressGeoShort(row.egress_geo, t)}
                  {row.egress_geo.exit_ip ? ` · ${row.egress_geo.exit_ip}` : ''}
                </Badge>
              )}
            </div>
            {hasDarioNode && (
              <p className="text-xs text-muted-foreground">{t('egressPool.darioNodeLocked')}</p>
            )}
            {egressPoolActive && (
              <EgressPoolTriggerCard
                selectedProxyId={selectedEgressProxyId}
                directSelected={selectedEgressProxyId === null && proxyUrl === ''}
                panelOpen={pickerTarget === 'primary'}
                disabled={hasDarioNode}
                allowDirect={allowPrimaryDirect}
                directLabelMode="clear"
                fallbackGeo={row.egress_geo}
                testIdPrefix="edit-primary-egress"
                onTogglePanel={() =>
                  setPickerTarget((prev) => (prev === 'primary' ? null : 'primary'))
                }
                onSelectDirect={() => {
                  setSelectedEgressProxyId(null)
                  setProxyUrl('')
                }}
              />
            )}
            <input
              id="edit-account-proxy"
              type="text"
              disabled={hasDarioNode}
              value={proxyUrl}
              onChange={(event) => {
                setProxyUrl(event.target.value)
                setSelectedEgressProxyId(null)
              }}
              placeholder={
                egressPoolActive
                  ? t('egressPool.manualUrlToggle')
                  : t('accounts.field.proxyPlaceholder')
              }
              spellCheck={false}
              autoComplete="off"
              className={cn(inputClass, hasDarioNode && 'cursor-not-allowed opacity-55')}
            />
            {row.provider === 'kilo' &&
              selectedEgressProxyId === null &&
              proxyUrl.trim() === '' &&
              (initialProxyUrl.trim() !== '' || initialEgressProxyId !== null) && (
                <p
                  data-edit-kilo-clear-proxy-warning
                  className={cn(
                    'rounded-xl border px-3 py-2 text-xs',
                    row.disabled
                      ? 'border-amber-300/80 bg-amber-50/70 text-amber-950 dark:border-amber-500/35 dark:bg-amber-950/40 dark:text-amber-100'
                      : 'border-destructive/40 bg-destructive/10 text-destructive',
                  )}
                >
                  {row.disabled
                    ? t('accounts.edit.kiloClearProxyWarning')
                    : t('accounts.edit.kiloEnabledProxyRequired')}
                </p>
              )}
          </div>

          {/* 3P 独立代理（AGY 账号专用）：仅作用于内置第三方通道，清空即回落宿主代理 */}
          {row.provider === 'agy' && (
            <div className="space-y-2">
              <div className="flex items-center justify-between gap-2">
                <label
                  htmlFor="edit-account-gp-proxy"
                  className="text-xs font-medium text-muted-foreground"
                >
                  {t('accounts.field.googlePlanProxy')}
                </label>
                <div className="flex items-center gap-2">
                  {row.google_plan_egress_geo && (
                    <Badge
                      variant="muted"
                      title={formatEgressGeoTooltip(row.google_plan_egress_geo)}
                    >
                      {formatEgressGeoShort(row.google_plan_egress_geo, t)}
                    </Badge>
                  )}
                  {(googlePlanProxyUrl !== '' || selectedGpEgressProxyId !== null) && (
                    <button
                      type="button"
                      data-clear-gp-proxy
                      onClick={() => {
                        setSelectedGpEgressProxyId(null)
                        setGooglePlanProxyUrl('')
                      }}
                      className="text-xs text-muted-foreground hover:text-foreground"
                    >
                      {t('accounts.field.proxyClear')}
                    </button>
                  )}
                </div>
              </div>
              {agyPrimaryActive && (
                <p className="text-xs text-muted-foreground">
                  {t('egressPool.agyPrimaryH2Locked')}
                </p>
              )}
              {egressPoolActive && (
                <EgressPoolTriggerCard
                  selectedProxyId={selectedGpEgressProxyId}
                  directSelected={selectedGpEgressProxyId === null && googlePlanProxyUrl === ''}
                  panelOpen={pickerTarget === 'gp'}
                  disabled={agyPrimaryActive}
                  directLabelMode="clearGp"
                  fallbackGeo={row.google_plan_egress_geo}
                  testIdPrefix="edit-gp-egress"
                  onTogglePanel={() => setPickerTarget((prev) => (prev === 'gp' ? null : 'gp'))}
                  onSelectDirect={() => {
                    setSelectedGpEgressProxyId(null)
                    setGooglePlanProxyUrl('')
                  }}
                />
              )}
              <input
                id="edit-account-gp-proxy"
                type="text"
                value={googlePlanProxyUrl}
                onChange={(event) => {
                  setGooglePlanProxyUrl(event.target.value)
                  setSelectedGpEgressProxyId(null)
                }}
                placeholder={t('accounts.field.googlePlanProxyPlaceholder')}
                spellCheck={false}
                autoComplete="off"
                className={inputClass}
              />
              <p className="text-xs text-muted-foreground">
                {t('accounts.field.googlePlanProxyHint')}
              </p>
            </div>
          )}

          {/* 模型白名单（可选）：该号允许服务的模型，逗号分隔；留空 = 不限。
              条目是 Run 侧模型名或「前缀*」（星号仅限末尾），后端写侧校验、
              规范化成 JSON 数组落库。典型：只有自家模型的号写 default,composer*,grok* */}
          <div className="space-y-1.5">
            <label
              htmlFor="edit-account-model-allowlist"
              className="text-xs font-medium text-muted-foreground"
            >
              {t('accounts.field.modelAllowlist')}
            </label>
            <input
              id="edit-account-model-allowlist"
              type="text"
              value={modelAllowlist}
              onChange={(event) => setModelAllowlist(event.target.value)}
              placeholder={t('accounts.field.modelAllowlistPlaceholder')}
              spellCheck={false}
              autoComplete="off"
              className={inputClass}
            />
            <p className="text-xs text-muted-foreground">
              {t('accounts.field.modelAllowlistHint')}
            </p>
          </div>

          {/* 更换凭据：默认折叠；展示脱敏尾号便于核对。
              google-plan 或纯 3P AGY 账号无独立可手换的 AGY refresh_token，隐藏该区块并展示引导提示。 */}
          {row.provider === 'google-plan' ||
          row.provider === 'kilo' ||
          (row.provider === 'agy' && row.agy_has_credentials === false) ? (
            <p
              data-google-plan-rotate-note
              className="flex items-start gap-1.5 rounded-2xl border border-dashed border-primary/30 bg-primary/5 p-3 text-xs text-muted-foreground"
            >
              <Info className="mt-0.5 h-3.5 w-3.5 shrink-0 text-primary" />
              {row.provider === 'agy'
                ? t('accounts.edit.rotateDisabledPure3p')
                : row.provider === 'kilo'
                  ? t('accounts.edit.rotateDisabledKilo')
                  : t('accounts.edit.rotateDisabledGooglePlan')}
            </p>
          ) : (
            <div className="space-y-1.5">
              <button
                type="button"
                onClick={() => setRotateOpen((prev) => !prev)}
                className="inline-flex items-center gap-1 rounded text-xs font-medium text-muted-foreground transition-colors hover:text-foreground focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
              >
                <ChevronRight
                  className={cn('h-3.5 w-3.5 transition-transform', rotateOpen && 'rotate-90')}
                />
                {t('accounts.edit.rotateToggle')}
              </button>
              {rotateOpen && (
                <div className="space-y-1.5">
                  <p className="text-xs text-muted-foreground">
                    {t('accounts.edit.currentToken')}:{' '}
                    <code className="rounded bg-muted px-1.5 py-0.5 font-mono">
                      {maskedToken ?? '—'}
                    </code>
                  </p>
                  <textarea
                    value={token}
                    onChange={(event) => setToken(event.target.value)}
                    placeholder={t('accounts.field.refreshTokenPlaceholder')}
                    rows={3}
                    spellCheck={false}
                    autoComplete="off"
                    className={`${inputClass} resize-none font-mono text-xs leading-5`}
                  />
                  <p className="text-xs text-muted-foreground">{t('accounts.edit.rotateHint')}</p>
                </div>
              )}
            </div>
          )}

          {error !== null && <p className="text-sm text-destructive">{error}</p>}

          {/* worker 周期同步提示 */}
          <p className="flex items-center gap-1.5 text-xs text-muted-foreground">
            <Info className="h-3.5 w-3.5 shrink-0" />
            {t('accounts.syncHint')}
          </p>

          <div className="flex justify-end gap-2 pt-1">
            <Button variant="ghost" onClick={onClose}>
              {t('common.cancel')}
            </Button>
            <Button type="submit" disabled={busy}>
              {busy && <Loader2 className="h-4 w-4 animate-spin" />}
              {busy ? t('accounts.edit.saving') : t('accounts.edit.submit')}
            </Button>
          </div>
        </form>
      )}
    </Modal>
  )
}
