// @vitest-environment happy-dom
import { StrictMode, act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import axios, { AxiosError, type InternalAxiosRequestConfig } from 'axios'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { RequireAuth } from './RequireAuth'
import {
  clearToken,
  isProxyAuthenticated,
  resetProxyAuthState,
  setToken,
} from '@/lib/api'
import { I18nProvider } from '@/lib/i18n'
import LoginPage from '@/pages/LoginPage'

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

describe('RequireAuth & LoginPage (direct vs explicit proxy mode)', () => {
  let container: HTMLDivElement | null = null
  let root: Root | null = null

  beforeEach(() => {
    sessionStorage.clear()
    localStorage.clear()
    clearToken()
    resetProxyAuthState('direct')
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
  })

  afterEach(() => {
    vi.restoreAllMocks()
    resetProxyAuthState('direct')
    if (root) {
      act(() => {
        root!.unmount()
      })
    }
    container?.remove()
    container = null
    root = null
  })

  const renderGuard = (initialPath = '/') =>
    act(async () => {
      root!.render(
        <StrictMode>
          <I18nProvider>
            <MemoryRouter initialEntries={[initialPath]}>
              <Routes>
                <Route path="/login" element={<LoginPage />} />
                <Route
                  path="/"
                  element={
                    <RequireAuth>
                      <div data-testid="protected">Secret Dashboard</div>
                    </RequireAuth>
                  }
                />
              </Routes>
            </MemoryRouter>
          </I18nProvider>
        </StrictMode>,
      )
    })

  it('direct mode redirects immediately to /login without probing when no token exists', async () => {
    const getSpy = vi.spyOn(axios, 'get')
    await renderGuard()
    expect(container!.querySelector('input[type="password"]')).not.toBeNull()
    expect(getSpy).not.toHaveBeenCalled()
  })

  it('direct mode allows immediate entry when sessionStorage token is present', async () => {
    const getSpy = vi.spyOn(axios, 'get')
    setToken('direct-token')
    await renderGuard()
    expect(container!.querySelector('[data-testid="protected"]')).not.toBeNull()
    expect(getSpy).not.toHaveBeenCalled()
  })

  it('proxy mode ignores stale sessionStorage token and probes gateway once under StrictMode', async () => {
    resetProxyAuthState('proxy')
    setToken('stale-token-must-not-be-used')
    const getSpy = vi.spyOn(axios, 'get').mockResolvedValueOnce({
      status: 200,
      data: { ok: true, role: 'admin' },
      headers: { 'x-proxy-auth': '1' },
    } as never)

    await renderGuard()
    await act(async () => {
      await Promise.resolve()
    })

    expect(getSpy).toHaveBeenCalledTimes(1)
    expect(container!.querySelector('[data-testid="protected"]')).not.toBeNull()
    expect(isProxyAuthenticated()).toBe(true)
  })

  it('proxy mode shows gateway-invalid recovery (NOT local password form) on upstream 401', async () => {
    resetProxyAuthState('proxy')
    vi.spyOn(axios, 'get').mockRejectedValueOnce(
      new AxiosError('Unauthorized', 'ERR_BAD_REQUEST', undefined, undefined, {
        status: 401,
        statusText: 'Unauthorized',
        headers: {},
        config: {} as InternalAxiosRequestConfig,
        data: { error: 'invalid key' },
      }),
    )

    await renderGuard()
    await act(async () => {
      await Promise.resolve()
    })

    expect(container!.querySelector('[role="alert"]')).not.toBeNull()
    expect(container!.querySelector('input[type="password"]')).toBeNull()
    expect(isProxyAuthenticated()).toBe(false)
  })

  it('proxy mode /login never renders local admin token input form', async () => {
    resetProxyAuthState('proxy')
    await renderGuard('/login')
    expect(container!.querySelector('input[type="password"]')).toBeNull()
    expect(container!.textContent).toContain('IAP 网关托管鉴权')
  })
})
