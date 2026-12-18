import { useI18n } from '@/lib/i18n'
import { cn } from '@/lib/utils'

import { settingsInputClass } from '../legacyForm'
import type { SettingDraft, SettingField } from '../settingSchema'

interface SettingFieldsProps {
  fields: SettingField[]
  draft: SettingDraft
  errors: Record<string, string>
  warnings?: Record<string, string>
  disabled?: boolean
  onChange: (key: string, value: string | boolean) => void
}

export function SettingFields({ fields, draft, errors, warnings = {}, disabled = false, onChange }: SettingFieldsProps) {
  const { t } = useI18n()
  return (
    <div className="grid gap-5 lg:grid-cols-2">
      {fields.map((field) => {
        const value = draft[field.key] ?? (field.type === 'boolean' ? false : '')
        const wide = !['boolean', 'number', 'select'].includes(field.type)
        const label = field.nameKey ? t(field.nameKey) : field.name
        const description = field.descriptionKey ? t(field.descriptionKey) : field.description
        return (
          <div key={field.key} className={wide ? 'min-w-0 lg:col-span-2' : 'min-w-0'}>
            {field.type === 'boolean' ? (
              <label className="flex cursor-pointer items-start gap-3">
                <input
                  type="checkbox"
                  role="switch"
                  aria-checked={value === true}
                  data-setting-key={field.key}
                  className="peer sr-only"
                  checked={value === true}
                  disabled={disabled}
                  onChange={(event) => onChange(field.key, event.target.checked)}
                />
                <span
                  aria-hidden="true"
                  className="relative mt-0.5 inline-flex h-5 w-9 shrink-0 items-center rounded-full bg-muted-foreground/30 transition-colors peer-checked:bg-primary peer-focus-visible:ring-2 peer-focus-visible:ring-ring/50 peer-disabled:opacity-50"
                >
                  <span
                    className={cn(
                      'inline-block h-3.5 w-3.5 rounded-full bg-white shadow-sm transition-transform',
                      value === true ? 'translate-x-4.5' : 'translate-x-0.5',
                    )}
                  />
                </span>
                <span><span className="block text-sm font-medium">{label}</span><code className="text-xs text-muted-foreground">{field.key}</code></span>
              </label>
            ) : (
              <label className="block space-y-1.5">
                <span className="block text-sm font-medium">{label}</span>
                <code className="block break-all text-xs text-muted-foreground">{field.key}</code>
                {field.type === 'select' ? (
                  <select data-setting-key={field.key} value={String(value)} disabled={disabled} onChange={(event) => onChange(field.key, event.target.value)} className={settingsInputClass}>
                    {field.options?.map((option) => (
                      <option key={option} value={option}>
                        {field.optionLabelKeys?.[option] ? t(field.optionLabelKeys[option]) : option}
                      </option>
                    ))}
                  </select>
                ) : field.type === 'number' ? (
                  <input type="number" value={String(value)} min={field.min} max={field.max} step={field.integer ? 1 : 'any'} disabled={disabled} onChange={(event) => onChange(field.key, event.target.value)} className={settingsInputClass} />
                ) : ['json', 'stringList', 'text', 'promptRewrites'].includes(field.type) && (field.type !== 'text' || (field.maxChars ?? 0) > 200 || field.raw) ? (
                  <textarea value={String(value)} rows={field.type === 'json' ? 6 : 4} spellCheck={false} disabled={disabled} onChange={(event) => onChange(field.key, event.target.value)} className={`${settingsInputClass} ${field.type === 'json' || field.type === 'promptRewrites' ? 'font-mono text-xs' : ''}`} />
                ) : (
                  <input type="text" value={String(value)} spellCheck={false} disabled={disabled} onChange={(event) => onChange(field.key, event.target.value)} className={settingsInputClass} />
                )}
              </label>
            )}
            <p className="mt-1.5 text-xs text-muted-foreground">{description}</p>
            {errors[field.key] && <p role="alert" className="mt-1.5 text-xs text-rose-600 dark:text-rose-300">{errors[field.key]}</p>}
            {!errors[field.key] && warnings[field.key] && <p role="status" className="mt-1.5 text-xs text-amber-700 dark:text-amber-300">{warnings[field.key]}</p>}
          </div>
        )
      })}
    </div>
  )
}
