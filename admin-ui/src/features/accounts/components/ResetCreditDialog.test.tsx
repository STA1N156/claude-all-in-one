// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { AccountQuota, AccountRow } from '../types'
import {
  ResetCreditDialog,
  __dropPendingCacheForTest,
  __resetPendingRedeemIds,
  isDefiniteResetResult,
  pendingRedeemIdOf,
} from './ResetCreditDialog'

const consume = vi.fn()
vi.mock('../api', async (orig) => ({
  ...(await orig<typeof import('../api')>()),
  consumeAccountResetCredit: (...args: unknown[]) => consume(...args),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null
afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  consume.mockReset()
  __resetPendingRedeemIds()
})

const row: AccountRow = {
  account_id: 'codex-rc', group_name: 'CODEX', provider: 'codex', max_concurrency: 5,
  priority: 100, disabled: false, extra: {}, created_at: 1, groups: [],
}
const current: AccountQuota = {
  used: 0, limit: 0, remaining: 0, percent_used: 100, reset_credits: 2,
  windows: [{ label: '7d', percent_used: 100 }],
}

const tick = () => act(async () => { await new Promise((r) => setTimeout(r, 0)) })
const button = (text: string) =>
  Array.from(document.querySelectorAll('button')).find((b) => b.textContent === text)

function render(onClose = vi.fn(), quota: AccountQuota = current) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  const qc = new QueryClient({ defaultOptions: { mutations: { retry: false } } })
  act(() => root!.render(
    <QueryClientProvider client={qc}>
      <I18nProvider>
        <ResetCreditDialog open row={row} current={quota} onClose={onClose} />
      </I18nProvider>
    </QueryClientProvider>,
  ))
  return onClose
}

describe('ResetCreditDialog', () => {
  it('失败后重试复用同一个幂等键,拿到结果后下次换新键', async () => {
    consume.mockRejectedValueOnce(new Error('timeout'))
    render()
    expect(document.body.textContent).toContain('剩余重置卡 2')
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    const firstId = consume.mock.calls[0][1] as string
    expect(firstId).toMatch(/^[0-9a-f-]{36}$/)
    expect(document.body.textContent).toContain('复用同一个请求号')

    consume.mockResolvedValueOnce({ ok: true, account_id: 'codex-rc', code: 'already_redeemed', windows_reset: 0, quota: null })
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    expect(consume.mock.calls[1]).toEqual(['codex-rc', firstId])
    expect(document.body.textContent).toContain('这次请求已兑换过')

    // 拿到确定结果后,重新打开再用一次:必须是新键
    act(() => root!.unmount())
    root = null
    container?.remove()
    consume.mockResolvedValueOnce({ ok: true, account_id: 'codex-rc', code: 'reset', windows_reset: 1, quota: null })
    render()
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    expect(consume.mock.calls[2][1]).not.toBe(firstId)
  })

  it('整页刷新后(模块内存清空)仍复用 localStorage 里的同一个键', async () => {
    consume.mockRejectedValueOnce(new Error('timeout'))
    render()
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    const firstId = consume.mock.calls[0][1] as string
    // 模拟刷新:卸载组件、重置模块(内存 Map 丢失),localStorage 保留
    act(() => root!.unmount())
    root = null
    container?.remove()
    vi.resetModules()
    const fresh = await import('./ResetCreditDialog')
    expect(fresh.pendingRedeemIdOf('codex-rc')).toBe(firstId)
  })

  it('写存储失败、读存储正常时,同页两次提交仍用同一个键', async () => {
    const setItem = vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('QuotaExceeded')
    })
    try {
      consume.mockRejectedValueOnce(new Error('timeout'))
      render()
      await act(async () => { button('确认使用一张')!.click() })
      await tick()
      consume.mockRejectedValueOnce(new Error('timeout'))
      await act(async () => { button('确认使用一张')!.click() })
      await tick()
      expect(consume.mock.calls[1][1]).toBe(consume.mock.calls[0][1])
    } finally {
      setItem.mockRestore()
    }
  })

  it('页内副本丢失后从存储恢复同一个键', async () => {
    consume.mockRejectedValueOnce(new Error('timeout'))
    render()
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    const id = consume.mock.calls[0][1] as string
    __dropPendingCacheForTest()
    expect(pendingRedeemIdOf('codex-rc')).toBe(id)
  })

  it('另一个标签页留下的待定键会被沿用,且不被整份覆盖', async () => {
    window.localStorage.setItem('caio.pendingRedeemIds', JSON.stringify({ 'codex-rc': 'tab-a-key-123', other: 'other-key-1' }))
    __dropPendingCacheForTest()
    consume.mockRejectedValueOnce(new Error('timeout'))
    render()
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    expect(consume.mock.calls[0][1]).toBe('tab-a-key-123')
    const stored = JSON.parse(window.localStorage.getItem('caio.pendingRedeemIds')!)
    expect(stored.other).toBe('other-key-1')
  })

  it('清键只清本次用过的那个:别的标签页换了新键则保留', async () => {
    consume.mockImplementationOnce(async () => {
      window.localStorage.setItem('caio.pendingRedeemIds', JSON.stringify({ 'codex-rc': 'newer-key-999' }))
      return { ok: true, account_id: 'codex-rc', code: 'reset', windows_reset: 1, quota: null }
    })
    render()
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    expect(JSON.parse(window.localStorage.getItem('caio.pendingRedeemIds')!)['codex-rc']).toBe('newer-key-999')
  })

  it('畸形 2xx 不算确定结果,幂等键保留', async () => {
    expect(isDefiniteResetResult({})).toBe(false)
    consume.mockResolvedValueOnce({})
    render()
    await act(async () => { button('确认使用一张')!.click() })
    await tick()
    const id = consume.mock.calls[0][1] as string
    expect(pendingRedeemIdOf('codex-rc')).toBe(id)
  })

  it('剩余卡数为 0 但存在未确认的待定幂等键时仍允许重试确认', async () => {
    window.localStorage.setItem('caio.pendingRedeemIds', JSON.stringify({ 'codex-rc': 'pending-retry-key' }))
    __dropPendingCacheForTest()
    consume.mockResolvedValueOnce({
      ok: true,
      account_id: 'codex-rc',
      code: 'already_redeemed',
      windows_reset: 0,
      quota: { reset_credits: 0, windows: [] },
    })
    render(vi.fn(), { ...current, reset_credits: 0, windows: [] })
    const confirmBtn = button('确认使用一张')
    expect(confirmBtn).toBeTruthy()
    expect(confirmBtn!.disabled).toBe(false)
    await act(async () => { confirmBtn!.click() })
    await tick()
    expect(consume).toHaveBeenCalledWith('codex-rc', 'pending-retry-key')
    expect(pendingRedeemIdOf('codex-rc')).toBeUndefined()
  })

  it('请求在途时 Esc 不能关闭弹窗', async () => {
    let resolve: (v: unknown) => void = () => {}
    consume.mockReturnValueOnce(new Promise((r) => { resolve = r }))
    const onClose = render()
    await act(async () => { button('确认使用一张')!.click() })
    await tick() // 等 pending 状态渲染出来(Esc 监听随 onClose 重新绑定)
    expect(button('使用中…')).toBeTruthy()
    act(() => { window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' })) })
    expect(onClose).not.toHaveBeenCalled()
    await act(async () => { resolve({ ok: true, account_id: 'codex-rc', code: 'reset', windows_reset: 1, quota: null }) })
    await tick()
    act(() => { window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' })) })
    expect(onClose).toHaveBeenCalledTimes(1)
  })
})
