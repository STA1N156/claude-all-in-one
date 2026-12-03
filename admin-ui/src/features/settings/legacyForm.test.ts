import { describe, expect, it } from 'vitest'

import { cacheStrategyFormFromSettings } from './cacheStrategy'
import { envNormalizeFormFromSettings } from './envNormalize'
import { buildLegacyRequest, settingsToForm } from './legacyForm'
import { schedulerFormFromSettings } from './scheduler'
import type { SystemSettings } from './types'

function fixture(): SystemSettings {
  return {
    default_proxy: null, egress_pool: null, cache_read_multiplier: 1, cache_cap_ratio: 0.9,
    cache_floor_ratio: 0.5, cache_sim_ttl_secs: 300, cache_max_sessions: 10000,
    cache_strategy: 'sim', cache_credit_models: {}, cache_credit_max_output: 1500,
    cache_credit_discount_only: false, cache_credit_enterprise: true, cache_io_correction: false,
    cache_floor_min_input: 0, rate_limit_cooldown_secs: 300, suspended_cooldown_secs: 3600,
    empty_response_cooldown_secs: 60, empty_response_window_secs: 600, empty_response_threshold: 3,
    affinity_ttl_secs: 300, max_failures: 5, max_switch_attempts: 2, rpm_wait_ms: 10000,
    quota_poll_enabled: true, warmup_enabled: true, warmup_phase1_hours: 2, warmup_phase1_rpm: 2,
    warmup_phase2_hours: 24, warmup_phase2_rpm: 6, warmup_group_policies: {},
    scheduler_algorithm: 'cost_index', cost_index_kappa: 1, cost_index_eta: 3,
    cost_index_start_spacing_ms: 1000, cost_index_pace_ms: 1000, cost_index_pace_max_strikes: 3,
    cost_index_pace_personal: false, cost_index_max_wait_ms: 30000, cost_index_enterprise_price: 3,
    cost_index_cache_ttl_secs: 300, affinity_hold_ms: 0, affinity_migrate_up: true,
    queue_wait_ms: 0, tier_hold_ms: 0, tier_hold_window_ms: 0, rate_limit_pace_ms: 0,
    rate_limit_pace_max_strikes: 0, image_enabled: true, image_max_long_edge: 1568,
    image_max_pixels_single: 1150000, image_max_pixels_multi: 2000000, image_multi_threshold: 3,
    tools_in_prefix: false, cache_point: false, agent_continuation: false, thinking_signature: true,
    q_endpoint: false, default_thinking_effort: 'high', history_thinking_turns: 0,
    auto_mode_classifier: 'off', auto_mode_classifier_model: 'claude-haiku-4-5',
    batch_guard_mode: 'observe', batch_guard_window_secs: 600, batch_guard_threshold: 40,
    batch_guard_block_secs: 21600, batch_guard_prefix_chars: 80,
    batch_guard_block_prefixes: [], batch_guard_allow_prefixes: [],
    pool_breaker_mode: 'enforce', pool_breaker_window_secs: 1800, pool_breaker_threshold: 3,
    env_normalize_providers: [], env_normalize_timezone: 'Asia/Singapore', env_normalize_locale: 'en-US',
  }
}

function request(original: SystemSettings, edit: (form: ReturnType<typeof settingsToForm>) => void, editEnv?: (form: ReturnType<typeof envNormalizeFormFromSettings>) => void) {
  const form = settingsToForm(original)
  edit(form)
  const env = envNormalizeFormFromSettings(original)
  editEnv?.(env)
  return buildLegacyRequest(form, schedulerFormFromSettings(original), cacheStrategyFormFromSettings(original), env, original)
}

describe('设置拆分请求体兼容', () => {
  it('未编辑时所有分区均为空 patch', () => {
    expect(JSON.stringify(request(fixture(), () => {}))).toBe('{}')
  })

  it('通用分区保持拆分前的键、值和序列化顺序', () => {
    const actual = request(fixture(), (form) => {
      form.default_proxy = 'socks5://127.0.0.1:1080'
      form.cache_read_multiplier = '1.25'
      form.max_failures = '8'
      form.image_enabled = false
      form.history_thinking_turns = '3'
    })
    expect(JSON.stringify(actual)).toBe('{"default_proxy":"socks5://127.0.0.1:1080","cache_read_multiplier":1.25,"max_failures":8,"image_enabled":false,"history_thinking_turns":3}')
  })

  it('防护分区保持拆分前的键、值和序列化顺序', () => {
    const actual = request(fixture(), (form) => {
      form.auto_mode_classifier = 'haiku'
      form.auto_mode_classifier_model = 'claude-haiku-custom'
      form.batch_guard = { ...form.batch_guard, mode: 'enforce', threshold: '55' }
      form.pool_breaker = { ...form.pool_breaker, mode: 'observe', window_minutes: '45' }
    }, (env) => {
      env.providers = ['cursor', 'kiro']
      env.timezone = 'UTC'
    })
    expect(JSON.stringify(actual)).toBe('{"auto_mode_classifier":"haiku","auto_mode_classifier_model":"claude-haiku-custom","batch_guard_mode":"enforce","batch_guard_threshold":55,"pool_breaker_mode":"observe","pool_breaker_window_secs":2700,"env_normalize_providers":["cursor","kiro"],"env_normalize_timezone":"UTC"}')
  })
})
