// @vitest-environment happy-dom
import axios, { AxiosError, type InternalAxiosRequestConfig } from 'axios'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import {
  api,
  extractErrorMessage,
  isProxyAuthenticated,
  probeProxyAuth,
  resetProxyAuthState,
  TOKEN_STORAGE_KEY,
} from './api'
import { normalizeAuthMode, normalizeBasePath } from './base-path'

/** 经 mock adapter 发一次请求,捕获拦截器加工后的 x-api-key 请求头(不出网)。 */
async function captureApiKeyHeader(): Promise<string | undefined> {
  let seen: string | undefined
  await api.get('/ping', {
    adapter: async (config: InternalAxiosRequestConfig) => {
      const value = config.headers.get('x-api-key')
      seen = typeof value === 'string' ? value : undefined
      return { data: {}, status: 200, statusText: 'OK', headers: {}, config }
    },
  })
  return seen
}

describe('normalizeBasePath', () => {
  it('normalizes valid paths and defaults blank inputs safely', () => {
    expect(normalizeBasePath(undefined)).toBe('/admin/')
    expect(normalizeBasePath('')).toBe('/admin/')
    expect(normalizeBasePath('   ')).toBe('/admin/')
    expect(normalizeBasePath('/')).toBe('/')
    expect(normalizeBasePath('///')).toBe('/')
    expect(normalizeBasePath('proxy/caio')).toBe('/proxy/caio/')
    expect(normalizeBasePath('/proxy/caio/')).toBe('/proxy/caio/')
  })

  it('rejects duplicate internal slashes, protocol-relative URLs, encoded traversal, queries, fragments and backslashes', () => {
    expect(() => normalizeBasePath('//evil.example/path')).toThrow()
    expect(() => normalizeBasePath('/proxy//caio/')).toThrow()
    expect(() => normalizeBasePath('/proxy/../admin/')).toThrow()
    expect(() => normalizeBasePath('/proxy/%2e%2e/admin/')).toThrow()
    expect(() => normalizeBasePath('/proxy/%2f/admin/')).toThrow()
    expect(() => normalizeBasePath('/proxy/caio?x=1')).toThrow()
    expect(() => normalizeBasePath('/proxy/caio#hash')).toThrow()
    expect(() => normalizeBasePath('/proxy\\caio')).toThrow()
  })
})

describe('normalizeAuthMode', () => {
  it('accepts direct, proxy, and blank values and rejects typos loudly', () => {
    expect(normalizeAuthMode(undefined)).toBe('direct')
    expect(normalizeAuthMode('')).toBe('direct')
    expect(normalizeAuthMode('direct')).toBe('direct')
    expect(normalizeAuthMode('proxy')).toBe('proxy')
    expect(() => normalizeAuthMode('PROXY')).toThrow()
    expect(() => normalizeAuthMode('iap')).toThrow()
  })
})

describe('admin api 拦截器与会话级密钥的集成', () => {
  beforeEach(() => {
    sessionStorage.clear()
    localStorage.clear()
    resetProxyAuthState('direct')
  })

  it('sessionStorage 里的密钥自动落到每个请求的 x-api-key', async () => {
    sessionStorage.setItem(TOKEN_STORAGE_KEY, 'admt-secret')
    expect(await captureApiKeyHeader()).toBe('admt-secret')
  })

  it('localStorage 遗留旧密钥不进请求头(不迁移),且被清扫', async () => {
    localStorage.setItem(TOKEN_STORAGE_KEY, 'legacy-plaintext')
    expect(await captureApiKeyHeader()).toBeUndefined()
    expect(localStorage.getItem(TOKEN_STORAGE_KEY)).toBeNull()
  })
})

describe('extractErrorMessage', () => {
  const makeAxiosError = (status: number, data: unknown) =>
    new AxiosError('Request failed', 'ERR_BAD_RESPONSE', undefined, undefined, {
      status,
      statusText: 'Bad Gateway',
      headers: {},
      config: {} as InternalAxiosRequestConfig,
      data,
    })

  it('extracts nested error.message object envelope', () => {
    const err = makeAxiosError(400, { type: 'error', error: { message: 'invalid account_id' } })
    expect(extractErrorMessage(err)).toBe('invalid account_id')
  })

  it('extracts flat string error envelope (e.g. 502 guard-reset failure)', () => {
    const err = makeAxiosError(502, { error: 'worker-agy-1: HTTP 404 Not Found' })
    expect(extractErrorMessage(err)).toBe('worker-agy-1: HTTP 404 Not Found')
  })

  it('falls back to HTTP status when error payload is empty or blank', () => {
    expect(extractErrorMessage(makeAxiosError(502, { error: '   ' }))).toBe('HTTP 502')
    expect(extractErrorMessage(makeAxiosError(503, {}))).toBe('HTTP 503')
  })
})

describe('probeProxyAuth (explicit proxy mode)', () => {
  beforeEach(() => {
    sessionStorage.clear()
    localStorage.clear()
    resetProxyAuthState('proxy')
  })

  afterEach(() => {
    vi.restoreAllMocks()
    resetProxyAuthState('direct')
  })

  it('requires 200 + ok:true + role:admin + X-Proxy-Auth:1 and never sends stale sessionStorage tokens', async () => {
    sessionStorage.setItem(TOKEN_STORAGE_KEY, 'stale-direct-secret')
    const getSpy = vi.spyOn(axios, 'get').mockResolvedValueOnce({
      status: 200,
      data: { ok: true, role: 'admin' },
      headers: { 'x-proxy-auth': '1' },
    } as never)

    const [first, second] = await Promise.all([probeProxyAuth(), probeProxyAuth()])
    expect(first).toBe('authed')
    expect(second).toBe('authed')
    expect(getSpy).toHaveBeenCalledTimes(1)
    expect(isProxyAuthenticated()).toBe(true)
    expect(await captureApiKeyHeader()).toBeUndefined()
  })

  it('rejects 200 without X-Proxy-Auth:1 or non-admin role', async () => {
    vi.spyOn(axios, 'get')
      .mockResolvedValueOnce({
        status: 200,
        data: { ok: true, role: 'admin' },
        headers: {},
      } as never)
      .mockResolvedValueOnce({
        status: 200,
        data: { ok: true, role: 'viewer' },
        headers: { 'x-proxy-auth': '1' },
      } as never)

    expect(await probeProxyAuth(true)).toBe('gateway-invalid')
    expect(isProxyAuthenticated()).toBe(false)
    expect(await probeProxyAuth(true)).toBe('gateway-invalid')
    expect(isProxyAuthenticated()).toBe(false)
  })

  it('distinguishes gateway 401, upstream 401, and network errors', async () => {
    const make401 = (headers: Record<string, string>) =>
      new AxiosError('Unauthorized', 'ERR_BAD_REQUEST', undefined, undefined, {
        status: 401,
        statusText: 'Unauthorized',
        headers,
        config: {} as InternalAxiosRequestConfig,
        data: { detail: 'unauthorized' },
      })

    vi.spyOn(axios, 'get')
      .mockRejectedValueOnce(make401({ 'x-nexus-auth-required': '1' }))
      .mockRejectedValueOnce(make401({}))
      .mockRejectedValueOnce(new Error('Network Error'))

    expect(await probeProxyAuth(true)).toBe('gateway-login')
    expect(await probeProxyAuth(true)).toBe('gateway-invalid')
    expect(await probeProxyAuth(true)).toBe('network-error')
  })

  it('rejects unexpected 200 text/html login redirect responses in proxy mode', async () => {
    vi.spyOn(axios, 'get').mockResolvedValueOnce({
      status: 200,
      data: { ok: true, role: 'admin' },
      headers: { 'x-proxy-auth': '1' },
    } as never)
    expect(await probeProxyAuth(true)).toBe('authed')
    expect(isProxyAuthenticated()).toBe(true)

    await expect(
      api.get('/accounts', {
        adapter: async (config: InternalAxiosRequestConfig) => ({
          data: '<!DOCTYPE html><html><body>Login</body></html>',
          status: 200,
          statusText: 'OK',
          headers: { 'content-type': 'text/html; charset=utf-8' },
          config,
        }),
      }),
    ).rejects.toThrow()
    expect(isProxyAuthenticated()).toBe(false)
  })

  it('ignores stale-generation 401 from an in-flight request after re-authentication', async () => {
    let rejectStale!: (err: unknown) => void
    let staleConfig!: InternalAxiosRequestConfig
    let markEntered!: () => void
    const adapterEntered = new Promise<void>((resolve) => {
      markEntered = resolve
    })

    const staleReq = api
      .get('/accounts', {
        adapter: (config: InternalAxiosRequestConfig) =>
          new Promise((_, reject) => {
            staleConfig = config
            rejectStale = reject
            markEntered()
          }),
      })
      .catch(() => 'rejected')

    // Ensure the stale request is already in flight under the old generation.
    await adapterEntered

    vi.spyOn(axios, 'get').mockResolvedValueOnce({
      status: 200,
      data: { ok: true, role: 'admin' },
      headers: { 'x-proxy-auth': '1' },
    } as never)
    expect(await probeProxyAuth(true)).toBe('authed')
    expect(isProxyAuthenticated()).toBe(true)

    rejectStale(
      new AxiosError('Unauthorized', 'ERR_BAD_REQUEST', staleConfig, undefined, {
        status: 401,
        statusText: 'Unauthorized',
        headers: {},
        config: staleConfig,
        data: { detail: 'stale' },
      }),
    )
    expect(await staleReq).toBe('rejected')
    expect(isProxyAuthenticated()).toBe(true)
  })
})
