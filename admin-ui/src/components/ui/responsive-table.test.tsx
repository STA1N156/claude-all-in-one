// @vitest-environment happy-dom
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'

import { I18nProvider } from '@/lib/i18n'
import { ResponsiveTable } from './responsive-table'

let root: Root | null = null
let container: HTMLDivElement | null = null

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

const defaultRows = [{ id: 'a', status: '正常', detail: '次要字段', desktop: '桌面字段', zero: 0, zeroText: '0', empty: '', missing: null, falsy: false, dash: '—' }]

function render(desktop: boolean, rows = defaultRows, mobileRow?: (row: (typeof defaultRows)[number]) => ReactNode) {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: desktop, media: query, onchange: null,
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
      <ResponsiveTable
        rows={rows}
        rowKey={(row) => row.id}
        mobileStatus={() => <span>状态徽标</span>}
        mobileRow={mobileRow}
        columns={[
          { id: 'id', label: 'ID', priority: 'primary', render: (row) => row.id },
          { id: 'detail', label: '详情', render: (row) => row.detail },
          { id: 'desktop', label: '桌面', priority: 'desktop', render: (row) => row.desktop },
          { id: 'zero', label: '数值零', render: (row) => row.zero },
          { id: 'zeroText', label: '字符串零', render: (row) => row.zeroText },
          { id: 'empty', label: '空串', render: (row) => row.empty },
          { id: 'missing', label: '空值', render: (row) => row.missing },
          { id: 'falsy', label: '布尔假', render: (row) => row.falsy },
          { id: 'dash', label: '占位符', render: (row) => row.dash },
        ]}
      />
    </I18nProvider>,
  ))
}

describe('ResponsiveTable', () => {
  it('手机渲染卡片、主列与次要字段，不渲染仅桌面列', () => {
    render(false)
    expect(container?.querySelector('[data-responsive-table="cards"]')).not.toBeNull()
    expect(container?.querySelector('table')).toBeNull()
    expect(container?.textContent).toContain('状态徽标')
    expect(container?.textContent).toContain('次要字段')
    expect(container?.textContent).not.toContain('桌面字段')
  })

  it('手机只隐藏 null、空串和占位符，数字及字符串 0 照常显示', () => {
    render(false)
    const labels = [...container!.querySelectorAll('dt')].map((node) => node.textContent)
    expect(labels).toEqual(['详情', '数值零', '字符串零', '布尔假'])
    const values = [...container!.querySelectorAll('dd')].map((node) => node.textContent)
    expect(values).toEqual(['次要字段', '0', '0', ''])
    const field = container!.querySelector('dl > div')
    expect(field?.querySelector('dt')?.nextElementSibling?.tagName).toBe('DD')
  })

  it('自定义手机行没有包装 div，last-child 只命中末行', () => {
    const rows = ['a', 'b', 'c'].map((id) => ({ ...defaultRows[0], id }))
    render(false, rows, (row) => <article data-custom-row={row.id} className="border-b border-border last:border-b-0">{row.id}</article>)
    const list = container!.querySelector('[data-responsive-table="cards"]')!
    expect([...list.children].map((node) => node.tagName)).toEqual(['ARTICLE', 'ARTICLE', 'ARTICLE'])
    expect(list.children[0].matches(':last-child')).toBe(false)
    expect(list.children[0].className).toContain('border-b')
    expect(list.children[2].matches(':last-child')).toBe(true)
    expect(list.children[2].className).toContain('last:border-b-0')
  })

  it('桌面渲染原有 table 结构和全部列', () => {
    render(true)
    expect(container?.querySelector('[data-responsive-table="table"] table')).not.toBeNull()
    expect(container?.querySelector('[data-responsive-table="cards"]')).toBeNull()
    expect(container?.querySelectorAll('th')).toHaveLength(9)
    expect(container?.textContent).toContain('桌面字段')
  })
})
