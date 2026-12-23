import { describe, expect, it } from 'vitest'

import {
  deriveKiloFallbackAuthWindow,
  KILO_AUTH_LIFETIME_SECS,
  resolveKiloGptLinks,
} from './kilo-link'
import type { AccountRow, AccountRuntimeEntry } from './types'

function makeRow(overrides: Partial<AccountRow> & Pick<AccountRow, 'account_id' | 'provider'>): AccountRow {
  return {
    group_name: 'KILO',
    max_concurrency: 2,
    priority: 100,
    disabled: false,
    extra: {},
    created_at: 1_797_855_000,
    ...overrides,
  }
}

describe('Kilo ↔ GPT/Codex 本地聚合与共绑检测', () => {
  it('关联池内 Codex 账号时动态聚合实时套餐、邮箱、状态与 5h/周窗口', () => {
    const codex = makeRow({
      account_id: 'codex-pro-1',
      provider: 'codex',
      group_name: 'CODEX',
      extra: { email: 'alice@example.com', plan_type: 'pro' },
    })
    const kilo = makeRow({
      account_id: 'kilo-1',
      provider: 'kilo',
      kilo_email: 'kilo-alice@example.com',
      kilo_auth_issued_at: '2026-12-21T00:00:00Z',
      kilo_byok_model_count: 10,
      kilo_has_gpt_6_3_astra: true,
      kilo_byok_models_preview: ['gpt-6.3-astra', 'gpt-6.2-astra'],
      kilo_linked_codex_account_id: 'codex-pro-1',
      kilo_linked_gpt_note: '主力 Pro',
    })
    const runtime = new Map<string, AccountRuntimeEntry>([
      [
        'codex-pro-1',
        {
          online: true,
          status: {
            account_id: 'codex-pro-1',
            priority: 100,
            disabled: false,
            reason: '',
            cooldown_remaining_secs: 0,
            failure_count: 0,
            max_concurrency: 1,
            quota: {
              used: 0,
              limit: 0,
              remaining: 0,
              percent_used: 0,
              plan_tier: 'PRO',
              windows: [
                { label: '5h', percent_used: 22, reset_at: 1_797_870_000 },
                { label: '7d', percent_used: 41, reset_at: 1_798_400_000 },
              ],
            },
          },
        },
      ],
    ])

    const links = resolveKiloGptLinks([codex, kilo], runtime)
    const view = links.get('kilo-1')!
    expect(view.mode).toBe('codex')
    expect(view.codexAccountId).toBe('codex-pro-1')
    expect(view.gptEmail).toBe('alice@example.com')
    expect(view.gptPlan).toBe('PRO')
    expect(view.codexStatus).toEqual({ kind: 'ok' })
    expect(view.codexWindows).toHaveLength(2)
    expect(view.codexWindows[0].percent_used).toBe(22)
    expect(view.hasGpt63Astra).toBe(true)
    expect(view.byokModelCount).toBe(10)
    expect(view.duplicatePeerIds).toEqual([])
    expect(view.note).toBe('主力 Pro')

    const fallbackWin = deriveKiloFallbackAuthWindow(
      view,
      Math.floor(Date.parse('2026-12-24T00:00:00Z') / 1000),
    )
    expect(fallbackWin?.label).toBe('30d_auth')
    expect(fallbackWin?.percent_used).toBeCloseTo(10, 4)
    expect(fallbackWin?.window_secs).toBe(KILO_AUTH_LIFETIME_SECS)
  })

  it('关联已删除 Codex 时标记 codex_missing，池外登记标记 external', () => {
    const kiloMissing = makeRow({
      account_id: 'kilo-missing',
      provider: 'kilo',
      kilo_linked_codex_account_id: 'codex-gone',
    })
    const kiloExternal = makeRow({
      account_id: 'kilo-ext',
      provider: 'kilo',
      kilo_linked_gpt_email: 'plus-only@example.com',
      kilo_linked_gpt_plan: 'plus',
      kilo_linked_gpt_note: '池外 Plus',
    })

    const links = resolveKiloGptLinks([kiloMissing, kiloExternal], new Map())
    expect(links.get('kilo-missing')?.mode).toBe('codex_missing')
    expect(links.get('kilo-ext')?.mode).toBe('external')
    expect(links.get('kilo-ext')?.gptEmail).toBe('plus-only@example.com')
    expect(links.get('kilo-ext')?.gptPlan).toBe('PLUS')
  })

  it('检测多个启用中 Kilo 号重复绑定同一 Codex 或同一 GPT 邮箱（忽略已停用账号与大小写）', () => {
    const codex = makeRow({
      account_id: 'codex-shared',
      provider: 'codex',
      extra: { email: 'Shared@Example.com' },
    })
    const k1 = makeRow({
      account_id: 'kilo-a',
      provider: 'kilo',
      kilo_linked_codex_account_id: 'codex-shared',
    })
    const k2 = makeRow({
      account_id: 'kilo-b',
      provider: 'kilo',
      kilo_linked_gpt_email: 'shared@example.com',
    })
    const kDisabled = makeRow({
      account_id: 'kilo-disabled',
      provider: 'kilo',
      disabled: true,
      kilo_linked_codex_account_id: 'codex-shared',
    })

    const links = resolveKiloGptLinks([codex, k1, k2, kDisabled], new Map())
    expect(links.get('kilo-a')?.duplicatePeerIds).toEqual(['kilo-b'])
    expect(links.get('kilo-b')?.duplicatePeerIds).toEqual(['kilo-a'])
    expect(links.get('kilo-disabled')?.duplicatePeerIds).toEqual([])
  })

  it('检测 Kilo 与关联 Codex 是否为非同出口（同节点或同 host:port 无告警，不同出口或一方直连告警）', () => {
    const codexA = makeRow({
      account_id: 'codex-a',
      provider: 'codex',
      extra: { proxy: 'http://user:***@203.0.113.10:443' },
    })
    const kiloSameHost = makeRow({
      account_id: 'kilo-same-host',
      provider: 'kilo',
      kilo_linked_codex_account_id: 'codex-a',
      extra: { proxy: 'http://***@203.0.113.10:443' },
    })
    const codexB = makeRow({
      account_id: 'codex-b',
      provider: 'codex',
      egress_proxy_id: 'pool-node-9',
    })
    const kiloSamePool = makeRow({
      account_id: 'kilo-same-pool',
      provider: 'kilo',
      egress_proxy_id: 'pool-node-9',
      kilo_linked_codex_account_id: 'codex-b',
    })
    const kiloDiff = makeRow({
      account_id: 'kilo-diff',
      provider: 'kilo',
      extra: { proxy: 'http://***@198.51.100.2:8080' },
      kilo_linked_codex_account_id: 'codex-a',
    })
    const kiloDirectVsProxied = makeRow({
      account_id: 'kilo-direct',
      provider: 'kilo',
      extra: {},
      kilo_linked_codex_account_id: 'codex-a',
    })

    const links = resolveKiloGptLinks(
      [codexA, codexB, kiloSameHost, kiloSamePool, kiloDiff, kiloDirectVsProxied],
      new Map(),
    )
    expect(links.get('kilo-same-host')?.differsProxyFromCodex).toBe(false)
    expect(links.get('kilo-same-pool')?.differsProxyFromCodex).toBe(false)
    expect(links.get('kilo-diff')?.differsProxyFromCodex).toBe(true)
    expect(links.get('kilo-direct')?.differsProxyFromCodex).toBe(true)
  })
})
