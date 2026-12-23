import { useEffect, useMemo, useRef, useState } from 'react'
import axios from 'axios'
import {
  AlertTriangle,
  CheckCircle2,
  ChevronRight,
  Copy,
  ExternalLink,
  Info,
  Link2,
  Loader2,
  RefreshCw,
} from 'lucide-react'

import { Badge } from '@/components/ui/badge'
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
import { useSettings } from '@/features/settings/hooks'
import { extractErrorMessage, getErrorStatus } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { useI18n } from '@/lib/i18n'
import { cn } from '@/lib/utils'

import type {
  KiloDeviceAuthApprovedResult,
  KiloDeviceAuthPreviewResult,
  KiloDeviceAuthStartResult,
} from '../api'
import {
  useAccounts,
  useCreateAccount,
  useKiloDeviceAuthCommit,
  useKiloDeviceAuthDiscard,
  useKiloDeviceAuthPoll,
  useKiloDeviceAuthStart,
} from '../hooks'
import {
  KILO_GPT_PLAN_OPTIONS,
  readKiloLinkedCodexId,
  readKiloLinkedGptEmail,
  readKiloLinkedGptNote,
  readKiloLinkedGptPlan,
} from '../kilo-link'
import { LOW_PRIORITY as DEFAULT_PRIORITY, parseConcurrency, parsePriority } from '../lib'
import { ACCOUNT_ID_PATTERN, type AccountRow } from '../types'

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

function formatCountdown(secs: number): string {
  const s = Math.max(0, Math.floor(secs))
  const m = Math.floor(s / 60)
  const r = s % 60
  return m > 0 ? `${m}m ${String(r).padStart(2, '0')}s` : `${r}s`
}

function isTerminalPollError(err: unknown): boolean {
  if (!axios.isAxiosError(err)) return false
  const data = err.response?.data as { terminal?: unknown } | undefined
  return data?.terminal === true
}

function deriveAccountIdFromEmail(email: string): string | null {
  const local = email.split('@')[0] ?? ''
  const cleaned = local
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, '-')
    .replace(/^[-.]+|[-.]+$/g, '')
    .slice(0, 48)
  if (!cleaned) return null
  const candidate = `kilo-${cleaned}`
  return ACCOUNT_ID_PATTERN.test(candidate) ? candidate : null
}

const ALLOWED_KILO_PASTE_STRING_KEYS = [
  'refresh_token',
  'dpop_key',
  'machine_id',
  'access_token',
  'expires_at',
  'auth_issued_at',
  'email',
  'organization_id',
  'kilo_sub',
] as const

interface KiloDeviceAuthDialogProps {
  open: boolean
  /** 非空时进入 30 天原位续签模式（保留原账号 ID、分组、machine_id 与既有出口，除非显式更换）。 */
  reauthRow?: AccountRow | null
  onClose: () => void
}

/**
 * Kilo Gateway (ChatGPT SIWC / BYOK) 一键 Device Code 上号、指定代理出口刷 RT 预览与 30 天原位续签对话框：
 * - 新建流程（四态：form → polling → preview → approved）：
 *   1. 选择代理池节点 / 手动一次性代理 URL / 静态出口池（或显式确认 allow_direct）+ 可选 GPT/Codex 关联；
 *   2. 发起 Device Authorization 并展示 `user_code` + `verification_uri_complete`，自动轮询（`preview: true`）；
 *   3. 授权完成后先进入 **RT + DPoP 凭据预览**（尚未写入号池）：可单独复制 `refresh_token` / `dpop_key` / 完整 JSON
 *      后直接「不上号，关闭」（自动 `/discard` 释放代理池租约并清空内存），或填写账号 ID 点击「确认上号」入池；
 * - 原位 30 天续签（form → polling → approved）：沿用原出口与 `machine_id`，授权通过后原位更新凭据。
 */
export function KiloDeviceAuthDialog({
  open,
  reauthRow = null,
  onClose,
}: KiloDeviceAuthDialogProps) {
  const { t } = useI18n()
  const accountsQuery = useAccounts()
  const groupsQuery = useGroups()
  const settingsQuery = useSettings()
  const egressPoolStatus = useEgressPoolStatus()
  const egressPoolMode = deriveEgressPoolMode(egressPoolStatus)
  const gateways = settingsQuery.data?.egress_pool ?? []
  const startMutation = useKiloDeviceAuthStart()
  const pollMutation = useKiloDeviceAuthPoll()
  const commitMutation = useKiloDeviceAuthCommit()
  const discardMutation = useKiloDeviceAuthDiscard()
  const createMutation = useCreateAccount()

  const isReauth = reauthRow !== null

  const codexAccounts = useMemo(
    () => (accountsQuery.data ?? []).filter((a) => a.provider === 'codex'),
    [accountsQuery.data],
  )

  const [accountId, setAccountId] = useState('')
  const [group, setGroup] = useState('')
  const [concurrency, setConcurrency] = useState('2')
  const [priority, setPriority] = useState(String(DEFAULT_PRIORITY))
  const [egress, setEgress] = useState('direct')
  const [manualProxy, setManualProxy] = useState('')
  const [poolPanelOpen, setPoolPanelOpen] = useState(false)
  const [changeReauthEgress, setChangeReauthEgress] = useState(false)
  const [allowDirectConfirmed, setAllowDirectConfirmed] = useState(false)
  // 旁路：已有刷出的 Kilo auth_json（成对 refresh_token + dpop_key）时可直接粘贴建号
  const [pasteOpen, setPasteOpen] = useState(false)
  const [pasteJson, setPasteJson] = useState('')

  // 可选 GPT / Codex 关联字段
  const [linkedCodexId, setLinkedCodexId] = useState('')
  const [linkedGptEmail, setLinkedGptEmail] = useState('')
  const [linkedGptPlan, setLinkedGptPlan] = useState('')
  const [linkedGptNote, setLinkedGptNote] = useState('')
  const [initialLinked, setInitialLinked] = useState({
    codexId: '',
    email: '',
    plan: '',
    note: '',
  })

  // 步骤 2（轮询）、步骤 3（RT+DPoP 预览）与步骤 4（已入池/已续签）状态
  const [session, setSession] = useState<KiloDeviceAuthStartResult | null>(null)
  const [pollIntervalSec, setPollIntervalSec] = useState(5)
  const [slowedDown, setSlowedDown] = useState(false)
  const [expiresAtMs, setExpiresAtMs] = useState(0)
  const [remainingSecs, setRemainingSecs] = useState(0)
  const [pollingNow, setPollingNow] = useState(false)
  const [previewResult, setPreviewResult] = useState<KiloDeviceAuthPreviewResult | null>(null)
  const [commitAccountId, setCommitAccountId] = useState('')
  const [commitConcurrency, setCommitConcurrency] = useState('2')
  const [commitGroup, setCommitGroup] = useState('')
  const [commitPriority, setCommitPriority] = useState(String(DEFAULT_PRIORITY))
  const [initialCommitPriority, setInitialCommitPriority] = useState(DEFAULT_PRIORITY)
  const [jsonExpanded, setJsonExpanded] = useState(false)
  const [approved, setApproved] = useState<KiloDeviceAuthApprovedResult | null>(null)
  const [copiedField, setCopiedField] = useState<'code' | 'link' | 'rt' | 'dpop' | 'json' | null>(null)
  const [error, setError] = useState<string | null>(null)

  const reqIdRef = useRef(0)
  const openRef = useRef(open)
  useEffect(() => {
    openRef.current = open
    return () => {
      openRef.current = false
    }
  }, [open])

  const pollAsyncRef = useRef(pollMutation.mutateAsync)
  useEffect(() => {
    pollAsyncRef.current = pollMutation.mutateAsync
  }, [pollMutation.mutateAsync])

  const discardMutateRef = useRef(discardMutation.mutate)
  useEffect(() => {
    discardMutateRef.current = discardMutation.mutate
  }, [discardMutation.mutate])

  const activeSessionRef = useRef<KiloDeviceAuthStartResult | null>(null)
  const activePreviewRef = useRef<KiloDeviceAuthPreviewResult | null>(null)
  useEffect(() => {
    activeSessionRef.current = session
  }, [session])
  useEffect(() => {
    activePreviewRef.current = previewResult
  }, [previewResult])

  const pollIntervalRef = useRef(5)
  const expiresAtMsRef = useRef(0)
  const pollInFlightRef = useRef(false)
  const pollStoppedRef = useRef(false)
  const pollTimerRef = useRef(0)
  const startInFlightRef = useRef(false)
  const commitInFlightRef = useRef(false)
  const createInFlightRef = useRef(false)
  const lastTransientErrorRef = useRef<string | null>(null)
  const copyTimerRef = useRef(0)

  const stopPollingTimer = () => {
    pollStoppedRef.current = true
    window.clearTimeout(pollTimerRef.current)
    pollTimerRef.current = 0
  }

  const discardActiveFromRefs = () => {
    const preview = activePreviewRef.current
    if (preview !== null && preview.commit_token) {
      activePreviewRef.current = null
      discardMutateRef.current({ commit_token: preview.commit_token })
      return
    }
    const sess = activeSessionRef.current
    if (sess !== null && sess.session_id) {
      activeSessionRef.current = null
      discardMutateRef.current({ session_id: sess.session_id })
    }
  }

  useEffect(
    () => () => {
      openRef.current = false
      reqIdRef.current += 1
      stopPollingTimer()
      window.clearTimeout(copyTimerRef.current)
      discardActiveFromRefs()
    },
    [],
  )

  const existingReauthProxy =
    reauthRow && typeof reauthRow.extra?.proxy === 'string' && reauthRow.extra.proxy.trim() !== ''
      ? reauthRow.extra.proxy.trim()
      : null

  const clearSensitiveState = () => {
    stopPollingTimer()
    startInFlightRef.current = false
    commitInFlightRef.current = false
    createInFlightRef.current = false
    activeSessionRef.current = null
    activePreviewRef.current = null
    lastTransientErrorRef.current = null
    startMutation.reset?.()
    setSession(null)
    setPreviewResult(null)
    setCommitAccountId('')
    setCommitConcurrency('2')
    setCommitGroup('')
    setCommitPriority(String(DEFAULT_PRIORITY))
    setInitialCommitPriority(DEFAULT_PRIORITY)
    setJsonExpanded(false)
    setApproved(null)
    setManualProxy('')
    setPasteOpen(false)
    setPasteJson('')
    setPollingNow(false)
    setSlowedDown(false)
    setCopiedField(null)
    setError(null)
  }

  useEffect(() => {
    reqIdRef.current += 1
    pollInFlightRef.current = false
    window.clearTimeout(copyTimerRef.current)
    discardActiveFromRefs()
    if (!open) {
      clearSensitiveState()
      return
    }
    setAccountId(reauthRow?.account_id ?? '')
    setGroup(reauthRow?.group_name ?? '')
    setConcurrency(String(reauthRow?.max_concurrency ?? 2))
    setPriority(String(reauthRow?.priority ?? DEFAULT_PRIORITY))
    setEgress(
      egressPoolMode === 'unconfigured'
        ? settingsQuery.isPending
          ? ''
          : gateways.length > 0
            ? 'auto'
            : 'direct'
        : '',
    )
    setPoolPanelOpen(false)
    setChangeReauthEgress(false)
    setAllowDirectConfirmed(false)

    const initCodex = reauthRow ? (readKiloLinkedCodexId(reauthRow) ?? '') : ''
    const initEmail = reauthRow ? (readKiloLinkedGptEmail(reauthRow) ?? '') : ''
    const initPlan = reauthRow ? (readKiloLinkedGptPlan(reauthRow) ?? '') : ''
    const initNote = reauthRow ? (readKiloLinkedGptNote(reauthRow) ?? '') : ''
    setLinkedCodexId(initCodex)
    setLinkedGptEmail(initEmail)
    setLinkedGptPlan(initPlan)
    setLinkedGptNote(initNote)
    setInitialLinked({ codexId: initCodex, email: initEmail, plan: initPlan, note: initNote })

    pollIntervalRef.current = 5
    expiresAtMsRef.current = 0
    setPollIntervalSec(5)
    setExpiresAtMs(0)
    setRemainingSecs(0)
    clearSensitiveState()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, reauthRow?.account_id])

  useEffect(() => {
    if (!open) return
    if (egressPoolMode === 'unconfigured') {
      if (settingsQuery.isPending) return
      if (gateways.length === 0) {
        if (egress === '' || egress === 'auto') setEgress('direct')
      } else if (egress === '') {
        setEgress('auto')
      }
    } else if (egressPoolMode === 'online') {
      if (egress !== '' && egress !== 'direct' && !egress.startsWith('pool:')) {
        setEgress('')
      }
    } else if (egressPoolMode === 'loading') {
      if (egress !== '') setEgress('')
    } else if (egress !== '' && egress !== 'direct') {
      setEgress('')
    }
  }, [open, egressPoolMode, egress, gateways.length, settingsQuery.isPending])

  // 倒计时每秒刷新（仅在 polling 步骤活跃）
  useEffect(() => {
    if (!open || session === null || previewResult !== null || approved !== null) return
    const updateRemaining = () => {
      setRemainingSecs(Math.max(0, Math.ceil((expiresAtMsRef.current - Date.now()) / 1000)))
    }
    updateRemaining()
    const id = window.setInterval(updateRemaining, 1000)
    return () => window.clearInterval(id)
  }, [open, session, previewResult, approved, expiresAtMs])

  const executePollOnce = async (
    activeSession: KiloDeviceAuthStartResult,
    gen: number,
  ): Promise<'continue' | 'stop'> => {
    if (!openRef.current || reqIdRef.current !== gen) return 'stop'
    if (pollInFlightRef.current) return 'continue'
    if (pollStoppedRef.current) return 'stop'
    if (Date.now() >= expiresAtMsRef.current) {
      if (openRef.current && reqIdRef.current === gen) {
        stopPollingTimer()
        setError(t('accounts.kilo.dialog.expired'))
      }
      return 'stop'
    }
    pollInFlightRef.current = true
    setPollingNow(true)
    try {
      const res = await pollAsyncRef.current({
        session_id: activeSession.session_id,
        ...(activeSession.reauth ? {} : { preview: true }),
      })
      if (!openRef.current || reqIdRef.current !== gen) {
        if (res.status === 'preview' && res.commit_token) {
          discardMutateRef.current({ commit_token: res.commit_token })
        }
        return 'stop'
      }
      if (res.status === 'preview') {
        stopPollingTimer()
        lastTransientErrorRef.current = null
        activeSessionRef.current = null
        activePreviewRef.current = res
        setPreviewResult(res)
        setCommitAccountId(res.suggested_account_id ?? res.account_id ?? '')
        setCommitConcurrency(String(res.max_concurrency ?? 2))
        setCommitGroup(res.group ?? '')
        const basePriority = parsePriority(priority) ?? DEFAULT_PRIORITY
        setCommitPriority(String(basePriority))
        setInitialCommitPriority(basePriority)
        setSession(null)
        setJsonExpanded(false)
        setError(null)
        return 'stop'
      }
      if (res.status === 'approved') {
        stopPollingTimer()
        lastTransientErrorRef.current = null
        activeSessionRef.current = null
        setApproved(res)
        setSession(null)
        setError(null)
        return 'stop'
      }
      lastTransientErrorRef.current = null
      if (res.status === 'slow_down') {
        const nextIv = Math.max(2, res.interval)
        const nextExp = Date.now() + Math.max(0, res.expires_in_remaining) * 1000
        pollIntervalRef.current = nextIv
        expiresAtMsRef.current = nextExp
        setSlowedDown(true)
        setPollIntervalSec(nextIv)
        setExpiresAtMs(nextExp)
        return 'continue'
      }
      // pending
      const nextIv = Math.max(2, res.interval)
      const nextExp = Date.now() + Math.max(0, res.expires_in_remaining) * 1000
      pollIntervalRef.current = nextIv
      expiresAtMsRef.current = nextExp
      setPollIntervalSec(nextIv)
      setExpiresAtMs(nextExp)
      return 'continue'
    } catch (err: unknown) {
      if (!openRef.current || reqIdRef.current !== gen) {
        return 'stop'
      }
      if (isTerminalPollError(err)) {
        stopPollingTimer()
        activeSessionRef.current = null
        setError(extractErrorMessage(err))
        return 'stop'
      }
      const status = getErrorStatus(err)
      if (status === 410) {
        stopPollingTimer()
        activeSessionRef.current = null
        setError(t('accounts.kilo.dialog.expired'))
        return 'stop'
      }
      if (status === 404) {
        stopPollingTimer()
        activeSessionRef.current = null
        setError(lastTransientErrorRef.current ?? extractErrorMessage(err))
        return 'stop'
      }
      if (status === 409) {
        return 'continue'
      }
      if (status === undefined || status === 502 || status === 503 || status === 504) {
        lastTransientErrorRef.current = extractErrorMessage(err)
        return 'continue'
      }
      stopPollingTimer()
      const errData = axios.isAxiosError(err)
        ? (err.response?.data as { status?: unknown } | undefined)
        : undefined
      if (status === 403 && errData?.status === 'denied') {
        activeSessionRef.current = null
      }
      setError(extractErrorMessage(err))
      return 'stop'
    } finally {
      if (reqIdRef.current === gen) {
        pollInFlightRef.current = false
        if (openRef.current) {
          setPollingNow(false)
        }
      }
    }
  }

  const scheduleNextPoll = (activeSession: KiloDeviceAuthStartResult, gen: number) => {
    if (pollStoppedRef.current || !openRef.current || reqIdRef.current !== gen) return
    window.clearTimeout(pollTimerRef.current)
    pollTimerRef.current = 0
    const delayMs = Math.max(2, pollIntervalRef.current) * 1000
    pollTimerRef.current = window.setTimeout(() => {
      pollTimerRef.current = 0
      void (async () => {
        if (pollStoppedRef.current || !openRef.current || reqIdRef.current !== gen) return
        const outcome = await executePollOnce(activeSession, gen)
        if (
          outcome === 'continue' &&
          !pollStoppedRef.current &&
          openRef.current &&
          reqIdRef.current === gen
        ) {
          scheduleNextPoll(activeSession, gen)
        }
      })()
    }, delayMs)
  }

  const handleManualPollNow = () => {
    if (!session || pollInFlightRef.current || pollStoppedRef.current) return
    const gen = reqIdRef.current
    // 清掉待触发的后台定时器，防止手动点按与自动拍在毫秒内双发，且终态失败绝不再被后续 404 覆盖
    window.clearTimeout(pollTimerRef.current)
    pollTimerRef.current = 0
    void (async () => {
      const outcome = await executePollOnce(session, gen)
      if (
        outcome === 'continue' &&
        !pollStoppedRef.current &&
        openRef.current &&
        reqIdRef.current === gen
      ) {
        scheduleNextPoll(session, gen)
      }
    })()
  }

  // 步骤 2 自动轮询循环：统一复用单一 pollTimerRef，彻底避免手动点按与后台定时器竞态
  useEffect(() => {
    if (!open || session === null || previewResult !== null || approved !== null) return
    const gen = reqIdRef.current
    pollStoppedRef.current = false
    scheduleNextPoll(session, gen)
    return () => {
      stopPollingTimer()
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, session?.session_id, previewResult, approved])

  const step: 'form' | 'polling' | 'preview' | 'approved' =
    approved !== null
      ? 'approved'
      : previewResult !== null
        ? 'preview'
        : session !== null
          ? 'polling'
          : 'form'

  const hasManualProxy = manualProxy.trim() !== ''
  const editingEgress = !isReauth || changeReauthEgress
  const settingsLoading =
    egressPoolMode === 'unconfigured' && (settingsQuery.isPending || egress === '')
  const submittingForm = startMutation.isPending || createMutation.isPending
  const willBeDirect = editingEgress
    ? !hasManualProxy &&
      !settingsLoading &&
      (egress === 'direct' ||
        (egressPoolMode === 'unconfigured' && egress === 'auto' && gateways.length === 0))
    : existingReauthProxy === null

  const closeDialog = () => {
    discardActiveFromRefs()
    reqIdRef.current += 1
    pollInFlightRef.current = false
    clearSensitiveState()
    onClose()
  }

  const handleClose = () => {
    if (
      commitMutation.isPending ||
      commitInFlightRef.current ||
      createMutation.isPending ||
      createInFlightRef.current
    ) {
      return
    }
    closeDialog()
  }

  const validateEgressForSubmit = (): string | null => {
    if (editingEgress && !hasManualProxy) {
      if (egressPoolMode === 'loading' || settingsLoading) {
        return t('accounts.kilo.dialog.settingsLoading')
      }
      if (egressPoolMode === 'online' && egress !== 'direct' && !egress.startsWith('pool:')) {
        return t('egressPool.pickRequired')
      }
      if ((egressPoolMode === 'offline' || egressPoolMode === 'error') && egress !== 'direct') {
        return t('egressPool.offlinePickRequired')
      }
    }
    if (willBeDirect && !allowDirectConfirmed) {
      return t('accounts.kilo.dialog.directWarning')
    }
    return null
  }

  const handleStart = () => {
    if (submittingForm || startInFlightRef.current || createInFlightRef.current) return
    const trimmedId = accountId.trim()
    let parsedConcurrency = 2
    let parsedPriority = DEFAULT_PRIORITY
    if (!isReauth) {
      if (trimmedId !== '' && !ACCOUNT_ID_PATTERN.test(trimmedId)) {
        setError(t('accounts.error.invalidId'))
        return
      }
      const conc = parseConcurrency(concurrency)
      if (conc === null || conc > 64) {
        setError(t('accounts.error.invalidKiloConcurrency'))
        return
      }
      parsedConcurrency = conc
      const pri = parsePriority(priority)
      if (pri === null) {
        setError(t('accounts.error.invalidPriority'))
        return
      }
      parsedPriority = pri
    }
    const egressErr = validateEgressForSubmit()
    if (egressErr !== null) {
      setError(egressErr)
      return
    }

    const reqId = ++reqIdRef.current
    setError(null)

    const payload: Parameters<typeof startMutation.mutate>[0] = {
      ...(isReauth
        ? { account_id: reauthRow!.account_id, reauth: true }
        : {
            ...(trimmedId !== '' ? { account_id: trimmedId } : {}),
            ...(group !== '' ? { group } : {}),
            max_concurrency: parsedConcurrency,
            priority: parsedPriority,
          }),
    }

    if (editingEgress) {
      if (hasManualProxy) {
        payload.proxy = manualProxy.trim()
      } else if (willBeDirect) {
        payload.egress = 'direct'
      } else if (egress !== '') {
        payload.egress = egress
      }
    }
    if (willBeDirect && allowDirectConfirmed) {
      payload.allow_direct = true
    }

    const trimmedCodex = linkedCodexId.trim()
    const trimmedEmail = linkedGptEmail.trim()
    const trimmedPlan = linkedGptPlan.trim()
    const trimmedNote = linkedGptNote.trim()
    if (isReauth) {
      if (trimmedCodex !== initialLinked.codexId) payload.linked_codex_account_id = trimmedCodex
      if (trimmedEmail !== initialLinked.email) payload.linked_gpt_email = trimmedEmail
      if (trimmedPlan !== initialLinked.plan) payload.linked_gpt_plan = trimmedPlan
      if (trimmedNote !== initialLinked.note) payload.linked_gpt_note = trimmedNote
    } else {
      if (trimmedCodex !== '') payload.linked_codex_account_id = trimmedCodex
      if (trimmedEmail !== '') payload.linked_gpt_email = trimmedEmail
      if (trimmedPlan !== '') payload.linked_gpt_plan = trimmedPlan
      if (trimmedNote !== '') payload.linked_gpt_note = trimmedNote
    }

    startInFlightRef.current = true
    void (async () => {
      try {
        const res = await startMutation.mutateAsync(payload)
        if (!openRef.current || reqId !== reqIdRef.current) {
          if (res.session_id) {
            discardMutateRef.current({ session_id: res.session_id })
          }
          return
        }
        const iv = Math.max(2, res.interval)
        const expMs = Date.now() + Math.max(10, res.expires_in) * 1000
        pollIntervalRef.current = iv
        expiresAtMsRef.current = expMs
        pollStoppedRef.current = false
        lastTransientErrorRef.current = null
        activeSessionRef.current = res
        setSession(res)
        setPollIntervalSec(iv)
        setSlowedDown(false)
        setExpiresAtMs(expMs)
        setRemainingSecs(Math.max(10, res.expires_in))
        setError(null)
      } catch (err: unknown) {
        if (!openRef.current || reqId !== reqIdRef.current) return
        const status = getErrorStatus(err)
        if (status === 409) setError(t('accounts.error.duplicate'))
        else setError(extractErrorMessage(err))
      } finally {
        if (reqIdRef.current === reqId) {
          startInFlightRef.current = false
        }
      }
    })()
  }

  const handlePasteCreate = () => {
    if (isReauth || submittingForm || startInFlightRef.current || createInFlightRef.current) return
    const raw = pasteJson.trim()
    if (!raw) {
      setError(t('accounts.kilo.dialog.pasteInvalidJson'))
      return
    }
    let parsed: unknown
    try {
      parsed = JSON.parse(raw)
    } catch {
      setError(t('accounts.kilo.dialog.pasteInvalidJson'))
      return
    }
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      setError(t('accounts.kilo.dialog.pasteInvalidJson'))
      return
    }
    const rawObj = parsed as Record<string, unknown>
    const source =
      rawObj.auth_json && typeof rawObj.auth_json === 'object' && !Array.isArray(rawObj.auth_json)
        ? (rawObj.auth_json as Record<string, unknown>)
        : rawObj

    const extra: Record<string, unknown> = {}
    for (const key of ALLOWED_KILO_PASTE_STRING_KEYS) {
      const v = source[key]
      if (typeof v === 'string' && v.trim() !== '') {
        extra[key] = v.trim()
      }
    }
    if (typeof extra.refresh_token !== 'string' || typeof extra.dpop_key !== 'string') {
      setError(t('accounts.kilo.dialog.pasteMissingFields'))
      return
    }

    let finalId = accountId.trim()
    if (finalId === '') {
      const derived =
        typeof extra.email === 'string' ? deriveAccountIdFromEmail(extra.email) : null
      if (!derived) {
        setError(t('accounts.kilo.dialog.pasteNeedId'))
        return
      }
      finalId = derived
    } else if (!ACCOUNT_ID_PATTERN.test(finalId)) {
      setError(t('accounts.error.invalidId'))
      return
    }

    const parsedConcurrency = parseConcurrency(concurrency)
    if (parsedConcurrency === null || parsedConcurrency > 64) {
      setError(t('accounts.error.invalidKiloConcurrency'))
      return
    }
    const parsedPriority = parsePriority(priority)
    if (parsedPriority === null) {
      setError(t('accounts.error.invalidPriority'))
      return
    }
    const egressErr = validateEgressForSubmit()
    if (egressErr !== null) {
      setError(egressErr)
      return
    }

    if (linkedCodexId.trim() !== '') extra.linked_codex_account_id = linkedCodexId.trim()
    if (linkedGptEmail.trim() !== '') extra.linked_gpt_email = linkedGptEmail.trim()
    if (linkedGptPlan.trim() !== '') extra.linked_gpt_plan = linkedGptPlan.trim()
    if (linkedGptNote.trim() !== '') extra.linked_gpt_note = linkedGptNote.trim()
    if (hasManualProxy) {
      extra.proxy = manualProxy.trim()
    }

    const reqId = ++reqIdRef.current
    setError(null)
    createInFlightRef.current = true
    void (async () => {
      try {
        await createMutation.mutateAsync({
          account_id: finalId,
          ...(group !== '' ? { group } : {}),
          provider: 'kilo',
          max_concurrency: parsedConcurrency,
          priority: parsedPriority,
          extra,
          ...(!hasManualProxy ? { egress: willBeDirect ? 'direct' : egress } : {}),
          ...(willBeDirect ? { allow_direct: true } : {}),
        })
        if (!openRef.current || reqId !== reqIdRef.current) return
        closeDialog()
      } catch (err: unknown) {
        if (!openRef.current || reqId !== reqIdRef.current) return
        const status = getErrorStatus(err)
        if (status === 409) setError(t('accounts.error.duplicate'))
        else setError(extractErrorMessage(err))
      } finally {
        if (reqIdRef.current === reqId) {
          createInFlightRef.current = false
        }
      }
    })()
  }

  const handleCopy = (value: string, which: 'code' | 'link' | 'rt' | 'dpop' | 'json') => {
    void copyText(value).then((ok) => {
      if (!ok || !openRef.current) return
      setCopiedField(which)
      window.clearTimeout(copyTimerRef.current)
      copyTimerRef.current = window.setTimeout(() => {
        if (openRef.current) setCopiedField(null)
      }, 1500)
    })
  }

  const handleRestart = () => {
    stopPollingTimer()
    discardActiveFromRefs()
    reqIdRef.current += 1
    pollInFlightRef.current = false
    lastTransientErrorRef.current = null
    setSession(null)
    setPreviewResult(null)
    setApproved(null)
    setPollingNow(false)
    setSlowedDown(false)
    setError(null)
  }

  const handleCommit = () => {
    if (
      !previewResult ||
      !previewResult.can_commit ||
      commitMutation.isPending ||
      commitInFlightRef.current
    ) {
      return
    }
    const trimmedId = commitAccountId.trim()
    if (!ACCOUNT_ID_PATTERN.test(trimmedId)) {
      setError(t('accounts.error.invalidId'))
      return
    }
    const parsedConc = parseConcurrency(commitConcurrency)
    if (parsedConc === null || parsedConc > 64) {
      setError(t('accounts.error.invalidKiloConcurrency'))
      return
    }
    const parsedCommitPriority = parsePriority(commitPriority)
    if (parsedCommitPriority === null) {
      setError(t('accounts.error.invalidPriority'))
      return
    }
    const reqId = ++reqIdRef.current
    const commitToken = previewResult.commit_token
    setError(null)
    commitInFlightRef.current = true
    void (async () => {
      try {
        const res = await commitMutation.mutateAsync({
          commit_token: commitToken,
          account_id: trimmedId,
          max_concurrency: parsedConc,
          ...(commitGroup !== (previewResult.group ?? '') ? { group: commitGroup } : {}),
          ...(parsedCommitPriority !== initialCommitPriority
            ? { priority: parsedCommitPriority }
            : {}),
        })
        if (!openRef.current || reqId !== reqIdRef.current) return
        activePreviewRef.current = null
        setPreviewResult(null)
        setApproved(res)
        setError(null)
      } catch (err: unknown) {
        if (!openRef.current || reqId !== reqIdRef.current) {
          if (commitToken) {
            discardMutateRef.current({ commit_token: commitToken })
          }
          return
        }
        const status = getErrorStatus(err)
        if (status === 409) setError(extractErrorMessage(err) || t('accounts.error.duplicate'))
        else setError(extractErrorMessage(err))
      } finally {
        if (reqIdRef.current === reqId) {
          commitInFlightRef.current = false
        }
      }
    })()
  }

  const sidePanel =
    step === 'form' && editingEgress && !hasManualProxy && egressPoolMode === 'online' && poolPanelOpen ? (
      <EgressPoolSidePanel
        title={t('egressPool.panelTitle')}
        selectedProxyId={egress.startsWith('pool:') ? egress.slice(5) : null}
        directSelected={egress === 'direct'}
        defaultProvider="kilo"
        testIdPrefix="kilo-egress"
        onClose={() => setPoolPanelOpen(false)}
        onSelectProxy={(proxyId) => {
          setEgress(`pool:${proxyId}`)
          setManualProxy('')
          setAllowDirectConfirmed(false)
        }}
        onSelectDirect={() => {
          setEgress('direct')
          setManualProxy('')
          setAllowDirectConfirmed(false)
        }}
      />
    ) : null

  const authUrl = session?.verification_uri_complete || session?.verification_uri || ''
  const previewJsonText = previewResult
    ? JSON.stringify(
        previewResult.credentials.auth_json ?? previewResult.credentials,
        null,
        2,
      )
    : ''

  return (
    <Modal
      open={open}
      onClose={handleClose}
      title={
        isReauth
          ? `${t('accounts.kilo.dialog.reauthTitle')} · ${reauthRow?.account_id}`
          : t('accounts.kilo.dialog.title')
      }
      sidePanel={sidePanel}
      onCloseSidePanel={() => setPoolPanelOpen(false)}
    >
      <div className="mt-4 space-y-4">
        {step !== 'preview' && step !== 'approved' && (
          <p className="flex items-start gap-1.5 rounded-2xl border border-dashed border-primary/30 bg-primary/5 p-3 text-xs text-muted-foreground">
            <Info className="mt-0.5 h-3.5 w-3.5 shrink-0 text-primary" />
            {isReauth
              ? t('accounts.kilo.dialog.reauthIntro', { id: reauthRow!.account_id })
              : t('accounts.kilo.dialog.intro')}
          </p>
        )}

        {step === 'form' && (
          <>
            {!isReauth && (
              <>
                <div className="space-y-1.5">
                  <label htmlFor="kilo-account-id" className="text-xs font-medium text-muted-foreground">
                    {t('accounts.field.id')}
                  </label>
                  <input
                    id="kilo-account-id"
                    value={accountId}
                    onChange={(event) => setAccountId(event.target.value)}
                    placeholder={t('accounts.kilo.dialog.idPlaceholder')}
                    spellCheck={false}
                    autoComplete="off"
                    autoFocus
                    className={`${inputClass} font-mono`}
                  />
                  <p className="text-xs text-muted-foreground">{t('accounts.field.idRule')}</p>
                </div>

                <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                  <div className="space-y-1.5 sm:col-span-1">
                    <label htmlFor="kilo-group" className="text-xs font-medium text-muted-foreground">
                      {t('accounts.field.group')}
                    </label>
                    <Select
                      id="kilo-group"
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
                  </div>
                  <div className="space-y-1.5">
                    <label htmlFor="kilo-concurrency" className="text-xs font-medium text-muted-foreground">
                      {t('accounts.field.concurrency')}
                    </label>
                    <input
                      id="kilo-concurrency"
                      type="number"
                      min={1}
                      max={64}
                      step={1}
                      value={concurrency}
                      onChange={(event) => setConcurrency(event.target.value)}
                      className={inputClass}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <label htmlFor="kilo-priority" className="text-xs font-medium text-muted-foreground">
                      {t('accounts.field.priority')}
                    </label>
                    <input
                      id="kilo-priority"
                      inputMode="numeric"
                      value={priority}
                      onChange={(event) => setPriority(event.target.value)}
                      className={inputClass}
                    />
                  </div>
                </div>
              </>
            )}

            {isReauth && (
              <div className="space-y-2 rounded-2xl border bg-muted/30 p-3 text-xs">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="font-medium text-muted-foreground">
                    {t('accounts.kilo.dialog.reauthProxyBound')}:
                  </span>
                  <code className="break-all font-mono text-foreground">
                    {existingReauthProxy ?? t('accounts.oauth.egressDirectUnbound')}
                  </code>
                </div>
                <label className="flex cursor-pointer items-center gap-2 text-xs text-foreground">
                  <input
                    type="checkbox"
                    checked={changeReauthEgress}
                    onChange={(event) => {
                      setChangeReauthEgress(event.target.checked)
                      setAllowDirectConfirmed(false)
                    }}
                    className="h-4 w-4 rounded border accent-primary"
                  />
                  <span>{t('accounts.kilo.dialog.changeEgress')}</span>
                </label>
              </div>
            )}

            {editingEgress && (
              <div className="space-y-2">
                <label htmlFor="kilo-egress" className="text-xs font-medium text-muted-foreground">
                  {egressPoolMode !== 'unconfigured' ? t('egressPool.title') : t('accounts.field.egress')}
                </label>
                {egressPoolMode === 'online' ? (
                  <EgressPoolTriggerCard
                    selectedProxyId={!hasManualProxy && egress.startsWith('pool:') ? egress.slice(5) : null}
                    directSelected={!hasManualProxy && egress === 'direct'}
                    panelOpen={!hasManualProxy && poolPanelOpen}
                    disabled={hasManualProxy}
                    testIdPrefix="kilo-egress"
                    onTogglePanel={() => setPoolPanelOpen((prev) => !prev)}
                    onSelectDirect={() => {
                      setEgress('direct')
                      setManualProxy('')
                      setAllowDirectConfirmed(false)
                    }}
                  />
                ) : egressPoolMode === 'loading' && !hasManualProxy ? (
                  <div className="flex items-center gap-2 rounded-2xl border p-3 text-xs text-muted-foreground">
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    {t('egressPool.statusLoading')}
                  </div>
                ) : (egressPoolMode === 'offline' || egressPoolMode === 'error') && !hasManualProxy ? (
                  <div className="space-y-2 rounded-2xl border border-amber-300/80 bg-amber-50/70 p-3 text-xs text-amber-900 dark:border-amber-500/35 dark:bg-amber-950/40 dark:text-amber-100">
                    <p>{t('egressPool.offlineManualHint')}</p>
                    <button
                      type="button"
                      onClick={() => {
                        setEgress('direct')
                        setManualProxy('')
                        setAllowDirectConfirmed(false)
                      }}
                      className={cn(
                        'flex w-full items-center justify-between rounded-xl border px-3 py-2 text-left text-xs font-medium transition-colors',
                        !hasManualProxy && egress === 'direct'
                          ? 'border-primary bg-primary/10 text-foreground ring-1 ring-primary/40'
                          : 'border-border bg-background/70 text-foreground hover:bg-muted/70',
                      )}
                    >
                      <span>{t('egressPool.directOption')}</span>
                      {!hasManualProxy && egress === 'direct' && (
                        <CheckCircle2 className="h-3.5 w-3.5 text-primary" />
                      )}
                    </button>
                  </div>
                ) : settingsLoading && !hasManualProxy ? (
                  <div className="flex items-center gap-2 rounded-2xl border p-3 text-xs text-muted-foreground">
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    {t('accounts.kilo.dialog.settingsLoading')}
                  </div>
                ) : (
                  <Select
                    id="kilo-egress"
                    value={hasManualProxy ? 'direct' : egress}
                    disabled={hasManualProxy}
                    onChange={(event) => {
                      setEgress(event.target.value)
                      setAllowDirectConfirmed(false)
                    }}
                    className="w-full"
                  >
                    {gateways.length > 0 && (
                      <option value="auto">{t('accounts.egress.auto')}</option>
                    )}
                    <option value="direct">{t('accounts.egress.direct')}</option>
                    {gateways.map((url, i) => (
                      <option key={i} value={String(i)}>
                        {gatewayLabel(url, i)}
                      </option>
                    ))}
                  </Select>
                )}

                <div className="space-y-1">
                  <label htmlFor="kilo-manual-proxy" className="text-xs text-muted-foreground">
                    {t('accounts.kilo.dialog.manualProxyLabel')}
                  </label>
                  <input
                    id="kilo-manual-proxy"
                    data-kilo-manual-proxy
                    value={manualProxy}
                    onChange={(event) => {
                      const next = event.target.value
                      setManualProxy(next)
                      if (next.trim() !== '') {
                        setPoolPanelOpen(false)
                        setAllowDirectConfirmed(false)
                      }
                    }}
                    placeholder={t('accounts.kilo.dialog.manualProxyPlaceholder')}
                    spellCheck={false}
                    autoComplete="off"
                    className={`${inputClass} font-mono text-xs`}
                  />
                </div>
              </div>
            )}

            {willBeDirect && (
              <div
                role="alert"
                data-kilo-direct-warning
                className="space-y-2 rounded-2xl border border-amber-300/80 bg-amber-50/80 p-3 text-xs text-amber-950 dark:border-amber-500/35 dark:bg-amber-950/40 dark:text-amber-100"
              >
                <p className="flex items-start gap-1.5">
                  <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
                  <span>{t('accounts.kilo.dialog.directWarning')}</span>
                </p>
                <label className="flex cursor-pointer items-center gap-2 font-medium">
                  <input
                    type="checkbox"
                    data-kilo-allow-direct
                    checked={allowDirectConfirmed}
                    onChange={(event) => setAllowDirectConfirmed(event.target.checked)}
                    className="h-4 w-4 rounded border accent-primary"
                  />
                  <span>{t('accounts.kilo.dialog.directConfirm')}</span>
                </label>
              </div>
            )}

            {/* 可选关联 ChatGPT / Codex 账号 */}
            <div className="space-y-3 rounded-2xl border border-border bg-muted/20 p-3">
              <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
                <Link2 className="h-3.5 w-3.5 text-primary" />
                <span>{t('accounts.edit.kiloGptLinkTitle')}</span>
              </div>
              <p className="text-xs text-muted-foreground">{t('accounts.edit.kiloGptLinkHint')}</p>

              <div className="space-y-1.5">
                <label htmlFor="kilo-link-codex" className="text-xs font-medium text-muted-foreground">
                  {t('accounts.edit.kiloLinkedCodex')}
                </label>
                <Select
                  id="kilo-link-codex"
                  value={linkedCodexId}
                  onChange={(event) => setLinkedCodexId(event.target.value)}
                  className="w-full"
                >
                  <option value="">{t('accounts.edit.kiloLinkedCodexNone')}</option>
                  {initialLinked.codexId !== '' &&
                    !codexAccounts.some((c) => c.account_id === initialLinked.codexId) && (
                      <option value={initialLinked.codexId}>
                        {t('accounts.edit.kiloLinkedCodexDeleted', { id: initialLinked.codexId })}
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
                  <label htmlFor="kilo-link-email" className="text-xs font-medium text-muted-foreground">
                    {t('accounts.edit.kiloLinkedGptEmail')}
                  </label>
                  <input
                    id="kilo-link-email"
                    value={linkedGptEmail}
                    onChange={(event) => setLinkedGptEmail(event.target.value)}
                    placeholder={t('accounts.edit.kiloLinkedGptEmailPlaceholder')}
                    spellCheck={false}
                    autoComplete="off"
                    className={inputClass}
                  />
                </div>
                <div className="space-y-1.5">
                  <label htmlFor="kilo-link-plan" className="text-xs font-medium text-muted-foreground">
                    {t('accounts.edit.kiloLinkedGptPlan')}
                  </label>
                  <Select
                    id="kilo-link-plan"
                    value={linkedGptPlan}
                    onChange={(event) => setLinkedGptPlan(event.target.value)}
                    className="w-full"
                  >
                    <option value="">{t('accounts.edit.kiloLinkedGptPlanNone')}</option>
                    {KILO_GPT_PLAN_OPTIONS.map((plan) => (
                      <option key={plan} value={plan}>
                        {plan.toUpperCase()}
                      </option>
                    ))}
                  </Select>
                </div>
              </div>

              <div className="space-y-1.5">
                <label htmlFor="kilo-link-note" className="text-xs font-medium text-muted-foreground">
                  {t('accounts.edit.kiloLinkedGptNote')}
                </label>
                <input
                  id="kilo-link-note"
                  value={linkedGptNote}
                  onChange={(event) => setLinkedGptNote(event.target.value)}
                  placeholder={t('accounts.edit.kiloLinkedGptNotePlaceholder')}
                  className={inputClass}
                />
              </div>
            </div>

            {!isReauth && (
              <div className="space-y-1.5">
                <button
                  type="button"
                  data-kilo-paste-toggle
                  onClick={() => setPasteOpen((prev) => !prev)}
                  className="inline-flex items-center gap-1 rounded text-xs font-medium text-muted-foreground transition-colors hover:text-foreground focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                >
                  <ChevronRight
                    className={cn('h-3.5 w-3.5 transition-transform', pasteOpen && 'rotate-90')}
                  />
                  {t('accounts.kilo.dialog.pasteToggle')}
                </button>
                {pasteOpen && (
                  <div className="space-y-2 rounded-2xl border border-dashed border-primary/30 bg-primary/5 p-3">
                    <label
                      htmlFor="kilo-paste-json"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.kilo.dialog.pasteLabel')}
                    </label>
                    <textarea
                      id="kilo-paste-json"
                      data-kilo-paste-json
                      value={pasteJson}
                      onChange={(event) => setPasteJson(event.target.value)}
                      placeholder={t('accounts.kilo.dialog.pastePlaceholder')}
                      rows={4}
                      spellCheck={false}
                      autoComplete="off"
                      className={`${inputClass} resize-none font-mono text-xs leading-5`}
                    />
                    <p className="text-xs text-muted-foreground">
                      {t('accounts.kilo.dialog.pasteHint')}
                    </p>
                    <div className="flex justify-end pt-0.5">
                      <Button
                        type="button"
                        variant="outline"
                        data-kilo-paste-submit
                        onClick={handlePasteCreate}
                        disabled={
                          submittingForm ||
                          (editingEgress && !hasManualProxy && (egressPoolMode === 'loading' || settingsLoading)) ||
                          (willBeDirect && !allowDirectConfirmed)
                        }
                      >
                        {createMutation.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
                        {createMutation.isPending
                          ? t('accounts.kilo.dialog.pasteCreating')
                          : t('accounts.kilo.dialog.pasteSubmit')}
                      </Button>
                    </div>
                  </div>
                )}
              </div>
            )}

            {error !== null && <p className="text-sm text-destructive">{error}</p>}

            <div className="flex justify-end gap-2 pt-1">
              <Button
                type="button"
                variant="ghost"
                disabled={createMutation.isPending}
                onClick={handleClose}
              >
                {t('common.cancel')}
              </Button>
              <Button
                type="button"
                data-kilo-start-btn
                onClick={handleStart}
                disabled={
                  submittingForm ||
                  (editingEgress && !hasManualProxy && (egressPoolMode === 'loading' || settingsLoading)) ||
                  (willBeDirect && !allowDirectConfirmed)
                }
              >
                {startMutation.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
                {startMutation.isPending
                  ? t('accounts.kilo.dialog.starting')
                  : t('accounts.kilo.dialog.start')}
              </Button>
            </div>
          </>
        )}

        {step === 'polling' && session !== null && (
          <>
            <div className="space-y-3 rounded-2xl border bg-muted/30 p-4 text-center">
              <p className="text-xs font-medium text-muted-foreground">
                {t('accounts.kilo.dialog.userCodeLabel')}
              </p>
              <div className="flex items-center justify-center gap-2">
                <code
                  data-kilo-user-code
                  className="rounded-xl bg-background px-4 py-2 font-mono text-2xl font-bold tracking-[0.2em] text-foreground shadow-sm"
                >
                  {session.user_code}
                </code>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => handleCopy(session.user_code, 'code')}
                >
                  {copiedField === 'code' ? (
                    <CheckCircle2 className="h-4 w-4 text-success" />
                  ) : (
                    <Copy className="h-4 w-4" />
                  )}
                  {copiedField === 'code'
                    ? t('accounts.kilo.dialog.copied')
                    : t('accounts.kilo.dialog.copyCode')}
                </Button>
              </div>
              <div className="flex flex-wrap items-center justify-center gap-x-4 gap-y-1 text-xs text-muted-foreground tabular-nums">
                <span>
                  {t('accounts.kilo.dialog.remaining', { time: formatCountdown(remainingSecs) })}
                </span>
                <span>
                  {t('accounts.kilo.dialog.egressUsed')}:{' '}
                  <code className="font-mono">{session.egress}</code>
                </span>
              </div>
            </div>

            <div className="flex gap-2">
              <a
                href={authUrl}
                target="_blank"
                rel="noreferrer"
                className="inline-flex flex-1 items-center justify-center gap-1.5 rounded-2xl bg-primary px-4 py-2.5 text-sm font-medium text-primary-foreground transition-colors hover:opacity-90"
              >
                <ExternalLink className="h-4 w-4" />
                {t('accounts.kilo.dialog.openPage')}
              </a>
              <Button type="button" variant="outline" onClick={() => handleCopy(authUrl, 'link')}>
                {copiedField === 'link' ? (
                  <CheckCircle2 className="h-4 w-4 text-success" />
                ) : (
                  <Copy className="h-4 w-4" />
                )}
                {copiedField === 'link'
                  ? t('accounts.kilo.dialog.copied')
                  : t('accounts.kilo.dialog.copyLink')}
              </Button>
            </div>

            {error === null && (
              <p className="flex items-center gap-1.5 text-xs text-muted-foreground">
                <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin" />
                {t(
                  slowedDown
                    ? 'accounts.kilo.dialog.slowDownHint'
                    : 'accounts.kilo.dialog.pollingHint',
                  { sec: pollIntervalSec },
                )}
              </p>
            )}

            {error !== null && <p className="text-sm text-destructive">{error}</p>}

            <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
              <Button type="button" variant="ghost" onClick={handleRestart}>
                {t('accounts.kilo.dialog.restart')}
              </Button>
              <div className="flex items-center gap-2">
                {error === null && (
                  <Button
                    type="button"
                    variant="outline"
                    data-kilo-poll-now
                    disabled={pollingNow}
                    onClick={handleManualPollNow}
                  >
                    {pollingNow ? (
                      <Loader2 className="h-4 w-4 animate-spin" />
                    ) : (
                      <RefreshCw className="h-4 w-4" />
                    )}
                    {pollingNow
                      ? t('accounts.kilo.dialog.checking')
                      : t('accounts.kilo.dialog.pollNow')}
                  </Button>
                )}
                <Button type="button" variant="outline" onClick={handleClose}>
                  {t('common.cancel')}
                </Button>
              </div>
            </div>
          </>
        )}

        {step === 'preview' && previewResult !== null && (
          <div className="space-y-4" data-kilo-preview>
            <div className="rounded-2xl border border-emerald-300/70 bg-emerald-50/70 p-3 text-xs text-emerald-950 dark:border-emerald-500/40 dark:bg-emerald-950/40 dark:text-emerald-100">
              <p className="flex items-center gap-1.5 font-semibold">
                <CheckCircle2 className="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
                {t('accounts.kilo.dialog.previewTitle')}
              </p>
              <p className="mt-1 leading-5 opacity-90">{t('accounts.kilo.dialog.previewSubtitle')}</p>
            </div>

            {/* Refresh Token 醒目展示 + 一键复制 */}
            <div className="space-y-1.5 rounded-2xl border border-border bg-muted/30 p-3">
              <div className="flex items-center justify-between gap-2">
                <span className="text-xs font-semibold text-foreground">
                  {t('accounts.kilo.dialog.previewRtLabel')}
                </span>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  data-kilo-copy-rt
                  onClick={() => handleCopy(previewResult.credentials.refresh_token, 'rt')}
                >
                  {copiedField === 'rt' ? (
                    <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {copiedField === 'rt'
                    ? t('accounts.kilo.dialog.copied')
                    : t('accounts.kilo.dialog.copyRt')}
                </Button>
              </div>
              <pre
                data-kilo-preview-rt
                className="max-h-24 overflow-auto whitespace-pre-wrap break-all rounded-xl border bg-background/80 p-2.5 font-mono text-xs select-all text-foreground"
              >
                {previewResult.credentials.refresh_token}
              </pre>
            </div>

            {/* 成对 ES256 DPoP 私钥展示 + 一键复制 */}
            <div className="space-y-1.5 rounded-2xl border border-border bg-muted/30 p-3">
              <div className="flex items-center justify-between gap-2">
                <span className="text-xs font-semibold text-foreground">
                  {t('accounts.kilo.dialog.previewDpopLabel')}
                </span>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  data-kilo-copy-dpop
                  onClick={() => handleCopy(previewResult.credentials.dpop_key, 'dpop')}
                >
                  {copiedField === 'dpop' ? (
                    <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {copiedField === 'dpop'
                    ? t('accounts.kilo.dialog.copied')
                    : t('accounts.kilo.dialog.copyDpop')}
                </Button>
              </div>
              <pre
                data-kilo-preview-dpop
                className="max-h-24 overflow-auto whitespace-pre-wrap break-all rounded-xl border bg-background/80 p-2.5 font-mono text-xs select-all text-foreground"
              >
                {previewResult.credentials.dpop_key}
              </pre>
              <p className="text-[11px] text-muted-foreground">
                {t('accounts.kilo.dialog.previewDpopHint')}
              </p>
            </div>

            {/* 账号与 BYOK 摘要 */}
            <div className="grid grid-cols-1 gap-1.5 rounded-2xl border border-border bg-muted/20 p-3 text-xs sm:grid-cols-2">
              {previewResult.credentials.email && (
                <div>
                  <span className="text-muted-foreground">
                    {t('accounts.kilo.dialog.approvedEmail')}:{' '}
                  </span>
                  <span className="break-all font-mono text-foreground">
                    {previewResult.credentials.email}
                  </span>
                </div>
              )}
              <div className="flex flex-wrap items-center gap-1.5">
                <span className="text-muted-foreground">
                  {t('accounts.kilo.dialog.approvedByokCount')}:
                </span>
                <Badge variant={previewResult.byok_model_count > 0 ? 'success' : 'warning'}>
                  {previewResult.byok_model_count}
                </Badge>
                {previewResult.byok_model_count > 0 && (
                  <Badge variant={previewResult.has_gpt_6_3_astra ? 'success' : 'warning'}>
                    {t(
                      previewResult.has_gpt_6_3_astra
                        ? 'accounts.kilo.dialog.approvedAstraYes'
                        : 'accounts.kilo.dialog.approvedAstraNo',
                    )}
                  </Badge>
                )}
              </div>
              {(previewResult.proxy ?? previewResult.egress) && (
                <div className="sm:col-span-2">
                  <span className="text-muted-foreground">
                    {t('accounts.kilo.dialog.egressUsed')}:{' '}
                  </span>
                  <code className="break-all font-mono text-foreground">
                    {previewResult.proxy ?? previewResult.egress}
                  </code>
                </div>
              )}
            </div>

            {/* 完整凭据 JSON 折叠区 + 一键复制 */}
            <div className="space-y-1.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <button
                  type="button"
                  data-kilo-toggle-json
                  onClick={() => setJsonExpanded((prev) => !prev)}
                  className="inline-flex items-center gap-1 rounded text-xs font-medium text-muted-foreground transition-colors hover:text-foreground"
                >
                  <ChevronRight
                    className={cn('h-3.5 w-3.5 transition-transform', jsonExpanded && 'rotate-90')}
                  />
                  {t('accounts.kilo.dialog.toggleJson')}
                </button>
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  data-kilo-copy-json
                  onClick={() => handleCopy(previewJsonText, 'json')}
                >
                  {copiedField === 'json' ? (
                    <CheckCircle2 className="h-3.5 w-3.5 text-success" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {copiedField === 'json'
                    ? t('accounts.kilo.dialog.copied')
                    : t('accounts.kilo.dialog.copyJson')}
                </Button>
              </div>
              {jsonExpanded && (
                <pre
                  data-kilo-preview-json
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
                  {t('accounts.kilo.dialog.commitSectionTitle')}
                </p>
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                  <div className="space-y-1 sm:col-span-2">
                    <label
                      htmlFor="kilo-commit-account-id"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.field.id')}
                    </label>
                    <input
                      id="kilo-commit-account-id"
                      data-kilo-commit-account-id
                      value={commitAccountId}
                      onChange={(event) => setCommitAccountId(event.target.value)}
                      placeholder={t('accounts.kilo.dialog.idPlaceholder')}
                      spellCheck={false}
                      autoComplete="off"
                      className={`${inputClass} font-mono`}
                    />
                  </div>
                  <div className="space-y-1">
                    <label
                      htmlFor="kilo-commit-concurrency"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.field.concurrency')}
                    </label>
                    <input
                      id="kilo-commit-concurrency"
                      type="number"
                      min={1}
                      max={64}
                      step={1}
                      value={commitConcurrency}
                      onChange={(event) => setCommitConcurrency(event.target.value)}
                      className={inputClass}
                    />
                  </div>
                </div>
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div className="space-y-1">
                    <label
                      htmlFor="kilo-commit-group"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.field.group')}
                    </label>
                    <Select
                      id="kilo-commit-group"
                      data-kilo-commit-group
                      value={commitGroup}
                      onChange={(event) => setCommitGroup(event.target.value)}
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
                  <div className="space-y-1">
                    <label
                      htmlFor="kilo-commit-priority"
                      className="text-xs font-medium text-muted-foreground"
                    >
                      {t('accounts.field.priority')}
                    </label>
                    <input
                      id="kilo-commit-priority"
                      data-kilo-commit-priority
                      inputMode="numeric"
                      value={commitPriority}
                      onChange={(event) => setCommitPriority(event.target.value)}
                      className={inputClass}
                    />
                  </div>
                </div>
                {previewResult.egress_from_pool && (
                  <p className="text-xs text-muted-foreground">
                    {t('accounts.kilo.dialog.discardReleaseHint')}
                  </p>
                )}
              </div>
            ) : (
              <div
                role="alert"
                data-kilo-commit-blocked
                className="flex items-start gap-2 rounded-2xl border border-amber-300/80 bg-amber-50/80 p-3 text-xs text-amber-950 dark:border-amber-500/40 dark:bg-amber-950/40 dark:text-amber-100"
              >
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
                <span>{previewResult.commit_block_reason}</span>
              </div>
            )}

            {error !== null && <p className="text-sm text-destructive">{error}</p>}

            <div className="flex justify-between gap-2 pt-1">
              <Button
                type="button"
                variant="ghost"
                data-kilo-discard-btn
                disabled={commitMutation.isPending}
                onClick={handleClose}
              >
                {previewResult.can_commit
                  ? t('accounts.kilo.dialog.discardClose')
                  : t('accounts.kilo.dialog.doneClose')}
              </Button>
              {previewResult.can_commit && (
                <Button
                  type="button"
                  data-kilo-commit-btn
                  disabled={commitMutation.isPending}
                  onClick={handleCommit}
                >
                  {commitMutation.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
                  {commitMutation.isPending
                    ? t('accounts.kilo.dialog.committing')
                    : t('accounts.kilo.dialog.commitSubmit')}
                </Button>
              )}
            </div>
          </div>
        )}

        {step === 'approved' && approved !== null && (
          <>
            <div
              data-kilo-approved-summary
              className="space-y-3 rounded-2xl border border-emerald-300/60 bg-emerald-50/70 p-4 text-xs dark:border-emerald-500/30 dark:bg-emerald-950/30"
            >
              <p className="flex items-center gap-2 text-sm font-semibold text-emerald-900 dark:text-emerald-200">
                <CheckCircle2 className="h-4 w-4 shrink-0 text-success" />
                {t(
                  approved.reauth
                    ? 'accounts.kilo.dialog.reauthApprovedTitle'
                    : 'accounts.kilo.dialog.approvedTitle',
                )}
              </p>
              <dl className="space-y-1.5">
                <div className="flex justify-between gap-2">
                  <dt className="text-muted-foreground">{t('accounts.kilo.dialog.approvedAccount')}</dt>
                  <dd className="font-mono font-medium text-foreground">{approved.account.account_id}</dd>
                </div>
                {approved.account.kilo_email && (
                  <div className="flex justify-between gap-2">
                    <dt className="text-muted-foreground">{t('accounts.kilo.dialog.approvedEmail')}</dt>
                    <dd className="font-mono text-foreground">{approved.account.kilo_email}</dd>
                  </div>
                )}
                <div className="flex items-center justify-between gap-2">
                  <dt className="text-muted-foreground">{t('accounts.kilo.dialog.approvedByokCount')}</dt>
                  <dd className="flex items-center gap-1.5">
                    <Badge variant="success">{approved.byok_model_count}</Badge>
                    <Badge variant={approved.has_gpt_6_3_astra ? 'success' : 'warning'}>
                      {t(
                        approved.has_gpt_6_3_astra
                          ? 'accounts.kilo.dialog.approvedAstraYes'
                          : 'accounts.kilo.dialog.approvedAstraNo',
                      )}
                    </Badge>
                  </dd>
                </div>
              </dl>
              {approved.byok_models.length > 0 && (
                <div className="flex flex-wrap gap-1 pt-1">
                  {approved.byok_models.slice(0, 12).map((model) => (
                    <Badge key={model} variant="muted" className="font-mono text-[11px]">
                      {model}
                    </Badge>
                  ))}
                </div>
              )}
            </div>

            <div className="flex justify-end pt-1">
              <Button type="button" onClick={handleClose}>
                {t('accounts.kilo.dialog.doneClose')}
              </Button>
            </div>
          </>
        )}
      </div>
    </Modal>
  )
}
