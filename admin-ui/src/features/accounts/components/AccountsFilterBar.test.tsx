// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import { AccountsFilterBar } from './AccountsFilterBar'

let root: Root | null = null
let container: HTMLDivElement | null = null

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('账号筛选下拉', () => {
  it('默认项标明提供方、档位和状态，状态选项与健康标签同口径', () => {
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
    act(() => root!.render(
      <I18nProvider>
        <AccountsFilterBar
          statusFilter="all"
          onStatusChange={vi.fn()}
          providerFilter="all"
          onProviderChange={vi.fn()}
          providers={[{ provider: 'agy', count: 90 }]}
          tierFilter="all"
          onTierChange={vi.fn()}
          tiers={[{ tier: 'PRO', count: 67 }]}
          showTierFilter
          sortKey="created_desc"
          onSortChange={vi.fn()}
        />
      </I18nProvider>,
    ))
    const selects = [...container!.querySelectorAll('select')]
    expect(selects[0].value).toBe('all')
    expect(selects[0].selectedOptions[0].textContent).toBe('全部状态')
    expect([...selects[0].options].map((option) => option.value)).toEqual([
      'all', 'ok', 'abnormal', 'cooling', 'exhausted', 'disabled',
    ])
    expect(selects[1].selectedOptions[0].textContent).toBe('全部提供方')
    expect(selects[2].selectedOptions[0].textContent).toBe('全部档位')
  })

  it('隐藏 FREE 号开关：显示勾选状态并回调', () => {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    const onHideFree = vi.fn()
    act(() => root!.render(
      <I18nProvider>
        <AccountsFilterBar
          statusFilter="ok" onStatusChange={vi.fn()} providerFilter="all" onProviderChange={vi.fn()}
          providers={[]} tierFilter="all" onTierChange={vi.fn()} tiers={[]} showTierFilter={false}
          sortKey="created_desc" onSortChange={vi.fn()} hideFree={false} onHideFreeChange={onHideFree}
        />
      </I18nProvider>,
    ))
    const box = container!.querySelector('input[type="checkbox"]') as HTMLInputElement
    expect(box.closest('label')!.textContent).toContain('隐藏 FREE 号')
    expect(box.checked).toBe(false)
    act(() => box.click())
    expect(onHideFree).toHaveBeenCalledWith(true)
  })
})
