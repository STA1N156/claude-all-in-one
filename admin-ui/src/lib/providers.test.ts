import { describe, expect, it } from 'vitest'

import { buildProviderTabs, providerTabLabel } from '@/features/accounts/lib'
import type { AccountRow } from '@/features/accounts/types'
import { PROVIDERS, STANDALONE_PROVIDERS, providerById, providerForAccount } from './providers'

describe('渠道注册表', () => {
  it('账号筛选、显示名与设置 id 共用同一注册项，并把内嵌的 google-plan 排除在独立名册外', () => {
    expect(PROVIDERS.map((provider) => provider.id)).toEqual(['kiro', 'dario', 'cursor', 'agy', 'codex', 'kilo', 'google-plan'])
    expect(STANDALONE_PROVIDERS.map((provider) => provider.id)).toEqual(['kiro', 'dario', 'cursor', 'agy', 'codex', 'kilo'])
    expect(providerForAccount('claude-dario')).toBe(providerById('dario'))
    expect(providerForAccount('kilo')).toBe(providerById('kilo'))
    expect(providerForAccount('google-plan')?.name).toBe('Ultra 3P')
    expect(providerTabLabel('codex')).toBe('Codex')
    expect(providerTabLabel('kilo')).toBe('Kilo')
    expect(providerTabLabel('google-plan')).toBe('Ultra 3P')
    expect(new Set(PROVIDERS.map((provider) => provider.accountFilter)).size).toBe(PROVIDERS.length)
    expect(new Set(PROVIDERS.map((provider) => provider.settingsPrefix)).size).toBe(PROVIDERS.length)
  })

  it('仅独立渠道常驻账号筛选，不生成空的 google-plan tab，但保留遗留/未知渠道行', () => {
    const rows = [
      { provider: 'codex' },
      { provider: 'quick' },
      { provider: 'codex' },
    ] as AccountRow[]
    expect(buildProviderTabs(rows)).toEqual([
      { provider: 'kiro', count: 0 }, { provider: 'claude-dario', count: 0 },
      { provider: 'cursor', count: 0 }, { provider: 'agy', count: 0 },
      { provider: 'codex', count: 2 },
      { provider: 'kilo', count: 0 },
      { provider: 'quick', count: 1 },
    ])

    const withLegacyGp = [...rows, { provider: 'google-plan' } as AccountRow]
    expect(buildProviderTabs(withLegacyGp)).toEqual([
      { provider: 'kiro', count: 0 }, { provider: 'claude-dario', count: 0 },
      { provider: 'cursor', count: 0 }, { provider: 'agy', count: 0 },
      { provider: 'codex', count: 2 },
      { provider: 'kilo', count: 0 },
      { provider: 'google-plan', count: 1 },
      { provider: 'quick', count: 1 },
    ])
  })
})
