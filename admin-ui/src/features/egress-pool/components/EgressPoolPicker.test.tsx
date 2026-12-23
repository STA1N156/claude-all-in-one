// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { EgressPoolProxyItem } from '../types'
import {
  EgressPoolPicker,
  formatEgressGeoShort,
  formatEgressGeoTooltip,
} from './EgressPoolPicker'

const { reportTaintMutate } = vi.hoisted(() => ({
  reportTaintMutate: vi.fn(),
}))

vi.mock('../hooks', () => ({
  useEgressPoolProxies: () => ({ data: { items: [], total: 0 }, isPending: false, isError: false }),
  useReportEgressProxyTaint: () => ({
    isPending: false,
    mutate: reportTaintMutate,
  }),
}))

const sampleProxies: EgressPoolProxyItem[] = [
  {
    id: 'p-jp',
    label: 'tokyo-isp-1',
    tags: ['tdt'],
    notes: null,
    host: '198.51.100.10',
    port: 1080,
    has_auth: true,
    redacted_url: 'socks5h://u:***@198.51.100.10:1080',
    supported_protocols: ['http', 'socks5h'],
    preferred_protocol: 'socks5h',
    status: 'active',
    exit_ip: '198.51.100.10',
    ip_type: 'isp',
    stability: 'static',
    anonymity: 'elite',
    risk_score: 0,
    confidence: 'high',
    needs_review: false,
    geo: {
      country_code: 'JP',
      region: 'Tokyo',
      city: 'Tokyo',
      iana_timezone: 'Asia/Tokyo',
      isp: 'KDDI',
      asn: 2516,
    },
    latency_ms: 34,
    max_leases: 5,
    active_leases_count: 2,
    active_lease_providers: { agy: 2 },
    active_taints: [
      {
        id: 't1',
        proxy_id: 'p-jp',
        provider: 'codex',
        severity: 'soft',
        reason: '403_manual',
        source: 'caio',
        created_at: '2026-12-14T00:00:00Z',
      },
    ],
    bound_accounts: [
      { account_id: 'agy-1', provider: 'agy', lane: 'primary', disabled: false },
      { account_id: 'agy-2', provider: 'agy', lane: 'primary', disabled: false },
    ],
  },
  {
    id: 'p-full',
    label: 'full-node',
    tags: [],
    notes: null,
    host: '203.0.113.20',
    port: 1080,
    has_auth: true,
    redacted_url: 'socks5h://u:***@203.0.113.20:1080',
    supported_protocols: ['http'],
    preferred_protocol: 'http',
    status: 'active',
    exit_ip: '203.0.113.20',
    ip_type: 'residential',
    stability: 'static',
    anonymity: 'elite',
    risk_score: 12,
    confidence: 'high',
    needs_review: false,
    geo: {
      country_code: 'US',
      city: 'Los Angeles',
      iana_timezone: 'America/Los_Angeles',
    },
    latency_ms: 120,
    max_leases: 2,
    active_leases_count: 2,
    active_lease_providers: { agy: 2 },
    active_taints: [],
    bound_accounts: [],
  },
  {
    id: 'p-dead',
    label: 'offline-node',
    tags: [],
    notes: null,
    host: '192.0.2.30',
    port: 1080,
    has_auth: false,
    redacted_url: 'http://192.0.2.30:1080',
    supported_protocols: [],
    preferred_protocol: null,
    status: 'unhealthy',
    exit_ip: null,
    ip_type: 'datacenter',
    stability: 'static',
    anonymity: 'unknown',
    risk_score: 80,
    confidence: 'low',
    needs_review: true,
    geo: { country_code: 'DE', city: 'Frankfurt' },
    latency_ms: null,
    max_leases: 5,
    active_leases_count: 0,
    active_lease_providers: {},
    active_taints: [],
    bound_accounts: [],
  },
]

let root: Root | null = null
let container: HTMLDivElement | null = null

function renderPicker(props: Partial<Parameters<typeof EgressPoolPicker>[0]> = {}) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <I18nProvider>
        <EgressPoolPicker
          selectedProxyId={null}
          proxiesOverride={sampleProxies}
          onSelectProxy={vi.fn()}
          onSelectDirect={vi.fn()}
          {...props}
        />
      </I18nProvider>,
    )
  })
}

beforeEach(() => {
  localStorage.clear()
  reportTaintMutate.mockReset()
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('EgressPoolPicker 手动节点选择与标污点', () => {
  it('展示国家/城市、IP 类型、延迟、风险分、占用数、污点警告，并禁选已满与离线节点', () => {
    const onSelectProxy = vi.fn()
    const onSelectDirect = vi.fn()
    renderPicker({ onSelectProxy, onSelectDirect })

    const text = document.body.textContent ?? ''
    expect(text).toContain('JP · Tokyo')
    expect(text).toContain('ISP')
    expect(text).toContain('34ms')
    expect(text).toContain('租约 2/5')
    expect(text).toContain('agy×2')
    expect(text).toContain('codex: 403_manual')

    const list = document.querySelector('[data-testid="egress-pool-list"]')!
    expect(list).not.toBeNull()

    const jpBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-select-p-jp"]')!
    const fullBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-select-p-full"]')!
    const deadBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-select-p-dead"]')!
    const directBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-direct"]')!

    expect(jpBtn.disabled).toBe(false)
    expect(fullBtn.disabled).toBe(true)
    expect(deadBtn.disabled).toBe(true)

    act(() => jpBtn.click())
    expect(onSelectProxy).toHaveBeenCalledWith('p-jp')

    act(() => directBtn.click())
    expect(onSelectDirect).toHaveBeenCalledTimes(1)
  })

  it('开启 showTaintAction 后支持内联提交按渠道污点标记', () => {
    reportTaintMutate.mockImplementation((_args, opts) => {
      opts?.onSuccess?.()
    })
    renderPicker({ showTaintAction: true, defaultProvider: 'agy' })

    const taintBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-taint-btn-p-jp"]')!
    act(() => taintBtn.click())

    const form = document.querySelector('[data-testid="egress-pool-taint-form-p-jp"]')!
    expect(form).not.toBeNull()
    const inputs = form.querySelectorAll<HTMLInputElement>('input')
    expect(inputs[0].value).toBe('agy')

    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
    act(() => {
      setValue.call(inputs[1], '403_challenge')
      inputs[1].dispatchEvent(new Event('input', { bubbles: true }))
    })
    const submitBtn = form.querySelector<HTMLButtonElement>('button')!
    act(() => submitBtn.click())

    expect(reportTaintMutate).toHaveBeenCalledTimes(1)
    expect(reportTaintMutate.mock.calls[0][0]).toEqual({
      proxyId: 'p-jp',
      payload: {
        provider: 'agy',
        severity: 'soft',
        reason: '403_challenge',
      },
    })
    expect(document.body.textContent).toContain('已标记污点')
  })

  it('requiredProtocol="http" 禁选仅支持 SOCKS 的节点并支持 clearGp 文案', () => {
    const socksOnly: EgressPoolProxyItem = {
      ...sampleProxies[0],
      id: 'p-socks-only',
      label: 'socks-only',
      supported_protocols: ['socks5h'],
      active_leases_count: 0,
    }
    renderPicker({
      proxiesOverride: [sampleProxies[0], socksOnly],
      requiredProtocol: 'http',
      directLabelMode: 'clearGp',
    })

    const httpBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-select-p-jp"]')!
    const socksBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-select-p-socks-only"]')!
    const directBtn = document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-direct"]')!

    expect(httpBtn.disabled).toBe(false)
    expect(socksBtn.disabled).toBe(true)
    expect(document.body.textContent).toContain('不支持 HTTP(S)')
    expect(directBtn.textContent).toContain('回落宿主代理')
  })

  it('支持多维搜索（含已绑账号）、国家/类型/状态筛选、排序、重置与百级代理分页', () => {
    const many: EgressPoolProxyItem[] = Array.from({ length: 55 }, (_, i) => ({
      ...sampleProxies[0],
      id: `p-${String(i + 1).padStart(3, '0')}`,
      label: `node-${i + 1}`,
      host: `198.51.100.${(i % 200) + 1}`,
      exit_ip: `198.51.100.${(i % 200) + 1}`,
      ip_type: i % 3 === 0 ? 'residential' : 'isp',
      geo: {
        ...sampleProxies[0].geo,
        country_code: i < 30 ? 'JP' : 'US',
        city: i < 30 ? 'Tokyo' : 'Seattle',
      },
      latency_ms: 100 - i,
      active_leases_count: i === 0 ? 0 : i === 1 ? 5 : 2,
      max_leases: 5,
      bound_accounts:
        i === 5
          ? [{ account_id: 'target-acc-xyz', provider: 'agy', lane: 'primary', disabled: false }]
          : [],
      active_taints: [],
    }))

    renderPicker({ proxiesOverride: many })

    // 55 条默认每页 20 条 -> 共 3 页
    expect(document.querySelector('[data-testid="egress-pool-page-info"]')!.textContent).toContain('1 / 3')
    expect(document.querySelectorAll('[data-testid^="egress-pool-item-"]').length).toBe(20)

    // 翻到第 2 页
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-page-next"]')!.click()
    })
    expect(document.querySelector('[data-testid="egress-pool-page-info"]')!.textContent).toContain('2 / 3')

    // 切换每页 50 条 -> 共 2 页，回到第 1 页
    const pageSizeSel = document.querySelector<HTMLSelectElement>('[data-testid="egress-pool-page-size"]')!
    act(() => {
      pageSizeSel.value = '50'
      pageSizeSel.dispatchEvent(new Event('change', { bubbles: true }))
    })
    expect(document.querySelector('[data-testid="egress-pool-page-info"]')!.textContent).toContain('1 / 2')

    // 按国家筛选 US -> 剩余 25 条
    const countrySel = document.querySelector<HTMLSelectElement>('[data-testid="egress-pool-filter-country"]')!
    act(() => {
      countrySel.value = 'US'
      countrySel.dispatchEvent(new Event('change', { bubbles: true }))
    })
    expect(document.querySelector('[data-testid="egress-pool-count"]')!.textContent).toContain('25 / 共 55')

    // 重置筛选 -> 回到 55 条
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-reset-filters"]')!.click()
    })
    expect(document.querySelector('[data-testid="egress-pool-count"]')!.textContent).toContain('55 / 共 55')

    // 按状态筛选“仅空闲” -> 只命中 p-001
    const availSel = document.querySelector<HTMLSelectElement>('[data-testid="egress-pool-filter-avail"]')!
    act(() => {
      availSel.value = 'idle'
      availSel.dispatchEvent(new Event('change', { bubbles: true }))
    })
    expect(document.querySelector('[data-testid="egress-pool-count"]')!.textContent).toContain('1 / 共 55')
    expect(document.querySelector('[data-testid="egress-pool-item-p-001"]')).not.toBeNull()

    // 重置后搜索已绑账号 ID target-acc-xyz -> 精准命中 p-006
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-testid="egress-pool-reset-filters"]')!.click()
    })
    const searchInput = document.querySelector<HTMLInputElement>('[data-testid="egress-pool-search"]')!
    const setVal = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
    act(() => {
      setVal.call(searchInput, 'target-acc-xyz')
      searchInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(document.querySelector('[data-testid="egress-pool-count"]')!.textContent).toContain('1 / 共 55')
    expect(document.querySelector('[data-testid="egress-pool-item-p-006"]')).not.toBeNull()
  })

  it('geo 格式化辅助函数输出紧凑标签与无凭据悬浮摘要', () => {
    const geo = {
      exit_ip: '198.51.100.10',
      ip_type: 'residential',
      stability: 'static',
      risk_score: 0,
      country_code: 'jp',
      region: 'Tokyo',
      city: 'Tokyo',
      iana_timezone: 'Asia/Tokyo',
      isp: 'KDDI',
    }
    const label = formatEgressGeoShort(geo, (k) => (k === 'egressPool.ipType.residential' ? '家宽' : k))
    expect(label).toBe('JP · 家宽')
    expect(formatEgressGeoTooltip(geo)).toContain('Asia/Tokyo')
    expect(formatEgressGeoTooltip(geo)).toContain('198.51.100.10')
  })

  it('max_leases === 0（无上限）节点始终可选，且仅显示已用租约数不显示已满', () => {
    const unlimitedProxy: EgressPoolProxyItem = {
      ...sampleProxies[0],
      id: 'p-unlimited',
      label: 'sg-unlimited',
      max_leases: 0,
      active_leases_count: 15,
    }
    const onSelectProxy = vi.fn()
    renderPicker({
      proxiesOverride: [unlimitedProxy],
      selectedProxyId: null,
      onSelectProxy,
    })
    const row = document.querySelector('[data-testid="egress-pool-item-p-unlimited"]')!
    expect(row.textContent).toContain('租约 15')
    expect(row.textContent).not.toContain('15/0')
    expect(row.textContent).not.toContain('已满')
    const pickBtn = document.querySelector<HTMLButtonElement>(
      '[data-testid="egress-pool-select-p-unlimited"]',
    )!
    expect(pickBtn.disabled).toBe(false)
    act(() => {
      pickBtn.click()
    })
    expect(onSelectProxy).toHaveBeenCalledWith('p-unlimited')
  })
})
