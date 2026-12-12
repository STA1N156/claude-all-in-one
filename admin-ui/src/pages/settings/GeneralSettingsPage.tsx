import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { ErrorNote } from '@/components/ui/error-note'
import { LocalCacheCard } from '@/features/settings/components/LocalCacheCard'
import { SchedulerAlgorithmCard } from '@/features/settings/components/SchedulerAlgorithmCard'
import { SettingFields } from '@/features/settings/components/SettingFields'
import { NumberField, SettingsField, SettingsSaveBar, ToggleField } from '@/features/settings/components/SettingsFormShared'
import { settingsInputClass } from '@/features/settings/legacyForm'
import { SCHEDULER_EXTRA_FIELDS, visibleSettingFields } from '@/features/settings/settingSchema'
import { THINKING_EFFORTS } from '@/features/settings/types'
import { useLegacySettingsController } from '@/features/settings/useLegacySettingsController'
import { useI18n } from '@/lib/i18n'

export default function GeneralSettingsPage() {
  const { t } = useI18n()
  const controller = useLegacySettingsController(SCHEDULER_EXTRA_FIELDS)
  const { data, isLoading, loadError, mutation, form, schedulerForm, saved, formError,
    schedulerErrors, groupOptions, set, setScheduler,
    additionalDraft, additionalErrors, changeAdditionalDraft,
    setPolicyRow, addPolicyRow, removePolicyRow, handleSubmit } = controller
  const disabled = isLoading || form === null

  return (
    <div className="space-y-6 pb-[calc(5rem+env(safe-area-inset-bottom))] md:pb-0">
      {loadError != null && <ErrorNote error={loadError} />}
      <LocalCacheCard />
      <form onSubmit={handleSubmit} className="space-y-6">
        <Card><CardHeader><CardTitle className="text-base">{t('settings.section.proxy')}</CardTitle></CardHeader>
          <CardContent className="space-y-4">
            <SettingsField label={t('settings.field.defaultProxy')}><input type="text" value={form?.default_proxy ?? ''} onChange={(event) => set('default_proxy', event.target.value)} placeholder={t('settings.field.defaultProxyPlaceholder')} spellCheck={false} autoComplete="off" disabled={disabled} className={settingsInputClass} /></SettingsField>
            <SettingsField label={t('settings.field.egressPool')} hint={t('settings.field.egressPoolHint')}><textarea value={form?.egress_pool ?? ''} onChange={(event) => set('egress_pool', event.target.value)} placeholder={t('settings.field.egressPoolPlaceholder')} spellCheck={false} rows={3} disabled={disabled} className={`${settingsInputClass} font-mono`} /></SettingsField>
          </CardContent>
        </Card>

        <Card><CardHeader><CardTitle className="text-base">{t('settings.section.cache')}</CardTitle></CardHeader>
          <CardContent className="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
            <NumberField label={t('settings.field.cacheReadMultiplier')} value={form?.cache_read_multiplier ?? ''} onChange={(value) => set('cache_read_multiplier', value)} disabled={disabled} step="any" />
            <NumberField label={t('settings.field.cacheCapRatio')} value={form?.cache_cap_ratio ?? ''} onChange={(value) => set('cache_cap_ratio', value)} disabled={disabled} step="any" />
            <NumberField label={t('settings.field.cacheFloorRatio')} value={form?.cache_floor_ratio ?? ''} onChange={(value) => set('cache_floor_ratio', value)} disabled={disabled} step="any" />
            <NumberField label={t('settings.field.cacheFloorMinInput')} value={form?.cache_floor_min_input ?? ''} onChange={(value) => set('cache_floor_min_input', value)} disabled={disabled} hint={t('settings.field.cacheFloorMinInputHint')} />
            <NumberField label={t('settings.field.cacheSimTtlSecs')} value={form?.cache_sim_ttl_secs ?? ''} onChange={(value) => set('cache_sim_ttl_secs', value)} disabled={disabled} />
            <NumberField label={t('settings.field.cacheMaxSessions')} value={form?.cache_max_sessions ?? ''} onChange={(value) => set('cache_max_sessions', value)} disabled={disabled} />
          </CardContent>
        </Card>

        <Card><CardHeader><CardTitle className="text-base">{t('settings.section.scheduler')}</CardTitle></CardHeader>
          <CardContent className="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
            <NumberField label={t('settings.field.rateLimitCooldownSecs')} value={form?.rate_limit_cooldown_secs ?? ''} onChange={(value) => set('rate_limit_cooldown_secs', value)} disabled={disabled} />
            <NumberField label={t('settings.field.suspendedCooldownSecs')} value={form?.suspended_cooldown_secs ?? ''} onChange={(value) => set('suspended_cooldown_secs', value)} disabled={disabled} />
            <NumberField label={t('settings.field.emptyResponseCooldownSecs')} value={form?.empty_response_cooldown_secs ?? ''} onChange={(value) => set('empty_response_cooldown_secs', value)} disabled={disabled} />
            <NumberField label={t('settings.field.emptyResponseWindowSecs')} value={form?.empty_response_window_secs ?? ''} onChange={(value) => set('empty_response_window_secs', value)} disabled={disabled} />
            <NumberField label={t('settings.field.emptyResponseThreshold')} value={form?.empty_response_threshold ?? ''} onChange={(value) => set('empty_response_threshold', value)} disabled={disabled} />
            <NumberField label={t('settings.field.affinityTtlSecs')} value={form?.affinity_ttl_secs ?? ''} onChange={(value) => set('affinity_ttl_secs', value)} disabled={disabled} />
            <NumberField label={t('settings.field.maxFailures')} value={form?.max_failures ?? ''} onChange={(value) => set('max_failures', value)} disabled={disabled} />
            <NumberField label={t('settings.field.maxSwitchAttempts')} value={form?.max_switch_attempts ?? ''} onChange={(value) => set('max_switch_attempts', value)} disabled={disabled} min={1} hint={t('settings.field.maxSwitchAttemptsHint')} />
            <NumberField label={t('settings.field.rpmWaitMs')} value={form?.rpm_wait_ms ?? ''} onChange={(value) => set('rpm_wait_ms', value)} disabled={disabled} hint={t('settings.field.rpmWaitMsHint')} />
            <div className="sm:col-span-2 lg:col-span-3"><ToggleField label={t('settings.field.quotaPollEnabled')} checked={form?.quota_poll_enabled ?? false} onChange={(value) => set('quota_poll_enabled', value)} disabled={disabled} /></div>
            {data && visibleSettingFields(data, SCHEDULER_EXTRA_FIELDS).length > 0 && (
              <div className="sm:col-span-2 lg:col-span-3"><SettingFields fields={visibleSettingFields(data, SCHEDULER_EXTRA_FIELDS)} draft={additionalDraft} errors={additionalErrors} disabled={disabled} onChange={changeAdditionalDraft} /></div>
            )}
          </CardContent>
        </Card>
        <SchedulerAlgorithmCard form={schedulerForm} errors={schedulerErrors} disabled={isLoading || schedulerForm === null} onChange={setScheduler} />

        <Card><CardHeader><CardTitle className="text-base">{t('settings.section.warmup')}</CardTitle></CardHeader>
          <CardContent className="space-y-4">
            <ToggleField label={t('settings.field.warmupEnabled')} hint={t('settings.field.warmupEnabledHint')} checked={form?.warmup_enabled ?? true} onChange={(value) => set('warmup_enabled', value)} disabled={disabled} />
            <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
              <NumberField label={t('settings.field.warmupPhase1Hours')} value={form?.warmup_phase1_hours ?? ''} onChange={(value) => set('warmup_phase1_hours', value)} disabled={disabled} />
              <NumberField label={t('settings.field.warmupPhase1Rpm')} value={form?.warmup_phase1_rpm ?? ''} onChange={(value) => set('warmup_phase1_rpm', value)} disabled={disabled} min={1} />
              <NumberField label={t('settings.field.warmupPhase2Hours')} value={form?.warmup_phase2_hours ?? ''} onChange={(value) => set('warmup_phase2_hours', value)} disabled={disabled} />
              <NumberField label={t('settings.field.warmupPhase2Rpm')} value={form?.warmup_phase2_rpm ?? ''} onChange={(value) => set('warmup_phase2_rpm', value)} disabled={disabled} min={1} />
            </div>
            <div className="space-y-2">
              <span className="block text-sm font-medium">{t('settings.field.warmupPolicies')}</span>
              <p className="text-xs text-muted-foreground">{t('settings.field.warmupPoliciesHint')}</p>
              {(form?.warmup_policies ?? []).map((row, index) => (
                <div key={index} className="grid grid-cols-2 gap-2 sm:flex sm:flex-wrap sm:items-center">
                  <select value={row.group} onChange={(event) => setPolicyRow(index, { group: event.target.value })} disabled={disabled} className={`${settingsInputClass} col-span-2 sm:w-44`}>
                    <option value="" disabled>{t('settings.field.warmupPolicyGroupPlaceholder')}</option>
                    {groupOptions.filter((group) => group === row.group || !(form?.warmup_policies ?? []).some((item, i) => i !== index && item.group === group)).map((group) => <option key={group} value={group}>{group}</option>)}
                  </select>
                  <input aria-label={t('settings.field.warmupPolicyRpmPlaceholder')} type="number" min={1} value={row.rpm} onChange={(event) => setPolicyRow(index, { rpm: event.target.value })} disabled={disabled} className={`${settingsInputClass} sm:w-28`} />
                  <input aria-label={t('settings.field.warmupPolicyHoursPlaceholder')} type="number" min={0} value={row.hours} onChange={(event) => setPolicyRow(index, { hours: event.target.value })} disabled={disabled} className={`${settingsInputClass} sm:w-32`} />
                  <Button type="button" variant="ghost" size="sm" onClick={() => removePolicyRow(index)} disabled={disabled}>{t('settings.field.warmupPolicyRemove')}</Button>
                </div>
              ))}
              <Button type="button" variant="outline" size="sm" onClick={addPolicyRow} disabled={disabled}>{t('settings.field.warmupPolicyAdd')}</Button>
            </div>
          </CardContent>
        </Card>

        <Card><CardHeader><CardTitle className="text-base">{t('settings.section.image')}</CardTitle></CardHeader>
          <CardContent className="space-y-4">
            <ToggleField label={t('settings.field.imageEnabled')} checked={form?.image_enabled ?? false} onChange={(value) => set('image_enabled', value)} disabled={disabled} />
            <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
              <NumberField label={t('settings.field.imageMaxLongEdge')} value={form?.image_max_long_edge ?? ''} onChange={(value) => set('image_max_long_edge', value)} disabled={disabled} />
              <NumberField label={t('settings.field.imageMaxPixelsSingle')} value={form?.image_max_pixels_single ?? ''} onChange={(value) => set('image_max_pixels_single', value)} disabled={disabled} />
              <NumberField label={t('settings.field.imageMaxPixelsMulti')} value={form?.image_max_pixels_multi ?? ''} onChange={(value) => set('image_max_pixels_multi', value)} disabled={disabled} />
              <NumberField label={t('settings.field.imageMultiThreshold')} value={form?.image_multi_threshold ?? ''} onChange={(value) => set('image_multi_threshold', value)} disabled={disabled} />
            </div>
          </CardContent>
        </Card>

        <Card><CardHeader><CardTitle className="text-base">{t('settings.section.thinking')}</CardTitle></CardHeader>
          <CardContent className="space-y-3">
            <div><span className="mb-2 block text-sm font-medium">{t('settings.field.defaultThinkingEffort')}</span>
              <div className="flex max-w-full flex-wrap gap-1 rounded-2xl border bg-muted p-1">{THINKING_EFFORTS.map((level) => <button key={level} type="button" disabled={disabled} onClick={() => set('default_thinking_effort', level)} title={t(`settings.effort.${level}Hint`)} className={`rounded-xl px-3 py-1.5 text-sm ${form?.default_thinking_effort === level ? 'bg-background font-medium shadow-sm' : 'text-muted-foreground'}`}>{level}</button>)}</div>
              <p className="mt-2 text-xs text-muted-foreground">{t('settings.field.defaultThinkingEffortHint')}</p><p className="mt-1 text-xs text-muted-foreground">{t(`settings.effort.${form?.default_thinking_effort ?? 'high'}Hint`)}</p>
            </div>
            <NumberField label={t('settings.field.historyThinkingTurns')} value={form?.history_thinking_turns ?? ''} onChange={(value) => set('history_thinking_turns', value)} disabled={disabled} min={null} hint={t('settings.field.historyThinkingTurnsHint')} />
          </CardContent>
        </Card>

        <Card><CardHeader><CardTitle className="text-base">{t('settings.section.experimental')}</CardTitle></CardHeader>
          <CardContent className="space-y-4">
            <ToggleField label={t('settings.field.toolsInPrefix')} hint={t('settings.field.toolsInPrefixHint')} checked={form?.tools_in_prefix ?? false} onChange={(value) => set('tools_in_prefix', value)} disabled={disabled} />
            <ToggleField label={t('settings.field.cachePoint')} hint={t('settings.field.cachePointHint')} checked={form?.cache_point ?? false} onChange={(value) => set('cache_point', value)} disabled={disabled} />
            <ToggleField label={t('settings.field.agentContinuation')} hint={t('settings.field.agentContinuationHint')} checked={form?.agent_continuation ?? false} onChange={(value) => set('agent_continuation', value)} disabled={disabled} />
            <ToggleField label={t('settings.field.thinkingSignature')} hint={t('settings.field.thinkingSignatureHint')} checked={form?.thinking_signature ?? true} onChange={(value) => set('thinking_signature', value)} disabled={disabled} />
            <ToggleField label={t('settings.field.qEndpoint')} hint={t('settings.field.qEndpointHint')} checked={form?.q_endpoint ?? false} onChange={(value) => set('q_endpoint', value)} disabled={disabled} />
          </CardContent>
        </Card>
        <SettingsSaveBar pending={mutation.isPending} saved={saved} error={mutation.isError ? mutation.error : null} formError={formError} disabled={disabled || data === undefined} />
      </form>
    </div>
  )
}
