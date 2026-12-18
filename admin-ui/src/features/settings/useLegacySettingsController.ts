import { useEffect, useRef, useState, type FormEvent } from 'react'

import { useGroups } from '@/features/groups/hooks'
import { useI18n } from '@/lib/i18n'

import { cacheStrategyFormFromSettings, hasCacheStrategyErrors, validateCacheStrategyForm, type CacheStrategyForm } from './cacheStrategy'
import { envNormalizeFormFromSettings, hasEnvNormalizeErrors, validateEnvNormalizeForm, type EnvNormalizeForm } from './envNormalize'
import { useSettings, useUpdateSettings } from './hooks'
import { buildLegacyRequest, settingsToForm, type LegacyFormState, type WarmupPolicyRow } from './legacyForm'
import { schedulerFormFromSettings, validateSchedulerForm, type SchedulerForm } from './scheduler'
import { buildSettingPatch, createSettingDraft, type SettingDraft, type SettingField } from './settingSchema'
import { useUnsavedChangesGuard } from './useUnsavedChangesGuard'

export function useLegacySettingsController(additionalFields: SettingField[] = []) {
  const { t } = useI18n()
  const { data, isLoading, error: loadError } = useSettings()
  const { data: groups } = useGroups()
  const mutation = useUpdateSettings()
  const [form, setForm] = useState<LegacyFormState | null>(null)
  const [schedulerForm, setSchedulerForm] = useState<SchedulerForm | null>(null)
  const [cacheStrategyForm, setCacheStrategyForm] = useState<CacheStrategyForm | null>(null)
  const [envNormalizeForm, setEnvNormalizeForm] = useState<EnvNormalizeForm | null>(null)
  const [additionalDraft, setAdditionalDraft] = useState<SettingDraft>({})
  const [dirty, setDirty] = useState(false)
  const [saved, setSaved] = useState(false)
  useUnsavedChangesGuard(dirty)
  const [formError, setFormError] = useState<string | null>(null)
  const savedTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  useEffect(() => {
    if (data !== undefined && form === null) {
      setForm(settingsToForm(data))
      setSchedulerForm(schedulerFormFromSettings(data))
      setCacheStrategyForm(cacheStrategyFormFromSettings(data))
      setEnvNormalizeForm(envNormalizeFormFromSettings(data))
      setAdditionalDraft(createSettingDraft(data, additionalFields))
    }
  }, [data, form])

  const set = (key: keyof LegacyFormState, value: string | boolean) => {
    setSaved(false); setDirty(true)
    setForm((previous) => previous === null ? previous : { ...previous, [key]: value })
  }
  const setScheduler = <K extends keyof SchedulerForm>(key: K, value: SchedulerForm[K]) => {
    setSaved(false); setDirty(true)
    setSchedulerForm((previous) => previous === null ? previous : { ...previous, [key]: value })
  }
  const changeCacheStrategy = (next: CacheStrategyForm) => { setSaved(false); setDirty(true); setCacheStrategyForm(next) }
  const changeEnvNormalize = (next: EnvNormalizeForm) => { setSaved(false); setDirty(true); setEnvNormalizeForm(next) }
  const changeAutoMode = (patch: Partial<LegacyFormState>) => {
    setSaved(false); setDirty(true)
    setForm((previous) => previous === null ? previous : { ...previous, ...patch })
  }
  const changeBatchGuard = (next: LegacyFormState['batch_guard']) => {
    setSaved(false); setDirty(true)
    setForm((previous) => previous === null ? previous : { ...previous, batch_guard: next })
  }
  const changePoolBreaker = (next: LegacyFormState['pool_breaker']) => {
    setSaved(false); setDirty(true)
    setForm((previous) => previous === null ? previous : { ...previous, pool_breaker: next })
  }
  const setPolicyRow = (index: number, patch: Partial<WarmupPolicyRow>) => {
    setSaved(false); setDirty(true)
    setForm((previous) => previous === null ? previous : { ...previous, warmup_policies: previous.warmup_policies.map((row, i) => i === index ? { ...row, ...patch } : row) })
  }
  const addPolicyRow = () => {
    setSaved(false); setDirty(true)
    setForm((previous) => previous === null ? previous : { ...previous, warmup_policies: [...previous.warmup_policies, { group: '', rpm: '2', hours: '24' }] })
  }
  const removePolicyRow = (index: number) => {
    setSaved(false); setDirty(true)
    setForm((previous) => previous === null ? previous : { ...previous, warmup_policies: previous.warmup_policies.filter((_, i) => i !== index) })
  }

  const schedulerErrors = schedulerForm !== null && data !== undefined ? validateSchedulerForm(schedulerForm, data) : {}
  const cacheStrategyErrors = cacheStrategyForm !== null ? validateCacheStrategyForm(cacheStrategyForm) : { rows: {} }
  const envNormalizeErrors = envNormalizeForm !== null ? validateEnvNormalizeForm(envNormalizeForm) : {}
  const additionalResult = data !== undefined ? buildSettingPatch(additionalFields, additionalDraft, data) : { patch: {}, errors: {} }
  const groupOptions = Array.from(new Set([...(groups ?? []).map((group) => group.name), ...(form?.warmup_policies ?? []).map((row) => row.group)])).filter((name) => name !== '')
  const changeAdditionalDraft = (key: string, value: string | boolean) => {
    setSaved(false); setDirty(true)
    setAdditionalDraft((previous) => ({ ...previous, [key]: value }))
  }

  const handleSubmit = (event: FormEvent) => {
    event.preventDefault()
    if (!form || !schedulerForm || !cacheStrategyForm || !envNormalizeForm || !data || mutation.isPending) return
    const phase1 = Number(form.warmup_phase1_hours)
    const phase2 = Number(form.warmup_phase2_hours)
    if (Number.isInteger(phase1) && Number.isInteger(phase2) && phase2 < phase1) {
      setFormError(t('settings.field.warmupPhaseOrderError'))
      return
    }
    if (Object.keys(schedulerErrors).length > 0) { setFormError(t('settings.schedulerAlgo.invalidSubmit')); return }
    if (hasCacheStrategyErrors(cacheStrategyErrors)) { setFormError(t('settings.cacheStrategy.invalidSubmit')); return }
    if (hasEnvNormalizeErrors(envNormalizeErrors)) { setFormError(t('settings.envNormalize.invalidSubmit')); return }
    const additionalError = Object.values(additionalResult.errors)[0]
    if (additionalError) { setFormError(additionalError); return }
    setFormError(null)
    const patch = {
      ...buildLegacyRequest(form, schedulerForm, cacheStrategyForm, envNormalizeForm, data),
      ...additionalResult.patch,
    }
    for (const key of Object.keys(patch) as (keyof typeof patch)[]) {
      if (key.startsWith('cache_')) delete patch[key]
    }
    if (Object.keys(patch).length === 0) { setDirty(false); setSaved(true); return }
    mutation.mutate(patch, {
      onSuccess: (newData) => {
        setForm(settingsToForm(newData))
        setSchedulerForm(schedulerFormFromSettings(newData))
        setCacheStrategyForm(cacheStrategyFormFromSettings(newData))
        setEnvNormalizeForm(envNormalizeFormFromSettings(newData))
        setAdditionalDraft(createSettingDraft(newData, additionalFields))
        setDirty(false)
        setSaved(true)
        if (savedTimerRef.current !== null) clearTimeout(savedTimerRef.current)
        savedTimerRef.current = setTimeout(() => setSaved(false), 3000)
      },
    })
  }

  return {
    data, isLoading, loadError, mutation, form, schedulerForm, cacheStrategyForm, envNormalizeForm,
    saved, formError, schedulerErrors, cacheStrategyErrors, envNormalizeErrors, groupOptions,
    additionalDraft, changeAdditionalDraft, additionalErrors: additionalResult.errors,
    set, setScheduler, changeCacheStrategy, changeEnvNormalize, changeAutoMode,
    changeBatchGuard, changePoolBreaker, setPolicyRow, addPolicyRow, removePolicyRow, handleSubmit,
  }
}

export type LegacySettingsController = ReturnType<typeof useLegacySettingsController>
