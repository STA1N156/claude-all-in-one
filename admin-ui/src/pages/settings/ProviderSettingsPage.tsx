import { useEffect, useMemo, useState } from 'react'
import { Navigate, useParams } from 'react-router-dom'

import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { ErrorNote } from '@/components/ui/error-note'
import { ProviderBadge } from '@/components/ui/provider-badge'
import { SettingFields } from '@/features/settings/components/SettingFields'
import { SettingsSaveBar } from '@/features/settings/components/SettingsFormShared'
import { useSettings, useUpdateSettings } from '@/features/settings/hooks'
import { buildSettingPatch, createSettingDraft, PROVIDER_SETTING_FIELDS, rawProviderFields, visibleSettingFields, type SettingDraft } from '@/features/settings/settingSchema'
import type { SystemSettings } from '@/features/settings/types'
import { useUnsavedChangesGuard } from '@/features/settings/useUnsavedChangesGuard'
import { useI18n } from '@/lib/i18n'
import { providerById } from '@/lib/providers'

export default function ProviderSettingsPage() {
  const { id = '' } = useParams()
  return <ProviderSettingsForm key={id} id={id} />
}

function ProviderSettingsForm({ id }: { id: string }) {
  const provider = providerById(id)
  const { t } = useI18n()
  const { data, isLoading, error: loadError } = useSettings()
  const mutation = useUpdateSettings()
  const [original, setOriginal] = useState<SystemSettings>()
  const [draft, setDraft] = useState<SettingDraft>({})
  const [dirty, setDirty] = useState(false)
  const [saved, setSaved] = useState(false)
  useUnsavedChangesGuard(dirty)

  const described = useMemo(() => original && provider ? visibleSettingFields(original, PROVIDER_SETTING_FIELDS[provider.id] ?? []) : [], [original, provider])
  const raw = useMemo(() => original && provider ? rawProviderFields(original, provider.settingsPrefix, PROVIDER_SETTING_FIELDS[provider.id] ?? []) : [], [original, provider])
  const fields = useMemo(() => [...described, ...raw], [described, raw])
  useEffect(() => {
    if (data && !dirty) setOriginal(data)
  }, [data])
  useEffect(() => {
    if (original) setDraft(createSettingDraft(original, fields))
  }, [original, fields])
  const result = useMemo(() => original ? buildSettingPatch(fields, draft, original) : { patch: {}, errors: {}, warnings: {} }, [original, fields, draft])

  if (!provider || provider.embedded) return <Navigate to="/settings/general" replace />
  const change = (key: string, value: string | boolean) => {
    setSaved(false)
    setDirty(true)
    setDraft((previous) => ({ ...previous, [key]: value }))
  }
  const submit = (event: React.FormEvent) => {
    event.preventDefault()
    if (!original || mutation.isPending || Object.keys(result.errors).length > 0) return
    if (Object.keys(result.patch).length === 0) { setDirty(false); setSaved(true); return }
    mutation.mutate(result.patch, {
      onSuccess: (next) => { setOriginal(next); setDirty(false); setSaved(true) },
    })
  }

  return (
    <div className="space-y-6 pb-[calc(5rem+env(safe-area-inset-bottom))] md:pb-0">
      <div className="flex flex-wrap items-center gap-3">
        <ProviderBadge provider={provider.accountFilter} />
        <div><h2 className="font-semibold">{provider.name}</h2><p className="text-xs text-muted-foreground">{t('settings.providers.onboarding')}：{provider.onboarding}</p></div>
      </div>
      {loadError != null && <ErrorNote error={loadError} />}
      <form onSubmit={submit} className="space-y-6">
        <Card><CardHeader><CardTitle className="text-base">{t('settings.providers.described')}</CardTitle></CardHeader>
          <CardContent>
            {described.length > 0 ? <SettingFields fields={described} draft={draft} errors={result.errors} warnings={result.warnings} disabled={isLoading} onChange={change} /> : <p className="text-sm text-muted-foreground">{t('settings.providers.empty')}</p>}
          </CardContent>
        </Card>
        {raw.length > 0 && (
          <Card><CardHeader><CardTitle className="text-base">{t('settings.providers.raw')}</CardTitle></CardHeader>
            <CardContent><SettingFields fields={raw} draft={draft} errors={result.errors} warnings={result.warnings} disabled={isLoading} onChange={change} /></CardContent>
          </Card>
        )}
        <SettingsSaveBar pending={mutation.isPending} saved={saved} error={mutation.isError ? mutation.error : null} formError={null} disabled={isLoading || !original} />
      </form>
    </div>
  )
}
