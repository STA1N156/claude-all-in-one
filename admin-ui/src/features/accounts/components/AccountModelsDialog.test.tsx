// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { I18nProvider } from '@/lib/i18n'

import type { AccountModelsLocalResult, AccountRow } from '../types'
import { AccountModelsDialog } from './AccountModelsDialog'

const { mutateAsync, modelsData } = vi.hoisted(() => ({
  mutateAsync: vi.fn(),
  modelsData: {
    account_id: 'gp-1',
    models: [
      { id: 'gemini-4-carbon', display_name: 'Gemini 4 Carbon', supported: true, mark_remaining_secs: null, available: true },
      { id: 'gemini-4-hydrogen', display_name: 'Gemini 4 Hydrogen', supported: true, mark_remaining_secs: null, available: true },
    ],
    off_catalog_marks: [],
  } as AccountModelsLocalResult,
}))

vi.mock('../hooks', () => ({
  useAccountModelsLocal: (id: string | null) => ({
    isPending: false,
    isError: false,
    error: null,
    data: id ? { ...modelsData, account_id: id } : undefined,
  }),
  useUpdateAccount: () => ({
    isPending: false,
    mutateAsync: (...args: unknown[]) => mutateAsync(...args),
  }),
}))

let root: Root | null = null
let container: HTMLDivElement | null = null

const makeRow = (provider: string, model_allowlist: string[] | null = null): AccountRow => ({
  account_id: `${provider}-1`,
  group_name: 'G0',
  provider,
  max_concurrency: 2,
  priority: 100,
  disabled: false,
  extra: {},
  created_at: 1,
  groups: [],
  model_allowlist,
})

function renderDialog(row: AccountRow, onClose = vi.fn()) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  act(() => {
    root!.render(
      <I18nProvider>
        <AccountModelsDialog open row={row} onClose={onClose} />
      </I18nProvider>,
    )
  })
}

beforeEach(() => {
  localStorage.clear()
  mutateAsync.mockReset().mockResolvedValue({})
})

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  root = null
  container = null
})

describe('AccountModelsDialog', () => {
  it('google-plan 支持勾选式 model_allowlist 编辑并提交保存', async () => {
    const onClose = vi.fn()
    renderDialog(makeRow('google-plan'), onClose)

    const checkboxes = Array.from(document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]'))
    expect(checkboxes).toHaveLength(2)
    expect(checkboxes.every((c) => c.checked)).toBe(true)

    // 取消勾选第二个模型并保存
    act(() => {
      checkboxes[1].click()
    })
    expect(checkboxes[1].checked).toBe(false)

    const saveBtn = Array.from(document.querySelectorAll('button')).find((b) => b.textContent === '保存')!
    expect(saveBtn).toBeDefined()
    await act(async () => {
      saveBtn.click()
    })

    expect(mutateAsync).toHaveBeenCalledExactlyOnceWith({
      id: 'google-plan-1',
      patch: { model_allowlist: 'gemini-4-carbon' },
    })
    expect(onClose).toHaveBeenCalledOnce()
  })

  it('kiro 保持只读展示，不渲染白名单勾选框', () => {
    renderDialog(makeRow('kiro'))
    expect(document.querySelectorAll('input[type="checkbox"]')).toHaveLength(0)
    expect(Array.from(document.querySelectorAll('button')).find((b) => b.textContent === '保存')).toBeUndefined()
  })

  it('kilo 支持勾选式 model_allowlist 编辑并提交保存（含 ~openai/gpt-astra-latest 别名）', async () => {
    const orig = modelsData.models
    modelsData.models = [
      { id: 'gpt-6.3-astra', display_name: 'GPT-6.3 Astra', supported: true, mark_remaining_secs: null, available: true },
      { id: '~openai/gpt-astra-latest', display_name: 'GPT Astra Latest', supported: true, mark_remaining_secs: null, available: true },
      { id: 'gpt-6.2-astra', display_name: 'GPT-6.2 Astra', supported: true, mark_remaining_secs: null, available: true },
    ]
    try {
      const onClose = vi.fn()
      renderDialog(makeRow('kilo'), onClose)

      const checkboxes = Array.from(document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]'))
      expect(checkboxes).toHaveLength(3)
      act(() => {
        checkboxes[2].click()
      })
      const saveBtn = Array.from(document.querySelectorAll('button')).find((b) => b.textContent === '保存')!
      await act(async () => {
        saveBtn.click()
      })
      expect(mutateAsync).toHaveBeenCalledExactlyOnceWith({
        id: 'kilo-1',
        patch: { model_allowlist: 'gpt-6.3-astra, ~openai/gpt-astra-latest' },
      })
      expect(onClose).toHaveBeenCalledOnce()
    } finally {
      modelsData.models = orig
    }
  })

  it('模型 supported=true 且无标记但 available=false（如 3P 熔断/守卫拦截）时展示告警拦截徽章而非绿色可用', () => {
    const orig = modelsData.models
    modelsData.models = [
      { id: 'gemini-4-carbon', display_name: 'Gemini 4 Carbon', supported: true, mark_remaining_secs: null, available: false },
    ]
    try {
      renderDialog(makeRow('agy'))
      expect(document.body.textContent).toContain('通道已拦截')
      expect(document.body.textContent).not.toContain('>可用<')
      const badges = Array.from(document.querySelectorAll('li span')).filter((el) => el.textContent === '通道已拦截')
      expect(badges.length).toBeGreaterThan(0)
    } finally {
      modelsData.models = orig
    }
  })
})
