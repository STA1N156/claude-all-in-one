// @vitest-environment happy-dom
import { AxiosError, type InternalAxiosRequestConfig } from 'axios'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'
import type { GroupRow } from '@/features/groups/types'

import type {
  OAuthCommitPayload,
  OAuthDiscardPayload,
  OAuthPreviewResult,
  OAuthProvider,
  OAuthStartPayload,
  OAuthStartResult,
} from '../api'
import type { AccountRow } from '../types'
import {
  OAuthAccountDialog,
  isCodexOAuthGroup,
  isGooglePlanOAuthGroup,
  isNonDarioOAuthGroup,
  resolveReauthEgress,
} from './OAuthAccountDialog'

type StartCall = {
  payload: OAuthStartPayload
  onSuccess?: (res: OAuthStartResult) => void
  onError?: (err: unknown) => void
}

const mockState = vi.hoisted(() => ({
  accounts: [] as AccountRow[],
  groups: [] as GroupRow[],
  egressPool: [] as string[],
  startCalls: [] as StartCall[],
  startPending: false,
  completeMutate: vi.fn(),
  completePreviewMutate: vi.fn(),
  completePreviewReset: vi.fn(),
  commitMutate: vi.fn(),
  discardMutate: vi.fn(),
  createMutate: vi.fn(),
}))

vi.mock('../hooks', () => ({
  useAccounts: () => ({ data: mockState.accounts }),
  useOAuthStart: () => ({
    isPending: mockState.startPending,
    reset: vi.fn(),
    mutate: (
      payload: OAuthStartPayload,
      opts?: { onSuccess?: (res: OAuthStartResult) => void; onError?: (err: unknown) => void },
    ) => {
      mockState.startCalls.push({ payload, onSuccess: opts?.onSuccess, onError: opts?.onError })
    },
  }),
  useOAuthComplete: () => ({
    isPending: false,
    reset: vi.fn(),
    mutate: (...args: unknown[]) => mockState.completeMutate(...args),
  }),
  useOAuthCompletePreview: () => ({
    isPending: false,
    reset: (...args: unknown[]) => mockState.completePreviewReset(...args),
    mutate: (...args: unknown[]) => mockState.completePreviewMutate(...args),
  }),
  useOAuthCommit: () => ({
    isPending: false,
    reset: vi.fn(),
    mutate: (...args: unknown[]) => mockState.commitMutate(...args),
  }),
  useOAuthDiscard: () => ({
    isPending: false,
    mutate: (...args: unknown[]) => mockState.discardMutate(...args),
  }),
  useCreateAccount: () => ({
    isPending: false,
    mutate: (...args: unknown[]) => mockState.createMutate(...args),
  }),
}))

vi.mock('@/features/groups/hooks', () => ({
  useGroups: () => ({ data: mockState.groups }),
}))

vi.mock('@/features/nodes/hooks', () => ({
  useNodes: () => ({ data: { nodes: [] } }),
}))

vi.mock('@/features/settings/hooks', () => ({
  useSettings: () => ({ data: { egress_pool: mockState.egressPool } }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

const makeRow = (
  account_id: string,
  provider: string,
  group_name: string,
  extra: Record<string, unknown> = {},
): AccountRow => ({
  account_id,
  group_name,
  provider,
  max_concurrency: 2,
  priority: 100,
  disabled: false,
  extra,
  created_at: 1,
  groups: [],
})

const makeGroup = (name: string, note = ''): GroupRow => ({
  name,
  color: '',
  note,
  account_count: 0,
  key_count: 0,
  created_at: 1,
  member_count: 0,
})

function renderDialog(props: {
  open: boolean
  reauthRow?: AccountRow | null
  reauthProvider?: OAuthProvider
  onClose?: () => void
}) {
  if (!container) {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  }
  act(() => {
    root!.render(
      <I18nProvider>
        <OAuthAccountDialog
          open={props.open}
          reauthRow={props.reauthRow ?? null}
          reauthProvider={props.reauthProvider}
          onClose={props.onClose ?? vi.fn()}
        />
      </I18nProvider>,
    )
  })
}

function selectGroup(value: string) {
  const select = document.querySelector<HTMLSelectElement>('#oauth-group')!
  act(() => {
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!.call(select, value)
    select.dispatchEvent(new Event('change', { bubbles: true }))
  })
}

function selectEgress(value: string) {
  const select = document.querySelector<HTMLSelectElement>('#oauth-egress')!
  act(() => {
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')!.set!.call(select, value)
    select.dispatchEvent(new Event('change', { bubbles: true }))
  })
}

beforeEach(() => {
  localStorage.clear()
  mockState.accounts = []
  mockState.groups = []
  mockState.egressPool = []
  mockState.startCalls = []
  mockState.startPending = false
  mockState.completeMutate.mockReset()
  mockState.completePreviewMutate.mockReset()
  mockState.completePreviewReset.mockReset()
  mockState.commitMutate.mockReset()
  mockState.discardMutate.mockReset()
  mockState.createMutate.mockReset()
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('OAuthAccountDialog', () => {
  it('reauth 竞态保护：关闭重开或切换账号后，过期 start 响应不会覆盖新账号的 authorizeUrl 与 state', () => {
    const rowA = makeRow('gp-a', 'google-plan', 'GOOGLE_PLAN', { proxy: 'socks5://u:***@home-a:1080' })
    const rowB = makeRow('gp-b', 'google-plan', 'GOOGLE_PLAN', { proxy: 'socks5://u:***@home-b:1080' })

    renderDialog({ open: true, reauthRow: rowA })
    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toEqual({ account_id: 'gp-a', reauth: true })
    expect(document.querySelector('[data-oauth-reauth-egress="proxy"]')?.textContent).toContain(
      'socks5://u:***@home-a:1080',
    )
    const callA = mockState.startCalls[0]

    // 尚未返回就关闭并切到账号 B
    renderDialog({ open: false, reauthRow: null })
    renderDialog({ open: true, reauthRow: rowB })
    expect(mockState.startCalls).toHaveLength(2)
    expect(mockState.startCalls[1].payload).toEqual({ account_id: 'gp-b', reauth: true })
    const callB = mockState.startCalls[1]

    // 账号 B 先返回
    act(() => {
      callB.onSuccess?.({
        provider: 'google-plan',
        authorize_url: 'https://accounts.google.com/auth?acct=b',
        state: 'state-b',
        expires_in_sec: 600,
        reauth: true,
      })
    })
    const link = () => document.querySelector<HTMLAnchorElement>('a[target="_blank"]')
    expect(link()?.getAttribute('href')).toBe('https://accounts.google.com/auth?acct=b')

    // 过期的账号 A 响应后到达：必须被忽略
    act(() => {
      callA.onSuccess?.({
        provider: 'google-plan',
        authorize_url: 'https://accounts.google.com/auth?acct=a-stale',
        state: 'state-a-stale',
        expires_in_sec: 600,
        reauth: true,
      })
    })
    expect(link()?.getAttribute('href')).toBe('https://accounts.google.com/auth?acct=b')
  })

  it('reauth 步骤 2 展示独立就绪提示与绑定出口代理，点「重新生成」直接重新发起 startReauth', () => {
    const gpRow = makeRow('gp-1', 'google-plan', 'GOOGLE_PLAN', { proxy: 'http://u:***@gp-exit:8080' })
    renderDialog({ open: true, reauthRow: gpRow })

    // 步骤 1 正在生成提示 + 展示账号绑定代理
    expect(document.body.textContent).toContain('正在为账号 gp-1 生成续签链接')
    expect(document.querySelector('[data-oauth-reauth-egress="proxy"]')?.textContent).toContain(
      'http://u:***@gp-exit:8080',
    )

    act(() => {
      mockState.startCalls[0].onSuccess?.({
        provider: 'google-plan',
        authorize_url: 'https://accounts.google.com/auth?v=1',
        state: 'state-1',
        expires_in_sec: 600,
        reauth: true,
      })
    })

    // 步骤 2 切换为就绪提示，不再停留在“正在生成…”，并继续展示出口代理
    expect(document.body.textContent).toContain('已为账号 gp-1 生成续签链接')
    expect(document.body.textContent).not.toContain('正在为账号 gp-1 生成续签链接')
    expect(document.querySelector('[data-oauth-reauth-egress="proxy"]')?.textContent).toContain(
      'http://u:***@gp-exit:8080',
    )
    expect(document.querySelector('a[href="https://accounts.google.com/auth?v=1"]')).not.toBeNull()

    // 点「重新生成」直接再次调用 startMutation({ account_id: 'gp-1', reauth: true })
    const restartBtn = Array.from(document.querySelectorAll('button')).find((b) => b.textContent === '重新生成')!
    expect(restartBtn).toBeDefined()
    act(() => {
      restartBtn.click()
    })
    expect(mockState.startCalls).toHaveLength(2)
    expect(mockState.startCalls[1].payload).toEqual({ account_id: 'gp-1', reauth: true })

    act(() => {
      mockState.startCalls[1].onSuccess?.({
        provider: 'google-plan',
        authorize_url: 'https://accounts.google.com/auth?v=2',
        state: 'state-2',
        expires_in_sec: 600,
        reauth: true,
      })
    })
    expect(document.querySelector('a[href="https://accounts.google.com/auth?v=2"]')).not.toBeNull()
  })

  it('选择 google-plan 或未知空自定义组时隐藏 .credentials.json 粘贴旁路，选 dario 或未分组时保留（L1 fail-closed）', () => {
    mockState.accounts = [
      makeRow('dario-1', 'claude-dario', 'DARIO'),
      makeRow('gp-1', 'google-plan', 'CUSTOM_ULTRA'),
    ]
    mockState.groups = [
      makeGroup('DARIO'),
      makeGroup('CUSTOM_ULTRA'),
      makeGroup('GOOGLE_PLAN'),
      makeGroup('EMPTY_CUSTOM'),
    ]

    renderDialog({ open: true, reauthRow: null })

    // 默认未分组：可见
    expect(document.body.textContent).toContain('已经有 .credentials.json？')

    // 选 DARIO：可见
    selectGroup('DARIO')
    expect(document.body.textContent).toContain('已经有 .credentials.json？')

    // 选含 google-plan 账号的自定义组名：隐藏
    selectGroup('CUSTOM_ULTRA')
    expect(document.body.textContent).not.toContain('已经有 .credentials.json？')

    // 选空但命名的 GOOGLE_PLAN 组：隐藏
    selectGroup('GOOGLE_PLAN')
    expect(document.body.textContent).not.toContain('已经有 .credentials.json？')

    // 选未知空自定义组（无法确认为 claude-dario）：fail-closed 隐藏，避免把 dario 凭据写进空 3P/AGY 组
    selectGroup('EMPTY_CUSTOM')
    expect(document.body.textContent).not.toContain('已经有 .credentials.json？')

    // 切回 DARIO：恢复可见
    selectGroup('DARIO')
    expect(document.body.textContent).toContain('已经有 .credentials.json？')
  })

  it('isNonDarioOAuthGroup 对未知空自定义组 fail-closed，准确区分 dario / google-plan / agy 组', () => {
    const accounts = [
      makeRow('d1', 'claude-dario', 'DARIO'),
      makeRow('g1', 'google-plan', 'GP_PROD'),
      makeRow('a1', 'agy', 'AGY'),
    ]
    const groups = [
      makeGroup('DARIO'),
      makeGroup('DARIO_NEW'),
      makeGroup('CUSTOM_DARIO_NOTE', 'claude-dario pool'),
      makeGroup('GP_PROD'),
      makeGroup('NEW_EMPTY_GP', 'Google Plan Ultra 3P pool'),
      makeGroup('GOOGLE_PLAN'),
      makeGroup('EMPTY_UNKNOWN'),
    ]
    expect(isNonDarioOAuthGroup('', accounts, groups)).toBe(false)
    expect(isNonDarioOAuthGroup('DARIO', accounts, groups)).toBe(false)
    expect(isNonDarioOAuthGroup('DARIO_NEW', accounts, groups)).toBe(false)
    expect(isNonDarioOAuthGroup('CUSTOM_DARIO_NOTE', accounts, groups)).toBe(false)
    expect(isNonDarioOAuthGroup('GP_PROD', accounts, groups)).toBe(true)
    expect(isNonDarioOAuthGroup('AGY', accounts, groups)).toBe(true)
    expect(isNonDarioOAuthGroup('GOOGLE_PLAN', accounts, groups)).toBe(true)
    expect(isNonDarioOAuthGroup('NEW_EMPTY_GP', accounts, groups)).toBe(true)
    // 空自定义组名称/备注未标明 claude-dario -> fail-closed 返回 true（禁止暴露 dario 旁路）
    expect(isNonDarioOAuthGroup('EMPTY_UNKNOWN', accounts, groups)).toBe(true)
    // 未分组若已有纯非 dario 账号，同样隐藏旁路
    expect(isNonDarioOAuthGroup('', [makeRow('g0', 'google-plan', '')], groups)).toBe(true)

    expect(isGooglePlanOAuthGroup('GP_PROD', accounts, groups)).toBe(true)
    expect(isGooglePlanOAuthGroup('GOOGLE_PLAN', accounts, groups)).toBe(true)
    expect(isGooglePlanOAuthGroup('NEW_EMPTY_GP', accounts, groups)).toBe(true)
    expect(isGooglePlanOAuthGroup('DARIO', accounts, groups)).toBe(false)
  })

  it('AGY 账号绑定 3P 授权（有绑定代理）：展示继承宿主代理与绑定文案（中英文），自动发起 start', () => {
    const agyUnbound: AccountRow = {
      ...makeRow('agy-bind-1', 'agy', 'AGY', { proxy: 'socks5://u:***@agy-host:1080' }),
      google_plan_bound: false,
    }
    renderDialog({ open: true, reauthRow: agyUnbound, reauthProvider: 'google-plan' })

    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toEqual({
      account_id: 'agy-bind-1',
      reauth: true,
      provider: 'google-plan',
    })
    expect(document.body.textContent).toContain('绑定 3P 授权 · agy-bind-1')
    expect(document.body.textContent).toContain('绑定链接')
    const egressBox = document.querySelector('[data-oauth-reauth-egress="proxy"]')!
    expect(egressBox.textContent).toContain('继承宿主代理')
    expect(egressBox.textContent).toContain('socks5://u:***@agy-host:1080')

    act(() => {
      mockState.startCalls[0].onSuccess?.({
        provider: 'google-plan',
        authorize_url: 'https://accounts.google.com/auth?bind=1',
        state: 'state-bind',
        expires_in_sec: 600,
        reauth: true,
      })
    })
    expect(document.body.textContent).toContain('完成绑定')

    // 切换英文验证
    act(() => root!.unmount())
    root = null
    container?.remove()
    container = null
    localStorage.setItem('caioLang', 'en')
    renderDialog({ open: true, reauthRow: agyUnbound, reauthProvider: 'google-plan' })
    expect(document.body.textContent).toContain('Bind 3P Authorization · agy-bind-1')
    expect(document.querySelector('[data-oauth-reauth-egress="proxy"]')?.textContent).toContain(
      'Inherited host proxy',
    )
  })

  it('AGY 账号 3P 7 天续签（AGY 已关 + 独立 3P 代理）：展示 3P 独立代理，重生成保持 provider', () => {
    const agyBound: AccountRow = {
      ...makeRow('agy-reauth-1', 'agy', 'AGY', {
        proxy: 'socks5://u:***@agy-host:1080',
        google_plan_proxy: 'http://u:***@gp-only:8080',
      }),
      google_plan_bound: true,
      agy_disabled: true,
    }
    renderDialog({ open: true, reauthRow: agyBound, reauthProvider: 'google-plan' })

    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toEqual({
      account_id: 'agy-reauth-1',
      reauth: true,
      provider: 'google-plan',
    })
    expect(document.body.textContent).toContain('3P 7 天续签 · agy-reauth-1')
    const egressBox = document.querySelector('[data-oauth-reauth-egress="proxy"]')!
    expect(egressBox.textContent).toContain('3P 独立代理')
    expect(egressBox.textContent).toContain('http://u:***@gp-only:8080')

    act(() => {
      mockState.startCalls[0].onSuccess?.({
        provider: 'google-plan',
        authorize_url: 'https://accounts.google.com/auth?reauth=1',
        state: 'state-reauth',
        expires_in_sec: 600,
        reauth: true,
      })
    })
    expect(document.body.textContent).toContain('完成 3P 续签')

    const restartBtn = Array.from(document.querySelectorAll('button')).find((b) => b.textContent === '重新生成')!
    act(() => restartBtn.click())
    expect(mockState.startCalls).toHaveLength(2)
    expect(mockState.startCalls[1].payload).toEqual({
      account_id: 'agy-reauth-1',
      reauth: true,
      provider: 'google-plan',
    })
  })

  it('H1 无代理阻断：AGY 绑定/续签 3P 或独立 3P 续签若账号未绑定代理，不自动发 start，展示醒目告警且需勾选确认', () => {
    const agyNoProxy: AccountRow = { ...makeRow('agy-noproxy', 'agy', 'AGY'), google_plan_bound: false }
    renderDialog({ open: true, reauthRow: agyNoProxy, reauthProvider: 'google-plan' })

    // 绝不静默自动发起 oauth_start
    expect(mockState.startCalls).toHaveLength(0)
    const warning = document.querySelector('[data-oauth-no-proxy-warning]')!
    expect(warning).not.toBeNull()
    expect(warning.textContent).toContain('未绑定专属出口代理')

    const confirmBtn = document.querySelector<HTMLButtonElement>('[data-oauth-confirm-no-proxy]')!
    expect(confirmBtn.disabled).toBe(true)

    // 勾选显式风险确认后才解锁按钮
    const checkbox = document.querySelector<HTMLInputElement>('[data-oauth-allow-direct-confirm]')!
    act(() => checkbox.click())
    expect(confirmBtn.disabled).toBe(false)

    act(() => confirmBtn.click())
    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toEqual({
      account_id: 'agy-noproxy',
      reauth: true,
      provider: 'google-plan',
      allow_direct: true,
    })

    // 独立 google-plan 无代理续签同样拦截
    const gpNoProxy = makeRow('gp-noproxy', 'google-plan', 'GOOGLE_PLAN')
    renderDialog({ open: false, reauthRow: null })
    renderDialog({ open: true, reauthRow: gpNoProxy })
    expect(mockState.startCalls).toHaveLength(1)
    expect(document.querySelector('[data-oauth-no-proxy-warning]')).not.toBeNull()
    expect(document.querySelector<HTMLButtonElement>('[data-oauth-confirm-no-proxy]')!.disabled).toBe(true)
  })

  it('H1 新建 google-plan OAuth：选中 3P 分组后默认 egress="auto"（非 direct），直连需二次确认，并优雅展示后端 400 EgressPicker 错误', () => {
    mockState.groups = [makeGroup('GOOGLE_PLAN')]
    mockState.egressPool = []
    renderDialog({ open: true, reauthRow: null })

    // 未选分组时同 main 默认 direct（审查 S4）；选中 google-plan 分组后切到 auto。
    const egressSelect = document.querySelector<HTMLSelectElement>('#oauth-egress')!
    expect(egressSelect.value).toBe('direct')

    const idInput = document.querySelector<HTMLInputElement>('#oauth-account-id')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(idInput, 'gp-new-1')
      idInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    selectGroup('GOOGLE_PLAN')
    expect(document.querySelector<HTMLSelectElement>('#oauth-egress')!.value).toBe('auto')
    expect(document.querySelector('[data-oauth-empty-pool-hint]')).not.toBeNull()

    const generateBtn = () =>
      Array.from(document.querySelectorAll('button')).find((b) => b.textContent?.includes('生成授权链接'))!
    const concurrencyInput = document.querySelector<HTMLInputElement>('#oauth-concurrency')!
    // 选择 google-plan 分组后，未手工编辑并发时保持默认 '2'，且提交省略 max_concurrency 由后端默认值接管
    expect(concurrencyInput.value).toBe('2')
    act(() => generateBtn().click())
    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toEqual({
      account_id: 'gp-new-1',
      group: 'GOOGLE_PLAN',
      egress: 'auto',
      node: undefined,
    })
    expect('max_concurrency' in mockState.startCalls[0].payload).toBe(false)

    // 后端 EgressPicker 400 优雅展示
    const err400 = new AxiosError('Bad Request', 'ERR_BAD_REQUEST', undefined, undefined, {
      status: 400,
      statusText: 'Bad Request',
      headers: {},
      config: {} as InternalAxiosRequestConfig,
      data: { error: { message: '出口分配失败: egress_pool 为空' } },
    })
    act(() => mockState.startCalls[0].onError?.(err400))
    expect(document.querySelector('[data-oauth-error]')?.textContent).toContain('egress_pool 为空')

    // 切到 direct：显示告警并要求勾选确认，确认后带 allow_direct: true
    selectEgress('direct')
    expect(document.querySelector('[data-oauth-direct-warning]')).not.toBeNull()
    expect(generateBtn().disabled).toBe(true)
    act(() => document.querySelector<HTMLInputElement>('[data-oauth-allow-direct-confirm]')!.click())
    expect(generateBtn().disabled).toBe(false)
    act(() => generateBtn().click())
    expect(mockState.startCalls).toHaveLength(2)
    expect(mockState.startCalls[1].payload).toMatchObject({
      account_id: 'gp-new-1',
      group: 'GOOGLE_PLAN',
      egress: 'direct',
      allow_direct: true,
    })
  })

  it('审查 S4：新建 dario OAuth 默认 egress="direct"（同 main），不会被静默分配到出口池；切回非 3P 分组时未手改的 auto 复原为 direct', () => {
    mockState.accounts = [makeRow('d1', 'claude-dario', 'DARIO')]
    mockState.groups = [makeGroup('DARIO'), makeGroup('GOOGLE_PLAN')]
    mockState.egressPool = ['http://1.2.3.4:8080']
    renderDialog({ open: true, reauthRow: null })

    const egressValue = () => document.querySelector<HTMLSelectElement>('#oauth-egress')!.value
    expect(egressValue()).toBe('direct')
    selectGroup('DARIO')
    expect(egressValue()).toBe('direct')
    expect(document.querySelector('[data-oauth-direct-warning]')).toBeNull()

    const idInput = document.querySelector<HTMLInputElement>('#oauth-account-id')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(idInput, 'dario-new-1')
      idInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    const generateBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('生成授权链接'),
    )!
    act(() => generateBtn.click())
    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toMatchObject({ group: 'DARIO', egress: 'direct' })

    // 先切到 3P 分组(自动 auto)再切回 dario 分组:没手改过出口就回到 direct。
    selectGroup('GOOGLE_PLAN')
    expect(egressValue()).toBe('auto')
    selectGroup('DARIO')
    expect(egressValue()).toBe('direct')
  })

  it('OAuthAccountDialog 并发默认保持 2；未手工编辑时省略 max_concurrency，用户手工编辑后才显式下发', () => {
    mockState.accounts = [makeRow('d1', 'claude-dario', 'DARIO')]
    mockState.groups = [makeGroup('DARIO'), makeGroup('GOOGLE_PLAN'), makeGroup('CUSTOM_EMPTY')]
    renderDialog({ open: true, reauthRow: null })

    const concurrencyInput = document.querySelector<HTMLInputElement>('#oauth-concurrency')!
    const idInput = document.querySelector<HTMLInputElement>('#oauth-account-id')!
    const setInput = (el: HTMLInputElement, v: string) => {
      act(() => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(el, v)
        el.dispatchEvent(new Event('input', { bubbles: true }))
      })
    }
    setInput(idInput, 'acct-conc-1')

    expect(concurrencyInput.value).toBe('2')
    selectGroup('GOOGLE_PLAN')
    expect(concurrencyInput.value).toBe('2')
    selectGroup('DARIO')
    expect(concurrencyInput.value).toBe('2')

    // 选未知空自定义组且不改并发 -> 不发 max_concurrency，由后端默认值接管
    // (审查 S4 起新建默认出口为 direct;未知空组按非 dario 处理需确认直连,这里显式改选 auto)
    selectGroup('CUSTOM_EMPTY')
    selectEgress('auto')
    const generateBtn = () =>
      Array.from(document.querySelectorAll('button')).find((b) => b.textContent?.includes('生成授权链接'))!
    act(() => generateBtn().click())
    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload.max_concurrency).toBeUndefined()

    // 用户手工修改并发为 3 -> 切组保持 3，并显式随 oauth_start 提交 max_concurrency: 3
    setInput(concurrencyInput, '3')
    selectGroup('GOOGLE_PLAN')
    expect(concurrencyInput.value).toBe('3')
    act(() => generateBtn().click())
    expect(mockState.startCalls).toHaveLength(2)
    expect(mockState.startCalls[1].payload.max_concurrency).toBe(3)
  })

  it('resolveReauthEgress 准确解析各类账号续签出口（对齐 H2 双轨出口一致规则）', () => {
    // AGY 已关 / 无凭证时 google_plan_proxy 优先
    expect(
      resolveReauthEgress(
        {
          provider: 'agy',
          agy_disabled: true,
          extra: { proxy: 'socks5://host:1080', google_plan_proxy: 'http://gp:8080' },
        },
        'google-plan',
      ),
    ).toEqual({ kind: 'proxy', url: 'http://gp:8080', source: 'google_plan_proxy' })
    // AGY 主通道活跃时强制对齐宿主 proxy（防双 IP 分裂）
    expect(
      resolveReauthEgress(
        {
          provider: 'agy',
          agy_disabled: false,
          extra: { proxy: 'socks5://host:1080', google_plan_proxy: 'http://gp:8080' },
        },
        'google-plan',
      ),
    ).toEqual({ kind: 'proxy', url: 'socks5://host:1080', source: 'proxy' })
    expect(
      resolveReauthEgress({ provider: 'agy', extra: { proxy: 'socks5://host:1080' } }, 'google-plan'),
    ).toEqual({ kind: 'proxy', url: 'socks5://host:1080', source: 'proxy' })
    expect(resolveReauthEgress({ provider: 'agy', extra: {} }, 'google-plan')).toEqual({ kind: 'direct' })
    expect(resolveReauthEgress({ provider: 'google-plan', extra: { proxy: 'socks5://gp:1080' } })).toEqual({
      kind: 'proxy',
      url: 'socks5://gp:1080',
      source: 'proxy',
    })
    expect(resolveReauthEgress({ provider: 'google-plan', extra: {} })).toEqual({ kind: 'direct' })
    expect(resolveReauthEgress({ provider: 'claude-dario', extra: { dario_node: 'node-sg-1' } })).toEqual({
      kind: 'node',
      node: 'node-sg-1',
    })
  })

  it('handleComplete 竞态保护：关闭重开到另一账号后，旧 complete 响应不会误关新弹窗或写入旧错误', () => {
    const rowA = makeRow('gp-a', 'google-plan', 'GOOGLE_PLAN', { proxy: 'socks5://u:***@home-a:1080' })
    const rowB = makeRow('gp-b', 'google-plan', 'GOOGLE_PLAN', { proxy: 'socks5://u:***@home-b:1080' })
    const onCloseA = vi.fn()
    const onCloseB = vi.fn()

    renderDialog({ open: true, reauthRow: rowA, onClose: onCloseA })
    act(() => {
      mockState.startCalls[0].onSuccess?.({
        provider: 'google-plan',
        authorize_url: 'https://accounts.google.com/auth?acct=a',
        state: 'state-a',
        expires_in_sec: 600,
        reauth: true,
      })
    })

    const codeInput = document.querySelector<HTMLTextAreaElement>('#oauth-code')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(codeInput, 'code-from-a')
      codeInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const completeBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('完成续签'),
    )!
    act(() => completeBtn.click())
    expect(mockState.completeMutate).toHaveBeenCalledTimes(1)
    const staleOpts = mockState.completeMutate.mock.calls[0][1] as {
      onSuccess?: () => void
      onError?: (err: unknown) => void
    }

    // 请求尚未完成时关闭并打开账号 B
    renderDialog({ open: false, reauthRow: null, onClose: onCloseA })
    renderDialog({ open: true, reauthRow: rowB, onClose: onCloseB })

    // 旧请求迟到成功或失败：均必须忽略
    act(() => {
      staleOpts.onSuccess?.()
      staleOpts.onError?.(new Error('stale complete error'))
    })
    expect(onCloseA).not.toHaveBeenCalled()
    expect(onCloseB).not.toHaveBeenCalled()
    expect(document.body.textContent).not.toContain('stale complete error')
  })

  it('handlePasteCreate 竞态保护：关闭重开后，旧 create 响应不会误关新弹窗或写入旧错误', () => {
    const onClose = vi.fn()
    renderDialog({ open: true, reauthRow: null, onClose })

    const idInput = document.querySelector<HTMLInputElement>('#oauth-account-id')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(idInput, 'dario-paste-1')
      idInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const pasteToggle = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('已经有 .credentials.json'),
    )!
    act(() => pasteToggle.click())

    const credInput = document.querySelector<HTMLTextAreaElement>('#oauth-cred-json')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(credInput, '{"claudeAiOauth":{}}')
      credInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const submitPasteBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('粘贴并创建'),
    )!
    act(() => submitPasteBtn.click())
    expect(mockState.createMutate).toHaveBeenCalledTimes(1)
    const staleOpts = mockState.createMutate.mock.calls[0][1] as {
      onSuccess?: () => void
      onError?: (err: unknown) => void
    }

    // 关闭并重开
    renderDialog({ open: false, reauthRow: null, onClose })
    renderDialog({ open: true, reauthRow: null, onClose })

    act(() => {
      staleOpts.onSuccess?.()
      staleOpts.onError?.(new Error('stale paste error'))
    })
    expect(onClose).not.toHaveBeenCalled()
    expect(document.body.textContent).not.toContain('stale paste error')
  })

  it('Codex 新建两段式：account_id 可留空 + 手动代理 → 预览 RT 与 auth.json → 确认上号后不触发 discard', () => {
    mockState.groups = [makeGroup('CODEX', 'Codex 组')]
    const onClose = vi.fn()
    renderDialog({ open: true, reauthRow: null, onClose })

    expect(isCodexOAuthGroup('CODEX', [], mockState.groups)).toBe(true)
    selectGroup('CODEX')

    const proxyInput = document.querySelector<HTMLInputElement>('#oauth-manual-proxy')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(
        proxyInput,
        'http://u:p@10.0.0.5:8080',
      )
      proxyInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    // 未填 account_id 直接点生成授权链接
    const genBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('生成授权链接'),
    )!
    act(() => genBtn.click())
    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toMatchObject({
      account_id: '',
      group: 'CODEX',
      proxy: 'http://u:p@10.0.0.5:8080',
    })

    act(() => {
      mockState.startCalls[0].onSuccess?.({
        provider: 'codex',
        authorize_url: 'https://auth.openai.com/oauth/authorize?state=st-cdx',
        state: 'st-cdx',
        expires_in_sec: 600,
        resolved_proxy: 'http://u:***@10.0.0.5:8080',
      })
    })

    const codeInput = document.querySelector<HTMLTextAreaElement>('#oauth-code')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(
        codeInput,
        'http://127.0.0.1:1455/auth/callback?code=ac_1&state=st-cdx',
      )
      codeInput.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const previewBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('换取凭据'),
    )!
    act(() => previewBtn.click())
    expect(mockState.completePreviewMutate).toHaveBeenCalledTimes(1)
    expect(mockState.completePreviewMutate.mock.calls[0][0]).toEqual({
      state: 'st-cdx',
      code: 'http://127.0.0.1:1455/auth/callback?code=ac_1&state=st-cdx',
    })

    const previewOpts = mockState.completePreviewMutate.mock.calls[0][1] as {
      onSuccess?: (res: OAuthPreviewResult) => void
    }
    act(() => {
      previewOpts.onSuccess?.({
        preview: true,
        commit_token: 'ct-codex-1',
        expires_in_sec: 600,
        provider: 'codex',
        group: 'CODEX',
        account_id: '',
        suggested_account_id: 'codex-alice-1234',
        max_concurrency: 1,
        can_commit: true,
        proxy: 'http://u:***@10.0.0.5:8080',
        egress_from_pool: false,
        credentials: {
          refresh_token: 'rt_preview_codex_xyz',
          email: 'alice@example.com',
          subscription_title: 'Plus',
          chatgpt_account_id: 'ws-alice-1',
          auth_json: { auth_mode: 'chatgpt', tokens: { refresh_token: 'rt_preview_codex_xyz' } },
        },
      })
    })

    // 预览页显示 RT 与摘要，并支持展开 JSON
    expect(document.querySelector('[data-oauth-preview-rt]')?.textContent).toContain(
      'rt_preview_codex_xyz',
    )
    expect(document.querySelector('[data-oauth-preview-summary]')?.textContent).toContain(
      'alice@example.com',
    )
    const toggleJsonBtn = document.querySelector<HTMLButtonElement>('[data-oauth-toggle-json]')!
    act(() => toggleJsonBtn.click())
    expect(document.querySelector('[data-oauth-preview-json]')?.textContent).toContain(
      '"auth_mode": "chatgpt"',
    )

    // 确认上号使用自动推荐的 ID
    const commitIdInput = document.querySelector<HTMLInputElement>('[data-oauth-commit-account-id]')!
    expect(commitIdInput.value).toBe('codex-alice-1234')
    const commitBtn = document.querySelector<HTMLButtonElement>('[data-oauth-commit-btn]')!
    act(() => commitBtn.click())
    expect(mockState.commitMutate).toHaveBeenCalledTimes(1)
    expect(mockState.commitMutate.mock.calls[0][0] as OAuthCommitPayload).toEqual({
      commit_token: 'ct-codex-1',
      account_id: 'codex-alice-1234',
      max_concurrency: 1,
    })

    const commitOpts = mockState.commitMutate.mock.calls[0][1] as { onSuccess?: () => void }
    act(() => commitOpts.onSuccess?.())
    expect(onClose).toHaveBeenCalledTimes(1)
    expect(mockState.discardMutate).not.toHaveBeenCalled()
  })

  it('预览页点「不上号，关闭」触发 discard 释放租约且不调用 commit', () => {
    mockState.groups = [makeGroup('CODEX')]
    const onClose = vi.fn()
    renderDialog({ open: true, reauthRow: null, onClose })
    selectGroup('CODEX')

    // 直连仅刷 RT 需先勾选风险确认
    selectEgress('direct')
    expect(document.querySelector('[data-oauth-direct-warning]')?.textContent).toContain('直连仅刷 RT')
    const confirmBox = document.querySelector<HTMLInputElement>('[data-oauth-allow-direct-confirm]')!
    act(() => confirmBox.click())

    const genBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('生成授权链接'),
    )!
    act(() => genBtn.click())
    expect(mockState.startCalls[0].payload).toMatchObject({
      group: 'CODEX',
      egress: 'direct',
      allow_direct: true,
    })

    act(() => {
      mockState.startCalls[0].onSuccess?.({
        provider: 'codex',
        authorize_url: 'https://auth.openai.com/oauth/authorize?state=st-dir',
        state: 'st-dir',
        expires_in_sec: 600,
        direct_mint_only: true,
      })
    })

    const codeInput = document.querySelector<HTMLTextAreaElement>('#oauth-code')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(codeInput, 'ac_dir#st-dir')
      codeInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    const previewBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('换取凭据'),
    )!
    act(() => previewBtn.click())

    const previewOpts = mockState.completePreviewMutate.mock.calls[0][1] as {
      onSuccess?: (res: OAuthPreviewResult) => void
    }
    act(() => {
      previewOpts.onSuccess?.({
        preview: true,
        commit_token: 'ct-direct-1',
        expires_in_sec: 600,
        provider: 'codex',
        group: 'CODEX',
        account_id: '',
        max_concurrency: 1,
        can_commit: false,
        commit_block_reason: '直连模式仅用于刷取 RT，不可直接上号',
        direct_mint_only: true,
        credentials: {
          refresh_token: 'rt_direct_copy_only',
        },
      })
    })

    expect(document.querySelector('[data-oauth-commit-blocked]')?.textContent).toContain('不可直接上号')
    expect(document.querySelector('[data-oauth-commit-btn]')).toBeNull()
    const closeBtn = document.querySelector<HTMLButtonElement>('[data-oauth-discard-btn]')!
    act(() => closeBtn.click())
    expect(mockState.discardMutate).toHaveBeenCalledWith({
      commit_token: 'ct-direct-1',
    } as OAuthDiscardPayload)
    expect(mockState.commitMutate).not.toHaveBeenCalled()
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('Codex 原位续签无代理时阻断且不提供直连跳过，有代理时自动发起续签', () => {
    const noProxyCodex = makeRow('cdx-noproxy', 'codex', 'CODEX', {})
    renderDialog({ open: true, reauthRow: noProxyCodex })
    expect(mockState.startCalls).toHaveLength(0)
    expect(document.querySelector('[data-oauth-codex-no-proxy-error]')).not.toBeNull()
    expect(document.querySelector('[data-oauth-allow-direct-confirm]')).toBeNull()

    const withProxyCodex = makeRow('cdx-ok', 'codex', 'CODEX', { proxy: 'http://u:***@10.0.0.8:8080' })
    renderDialog({ open: true, reauthRow: withProxyCodex })
    expect(mockState.startCalls).toHaveLength(1)
    expect(mockState.startCalls[0].payload).toEqual({ account_id: 'cdx-ok', reauth: true })
  })

  it('进行中关闭弹窗时：迟到的 start / preview 响应自动触发 discard 释放租约并重置敏感缓存', () => {
    mockState.groups = [makeGroup('CODEX')]
    const onClose = vi.fn()
    renderDialog({ open: true, reauthRow: null, onClose })
    selectGroup('CODEX')

    const proxyInput = document.querySelector<HTMLInputElement>('#oauth-manual-proxy')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(
        proxyInput,
        'http://10.0.0.5:8080',
      )
      proxyInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    const genBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('生成授权链接'),
    )!
    act(() => genBtn.click())
    const inFlightStart = mockState.startCalls[0]

    // 1) start 尚未返回就点取消关闭 → 迟到响应必须自动 discard(state)
    const cancelBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent === '取消',
    )!
    act(() => cancelBtn.click())
    act(() => {
      inFlightStart.onSuccess?.({
        provider: 'codex',
        authorize_url: 'https://auth.openai.com/oauth/authorize?state=late-state',
        state: 'late-state',
        expires_in_sec: 600,
      })
    })
    expect(mockState.discardMutate).toHaveBeenCalledWith({ state: 'late-state' })

    // 2) preview 请求在途时关闭 → 迟到 preview 响应必须自动 discard(commit_token) 且清理敏感 mutation 缓存
    mockState.discardMutate.mockReset()
    mockState.completePreviewReset.mockReset()
    renderDialog({ open: false, reauthRow: null, onClose })
    renderDialog({ open: true, reauthRow: null, onClose })
    selectGroup('CODEX')
    const proxyInput2 = document.querySelector<HTMLInputElement>('#oauth-manual-proxy')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(
        proxyInput2,
        'http://10.0.0.6:8080',
      )
      proxyInput2.dispatchEvent(new Event('input', { bubbles: true }))
    })
    const genBtn2 = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('生成授权链接'),
    )!
    act(() => genBtn2.click())
    act(() => {
      mockState.startCalls[1].onSuccess?.({
        provider: 'codex',
        authorize_url: 'https://auth.openai.com/oauth/authorize?state=st-inflight',
        state: 'st-inflight',
        expires_in_sec: 600,
      })
    })
    const codeInput = document.querySelector<HTMLTextAreaElement>('#oauth-code')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(
        codeInput,
        'ac_inflight#st-inflight',
      )
      codeInput.dispatchEvent(new Event('input', { bubbles: true }))
    })
    const previewBtn = Array.from(document.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('换取凭据'),
    )!
    act(() => previewBtn.click())
    const inFlightPreviewOpts = mockState.completePreviewMutate.mock.calls[0][1] as {
      onSuccess?: (res: OAuthPreviewResult) => void
    }
    // 关闭弹窗
    renderDialog({ open: false, reauthRow: null, onClose })
    expect(mockState.completePreviewReset).toHaveBeenCalled()
    // 迟到的 preview 响应返回
    act(() => {
      inFlightPreviewOpts.onSuccess?.({
        preview: true,
        commit_token: 'late-commit-token',
        expires_in_sec: 600,
        provider: 'codex',
        group: 'CODEX',
        account_id: '',
        max_concurrency: 1,
        can_commit: true,
        credentials: { refresh_token: 'rt_late_discard' },
      })
    })
    expect(mockState.discardMutate).toHaveBeenCalledWith({ commit_token: 'late-commit-token' })
  })
})
