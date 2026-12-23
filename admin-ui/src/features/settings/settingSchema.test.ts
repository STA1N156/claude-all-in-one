import { describe, expect, it } from 'vitest'

import { buildSettingPatch, createSettingDraft, GUARD_SETTING_FIELDS, PROVIDER_SETTING_FIELDS, rawProviderFields, SCHEDULER_EXTRA_FIELDS, visibleSettingFields } from './settingSchema'
import type { SystemSettings } from './types'

const settings = (values: Record<string, unknown>) => values as unknown as SystemSettings

describe('渠道设置描述表', () => {
  it('只显示 GET 实际返回的键，未描述键进入原始 JSON 区', () => {
    const data = settings({ agy_web_search: true, agy_future: { x: 1 } })
    expect(visibleSettingFields(data, PROVIDER_SETTING_FIELDS.agy).map((field) => field.key)).toEqual(['agy_web_search'])
    expect(rawProviderFields(data, 'agy_', PROVIDER_SETTING_FIELDS.agy).map((field) => field.key)).toEqual(['agy_future'])
  })

  it('只提交改动键，JSON 仅重排格式不会提交', () => {
    const fields = PROVIDER_SETTING_FIELDS.cursor
    const data = settings({ cursor_cache_floor_ratio: 0.2, cursor_context_report_mult: 1, cursor_extra_models: [{ id: 'x' }] })
    const draft = createSettingDraft(data, fields)
    draft.cursor_cache_floor_ratio = '0.4'
    draft.cursor_extra_models = '[ { "id": "x" } ]'
    const result = buildSettingPatch(fields, draft, data)
    expect(result.errors).toEqual({})
    expect(result.patch).toEqual({ cursor_cache_floor_ratio: 0.4 })
  })

  it('JSON 解析失败时就地报错且不生成该键 patch', () => {
    const data = settings({ kiro_extra_models: [] })
    const draft = createSettingDraft(data, PROVIDER_SETTING_FIELDS.kiro)
    draft.kiro_extra_models = '[{"id":]'
    const result = buildSettingPatch(PROVIDER_SETTING_FIELDS.kiro, draft, data)
    expect(result.patch).toEqual({})
    expect(result.errors.kiro_extra_models).toContain('JSON 解析失败')
  })

  it('agy_prompt_rewrites 支持关闭语义并校验规则', () => {
    const fields = PROVIDER_SETTING_FIELDS.agy
    const data = settings({ agy_prompt_rewrites: '' })
    const draft = createSettingDraft(data, fields)
    draft.agy_prompt_rewrites = 'off'
    expect(buildSettingPatch(fields, draft, data).patch).toEqual({ agy_prompt_rewrites: 'off' })
    draft.agy_prompt_rewrites = '[{"name":"codex","pattern":"You are Codex","replace":"You are a coding agent.","enabled":true}]'
    expect(buildSettingPatch(fields, draft, data).errors).toEqual({})
    draft.agy_prompt_rewrites = '[{"name":"bad","pattern":"x*","replace":"y"}]'
    expect(buildSettingPatch(fields, draft, data).errors.agy_prompt_rewrites).toContain('不能匹配空串')
  })

  it('JS 不支持的正则只提示且仍提交，JSON 结构错误仍拦截', () => {
    const fields = PROVIDER_SETTING_FIELDS.agy
    const data = settings({ agy_prompt_rewrites: '' })
    const draft = createSettingDraft(data, fields)
    draft.agy_prompt_rewrites = '[{"name":"codex","pattern":"(?i)codex","replace":"Codex"}]'
    const rustOnly = buildSettingPatch(fields, draft, data)
    expect(rustOnly.errors).toEqual({})
    expect(rustOnly.warnings.agy_prompt_rewrites).toContain('前端无法预检，保存时以后端校验为准')
    expect(rustOnly.patch).toEqual({ agy_prompt_rewrites: draft.agy_prompt_rewrites })

    draft.agy_prompt_rewrites = '[{"name":"codex","pattern":}]'
    expect(buildSettingPatch(fields, draft, data).errors.agy_prompt_rewrites).toContain('合法 JSON')
    draft.agy_prompt_rewrites = '[{"name":"same","pattern":"x"},{"name":"same","pattern":"y"}]'
    expect(buildSettingPatch(fields, draft, data).errors.agy_prompt_rewrites).toContain('规则名 same 重复')
    draft.agy_prompt_rewrites = '[{"name":"missing pattern"}]'
    expect(buildSettingPatch(fields, draft, data).errors.agy_prompt_rewrites).toContain('pattern 须为 1–1000 字节')
    draft.agy_prompt_rewrites = '{}'
    expect(buildSettingPatch(fields, draft, data).errors.agy_prompt_rewrites).toContain('须为规则数组')
  })

  it('AGY 全局 3P 开关与默认优先级归入已描述字段并生成精确 patch', () => {
    const data = settings({ agy_third_party_enabled: true, agy_third_party_priority: 'third_party_first' })
    const visible = visibleSettingFields(data, PROVIDER_SETTING_FIELDS.agy)
    expect(visible.map((f) => f.key)).toEqual(['agy_third_party_enabled', 'agy_third_party_priority'])
    expect(rawProviderFields(data, 'agy_', PROVIDER_SETTING_FIELDS.agy)).toEqual([])

    const draft = createSettingDraft(data, visible)
    draft.agy_third_party_enabled = false
    draft.agy_third_party_priority = 'agy_first'
    const result = buildSettingPatch(visible, draft, data)
    expect(result.errors).toEqual({})
    expect(result.patch).toEqual({
      agy_third_party_enabled: false,
      agy_third_party_priority: 'agy_first',
    })
  })

  it('Codex Fast 加速档开关与活跃会话上限归入已描述字段并校验范围', () => {
    const data = settings({
      codex_allow_fast_tier: false,
      codex_overload_steer_secs: 300,
      codex_max_active_threads: 0,
      codex_max_ws_per_account: 3,
      codex_start_spacing_ms: 3500,
      codex_default_max_concurrency: 1,
      codex_default_affinity_hold_ms: 20000,
    })
    const visible = visibleSettingFields(data, PROVIDER_SETTING_FIELDS.codex)
    expect(visible.map((f) => f.key)).toEqual([
      'codex_allow_fast_tier',
      'codex_overload_steer_secs',
      'codex_max_active_threads',
      'codex_max_ws_per_account',
      'codex_start_spacing_ms',
      'codex_default_max_concurrency',
      'codex_default_affinity_hold_ms',
    ])
    expect(rawProviderFields(data, 'codex_', PROVIDER_SETTING_FIELDS.codex)).toEqual([])

    const draft = createSettingDraft(data, visible)
    expect(draft.codex_allow_fast_tier).toBe(false)
    expect(draft.codex_max_active_threads).toBe('0')
    draft.codex_allow_fast_tier = true
    draft.codex_max_active_threads = '10'
    const result = buildSettingPatch(visible, draft, data)
    expect(result.errors).toEqual({})
    expect(result.patch).toEqual({ codex_allow_fast_tier: true, codex_max_active_threads: 10 })

    draft.codex_max_active_threads = '-1'
    expect(buildSettingPatch(visible, draft, data).errors.codex_max_active_threads).toBeTruthy()
  })

  it('Kilo 改写规则与最大输出 Token 上限归入已描述字段并严格校验范围', () => {
    const data = settings({
      kilo_prompt_rewrites: '',
      kilo_max_output_tokens: 32000,
    })
    const visible = visibleSettingFields(data, PROVIDER_SETTING_FIELDS.kilo)
    expect(visible.map((f) => f.key)).toEqual(['kilo_prompt_rewrites', 'kilo_max_output_tokens'])
    expect(rawProviderFields(data, 'kilo_', PROVIDER_SETTING_FIELDS.kilo)).toEqual([])

    const draft = createSettingDraft(data, visible)
    draft.kilo_prompt_rewrites = 'off'
    draft.kilo_max_output_tokens = '16384'
    const ok = buildSettingPatch(visible, draft, data)
    expect(ok.errors).toEqual({})
    expect(ok.patch).toEqual({
      kilo_prompt_rewrites: 'off',
      kilo_max_output_tokens: 16384,
    })

    draft.kilo_max_output_tokens = '200000'
    expect(buildSettingPatch(visible, draft, data).errors.kilo_max_output_tokens).toBeTruthy()
    draft.kilo_prompt_rewrites = '[{"name":"bad","pattern":"a*","replace":"b"}]'
    expect(buildSettingPatch(visible, draft, data).errors.kilo_prompt_rewrites).toContain('不能匹配空串')
  })
})

describe('12-19 认不出的客户端的系统提示（全局设定）', () => {
  it('后端返回才显示；改成 keep 进补丁；没改不进补丁', () => {
    const oldBackend = { refusal_guard_mode: 'observe' } as unknown as SystemSettings
    expect(visibleSettingFields(oldBackend, GUARD_SETTING_FIELDS).map((f) => f.key)).not.toContain('client_system_policy')

    const original = { client_system_policy: 'drop_unknown' } as unknown as SystemSettings
    const fields = visibleSettingFields(original, GUARD_SETTING_FIELDS)
    expect(fields.map((f) => f.key)).toEqual(['client_system_policy'])
    expect(fields[0].options).toEqual(['drop_unknown', 'keep'])

    const untouched = buildSettingPatch(fields, createSettingDraft(original, fields), original)
    expect(untouched.patch).toEqual({})
    const changed = buildSettingPatch(fields, { ...createSettingDraft(original, fields), client_system_policy: 'keep' }, original)
    expect(changed.patch).toEqual({ client_system_policy: 'keep' })
    expect(changed.errors).toEqual({})
  })
})

describe('12-19 认不出的客户端拒不拒（全局设定）', () => {
  it('后端返回才显示；改成 allow 进补丁；没改不进补丁', () => {
    const oldBackend = { refusal_guard_mode: 'observe' } as unknown as SystemSettings
    expect(visibleSettingFields(oldBackend, GUARD_SETTING_FIELDS).map((f) => f.key)).not.toContain('unknown_client_policy')

    const original = { unknown_client_policy: 'reject' } as unknown as SystemSettings
    const fields = visibleSettingFields(original, GUARD_SETTING_FIELDS)
    expect(fields.map((f) => f.key)).toEqual(['unknown_client_policy'])
    expect(fields[0].options).toEqual(['reject', 'allow'])

    const untouched = buildSettingPatch(fields, createSettingDraft(original, fields), original)
    expect(untouched.patch).toEqual({})
    const changed = buildSettingPatch(fields, { ...createSettingDraft(original, fields), unknown_client_policy: 'allow' }, original)
    expect(changed.patch).toEqual({ unknown_client_policy: 'allow' })
    expect(changed.errors).toEqual({})
  })
})

describe('12-03 新增设置项', () => {
  it('号级拒答冷却与调度补充项可见、越界报错、合法值进补丁', () => {
    const original = {
      refusal_guard_account_threshold: 3, refusal_guard_account_cooldown_secs: 7200,
      batch_guard_screen_repeat_min: 3, model_unavailable_ttl_secs: 21600,
    } as unknown as SystemSettings
    const fields = [...GUARD_SETTING_FIELDS, ...SCHEDULER_EXTRA_FIELDS]
    expect(visibleSettingFields(original, fields).map((f) => f.key).sort()).toEqual(
      ['batch_guard_screen_repeat_min', 'model_unavailable_ttl_secs', 'refusal_guard_account_cooldown_secs', 'refusal_guard_account_threshold'])
    const draft = { ...createSettingDraft(original, fields), refusal_guard_account_threshold: '5', batch_guard_screen_repeat_min: '1', model_unavailable_ttl_secs: '3600' }
    const { patch, errors } = buildSettingPatch(fields, draft, original)
    expect(patch).toEqual({ refusal_guard_account_threshold: 5, model_unavailable_ttl_secs: 3600 })
    expect(errors.batch_guard_screen_repeat_min).toBeTruthy()
  })
})
