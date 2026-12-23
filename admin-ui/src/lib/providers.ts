export interface ProviderDefinition {
  id: 'kiro' | 'dario' | 'cursor' | 'agy' | 'codex' | 'kilo' | 'google-plan'
  name: string
  color: string
  accountFilter: string
  settingsPrefix: string
  onboarding: string
  /** 内嵌在宿主渠道（如 AGY）下，不作为独立设置页或常驻空账号筛选 tab 暴露；仅保留徽标与展示名映射。 */
  embedded?: boolean
}

/** 渠道的唯一名册：徽标、展示名映射与独立设置/筛选列表都从这里派生。 */
export const PROVIDERS: readonly ProviderDefinition[] = [
  { id: 'kiro', name: 'Kiro', color: '#7c6cf6', accountFilter: 'kiro', settingsPrefix: 'kiro_', onboarding: 'OAuth / 导入' },
  { id: 'dario', name: 'ccmax', color: '#10b981', accountFilter: 'claude-dario', settingsPrefix: 'dario_', onboarding: 'Claude 凭据' },
  { id: 'cursor', name: 'Cursor', color: '#f59e0b', accountFilter: 'cursor', settingsPrefix: 'cursor_', onboarding: '官方登录 / Token' },
  { id: 'agy', name: 'Antigravity', color: '#3b82f6', accountFilter: 'agy', settingsPrefix: 'agy_', onboarding: 'Google OAuth' },
  { id: 'codex', name: 'Codex', color: '#ec4899', accountFilter: 'codex', settingsPrefix: 'codex_', onboarding: 'ChatGPT OAuth' },
  { id: 'kilo', name: 'Kilo', color: '#f97316', accountFilter: 'kilo', settingsPrefix: 'kilo_', onboarding: 'Device Code (30d)' },
  { id: 'google-plan', name: 'Ultra 3P', color: '#06b6d4', accountFilter: 'google-plan', settingsPrefix: 'google_plan_', onboarding: 'Google OAuth (7d)', embedded: true },
] as const

/** 独立暴露在设置导航与账号常驻筛选 tab 中的渠道（排除内嵌在 AGY 下的 google-plan）。 */
export const STANDALONE_PROVIDERS: readonly ProviderDefinition[] = PROVIDERS.filter(
  (provider) => !provider.embedded,
)

export function providerForAccount(value: string): ProviderDefinition | undefined {
  return PROVIDERS.find((provider) => provider.accountFilter === value)
}

export function providerById(id: string): ProviderDefinition | undefined {
  return PROVIDERS.find((provider) => provider.id === id)
}

export function providerDisplayName(accountFilter: string): string {
  return providerForAccount(accountFilter)?.name ?? (accountFilter || '—')
}
