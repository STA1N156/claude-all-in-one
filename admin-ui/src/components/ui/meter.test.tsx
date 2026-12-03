// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'

import {
  formatMeterValue,
  Meter,
  meterTone,
  meterWidth,
  normalizeMeterValue,
} from './meter'

let root: Root | null = null
let container: HTMLDivElement | null = null

function render(value: number) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => root!.render(<Meter value={value} label="Gemini 5h" />))
}

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('Meter 色调阈值', () => {
  it.each([
    [0, 'success'], [59.99, 'success'], [60, 'warning'],
    [89.99, 'warning'], [90, 'destructive'], [120, 'destructive'],
    [-1, 'success'], [Number.NaN, 'success'],
  ])('%s → %s', (value, tone) => {
    expect(meterTone(value)).toBe(tone)
    render(value)
    expect(container!.querySelector('[data-meter]')!.getAttribute('data-meter')).toBe(tone)
    expect(container!.querySelector('[data-meter-fill]')!.getAttribute('data-meter-fill')).toBe(tone)
  })
})

describe('Meter 异常值与可访问性', () => {
  it.each([
    [Number.NaN, null, '—', 0],
    [-12, 0, '0%', 2],
    [0, 0, '0%', 2],
    [59.6, 59.6, '60%', 59.6],
    [100, 100, '100%', 100],
    [123.6, 123.6, '124%', 100],
  ])('%s 的规范化、文字与宽度', (value, normalized, text, width) => {
    expect(normalizeMeterValue(value)).toBe(normalized)
    expect(formatMeterValue(normalized)).toBe(text)
    expect(meterWidth(value)).toBe(width)
  })

  it('超过 100 时文字保留真实值，进度条和 ARIA 当前值封顶', () => {
    render(123.6)
    expect(container!.querySelector('[data-meter-value]')!.textContent).toBe('124%')
    expect(container!.querySelector<HTMLElement>('[data-meter-fill]')!.style.width).toBe('100%')
    const progress = container!.querySelector('[role="progressbar"]')!
    expect(progress.getAttribute('aria-valuenow')).toBe('100')
    expect(progress.getAttribute('aria-valuetext')).toBe('124%')
    expect(progress.getAttribute('aria-label')).toBe('Gemini 5h')
  })

  it('NaN 不伪造进度，负数按 0 处理', () => {
    render(Number.NaN)
    expect(container!.querySelector<HTMLElement>('[data-meter-fill]')!.style.width).toBe('0%')
    expect(container!.querySelector('[role="progressbar"]')!.getAttribute('aria-valuenow')).toBeNull()
    expect(container!.textContent).toContain('—')
  })
})
