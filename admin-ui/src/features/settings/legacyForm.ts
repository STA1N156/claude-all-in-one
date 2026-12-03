import type { BatchGuardForm } from './components/BatchGuardCard'
import { batchGuardPatch, batchGuardToForm } from './components/BatchGuardCard'
import type { PoolBreakerForm } from './components/PoolBreakerCard'
import { poolBreakerPatch, poolBreakerToForm } from './components/PoolBreakerCard'
import { buildCacheStrategyPatch, type CacheStrategyForm } from './cacheStrategy'
import { buildEnvNormalizePatch, type EnvNormalizeForm } from './envNormalize'
import { buildSchedulerPatch, type SchedulerForm } from './scheduler'
import type { AutoModeClassifier, SystemSettings, SystemSettingsPatch, ThinkingEffort } from './types'

export const settingsInputClass =
  'w-full rounded-2xl border bg-input px-4 py-2.5 text-sm text-foreground outline-none transition-colors placeholder:text-muted-foreground'

export interface WarmupPolicyRow {
  group: string
  rpm: string
  hours: string
}

export interface LegacyFormState {
  default_proxy: string
  egress_pool: string
  cache_read_multiplier: string
  cache_cap_ratio: string
  cache_floor_ratio: string
  cache_sim_ttl_secs: string
  cache_max_sessions: string
  rate_limit_cooldown_secs: string
  suspended_cooldown_secs: string
  empty_response_cooldown_secs: string
  empty_response_window_secs: string
  empty_response_threshold: string
  affinity_ttl_secs: string
  max_failures: string
  max_switch_attempts: string
  rpm_wait_ms: string
  quota_poll_enabled: boolean
  warmup_enabled: boolean
  warmup_phase1_hours: string
  warmup_phase1_rpm: string
  warmup_phase2_hours: string
  warmup_phase2_rpm: string
  warmup_policies: WarmupPolicyRow[]
  image_enabled: boolean
  image_max_long_edge: string
  image_max_pixels_single: string
  image_max_pixels_multi: string
  image_multi_threshold: string
  tools_in_prefix: boolean
  cache_point: boolean
  agent_continuation: boolean
  thinking_signature: boolean
  q_endpoint: boolean
  default_thinking_effort: ThinkingEffort
  history_thinking_turns: string
  auto_mode_classifier: AutoModeClassifier
  auto_mode_classifier_model: string
  cache_floor_min_input: string
  batch_guard: BatchGuardForm
  pool_breaker: PoolBreakerForm
}

export function settingsToForm(s: SystemSettings): LegacyFormState {
  return {
    default_proxy: s.default_proxy ?? '',
    egress_pool: (s.egress_pool ?? []).join('\n'),
    cache_read_multiplier: String(s.cache_read_multiplier),
    cache_cap_ratio: String(s.cache_cap_ratio),
    cache_floor_ratio: String(s.cache_floor_ratio),
    cache_sim_ttl_secs: String(s.cache_sim_ttl_secs),
    cache_max_sessions: String(s.cache_max_sessions),
    rate_limit_cooldown_secs: String(s.rate_limit_cooldown_secs),
    suspended_cooldown_secs: String(s.suspended_cooldown_secs),
    empty_response_cooldown_secs: String(s.empty_response_cooldown_secs),
    empty_response_window_secs: String(s.empty_response_window_secs),
    empty_response_threshold: String(s.empty_response_threshold),
    affinity_ttl_secs: String(s.affinity_ttl_secs),
    max_failures: String(s.max_failures),
    max_switch_attempts: String(s.max_switch_attempts),
    rpm_wait_ms: String(s.rpm_wait_ms ?? 10000),
    quota_poll_enabled: s.quota_poll_enabled,
    warmup_enabled: s.warmup_enabled ?? true,
    warmup_phase1_hours: String(s.warmup_phase1_hours ?? 2),
    warmup_phase1_rpm: String(s.warmup_phase1_rpm ?? 2),
    warmup_phase2_hours: String(s.warmup_phase2_hours ?? 24),
    warmup_phase2_rpm: String(s.warmup_phase2_rpm ?? 6),
    warmup_policies: Object.entries(s.warmup_group_policies ?? {}).map(([group, p]) => ({ group, rpm: String(p.rpm), hours: String(p.hours) })),
    image_enabled: s.image_enabled,
    image_max_long_edge: String(s.image_max_long_edge),
    image_max_pixels_single: String(s.image_max_pixels_single),
    image_max_pixels_multi: String(s.image_max_pixels_multi),
    image_multi_threshold: String(s.image_multi_threshold),
    tools_in_prefix: s.tools_in_prefix,
    cache_point: s.cache_point,
    agent_continuation: s.agent_continuation,
    thinking_signature: s.thinking_signature ?? true,
    q_endpoint: s.q_endpoint ?? false,
    default_thinking_effort: s.default_thinking_effort ?? 'high',
    history_thinking_turns: String(s.history_thinking_turns ?? 0),
    auto_mode_classifier: s.auto_mode_classifier ?? 'off',
    auto_mode_classifier_model: s.auto_mode_classifier_model ?? 'claude-haiku-4-5',
    cache_floor_min_input: String(s.cache_floor_min_input ?? 0),
    batch_guard: batchGuardToForm(s),
    pool_breaker: poolBreakerToForm(s),
  }
}

/** 原设置页的增量 PATCH 构造器，拆路由后两个旧分区继续共用，避免请求体漂移。 */
export function buildLegacyPatch(form: LegacyFormState, original: SystemSettings): SystemSettingsPatch {
  const patch: SystemSettingsPatch = {}
  const proxyValue = form.default_proxy.trim()
  const serverProxy = original.default_proxy ?? ''
  if (proxyValue !== serverProxy) patch.default_proxy = proxyValue === '' ? null : proxyValue

  const poolLines = form.egress_pool.split('\n').map((line) => line.trim()).filter((line) => line !== '')
  const serverPool = original.egress_pool ?? []
  const poolChanged = poolLines.length !== serverPool.length || poolLines.some((line, index) => line !== serverPool[index])
  if (poolChanged) patch.egress_pool = poolLines.length === 0 ? null : poolLines

  const floatFields: Array<[keyof LegacyFormState, keyof SystemSettings]> = [
    ['cache_read_multiplier', 'cache_read_multiplier'], ['cache_cap_ratio', 'cache_cap_ratio'], ['cache_floor_ratio', 'cache_floor_ratio'],
  ]
  for (const [formKey, settingsKey] of floatFields) {
    const parsed = parseFloat(form[formKey] as string)
    if (!isNaN(parsed) && parsed !== (original[settingsKey] as number)) (patch as Record<string, unknown>)[settingsKey] = parsed
  }

  const intFields: Array<[keyof LegacyFormState, keyof SystemSettings]> = [
    ['cache_sim_ttl_secs', 'cache_sim_ttl_secs'], ['cache_max_sessions', 'cache_max_sessions'],
    ['rate_limit_cooldown_secs', 'rate_limit_cooldown_secs'], ['suspended_cooldown_secs', 'suspended_cooldown_secs'],
    ['empty_response_cooldown_secs', 'empty_response_cooldown_secs'], ['empty_response_window_secs', 'empty_response_window_secs'],
    ['empty_response_threshold', 'empty_response_threshold'], ['affinity_ttl_secs', 'affinity_ttl_secs'],
    ['max_failures', 'max_failures'], ['max_switch_attempts', 'max_switch_attempts'],
    ['image_max_long_edge', 'image_max_long_edge'], ['image_max_pixels_single', 'image_max_pixels_single'],
    ['image_max_pixels_multi', 'image_max_pixels_multi'], ['image_multi_threshold', 'image_multi_threshold'],
  ]
  for (const [formKey, settingsKey] of intFields) {
    const parsed = parseInt(form[formKey] as string, 10)
    if (!isNaN(parsed) && parsed !== (original[settingsKey] as number)) (patch as Record<string, unknown>)[settingsKey] = parsed
  }

  const boolFields: Array<keyof SystemSettings & keyof LegacyFormState> = [
    'quota_poll_enabled', 'image_enabled', 'tools_in_prefix', 'cache_point',
    'agent_continuation', 'thinking_signature', 'q_endpoint',
  ]
  for (const key of boolFields) {
    if (form[key] !== original[key]) (patch as Record<string, unknown>)[key] = form[key]
  }

  const strictInt = (value: string): number | null => {
    const parsed = Number(value)
    return value.trim() !== '' && Number.isInteger(parsed) && parsed >= 0 ? parsed : null
  }
  const newIntFields: Array<[keyof LegacyFormState, keyof SystemSettings, number]> = [
    ['rpm_wait_ms', 'rpm_wait_ms', 10000], ['warmup_phase1_hours', 'warmup_phase1_hours', 2],
    ['warmup_phase1_rpm', 'warmup_phase1_rpm', 2], ['warmup_phase2_hours', 'warmup_phase2_hours', 24],
    ['warmup_phase2_rpm', 'warmup_phase2_rpm', 6],
  ]
  for (const [formKey, settingsKey, defaultValue] of newIntFields) {
    const parsed = strictInt(form[formKey] as string)
    if (parsed !== null && parsed !== ((original[settingsKey] as number | undefined) ?? defaultValue)) (patch as Record<string, unknown>)[settingsKey] = parsed
  }
  if (form.warmup_enabled !== (original.warmup_enabled ?? true)) patch.warmup_enabled = form.warmup_enabled

  const policyMap: Record<string, { rpm: number; hours: number }> = {}
  for (const row of form.warmup_policies) {
    const group = row.group.trim()
    const rpm = strictInt(row.rpm)
    const hours = strictInt(row.hours)
    if (group === '' || rpm === null || hours === null) continue
    policyMap[group] = { rpm, hours }
  }
  const serverPolicies = original.warmup_group_policies ?? {}
  const samePolicies = Object.keys(policyMap).length === Object.keys(serverPolicies).length && Object.entries(policyMap).every(([group, policy]) => {
    const server = serverPolicies[group]
    return server !== undefined && server.rpm === policy.rpm && server.hours === policy.hours
  })
  if (!samePolicies) patch.warmup_group_policies = policyMap

  if (form.default_thinking_effort !== (original.default_thinking_effort ?? 'high')) patch.default_thinking_effort = form.default_thinking_effort
  if (form.auto_mode_classifier !== (original.auto_mode_classifier ?? 'off')) patch.auto_mode_classifier = form.auto_mode_classifier
  const model = form.auto_mode_classifier_model.trim()
  if (model !== '' && model !== (original.auto_mode_classifier_model ?? 'claude-haiku-4-5')) patch.auto_mode_classifier_model = model
  const floorMin = strictInt(form.cache_floor_min_input)
  if (floorMin !== null && floorMin !== (original.cache_floor_min_input ?? 0)) patch.cache_floor_min_input = floorMin
  Object.assign(patch, batchGuardPatch(form.batch_guard, original))
  Object.assign(patch, poolBreakerPatch(form.pool_breaker, original))

  const historyTurns = (() => {
    const parsed = Number(form.history_thinking_turns)
    return form.history_thinking_turns.trim() !== '' && Number.isInteger(parsed) ? parsed : null
  })()
  if (historyTurns !== null && historyTurns !== (original.history_thinking_turns ?? 0)) patch.history_thinking_turns = historyTurns
  return patch
}

export function buildLegacyRequest(
  form: LegacyFormState,
  scheduler: SchedulerForm,
  cacheStrategy: CacheStrategyForm,
  envNormalize: EnvNormalizeForm,
  original: SystemSettings,
): SystemSettingsPatch {
  return {
    ...buildLegacyPatch(form, original),
    ...buildSchedulerPatch(scheduler, original),
    ...buildCacheStrategyPatch(cacheStrategy, original),
    ...buildEnvNormalizePatch(envNormalize, original),
  }
}
