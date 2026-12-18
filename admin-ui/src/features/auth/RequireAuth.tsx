import { useEffect, type ReactNode } from 'react'
import { AlertTriangle, Loader2, LogIn, RefreshCw } from 'lucide-react'
import { Navigate } from 'react-router-dom'

import {
  getToken,
  probeProxyAuth,
  redirectToGatewayLogin,
  useAuthSnapshot,
} from '@/lib/api'
import { useI18n } from '@/lib/i18n'

/**
 * Guard admin routes for both standalone (`direct`) and IAP gateway (`proxy`) builds.
 * - `direct`: checks `sessionStorage` immediately without any extra startup probe.
 * - `proxy`: ignores client storage completely, probes `/ping` via gateway-injected
 *   credentials, and renders explicit recovery states instead of falling back to a
 *   local password form.
 */
export function RequireAuth({ children }: { children: ReactNode }) {
  const { t } = useI18n()
  const auth = useAuthSnapshot()

  useEffect(() => {
    if (auth.mode !== 'proxy') return
    if (auth.status === 'idle') {
      void probeProxyAuth()
    } else if (auth.status === 'gateway-login') {
      redirectToGatewayLogin()
    }
  }, [auth.mode, auth.status])

  if (auth.mode === 'direct') {
    if (!getToken()) {
      return <Navigate to="/login" replace />
    }
    return <>{children}</>
  }

  if (auth.status === 'authed') {
    return <>{children}</>
  }

  if (auth.status === 'idle' || auth.status === 'checking') {
    return (
      <div className="ambient-bg flex min-h-screen items-center justify-center gap-2 text-sm text-white/60">
        <Loader2 className="h-4 w-4 animate-spin text-acid" />
        <span>{t('login.checkingProxy')}</span>
      </div>
    )
  }

  if (auth.status === 'gateway-login') {
    return (
      <div className="ambient-bg flex min-h-screen items-center justify-center p-4">
        <div className="w-full max-w-sm space-y-4 rounded-3xl border border-white/10 bg-white/[0.08] p-7 text-center text-white backdrop-blur-xl">
          <p className="text-sm text-white/75">{t('login.proxySessionExpired')}</p>
          <a
            href="/login"
            target="_top"
            className="inline-flex w-full items-center justify-center gap-2 rounded-full bg-acid py-2.5 text-sm font-semibold text-ink transition hover:bg-white"
          >
            <LogIn className="h-4 w-4" />
            {t('login.proxyGoLogin')}
          </a>
        </div>
      </div>
    )
  }

  const isInvalidCred = auth.status === 'gateway-invalid'
  return (
    <div className="ambient-bg flex min-h-screen items-center justify-center p-4">
      <div
        role="alert"
        className="w-full max-w-md space-y-4 rounded-3xl border border-white/10 bg-white/[0.08] p-7 text-center text-white backdrop-blur-xl"
      >
        <AlertTriangle className="mx-auto h-7 w-7 text-amber-300" />
        <p className="text-sm font-semibold">
          {isInvalidCred ? t('login.proxyCredInvalid') : t('login.proxyNetworkError')}
        </p>
        <button
          type="button"
          onClick={() => void probeProxyAuth(true)}
          className="inline-flex items-center justify-center gap-2 rounded-full bg-acid px-5 py-2.5 text-sm font-semibold text-ink transition hover:bg-white"
        >
          <RefreshCw className="h-4 w-4" />
          {t('login.proxyRetry')}
        </button>
      </div>
    </div>
  )
}
