import { readFileSync } from 'node:fs'
import path from 'node:path'

import { describe, expect, it } from 'vitest'

const mobileAccountFiles = [
  'src/pages/AccountsPage.tsx',
  'src/features/accounts/components/AccountMobileRow.tsx',
  'src/features/accounts/components/AccountsTable.tsx',
  'src/features/accounts/components/AccountsFilterBar.tsx',
  'src/features/accounts/components/AccountsHealthBar.tsx',
  'src/features/accounts/components/AccountStatusBadge.tsx',
  'src/features/accounts/mobile-quota.ts',
  'src/components/ui/meter.tsx',
  'src/features/groups/components/GroupChip.tsx',
]

const groupChipFile = 'src/features/groups/components/GroupChip.tsx'
const groupChipDataColorRules = new Set(['内联文字颜色', '内联背景颜色'])

const forbidden = [
  { label: '硬编码 hex 颜色', pattern: /#[0-9a-f]{3,6}/gi },
  { label: 'rgb 颜色', pattern: /rgb\(/gi },
  { label: '任意字号', pattern: /text-\[/g },
  { label: '内联文字颜色', pattern: /style=\{\{(?:(?!\}\})[\s\S])*\bcolor\s*:/g },
  { label: '内联背景颜色', pattern: /style=\{\{(?:(?!\}\})[\s\S])*\bbackgroundColor\s*:/g },
]

describe('手机账号设计令牌静态检查', () => {
  it('相关组件不使用硬编码颜色、任意字号或内联文字颜色', () => {
    const violations: string[] = []
    for (const file of mobileAccountFiles) {
      const source = readFileSync(path.resolve(file), 'utf8')
      for (const rule of forbidden) {
        // 分组色来自 /groups 的用户配置，必须原样展示；只豁免动态文字色和底色，其余禁样式仍扫描。
        if (file === groupChipFile && groupChipDataColorRules.has(rule.label)) continue
        for (const match of source.matchAll(rule.pattern)) {
          violations.push(`${file}: ${rule.label} ${match[0]}`)
        }
      }
    }
    expect(violations).toEqual([])
  })

  it('GroupChip 的数据色例外确实被两条内联颜色规则覆盖', () => {
    const source = readFileSync(path.resolve(groupChipFile), 'utf8')
    const matched = forbidden.filter((rule) => [...source.matchAll(rule.pattern)].length > 0).map((rule) => rule.label)
    expect(matched).toEqual(['内联文字颜色', '内联背景颜色'])
    expect(groupChipDataColorRules).toEqual(new Set(matched))
  })
})
