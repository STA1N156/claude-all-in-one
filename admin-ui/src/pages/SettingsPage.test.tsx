// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { afterEach, describe, expect, it } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import SettingsPage from './SettingsPage'

let root: Root | null = null
let container: HTMLDivElement | null = null

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('SettingsPage 导航', () => {
  it('不包含已内嵌到 AGY 的 /settings/providers/google-plan 导航项', () => {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

    act(() => {
      root!.render(
        <I18nProvider>
          <MemoryRouter initialEntries={['/settings/general']}>
            <Routes>
              <Route path="/settings" element={<SettingsPage />}>
                <Route path="general" element={<div />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </I18nProvider>,
      )
    })

    const hrefs = [...container.querySelectorAll<HTMLAnchorElement>('nav a')].map((a) =>
      a.getAttribute('href'),
    )
    expect(hrefs).toContain('/settings/providers/agy')
    expect(hrefs).toContain('/settings/providers/kiro')
    expect(hrefs).not.toContain('/settings/providers/google-plan')
    expect(container.querySelector('nav')!.textContent).not.toContain('Ultra 3P')
  })
})
