// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import { AppShell } from './AppShell'

vi.mock('./Sidebar', () => ({ Sidebar: () => <div data-testid="sidebar" /> }))
vi.mock('@/features/poolBreaker/components/PoolBreakerBanner', () => ({ PoolBreakerBanner: () => null }))
vi.mock('@/features/poolBreaker/components/KiloGuardBanner', () => ({ KiloGuardBanner: () => null }))

let root: Root | null = null
let container: HTMLDivElement | null = null

beforeEach(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: false, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }),
  })
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('手机应用外壳', () => {
  it('不渲染底部导航，也不预留底栏留白，保留菜单抽屉入口', () => {
    act(() => root!.render(
      <I18nProvider>
        <MemoryRouter initialEntries={['/accounts']}>
          <Routes><Route element={<AppShell />}><Route path="/accounts" element={<div>账号内容</div>} /></Route></Routes>
        </MemoryRouter>
      </I18nProvider>,
    ))
    expect(container!.querySelector('nav')).toBeNull()
    expect(container!.querySelector('main')!.textContent).toContain('账号内容')
    expect(container!.querySelector('main > div')!.className).not.toContain('pb-24')
    expect(container!.querySelector('button[aria-label="菜单"]')).not.toBeNull()
  })
})
