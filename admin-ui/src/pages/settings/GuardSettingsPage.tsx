import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { ErrorNote } from '@/components/ui/error-note'
import { AutoModeCard } from '@/features/settings/components/AutoModeCard'
import { BatchGuardCard } from '@/features/settings/components/BatchGuardCard'
import { EnvNormalizeCard } from '@/features/settings/components/EnvNormalizeCard'
import { PoolBreakerCard } from '@/features/settings/components/PoolBreakerCard'
import { SettingFields } from '@/features/settings/components/SettingFields'
import { SettingsSaveBar } from '@/features/settings/components/SettingsFormShared'
import { GUARD_SETTING_FIELDS, visibleSettingFields } from '@/features/settings/settingSchema'
import { useLegacySettingsController } from '@/features/settings/useLegacySettingsController'
import { useI18n } from '@/lib/i18n'

export default function GuardSettingsPage() {
  const { t } = useI18n()
  const controller = useLegacySettingsController(GUARD_SETTING_FIELDS)
  const { data, isLoading, loadError, mutation, form, cacheStrategyForm, envNormalizeForm, saved, formError,
    envNormalizeErrors, additionalDraft, additionalErrors,
    changeAutoMode, changeBatchGuard, changePoolBreaker, changeEnvNormalize, changeAdditionalDraft, handleSubmit } = controller
  const disabled = isLoading || form === null

  return (
    <div className="space-y-6 pb-[calc(5rem+env(safe-area-inset-bottom))] md:pb-0">
      {loadError != null && <ErrorNote error={loadError} />}
      <form onSubmit={handleSubmit} className="space-y-6">
        <EnvNormalizeCard form={envNormalizeForm} errors={envNormalizeErrors} disabled={isLoading || envNormalizeForm === null} onChange={changeEnvNormalize} />
        <AutoModeCard mode={form?.auto_mode_classifier ?? 'off'} model={form?.auto_mode_classifier_model ?? ''} disabled={disabled} onChange={changeAutoMode} />
        <BatchGuardCard form={form?.batch_guard ?? null} disabled={disabled} onChange={changeBatchGuard} />
        {data && visibleSettingFields(data, GUARD_SETTING_FIELDS).length > 0 && (
          <Card><CardHeader><CardTitle className="text-base">{t('settings.section.userGuards')}</CardTitle></CardHeader>
            <CardContent><SettingFields fields={visibleSettingFields(data, GUARD_SETTING_FIELDS)} draft={additionalDraft} errors={additionalErrors} disabled={disabled} onChange={changeAdditionalDraft} /></CardContent>
          </Card>
        )}
        <PoolBreakerCard form={form?.pool_breaker ?? null} disabled={disabled} onChange={changePoolBreaker} />
        <SettingsSaveBar pending={mutation.isPending} saved={saved} error={mutation.isError ? mutation.error : null} formError={formError} disabled={disabled || cacheStrategyForm === null || data === undefined} />
      </form>
    </div>
  )
}
