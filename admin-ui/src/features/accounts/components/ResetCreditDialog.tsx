import { useEffect } from 'react'

import { Button } from '@/components/ui/button'
import { ErrorNote } from '@/components/ui/error-note'
import { Modal } from '@/components/ui/modal'
import { useI18n, type I18nKey } from '@/lib/i18n'

import { useConsumeResetCredit } from '../hooks'
import type { AccountQuota, AccountRow } from '../types'

interface ResetCreditDialogProps {
  open: boolean
  row: AccountRow | null
  /** 当前配额快照（来自 runtime）；用来展示剩余张数与当前窗口用量。 */
  current: AccountQuota | null | undefined
  onClose: () => void
}

/**
 * 每个账号「还没拿到确定结果」的幂等键。同一次确认失败/超时后再点，必须复用它：
 * 上游可能已经扣了卡只是响应丢了，复用同一个键会得到 already_redeemed，而不是再扣一张。
 *
 * **发出前先落 localStorage**（Kimi 复审 High-1）：整页刷新、浏览器崩溃重开后仍能取回同一个键。
 * 只有拿到并校验过确定结果（`ok:true` + 结果码）才清掉。存储不可用（隐私模式等）时退回内存。
 */
const STORAGE_KEY = 'caio.pendingRedeemIds'
/**
 * 本页副本:写存储失败(配额满/隐私策略)时,本页内仍以它为准,不会回读到旧值丢掉新键
 * (Kimi 三审 High-1)。每次读都与 localStorage **合并**(按账号,存储里有的优先),
 * 所以别的标签页留下的待定键本页会直接沿用;写也按账号增删,不整份覆盖(Kimi 四审)。
 * 两个标签页在同一瞬间首次点击仍可能各生成一个键 —— 那一层由 worker 的同号用卡互斥(409)兜住。
 */
let pendingCache: Record<string, string> = {}

function readStorage(): Record<string, string> | null {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY)
    const parsed: unknown = raw ? JSON.parse(raw) : {}
    return parsed && typeof parsed === 'object' ? (parsed as Record<string, string>) : {}
  } catch {
    return null
  }
}

function writeStorage(map: Record<string, string>) {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(map))
  } catch {
    // 存储不可用:本页副本已更新,本页内仍能复用同一个键
  }
}

function loadPending(): Record<string, string> {
  pendingCache = { ...pendingCache, ...(readStorage() ?? {}) }
  return pendingCache
}

/** 该号是否有一笔「结果未知」的待定用卡。 */
export function pendingRedeemIdOf(accountId: string): string | undefined {
  return loadPending()[accountId]
}

function redeemIdFor(accountId: string): string {
  const existing = loadPending()[accountId]
  if (existing) return existing
  const id = crypto.randomUUID()
  pendingCache = { ...pendingCache, [accountId]: id }
  writeStorage({ ...(readStorage() ?? {}), [accountId]: id })
  return id
}

/** 只清掉**本次用过的那个键**:别的标签页若已给该号换了新的待定键,不能顺手抹掉。 */
function clearRedeemId(accountId: string, usedId: string) {
  if (pendingCache[accountId] === usedId) {
    const { [accountId]: _mine, ...restCache } = pendingCache
    pendingCache = restCache
  }
  const stored = readStorage()
  if (stored && stored[accountId] === usedId) {
    const { [accountId]: _stored, ...rest } = stored
    writeStorage(rest)
  }
}

/** 确定结果才算数:`ok:true` 且带非空结果码(畸形 2xx 当结果未知,保留幂等键)。 */
export function isDefiniteResetResult(r: unknown): boolean {
  if (!r || typeof r !== 'object') return false
  const v = r as { ok?: unknown; code?: unknown }
  return v.ok === true && typeof v.code === 'string' && v.code !== ''
}

/** 测试用：清空待定幂等键（页内副本与存储）。 */
export function __resetPendingRedeemIds() {
  pendingCache = {}
  writeStorage({})
}

/** 测试用：丢掉页内副本，模拟整页刷新 / 另一个标签页（只剩存储）。 */
export function __dropPendingCacheForTest() {
  pendingCache = {}
}

/** 上游结果码 → 文案键；未知码原样显示。 */
const CODE_KEYS: Record<string, I18nKey> = {
  reset: 'accounts.resetCredit.code.reset',
  nothing_to_reset: 'accounts.resetCredit.code.nothingToReset',
  no_credit: 'accounts.resetCredit.code.noCredit',
  already_redeemed: 'accounts.resetCredit.code.alreadyRedeemed',
}

/**
 * 使用重置卡（Codex）确认弹窗。
 *
 * ⚠️ 不可逆：一张卡清空该号的 5h/周窗口，用掉就没了。所以必须单独弹窗写清后果，
 * 并在结果里如实显示上游返回码（例如窗口本来没用满时上游回 nothing_to_reset）。
 */
export function ResetCreditDialog({ open, row, current, onClose }: ResetCreditDialogProps) {
  const { t } = useI18n()
  const consume = useConsumeResetCredit()

  useEffect(() => {
    // 请求还在途时重开不能 reset：那会让人以为上次已取消、再确认一次。
    if (!open || consume.isPending) return
    consume.reset()
    // consume 每次渲染都是新对象，不入依赖。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, row?.account_id])

  // 在途时拦住所有关闭路径（Esc / 遮罩 / 右上角 X / 底部按钮）。
  const guardedClose = () => {
    if (!consume.isPending) onClose()
  }
  const submit = () => {
    if (!row) return
    const accountId = row.account_id
    const redeemRequestId = redeemIdFor(accountId)
    consume.mutate(
      { id: accountId, redeemRequestId },
      {
        onSuccess: (r) => {
          if (isDefiniteResetResult(r)) clearRedeemId(accountId, redeemRequestId)
        },
      },
    )
  }

  const credits = current?.reset_credits ?? null
  // 上次用卡结果未知(含刷新页面前的那次):提示并让确认按钮复用原请求号。
  const hasPending = open && row ? pendingRedeemIdOf(row.account_id) !== undefined : false
  const windows = current?.windows ?? []
  const result = consume.data

  return (
    <Modal
      open={open}
      onClose={guardedClose}
      title={`${t('accounts.resetCredit.title')} · ${row?.account_id ?? ''}`}
      className="max-w-md"
    >
      <div className="mt-3 rounded-lg bg-muted/50 px-3 py-2 text-sm tabular-nums">
        <div>
          {t('accounts.resetCredit.remaining')}{' '}
          <span className="font-medium">{credits ?? '—'}</span>
        </div>
        {windows.map((w) => (
          <div key={w.label} className="text-muted-foreground">
            {w.label} {t('table.windowUsed')} {Math.round(w.percent_used)}%
          </div>
        ))}
      </div>

      <p className="mt-3 text-xs text-muted-foreground">{t('accounts.resetCredit.warning')}</p>
      {hasPending && !consume.isError && !result && (
        <p className="mt-2 text-xs text-warning">{t('accounts.resetCredit.unknownHint')}</p>
      )}

      {consume.isError && (
        <div className="mt-3 space-y-1">
          <ErrorNote error={consume.error} />
          <p className="text-xs text-muted-foreground">{t('accounts.resetCredit.unknownHint')}</p>
        </div>
      )}
      {result && (
        <div className="mt-3 rounded-lg border border-black/10 px-3 py-2 text-sm dark:border-white/10">
          {CODE_KEYS[result.code] ? t(CODE_KEYS[result.code]) : result.code}
          {result.windows_reset > 0 && (
            <span className="text-muted-foreground">
              {' · '}
              {t('accounts.resetCredit.windowsReset', { n: result.windows_reset })}
            </span>
          )}
          {result.quota?.reset_credits != null && (
            <div className="text-muted-foreground">
              {t('accounts.resetCredit.remaining')} {result.quota.reset_credits}
            </div>
          )}
        </div>
      )}

      <div className="mt-5 flex items-center justify-end gap-2">
        <Button variant="ghost" size="sm" onClick={guardedClose} disabled={consume.isPending}>
          {result ? t('common.close') : t('common.cancel')}
        </Button>
        {!result && (
          <Button
            size="sm"
            variant="destructive"
            disabled={consume.isPending || !row || (credits === 0 && !hasPending)}
            onClick={submit}
          >
            {consume.isPending ? t('accounts.resetCredit.using') : t('accounts.resetCredit.confirm')}
          </Button>
        )}
      </div>
    </Modal>
  )
}
