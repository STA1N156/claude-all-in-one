import { Info } from 'lucide-react'
import { NavLink, Outlet } from 'react-router-dom'

import { useI18n } from '@/lib/i18n'
import { STANDALONE_PROVIDERS } from '@/lib/providers'
import { cn } from '@/lib/utils'

export default function SettingsPage() {
  const { t } = useI18n()
  const tabs = [
    { to: '/settings/general', label: t('settings.tab.general') },
    { to: '/settings/guard', label: t('settings.tab.guard') },
    ...STANDALONE_PROVIDERS.map((provider) => ({ to: `/settings/providers/${provider.id}`, label: provider.name })),
    { to: '/settings/workers', label: t('settings.tab.workers') },
  ]
  return (
    <div className="space-y-6">
      <header>
        <p className="eyebrow">Settings</p>
        <h1 className="mt-2 font-display text-4xl font-black tracking-[-0.04em]">{t('settings.title')}</h1>
        <p className="mt-2 text-sm text-muted-foreground">{t('settings.subtitle')}</p>
      </header>
      <div className="flex items-start gap-2 rounded-xl bg-muted/50 px-4 py-3 text-xs text-muted-foreground">
        <Info className="mt-0.5 h-3.5 w-3.5 shrink-0" /><span>{t('settings.restartNote')}</span>
      </div>
      <nav aria-label={t('settings.title')} className="scrollbar-none flex max-w-full gap-1 overflow-x-auto whitespace-nowrap rounded-2xl bg-black/5 p-1 dark:bg-white/10">
        {tabs.map((tab) => (
          <NavLink key={tab.to} to={tab.to} className={({ isActive }) => cn('shrink-0 rounded-xl px-3 py-2 text-xs font-medium', isActive ? 'bg-acid text-ink' : 'text-muted-foreground hover:text-foreground')}>
            {tab.label}
          </NavLink>
        ))}
      </nav>
      <Outlet />
    </div>
  )
}
