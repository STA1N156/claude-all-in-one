import { useSyncExternalStore } from 'react'
import axios, { AxiosError, type InternalAxiosRequestConfig } from 'axios'

import { normalizeAuthMode, normalizeBasePath, type AuthMode } from './base-path'
import { clearToken, getToken } from './token-storage'

export { clearToken, getToken, setToken, TOKEN_STORAGE_KEY } from './token-storage'
export type { AuthMode } from './base-path'
export type ProxyAuthStatus =
  | 'idle'
  | 'checking'
  | 'authed'
  | 'gateway-login'
  | 'gateway-invalid'
  | 'network-error'

export interface ProxyAuthSnapshot {
  mode: AuthMode
  status: ProxyAuthStatus
}

const rawEnvBase =
  import.meta.env.MODE === 'test' && import.meta.env.BASE_URL === '/'
    ? '/admin/'
    : import.meta.env.BASE_URL
export const APP_BASE_URL = normalizeBasePath(rawEnvBase, '/admin/')
export const ROUTER_BASENAME = APP_BASE_URL === '/' ? '/' : APP_BASE_URL.replace(/\/+$/, '')
export const API_BASE_URL = `${APP_BASE_URL}api`

const DEFAULT_AUTH_MODE: AuthMode = normalizeAuthMode(import.meta.env.VITE_AUTH_MODE)

let currentAuthMode: AuthMode = DEFAULT_AUTH_MODE
let proxyStatus: ProxyAuthStatus = 'idle'
let authGeneration = 0
let proxyProbeInflight: Promise<ProxyAuthStatus> | null = null
let navigationDispatched = false
let snapshotCache: ProxyAuthSnapshot = { mode: currentAuthMode, status: proxyStatus }
const listeners = new Set<() => void>()

function emitAuthChange(): void {
  snapshotCache = { mode: currentAuthMode, status: proxyStatus }
  for (const listener of listeners) {
    listener()
  }
}

function subscribeAuth(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

function getAuthSnapshot(): ProxyAuthSnapshot {
  return snapshotCache
}

export function useAuthSnapshot(): ProxyAuthSnapshot {
  return useSyncExternalStore(subscribeAuth, getAuthSnapshot, getAuthSnapshot)
}

export function getAuthMode(): AuthMode {
  return currentAuthMode
}

export function isProxyAuthMode(): boolean {
  return currentAuthMode === 'proxy'
}

export function isProxyAuthenticated(): boolean {
  return currentAuthMode === 'proxy' && proxyStatus === 'authed'
}

export function setProxyAuthenticated(active: boolean): void {
  proxyStatus = active ? 'authed' : 'idle'
  emitAuthChange()
}

export function resetProxyAuthState(mode: AuthMode = DEFAULT_AUTH_MODE): void {
  authGeneration += 1
  currentAuthMode = mode
  proxyStatus = 'idle'
  proxyProbeInflight = null
  navigationDispatched = false
  emitAuthChange()
}

function readHeader(headers: unknown, name: string): string {
  if (!headers || typeof headers !== 'object') return ''
  const record = headers as Record<string, unknown> & { get?: (key: string) => unknown }
  const val =
    typeof record.get === 'function'
      ? record.get(name)
      : record[name] ?? record[name.toLowerCase()]
  return String(val ?? '').trim()
}

function hasGatewayLoginHeader(headers: unknown): boolean {
  return readHeader(headers, 'x-nexus-auth-required') === '1'
}

function hasProxyAuthHeader(headers: unknown): boolean {
  return readHeader(headers, 'x-proxy-auth') === '1'
}

export function redirectToGatewayLogin(): void {
  if (navigationDispatched) return
  navigationDispatched = true
  try {
    if (window.top && window.top !== window) {
      window.top.location.assign('/login')
      return
    }
  } catch {
    // Fall through to current window if cross-origin frame access is blocked.
  }
  window.location.assign('/login')
}

function redirectToLocalLogin(): void {
  const loginUrl = `${APP_BASE_URL}login`
  if (navigationDispatched || window.location.pathname.startsWith(loginUrl)) return
  navigationDispatched = true
  window.location.assign(loginUrl)
}

/** Shared admin API client. Base path tracks the SPA's configured mount prefix. */
export const api = axios.create({
  baseURL: API_BASE_URL,
  timeout: 30_000,
})

interface AuthTrackedConfig extends InternalAxiosRequestConfig {
  __authGen?: number
}

function isUnexpectedHtmlResponse(headers: unknown, data: unknown): boolean {
  const contentType = readHeader(headers, 'content-type').toLowerCase()
  if (contentType.includes('text/html') || contentType.includes('application/xhtml+xml')) {
    return true
  }
  if (typeof data === 'string') {
    const trimmed = data.trimStart().toLowerCase()
    if (trimmed.startsWith('<!doctype html') || trimmed.startsWith('<html')) {
      return true
    }
  }
  return false
}

function invalidateProxyAuth(nextStatus: 'gateway-login' | 'gateway-invalid', requestGen?: number): void {
  if (requestGen !== undefined && requestGen !== authGeneration) {
    return
  }
  authGeneration += 1
  proxyProbeInflight = null
  proxyStatus = nextStatus
  emitAuthChange()
  if (nextStatus === 'gateway-login') {
    redirectToGatewayLogin()
  }
}

api.interceptors.request.use((config) => {
  ;(config as AuthTrackedConfig).__authGen = authGeneration
  // Proxy-auth builds never read or send client-side admin tokens.
  if (isProxyAuthMode()) {
    return config
  }
  const token = getToken()
  if (token) {
    config.headers.set('x-api-key', token)
  }
  return config
})

api.interceptors.response.use(
  (response) => {
    if (isProxyAuthMode() && isUnexpectedHtmlResponse(response.headers, response.data)) {
      const reqGen = (response.config as AuthTrackedConfig | undefined)?.__authGen
      const nextStatus = hasGatewayLoginHeader(response.headers) ? 'gateway-login' : 'gateway-invalid'
      invalidateProxyAuth(nextStatus, reqGen)
      return Promise.reject(
        new AxiosError(
          'Unexpected HTML response from gateway API (session expired or misconfigured proxy)',
          'ERR_BAD_RESPONSE',
          response.config,
          response.request,
          response,
        ),
      )
    }
    return response
  },
  (error: unknown) => {
    if (axios.isAxiosError(error) && error.response) {
      const status = error.response.status
      const reqGen = (error.config as AuthTrackedConfig | undefined)?.__authGen
      if (isProxyAuthMode()) {
        if (status === 401) {
          const nextStatus = hasGatewayLoginHeader(error.response.headers)
            ? 'gateway-login'
            : 'gateway-invalid'
          invalidateProxyAuth(nextStatus, reqGen)
          return Promise.reject(error)
        }
        if (status === 403 && hasGatewayLoginHeader(error.response.headers)) {
          invalidateProxyAuth('gateway-login', reqGen)
          return Promise.reject(error)
        }
      } else if (status === 401) {
        clearToken()
        redirectToLocalLogin()
      }
    }
    return Promise.reject(error)
  },
)

interface ApiErrorEnvelope {
  type?: string
  error?: string | { message?: string }
}

/** Extract a human-readable message from the gateway error envelope or transport error. */
export function extractErrorMessage(error: unknown): string {
  if (axios.isAxiosError(error)) {
    const data = error.response?.data as ApiErrorEnvelope | undefined
    if (typeof data?.error === 'string' && data.error.trim() !== '') return data.error
    if (typeof data?.error === 'object' && data.error !== null && data.error.message) {
      return data.error.message
    }
    if (error.response) return `HTTP ${error.response.status}`
    return error.message
  }
  return error instanceof Error ? error.message : String(error)
}

export function isUnauthorizedError(error: unknown): boolean {
  return axios.isAxiosError(error) && error.response?.status === 401
}

/** 取 HTTP 状态码（非 axios 错误返回 undefined），用于 409/400 的友好文案映射。 */
export function getErrorStatus(error: unknown): number | undefined {
  return axios.isAxiosError(error) ? error.response?.status : undefined
}

interface PingResponse {
  ok?: boolean
  role?: string
}

/**
 * Validate an admin token against the gateway in direct mode.
 * Uses a raw axios call (not the shared instance) so the 401 redirect
 * interceptor does not fire while the user is still on the login page.
 */
export async function pingAdmin(token: string): Promise<boolean> {
  const response = await axios.get<PingResponse>(`${API_BASE_URL}/ping`, {
    headers: { 'x-api-key': token },
    timeout: 15_000,
  })
  return response.data?.ok === true
}

/**
 * Probe whether the IAP gateway injected valid server-side admin credentials.
 * Requires HTTP 200, `{ ok: true, role: 'admin' }`, and `X-Proxy-Auth: 1`.
 * Deduplicates concurrent probes and guards commits with an auth generation counter.
 */
export async function probeProxyAuth(force = false): Promise<ProxyAuthStatus> {
  if (!isProxyAuthMode()) {
    return 'idle'
  }
  if (!force && proxyStatus === 'authed') {
    return 'authed'
  }
  if (!force && proxyProbeInflight) {
    return proxyProbeInflight
  }

  const gen = ++authGeneration
  proxyStatus = 'checking'
  emitAuthChange()

  const task = axios
    .get<PingResponse>(`${API_BASE_URL}/ping`, {
      timeout: 8_000,
      headers: { 'Cache-Control': 'no-cache' },
    })
    .then((response): ProxyAuthStatus => {
      const valid =
        response.status === 200 &&
        response.data?.ok === true &&
        response.data?.role === 'admin' &&
        hasProxyAuthHeader(response.headers)
      return valid ? 'authed' : 'gateway-invalid'
    })
    .catch((error: unknown): ProxyAuthStatus => {
      if (axios.isAxiosError(error) && error.response?.status === 401) {
        return hasGatewayLoginHeader(error.response.headers)
          ? 'gateway-login'
          : 'gateway-invalid'
      }
      return 'network-error'
    })
    .then((nextStatus): ProxyAuthStatus => {
      if (gen === authGeneration) {
        proxyStatus = nextStatus
        emitAuthChange()
      }
      return nextStatus
    })
    .finally(() => {
      if (proxyProbeInflight === task) {
        proxyProbeInflight = null
      }
    })

  proxyProbeInflight = task
  return task
}
