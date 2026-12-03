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
})
