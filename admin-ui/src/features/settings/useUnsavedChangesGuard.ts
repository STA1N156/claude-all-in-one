import { useEffect } from 'react'

import { useI18n } from '@/lib/i18n'

export function useUnsavedChangesGuard(dirty: boolean) {
  const { t } = useI18n()

  useEffect(() => {
    if (!dirty) return
    const confirmLeave = () => window.confirm(t('settings.unsavedChangesConfirm'))
    const beforeUnload = (event: BeforeUnloadEvent) => {
      event.preventDefault()
      event.returnValue = ''
    }
    const click = (event: MouseEvent) => {
      if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return
      if (!(event.target instanceof Element)) return
      const anchor = event.target.closest('a[href]')
      if (!(anchor instanceof HTMLAnchorElement) || anchor.target === '_blank' || anchor.hasAttribute('download')) return
      const url = new URL(anchor.href, window.location.href)
      if (url.origin !== window.location.origin) return
      if (url.pathname === window.location.pathname && url.search === window.location.search) return
      if (!confirmLeave()) {
        event.preventDefault()
        event.stopImmediatePropagation()
      }
    }
    document.addEventListener('click', click, true)
    window.addEventListener('beforeunload', beforeUnload)
    return () => {
      document.removeEventListener('click', click, true)
      window.removeEventListener('beforeunload', beforeUnload)
    }
  }, [dirty, t])
}
