import type { ReactNode } from 'react'
import { Loader2 } from 'lucide-react'

import { Button } from '@/components/ui/button'
import { ErrorNote } from '@/components/ui/error-note'
import { useI18n } from '@/lib/i18n'
import { settingsInputClass } from '../legacyForm'

export function SettingsField({ label, hint, children }: { label: string; hint?: string; children: ReactNode }) {
  return (
    <div className="min-w-0 space-y-1.5">
      <label className="text-xs font-medium text-muted-foreground">{label}</label>
      {children}
      {hint && <p className="text-xs text-muted-foreground">{hint}</p>}
    </div>
  )
}

export function NumberField({ label, value, onChange, disabled, min = 0, step = 1, hint }: {
  label: string; value: string; onChange: (value: string) => void; disabled: boolean; min?: number | null; step?: number | 'any'; hint?: string
}) {
  return <SettingsField label={label} hint={hint}><input type="number" min={min ?? undefined} step={step} value={value} onChange={(event) => onChange(event.target.value)} disabled={disabled} className={settingsInputClass} /></SettingsField>
}

export function ToggleField({ label, hint, checked, onChange, disabled }: {
  label: string; hint?: string; checked: boolean; onChange: (checked: boolean) => void; disabled: boolean
}) {
  return (
    <label className="flex cursor-pointer items-start gap-3">
      <input type="checkbox" checked={checked} onChange={(event) => onChange(event.target.checked)} disabled={disabled} className="mt-0.5 h-4 w-4 rounded" />
      <span><span className="block text-sm font-medium">{label}</span>{hint && <span className="block text-xs text-muted-foreground">{hint}</span>}</span>
    </label>
  )
}

export function SettingsSaveBar({ pending, saved, error, formError, disabled }: {
  pending: boolean; saved: boolean; error: unknown; formError: string | null; disabled: boolean
}) {
  const { t } = useI18n()
  return (
    <>
      {error != null && <ErrorNote error={error} labelKey="common.actionFailed" />}
      {formError !== null && <p className="text-sm text-rose-600 dark:text-rose-300">{formError}</p>}
      <div data-settings-save-bar className="fixed inset-x-0 bottom-0 z-30 flex items-center justify-end gap-3 border-t bg-background/95 px-4 pb-[calc(0.75rem+env(safe-area-inset-bottom))] pt-3 shadow-lg md:static md:border-0 md:bg-transparent md:p-0 md:shadow-none">
        {saved && <span className="text-sm text-emerald-700 dark:text-emerald-300">{t('settings.saved')}</span>}
        <Button type="submit" disabled={disabled || pending}>
          {pending && <Loader2 className="h-4 w-4 animate-spin" />}
          {pending ? t('settings.saving') : t('settings.save')}
        </Button>
      </div>
    </>
  )
}
