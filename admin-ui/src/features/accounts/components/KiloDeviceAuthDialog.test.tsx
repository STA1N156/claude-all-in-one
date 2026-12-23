// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import axios from 'axios'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type {
  KiloDeviceAuthApprovedResult,
  KiloDeviceAuthPreviewResult,
  KiloDeviceAuthStartResult,
} from '../api'
import type { AccountRow } from '../types'
import { KiloDeviceAuthDialog } from './KiloDeviceAuthDialog'

const mocks = vi.hoisted(() => ({
  accounts: [] as AccountRow[],
  groups: [{ name: 'KILO', color: '#f97316', note: '' }],
  egressPool: [] as string[],
  settingsPending: false,
  startMutateAsync: vi.fn(),
  startReset: vi.fn(),
  pollMutateAsync: vi.fn(),
  commitMutateAsync: vi.fn(),
  commitPending: false,
  discardMutate: vi.fn(),
  createMutateAsync: vi.fn(),
}))

vi.mock('../hooks', () => ({
  useAccounts: () => ({ data: mocks.accounts }),
  useCreateAccount: () => ({ mutateAsync: mocks.createMutateAsync, isPending: false }),
  useKiloDeviceAuthStart: () => ({
    mutateAsync: mocks.startMutateAsync,
    reset: mocks.startReset,
    isPending: false,
  }),
  useKiloDeviceAuthPoll: () => ({ mutateAsync: mocks.pollMutateAsync, isPending: false }),
  useKiloDeviceAuthCommit: () => ({
    mutateAsync: mocks.commitMutateAsync,
    isPending: mocks.commitPending,
  }),
  useKiloDeviceAuthDiscard: () => ({ mutate: mocks.discardMutate, isPending: false }),
}))

vi.mock('@/features/groups/hooks', () => ({
  useGroups: () => ({ data: mocks.groups }),
}))

vi.mock('@/features/settings/hooks', () => ({
  useSettings: () => ({
    data: mocks.settingsPending ? undefined : { egress_pool: mocks.egressPool },
    isPending: mocks.settingsPending,
  }),
}))

vi.mock('@/features/egress-pool/hooks', () => ({
  useEgressPoolStatus: () => ({ data: { configured: false, online: false }, isPending: false, isError: false }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

function renderDialog(props: { open: boolean; reauthRow?: AccountRow | null; onClose: () => void }) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <I18nProvider>
        <KiloDeviceAuthDialog {...props} />
      </I18nProvider>,
    )
  })
}

function setInput(el: HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement, value: string) {
  const proto =
    el instanceof HTMLSelectElement
      ? HTMLSelectElement.prototype
      : el instanceof HTMLTextAreaElement
        ? HTMLTextAreaElement.prototype
        : HTMLInputElement.prototype
  Object.getOwnPropertyDescriptor(proto, 'value')!.set!.call(el, value)
  el.dispatchEvent(new Event(el instanceof HTMLSelectElement ? 'change' : 'input', { bubbles: true }))
}

beforeEach(() => {
  mocks.accounts = [
    {
      account_id: 'codex-pro-1',
      group_name: 'CODEX',
      provider: 'codex',
      max_concurrency: 1,
      priority: 100,
      disabled: false,
      extra: { email: 'pro@example.com', plan_type: 'pro' },
      created_at: 1,
    },
  ]
  mocks.egressPool = []
  mocks.settingsPending = false
  mocks.commitPending = false
  mocks.startMutateAsync.mockReset()
  mocks.startReset.mockReset()
  mocks.pollMutateAsync.mockReset()
  mocks.commitMutateAsync.mockReset()
  mocks.discardMutate.mockReset()
  mocks.createMutateAsync.mockReset()
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
  vi.restoreAllMocks()
})

describe('KiloDeviceAuthDialog (指定代理刷 RT 预览 / 上号 / 续签)', () => {
  it('指定一次性代理刷出 RT + DPoP 预览，支持查看完整 JSON 并确认上号', async () => {
    const onClose = vi.fn()
    mocks.startMutateAsync.mockResolvedValue({
      session_id: 'sess-123',
      user_code: 'ABCD-1234',
      verification_uri: 'https://app.kilo.ai/device',
      verification_uri_complete: 'https://app.kilo.ai/device?code=ABCD-1234',
      expires_in: 600,
      interval: 5,
      egress: 'http://***@203.0.113.10:443',
      reauth: false,
    } satisfies KiloDeviceAuthStartResult)
    const previewRes: KiloDeviceAuthPreviewResult = {
      status: 'preview',
      preview: true,
      commit_token: 'ct-abc',
      expires_in_sec: 600,
      provider: 'kilo',
      group: 'KILO',
      account_id: 'kilo-alice',
      suggested_account_id: 'kilo-alice',
      max_concurrency: 2,
      can_commit: true,
      commit_block_reason: null,
      proxy: 'http://***@203.0.113.10:443',
      egress: 'http://***@203.0.113.10:443',
      egress_from_pool: false,
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra', 'gpt-6.2-astra'],
      credentials: {
        refresh_token: 'kilo_rt_minted_secret_123456',
        dpop_key: 'MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg_fake',
        machine_id: '00000000-0000-4000-8000-000000000001',
        email: 'alice@kilo.ai',
        auth_json: {
          provider: 'kilo',
          refresh_token: 'kilo_rt_minted_secret_123456',
          dpop_key: 'MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg_fake',
        },
      },
    }
    mocks.pollMutateAsync.mockResolvedValue(previewRes)
    mocks.commitMutateAsync.mockResolvedValue({
      status: 'approved',
      reauth: false,
      account: {
        account_id: 'kilo-custom-1',
        group_name: 'KILO',
        provider: 'kilo',
        max_concurrency: 2,
        priority: 100,
        disabled: false,
        extra: {},
        created_at: 100,
        kilo_email: 'alice@kilo.ai',
      },
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra'],
    } satisfies KiloDeviceAuthApprovedResult)

    renderDialog({ open: true, onClose })

    // 未配置代理池且未填手动代理 -> 触发直连确认告警，开始按钮禁用
    const startBtn = document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!
    expect(document.querySelector('[data-kilo-direct-warning]')).not.toBeNull()
    expect(startBtn.disabled).toBe(true)

    // 填写指定一次性代理 URL -> 解除直连告警，选择关联 Codex 后发起授权
    const proxyInput = document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!
    const codexSelect = document.querySelector<HTMLSelectElement>('#kilo-link-codex')!
    act(() => {
      setInput(proxyInput, 'http://u:p@203.0.113.10:443')
      setInput(codexSelect, 'codex-pro-1')
    })
    expect(document.querySelector('[data-kilo-direct-warning]')).toBeNull()
    expect(startBtn.disabled).toBe(false)

    await act(async () => {
      startBtn.click()
      await Promise.resolve()
    })
    expect(mocks.startMutateAsync).toHaveBeenCalledWith(
      expect.objectContaining({
        proxy: 'http://u:p@203.0.113.10:443',
        linked_codex_account_id: 'codex-pro-1',
      }),
    )

    // 步骤 2：点击立即检查 -> 携带 preview: true 轮询进入步骤 3（RT + DPoP 预览）
    expect(document.querySelector('[data-kilo-user-code]')?.textContent).toBe('ABCD-1234')
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      await Promise.resolve()
    })
    expect(mocks.pollMutateAsync).toHaveBeenCalledWith({
      session_id: 'sess-123',
      preview: true,
    })

    // 步骤 3：展示 RT、DPoP Key、折叠 JSON 与确认上号表单
    expect(document.querySelector('[data-kilo-preview-rt]')?.textContent).toBe(
      'kilo_rt_minted_secret_123456',
    )
    expect(document.querySelector('[data-kilo-preview-dpop]')?.textContent).toContain('MIGHAgEA')
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-kilo-toggle-json]')!.click()
    })
    expect(document.querySelector('[data-kilo-preview-json]')?.textContent).toContain(
      'kilo_rt_minted_secret_123456',
    )

    // 修改账号 ID 并确认上号
    const commitIdInput = document.querySelector<HTMLInputElement>('[data-kilo-commit-account-id]')!
    act(() => {
      setInput(commitIdInput, 'kilo-custom-1')
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-commit-btn]')!.click()
      await Promise.resolve()
    })
    expect(mocks.commitMutateAsync).toHaveBeenCalledWith({
      commit_token: 'ct-abc',
      account_id: 'kilo-custom-1',
      max_concurrency: 2,
    })
    expect(document.querySelector('[data-kilo-approved-summary]')?.textContent).toContain(
      'kilo-custom-1',
    )
  })

  it('未绑 BYOK 时仍可复制刷出的 RT + DPoP，但禁止直接上号且关闭时调用 discard 清理会话', async () => {
    const onClose = vi.fn()
    mocks.startMutateAsync.mockResolvedValue({
      session_id: 'sess-nobyok',
      user_code: 'WXYZ-9999',
      verification_uri: 'https://app.kilo.ai/device',
      expires_in: 600,
      interval: 5,
      egress: 'direct',
      reauth: false,
    } satisfies KiloDeviceAuthStartResult)
    mocks.pollMutateAsync.mockResolvedValue({
      status: 'preview',
      preview: true,
      commit_token: 'ct-nobyok',
      expires_in_sec: 600,
      provider: 'kilo',
      group: '',
      account_id: 'kilo-nobyok',
      suggested_account_id: 'kilo-nobyok',
      max_concurrency: 2,
      can_commit: false,
      commit_block_reason: '该 Kilo 账号尚未绑定 BYOK，禁止写入号池',
      proxy: null,
      egress: 'direct',
      egress_from_pool: false,
      byok_model_count: 0,
      has_gpt_6_3_astra: false,
      byok_models: [],
      credentials: {
        refresh_token: 'kilo_rt_only_mint_999999',
        dpop_key: 'dpop_b64_key_999999',
        machine_id: '00000000-0000-4000-8000-000000000002',
      },
    } satisfies KiloDeviceAuthPreviewResult)

    renderDialog({ open: true, onClose })
    act(() => {
      document.querySelector<HTMLInputElement>('[data-kilo-allow-direct]')!.click()
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
      await Promise.resolve()
    })
    // P0-1 回归：egress_pool 为空且确认直连时，必须显式发 egress: 'direct'（绝不能发 'auto' 触发 400）
    expect(mocks.startMutateAsync).toHaveBeenCalledWith({
      max_concurrency: 2,
      priority: 100,
      egress: 'direct',
      allow_direct: true,
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      await Promise.resolve()
    })

    expect(document.querySelector('[data-kilo-preview-rt]')?.textContent).toBe(
      'kilo_rt_only_mint_999999',
    )
    expect(document.querySelector('[data-kilo-commit-blocked]')?.textContent).toContain('BYOK')
    expect(document.querySelector('[data-kilo-commit-btn]')).toBeNull()

    act(() => {
      document.querySelector<HTMLButtonElement>('[data-kilo-discard-btn]')!.click()
    })
    expect(mocks.discardMutate).toHaveBeenCalledWith({ commit_token: 'ct-nobyok' })
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('原位 30 天续签默认保留原出口代理，轮询不走 preview 直接原位更新', async () => {
    const onClose = vi.fn()
    const existingKilo: AccountRow = {
      account_id: 'kilo-prod-1',
      group_name: 'KILO',
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      disabled: false,
      extra: { proxy: 'http://***@203.0.113.10:443' },
      created_at: 100,
      kilo_linked_gpt_email: 'old@example.com',
      kilo_linked_gpt_plan: 'pro',
    }
    mocks.startMutateAsync.mockResolvedValue({
      session_id: 'sess-reauth',
      user_code: 'REAU-1111',
      verification_uri: 'https://app.kilo.ai/device',
      expires_in: 600,
      interval: 5,
      egress: 'http://***@203.0.113.10:443',
      reauth: true,
    } satisfies KiloDeviceAuthStartResult)
    mocks.pollMutateAsync.mockResolvedValue({
      status: 'approved',
      reauth: true,
      account: existingKilo,
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra'],
    } satisfies KiloDeviceAuthApprovedResult)

    renderDialog({ open: true, reauthRow: existingKilo, onClose })
    expect(document.querySelector('[data-kilo-direct-warning]')).toBeNull()
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
      await Promise.resolve()
    })
    expect(mocks.startMutateAsync.mock.calls[0][0]).toEqual({
      account_id: 'kilo-prod-1',
      reauth: true,
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      await Promise.resolve()
    })
    expect(mocks.pollMutateAsync).toHaveBeenCalledWith({ session_id: 'sess-reauth' })
    expect(document.querySelector('[data-kilo-approved-summary]')).not.toBeNull()
  })

  it('手动点按立即检查命中终态 502（terminal:true）后立即停止后台定时器，绝不被后续 404 覆盖真实错误', async () => {
    vi.useFakeTimers()
    try {
      const onClose = vi.fn()
      mocks.startMutateAsync.mockResolvedValue({
        session_id: 'sess-term502',
        user_code: 'FAIL-5020',
        verification_uri: 'https://app.kilo.ai/device',
        expires_in: 600,
        interval: 2,
        egress: 'http://***@203.0.113.10:443',
        reauth: false,
      } satisfies KiloDeviceAuthStartResult)
      const terminal502 = new axios.AxiosError(
        'Request failed with status code 502',
        'ERR_BAD_RESPONSE',
        undefined,
        undefined,
        {
          status: 502,
          statusText: 'Bad Gateway',
          headers: {},
          config: {} as never,
          data: {
            type: 'error',
            terminal: true,
            error: { message: 'Kilo gateway 令牌契约漂移 (invalid_grant / dpop)' },
          },
        },
      )
      mocks.pollMutateAsync.mockRejectedValueOnce(terminal502)

      renderDialog({ open: true, onClose })
      act(() => {
        setInput(
          document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
          'http://203.0.113.10:443',
        )
      })
      await act(async () => {
        document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
        await Promise.resolve()
      })

      await act(async () => {
        document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
        await Promise.resolve()
      })

      expect(mocks.pollMutateAsync).toHaveBeenCalledTimes(1)
      expect(document.body.textContent).toContain('令牌契约漂移')

      // 推进时间超过轮询间隔，确认后台定时器已彻底停掉，不再补发第二次 poll
      await act(async () => {
        vi.advanceTimersByTime(10_000)
        await Promise.resolve()
      })
      expect(mocks.pollMutateAsync).toHaveBeenCalledTimes(1)
      expect(document.body.textContent).toContain('令牌契约漂移')
    } finally {
      vi.useRealTimers()
    }
  })

  it('负优先级账号原位续签不被优先级校验拦住，且已删除 Codex 关联选项可显式清空', async () => {
    const onClose = vi.fn()
    mocks.startMutateAsync.mockResolvedValue({
      session_id: 'sess-neg',
      user_code: 'NEGP-0001',
      verification_uri: 'https://app.kilo.ai/device',
      expires_in: 600,
      interval: 5,
      egress: 'http://***@203.0.113.10:443',
      reauth: true,
    } satisfies KiloDeviceAuthStartResult)
    const negRow: AccountRow = {
      account_id: 'kilo-neg-1',
      group_name: 'KILO',
      provider: 'kilo',
      max_concurrency: 2,
      priority: -10,
      disabled: false,
      extra: { proxy: 'http://***@203.0.113.10:443' },
      created_at: 100,
      kilo_linked_codex_account_id: 'codex-deleted',
    }
    renderDialog({ open: true, reauthRow: negRow, onClose })

    const codexSelect = document.querySelector<HTMLSelectElement>('#kilo-link-codex')!
    expect(codexSelect.value).toBe('codex-deleted')
    expect(
      [...codexSelect.options].some((o) => o.value === 'codex-deleted'),
    ).toBe(true)

    act(() => {
      setInput(codexSelect, '')
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
      await Promise.resolve()
    })

    expect(mocks.startMutateAsync).toHaveBeenCalledTimes(1)
    expect(mocks.startMutateAsync.mock.calls[0][0]).toEqual({
      account_id: 'kilo-neg-1',
      reauth: true,
      linked_codex_account_id: '',
    })
  })

  it('支持折叠区直接粘贴刷出的 Kilo 凭据 JSON（白名单过滤并绑定指定代理）快速建号', async () => {
    const onClose = vi.fn()
    mocks.createMutateAsync.mockResolvedValue({} as AccountRow)

    renderDialog({ open: true, onClose })
    act(() => {
      setInput(
        document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
        'http://u:p@203.0.113.10:443',
      )
      setInput(document.querySelector<HTMLSelectElement>('#kilo-group')!, 'KILO')
      document.querySelector<HTMLButtonElement>('[data-kilo-paste-toggle]')!.click()
    })

    const pasteArea = document.querySelector<HTMLTextAreaElement>('[data-kilo-paste-json]')!
    act(() => {
      setInput(
        pasteArea,
        JSON.stringify({
          provider: 'kilo',
          refresh_token: 'kilo_rt_pasted_1234',
          dpop_key: 'MIGH_pasted_dpop_key',
          machine_id: '00000000-0000-4000-8000-000000000099',
          email: 'minted@kilo.ai',
          egress_lease_id: 'should-be-stripped',
          proxy: 'http://evil-override:80',
        }),
      )
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-paste-submit]')!.click()
      await Promise.resolve()
    })

    expect(mocks.createMutateAsync).toHaveBeenCalledTimes(1)
    expect(mocks.createMutateAsync.mock.calls[0][0]).toEqual({
      account_id: 'kilo-minted',
      group: 'KILO',
      provider: 'kilo',
      max_concurrency: 2,
      priority: 100,
      extra: {
        refresh_token: 'kilo_rt_pasted_1234',
        dpop_key: 'MIGH_pasted_dpop_key',
        machine_id: '00000000-0000-4000-8000-000000000099',
        email: 'minted@kilo.ai',
        proxy: 'http://u:p@203.0.113.10:443',
      },
    })
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('直接粘贴直连 Kilo 凭据确认 allow_direct 时传 allow_direct: true，且预览上号支持修改 group 与 priority', async () => {
    const onClose = vi.fn()
    mocks.groups = [
      { name: 'KILO', color: '#f97316', note: '' },
      { name: 'KILO_VIP', color: '#22c55e', note: '' },
    ]
    mocks.createMutateAsync.mockResolvedValue({} as AccountRow)

    renderDialog({ open: true, onClose })
    act(() => {
      document.querySelector<HTMLInputElement>('[data-kilo-allow-direct]')!.click()
      document.querySelector<HTMLButtonElement>('[data-kilo-paste-toggle]')!.click()
    })
    act(() => {
      setInput(
        document.querySelector<HTMLTextAreaElement>('[data-kilo-paste-json]')!,
        JSON.stringify({
          refresh_token: 'kilo_rt_direct_paste_1234',
          dpop_key: 'MIGH_direct_dpop_key',
          email: 'direct@kilo.ai',
        }),
      )
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-paste-submit]')!.click()
      await Promise.resolve()
    })
    expect(mocks.createMutateAsync).toHaveBeenCalledWith(
      expect.objectContaining({
        account_id: 'kilo-direct',
        provider: 'kilo',
        egress: 'direct',
        allow_direct: true,
      }),
    )

    // 再测试预览步骤覆盖 group 与 priority
    if (root) act(() => root!.unmount())
    container?.remove()
    mocks.startMutateAsync.mockResolvedValueOnce({
      session_id: 'sess-gp',
      user_code: 'GP01-2345',
      verification_uri: 'https://app.kilo.ai/device',
      expires_in: 600,
      interval: 5,
      egress: 'http://***@203.0.113.10:443',
      reauth: false,
    } satisfies KiloDeviceAuthStartResult)
    mocks.pollMutateAsync.mockResolvedValueOnce({
      status: 'preview',
      preview: true,
      commit_token: 'ct-gp',
      expires_in_sec: 600,
      provider: 'kilo',
      group: 'KILO',
      account_id: 'kilo-gp',
      suggested_account_id: 'kilo-gp',
      max_concurrency: 2,
      can_commit: true,
      commit_block_reason: null,
      proxy: 'http://***@203.0.113.10:443',
      egress: 'http://***@203.0.113.10:443',
      egress_from_pool: false,
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra'],
      credentials: {
        refresh_token: 'kilo_rt_gp_1234',
        dpop_key: 'MIGH_gp_dpop_key',
        machine_id: '00000000-0000-4000-8000-000000000088',
      },
    } satisfies KiloDeviceAuthPreviewResult)
    mocks.commitMutateAsync.mockResolvedValueOnce({
      status: 'approved',
      reauth: false,
      account: {
        account_id: 'kilo-gp',
        group_name: 'KILO_VIP',
        provider: 'kilo',
        max_concurrency: 4,
        priority: 10,
        disabled: false,
        extra: {},
        created_at: 100,
      },
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra'],
    } satisfies KiloDeviceAuthApprovedResult)

    renderDialog({ open: true, onClose })
    act(() => {
      setInput(
        document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
        'http://203.0.113.10:443',
      )
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
      await Promise.resolve()
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      await Promise.resolve()
    })
    act(() => {
      setInput(document.querySelector<HTMLSelectElement>('[data-kilo-commit-group]')!, 'KILO_VIP')
      setInput(document.querySelector<HTMLInputElement>('[data-kilo-commit-priority]')!, '10')
      setInput(document.querySelector<HTMLInputElement>('#kilo-commit-concurrency')!, '4')
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-commit-btn]')!.click()
      await Promise.resolve()
    })
    expect(mocks.commitMutateAsync).toHaveBeenCalledWith({
      commit_token: 'ct-gp',
      account_id: 'kilo-gp',
      max_concurrency: 4,
      group: 'KILO_VIP',
      priority: 10,
    })
  })

  it('Round-2 P1-6 回归：弹窗在 settings 加载中打开，加载出非空 egress_pool 后自动切到 auto 而非卡死 direct', () => {
    const onClose = vi.fn()
    mocks.settingsPending = true
    mocks.egressPool = []

    renderDialog({ open: true, onClose })
    // settings 加载中不误弹直连警告，且按钮禁用等待加载
    expect(document.querySelector('[data-kilo-direct-warning]')).toBeNull()
    expect(document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.disabled).toBe(true)

    // settings 加载完成返回非空代理池 -> 自动归一化到 auto 且允许直接发起
    mocks.settingsPending = false
    mocks.egressPool = ['http://1.2.3.4:8080']
    act(() => {
      root!.render(
        <I18nProvider>
          <KiloDeviceAuthDialog open onClose={onClose} />
        </I18nProvider>,
      )
    })
    expect(document.querySelector('[data-kilo-direct-warning]')).toBeNull()
    const select = document.querySelector<HTMLSelectElement>('#kilo-egress')!
    expect(select.value).toBe('auto')
    expect(document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.disabled).toBe(false)
  })

  it('Round-2 P1-4 回归：终态 409（terminal:true）立即停止轮询并展示真实并发冲突错误', async () => {
    vi.useFakeTimers()
    try {
      const onClose = vi.fn()
      mocks.startMutateAsync.mockResolvedValue({
        session_id: 'sess-term409',
        user_code: 'CONF-4090',
        verification_uri: 'https://app.kilo.ai/device',
        expires_in: 600,
        interval: 2,
        egress: 'http://***@203.0.113.10:443',
        reauth: true,
      } satisfies KiloDeviceAuthStartResult)
      const terminal409 = new axios.AxiosError(
        'Conflict',
        'ERR_BAD_REQUEST',
        undefined,
        undefined,
        {
          status: 409,
          statusText: 'Conflict',
          headers: {},
          config: {} as never,
          data: {
            type: 'error',
            terminal: true,
            error: { message: '目标 kilo 账号的出口代理在续签期间已发生并发变更' },
          },
        },
      )
      mocks.pollMutateAsync.mockRejectedValueOnce(terminal409)

      const existingKilo: AccountRow = {
        account_id: 'kilo-reauth-409',
        group_name: 'KILO',
        provider: 'kilo',
        max_concurrency: 2,
        priority: 100,
        disabled: false,
        extra: { proxy: 'http://***@203.0.113.10:443' },
        created_at: 100,
      }
      renderDialog({ open: true, reauthRow: existingKilo, onClose })
      await act(async () => {
        document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
        await Promise.resolve()
      })
      await act(async () => {
        document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
        await Promise.resolve()
      })
      expect(mocks.pollMutateAsync).toHaveBeenCalledTimes(1)
      expect(document.body.textContent).toContain('出口代理在续签期间已发生并发变更')

      await act(async () => {
        vi.advanceTimersByTime(10_000)
        await Promise.resolve()
      })
      expect(mocks.pollMutateAsync).toHaveBeenCalledTimes(1)
    } finally {
      vi.useRealTimers()
    }
  })

  it('Round-2 P1-5 回归：commit 提交进行中按 Escape 不关闭弹窗也不误发 /discard', async () => {
    const onClose = vi.fn()
    mocks.startMutateAsync.mockResolvedValue({
      session_id: 'sess-commit-lock',
      user_code: 'LOCK-1234',
      verification_uri: 'https://app.kilo.ai/device',
      expires_in: 600,
      interval: 5,
      egress: 'http://***@203.0.113.10:443',
      reauth: false,
    } satisfies KiloDeviceAuthStartResult)
    mocks.pollMutateAsync.mockResolvedValue({
      status: 'preview',
      preview: true,
      commit_token: 'ct-lock',
      expires_in_sec: 600,
      provider: 'kilo',
      group: 'KILO',
      account_id: 'kilo-lock',
      suggested_account_id: 'kilo-lock',
      max_concurrency: 2,
      can_commit: true,
      commit_block_reason: null,
      proxy: 'http://***@203.0.113.10:443',
      egress: 'http://***@203.0.113.10:443',
      egress_from_pool: true,
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra'],
      credentials: {
        refresh_token: 'kilo_rt_lock',
        dpop_key: 'dpop_lock',
        machine_id: '00000000-0000-4000-8000-000000000003',
      },
    } satisfies KiloDeviceAuthPreviewResult)

    renderDialog({ open: true, onClose })
    act(() => {
      setInput(
        document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
        'http://203.0.113.10:443',
      )
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
      await Promise.resolve()
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      await Promise.resolve()
    })

    // 模拟 commit 正在进行中，按 Escape 不得关闭或触发 discard
    mocks.commitPending = true
    act(() => {
      root!.render(
        <I18nProvider>
          <KiloDeviceAuthDialog open onClose={onClose} />
        </I18nProvider>,
      )
    })
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    })
    expect(onClose).not.toHaveBeenCalled()
    expect(mocks.discardMutate).not.toHaveBeenCalled()
  })

  it('Round-3 P1-1 回归：open=true 状态下直接卸载时，在途 start resolve 与 commit reject 均触发防御性 /discard', async () => {
    const onClose = vi.fn()
    let resolveStart!: (res: KiloDeviceAuthStartResult) => void
    mocks.startMutateAsync.mockImplementationOnce(
      () =>
        new Promise<KiloDeviceAuthStartResult>((resolve) => {
          resolveStart = resolve
        }),
    )

    // 场景 A：/start 在途时直接卸载组件 -> resolve 后必须立即 /discard 新会话
    renderDialog({ open: true, onClose })
    act(() => {
      setInput(
        document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
        'http://203.0.113.10:443',
      )
    })
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
    })
    act(() => {
      root!.unmount()
    })
    root = null
    await act(async () => {
      resolveStart({
        session_id: 'sess-orphan-start',
        user_code: 'ORPH-0001',
        verification_uri: 'https://app.kilo.ai/device',
        expires_in: 600,
        interval: 5,
        egress: 'http://***@203.0.113.10:443',
        reauth: false,
      })
      await Promise.resolve()
    })
    expect(mocks.discardMutate).toHaveBeenCalledWith({ session_id: 'sess-orphan-start' })

    // 场景 B：/commit 在途时直接卸载组件 -> reject（后端回插预览）必须补发防御性 /discard
    mocks.discardMutate.mockReset()
    mocks.startMutateAsync.mockResolvedValueOnce({
      session_id: 'sess-orphan-commit',
      user_code: 'ORPH-0002',
      verification_uri: 'https://app.kilo.ai/device',
      expires_in: 600,
      interval: 5,
      egress: 'http://***@203.0.113.10:443',
      reauth: false,
    } satisfies KiloDeviceAuthStartResult)
    mocks.pollMutateAsync.mockResolvedValueOnce({
      status: 'preview',
      preview: true,
      commit_token: 'ct-orphan-unmount',
      expires_in_sec: 600,
      provider: 'kilo',
      group: 'KILO',
      account_id: 'kilo-orphan',
      suggested_account_id: 'kilo-orphan',
      max_concurrency: 2,
      can_commit: true,
      commit_block_reason: null,
      proxy: 'http://***@203.0.113.10:443',
      egress: 'http://***@203.0.113.10:443',
      egress_from_pool: true,
      byok_model_count: 10,
      has_gpt_6_3_astra: true,
      byok_models: ['gpt-6.3-astra'],
      credentials: {
        refresh_token: 'kilo_rt_orphan',
        dpop_key: 'dpop_orphan',
        machine_id: '00000000-0000-4000-8000-000000000004',
      },
    } satisfies KiloDeviceAuthPreviewResult)
    let rejectCommit!: (err: unknown) => void
    mocks.commitMutateAsync.mockImplementationOnce(
      () =>
        new Promise<KiloDeviceAuthApprovedResult>((_resolve, reject) => {
          rejectCommit = reject
        }),
    )

    renderDialog({ open: true, onClose })
    act(() => {
      setInput(
        document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
        'http://203.0.113.10:443',
      )
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
      await Promise.resolve()
    })
    await act(async () => {
      document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      await Promise.resolve()
    })
    act(() => {
      document.querySelector<HTMLButtonElement>('[data-kilo-commit-btn]')!.click()
    })
    act(() => {
      root!.unmount()
    })
    root = null
    mocks.discardMutate.mockClear()
    await act(async () => {
      rejectCommit(new Error('conflict'))
      await Promise.resolve()
    })
    expect(mocks.discardMutate).toHaveBeenCalledWith({ commit_token: 'ct-orphan-unmount' })
  })

  it('Round-3 P1-2 回归：旧会话在途 poll 过期返回 410 时，绝不掐死新会话的自动轮询与立即检查按钮', async () => {
    vi.useFakeTimers()
    try {
      const onClose = vi.fn()
      let startSeq = 0
      mocks.startMutateAsync.mockImplementation(async () => {
        startSeq += 1
        return {
          session_id: `sess-gen-${startSeq}`,
          user_code: `GEN0-000${startSeq}`,
          verification_uri: 'https://app.kilo.ai/device',
          expires_in: 600,
          interval: 2,
          egress: 'http://***@203.0.113.10:443',
          reauth: false,
        } satisfies KiloDeviceAuthStartResult
      })
      let rejectOldPoll!: (err: unknown) => void
      mocks.pollMutateAsync
        .mockImplementationOnce(
          () =>
            new Promise((_resolve, reject) => {
              rejectOldPoll = reject
            }),
        )
        .mockResolvedValue({
          status: 'pending',
          interval: 2,
          expires_in_remaining: 590,
        })

      renderDialog({ open: true, onClose })
      act(() => {
        setInput(
          document.querySelector<HTMLInputElement>('[data-kilo-manual-proxy]')!,
          'http://203.0.113.10:443',
        )
      })
      await act(async () => {
        document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
        await Promise.resolve()
      })
      // 触发会话 1 的在途 poll
      act(() => {
        document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
      })
      expect(mocks.pollMutateAsync).toHaveBeenCalledWith({
        session_id: 'sess-gen-1',
        preview: true,
      })

      // 趁会话 1 轮询挂起，点重新发起并启动会话 2
      act(() => {
        const buttons = [...document.querySelectorAll<HTMLButtonElement>('button')]
        const restartBtn = buttons.find((b) => b.textContent?.includes('重新发起'))!
        restartBtn.click()
      })
      await act(async () => {
        document.querySelector<HTMLButtonElement>('[data-kilo-start-btn]')!.click()
        await Promise.resolve()
      })
      expect(document.querySelector('[data-kilo-user-code]')?.textContent).toBe('GEN0-0002')

      // 旧会话 1 的挂起 poll 此时以 410 GONE 返回
      await act(async () => {
        rejectOldPoll(
          new axios.AxiosError('Gone', 'ERR_BAD_REQUEST', undefined, undefined, {
            status: 410,
            statusText: 'Gone',
            headers: {},
            config: {} as never,
            data: { status: 'expired', error: 'Device Code 会话已取消' },
          }),
        )
        await Promise.resolve()
      })

      // 推进定时器 2s：会话 2 的自动轮询必须正常触发（未被会话 1 的旧回调掐死）
      await act(async () => {
        vi.advanceTimersByTime(2_100)
        await Promise.resolve()
      })
      expect(mocks.pollMutateAsync).toHaveBeenCalledWith({
        session_id: 'sess-gen-2',
        preview: true,
      })

      // 手动点击立即检查也必须正常触发（pollStoppedRef 未被污染）
      const callsBeforeClick = mocks.pollMutateAsync.mock.calls.length
      await act(async () => {
        document.querySelector<HTMLButtonElement>('[data-kilo-poll-now]')!.click()
        await Promise.resolve()
      })
      expect(mocks.pollMutateAsync.mock.calls.length).toBe(callsBeforeClick + 1)
    } finally {
      vi.useRealTimers()
    }
  })
})
