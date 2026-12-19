// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import { KiroRoutingFields } from './KiroRoutingFields'

let root: Root | null = null
let container: HTMLDivElement | null = null

/** 桌面宽度：Segment 渲染成 role=tab 按钮（手机宽度且选项 > 4 时会退化成原生下拉）。 */
function mockDesktopViewport() {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: true,
      media: query,
      onchange: null,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
      dispatchEvent: () => false,
    }),
  })
}

function renderFields(originalEndpoint = '') {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <I18nProvider>
        <KiroRoutingFields
          endpoint={originalEndpoint}
          originalEndpoint={originalEndpoint}
          onEndpointChange={vi.fn()}
          allowPaidModels={false}
          onAllowPaidModelsChange={vi.fn()}
          preferredLoad=""
          onPreferredLoadChange={vi.fn()}
        />
      </I18nProvider>,
    )
  })
}

function endpointTabLabels(): string[] {
  const tablist = container!.querySelector('[role="tablist"]')!
  return [...tablist.querySelectorAll('[role="tab"]')].map((tab) => tab.textContent ?? '')
}

beforeEach(() => {
  localStorage.clear()
  mockDesktopViewport()
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('KiroRoutingFields 端点选项', () => {
  it('responses 排第一，空值如实标注为「未指定（旧 runtime 协议）」', () => {
    renderFields()
    const labels = endpointTabLabels()
    expect(labels[0]).toBe('Responses（1.6.42）')
    expect(labels).toEqual([
      'Responses（1.6.42）',
      '未指定（旧 runtime 协议）',
      '自动分组（1.6.42）',
      'Generate（1.6.42）',
    ])
    // 老端点 q 后端已拒写,选项里不再出现。
    expect(labels).not.toContain('老端点')
    // 旧文案「默认（新端点）」不实：空值在读侧是 Inherit，走旧 runtime 协议。
    expect(labels).not.toContain('默认（新端点）')
  })

  it('英文界面同样 responses 排第一、空值标注 Unset (legacy runtime)', () => {
    localStorage.setItem('caioLang', 'en')
    renderFields()
    const labels = endpointTabLabels()
    expect(labels[0]).toBe('Responses (1.6.42)')
    expect(labels[1]).toBe('Unset (legacy runtime)')
    expect(labels).not.toContain('Default (new)')
  })

  it('号上残留旧取值时照原值追加在末尾，responses 仍排第一', () => {
    for (const residual of ['q-rest', 'q', 'runtime']) {
      renderFields(residual)
      const labels = endpointTabLabels()
      expect(labels[0]).toBe('Responses（1.6.42）')
      expect(labels[labels.length - 1]).toBe(residual)
      expect(labels).not.toContain('老端点')
      act(() => root!.unmount())
      container?.remove()
      root = null
      container = null
    }
  })
})
