// @vitest-environment happy-dom
import { act, useState } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { I18nProvider, useI18n } from '@/lib/i18n'
import { redeemAccountResetCard } from './api'
import { QuotaProgress, QuotaWindows, ResetCardDetails } from './components/QuotaDetails'
import { ResetCardPopover } from './components/ResetCardPopover'
import { formatQuotaTime, pendingResetCardAttempt } from './quota'
import type { ResetCards } from './types'

vi.mock('./api', async (original) => ({ ...await original<typeof import('./api')>(), redeemAccountResetCard: vi.fn() }))
Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })
let root: Root
let host: HTMLDivElement
let client: QueryClient
const redeem = vi.mocked(redeemAccountResetCard)
const cardData: ResetCards = { eligible: true, ineligible_reason: null, next_grant_id: 'gift',
  checked_at: 100, grants: [{ id: 'gift', clears: ['five_hour'], label: 'Gift', resets_left: 2,
    starts_at: null, expires_at: null, paused: false, usable_now: true }] }

function Harness({ cards = cardData }: { cards?: ResetCards | null }) {
  const [anchor, setAnchor] = useState<HTMLButtonElement | null>(null)
  return <>
    <ResetCardDetails cards={cards} pendingAttempt={pendingResetCardAttempt('demo') !== null} onUse={setAnchor} />
    {anchor && <ResetCardPopover accountId="demo" anchor={anchor} cards={cards} onClose={() => setAnchor(null)} />}
  </>
}

async function renderCards(cards: ResetCards | null = cardData) {
  await act(async () => { root.render(<QueryClientProvider client={client}><I18nProvider><Harness cards={cards} /></I18nProvider></QueryClientProvider>) })
}

function LanguageSwitch() {
  const { setLang } = useI18n()
  return <button onClick={() => setLang('en')}>English</button>
}

beforeEach(async () => {
  sessionStorage.clear()
  localStorage.clear()
  redeem.mockReset()
  host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
  client = new QueryClient({ defaultOptions: { mutations: { retry: false } } })
  await renderCards()
})

afterEach(async () => {
  await act(async () => root.unmount())
  host.remove()
  client.clear()
  vi.restoreAllMocks()
})

async function click(text: string) {
  const panel = document.querySelector('[data-reset-card-popover]')
  const button = [...(panel ?? document.body).querySelectorAll('button')].find((b) => b.textContent === text)
    ?? [...document.querySelectorAll('button')].find((b) => b.textContent === text)
  expect(button, text).toBeDefined()
  await act(async () => { button!.click() })
}

describe('重置卡的明确确认', () => {
  it('两张可用卡必须先选择，可选第二张并只提交其 campaign 标识', async () => {
    const expiry = Math.floor(Date.now() / 1000) + 86400
    await renderCards({ ...cardData, grants: [cardData.grants[0], { ...cardData.grants[0],
      id: 'second-campaign', label: 'Fable launch reset', clears: ['seven_day_fable'], expires_at: expiry }] })
    redeem.mockResolvedValue({ account_id: 'demo', result: 'reset' })
    await click('使用重置卡')
    const choices = [...document.querySelectorAll<HTMLInputElement>('[data-reset-card-popover] input[type="radio"]')]
    expect(choices).toHaveLength(2)
    expect(choices.every((input) => !input.checked)).toBe(true)
    const confirm = [...document.querySelectorAll<HTMLButtonElement>('[data-reset-card-popover] button')]
      .find((button) => button.textContent === '确认使用 1 次')!
    expect(confirm.disabled).toBe(true)
    await act(async () => confirm.click())
    expect(redeem).not.toHaveBeenCalled()
    const second = choices.find((input) => input.value === 'second-campaign')!
    expect(second.closest('label')?.textContent).toContain('Fable 重置卡')
    expect(second.closest('label')?.textContent).toContain(formatQuotaTime(expiry, 'zh'))
    expect(second.closest('label')?.textContent).toContain('Fable 周用量')
    await act(async () => second.click())
    expect(second.checked).toBe(true)
    expect(redeem).not.toHaveBeenCalled()
    expect(pendingResetCardAttempt('demo')).toBeNull()
    await click('确认使用 1 次')
    await act(async () => { await vi.waitFor(() => expect(redeem).toHaveBeenCalledTimes(1)) })
    expect(redeem.mock.calls[0][1].grant_id).toBe('second-campaign')
    expect(document.querySelector('[role="dialog"]')).toBeNull()
  })

  it('单张可用卡不依赖 next_grant_id，仍只需打开并确认', async () => {
    await renderCards({ ...cardData, next_grant_id: null })
    redeem.mockResolvedValue({ account_id: 'demo', result: 'reset' })
    await click('使用重置卡')
    expect(document.querySelector<HTMLInputElement>('input[type="radio"]')?.checked).toBe(true)
    expect(redeem).not.toHaveBeenCalled()
    await click('确认使用 1 次')
    await act(async () => { await vi.waitFor(() => expect(redeem).toHaveBeenCalledTimes(1)) })
    expect(redeem.mock.calls[0][1].grant_id).toBe('gift')
  })

  it('暂停、未开始、暂不可用、空标识、已过期和已用完的卡都不能选择', async () => {
    const now = Math.floor(Date.now() / 1000)
    await renderCards({ ...cardData, grants: [cardData.grants[0],
      { ...cardData.grants[0], id: 'paused', paused: true },
      { ...cardData.grants[0], id: 'future', starts_at: now + 3600 },
      { ...cardData.grants[0], id: 'conditional', usable_now: false },
      { ...cardData.grants[0], id: '' },
      { ...cardData.grants[0], id: 'expired', expires_at: now },
      { ...cardData.grants[0], id: 'spent', resets_left: 0 },
    ] })
    await click('使用重置卡')
    for (const value of ['paused', 'future', 'conditional', '']) {
      const choice = document.querySelector<HTMLInputElement>(`[data-reset-card-popover] input[value="${value}"]`)!
      expect(choice.disabled).toBe(true)
      await act(async () => choice.click())
      expect(choice.checked).toBe(false)
    }
    expect(document.querySelector('input[value="expired"]')).toBeNull()
    expect(document.querySelector('input[value="spent"]')).toBeNull()
    expect(document.querySelector<HTMLInputElement>('input[value="gift"]')?.checked).toBe(true)
    expect(redeem).not.toHaveBeenCalled()
  })

  it.each(['disappeared', 'paused', 'conditional', 'future', 'expired', 'spent', 'ineligible', 'offline'])(
    '刷新后所选卡 %s，不自动替换成其他卡或发送请求', async (state) => {
      const second = { ...cardData.grants[0], id: 'second-campaign' }
      const cards = { ...cardData, grants: [cardData.grants[0], second] }
      await renderCards(cards)
      await click('使用重置卡')
      await act(async () => document.querySelector<HTMLInputElement>('input[value="second-campaign"]')!.click())
      const now = Math.floor(Date.now() / 1000)
      await renderCards(state === 'offline' ? null : { ...cards,
        eligible: state !== 'ineligible',
        grants: state === 'disappeared' ? [cardData.grants[0]] : [cardData.grants[0], { ...second,
          paused: state === 'paused', usable_now: state !== 'conditional',
          starts_at: state === 'future' ? now + 3600 : null,
          expires_at: state === 'expired' ? now : null, resets_left: state === 'spent' ? 0 : 1,
        }],
      })
      expect([...document.querySelectorAll<HTMLInputElement>('input[type="radio"]')].some((input) => input.checked)).toBe(false)
      const confirm = [...document.querySelectorAll<HTMLButtonElement>('[data-reset-card-popover] button')]
        .find((button) => button.textContent === '确认使用 1 次')!
      expect(confirm.disabled).toBe(true)
      await act(async () => confirm.click())
      expect(redeem).not.toHaveBeenCalled()
      expect(pendingResetCardAttempt('demo')).toBeNull()
    },
  )

  it('确认时重新检查到期时间，不使用气泡打开时仍可用的过期卡', async () => {
    const now = Date.now()
    await renderCards({ ...cardData, grants: [{ ...cardData.grants[0], expires_at: Math.floor(now / 1000) + 1 }] })
    await click('使用重置卡')
    vi.spyOn(Date, 'now').mockReturnValue(now + 2000)
    await click('确认使用 1 次')
    expect(redeem).not.toHaveBeenCalled()
    expect(pendingResetCardAttempt('demo')).toBeNull()
  })

  it('刷新只改变顺序或推荐卡时，已选 campaign 保持不变', async () => {
    const second = { ...cardData.grants[0], id: 'second-campaign' }
    await renderCards({ ...cardData, grants: [cardData.grants[0], second] })
    redeem.mockResolvedValue({ account_id: 'demo', result: 'reset' })
    await click('使用重置卡')
    await act(async () => document.querySelector<HTMLInputElement>('input[value="second-campaign"]')!.click())
    await renderCards({ ...cardData, next_grant_id: null, grants: [second, cardData.grants[0]] })
    expect(document.querySelector<HTMLInputElement>('input[value="second-campaign"]')?.checked).toBe(true)
    expect(document.querySelector<HTMLInputElement>('input[value="gift"]')?.checked).toBe(false)
    expect(redeem).not.toHaveBeenCalled()
    await click('确认使用 1 次')
    await act(async () => { await vi.waitFor(() => expect(redeem).toHaveBeenCalledTimes(1)) })
    expect(redeem.mock.calls[0][1].grant_id).toBe('second-campaign')
  })

  it('刷新后原卡消失，可重新明确选择剩余卡再确认', async () => {
    await renderCards({ ...cardData, grants: [cardData.grants[0], { ...cardData.grants[0], id: 'second-campaign' }] })
    redeem.mockResolvedValue({ account_id: 'demo', result: 'reset' })
    await click('使用重置卡')
    await act(async () => document.querySelector<HTMLInputElement>('input[value="second-campaign"]')!.click())
    await renderCards(cardData)
    const first = document.querySelector<HTMLInputElement>('input[value="gift"]')!
    expect(first.checked).toBe(false)
    await act(async () => first.click())
    expect(first.checked).toBe(true)
    expect(redeem).not.toHaveBeenCalled()
    await click('确认使用 1 次')
    await act(async () => { await vi.waitFor(() => expect(redeem).toHaveBeenCalledTimes(1)) })
    expect(redeem.mock.calls[0][1].grant_id).toBe('gift')
  })

  it('打开按钮旁气泡或取消都不会发兑换请求；确认后发送一次并显示结果', async () => {
    redeem.mockResolvedValue({ account_id: 'demo', result: 'reset' })
    expect(redeem).not.toHaveBeenCalled()
    await click('使用重置卡')
    const panel = document.querySelector('[data-reset-card-popover]')!
    expect(panel.textContent).toContain('将消耗 1 次')
    expect(panel.textContent).toContain('demo')
    expect(panel.textContent).toContain('全部 5 小时用量')
    expect(panel.classList.contains('bg-popover')).toBe(true)
    expect(panel.firstElementChild?.classList.contains('bg-popover')).toBe(true)
    expect(panel.lastElementChild?.classList.contains('bg-popover')).toBe(true)
    expect(panel.classList.contains('bg-card')).toBe(false)
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    expect(document.querySelector('[aria-modal="true"]')).toBeNull()
    expect(host.querySelector('button')?.getAttribute('aria-expanded')).toBe('true')
    expect(redeem).not.toHaveBeenCalled()
    await click('取消')
    expect(document.querySelector('[data-reset-card-popover]')).toBeNull()
    expect(redeem).not.toHaveBeenCalled()
    await click('使用重置卡')
    await click('确认使用 1 次')
    await act(async () => { await vi.waitFor(() => expect(redeem).toHaveBeenCalledTimes(1)) })
    expect(redeem.mock.calls[0][0]).toBe('demo')
    expect(redeem.mock.calls[0][1].grant_id).toBe('gift')
    expect(redeem.mock.calls[0][1].request_id).toMatch(/^[a-z0-9-]+$/)
    await act(async () => { await vi.waitFor(() => expect(document.querySelector('[data-reset-card-popover]')?.textContent).toContain('重置成功')) })
    expect(pendingResetCardAttempt('demo')).toBeNull()
  })

  it('未确认结果不自动重试，关闭气泡再开仍使用同一幂等键', async () => {
    redeem.mockResolvedValueOnce({ account_id: 'demo', result: 'unconfirmed' })
      .mockResolvedValueOnce({ account_id: 'demo', result: 'reset' })
    await click('使用重置卡')
    await click('确认使用 1 次')
    await act(async () => { await vi.waitFor(() => expect(document.querySelector('[data-reset-card-popover]')?.textContent).toContain('尚未确认兑换结果')) })
    const first = redeem.mock.calls[0][1]
    expect(redeem).toHaveBeenCalledTimes(1)
    expect(pendingResetCardAttempt('demo')).toEqual(first)
    await click('取消')
    await click('确认原兑换结果')
    expect(redeem).toHaveBeenCalledTimes(1)
    const confirm = [...document.querySelectorAll('[data-reset-card-popover] button')].find((b) => b.textContent === '确认原兑换结果') as HTMLButtonElement
    await act(async () => confirm.click())
    await act(async () => { await vi.waitFor(() => expect(redeem).toHaveBeenCalledTimes(2)) })
    expect(redeem.mock.calls[1][1]).toEqual(first)
  })

  it('第二张卡兑换结果未知后即使该卡消失，也只能确认原卡原请求，不能改换第一张重放', async () => {
    await renderCards({ ...cardData, grants: [cardData.grants[0], { ...cardData.grants[0], id: 'second-campaign' }] })
    redeem.mockResolvedValueOnce({ account_id: 'demo', result: 'unconfirmed' })
      .mockResolvedValueOnce({ account_id: 'demo', result: 'reset' })
    await click('使用重置卡')
    await act(async () => document.querySelector<HTMLInputElement>('input[value="second-campaign"]')!.click())
    await click('确认使用 1 次')
    await act(async () => { await vi.waitFor(() => expect(document.querySelector('[data-reset-card-popover]')?.textContent).toContain('尚未确认兑换结果')) })
    const original = redeem.mock.calls[0][1]
    expect(original.grant_id).toBe('second-campaign')
    await renderCards(cardData)
    expect(document.querySelector('[data-reset-card-popover] input[type="radio"]')).toBeNull()
    expect(document.querySelector('[data-reset-card-popover]')?.textContent).toContain('second-campaign')
    expect(redeem).toHaveBeenCalledTimes(1)
    await click('取消')
    await click('确认原兑换结果')
    expect(document.querySelector('[data-reset-card-popover] input[type="radio"]')).toBeNull()
    expect(pendingResetCardAttempt('demo')).toEqual(original)
    expect(redeem).toHaveBeenCalledTimes(1)
    await click('确认原兑换结果')
    await act(async () => { await vi.waitFor(() => expect(redeem).toHaveBeenCalledTimes(2)) })
    expect(redeem.mock.calls[1][1]).toEqual(original)
  })

  it('确认提交期间重复点击不会重复调用', async () => {
    let finish!: (value: { account_id: string; result: string }) => void
    redeem.mockImplementation(() => new Promise((resolve) => { finish = resolve }))
    await click('使用重置卡')
    const confirm = [...document.querySelectorAll<HTMLButtonElement>('[data-reset-card-popover] button')]
      .find((button) => button.textContent === '确认使用 1 次')!
    await act(async () => { confirm.click(); confirm.click() })
    expect(redeem).toHaveBeenCalledTimes(1)
    expect(document.querySelector('[data-reset-card-popover] input[type="radio"]')).toBeNull()
    await act(async () => finish({ account_id: 'demo', result: 'reset' }))
  })

  it('点击气泡外部或按 Escape 关闭，不发兑换请求', async () => {
    await click('使用重置卡')
    await act(async () => document.body.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true })))
    expect(document.querySelector('[data-reset-card-popover]')).toBeNull()
    await click('使用重置卡')
    await act(async () => document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })))
    expect(document.querySelector('[data-reset-card-popover]')).toBeNull()
    expect(host.querySelector('button')?.getAttribute('aria-expanded')).toBe('false')
    expect(redeem).not.toHaveBeenCalled()
  })

  it('确认气泡只列短卡名和可读范围，不重复规则或暴露技术字段', async () => {
    const original = cardData.grants[0]
    cardData.grants[0] = { ...original, label: 'Fable launch reset', clears: ['five_hour', 'seven_day_overage_included', 'seven_day_fable'] }
    try {
      await click('使用重置卡')
      const panel = document.querySelector('[data-reset-card-popover]')!
      expect(panel.textContent).toContain('Fable 重置卡')
      expect(panel.textContent).toContain('全部 5 小时用量')
      expect(panel.textContent).toContain('Fable 周用量')
      expect(panel.textContent).not.toContain('Fable launch reset')
      expect(panel.textContent).not.toContain('seven_day')
      expect(panel.textContent).not.toContain('不会提高')
      expect(redeem).not.toHaveBeenCalled()
    } finally {
      cardData.grants[0] = original
    }
  })
})

it('进度条按阈值变色、限制视觉宽度，超额百分比不被改成 100%', async () => {
  await act(async () => root.render(<I18nProvider>
    <QuotaProgress percent={25} label="5h" /><QuotaProgress percent={80} label="7d" />
    <QuotaProgress percent={105} label="overage" />
  </I18nProvider>))
  const bars = [...host.querySelectorAll('[role="progressbar"]')]
  expect(bars.map((b) => b.getAttribute('aria-valuenow'))).toEqual(['25', '80', '100'])
  expect(bars[0].firstElementChild?.getAttribute('class')).toContain('bg-emerald-500')
  expect(bars[1].firstElementChild?.getAttribute('class')).toContain('bg-amber-500')
  expect(bars[2].firstElementChild?.getAttribute('class')).toContain('bg-rose-500')
  expect(bars[2].getAttribute('aria-valuetext')).toContain('105%')
})

it('切换英文时短卡名和规则提示更新，表格仍无长段说明且百分比不变', async () => {
  await act(async () => root.render(<I18nProvider><LanguageSwitch />
    <QuotaWindows windows={[{ label: '7d Fable', percent_used: 84, reset_at: null }]} />
    <ResetCardDetails cards={{ ...cardData, grants: [{ ...cardData.grants[0],
      label: 'Fable launch reset', clears: ['five_hour', 'seven_day_fable'] }] }} />
  </I18nProvider>))
  expect(host.textContent).not.toContain('50%')
  expect(host.querySelector('[title*="50%"]')?.getAttribute('title')).toBe('Fable 最多占周总额度的 50%')
  await click('English')
  expect(host.textContent).not.toContain('50%')
  expect(host.textContent).toContain('Fable reset card · 2 resets')
  expect(host.querySelector('[title*="50%"]')?.getAttribute('title')).toBe('Fable can use up to 50% of the weekly allowance')
  expect(host.querySelector('[role="progressbar"]')?.getAttribute('aria-valuenow')).toBe('84')
  expect(host.querySelector('[role="progressbar"]')?.getAttribute('aria-label')).toBe('Fable weekly allowance')
})
