import { useEffect, useRef, useState } from 'react'
import { AlertTriangle, CheckCircle2, ChevronRight, Copy, ExternalLink, Info, Loader2 } from 'lucide-react'

import { Button } from '@/components/ui/button'
import { Modal } from '@/components/ui/modal'
import { Select } from '@/components/ui/select'
import {
  EgressPoolSidePanel,
  EgressPoolTriggerCard,
} from '@/features/egress-pool/components/EgressPoolPicker'
import { useEgressPoolStatus } from '@/features/egress-pool/hooks'
import { deriveEgressPoolMode } from '@/features/egress-pool/mode'
import { useGroups } from '@/features/groups/hooks'
import type { GroupRow } from '@/features/groups/types'
import { useNodes } from '@/features/nodes/hooks'
import { useSettings } from '@/features/settings/hooks'
import { extractErrorMessage, getErrorStatus } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { useI18n } from '@/lib/i18n'
import { cn } from '@/lib/utils'

import type { OAuthPreviewResult, OAuthProvider } from '../api'
import {
  useAccounts,
  useCreateAccount,
  useOAuthCommit,
  useOAuthComplete,
  useOAuthCompletePreview,
  useOAuthDiscard,
  useOAuthStart,
} from '../hooks'
import { parseConcurrency } from '../lib'
import { ACCOUNT_ID_PATTERN, type AccountRow } from '../types'

const NON_DARIO_GROUP_NAME_PATTERN =
  /(?:^|[-_.\s])(google[-_.]?plan|ultra[-_.]?3p|gplan|agy|kiro|cursor|codex)(?:$|[-_.\s])/i
const NON_DARIO_GROUP_NOTE_PATTERN =
  /(?:google[-_.\s]?plan|ultra[-_.\s]?3p|\bgplan\b|\bagy\b|\bkiro\b|\bcursor\b|\bcodex\b)/i
const DARIO_GROUP_NAME_PATTERN = /(?:^|[-_.\s])(claude[-_.]?dario|dario|ccmax)(?:$|[-_.\s])/i
const DARIO_GROUP_NOTE_PATTERN = /(?:claude[-_.\s]?dario|\bdario\b|\bccmax\b)/i

const GOOGLE_PLAN_GROUP_NAME_PATTERN = /(?:^|[-_.\s])(google[-_.]?plan|ultra[-_.]?3p|gplan)(?:$|[-_.\s])/i
const GOOGLE_PLAN_GROUP_NOTE_PATTERN = /(?:google[-_.\s]?plan|ultra[-_.\s]?3p|\bgplan\b)/i

const CODEX_GROUP_NAME_PATTERN = /(?:^|[-_.\s])(codex|openai[-_.]?codex)(?:$|[-_.\s])/i
const CODEX_GROUP_NOTE_PATTERN = /(?:\bcodex\b|openai[-_.\s]?codex)/i

/**
 * 判断所选分组是否为非 claude-dario 组（如 google-plan / Ultra 3P / Codex / AGY 或未知空自定义组）。
 * `.credentials.json` 旁路硬编码了 `provider: 'claude-dario'`，对无法确认为 claude-dario 的
 * 自定义空分组必须 fail-closed 隐藏，避免操作员误把 dario 凭据写进空 AGY/3P/Codex 组。
 */
export function isNonDarioOAuthGroup(
  groupName: string,
  accounts: readonly Pick<AccountRow, 'group_name' | 'provider'>[],
  groups: readonly Pick<GroupRow, 'name' | 'note'>[] = [],
): boolean {
  const name = groupName.trim()
  if (name === '') {
    const ungrouped = accounts.filter((a) => a.group_name === '')
    if (ungrouped.length > 0) {
      return !ungrouped.some((a) => a.provider === 'claude-dario')
    }
    return false
  }
  const owned = accounts.filter((a) => a.group_name === name)
  if (owned.length > 0) {
    return !owned.some((a) => a.provider === 'claude-dario')
  }
  if (NON_DARIO_GROUP_NAME_PATTERN.test(name)) return true
  const matchedGroup = groups.find((g) => g.name === name)
  if (matchedGroup?.note && NON_DARIO_GROUP_NOTE_PATTERN.test(matchedGroup.note)) {
    return true
  }
  if (DARIO_GROUP_NAME_PATTERN.test(name)) return false
  if (matchedGroup?.note && DARIO_GROUP_NOTE_PATTERN.test(matchedGroup.note)) {
    return false
  }
  return true
}

/** 判断所选分组是否明确为 google-plan (3P) 分组（按组内账号或分组名/备注识别）。 */
export function isGooglePlanOAuthGroup(
  groupName: string,
  accounts: readonly Pick<AccountRow, 'group_name' | 'provider'>[],
  groups: readonly Pick<GroupRow, 'name' | 'note'>[] = [],
): boolean {
  const name = groupName.trim()
  if (name === '') return false
  const owned = accounts.filter((a) => a.group_name === name)
  if (owned.length > 0) {
    return owned.some((a) => a.provider === 'google-plan')
  }
  if (GOOGLE_PLAN_GROUP_NAME_PATTERN.test(name)) return true
  const matchedGroup = groups.find((g) => g.name === name)
  return Boolean(matchedGroup?.note && GOOGLE_PLAN_GROUP_NOTE_PATTERN.test(matchedGroup.note))
}

/** 判断所选分组是否明确为 Codex 分组（按组内账号或分组名/备注识别）。 */
export function isCodexOAuthGroup(
  groupName: string,
  accounts: readonly Pick<AccountRow, 'group_name' | 'provider'>[],
  groups: readonly Pick<GroupRow, 'name' | 'note'>[] = [],
): boolean {
  const name = groupName.trim()
  if (name === '') return false
  const owned = accounts.filter((a) => a.group_name === name)
  if (owned.length > 0) {
    return owned.some((a) => a.provider === 'codex')
  }
  if (CODEX_GROUP_NAME_PATTERN.test(name)) return true
  const matchedGroup = groups.find((g) => g.name === name)
  return Boolean(matchedGroup?.note && CODEX_GROUP_NOTE_PATTERN.test(matchedGroup.note))
}

export type ResolvedReauthEgress =
  | { kind: 'proxy'; url: string; source: 'google_plan_proxy' | 'proxy' }
  | { kind: 'node'; node: string }
  | { kind: 'direct' }

/**
 * 解析原位续签 / 绑定 3P 将沿用的实际出口（与后端 `gw_core::account::effective_google_plan_proxy` 口径一致：
 * AGY 主通道关闭或无凭证时 `google_plan_proxy` 优先、回落宿主 `proxy`；AGY 主通道活跃时强制对齐宿主 `proxy`）。
 */
export function resolveReauthEgress(
  row: Pick<AccountRow, 'provider' | 'extra' | 'agy_disabled' | 'agy_has_credentials'>,
  reauthProvider?: OAuthProvider,
): ResolvedReauthEgress {
  const extra = row.extra ?? {}
  const gpProxy =
    typeof extra.google_plan_proxy === 'string' && extra.google_plan_proxy.trim() !== ''
      ? extra.google_plan_proxy.trim()
      : null
  const hostProxy =
    typeof extra.proxy === 'string' && extra.proxy.trim() !== ''
      ? extra.proxy.trim()
      : null
  const darioNode =
    typeof extra.dario_node === 'string' && extra.dario_node.trim() !== ''
      ? extra.dario_node.trim()
      : null

  if (row.provider === 'agy' && reauthProvider === 'google-plan') {
    const agyChannelDisabled = row.agy_has_credentials === false || row.agy_disabled === true
    if (agyChannelDisabled) {
      if (gpProxy !== null) return { kind: 'proxy', url: gpProxy, source: 'google_plan_proxy' }
      if (hostProxy !== null) return { kind: 'proxy', url: hostProxy, source: 'proxy' }
      return { kind: 'direct' }
    }
    if (hostProxy !== null) return { kind: 'proxy', url: hostProxy, source: 'proxy' }
    return { kind: 'direct' }
  }
  if (row.provider === 'google-plan' || row.provider === 'codex') {
    if (hostProxy !== null) return { kind: 'proxy', url: hostProxy, source: 'proxy' }
    return { kind: 'direct' }
  }
  if (darioNode !== null) return { kind: 'node', node: darioNode }
  if (hostProxy !== null) return { kind: 'proxy', url: hostProxy, source: 'proxy' }
  return { kind: 'direct' }
}

const inputClass =
  'w-full rounded-2xl border bg-input px-4 py-2.5 text-sm outline-none transition-colors placeholder:text-muted-foreground'

function gatewayLabel(url: string, i: number): string {
  let host = url
  try {
    host = new URL(url).host || url
  } catch {
    host = url
  }
  return `${i + 1}. ${host}`
}

interface OAuthAccountDialogProps {
  open: boolean
  /** 非空时进入「原位续签 / 绑定」模式（自动调用 start({ account_id, reauth: true, provider? })，沿用原组与原出口）。 */
  reauthRow?: AccountRow | null
  /** 可选指定原位续签/绑定的 OAuth 提供方（如在已有 AGY 账号上绑定或 7 天续签 3P 时传 `'google-plan'`）。 */
  reauthProvider?: OAuthProvider
  onClose: () => void
}

/**
 * OAuth 上号 / 刷 RT / 原位续签对话框（支持 claude-dario、google-plan 与 codex）。
 * - 新建流程（三步）：填表单（account_id 可留空，支持代理池 / 手动代理 / Codex 直连仅刷 RT）→
 *   浏览器授权拿回调 → 换码先展示 Refresh Token 与完整凭据预览，由操作员选择「确认上号」或「不上号关闭」。
 * - 原位续签（两步）：沿用原组与原出口，换码成功后直接合并更新凭据并重置运行态。
 */
export function OAuthAccountDialog({
  open,
  reauthRow = null,
  reauthProvider,
  onClose,
}: OAuthAccountDialogProps) {
  const { t } = useI18n()
  const accountsQuery = useAccounts()
  const groupsQuery = useGroups()
  const settingsQuery = useSettings()
  const egressPoolStatus = useEgressPoolStatus()
  const egressPoolMode = deriveEgressPoolMode(egressPoolStatus)
  const gateways = settingsQuery.data?.egress_pool ?? []
  // 子机列表:没部署 hub 时查询会失败,nodes 为空 → 下面那个下拉根本不渲染,行为与以前一致。
  const nodesQuery = useNodes()
  const nodes = nodesQuery.data?.nodes ?? []
  const startMutation = useOAuthStart()
  const completeMutation = useOAuthComplete()
  const completePreviewMutation = useOAuthCompletePreview()
  const commitMutation = useOAuthCommit()
  const discardMutation = useOAuthDiscard()
  const createMutation = useCreateAccount()

  const reqIdRef = useRef(0)

  const [accountId, setAccountId] = useState('')
  const [group, setGroup] = useState('')
  const [concurrency, setConcurrency] = useState('2')
  // 仅当用户手动修改并发输入时才在 oauth_start 请求中显式覆盖，避免覆盖后端默认并发。
  const [concurrencyEdited, setConcurrencyEdited] = useState(false)
  const [egress, setEgress] = useState('direct')
  const [egressTouched, setEgressTouched] = useState(false)
  const [manualProxy, setManualProxy] = useState('')
  const [poolPanelOpen, setPoolPanelOpen] = useState(false)
  const [node, setNode] = useState('')
  // 步骤2 状态:start 成功后填入 authorize URL + state。
  const [authorizeUrl, setAuthorizeUrl] = useState('')
  const [state, setState] = useState('')
  const [resolvedServerProxy, setResolvedServerProxy] = useState<string | null>(null)
  const [startDirectMintOnly, setStartDirectMintOnly] = useState(false)
  const [code, setCode] = useState('')
  const [copied, setCopied] = useState(false)
  // 步骤3 状态:新建换码成功后先预览 RT 与凭据，尚未落库。
  const [previewResult, setPreviewResult] = useState<OAuthPreviewResult | null>(null)
  const [commitAccountId, setCommitAccountId] = useState('')
  const [commitConcurrency, setCommitConcurrency] = useState('1')
  const [rtCopied, setRtCopied] = useState(false)
  const [jsonCopied, setJsonCopied] = useState(false)
  const [jsonExpanded, setJsonExpanded] = useState(false)

  const [error, setError] = useState<string | null>(null)
  const [allowDirectConfirmed, setAllowDirectConfirmed] = useState(false)
  // 旁路:手里已有 .credentials.json 时直接建号,不走授权。
  const [pasteOpen, setPasteOpen] = useState(false)
  const [credentialsJson, setCredentialsJson] = useState('')

  const isReauth = reauthRow !== null
  const isAgy3pFlow = isReauth && reauthProvider === 'google-plan' && reauthRow.provider === 'agy'
  const isAgy3pBind = isAgy3pFlow && !reauthRow.google_plan_bound
  const isGooglePlanReauth =
    isReauth && (reauthProvider === 'google-plan' || reauthRow.provider === 'google-plan')
  const isCodexReauth =
    isReauth && (reauthProvider === 'codex' || reauthRow.provider === 'codex')
  const resolvedReauthEgress = reauthRow ? resolveReauthEgress(reauthRow, reauthProvider) : null
  const reauthMissingProxy = isGooglePlanReauth && resolvedReauthEgress?.kind === 'direct'
  const codexReauthMissingProxy = isCodexReauth && resolvedReauthEgress?.kind === 'direct'

  const isNonDarioGroup = isNonDarioOAuthGroup(
    group,
    accountsQuery.data ?? [],
    groupsQuery.data ?? [],
  )
  const allowPasteBypass = !isNonDarioGroup
  const isGpGroupSelected = isGooglePlanOAuthGroup(
    group,
    accountsQuery.data ?? [],
    groupsQuery.data ?? [],
  )
  const isCodexGroupSelected = isCodexOAuthGroup(
    group,
    accountsQuery.data ?? [],
    groupsQuery.data ?? [],
  )
  const hasManualProxy = node === '' && manualProxy.trim() !== ''
  const newFlowNeedsDirectConfirm =
    !isReauth &&
    node === '' &&
    !hasManualProxy &&
    egress === 'direct' &&
    (isNonDarioGroup || isCodexGroupSelected)

  const startReauth = (
    targetAccountId: string,
    targetProvider: OAuthProvider | undefined = reauthProvider,
    allowDirect = false,
  ) => {
    const reqId = ++reqIdRef.current
    setAuthorizeUrl('')
    setState('')
    setResolvedServerProxy(null)
    setStartDirectMintOnly(false)
    setPreviewResult(null)
    setCode('')
    setCopied(false)
    setError(null)
    startMutation.mutate(
      {
        account_id: targetAccountId,
        reauth: true,
        ...(targetProvider ? { provider: targetProvider } : {}),
        ...(allowDirect ? { allow_direct: true } : {}),
      },
      {
        onSuccess: (res) => {
          if (reqId !== reqIdRef.current) {
            if (res.state) {
              discardMutation.mutate({ state: res.state })
            }
            return
          }
          setAuthorizeUrl(res.authorize_url)
          setState(res.state)
          setStartDirectMintOnly(res.direct_mint_only === true)
          const serverProxy = (res.resolved_proxy ?? res.proxy ?? '').trim()
          setResolvedServerProxy(serverProxy !== '' ? serverProxy : null)
        },
        onError: (err) => {
          if (reqId !== reqIdRef.current) return
          setError(extractErrorMessage(err))
        },
      },
    )
  }

  const clearSensitiveState = () => {
    setAuthorizeUrl('')
    setState('')
    setResolvedServerProxy(null)
    setStartDirectMintOnly(false)
    setCode('')
    setCopied(false)
    setPreviewResult(null)
    setCommitAccountId('')
    setCommitConcurrency('1')
    setRtCopied(false)
    setJsonCopied(false)
    setJsonExpanded(false)
    setCredentialsJson('')
    setManualProxy('')
    setError(null)
    startMutation.reset?.()
    completeMutation.reset?.()
    completePreviewMutation.reset?.()
    commitMutation.reset?.()
  }

  useEffect(() => {
    reqIdRef.current += 1
    if (!open) {
      clearSensitiveState()
      return
    }
    setAccountId(reauthRow?.account_id ?? '')
    setGroup(reauthRow?.group_name ?? '')
    setConcurrency(String(reauthRow?.max_concurrency ?? 2))
    setConcurrencyEdited(false)
    setEgress(egressPoolMode === 'unconfigured' ? 'direct' : '')
    setEgressTouched(false)
    setPoolPanelOpen(false)
    setNode('')
    setAllowDirectConfirmed(false)
    setPasteOpen(false)
    clearSensitiveState()

    if (reauthRow !== null) {
      const egressInfo = resolveReauthEgress(reauthRow, reauthProvider)
      const isGpReauth = reauthProvider === 'google-plan' || reauthRow.provider === 'google-plan'
      const isCdxReauth = reauthProvider === 'codex' || reauthRow.provider === 'codex'
      // 3P 或 Codex 续签若账号未绑定专属出口代理，绝不静默自动发起 oauth_start。
      if (!((isGpReauth || isCdxReauth) && egressInfo.kind === 'direct')) {
        startReauth(reauthRow.account_id, reauthProvider)
      }
    }
    return () => {
      reqIdRef.current += 1
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, reauthRow?.account_id, reauthProvider])

  // 外部代理池(gw-egress)状态变化时校正出口选择。
  useEffect(() => {
    if (!open || isReauth) return
    if (egressPoolMode === 'unconfigured') {
      if (egress === '') setEgress(isGpGroupSelected || isCodexGroupSelected ? 'auto' : 'direct')
    } else if (egressPoolMode === 'online') {
      if (egress !== '' && egress !== 'direct' && !egress.startsWith('pool:')) {
        setEgress('')
      }
    } else if (egressPoolMode === 'loading') {
      if (egress !== '') setEgress('')
    } else if (egress !== '' && egress !== 'direct') {
      setEgress('')
    }
  }, [open, isReauth, egressPoolMode, egress, isGpGroupSelected, isCodexGroupSelected])

  /** 新建流程:代理池在线/离线/加载中时的出口选择前置校验;返回 false = 已置错误或需等待。 */
  const checkPoolEgressSelection = (): boolean => {
    if (node !== '' || hasManualProxy) return true
    if (egressPoolMode === 'loading') return false
    if (egressPoolMode === 'online' && egress !== 'direct' && !egress.startsWith('pool:')) {
      setError(t('egressPool.pickRequired'))
      return false
    }
    if ((egressPoolMode === 'offline' || egressPoolMode === 'error') && egress !== 'direct') {
      setError(t('egressPool.offlinePickRequired'))
      return false
    }
    return true
  }

  /** 表单头部三项(账号 ID / 并发)的公共校验;allowEmptyId=true 用于 OAuth 新建（刷出后可改名上号）。 */
  const validateForm = (allowEmptyId: boolean): { concurrency: number } | null => {
    const trimmedId = accountId.trim()
    if ((!allowEmptyId || trimmedId !== '') && !ACCOUNT_ID_PATTERN.test(trimmedId)) {
      setError(t('accounts.error.invalidId'))
      return null
    }
    const parsedConcurrency = parseConcurrency(concurrency)
    if (parsedConcurrency === null) {
      setError(t('accounts.error.invalidConcurrency'))
      return null
    }
    return { concurrency: parsedConcurrency }
  }

  const discardActiveSessionIfAny = () => {
    if (previewResult !== null) {
      discardMutation.mutate({ commit_token: previewResult.commit_token })
      return
    }
    if (!isReauth && state !== '') {
      discardMutation.mutate({ state })
    }
  }

  const handleClose = () => {
    discardActiveSessionIfAny()
    reqIdRef.current += 1
    clearSensitiveState()
    onClose()
  }

  const handlePasteCreate = () => {
    if (createMutation.isPending || !allowPasteBypass) return
    if (node === '' && !hasManualProxy && egressPoolMode === 'loading') return
    const validated = validateForm(false)
    if (validated === null) return
    if (!checkPoolEgressSelection()) return
    if (credentialsJson.trim() === '') {
      setError(t('accounts.error.credentialsJsonRequired'))
      return
    }
    const reqId = ++reqIdRef.current
    setError(null)
    createMutation.mutate(
      {
        account_id: accountId.trim(),
        provider: 'claude-dario',
        group: group !== '' ? group : undefined,
        max_concurrency: validated.concurrency,
        egress: node !== '' || hasManualProxy ? undefined : egress,
        node: node !== '' ? node : undefined,
        credentials_json: credentialsJson.trim(),
        ...(hasManualProxy ? { extra: { proxy: manualProxy.trim() } } : {}),
      },
      {
        onSuccess: () => {
          if (reqId !== reqIdRef.current) return
          onClose()
        },
        onError: (err) => {
          if (reqId !== reqIdRef.current) return
          const status = getErrorStatus(err)
          if (status === 409) setError(t('accounts.error.duplicate'))
          else setError(extractErrorMessage(err))
        },
      },
    )
  }

  const step = previewResult !== null ? 'preview' : authorizeUrl === '' ? 'form' : 'authorize'

  const handleGenerate = () => {
    if (startMutation.isPending) return
    if (node === '' && !hasManualProxy && egressPoolMode === 'loading') return
    if (!checkPoolEgressSelection()) return
    if (newFlowNeedsDirectConfirm && !allowDirectConfirmed) return
    const validated = validateForm(true)
    if (validated === null) return
    const reqId = ++reqIdRef.current
    setError(null)
    setResolvedServerProxy(null)
    setStartDirectMintOnly(false)
    const trimmedId = accountId.trim()
    startMutation.mutate(
      {
        account_id: trimmedId,
        group: group !== '' ? group : undefined,
        ...(node !== ''
          ? { node }
          : hasManualProxy
            ? { proxy: manualProxy.trim() }
            : { egress }),
        ...(concurrencyEdited ? { max_concurrency: validated.concurrency } : {}),
        ...(newFlowNeedsDirectConfirm && allowDirectConfirmed ? { allow_direct: true } : {}),
      },
      {
        onSuccess: (res) => {
          if (reqId !== reqIdRef.current) {
            if (res.state) {
              discardMutation.mutate({ state: res.state })
            }
            return
          }
          setAuthorizeUrl(res.authorize_url)
          setState(res.state)
          setStartDirectMintOnly(res.direct_mint_only === true)
          const serverProxy = (res.resolved_proxy ?? res.proxy ?? '').trim()
          setResolvedServerProxy(serverProxy !== '' ? serverProxy : null)
        },
        onError: (err) => {
          if (reqId !== reqIdRef.current) return
          const status = getErrorStatus(err)
          if (status === 409) setError(t('accounts.error.duplicate'))
          else setError(extractErrorMessage(err))
        },
      },
    )
  }

  const handleCopy = () => {
    void copyText(authorizeUrl).then((ok) => {
      if (!ok) return
      setCopied(true)
      window.setTimeout(() => setCopied(false), 1500)
    })
  }

  const handleComplete = () => {
    const busy = isReauth ? completeMutation.isPending : completePreviewMutation.isPending
    if (busy) return
    if (code.trim() === '') {
      setError(t('accounts.oauth.error.codeRequired'))
      return
    }
    const reqId = ++reqIdRef.current
    setError(null)
    if (isReauth) {
      completeMutation.mutate(
        { state, code: code.trim() },
        {
          onSuccess: () => {
            if (reqId !== reqIdRef.current) return
            onClose()
          },
          onError: (err) => {
            if (reqId !== reqIdRef.current) return
            setError(extractErrorMessage(err))
          },
        },
      )
      return
    }
    completePreviewMutation.mutate(
      { state, code: code.trim() },
      {
        onSuccess: (res) => {
          if (reqId !== reqIdRef.current) {
            if (res.commit_token) {
              discardMutation.mutate({ commit_token: res.commit_token })
            }
            return
          }
          setPreviewResult(res)
          setCommitAccountId(res.suggested_account_id ?? res.account_id ?? '')
          setCommitConcurrency(String(res.max_concurrency ?? 1))
          setState('')
          setAuthorizeUrl('')
          setRtCopied(false)
          setJsonCopied(false)
          setJsonExpanded(false)
          setError(null)
        },
        onError: (err) => {
          if (reqId !== reqIdRef.current) return
          setError(extractErrorMessage(err))
        },
      },
    )
  }

  const handleCopyRt = () => {
    if (!previewResult) return
    void copyText(previewResult.credentials.refresh_token).then((ok) => {
      if (!ok) return
      setRtCopied(true)
      window.setTimeout(() => setRtCopied(false), 1500)
    })
  }

  const previewJsonText = previewResult
    ? JSON.stringify(
        previewResult.credentials.auth_json ?? previewResult.credentials,
        null,
        2,
      )
    : ''

  const handleCopyJson = () => {
    if (!previewJsonText) return
    void copyText(previewJsonText).then((ok) => {
      if (!ok) return
      setJsonCopied(true)
      window.setTimeout(() => setJsonCopied(false), 1500)
    })
  }

  const handleCommit = () => {
    if (!previewResult || !previewResult.can_commit || commitMutation.isPending) return
    const trimmedId = commitAccountId.trim()
    if (!ACCOUNT_ID_PATTERN.test(trimmedId)) {
      setError(t('accounts.error.invalidId'))
      return
    }
    const parsedConc = parseConcurrency(commitConcurrency)
    if (parsedConc === null) {
      setError(t('accounts.error.invalidConcurrency'))
      return
    }
    const reqId = ++reqIdRef.current
    setError(null)
    commitMutation.mutate(
      {
        commit_token: previewResult.commit_token,
        account_id: trimmedId,
        max_concurrency: parsedConc,
      },
      {
        onSuccess: () => {
          if (reqId !== reqIdRef.current) return
          clearSensitiveState()
          onClose()
        },
        onError: (err) => {
          if (reqId !== reqIdRef.current) return
          const status = getErrorStatus(err)
          if (status === 409) setError(t('accounts.error.duplicate'))
          else setError(extractErrorMessage(err))
        },
      },
    )
  }

  const modalTitle = isReauth
    ? `${t(
        isAgy3pBind
          ? 'accounts.oauth.bind3pTitle'
          : isAgy3pFlow
            ? 'accounts.oauth.reauth3pTitle'
            : 'accounts.oauth.reauthTitle',
      )} · ${reauthRow?.account_id}`
    : t('accounts.oauth.title')

  const reauthIntroKey = isAgy3pBind
    ? step === 'authorize'
      ? 'accounts.oauth.bind3pReadyHint'
      : 'accounts.oauth.bind3pHint'
    : isAgy3pFlow
      ? step === 'authorize'
        ? 'accounts.oauth.reauth3pReadyHint'
        : 'accounts.oauth.reauth3pHint'
      : step === 'authorize'
        ? 'accounts.oauth.reauthReadyHint'
        : 'accounts.oauth.reauthHint'

  const reauthCompleteKey = isAgy3pBind
    ? 'accounts.oauth.bind3pComplete'
    : isAgy3pFlow
      ? 'accounts.oauth.reauth3pComplete'
      : 'accounts.oauth.reauthComplete'

  const effectiveReauthProxy =
    resolvedServerProxy ??
    (resolvedReauthEgress?.kind === 'proxy' ? resolvedReauthEgress.url : null)

  const reauthEgressSourceLabel = (() => {
    if (!resolvedReauthEgress) return null
    if (resolvedReauthEgress.kind === 'node') return t('accounts.oauth.egressSourceNode')
    if (resolvedReauthEgress.kind === 'proxy') {
      if (resolvedReauthEgress.source === 'google_plan_proxy') {
        return t('accounts.oauth.egressSourceGpProxy')
      }
      return isAgy3pFlow
        ? t('accounts.oauth.egressSourceHostProxy')
        : t('accounts.oauth.egressSourceAccountProxy')
    }
    return null
  })()

  const renderReauthEgressInfo = () => {
    if (!isReauth || !resolvedReauthEgress) return null
    if (effectiveReauthProxy !== null) {
      return (
        <div
          data-oauth-reauth-egress="proxy"
          className="flex flex-wrap items-center gap-x-2 gap-y-1 rounded-2xl border border-border bg-muted/40 px-3 py-2 text-xs"
        >
          <span className="font-medium text-muted-foreground">
            {t('accounts.oauth.egressBoundLabel')}:
          </span>
          {reauthEgressSourceLabel && (
            <span className="rounded-full bg-primary/10 px-2 py-0.5 text-[11px] font-medium text-primary">
              {reauthEgressSourceLabel}
            </span>
          )}
          <code className="break-all font-mono text-foreground">{effectiveReauthProxy}</code>
        </div>
      )
    }
    if (resolvedReauthEgress.kind === 'node') {
      return (
        <div
          data-oauth-reauth-egress="node"
          className="flex flex-wrap items-center gap-x-2 gap-y-1 rounded-2xl border border-border bg-muted/40 px-3 py-2 text-xs"
        >
          <span className="font-medium text-muted-foreground">
            {t('accounts.oauth.egressBoundLabel')}:
          </span>
          <span className="rounded-full bg-primary/10 px-2 py-0.5 text-[11px] font-medium text-primary">
            {t('accounts.oauth.egressSourceNode')}
          </span>
          <code className="break-all font-mono text-foreground">{resolvedReauthEgress.node}</code>
        </div>
      )
    }
    if (codexReauthMissingProxy) {
      return (
        <div
          role="alert"
          data-oauth-reauth-egress="direct"
          data-oauth-codex-no-proxy-error
          className="space-y-1.5 rounded-2xl border border-rose-300 bg-rose-50 p-3 text-xs text-rose-900 dark:border-rose-500/40 dark:bg-rose-950/50 dark:text-rose-100"
        >
          <p className="flex items-center gap-1.5 font-semibold">
            <AlertTriangle className="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
            {t('accounts.oauth.noProxyWarningTitle')}
          </p>
          <p className="leading-5">{t('accounts.oauth.codexNoProxyReauthBody')}</p>
        </div>
      )
    }
    if (isGooglePlanReauth) {
      return (
        <div
          role="alert"
          data-oauth-reauth-egress="direct"
          data-oauth-no-proxy-warning
          className="space-y-1.5 rounded-2xl border border-rose-300 bg-rose-50 p-3 text-xs text-rose-900 dark:border-rose-500/40 dark:bg-rose-950/50 dark:text-rose-100"
        >
          <p className="flex items-center gap-1.5 font-semibold">
            <AlertTriangle className="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
            {t('accounts.oauth.noProxyWarningTitle')}
          </p>
          <p className="leading-5">{t('accounts.oauth.noProxyWarningBody')}</p>
        </div>
      )
    }
    return (
      <div
        data-oauth-reauth-egress="direct"
        className="flex flex-wrap items-center gap-x-2 gap-y-1 rounded-2xl border border-border bg-muted/40 px-3 py-2 text-xs text-muted-foreground"
      >
        <span className="font-medium">{t('accounts.oauth.egressBoundLabel')}:</span>
        <span>{t('accounts.oauth.egressDirectUnbound')}</span>
      </div>
    )
  }

  const sidePanel =
    step === 'form' &&
    !isReauth &&
    node === '' &&
    !hasManualProxy &&
    egressPoolMode === 'online' &&
    poolPanelOpen ? (
      <EgressPoolSidePanel
        title={t('egressPool.panelTitle')}
        selectedProxyId={egress.startsWith('pool:') ? egress.slice(5) : null}
        directSelected={egress === 'direct'}
        requiredProtocol={!isNonDarioGroup || isCodexGroupSelected ? 'http' : undefined}
        testIdPrefix="oauth-egress"
        onClose={() => setPoolPanelOpen(false)}
        onSelectProxy={(proxyId) => {
          setEgress(`pool:${proxyId}`)
          setAllowDirectConfirmed(false)
        }}
        onSelectDirect={() => {
          setEgress('direct')
          setAllowDirectConfirmed(false)
        }}
      />
    ) : null

  const newFlowEgressSummary = (() => {
    if (isReauth) return null
    if (resolvedServerProxy !== null) return resolvedServerProxy
    if (startDirectMintOnly) return t('accounts.oauth.selectedEgressDirect')
    if (node !== '') return `${t('accounts.oauth.egressSourceNode')}: ${node}`
    if (hasManualProxy) return manualProxy.trim()
    if (egress === 'auto') return t('accounts.oauth.selectedEgressAuto')
    if (egress === 'direct') return t('accounts.oauth.selectedEgressDirect')
    if (egress.startsWith('pool:')) return egress.slice(5)
    const idx = Number(egress)
    if (Number.isInteger(idx) && idx >= 0 && idx < gateways.length) {
      return gatewayLabel(gateways[idx], idx)
    }
    return egress
  })()

  const exchangePending = isReauth ? completeMutation.isPending : completePreviewMutation.isPending

  return (
    <Modal
      open={open}
      onClose={handleClose}
      title={modalTitle}
      sidePanel={sidePanel}
      onCloseSidePanel={() => setPoolPanelOpen(false)}
    >
      <div className="mt-4 space-y-4">
        {step !== 'preview' && (
          <p className="flex items-start gap-1.5 rounded-2xl border border-dashed border-primary/30 bg-primary/5 p-3 text-xs text-muted-foreground">
            <Info className="mt-0.5 h-3.5 w-3.5 shrink-0 text-primary" />
            {isReauth
              ? t(reauthIntroKey, { id: reauthRow?.account_id ?? '' })
              : t('accounts.oauth.intro')}
          </p>
        )}

        {renderReauthEgressInfo()}

        {step === 'form' && isReauth && (
          <div className="space-y-3">
            {reauthMissingProxy && !startMutation.isPending && (
              <label className="flex cursor-pointer items-start gap-2 rounded-xl border border-rose-200/80 bg-rose-50/50 px-3 py-2 text-xs text-rose-900 dark:border-rose-500/30 dark:bg-rose-950/30 dark:text-rose-100">
                <input
                  type="checkbox"
                  data-oauth-allow-direct-confirm
                  checked={allowDirectConfirmed}
                  onChange={(event) => setAllowDirectConfirmed(event.target.checked)}
                  className="mt-0.5 h-3.5 w-3.5 shrink-0 accent-rose-600"
                />
                <span>{t('accounts.oauth.noProxyConfirmCheckbox')}</span>
              </label>
            )}
            {startMutation.isPending && (
              <div className="flex items-center gap-2 text-sm text-muted-foreground">
                <Loader2 className="h-4 w-4 animate-spin" />
                {t('accounts.oauth.generating')}
              </div>
            )}
            {error !== null && (
              <p
                role="alert"
                data-oauth-error
                className="rounded-xl border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive"
              >
                {error}
              </p>
            )}
            <div className="flex justify-end gap-2 pt-1">
              <Button variant="ghost" onClick={handleClose}>{t('common.cancel')}</Button>
              {!startMutation.isPending && !codexReauthMissingProxy && (
                <Button
                  data-oauth-confirm-no-proxy={reauthMissingProxy ? '' : undefined}
                  disabled={reauthMissingProxy && !allowDirectConfirmed}
                  onClick={() => {
                    if (!reauthRow) return
                    startReauth(reauthRow.account_id, reauthProvider, reauthMissingProxy)
                  }}
                >
                  {reauthMissingProxy
                    ? t('accounts.oauth.noProxyContinue')
                    : t('accounts.oauth.restart')}
                </Button>
              )}
            </div>
          </div>
        )}

        {step === 'form' && !isReauth && (
          <>
            <div className="space-y-1.5">
              <label htmlFor="oauth-account-id" className="text-xs font-medium text-muted-foreground">
                {t('accounts.field.id')}
              </label>
              <input
                id="oauth-account-id"
                value={accountId}
                onChange={(event) => setAccountId(event.target.value)}
                placeholder={t('accounts.field.idPlaceholder')}
                spellCheck={false}
                autoComplete="off"
                autoFocus
                className={`${inputClass} font-mono`}
              />
              <p className="text-xs text-muted-foreground">{t('accounts.oauth.idOptionalHint')}</p>
            </div>

            <div className="space-y-1.5">
              <label htmlFor="oauth-group" className="text-xs font-medium text-muted-foreground">
                {t('accounts.field.group')}
              </label>
              <Select
                id="oauth-group"
                value={group}
                onChange={(event) => {
                  const nextGroup = event.target.value
                  const accounts = accountsQuery.data ?? []
                  const groups = groupsQuery.data ?? []
                  setGroup(nextGroup)
                  setAllowDirectConfirmed(false)
                  if (isNonDarioOAuthGroup(nextGroup, accounts, groups)) {
                    setPasteOpen(false)
                  }
                  const isGpGroup = isGooglePlanOAuthGroup(nextGroup, accounts, groups)
                  const isCdxGroup = isCodexOAuthGroup(nextGroup, accounts, groups)
                  if (egressPoolMode === 'unconfigured') {
                    if ((isGpGroup || isCdxGroup) && egress === 'direct') {
                      setEgress('auto')
                    } else if (!isGpGroup && !isCdxGroup && !egressTouched && egress === 'auto') {
                      setEgress('direct')
                    }
                  }
                  if (!concurrencyEdited) {
                    setConcurrency(isCdxGroup ? '1' : '2')
                  }
                }}
                className="w-full"
              >
                <option value="">{t('groups.ungrouped')}</option>
                {(groupsQuery.data ?? []).map((g) => (
                  <option key={g.name} value={g.name}>
                    {g.name}
                  </option>
                ))}
              </Select>
            </div>

            <div className="space-y-1.5">
              <label htmlFor="oauth-concurrency" className="text-xs font-medium text-muted-foreground">
                {t('accounts.field.concurrency')}
              </label>
              <input
                id="oauth-concurrency"
                type="number"
                min={1}
                step={1}
                value={concurrency}
                onChange={(event) => {
                  setConcurrency(event.target.value)
                  setConcurrencyEdited(true)
                }}
                className={inputClass}
              />
            </div>

            {nodes.length > 0 && (
              <div className="space-y-1.5">
                <label htmlFor="oauth-node" className="text-xs font-medium text-muted-foreground">
                  {t('accounts.field.node')}
                </label>
                <Select
                  id="oauth-node"
                  value={node}
                  onChange={(event) => {
                    const next = event.target.value
                    setNode(next)
                    if (next !== '') {
                      setPoolPanelOpen(false)
                      setManualProxy('')
                    }
                  }}
                  className="w-full"
                >
                  <option value="">{t('accounts.field.nodeLocal')}</option>
                  {nodes.map((n) => (
                    <option key={n.id} value={n.id}>
                      {n.name !== '' ? n.name : n.id}
                      {n.online ? '' : ` ${t('accounts.field.nodeOffline')}`}
                    </option>
                  ))}
                </Select>
                <p className="text-xs text-muted-foreground">{t('accounts.field.nodeHint')}</p>
              </div>
            )}

            <div className="space-y-1.5">
              <label htmlFor="oauth-egress" className="text-xs font-medium text-muted-foreground">
                {egressPoolMode !== 'unconfigured' ? t('egressPool.title') : t('accounts.field.egress')}
              </label>
              {egressPoolMode === 'online' ? (
                <EgressPoolTriggerCard
                  selectedProxyId={
                    node === '' && !hasManualProxy && egress.startsWith('pool:')
                      ? egress.slice(5)
                      : null
                  }
                  directSelected={node !== '' || (!hasManualProxy && egress === 'direct')}
                  panelOpen={node === '' && !hasManualProxy && poolPanelOpen}
                  disabled={node !== '' || hasManualProxy}
                  testIdPrefix="oauth-egress"
                  onTogglePanel={() => setPoolPanelOpen((prev) => !prev)}
                  onSelectDirect={() => {
                    setEgress('direct')
                    setAllowDirectConfirmed(false)
                  }}
                />
              ) : egressPoolMode === 'loading' && node === '' && !hasManualProxy ? (
                <div
                  data-testid="oauth-egress-loading"
                  className="flex items-center gap-2 rounded-2xl border p-3 text-xs text-muted-foreground"
                >
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  {t('egressPool.statusLoading')}
                </div>
              ) : (egressPoolMode === 'offline' || egressPoolMode === 'error') && node === '' && !hasManualProxy ? (
                <div
                  data-testid="oauth-egress-offline"
                  className="space-y-2 rounded-2xl border border-amber-300/80 bg-amber-50/70 p-3 text-xs text-amber-900 dark:border-amber-500/35 dark:bg-amber-950/40 dark:text-amber-100"
                >
                  <p>{t('egressPool.offlineManualHint')}</p>
                  <button
                    type="button"
                    data-testid="oauth-egress-direct"
                    aria-pressed={egress === 'direct'}
                    onClick={() => {
                      setEgress('direct')
                      setAllowDirectConfirmed(false)
                    }}
                    className={cn(
                      'flex w-full items-center justify-between rounded-xl border px-3 py-2 text-left text-xs font-medium transition-colors',
                      egress === 'direct'
                        ? 'border-primary bg-primary/10 text-foreground ring-1 ring-primary/40'
                        : 'border-border bg-background/70 text-foreground hover:bg-muted/70',
                    )}
                  >
                    <span>{t('egressPool.directOption')}</span>
                    {egress === 'direct' && <CheckCircle2 className="h-3.5 w-3.5 text-primary" />}
                  </button>
                </div>
              ) : (
                <Select
                  id="oauth-egress"
                  value={node !== '' || hasManualProxy ? 'direct' : egress}
                  disabled={node !== '' || hasManualProxy}
                  onChange={(event) => {
                    setEgress(event.target.value)
                    setEgressTouched(true)
                    setAllowDirectConfirmed(false)
                  }}
                  className="w-full"
                >
                  <option value="auto">{t('accounts.egress.auto')}</option>
                  <option value="direct">{t('accounts.egress.direct')}</option>
                  {gateways.map((url, i) => (
                    <option key={i} value={String(i)}>
                      {gatewayLabel(url, i)}
                    </option>
                  ))}
                </Select>
              )}

              {node === '' && (
                <div className="space-y-1 pt-1">
                  <label htmlFor="oauth-manual-proxy" className="text-xs font-medium text-muted-foreground">
                    {t('accounts.oauth.manualProxyLabel')}
                  </label>
                  <input
                    id="oauth-manual-proxy"
                    data-oauth-manual-proxy
                    value={manualProxy}
                    onChange={(event) => {
                      const next = event.target.value
                      setManualProxy(next)
                      if (next.trim() !== '') {
                        setPoolPanelOpen(false)
                        setAllowDirectConfirmed(false)
                      }
                    }}
                    placeholder={t('accounts.oauth.manualProxyPlaceholder')}
                    spellCheck={false}
                    autoComplete="off"
                    className={`${inputClass} font-mono text-xs`}
                  />
                </div>
              )}

              <p className="text-xs text-muted-foreground">
                {node !== '' ? t('accounts.field.nodeHint') : t('accounts.oauth.egressHint')}
              </p>
              {node === '' &&
                !hasManualProxy &&
                egressPoolMode === 'unconfigured' &&
                egress === 'auto' &&
                gateways.length === 0 && (
                  <p
                    data-oauth-empty-pool-hint
                    className="rounded-xl border border-amber-300/80 bg-amber-50 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/35 dark:bg-amber-950/40 dark:text-amber-100"
                  >
                    {t('accounts.oauth.autoEmptyPoolHint')}
                  </p>
                )}
              {newFlowNeedsDirectConfirm && (
                <div
                  role="alert"
                  data-oauth-direct-warning
                  className="space-y-2 rounded-xl border border-rose-300 bg-rose-50 p-3 text-xs text-rose-900 dark:border-rose-500/40 dark:bg-rose-950/50 dark:text-rose-100"
                >
                  <p className="flex items-start gap-1.5 font-medium">
                    <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-rose-600 dark:text-rose-400" />
                    <span>
                      {isCodexGroupSelected
                        ? t('accounts.oauth.codexDirectWarning')
                        : t('accounts.oauth.directNewWarning')}
                    </span>
                  </p>
                  <label className="flex cursor-pointer items-start gap-2">
                    <input
                      type="checkbox"
                      data-oauth-allow-direct-confirm
                      checked={allowDirectConfirmed}
                      onChange={(event) => setAllowDirectConfirmed(event.target.checked)}
                      className="mt-0.5 h-3.5 w-3.5 shrink-0 accent-rose-600"
                    />
                    <span>
                      {isCodexGroupSelected
                        ? t('accounts.oauth.codexDirectConfirmCheckbox')
                        : t('accounts.oauth.noProxyConfirmCheckbox')}
                    </span>
                  </label>
                </div>
              )}
            </div>

            {allowPasteBypass && (
              <div className="space-y-1.5">
                <button
                  type="button"
                  onClick={() => setPasteOpen((prev) => !prev)}
                  className="inline-flex items-center gap-1 rounded text-xs font-medium text-muted-foreground transition-colors hover:text-foreground focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                >
                  <ChevronRight
                    className={cn('h-3.5 w-3.5 transition-transform', pasteOpen && 'rotate-90')}
                  />
                  {t('accounts.oauth.pasteToggle')}
                </button>
                {pasteOpen && (
                  <div className="space-y-1.5 rounded-2xl border border-dashed border-primary/30 bg-primary/5 p-3">
                    <label
                      htmlFor="oauth-cred-json"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.field.credentialsJson')}
                    </label>
                    <textarea
                      id="oauth-cred-json"
                      value={credentialsJson}
                      onChange={(event) => setCredentialsJson(event.target.value)}
                      placeholder={t('accounts.field.credentialsJsonPlaceholder')}
                      rows={4}
                      spellCheck={false}
                      autoComplete="off"
                      className={`${inputClass} resize-none font-mono text-xs leading-5`}
                    />
                    <p className="text-xs text-muted-foreground">
                      {t('accounts.field.credentialsJsonHint')}
                    </p>
                    <div className="flex justify-end pt-0.5">
                      <Button
                        variant="outline"
                        onClick={handlePasteCreate}
                        disabled={
                          createMutation.isPending ||
                          (node === '' && !hasManualProxy && egressPoolMode === 'loading')
                        }
                      >
                        {createMutation.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
                        {createMutation.isPending
                          ? t('accounts.oauth.pasteCreating')
                          : t('accounts.oauth.pasteSubmit')}
                      </Button>
                    </div>
                  </div>
                )}
              </div>
            )}

            {error !== null && (
              <p
                role="alert"
                data-oauth-error
                className="rounded-xl border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive"
              >
                {error}
              </p>
            )}

            <div className="flex justify-end gap-2 pt-1">
              <Button variant="ghost" onClick={handleClose}>
                {t('common.cancel')}
              </Button>
              <Button
                onClick={handleGenerate}
                disabled={
                  startMutation.isPending ||
                  (node === '' && !hasManualProxy && egressPoolMode === 'loading') ||
                  (newFlowNeedsDirectConfirm && !allowDirectConfirmed)
                }
              >
                {startMutation.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
                {startMutation.isPending
                  ? t('accounts.oauth.generating')
                  : t('accounts.oauth.generate')}
              </Button>
            </div>
          </>
        )}

        {step === 'authorize' && (
          <>
            {!isReauth && newFlowEgressSummary && (
              <div
                data-oauth-egress-summary
                className="flex flex-wrap items-center gap-x-2 gap-y-1 rounded-2xl border border-border bg-muted/40 px-3 py-2 text-xs"
              >
                <span className="font-medium text-muted-foreground">
                  {t('accounts.oauth.egressBoundLabel')}:
                </span>
                <code className="break-all font-mono text-foreground">{newFlowEgressSummary}</code>
              </div>
            )}
            <p className="text-xs text-muted-foreground">{t('accounts.oauth.authorizeHint')}</p>

            <div className="flex gap-2">
              <a
                href={authorizeUrl}
                target="_blank"
                rel="noreferrer"
                className="inline-flex flex-1 items-center justify-center gap-1.5 rounded-2xl bg-primary px-4 py-2.5 text-sm font-medium text-primary-foreground transition-colors hover:opacity-90"
              >
                <ExternalLink className="h-4 w-4" />
                {t('accounts.oauth.openAuthorize')}
              </a>
              <Button variant="outline" onClick={handleCopy}>
                {copied ? <CheckCircle2 className="h-4 w-4 text-success" /> : <Copy className="h-4 w-4" />}
                {copied ? t('accounts.oauth.copied') : t('accounts.oauth.copyLink')}
              </Button>
            </div>

            <div className="space-y-1.5">
              <label htmlFor="oauth-code" className="text-xs font-medium text-muted-foreground">
                {t('accounts.oauth.codeLabel')}
              </label>
              <textarea
                id="oauth-code"
                value={code}
                onChange={(event) => setCode(event.target.value)}
                placeholder={t('accounts.oauth.codePlaceholder')}
                rows={2}
                spellCheck={false}
                autoComplete="off"
                className={`${inputClass} resize-none font-mono text-xs leading-5`}
              />
            </div>

            {error !== null && (
              <p
                role="alert"
                data-oauth-error
                className="rounded-xl border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive"
              >
                {error}
              </p>
            )}

            <div className="flex justify-between gap-2 pt-1">
              <Button
                variant="ghost"
                disabled={exchangePending || startMutation.isPending}
                onClick={() => {
                  if (isReauth && reauthRow) {
                    startReauth(
                      reauthRow.account_id,
                      reauthProvider,
                      reauthMissingProxy && allowDirectConfirmed,
                    )
                    return
                  }
                  if (state !== '') {
                    discardMutation.mutate({ state })
                  }
                  reqIdRef.current += 1
                  setAuthorizeUrl('')
                  setState('')
                  setResolvedServerProxy(null)
                  setStartDirectMintOnly(false)
                  setCode('')
                  setError(null)
                }}
              >
                {t('accounts.oauth.restart')}
              </Button>
              <Button onClick={handleComplete} disabled={exchangePending}>
                {exchangePending && <Loader2 className="h-4 w-4 animate-spin" />}
                {exchangePending
                  ? t('accounts.oauth.completing')
                  : isReauth
                    ? t(reauthCompleteKey)
                    : t('accounts.oauth.exchangePreview')}
              </Button>
            </div>
          </>
        )}

        {step === 'preview' && previewResult !== null && (
          <div className="space-y-4" data-oauth-preview>
            <div className="rounded-2xl border border-emerald-300/70 bg-emerald-50/70 p-3 text-xs text-emerald-950 dark:border-emerald-500/40 dark:bg-emerald-950/40 dark:text-emerald-100">
              <p className="flex items-center gap-1.5 font-semibold">
                <CheckCircle2 className="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
                {t('accounts.oauth.previewTitle')}
              </p>
              <p className="mt-1 leading-5 opacity-90">{t('accounts.oauth.previewSubtitle')}</p>
            </div>

            {/* Refresh Token 醒目展示 + 一键复制 */}
            <div className="space-y-1.5 rounded-2xl border border-border bg-muted/30 p-3">
              <div className="flex items-center justify-between gap-2">
                <span className="text-xs font-semibold text-foreground">
                  {t('accounts.oauth.previewRtLabel')}
                </span>
                <Button size="sm" variant="outline" data-oauth-copy-rt onClick={handleCopyRt}>
                  {rtCopied ? (
                    <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {rtCopied ? t('accounts.oauth.copied') : t('accounts.oauth.copyRt')}
                </Button>
              </div>
              <pre
                data-oauth-preview-rt
                className="max-h-24 overflow-auto whitespace-pre-wrap break-all rounded-xl border bg-background/80 p-2.5 font-mono text-xs select-all text-foreground"
              >
                {previewResult.credentials.refresh_token}
              </pre>
            </div>

            {/* 账号摘要 */}
            <div
              data-oauth-preview-summary
              className="grid grid-cols-1 gap-1.5 rounded-2xl border border-border bg-muted/20 p-3 text-xs sm:grid-cols-2"
            >
              <div>
                <span className="text-muted-foreground">{t('accounts.oauth.summaryProvider')}: </span>
                <span className="font-mono font-medium text-foreground">{previewResult.provider}</span>
              </div>
              {previewResult.credentials.email && (
                <div>
                  <span className="text-muted-foreground">{t('accounts.oauth.summaryEmail')}: </span>
                  <span className="break-all font-mono text-foreground">{previewResult.credentials.email}</span>
                </div>
              )}
              {(previewResult.credentials.subscription_title || previewResult.credentials.plan_type) && (
                <div>
                  <span className="text-muted-foreground">{t('accounts.oauth.summaryPlan')}: </span>
                  <span className="font-medium text-foreground">
                    {previewResult.credentials.subscription_title ?? previewResult.credentials.plan_type}
                  </span>
                </div>
              )}
              {previewResult.credentials.chatgpt_account_id && (
                <div className="sm:col-span-2">
                  <span className="text-muted-foreground">{t('accounts.oauth.summaryWorkspace')}: </span>
                  <span className="break-all font-mono text-foreground">
                    {previewResult.credentials.chatgpt_account_id}
                  </span>
                </div>
              )}
              {previewResult.credentials.expires_at != null && (
                <div className="sm:col-span-2">
                  <span className="text-muted-foreground">{t('accounts.oauth.summaryExpires')}: </span>
                  <span className="font-mono text-foreground">
                    {String(previewResult.credentials.expires_at)}
                  </span>
                </div>
              )}
              {previewResult.proxy && (
                <div className="sm:col-span-2">
                  <span className="text-muted-foreground">{t('accounts.oauth.egressBoundLabel')}: </span>
                  <span className="break-all font-mono text-foreground">{previewResult.proxy}</span>
                </div>
              )}
            </div>

            {/* 完整凭据 JSON 折叠区 + 一键复制 */}
            <div className="space-y-1.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <button
                  type="button"
                  data-oauth-toggle-json
                  onClick={() => setJsonExpanded((prev) => !prev)}
                  className="inline-flex items-center gap-1 rounded text-xs font-medium text-muted-foreground transition-colors hover:text-foreground"
                >
                  <ChevronRight
                    className={cn('h-3.5 w-3.5 transition-transform', jsonExpanded && 'rotate-90')}
                  />
                  {t('accounts.oauth.toggleJson')}
                </button>
                <Button size="sm" variant="ghost" data-oauth-copy-json onClick={handleCopyJson}>
                  {jsonCopied ? (
                    <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {jsonCopied ? t('accounts.oauth.copied') : t('accounts.oauth.copyJson')}
                </Button>
              </div>
              {jsonExpanded && (
                <pre
                  data-oauth-preview-json
                  className="max-h-48 overflow-auto whitespace-pre-wrap break-all rounded-2xl border bg-background/80 p-3 font-mono text-[11px] leading-4 select-all text-foreground"
                >
                  {previewJsonText}
                </pre>
              )}
            </div>

            {/* 可选上号区 / 不可上号提示 */}
            {previewResult.can_commit ? (
              <div className="space-y-3 rounded-2xl border border-dashed border-primary/30 bg-primary/5 p-3">
                <p className="text-xs font-semibold text-foreground">
                  {t('accounts.oauth.commitSectionTitle')}
                </p>
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                  <div className="space-y-1 sm:col-span-2">
                    <label
                      htmlFor="oauth-commit-account-id"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.field.id')}
                    </label>
                    <input
                      id="oauth-commit-account-id"
                      data-oauth-commit-account-id
                      value={commitAccountId}
                      onChange={(event) => setCommitAccountId(event.target.value)}
                      placeholder={t('accounts.field.idPlaceholder')}
                      spellCheck={false}
                      autoComplete="off"
                      className={`${inputClass} font-mono`}
                    />
                  </div>
                  <div className="space-y-1">
                    <label
                      htmlFor="oauth-commit-concurrency"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.field.concurrency')}
                    </label>
                    <input
                      id="oauth-commit-concurrency"
                      type="number"
                      min={1}
                      step={1}
                      value={commitConcurrency}
                      onChange={(event) => setCommitConcurrency(event.target.value)}
                      className={inputClass}
                    />
                  </div>
                </div>
                {previewResult.egress_from_pool && (
                  <p className="text-xs text-muted-foreground">
                    {t('accounts.oauth.discardReleaseHint')}
                  </p>
                )}
              </div>
            ) : (
              <div
                role="alert"
                data-oauth-commit-blocked
                className="flex items-start gap-2 rounded-2xl border border-amber-300/80 bg-amber-50/80 p-3 text-xs text-amber-950 dark:border-amber-500/40 dark:bg-amber-950/40 dark:text-amber-100"
              >
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
                <span>{previewResult.commit_block_reason}</span>
              </div>
            )}

            {error !== null && (
              <p
                role="alert"
                data-oauth-error
                className="rounded-xl border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive"
              >
                {error}
              </p>
            )}

            <div className="flex justify-between gap-2 pt-1">
              <Button
                variant="ghost"
                data-oauth-discard-btn
                disabled={commitMutation.isPending}
                onClick={handleClose}
              >
                {previewResult.can_commit
                  ? t('accounts.oauth.discardClose')
                  : t('accounts.oauth.doneClose')}
              </Button>
              {previewResult.can_commit && (
                <Button
                  data-oauth-commit-btn
                  disabled={commitMutation.isPending}
                  onClick={handleCommit}
                >
                  {commitMutation.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
                  {commitMutation.isPending
                    ? t('accounts.oauth.committing')
                    : t('accounts.oauth.commitSubmit')}
                </Button>
              )}
            </div>
          </div>
        )}
      </div>
    </Modal>
  )
}
