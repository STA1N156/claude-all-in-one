// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { AccountUsage, KeyUsage, ModelUsage } from '../types'
import { ByAccountTable } from './ByAccountTable'
import { ByKeyTable } from './ByKeyTable'
import { ByModelTable } from './ByModelTable'

let root: Root | null = null
let container: HTMLDivElement | null = null

const account: AccountUsage = {
  account_id: 'account-1', requests: 3, success_requests: 3, input_tokens: 100,
  output_tokens: 30, cache_read_tokens: 40, metering_credit: 1.25,
  last_used_at: 1_700_000_000, provider: 'kiro', group_name: 'default',
  disabled: false, subscription_title: 'PRO',
}
const key: KeyUsage = {
  client_key_id: 'sk-gw-test', requests: 3, success_requests: 2, input_tokens: 100,
  output_tokens: 30, cache_read_tokens: 40, cache_creation_tokens: 10,
  real_cache_read_tokens: 35, metering_credit: 1.25,
}
const model: ModelUsage = {
  model: 'claude-test', requests: 3, input_tokens: 100, output_tokens: 30,
  cache_read_tokens: 40, cache_creation_tokens: 10, real_cache_read_tokens: 35,
  billed_input_tokens: 100, real_input_tokens: 100, anthropic_requests: 3,
  metering_credit: 1.25, cost_billed_usd: 0.5, cost_real_usd: 0.4, priced: true,
}

function render(element: React.ReactNode) {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({
      matches: true, media: query, onchange: null,
      addEventListener: () => {}, removeEventListener: () => {},
      addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
    }),
  })
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => root!.render(<I18nProvider>{element}</I18nProvider>))
}

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('用量桌面表格', () => {
  it.each([
    ['按账号', <ByAccountTable data={[account]} loading={false} />],
    ['按 API Key', <ByKeyTable data={[key]} loading={false} showCacheColumns />],
    ['按模型', <ByModelTable data={[model]} loading={false} basis="billed" />],
  ])('%s表头列数与每个数据行单元格数一致', (_name, element) => {
    render(element)
    const headers = container!.querySelectorAll('thead th')
    expect(headers.length).toBeGreaterThan(0)
    const rows = container!.querySelectorAll('tbody tr')
    expect(rows).toHaveLength(1)
    rows.forEach((row) => expect(row.querySelectorAll('td')).toHaveLength(headers.length))
  })
})
