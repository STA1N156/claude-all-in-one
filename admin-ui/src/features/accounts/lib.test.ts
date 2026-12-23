import { describe, expect, it } from 'vitest'

import {
  accountStatusBucket,
  buildCursorExtra,
  buildProviderTabs,
  countAccountHealth,
  creditGap,
  decideCursorLoginPoll,
  deriveAccountStatus,
  deriveConcurrency,
  deriveModelAvailability,
  diffMemberships,
  formatMarkTtl,
  formatUsd,
  isOnDemandHigh,
  kiroEndpointValue,
  modelAllowlistAllows,
  onDemandState,
  parsePreferredLoad,
  preferredLoadText,
  providerTabLabel,
  quotaKindForProvider,
  rpmLevel,
  RPM_HIGH,
  RPM_WARN,
  sortAccounts,
} from './lib'
import type { AccountGroupMembership, AccountModelEntry, AccountRow, AccountRuntimeEntry, GooglePlanLaneStatus } from './types'
import type { AccountUnavailableReason, OnDemandQuota } from './types'

/** 只填排序用得到的字段，其余给最小合法值。 */
function row(account_id: string, created_at: number, group_name = 'G0'): AccountRow {
  return {
    account_id,
    group_name,
    provider: 'kiro',
    max_concurrency: 1,
    priority: 100,
    disabled: false,
    extra: {},
    created_at,
  }
}

describe('账号列表排序', () => {
  it('默认「最新在前」：按 created_at 倒序', () => {
    const rows = [row('a', 100), row('b', 300), row('c', 200)]
    expect(sortAccounts(rows, 'created_desc').map((r) => r.account_id)).toEqual(['b', 'c', 'a'])
  })

  it('「最早在前」：按 created_at 正序', () => {
    const rows = [row('a', 100), row('b', 300), row('c', 200)]
    expect(sortAccounts(rows, 'created_asc').map((r) => r.account_id)).toEqual(['a', 'c', 'b'])
  })

  it('同批导入(created_at 相同)按 id 兜底，顺序稳定', () => {
    // Kiro 号成批上，同批的 created_at 是同一秒。没有兜底键的话，
    // 15s 运行态轮询每刷新一次同批号就会互相跳位。
    const rows = [row('k3', 500), row('k1', 500), row('k2', 500)]
    expect(sortAccounts(rows, 'created_desc').map((r) => r.account_id)).toEqual(['k1', 'k2', 'k3'])
    expect(sortAccounts(rows, 'created_asc').map((r) => r.account_id)).toEqual(['k1', 'k2', 'k3'])
  })

  it('「按组+名称」复现后端原序(group_name ASC, account_id ASC)', () => {
    const rows = [row('b', 1, 'GLOW'), row('a', 2, 'GLOW'), row('z', 3, 'G0')]
    expect(sortAccounts(rows, 'name').map((r) => r.account_id)).toEqual(['z', 'a', 'b'])
  })

  it('不修改入参数组——原地 sort 会污染 react-query 缓存', () => {
    const rows = [row('a', 100), row('b', 300)]
    const before = rows.map((r) => r.account_id)
    sortAccounts(rows, 'created_desc')
    expect(rows.map((r) => r.account_id)).toEqual(before)
  })

  it('空列表不炸', () => {
    expect(sortAccounts([], 'created_desc')).toEqual([])
  })
})

describe('provider 展示标签(筛选器选项与表格 provider 列共用)', () => {
  it('已知 provider 映射到用户惯用短标签', () => {
    expect(providerTabLabel('kiro')).toBe('Kiro')
    expect(providerTabLabel('claude-dario')).toBe('ccmax')
    expect(providerTabLabel('cursor')).toBe('Cursor')
    expect(providerTabLabel('agy')).toBe('Antigravity')
    expect(providerTabLabel('codex')).toBe('Codex')
    expect(providerTabLabel('google-plan')).toBe('Ultra 3P')
  })

  it('空 provider 显示占位符,未知 provider 原样返回', () => {
    expect(providerTabLabel('')).toBe('—')
    expect(providerTabLabel('claude-subprocess')).toBe('claude-subprocess')
  })
})

describe('provider 配额口径(决定账号页配额列语义)', () => {
  it('kiro = 积分,claude-dario = 5h/7d 窗口,cursor = 官方美元额度(同 credits 列),agy/codex/google-plan = 窗口', () => {
    expect(quotaKindForProvider('kiro')).toBe('credits')
    expect(quotaKindForProvider('claude-dario')).toBe('windows')
    expect(quotaKindForProvider('cursor')).toBe('credits')
    expect(quotaKindForProvider('agy')).toBe('windows')
    expect(quotaKindForProvider('codex')).toBe('windows')
    expect(quotaKindForProvider('google-plan')).toBe('windows')
  })

  it('未知 provider 回落积分口径(历史行为)', () => {
    expect(quotaKindForProvider('')).toBe('credits')
    expect(quotaKindForProvider('claude-subprocess')).toBe('credits')
  })
})

describe('模型白名单判定(镜像后端 gw-core::account::model_allowlist_allows,改语义必须两边同步)', () => {
  it('null / 缺失 = 不限,放行一切', () => {
    expect(modelAllowlistAllows(null, 'claude-sonnet-5')).toBe(true)
    expect(modelAllowlistAllows(undefined, 'anything')).toBe(true)
  })

  it('空数组 = 全禁(fail-closed;写侧正常不会存出这个形态)', () => {
    expect(modelAllowlistAllows([], 'default')).toBe(false)
  })

  it('精确条目小写匹配,大小写不敏感', () => {
    expect(modelAllowlistAllows(['default', 'composer-2.5'], 'default')).toBe(true)
    expect(modelAllowlistAllows(['default'], 'Default')).toBe(true)
    expect(modelAllowlistAllows(['default'], 'claude-sonnet-5')).toBe(false)
  })

  it('「前缀*」通配仅匹配前缀;全名精确条目不吃前缀', () => {
    expect(modelAllowlistAllows(['grok*'], 'grok-4.6')).toBe(true)
    expect(modelAllowlistAllows(['grok*'], 'kimi-k3')).toBe(false)
    // 无星号的全名条目是精确匹配,不能当前缀用
    expect(modelAllowlistAllows(['grok'], 'grok-4.6')).toBe(false)
  })
})

describe('Cursor 建号 extra 组装(字段名与后端 CURSOR_ACCOUNT_SCHEMA 一一对应)', () => {
  it('只填必填项：extra 只有 access_token(且 trim)', () => {
    expect(buildCursorExtra({ access_token: '  jwt.x.y  ' })).toEqual({ access_token: 'jwt.x.y' })
  })

  it('可选字段 trim 后为空一律省略——空串会顶掉后端「留空 = 派生/默认」语义', () => {
    const extra = buildCursorExtra({
      access_token: 'jwt',
      refresh_token: '   ',
      machine_id: '',
      mac_machine_id: undefined,
      config_version: ' ',
      timezone: '',
      proxy: '  ',
    })
    expect(extra).toEqual({ access_token: 'jwt' })
  })

  it('填了的可选字段保留并 trim', () => {
    const extra = buildCursorExtra({
      access_token: 'jwt',
      refresh_token: ' rt ',
      machine_id: ' a'.repeat(1) + 'b'.repeat(63),
      timezone: ' America/Los_Angeles ',
      proxy: ' socks5://127.0.0.1:1080 ',
    })
    expect(extra).toEqual({
      access_token: 'jwt',
      refresh_token: 'rt',
      machine_id: `a${'b'.repeat(63)}`,
      timezone: 'America/Los_Angeles',
      proxy: 'socks5://127.0.0.1:1080',
    })
  })
})

const HIGH = 0
const LOW = 100

describe('成员边差集(编辑账号时决定发哪些请求)', () => {
  it('没动过 → 一个请求都不发', () => {
    const current: AccountGroupMembership[] = [
      { name: 'G0', priority: LOW },
      { name: 'GLOW', priority: HIGH },
    ]
    // 故意换一份新数组(引用不同、内容相同),证明比的是内容不是引用。
    const diff = diffMemberships(current, [
      { name: 'G0', priority: LOW },
      { name: 'GLOW', priority: HIGH },
    ])
    expect(diff).toEqual({ upserts: [], removals: [] })
  })

  it('新勾一个组 → 只 upsert 那一个,已有的组不重发', () => {
    const diff = diffMemberships(
      [{ name: 'G0', priority: LOW }],
      [
        { name: 'G0', priority: LOW },
        { name: 'GECO', priority: LOW },
      ],
    )
    expect(diff.upserts).toEqual([{ name: 'GECO', priority: LOW }])
    expect(diff.removals).toEqual([])
  })

  it('取消勾选 → 只删那一条边', () => {
    const diff = diffMemberships(
      [
        { name: 'G0', priority: LOW },
        { name: 'GLOW', priority: HIGH },
      ],
      [{ name: 'G0', priority: LOW }],
    )
    expect(diff.upserts).toEqual([])
    expect(diff.removals).toEqual(['GLOW'])
  })

  it('只改组内档位 → 走 upsert(后端同一个调用),不产生删除', () => {
    const diff = diffMemberships(
      [{ name: 'GLOW', priority: LOW }],
      [{ name: 'GLOW', priority: HIGH }],
    )
    expect(diff.upserts).toEqual([{ name: 'GLOW', priority: HIGH }])
    expect(diff.removals).toEqual([])
  })

  it('加、删、改档位同时发生 → 三类各归各位', () => {
    const diff = diffMemberships(
      [
        { name: 'G0', priority: LOW },
        { name: 'GECO', priority: LOW },
        { name: 'DROPME', priority: LOW },
      ],
      [
        { name: 'G0', priority: LOW }, // 不动
        { name: 'GECO', priority: HIGH }, // 改档位
        { name: 'GLOW', priority: HIGH }, // 新加
      ],
    )
    expect(diff.upserts).toEqual([
      { name: 'GECO', priority: HIGH },
      { name: 'GLOW', priority: HIGH },
    ])
    expect(diff.removals).toEqual(['DROPME'])
    expect(diff.upserts.map((m) => m.name)).not.toContain('G0')
  })

  it('从"一个组都没有"开始 → 全是新增,没有删除', () => {
    // 这是 2026-07-29 那种形态:号在库里、不在任何组,谁也用不到。
    const diff = diffMemberships([], [{ name: 'GLOW', priority: HIGH }])
    expect(diff.upserts).toEqual([{ name: 'GLOW', priority: HIGH }])
    expect(diff.removals).toEqual([])
  })

  it('库里是 0/100 之外的历史值、用户没碰过该组 → 不得被"规范化"成 0/100', () => {
    // 后端 priority 是任意 i64。若草稿只存高/低两档、提交时再映射回 0/100,
    // 一条优先级 50 的边会在运维只改并发时被静默改写成 0。草稿存原始数值才不会。
    const current: AccountGroupMembership[] = [{ name: 'GECO', priority: 50 }]
    const diff = diffMemberships(current, [{ name: 'GECO', priority: 50 }])
    expect(diff.upserts).toEqual([])
    expect(diff.removals).toEqual([])
  })

  it('用户真的点了档位 → 历史值才被改写', () => {
    const diff = diffMemberships(
      [{ name: 'GECO', priority: 50 }],
      [{ name: 'GECO', priority: HIGH }],
    )
    expect(diff.upserts).toEqual([{ name: 'GECO', priority: HIGH }])
  })

  it('全部取消 → 全是删除,没有新增', () => {
    const diff = diffMemberships(
      [
        { name: 'G0', priority: LOW },
        { name: 'GLOW', priority: HIGH },
      ],
      [],
    )
    expect(diff.upserts).toEqual([])
    expect(diff.removals).toEqual(['G0', 'GLOW'])
  })
})

describe('provider 筛选项', () => {
  /** 指定 provider 的行（其余字段取最小合法值）。 */
  function pRow(account_id: string, provider: string): AccountRow {
    return { ...row(account_id, 1), provider }
  }

  it('库里一个 cursor/agy 号都没有时，独立常驻标签仍然出现（计数 0），但不生成空的 google-plan tab', () => {
    const tabs = buildProviderTabs([pRow('k1', 'kiro'), pRow('d1', 'claude-dario')])
    expect(tabs).toEqual([
      { provider: 'kiro', count: 1 },
      { provider: 'claude-dario', count: 1 },
      { provider: 'cursor', count: 0 },
      { provider: 'agy', count: 0 },
      { provider: 'codex', count: 0 },
      { provider: 'kilo', count: 0 },
    ])
  })

  it('库里完全没有账号时，所有独立已知 provider 全部常驻', () => {
    expect(buildProviderTabs([]).map((t) => t.provider)).toEqual([
      'kiro',
      'claude-dario',
      'cursor',
      'agy',
      'codex',
      'kilo',
    ])
    expect(buildProviderTabs(undefined).every((t) => t.count === 0)).toBe(true)
  })

  it('顺序固定 kiro→ccmax→cursor→agy→codex→kilo，与输入顺序无关', () => {
    const tabs = buildProviderTabs([pRow('a1', 'agy'), pRow('c1', 'cursor'), pRow('k1', 'kiro')])
    expect(tabs.map((t) => t.provider)).toEqual(['kiro', 'claude-dario', 'cursor', 'agy', 'codex', 'kilo'])
  })

  it('计数正确累加', () => {
    const tabs = buildProviderTabs([
      pRow('k1', 'kiro'),
      pRow('k2', 'kiro'),
      pRow('c1', 'cursor'),
    ])
    expect(tabs.find((t) => t.provider === 'kiro')?.count).toBe(2)
    expect(tabs.find((t) => t.provider === 'cursor')?.count).toBe(1)
    expect(tabs.find((t) => t.provider === 'claude-dario')?.count).toBe(0)
    expect(tabs.find((t) => t.provider === 'agy')?.count).toBe(0)
  })

  it('后端新增而前端还没跟上的 provider 不被吞掉，排在已知项之后', () => {
    const tabs = buildProviderTabs([pRow('x1', 'zeta'), pRow('y1', 'acme'), pRow('k1', 'kiro')])
    expect(tabs.map((t) => t.provider)).toEqual([
      'kiro',
      'claude-dario',
      'cursor',
      'agy',
      'codex',
      'kilo',
      'acme',
      'zeta',
    ])
    expect(tabs.find((t) => t.provider === 'zeta')?.count).toBe(1)
  })
})

describe('模型不可用标记剩余时间格式化', () => {
  it('< 1h 显示分钟，下限 1m（0s/负值不显示 0m）', () => {
    expect(formatMarkTtl(1800)).toBe('30m')
    expect(formatMarkTtl(59 * 60)).toBe('59m')
    expect(formatMarkTtl(0)).toBe('1m')
  })

  it('>= 1h 显示小时：整点不带小数，非整点 1 位小数', () => {
    expect(formatMarkTtl(3600)).toBe('1h')
    expect(formatMarkTtl(6 * 3600)).toBe('6h')
    expect(formatMarkTtl(5400)).toBe('1.5h')
  })
})

/** 最小模型条目:只填三态推导用得到的字段。 */
function modelEntry(supported: boolean, mark: number | null): AccountModelEntry {
  return {
    id: 'claude-opus-5',
    display_name: null,
    supported,
    mark_remaining_secs: mark,
    available: supported && mark === null,
  }
}

describe('模型可用三态推导（查看模型弹窗）', () => {
  it('支持且无标记 → 可用', () => {
    expect(deriveModelAvailability(modelEntry(true, null))).toBe('available')
  })

  it('支持但有标记 → 被标记（与 available=false 一致）', () => {
    expect(deriveModelAvailability(modelEntry(true, 1200))).toBe('marked')
  })

  it('标记剩余 0s（即将到期）仍算标记中，与后端 is_none() 判定对齐', () => {
    expect(deriveModelAvailability(modelEntry(true, 0))).toBe('marked')
  })

  it('档位不支持优先于标记：两种不可用必须分开展示', () => {
    expect(deriveModelAvailability(modelEntry(false, null))).toBe('unsupported')
    expect(deriveModelAvailability(modelEntry(false, 300))).toBe('unsupported')
  })
})

/** 最小运行态条目:只填状态推导用得到的字段。 */
function rt(reason: AccountUnavailableReason, online = true): AccountRuntimeEntry {
  return {
    online,
    status: {
      account_id: 'a',
      priority: 0,
      disabled: reason !== '',
      reason,
      cooldown_remaining_secs: 0,
      failure_count: 0,
      available_permits: 1,
      max_concurrency: 1,
    },
  }
}

describe('状态推导（配置 × 运行态 merge）', () => {
  it('配置停用 + runtime 报退役 → 显示「已退役」而不是普通「已停用」', () => {
    // 自动退役会落库 disabled=1;先判 row.disabled 会把退役永远遮成「已停用」(审查 [中])。
    const r = { ...row('a', 1), disabled: true }
    expect(deriveAccountStatus(r, rt('suspended_retired'))).toEqual({ kind: 'retired' })
  })

  it('配置停用但 runtime 无退役原因 → 仍是普通「已停用」(人工停用不冒名退役)', () => {
    const r = { ...row('a', 1), disabled: true }
    expect(deriveAccountStatus(r, rt(''))).toEqual({ kind: 'disabled' })
    expect(deriveAccountStatus(r, rt('quota_exhausted'))).toEqual({ kind: 'disabled' })
    // runtime 离线/缺失时不妄断,按配置展示。
    expect(deriveAccountStatus(r, rt('suspended_retired', false))).toEqual({ kind: 'disabled' })
    expect(deriveAccountStatus(r, undefined)).toEqual({ kind: 'disabled' })
  })

  it('额度窗口用完 → quota_window 带剩余秒数(到点自动恢复,区别于永久的额度耗尽)', () => {
    const live = { ...rt('quota_window'), status: { ...rt('quota_window').status, cooldown_remaining_secs: 4672 } }
    expect(deriveAccountStatus(row('a', 1), live)).toEqual({ kind: 'quota_window', secs: 4672 })
    expect(deriveAccountStatus(row('a', 1), rt('quota_exhausted'))).toEqual({ kind: 'quota_exhausted' })
  })

  it('状态分桶与巡检口径一致：退役禁用、观察期冷却、周期额度用完单列', () => {
    expect(accountStatusBucket({ kind: 'retired' })).toBe('disabled')
    expect(accountStatusBucket({ kind: 'probation' })).toBe('cooling')
    expect(accountStatusBucket({ kind: 'quota_exhausted' })).toBe('exhausted')
    expect(accountStatusBucket({ kind: 'offline' })).toBe('abnormal')
    expect(accountStatusBucket({ kind: 'invalid_refresh_token' })).toBe('abnormal')
    expect(accountStatusBucket({ kind: 'too_many_failures' })).toBe('abnormal')
    expect(accountStatusBucket({ kind: 'disabled' })).toBe('disabled')
  })

  it('runtime 直接报退役(配置未停用) → 退役', () => {
    expect(deriveAccountStatus(row('a', 1), rt('suspended_retired'))).toEqual({ kind: 'retired' })
  })

  it('AGY 原生通道停用或无凭证时，按 3P 通道准确推导主状态（健康/停用/异常/冷却/耗尽）', () => {
    const agyRow = (overrides: Partial<AccountRow> = {}): AccountRow => ({
      ...row('agy-1', 1, 'AGY'),
      provider: 'agy',
      agy_disabled: true,
      ...overrides,
    })
    const agyRt = (
      gp: GooglePlanLaneStatus | null,
      statusOverrides: Partial<AccountRuntimeEntry['status']> = {},
    ): AccountRuntimeEntry => ({
      online: true,
      status: {
        ...rt('').status,
        account_id: 'agy-1',
        google_plan: gp,
        ...statusOverrides,
      },
    })
    const makeGp = (overrides: Partial<GooglePlanLaneStatus> = {}): GooglePlanLaneStatus => ({
      bound: true,
      enabled: true,
      priority: 'inherit',
      agy_disabled: true,
      disabled: false,
      reason: '',
      cooldown_remaining_secs: 0,
      in_flight: 0,
      quota: null,
      ...overrides,
    })

    // 1) AGY 关闭 + 3P 绑定且健康 -> ok（即使原生 AGY 曾被封禁）
    expect(
      deriveAccountStatus(
        agyRow({ google_plan_bound: true, google_plan_enabled: true }),
        agyRt(makeGp(), { disabled: true, reason: 'temporarily_suspended' }),
      ),
    ).toEqual({ kind: 'ok' })

    // 仅 3P（无原生 AGY 凭证）+ 3P 健康 -> ok
    expect(
      deriveAccountStatus(
        agyRow({ agy_disabled: false, agy_has_credentials: false, google_plan_bound: true, google_plan_enabled: true }),
        agyRt(makeGp()),
      ),
    ).toEqual({ kind: 'ok' })

    // 2) AGY 关闭 + 3P 未绑定 / 已关 / reason='config' -> disabled（不得算 ok）
    const offUnbound = agyRow({ account_id: 'agy-unbound', google_plan_bound: false })
    const offDisabled = agyRow({ account_id: 'agy-off', google_plan_bound: true, google_plan_enabled: false })
    const offGpConfig = agyRow({ account_id: 'agy-cfg', google_plan_bound: true, google_plan_enabled: true })
    expect(deriveAccountStatus(offUnbound, agyRt(makeGp({ bound: false, enabled: false })))).toEqual({ kind: 'disabled' })
    expect(deriveAccountStatus(offDisabled, agyRt(makeGp({ enabled: false, disabled: true, reason: 'config' })))).toEqual({ kind: 'disabled' })
    expect(deriveAccountStatus(offGpConfig, agyRt(makeGp({ disabled: true, reason: 'config' })))).toEqual({ kind: 'disabled' })
    expect(deriveAccountStatus(offGpConfig, agyRt(makeGp({ enabled: false, disabled: false })))).toEqual({ kind: 'disabled' })

    // 3) AGY 关闭 + 3P 过期/报错/耗尽/冷却 -> 对应异常/耗尽/冷却状态
    const expired = deriveAccountStatus(
      agyRow({ google_plan_bound: true, google_plan_enabled: true }),
      agyRt(makeGp({ disabled: true, reason: 'invalid_refresh_token' })),
    )
    expect(expired).toEqual({ kind: 'invalid_refresh_token' })
    expect(accountStatusBucket(expired)).toBe('abnormal')

    const reauth = deriveAccountStatus(
      agyRow({ google_plan_bound: true, google_plan_enabled: true }),
      agyRt(makeGp({ disabled: true, reason: 'reauth_required' })),
    )
    expect(reauth).toEqual({ kind: 'invalid_refresh_token' })
    expect(accountStatusBucket(reauth)).toBe('abnormal')

    const invalidCfg = deriveAccountStatus(
      agyRow({ google_plan_bound: true, google_plan_enabled: true }),
      agyRt(makeGp({ disabled: true, reason: 'invalid_config' })),
    )
    expect(invalidCfg).toEqual({ kind: 'too_many_failures' })
    expect(accountStatusBucket(invalidCfg)).toBe('abnormal')

    expect(
      deriveAccountStatus(
        agyRow({ google_plan_bound: true, google_plan_enabled: true }),
        agyRt(makeGp({ disabled: true, reason: 'quota_exhausted' })),
      ),
    ).toEqual({ kind: 'quota_exhausted' })

    expect(
      deriveAccountStatus(
        agyRow({ google_plan_bound: true, google_plan_enabled: true }),
        agyRt(makeGp({ disabled: true, reason: 'cooldown', cooldown_remaining_secs: 90 })),
      ),
    ).toEqual({ kind: 'rate_limited', secs: 90 })

    // 4) 健康计数验证：双通道皆停的 AGY 号计入 disabled 而非 ok
    const rows = [
      agyRow({ account_id: 'a-ok', google_plan_bound: true, google_plan_enabled: true }),
      offUnbound,
      offDisabled,
      agyRow({ account_id: 'a-err', google_plan_bound: true, google_plan_enabled: true }),
    ]
    const runtimes = new Map<string, AccountRuntimeEntry>([
      ['a-ok', agyRt(makeGp(), { account_id: 'a-ok' })],
      ['agy-unbound', agyRt(makeGp({ bound: false, enabled: false }), { account_id: 'agy-unbound' })],
      ['agy-off', agyRt(makeGp({ enabled: false, disabled: true, reason: 'config' }), { account_id: 'agy-off' })],
      ['a-err', agyRt(makeGp({ disabled: true, reason: 'invalid_refresh_token' }), { account_id: 'a-err' })],
    ])
    const health = countAccountHealth(rows, runtimes)
    expect(health.ok).toBe(1)
    expect(health.disabled).toBe(2)
    expect(health.abnormal).toBe(1)

    // 5) 全局 3P 关闭 / 池熔断 / 协议守卫拦截 / effective_routable === false 时，纯 3P 账号绝不计为 ok
    const pure3p = (id: string) =>
      agyRow({
        account_id: id,
        agy_disabled: false,
        agy_has_credentials: false,
        google_plan_bound: true,
        google_plan_enabled: true,
      })

    expect(
      deriveAccountStatus(
        pure3p('p-global-off'),
        agyRt(makeGp({ blocked_reason: 'global_disabled', effective_routable: false })),
      ),
    ).toEqual({ kind: 'disabled' })
    expect(
      deriveAccountStatus(
        pure3p('p-breaker'),
        agyRt(makeGp({ blocked_reason: 'pool_breaker', effective_routable: false })),
      ),
    ).toEqual({ kind: 'lane_blocked', reason: 'pool_breaker' })
    expect(
      deriveAccountStatus(
        pure3p('p-guard'),
        agyRt(makeGp({ blocked_reason: 'protocol_guard', effective_routable: false })),
      ),
    ).toEqual({ kind: 'lane_blocked', reason: 'protocol_guard' })
    expect(
      deriveAccountStatus(
        pure3p('p-not-routable'),
        agyRt(makeGp({ blocked_reason: null, effective_routable: false })),
      ),
    ).toEqual({ kind: 'lane_blocked', reason: 'not_routable' })

    const blockedRows = [
      pure3p('p-global-off'),
      pure3p('p-breaker'),
      pure3p('p-guard'),
      pure3p('p-not-routable'),
    ]
    const blockedRuntimes = new Map<string, AccountRuntimeEntry>([
      ['p-global-off', agyRt(makeGp({ blocked_reason: 'global_disabled', effective_routable: false }), { account_id: 'p-global-off' })],
      ['p-breaker', agyRt(makeGp({ blocked_reason: 'pool_breaker', effective_routable: false }), { account_id: 'p-breaker' })],
      ['p-guard', agyRt(makeGp({ blocked_reason: 'protocol_guard', effective_routable: false }), { account_id: 'p-guard' })],
      ['p-not-routable', agyRt(makeGp({ blocked_reason: null, effective_routable: false }), { account_id: 'p-not-routable' })],
    ])
    const blockedHealth = countAccountHealth(blockedRows, blockedRuntimes)
    expect(blockedHealth.ok).toBe(0)
    expect(blockedHealth.disabled).toBe(1)
    expect(blockedHealth.abnormal).toBe(3)

    // 6) 7 天授权到期（google_plan_auth_issued_at 超过 7 天）：即使 runtime 尚未标 disabled 也不得显示 ok
    const eightDaysAgoIso = new Date(Date.now() - 8 * 86_400 * 1000).toISOString()
    expect(
      deriveAccountStatus(
        agyRow({
          account_id: 'p-expired-7d',
          agy_disabled: true,
          google_plan_bound: true,
          google_plan_enabled: true,
          google_plan_auth_issued_at: eightDaysAgoIso,
        }),
        agyRt(makeGp({ disabled: false, reason: '' }), { account_id: 'p-expired-7d' }),
      ),
    ).toEqual({ kind: 'invalid_refresh_token' })

    // 7) AGY 通道非活跃时，deriveConcurrency 必须按 google_plan.in_flight 计算在途并发，而非宿主 AGY permits
    const gpBusyRow = agyRow({
      account_id: 'p-gp-conc',
      max_concurrency: 4,
      agy_disabled: true,
      agy_has_credentials: false,
      google_plan_bound: true,
      google_plan_enabled: true,
    })
    const gpBusyRt = agyRt(makeGp({ in_flight: 3 }), {
      account_id: 'p-gp-conc',
      max_concurrency: 4,
      available_permits: 4, // 宿主 AGY 通道空闲 4/4，但 3P 通道在途 3
    })
    const conc = deriveConcurrency(gpBusyRow, gpBusyRt)
    expect(conc.inFlight).toBe(3)
    expect(conc.availablePermits).toBe(1)
    expect(conc.max).toBe(4)
    expect(conc.full).toBe(false)

    // 8) deriveModelAvailability：supported=true && mark_remaining_secs=null && available=false -> 'blocked'
    expect(
      deriveModelAvailability({
        id: 'gemini-4-carbon',
        display_name: 'Gemini 4 Carbon',
        supported: true,
        mark_remaining_secs: null,
        available: false,
      }),
    ).toBe('blocked')
  })
})

describe('Cursor 官方登录轮询状态机', () => {
  it('pending 且未超时 → 继续轮询', () => {
    expect(decideCursorLoginPoll({ kind: 'pending' }, false)).toBe('continue')
  })

  it('done → 成功（即使刚好越过截止线也算成功，凭据已落库）', () => {
    expect(decideCursorLoginPoll({ kind: 'done' }, false)).toBe('success')
    expect(decideCursorLoginPoll({ kind: 'done' }, true)).toBe('success')
  })

  it('超过 expires_in_sec 窗口 → 超时停止（会话已被后端清扫）', () => {
    expect(decideCursorLoginPoll({ kind: 'pending' }, true)).toBe('timeout')
    expect(decideCursorLoginPoll({ kind: 'error', status: 502 }, true)).toBe('timeout')
  })

  it('502（后端到上游的瞬时网络错误）→ 继续轮询，会话还在', () => {
    expect(decideCursorLoginPoll({ kind: 'error', status: 502 }, false)).toBe('continue')
  })

  it('传输层错误（无 HTTP 响应）→ 同样按瞬时处理，继续轮询', () => {
    expect(decideCursorLoginPoll({ kind: 'error', status: undefined }, false)).toBe('continue')
  })

  it('4xx（会话已清的终态失败）→ 停止轮询并报错', () => {
    expect(decideCursorLoginPoll({ kind: 'error', status: 400 }, false)).toBe('fail')
    expect(decideCursorLoginPoll({ kind: 'error', status: 401 }, false)).toBe('fail')
    expect(decideCursorLoginPoll({ kind: 'error', status: 409 }, false)).toBe('fail')
  })

  it('未约定的其他 5xx → 保守按终态失败停止', () => {
    expect(decideCursorLoginPoll({ kind: 'error', status: 500 }, false)).toBe('fail')
    expect(decideCursorLoginPoll({ kind: 'error', status: 503 }, false)).toBe('fail')
  })
})

describe('超额（on-demand）额度展示', () => {
  const od = (p: Partial<OnDemandQuota>): OnDemandQuota => ({
    enabled: true,
    used: 0,
    unlimited: false,
    ...p,
  })

  it('未开启 → off（面板显示「关」，不是 —）', () => {
    expect(onDemandState(od({ enabled: false }))).toBe('off')
  })

  it('已开启 + 有上限 → on', () => {
    expect(onDemandState(od({ limit: 75 }))).toBe('on')
  })

  it('已开启但不限额 → unlimited（上游 i32::MAX 已在后端归一）', () => {
    expect(onDemandState(od({ unlimited: true }))).toBe('unlimited')
  })

  it('已开启但上限缺省/为 0 → 按不限额展示，不显示 $0 上限', () => {
    expect(onDemandState(od({ limit: null }))).toBe('unlimited')
    expect(onDemandState(od({ limit: 0 }))).toBe('unlimited')
  })

  it('已用达上限 80% 起标黄（触顶后上游会拒请求）', () => {
    expect(isOnDemandHigh(od({ limit: 100, used: 79 }))).toBe(false)
    expect(isOnDemandHigh(od({ limit: 100, used: 80 }))).toBe(true)
    expect(isOnDemandHigh(od({ limit: 100, used: 120 }))).toBe(true)
  })

  it('未开启/不限额永不标黄（否则一堆号常驻黄字）', () => {
    expect(isOnDemandHigh(od({ enabled: false, used: 999 }))).toBe(false)
    expect(isOnDemandHigh(od({ unlimited: true, used: 999 }))).toBe(false)
  })

  it('美元格式：整数不带小数，小数保留两位', () => {
    expect(formatUsd(75)).toBe('$75')
    expect(formatUsd(22.5)).toBe('$22.50')
    expect(formatUsd(0)).toBe('$0')
  })
})

describe('积分对账判据', () => {
  it('小差额不报:失败请求漏记、Kiro 实扣略少于逐条回传', () => {
    expect(creditGap(1519.51, 1517.84)).toEqual({ gap: 1519.51 - 1517.84, mismatch: false })
    expect(creditGap(882.07, 907.83).mismatch).toBe(false) // 负差不报
  })

  it('正差超过 max(30, 5%) 才报', () => {
    // 已用 400:阈值取 30
    expect(creditGap(400, 371).mismatch).toBe(false)
    expect(creditGap(400, 369).mismatch).toBe(true)
    // 已用 1800:阈值取 5% = 90
    expect(creditGap(1800, 1711).mismatch).toBe(false)
    expect(creditGap(1800, 1709).mismatch).toBe(true)
  })

  it('我们从没用过、Kiro 却已用不少 → 报', () => {
    expect(creditGap(120, 0).mismatch).toBe(true)
  })
})

describe('RPM 显示', () => {
  it('分档阈值取自 10-13 封号潮(被封号峰值中位 7、p90 10)', () => {
    expect([RPM_WARN, RPM_HIGH]).toEqual([7, 10])
    expect(rpmLevel(0)).toBe('normal')
    expect(rpmLevel(6)).toBe('normal')
    expect(rpmLevel(7)).toBe('warn')
    expect(rpmLevel(9)).toBe('warn')
    expect(rpmLevel(10)).toBe('high')
  })

  it('rpm_desc 按运行态 RPM 降序,没有运行态的排最后,同值按 id', () => {
    const rows = [row('a', 1), row('b', 2), row('c', 3), row('d', 4)]
    const rpm = new Map([
      ['a', 3],
      ['b', 9],
      ['c', 3],
    ])
    expect(sortAccounts(rows, 'rpm_desc', rpm).map((r) => r.account_id)).toEqual(['b', 'a', 'c', 'd'])
    expect(sortAccounts(rows, 'rpm_desc').map((r) => r.account_id)).toEqual(['a', 'b', 'c', 'd'])
  })
})

describe('parsePreferredLoad', () => {
  it('空串 = 关闭(0)', () => {
    expect(parsePreferredLoad('')).toBe(0)
    expect(parsePreferredLoad('  ')).toBe(0)
    expect(parsePreferredLoad('0')).toBe(0)
  })
  it('(0, 64] 原样返回', () => {
    expect(parsePreferredLoad('1.5')).toBe(1.5)
    expect(parsePreferredLoad(' 3 ')).toBe(3)
    expect(parsePreferredLoad('64')).toBe(64)
  })
  it('负数、超上限、非数字非法', () => {
    expect(parsePreferredLoad('-1')).toBeNull()
    expect(parsePreferredLoad('64.5')).toBeNull()
    expect(parsePreferredLoad('abc')).toBeNull()
    expect(parsePreferredLoad('Infinity')).toBeNull()
  })
})

describe('preferredLoadText / kiroEndpointValue', () => {
  it('没开时回空串', () => {
    expect(preferredLoadText(null)).toBe('')
    expect(preferredLoadText(undefined)).toBe('')
    expect(preferredLoadText(0)).toBe('')
    expect(preferredLoadText(1.5)).toBe('1.5')
  })
  it('端点值规范成小写，缺失 = 默认（残留旧值照原值回显）', () => {
    expect(kiroEndpointValue(null)).toBe('')
    expect(kiroEndpointValue(undefined)).toBe('')
    expect(kiroEndpointValue('Q-REST')).toBe('q-rest')
    expect(kiroEndpointValue('q-rest')).toBe('q-rest')
  })
})
