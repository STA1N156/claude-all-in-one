// @vitest-environment happy-dom
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { I18nProvider } from '@/lib/i18n'
import { ByModelTable } from './components/ByModelTable'
import { CostStatsCard } from './components/CostStatsCard'
import type { CostBasis, ModelUsage, UsageSummary } from './types'

const dario: ModelUsage = {
  model: 'claude-opus-5-5', requests: 1, input_tokens: 2, output_tokens: 100,
  cache_read_tokens: 100_000, cache_creation_tokens: 10_000, real_cache_read_tokens: 100_000,
  metering_credit: 0, billed_input_tokens: 2, real_input_tokens: 2, anthropic_requests: 1,
  cost_billed_usd: 0.072008, cost_real_usd: 0.072008, priced: true,
}

describe('provider-aware usage display', () => {
  for (const basis of ['billed', 'real'] as const) {
    it(`DARIO ${basis} keeps native input and both cache buckets`, () => {
      const host = document.createElement('div')
      host.innerHTML = renderToStaticMarkup(<I18nProvider>
        <ByModelTable data={[dario]} loading={false} basis={basis} />
      </I18nProvider>)
      const cells = [...host.querySelectorAll('tbody td')].map((cell) => cell.textContent)
      expect(cells.slice(2, 6)).toEqual(['2', '100', '100,000', '10,000'])
    })
  }

  it('Kiro uses the backend-normalized billed/real input without changing its basis', () => {
    const kiro = { ...dario, input_tokens: 1000, billed_input_tokens: 200,
      real_input_tokens: 1000, cache_read_tokens: 800, real_cache_read_tokens: 0,
      metering_credit: 1, anthropic_requests: 0 }
    for (const [basis, input, cache] of [['billed', '200', '800'], ['real', '1,000', '0']] as const) {
      const host = document.createElement('div')
      host.innerHTML = renderToStaticMarkup(<I18nProvider>
        <ByModelTable data={[kiro]} loading={false} basis={basis as CostBasis} />
      </I18nProvider>)
      const cells = [...host.querySelectorAll('tbody td')].map((cell) => cell.textContent)
      expect(cells[2]).toBe(input)
      expect(cells[4]).toBe(cache)
    }
  })

  it('summary preserves tiny Anthropic input and shows cache writes instead of zero-credit metrics', () => {
    const summary: UsageSummary = { ...dario, success_requests: 1, unpriced_requests: 0 }
    const host = document.createElement('div')
    host.innerHTML = renderToStaticMarkup(<I18nProvider>
      <CostStatsCard data={summary} loading={false} basis="real" onBasisChange={() => {}} />
    </I18nProvider>)
    const titles = [...host.querySelectorAll('[title]')].map((cell) => cell.getAttribute('title'))
    expect(titles).toContain('2')
    expect(titles).toContain('100,000')
    expect(titles).toContain('10,000')
  })
})
