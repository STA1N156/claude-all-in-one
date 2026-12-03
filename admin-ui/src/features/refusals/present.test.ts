import { describe, expect, it } from 'vitest'

import { refusalParams } from './api'
import { sourceLabel, stripInlineMedia } from './present'

const t = (k: string) => (k === 'refusals.unknownKey' ? '未知 key' : k)

describe('拦截审核展示工具', () => {
  it('去掉内嵌大段 base64,小串与原对象不动', () => {
    const big = 'A'.repeat(4096)
    const body = {
      messages: [{ role: 'user', content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: big } }] }],
      note: { type: 'base64', data: 'short' },
    }
    const out = stripInlineMedia(body) as typeof body
    expect(out.messages[0].content[0].source.data).toBe('<base64 3 KB>')
    expect(out.note.data).toBe('short')
    expect(body.messages[0].content[0].source.data).toBe(big)
  })

  it('来源:标签 / hash / 未知 key + 终端用户', () => {
    expect(sourceLabel({ key: { label: 'yapi', group: '', disabled: false }, key_hash: 'ab', end_user: '' }, t)).toBe('yapi')
    expect(sourceLabel({ key: { label: '', group: '', disabled: false }, key_hash: 'ab', end_user: 'yapi:1' }, t)).toBe('key ab · yapi:1')
    expect(sourceLabel({ key: null, key_hash: 'ab', end_user: '' }, t)).toBe('未知 key ab')
  })

  it('筛选 → 查询参数', () => {
    expect(
      refusalParams(
        { range: 24, verdict: 'none', kept: 'temp', model: 'neon', facets: { sysfp: 'f1', conv: '' } },
        100_000,
      ),
    ).toEqual({ from: 100_000 - 86_400, verdict: 'none', kept: false, model: 'neon', sysfp: 'f1' })
    expect(refusalParams({ range: 'all', verdict: 'all', kept: 'temp', facets: {} })).toEqual({ kept: false })
    expect(refusalParams({ range: 48, verdict: 'all', kept: 'kept', facets: {} }, 100_000)).toEqual({ kept: true })
  })
})
