import { describe, expect, it } from 'vitest'

import { buildProviderTabs, providerTabLabel } from '@/features/accounts/lib'
import type { AccountRow } from '@/features/accounts/types'
import { PROVIDERS, providerById, providerForAccount } from './providers'

describe('渠道注册表', () => {
  it('账号筛选、显示名与设置 id 共用同一注册项', () => {
    expect(PROVIDERS.map((provider) => provider.id)).toEqual(['kiro', 'dario', 'cursor', 'agy', 'codex'])
    expect(providerForAccount('claude-dario')).toBe(providerById('dario'))
    expect(providerTabLabel('codex')).toBe('Codex')
    expect(new Set(PROVIDERS.map((provider) => provider.accountFilter)).size).toBe(PROVIDERS.length)
    expect(new Set(PROVIDERS.map((provider) => provider.settingsPrefix)).size).toBe(PROVIDERS.length)
  })

  it('所有注册渠道常驻账号筛选并保留未知渠道', () => {
    const rows = [
      { provider: 'codex' },
      { provider: 'quick' },
      { provider: 'codex' },
    ] as AccountRow[]
    expect(buildProviderTabs(rows)).toEqual([
      { provider: 'kiro', count: 0 }, { provider: 'claude-dario', count: 0 },
      { provider: 'cursor', count: 0 }, { provider: 'agy', count: 0 },
      { provider: 'codex', count: 2 }, { provider: 'quick', count: 1 },
    ])
  })
})
