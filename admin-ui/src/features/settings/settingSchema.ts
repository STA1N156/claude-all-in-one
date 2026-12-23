import type { I18nKey } from '@/lib/i18n'
import type { SystemSettings, SystemSettingsPatch } from './types'

export type SettingFieldType = 'boolean' | 'number' | 'text' | 'json' | 'stringList' | 'select' | 'promptRewrites'

export interface SettingField {
  key: string
  name: string
  nameKey?: I18nKey
  type: SettingFieldType
  description: string
  descriptionKey?: I18nKey
  min?: number
  max?: number
  integer?: boolean
  maxChars?: number
  options?: string[]
  optionLabelKeys?: Record<string, I18nKey>
  raw?: boolean
}

export type SettingDraft = Record<string, string | boolean>

const modeOptions = ['off', 'observe', 'enforce']
const mode = (key: string, name: string, description: string): SettingField => ({ key, name, description, type: 'select', options: modeOptions })
const integer = (key: string, name: string, description: string, min: number, max: number): SettingField => ({ key, name, description, type: 'number', integer: true, min, max })

export const PROVIDER_SETTING_FIELDS: Record<string, SettingField[]> = {
  kiro: [
    { key: 'kiro_extra_models', name: '追加模型', type: 'json', description: 'Kiro 模型对象数组；每条继承 like 指定的内置模型，空数组表示不追加。' },
    { key: 'kiro_system_suffix', name: '系统提示末尾附加', type: 'text', maxChars: 2000, description: '已废弃，不再生效：gw-kiro 不再读取这一项（只有已删除的旧上行形态用它）。保留只是因为库里还存着这个键。' },
  ],
  dario: [
    { key: 'dario_cc_translate', name: 'Claude Code 报文翻译', type: 'select', options: ['off', 'observe', 'on'], description: 'off 关闭，observe 只记录，on 实际翻译；空串由后端按 off 处理。' },
  ],
  codex: [
    {
      key: 'codex_allow_fast_tier',
      name: '允许 Fast 加速档',
      type: 'boolean',
      description: '开启后允许客户端通过 service_tier="priority"/"fast" 使用 Codex Fast 2x 加速档（会加倍消耗号池额度）；关闭时自动剥离该字段回退标准档，默认关闭。',
    },
    {
      key: 'codex_prices',
      name: '模型价格表',
      type: 'json',
      description: '按模型配置每百万 token 的 input / cached_input / output 美元价格，可选 long_context、priority_multiplier（默认 2）与 flex_multiplier（默认 0.5）；空表表示成本记 0。',
    },
    integer('codex_overload_steer_secs', '过载避让窗口(秒)', '号报过上游过载后，这段时间内新会话优先挑没报过过载的号；0 关闭，默认 300。', 0, 86400),
    integer('codex_max_active_threads', '单号活跃会话上限', '近 30 分钟内单号允许同时挂靠的不同会话/子线程数；0 表示不限（默认 0）。可用账号 extra.max_active_threads 单独覆盖。', 0, 1000),
    integer('codex_max_ws_per_account', '单号最大 WS 连接数', '单号最多同时保持的活跃 WebSocket 连接数；空闲连接按 LRU 回收，默认 3。', 1, 100),
    integer('codex_start_spacing_ms', '单号起跑最小间隔(毫秒)', '同一 Codex 账号两次请求起跑的最小间隔基准（叠 ±20% 抖动）；0 关闭，默认 3500。', 0, 60000),
    integer('codex_default_max_concurrency', '默认单号并发上限', '新建或未显式指定并发的 Codex 账号采用的默认并发上限，默认 1。', 1, 100),
    integer('codex_default_affinity_hold_ms', '默认亲和等待预算(毫秒)', '全局亲和等待为 0 时，Codex 账号并发满原地等原号的最长预算；0 不等，默认 20000。', 0, 120000),
  ],
  cursor: [
    { key: 'cursor_extra_models', name: '追加模型目录', type: 'json', description: 'Cursor 模型对象数组，同名条目整体覆盖内置项；menu=false 仅作探测位。' },
    { key: 'cursor_tool_guard', name: '工具护栏策略句', type: 'text', maxChars: 2000, description: '追加到系统提示的工具收口策略，空串恢复内置默认，最长 2000 字符。' },
    { key: 'cursor_tool_loop_nudge', name: '工具回路提醒', type: 'text', maxChars: 1000, description: '工具结果后的中间轮提醒正文，空串恢复内置默认，最长 1000 字符。' },
    { key: 'cursor_hold_tool_streams', name: '挂流续跑', type: 'boolean', description: '工具调用轮保持上游流，客户端带结果回来时在原流续跑。' },
    { key: 'cursor_blob_history', name: '自造会话状态', type: 'boolean', description: 'CLI 缺少续轮描述符时，按完整历史重建服务端消息 blob。' },
    { key: 'cursor_thinking_mult', name: '思考系数规则', type: 'json', description: '形如 [{"model":"关键字","mult":4}]，最多 32 条，mult 为 0–50。' },
    { key: 'cursor_cache_floor_ratio', name: '模拟缓存命中下限', type: 'number', min: 0, max: 1, description: '有限数 0–1，只影响 Cursor 模拟缓存的上报下限。' },
    { key: 'cursor_context_report_mult', name: '上下文上报倍数', type: 'number', min: 1, max: 4, description: '有限数 1–4，只改发给客户端的上下文用量，不改入库用量。' },
  ],
  agy: [
    {
      key: 'agy_third_party_enabled',
      name: '第三方 Agent 通道总开关',
      nameKey: 'settings.agy.thirdPartyEnabled',
      type: 'boolean',
      description: '开启后，已绑定 3P 授权的 AGY 账号可通过第三方 Agent 通道服务。',
      descriptionKey: 'settings.agy.thirdPartyEnabledHint',
    },
    {
      key: 'agy_third_party_priority',
      name: '默认额度优先级',
      nameKey: 'settings.agy.thirdPartyPriority',
      type: 'select',
      options: ['third_party_first', 'agy_first'],
      optionLabelKeys: {
        third_party_first: 'settings.agy.priorityThirdPartyFirst',
        agy_first: 'settings.agy.priorityAgyFirst',
      },
      description: '新会话按主号分组优先级升序分层调度（如 0 → 1 → 49 → 100；进行中的健康会话保留原亲和账号，除非开启向上迁移）；仅在同优先级 / 同号内决定优先走 3P 还是 AGY（单账号设为「跟随全局」时生效）。',
      descriptionKey: 'settings.agy.thirdPartyPriorityHint',
    },
    { key: 'agy_binary_path', name: 'CLI 二进制路径', type: 'text', description: '空串表示按环境变量和常见安装路径自动探测。' },
    { key: 'agy_extra_models', name: '追加模型', type: 'stringList', description: '每行一个 Gemini 模型 ID，与内置目录及账号动态模型取并集。' },
    { key: 'agy_web_search', name: '联网搜索', type: 'boolean', description: '是否放行原生 search_web 工具。' },
    { key: 'agy_hold_tool_streams', name: '工具调用挂流续跑', type: 'boolean', description: '挂起工具回环，避免每轮重传历史。' },
    { key: 'agy_tool_guard', name: '工具引导词', type: 'text', description: '自定义工具引导词，空串恢复内置默认。' },
    { key: 'agy_tool_loop_nudge', name: '工具回路折叠提醒', type: 'text', description: '自定义工具回路提醒，空串恢复内置默认。' },
    { key: 'agy_prompt_rewrites', name: '客户端系统提示改写', type: 'promptRewrites', description: '空串=内置默认；off 或 []=关闭；否则为 [{name,pattern,replace,enabled}] 规则数组，最多 64 条。' },
  ],
  kilo: [
    {
      key: 'kilo_prompt_rewrites',
      name: '客户端系统提示改写',
      type: 'promptRewrites',
      description: '空串=内置默认（17 类竞品客户端中性化改写）；off 或 []=关闭；否则为 [{name,pattern,replace,enabled}] 规则数组，最多 64 条。',
    },
    integer('kilo_max_output_tokens', '最大输出 Token 上限', '发往 Kilo Gateway 的单次 max_output_tokens 钳制上限（1–128000，默认 32000）。', 1, 128000),
  ],
}

export const GUARD_SETTING_FIELDS: SettingField[] = [
  {
    key: 'client_system_policy',
    name: '认不出的客户端的系统提示',
    nameKey: 'settings.clientSystemPolicy',
    type: 'select',
    options: ['drop_unknown', 'keep'],
    optionLabelKeys: {
      drop_unknown: 'settings.clientSystemPolicy.dropUnknown',
      keep: 'settings.clientSystemPolicy.keep',
    },
    description: '全局一份，所有线路、所有账号同一个值。认得出的客户端（Claude Code、OpenCode 等）不受影响；DeepSeek Harness 的系统提示无论选哪个都不发上游。',
    descriptionKey: 'settings.clientSystemPolicyHint',
  },
  {
    key: 'unknown_client_policy',
    name: '认不出的客户端',
    nameKey: 'settings.unknownClientPolicy',
    type: 'select',
    options: ['reject', 'allow'],
    optionLabelKeys: {
      reject: 'settings.unknownClientPolicy.reject',
      allow: 'settings.unknownClientPolicy.allow',
    },
    description: '全局一份，所有账号同一个值。拒绝 = 认不出的客户端带系统提示或工具的请求直接拒绝（防批量脚本）；放行 = 照常接单并按兜底处理，它的系统提示按上一项设定丢弃或保留。',
    descriptionKey: 'settings.unknownClientPolicyHint',
  },
  integer('batch_guard_volume_threshold', '单轮量阈值', '同一终端用户窗口内短请求达到该数量即判定。', 2, 100000),
  mode('batch_guard_volume_mode', '单轮量模式', '按终端用户的短请求批量检测模式。'),
  integer('batch_guard_session_threshold', '新会话阈值', '同一终端用户窗口内新会话请求达到该数量即判定。', 2, 100000),
  mode('batch_guard_session_mode', '新会话模式', '按终端用户的新会话速率检测模式。'),
  integer('batch_guard_user_block_secs', '用户暂停秒数', '按用户判定后的暂停时长，60–604800 秒。', 60, 604800),
  mode('refusal_guard_mode', '拒答记忆模式', 'off 关闭，observe 只记录，enforce 钉号并在超次数后本地拒答。'),
  integer('refusal_guard_retries', '拒答重试次数', '首次拒答后允许再发上游的次数，0–5。', 0, 5),
  integer('refusal_guard_ttl_secs', '拒答记忆秒数', '拒答记录保留时长，300–86400 秒。', 300, 86400),
  mode('refusal_guard_storm_mode', '拒答暂停模式', '按终端用户的拒答风暴暂停模式。'),
  integer('refusal_guard_storm_threshold', '拒答风暴阈值', '窗口内拒答达到该次数即暂停，1–1000。', 1, 1000),
  integer('refusal_guard_storm_window_secs', '拒答统计窗口', '拒答风暴统计窗口，60–86400 秒。', 60, 86400),
  integer('refusal_guard_pause_secs', '拒答暂停秒数', '拒答风暴后的用户暂停时长，60–86400 秒。', 60, 86400),
  mode('refusal_guard_conv_mode', '会话拦截模式', '同一会话（客户 key + 终端用户 + system + 首条消息）被拒达到次数后，换任何模型都本地回拒答。'),
  integer('refusal_guard_conv_threshold', '会话拦截次数', '同一会话被上游拒答达到该次数即拦，1–20，默认 2。', 1, 20),
  integer('refusal_guard_conv_ttl_secs', '会话拦截秒数', '从最后一次被拒起拦多久，300–86400 秒。', 300, 86400),
  mode('refusal_guard_account_mode', '号级拒答冷却模式', '同一个号在窗口内被拒太多次就让它冷却（到期自动恢复）；observe 只记日志。'),
  integer('refusal_guard_account_threshold', '号级拒答次数', '窗口内同一个号被拒达到该次数即冷却，1–100，默认 3。', 1, 100),
  integer('refusal_guard_account_window_secs', '号级拒答统计窗口', '统计窗口，60–86400 秒，默认 1800（30 分钟）。', 60, 86400),
  integer('refusal_guard_account_cooldown_secs', '号级冷却秒数', '到阈值后号冷却多久，300–604800 秒，默认 7200（2 小时）。', 300, 604800),
  integer('refusal_guard_evidence_retention_hours', '拒答证据保留小时', '被拒请求的报文副本（审核面板 / 分类器取样用）保留多久，1–720 小时，默认 48。', 1, 720),
  integer('refusal_guard_evidence_max_mb', '拒答证据总量上限 MB', '超过即从最旧的删起，10–10240 MB，默认 300。', 10, 10240),
  integer('batch_guard_screen_probe_max_tokens', '探针 max_tokens 上限', '单轮、无工具、无系统提示且 max_tokens ≤ 该值判为测试探针（跟随批量拦截模式），1–1024，默认 64。', 1, 1024),
  integer('batch_guard_screen_oversize_tokens', '超大输入 token 上限', '估算输入超过该值即拒，100000–10000000，默认 1500000。', 100000, 10000000),
  integer('batch_guard_screen_repeat_min', '自动续写重复次数', '最后一条回复之后同一段文字重复达到该次数判为自动续写循环，2–50，默认 3。', 2, 50),
]

/** 常规设置页「调度」里，旧表单没覆盖的调度参数。 */
export const SCHEDULER_EXTRA_FIELDS: SettingField[] = [
  integer('suspend_retire_strikes', '连续封禁自动退役次数', '同一个号连续封禁复活失败达到该次数就自动停用落库；0 表示不自动退役。', 0, 100),
  integer('suspended_backoff_cap_secs', '封禁冷却退避上限(秒)', '连续封禁时冷却按倍数递增，最长不超过该值，默认 86400。', 60, 2592000),
  integer('model_unavailable_ttl_secs', '号+模型不可用标记(秒)', '上游说某号不能用某模型（含号被限制）后，多久内不再把该模型派给这个号，下限 60，默认 21600（6 小时）。', 60, 604800),
]

export function hasOwn(settings: SystemSettings, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(settings, key)
}

export function visibleSettingFields(settings: SystemSettings, fields: SettingField[]): SettingField[] {
  return fields.filter((field) => hasOwn(settings, field.key))
}

export function rawProviderFields(settings: SystemSettings, prefix: string, described: SettingField[]): SettingField[] {
  const known = new Set(described.map((field) => field.key))
  return Object.keys(settings).filter((key) => key.startsWith(prefix) && !known.has(key)).sort().map((key) => ({
    key, name: key, type: 'json', raw: true, description: '后端已返回、前端尚未写描述的原始 JSON 值。',
  }))
}

export function initialSettingText(field: SettingField, value: unknown): string {
  if (field.type === 'json') return JSON.stringify(value ?? null, null, 2)
  if (field.type === 'stringList') return Array.isArray(value) ? value.join('\n') : ''
  return value == null ? '' : String(value)
}

export function createSettingDraft(settings: SystemSettings, fields: SettingField[]): SettingDraft {
  return Object.fromEntries(fields.map((field) => {
    const value = (settings as unknown as Record<string, unknown>)[field.key]
    return [field.key, field.type === 'boolean' ? value === true : initialSettingText(field, value)]
  }))
}

function validatePromptRewrites(raw: string, warnings: string[]): string | null {
  const text = raw.trim()
  if (text === '' || text.toLowerCase() === 'off') return null
  let rules: unknown
  try { rules = JSON.parse(text) } catch { return '须为空串、off 或合法 JSON 规则数组' }
  if (!Array.isArray(rules)) return '须为规则数组'
  if (rules.length > 64) return '最多 64 条规则'
  const names = new Set<string>()
  const bytes = (value: string) => new TextEncoder().encode(value).length
  for (const [index, item] of rules.entries()) {
    if (typeof item !== 'object' || item === null || Array.isArray(item)) return `第 ${index + 1} 条须为对象`
    const rule = item as Record<string, unknown>
    if (typeof rule.name !== 'string' || rule.name.trim() === '' || bytes(rule.name) > 64) return `第 ${index + 1} 条 name 须为 1–64 字节`
    const name = rule.name.trim()
    if (names.has(name)) return `规则名 ${name} 重复`
    names.add(name)
    if (typeof rule.pattern !== 'string' || rule.pattern === '' || bytes(rule.pattern) > 1000) return `第 ${index + 1} 条 pattern 须为 1–1000 字节`
    if (rule.replace !== undefined && (typeof rule.replace !== 'string' || bytes(rule.replace) > 1000)) return `第 ${index + 1} 条 replace 最长 1000 字节`
    if (rule.enabled !== undefined && typeof rule.enabled !== 'boolean') return `第 ${index + 1} 条 enabled 须为布尔值`
    try { if (new RegExp(rule.pattern).test('')) return `第 ${index + 1} 条 pattern 不能匹配空串` } catch {
      warnings.push(`第 ${index + 1} 条正则前端无法预检，保存时以后端校验为准`)
    }
  }
  return null
}

function validateThinkingMult(value: unknown): string | null {
  if (!Array.isArray(value) || value.length > 32) return '须为最多 32 条的规则数组'
  for (const [index, item] of value.entries()) {
    if (typeof item !== 'object' || item === null) return `第 ${index + 1} 条须为对象`
    const rule = item as Record<string, unknown>
    if (typeof rule.model !== 'string' || rule.model.trim() === '') return `第 ${index + 1} 条 model 为空`
    if (typeof rule.mult !== 'number' || !Number.isFinite(rule.mult) || rule.mult < 0 || rule.mult > 50) return `第 ${index + 1} 条 mult 须在 0–50`
  }
  return null
}

export function buildSettingPatch(fields: SettingField[], draft: SettingDraft, original: SystemSettings): { patch: SystemSettingsPatch; errors: Record<string, string>; warnings: Record<string, string> } {
  const patch: SystemSettingsPatch = {}
  const errors: Record<string, string> = {}
  const warnings: Record<string, string> = {}
  const source = original as unknown as Record<string, unknown>
  for (const field of fields) {
    if (!hasOwn(original, field.key)) continue
    const before = source[field.key]
    const value = draft[field.key]
    if (field.type === 'boolean') {
      if (value !== (before === true)) (patch as Record<string, unknown>)[field.key] = value === true
      continue
    }
    const text = typeof value === 'string' ? value : ''
    if (field.type === 'text' || field.type === 'select') {
      if (field.maxChars !== undefined && [...text.trim()].length > field.maxChars) { errors[field.key] = `最长 ${field.maxChars} 字符`; continue }
      if (field.options && !field.options.includes(text)) { errors[field.key] = `可选值：${field.options.join(' / ')}`; continue }
      if (text !== initialSettingText(field, before)) (patch as Record<string, unknown>)[field.key] = text
      continue
    }
    if (field.type === 'number') {
      if (text === initialSettingText(field, before)) continue
      const parsed = Number(text)
      if (text.trim() === '' || !Number.isFinite(parsed) || (field.integer && !Number.isInteger(parsed)) || (field.min !== undefined && parsed < field.min) || (field.max !== undefined && parsed > field.max)) {
        errors[field.key] = `须为${field.integer ? '整数' : '数字'}${field.min !== undefined || field.max !== undefined ? `，范围 ${field.min ?? ''}–${field.max ?? ''}` : ''}`
      } else (patch as Record<string, unknown>)[field.key] = parsed
      continue
    }
    if (field.type === 'stringList') {
      const parsed = text.split('\n').map((line) => line.trim()).filter(Boolean)
      if (JSON.stringify(parsed) !== JSON.stringify(before ?? [])) (patch as Record<string, unknown>)[field.key] = parsed
      continue
    }
    if (field.type === 'promptRewrites') {
      if (text === initialSettingText(field, before)) continue
      const regexWarnings: string[] = []
      const error = validatePromptRewrites(text, regexWarnings)
      if (error) errors[field.key] = error
      else {
        if (regexWarnings.length > 0) warnings[field.key] = regexWarnings.join('；')
        ;(patch as Record<string, unknown>)[field.key] = text.trim()
      }
      continue
    }
    if (text === initialSettingText(field, before)) continue
    try {
      const parsed: unknown = JSON.parse(text)
      if (field.key === 'cursor_thinking_mult') {
        const error = validateThinkingMult(parsed)
        if (error) { errors[field.key] = error; continue }
      }
      if (JSON.stringify(parsed) !== JSON.stringify(before ?? null)) (patch as Record<string, unknown>)[field.key] = parsed
    } catch { errors[field.key] = 'JSON 解析失败，请检查括号、引号与逗号' }
  }
  return { patch, errors, warnings }
}
