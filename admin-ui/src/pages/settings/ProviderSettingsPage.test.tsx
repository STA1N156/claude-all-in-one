// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { Link, MemoryRouter, Route, Routes } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import type { SystemSettings } from '@/features/settings/types'
import { I18nProvider } from '@/lib/i18n'

import ProviderSettingsPage from './ProviderSettingsPage'

const mocks = vi.hoisted(() => ({
  data: undefined as SystemSettings | undefined,
  mutate: vi.fn(),
}))

vi.mock('@/features/settings/hooks', () => ({
  useSettings: () => ({ data: mocks.data, isLoading: false, error: null }),
  useUpdateSettings: () => ({ mutate: mocks.mutate, isPending: false, isError: false, error: null }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

const settings = (values: Record<string, unknown>) => values as unknown as SystemSettings

function view() {
  return (
    <I18nProvider>
      <MemoryRouter initialEntries={['/settings/providers/agy']}>
        <Link to="/settings/general">离开渠道页</Link>
        <Routes>
          <Route path="/settings/providers/:id" element={<ProviderSettingsPage />} />
          <Route path="/settings/general" element={<p>通用设置页</p>} />
        </Routes>
      </MemoryRouter>
    </I18nProvider>
  )
}

function render() {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => root!.render(view()))
}

function editPrompt(value: string) {
  const textarea = container!.querySelector('textarea')!
  const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
  act(() => {
    setValue.call(textarea, value)
    textarea.dispatchEvent(new Event('input', { bubbles: true }))
  })
}

beforeEach(() => {
  mocks.data = settings({ agy_web_search: true, agy_prompt_rewrites: '' })
  mocks.mutate.mockReset()
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  vi.restoreAllMocks()
})

describe('渠道设置未保存草稿', () => {
  it('后台重新 GET 不覆盖正在编辑的草稿', () => {
    render()
    editPrompt('off')
    expect(container!.querySelector('textarea')!.value).toBe('off')

    mocks.data = settings({ agy_web_search: false, agy_prompt_rewrites: '[]' })
    act(() => root!.render(view()))
    expect(container!.querySelector('textarea')!.value).toBe('off')
    expect(container!.querySelector<HTMLInputElement>('input[type="checkbox"]')!.checked).toBe(true)
  })

  it('离开前确认，取消保留草稿，确认后正常导航', () => {
    render()
    editPrompt('off')
    const confirm = vi.fn().mockReturnValue(false)
    Object.defineProperty(window, 'confirm', { configurable: true, value: confirm })
    const link = container!.querySelector('a')!
    act(() => {
      link.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 }))
    })
    expect(confirm).toHaveBeenCalledTimes(1)
    expect(container!.querySelector('textarea')!.value).toBe('off')
    expect(container!.textContent).not.toContain('通用设置页')

    confirm.mockReturnValue(true)
    act(() => {
      link.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 }))
    })
    expect(confirm).toHaveBeenCalledTimes(2)
    expect(container!.textContent).toContain('通用设置页')
  })

  it('AGY 设置页渲染第三方通道总开关与默认额度优先级并提交改动', () => {
    mocks.data = settings({
      agy_third_party_enabled: true,
      agy_third_party_priority: 'third_party_first',
      agy_web_search: true,
    })
    render()

    expect(container!.textContent).toContain('第三方 Agent 通道总开关')
    expect(container!.textContent).toContain('默认额度优先级')
    expect(container!.textContent).toContain('新会话按主号分组优先级升序分层调度')
    expect(container!.textContent).toContain('保留原亲和账号')
    expect(container!.textContent).toContain('同优先级 / 同号内')

    const toggle = container!.querySelector<HTMLInputElement>('input[data-setting-key="agy_third_party_enabled"]')!
    expect(toggle).not.toBeNull()
    expect(toggle.getAttribute('role')).toBe('switch')
    expect(toggle.checked).toBe(true)

    const select = container!.querySelector<HTMLSelectElement>('select[data-setting-key="agy_third_party_priority"]')!
    expect(select).not.toBeNull()
    expect(select.value).toBe('third_party_first')
    const optionTexts = [...select.options].map((o) => o.textContent)
    expect(optionTexts).toEqual(['优先走第三方额度', '优先走 AGY 额度'])

    act(() => {
      toggle.click()
    })
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!.call(select, 'agy_first')
      select.dispatchEvent(new Event('change', { bubbles: true }))
    })
    act(() => {
      container!.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })

    expect(mocks.mutate).toHaveBeenCalledTimes(1)
    expect(mocks.mutate.mock.calls[0][0]).toEqual({
      agy_third_party_enabled: false,
      agy_third_party_priority: 'agy_first',
    })
  })

  it('直接访问已内嵌的 /settings/providers/google-plan 时重定向回通用设置页', () => {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    act(() => {
      root!.render(
        <I18nProvider>
          <MemoryRouter initialEntries={['/settings/providers/google-plan']}>
            <Routes>
              <Route path="/settings/providers/:id" element={<ProviderSettingsPage />} />
              <Route path="/settings/general" element={<p>通用设置页</p>} />
            </Routes>
          </MemoryRouter>
        </I18nProvider>,
      )
    })
    expect(container.textContent).toContain('通用设置页')
  })
})
