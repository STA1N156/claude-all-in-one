// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { KiloGuardStatus } from '../types'
import { KiloGuardBanner } from './KiloGuardBanner'

const mocks = vi.hoisted(() => ({
  data: undefined as KiloGuardStatus | undefined,
  resetMutate: vi.fn(),
  resetIsError: false,
  resetError: null as unknown,
}))

vi.mock('../hooks', () => ({
  useKiloGuard: () => ({ data: mocks.data }),
  useResetKiloGuard: () => ({
    mutate: mocks.resetMutate,
    isPending: false,
    isError: mocks.resetIsError,
    error: mocks.resetError,
    reset: vi.fn(),
  }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function renderBanner() {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <I18nProvider>
        <KiloGuardBanner />
      </I18nProvider>,
    )
  })
}

beforeEach(() => {
  mocks.data = undefined
  mocks.resetMutate.mockReset()
  mocks.resetIsError = false
  mocks.resetError = null
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  vi.restoreAllMocks()
})

describe('KiloGuardBanner', () => {
  it('未锁池且无局部隔离时不渲染横幅', () => {
    mocks.data = {
      scope: 'kilo',
      tripped: false,
      workers: [
        {
          instance: 1,
          group: 'KILO',
          listen: '127.0.0.1:8081',
          control_routes_enabled: true,
          guard: {
            scope: 'kilo',
            pinned_client: 'kilo/7.9.0',
            tripped: false,
            code: '',
            field: '',
            tripped_at: 0,
            seq: 0,
            blocked_accounts: 0,
            blocked_models: [],
            unknown_sse_types: [],
          },
        },
      ],
      unreachable: [],
    }
    renderBanner()
    expect(container!.querySelector('[data-kilo-guard-banner]')).toBeNull()
  })

  it('lane 锁池时渲染红色告警横幅并支持确认后一键解除', () => {
    const confirm = vi.fn().mockReturnValue(true)
    Object.defineProperty(window, 'confirm', { configurable: true, value: confirm })
    mocks.data = {
      scope: 'kilo',
      tripped: true,
      workers: [
        {
          instance: 1,
          group: 'KILO',
          listen: '127.0.0.1:8081',
          control_routes_enabled: true,
          guard: {
            scope: 'kilo',
            pinned_client: 'kilo/7.9.0',
            tripped: true,
            code: 'http_400_client_version_drift',
            field: 'error_code',
            tripped_at: 1_797_855_811,
            seq: 3,
            blocked_accounts: 1,
            blocked_models: ['gpt-6.3-astra'],
            unknown_sse_types: [],
          },
        },
      ],
      unreachable: [],
    }

    renderBanner()
    const banner = container!.querySelector('[data-kilo-guard-banner="lane"]')
    expect(banner).not.toBeNull()
    expect(banner!.textContent).toContain('http_400_client_version_drift')
    expect(banner!.textContent).toContain('gpt-6.3-astra')

    const btn = container!.querySelector<HTMLButtonElement>('button')!
    act(() => {
      btn.click()
    })
    expect(confirm).toHaveBeenCalledTimes(1)
    expect(mocks.resetMutate).toHaveBeenCalledTimes(1)
  })

  it('仅有局部单号或模型隔离时渲染琥珀色 partial 告警横幅', () => {
    mocks.data = {
      scope: 'kilo',
      tripped: false,
      workers: [
        {
          instance: 1,
          group: 'KILO',
          listen: '127.0.0.1:8081',
          control_routes_enabled: true,
          guard: {
            scope: 'kilo',
            pinned_client: 'kilo/7.9.0',
            tripped: false,
            code: '',
            field: '',
            tripped_at: 0,
            seq: 1,
            blocked_accounts: 2,
            blocked_models: [],
            unknown_sse_types: [],
          },
        },
      ],
      unreachable: [],
    }

    renderBanner()
    const banner = container!.querySelector('[data-kilo-guard-banner="partial"]')
    expect(banner).not.toBeNull()
    expect(banner!.textContent).toContain('2')
  })

  it('重置后 worker 重启并在相同 seq 重新触发时重置按钮恢复可用，且展示不可达 worker 提示', () => {
    vi.spyOn(window, 'confirm').mockReturnValue(true)
    mocks.resetMutate.mockImplementation((_arg, opts) => {
      opts?.onSuccess?.()
    })
    const activeStatus: KiloGuardStatus = {
      scope: 'kilo',
      tripped: false,
      workers: [
        {
          instance: 1,
          group: 'KILO',
          listen: '127.0.0.1:8081',
          control_routes_enabled: false,
          guard: {
            scope: 'kilo',
            pinned_client: 'kilo/7.9.0',
            tripped: false,
            code: '',
            field: '',
            tripped_at: 0,
            seq: 1,
            blocked_accounts: 1,
            blocked_models: [],
            unknown_sse_types: [],
          },
        },
      ],
      unreachable: ['worker-2 (127.0.0.1:8082): connection refused'],
    }
    mocks.data = activeStatus
    renderBanner()

    expect(container!.querySelector('[data-kilo-guard-unreachable]')).not.toBeNull()
    expect(container!.querySelector('[data-kilo-guard-control-disabled]')).not.toBeNull()

    // 第一次点击重置 -> 按钮暂时禁用等待刷新
    const btn1 = container!.querySelector<HTMLButtonElement>('button')!
    act(() => {
      btn1.click()
    })
    expect(btn1.disabled).toBe(true)

    // 状态清零（banner 隐藏）
    mocks.data = {
      ...activeStatus,
      workers: [
        {
          ...activeStatus.workers[0],
          guard: { ...activeStatus.workers[0].guard!, blocked_accounts: 0, seq: 2 },
        },
      ],
      unreachable: [],
    }
    act(() => {
      root!.render(
        <I18nProvider>
          <KiloGuardBanner />
        </I18nProvider>,
      )
    })
    expect(container!.querySelector('[data-kilo-guard-banner]')).toBeNull()

    // worker 重启后再次在相同 seq=1 触发 1 个单号拦截 -> resetForKey 已清空，按钮必须恢复可点
    mocks.data = activeStatus
    act(() => {
      root!.render(
        <I18nProvider>
          <KiloGuardBanner />
        </I18nProvider>,
      )
    })
    const btn2 = container!.querySelector<HTMLButtonElement>('button')!
    expect(btn2.disabled).toBe(false)
  })
})
