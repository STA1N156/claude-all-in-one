export interface ProviderDefinition {
  id: 'kiro' | 'dario' | 'cursor' | 'agy' | 'codex'
  name: string
  color: string
  accountFilter: string
  settingsPrefix: string
  onboarding: string
}

/** 渠道的唯一名册：账号筛选、徽标与设置路由都从这里派生。 */
export const PROVIDERS: readonly ProviderDefinition[] = [
  { id: 'kiro', name: 'Kiro', color: '#7c6cf6', accountFilter: 'kiro', settingsPrefix: 'kiro_', onboarding: 'OAuth / 导入' },
  { id: 'dario', name: 'ccmax', color: '#10b981', accountFilter: 'claude-dario', settingsPrefix: 'dario_', onboarding: 'Claude 凭据' },
  { id: 'cursor', name: 'Cursor', color: '#f59e0b', accountFilter: 'cursor', settingsPrefix: 'cursor_', onboarding: '官方登录 / Token' },
  { id: 'agy', name: 'Antigravity', color: '#3b82f6', accountFilter: 'agy', settingsPrefix: 'agy_', onboarding: 'Google OAuth' },
  { id: 'codex', name: 'Codex', color: '#ec4899', accountFilter: 'codex', settingsPrefix: 'codex_', onboarding: 'ChatGPT OAuth' },
] as const

export function providerForAccount(value: string): ProviderDefinition | undefined {
  return PROVIDERS.find((provider) => provider.accountFilter === value)
}

export function providerById(id: string): ProviderDefinition | undefined {
  return PROVIDERS.find((provider) => provider.id === id)
}

export function providerDisplayName(accountFilter: string): string {
  return providerForAccount(accountFilter)?.name ?? (accountFilter || '—')
}
