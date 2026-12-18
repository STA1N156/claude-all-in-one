// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { AccountRow } from '../types'
import { EditAccountDialog } from './EditAccountDialog'

const { update, saveMemberships } = vi.hoisted(() => ({
  update: vi.fn(),
  saveMemberships: vi.fn(),
}))

vi.mock('../hooks', () => ({
  useUpdateAccount: () => ({ mutateAsync: update, isPending: false }),
}))

vi.mock('@/features/groups/hooks', () => ({
  useGroups: () => ({ data: [{ name: 'GOOGLE_PLAN', color: '' }, { name: 'DARIO', color: '' }] }),
  useSaveMemberships: () => ({ mutateAsync: saveMemberships, isPending: false }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

const makeRow = (provider: string, group_name: string): AccountRow => ({
  account_id: `${provider}-1`,
  group_name,
  provider,
  max_concurrency: 2,
  priority: 100,
  disabled: false,
  extra: { refresh_token: '***1234' },
  created_at: 1,
  groups: [{ name: group_name, priority: 100 }],
})

function renderDialog(row: AccountRow) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <I18nProvider>
        <EditAccountDialog open row={row} onClose={vi.fn()} />
      </I18nProvider>,
    )
  })
}

beforeEach(() => {
  localStorage.clear()
  update.mockReset().mockResolvedValue({})
  saveMemberships.mockReset().mockResolvedValue({ failures: [] })
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('EditAccountDialog google-plan 凭据轮换保护', () => {
  it('google-plan 隐藏单换 refresh_token 区块并展示原位 OAuth 续签提示', () => {
    renderDialog(makeRow('google-plan', 'GOOGLE_PLAN'))
    expect(document.body.textContent).not.toContain('更换凭据（可选）')
    expect(document.querySelector('textarea')).toBeNull()
    const note = document.querySelector('[data-google-plan-rotate-note]')
    expect(note).not.toBeNull()
    expect(note!.textContent).toContain('DPoP')
    expect(note!.textContent).toContain('原位 OAuth 续签')
  })

  it('非 google-plan 账号仍保留手动更换凭据折叠区', () => {
    renderDialog(makeRow('claude-dario', 'DARIO'))
    expect(document.body.textContent).toContain('更换凭据（可选）')
    expect(document.querySelector('[data-google-plan-rotate-note]')).toBeNull()
  })

  it('轮换 refresh_token 时只发 extra_merge: true + { refresh_token }（保留现有 access_token，同 main），不回传/覆盖 proxy 与 3P 字段', async () => {
    const row: AccountRow = {
      ...makeRow('agy', 'DARIO'),
      extra: {
        refresh_token: '***1234',
        proxy: 'http://user:***@proxy.example:8080',
        google_plan_proxy: 'http://gp:***@gp-proxy.example:8080',
        google_plan_refresh_token: '***9999',
        google_plan_dpop_key: '***dpop',
        google_plan_email: 'alice@example.com',
      },
    }
    renderDialog(row)

    const toggleBtn = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('更换凭据'),
    )!
    act(() => toggleBtn.click())

    const textarea = document.querySelector('textarea')!
    const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
    act(() => {
      setValue.call(textarea, '  new-refresh-token-xyz  ')
      textarea.dispatchEvent(new Event('input', { bubbles: true }))
    })

    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })

    expect(update).toHaveBeenCalledTimes(1)
    expect(update).toHaveBeenCalledWith({
      id: 'agy-1',
      patch: {
        extra: {
          refresh_token: 'new-refresh-token-xyz',
        },
        extra_merge: true,
      },
    })
  })

  it('纯 3P AGY 账号隐藏更换凭据区块并展示引导提示，同时支持编辑和清除 google_plan_proxy_url', async () => {
    const row: AccountRow = {
      ...makeRow('agy', 'DARIO'),
      agy_has_credentials: false,
      extra: {
        google_plan_proxy: 'http://gp:***@gp-proxy.example:8080',
      },
    }
    renderDialog(row)

    // 纯 3P AGY 隐藏更换凭据
    expect(document.body.textContent).not.toContain('更换凭据（可选）')
    expect(document.querySelector('textarea')).toBeNull()
    const note = document.querySelector('[data-google-plan-rotate-note]')
    expect(note).not.toBeNull()
    expect(note!.textContent).toContain('纯 3P')

    // 预填当前脱敏 3P 代理并可一键清除提交 google_plan_proxy_url: ''
    const gpProxyInput = document.querySelector<HTMLInputElement>('#edit-account-gp-proxy')!
    expect(gpProxyInput).not.toBeNull()
    expect(gpProxyInput.value).toBe('http://gp:***@gp-proxy.example:8080')

    const clearBtn = document.querySelector<HTMLButtonElement>('[data-clear-gp-proxy]')!
    act(() => clearBtn.click())
    expect(gpProxyInput.value).toBe('')

    const form = document.querySelector('form')!
    await act(async () => {
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(update).toHaveBeenCalledWith({
      id: 'agy-1',
      patch: { google_plan_proxy_url: '' },
    })
  })
})
