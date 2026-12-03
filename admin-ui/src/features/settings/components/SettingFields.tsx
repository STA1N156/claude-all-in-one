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
  return (
    <div className="grid gap-5 lg:grid-cols-2">
      {fields.map((field) => {
        const value = draft[field.key] ?? (field.type === 'boolean' ? false : '')
        const wide = !['boolean', 'number', 'select'].includes(field.type)
        return (
          <div key={field.key} className={wide ? 'min-w-0 lg:col-span-2' : 'min-w-0'}>
            {field.type === 'boolean' ? (
              <label className="flex cursor-pointer items-start gap-3">
                <input type="checkbox" className="mt-1 h-4 w-4" checked={value === true} disabled={disabled} onChange={(event) => onChange(field.key, event.target.checked)} />
                <span><span className="block text-sm font-medium">{field.name}</span><code className="text-xs text-muted-foreground">{field.key}</code></span>
              </label>
            ) : (
              <label className="block space-y-1.5">
                <span className="block text-sm font-medium">{field.name}</span>
                <code className="block break-all text-xs text-muted-foreground">{field.key}</code>
                {field.type === 'select' ? (
                  <select value={String(value)} disabled={disabled} onChange={(event) => onChange(field.key, event.target.value)} className={settingsInputClass}>
                    {field.options?.map((option) => <option key={option} value={option}>{option}</option>)}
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
            <p className="mt-1.5 text-xs text-muted-foreground">{field.description}</p>
            {errors[field.key] && <p role="alert" className="mt-1.5 text-xs text-rose-600 dark:text-rose-300">{errors[field.key]}</p>}
            {!errors[field.key] && warnings[field.key] && <p role="status" className="mt-1.5 text-xs text-amber-700 dark:text-amber-300">{warnings[field.key]}</p>}
          </div>
        )
      })}
    </div>
  )
}
