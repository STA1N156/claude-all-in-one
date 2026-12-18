import { describe, expect, it } from 'vitest'

import { deriveEgressPoolMode } from './mode'

describe('deriveEgressPoolMode 五态状态机与异常响应 fail-closed（M10）', () => {
  it('未包裹 QueryClient 的隔离单测环境返回 unconfigured', () => {
    expect(deriveEgressPoolMode({ egressPoolDisabledByTestEnv: true, isPending: true })).toBe(
      'unconfigured',
    )
  })

  it('查询失败（旧 router 404 / 网络错误）按未接入处理，查询中返回 loading（审查 PR #4 F3）', () => {
    expect(deriveEgressPoolMode({ isError: true })).toBe('unconfigured')
    expect(deriveEgressPoolMode({ isPending: true })).toBe('loading')
  })

  it('合法响应按 configured / online 映射到 unconfigured / online / offline', () => {
    expect(deriveEgressPoolMode({ data: { configured: false, online: false } })).toBe(
      'unconfigured',
    )
    expect(
      deriveEgressPoolMode({
        data: {
          configured: true,
          online: true,
          default_exclusivity: 'shared',
          health: { status: 'ok', version: '0.1.0', uptime_secs: 42 },
          stats: {
            total_proxies: 2,
            active_leases: 1,
            active_taints: 0,
            needs_review_count: 0,
          },
        },
      }),
    ).toBe('online')
    expect(
      deriveEgressPoolMode({
        data: {
          configured: true,
          online: false,
          default_exclusivity: 'shared',
          error: 'dial tcp refused',
        },
      }),
    ).toBe('offline')
  })

  it('回包不像状态（缺布尔 configured / HTML / null）按未接入处理；只有明确 configured: true 才启用限制', () => {
    expect(deriveEgressPoolMode({ data: {} })).toBe('unconfigured')
    expect(deriveEgressPoolMode({ data: null })).toBe('unconfigured')
    expect(deriveEgressPoolMode({ data: '<!doctype html><html>error</html>' })).toBe('unconfigured')
    expect(deriveEgressPoolMode({ data: { configured: 'false', online: false } })).toBe('unconfigured')
    expect(deriveEgressPoolMode({ data: undefined, isPending: false, isError: false })).toBe(
      'unconfigured',
    )
    // 明确接入(configured: true)但 online 异常:仍 fail-closed,只允许显式直连。
    expect(deriveEgressPoolMode({ data: { configured: true } })).toBe('error')
    expect(deriveEgressPoolMode({ data: { configured: true, online: 'yes' } })).toBe('error')
  })
})
