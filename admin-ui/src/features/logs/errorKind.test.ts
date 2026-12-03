import { describe, expect, it } from 'vitest'

import {
  BATCH_BLOCKED_KIND,
  REFUSAL_REPEAT_KIND,
  REFUSAL_STORM_KIND,
  SESSION_BLOCKED_KIND,
  VOLUME_BLOCKED_KIND,
  clientErrorMessage,
  isBatchBlocked,
  isClassifierBlocked,
  isRefusalRepeat,
  userGuardLabel,
} from './errorKind'

describe('isClassifierBlocked', () => {
  it('只认 ContentFiltered', () => {
    expect(isClassifierBlocked({ error_kind: 'ContentFiltered' })).toBe(true)
    expect(isClassifierBlocked({ error_kind: 'EmptyResponse' })).toBe(false)
    expect(isClassifierBlocked({ error_kind: null })).toBe(false)
  })
})

describe('clientErrorMessage', () => {
  it('取出错误体里的 message', () => {
    const body = JSON.stringify({
      type: 'error',
      error: { type: 'invalid_request_error', message: '请求被模型的内容安全分类器拒绝(类别:REASONING_EXTRACTION)' },
    })
    expect(clientErrorMessage(body)).toContain('REASONING_EXTRACTION')
  })

  it('成功回复、空串、坏 JSON 一律 null', () => {
    expect(clientErrorMessage(JSON.stringify({ type: 'message', stop_reason: 'refusal' }))).toBeNull()
    expect(clientErrorMessage('')).toBeNull()
    expect(clientErrorMessage('{not json')).toBeNull()
    expect(clientErrorMessage(JSON.stringify({ type: 'error', error: {} }))).toBeNull()
  })
})

describe('isBatchBlocked', () => {
  it('字面量与后端 gw_core::batch_guard::LOG_KIND_BLOCKED 一致', () => {
    expect(BATCH_BLOCKED_KIND).toBe('BatchBlocked')
  })
  it('只认 BatchBlocked', () => {
    expect(isBatchBlocked({ error_kind: 'BatchBlocked' })).toBe(true)
    expect(isBatchBlocked({ error_kind: 'ContentFiltered' })).toBe(false)
    expect(isBatchBlocked({ error_kind: null })).toBe(false)
  })
})

describe('isRefusalRepeat', () => {
  it('字面量与后端 gates::refusal_guard::LOG_KIND_REPEAT 一致', () => {
    expect(REFUSAL_REPEAT_KIND).toBe('RefusalRepeat')
  })
  it('只认 RefusalRepeat', () => {
    expect(isRefusalRepeat({ error_kind: 'RefusalRepeat' })).toBe(true)
    expect(isRefusalRepeat({ error_kind: 'ContentFiltered' })).toBe(false)
    expect(isRefusalRepeat({ error_kind: null })).toBe(false)
  })
})

describe('userGuardLabel', () => {
  it('字面量与后端 gates::guard_notice::LOG_KIND_* 一致', () => {
    expect(VOLUME_BLOCKED_KIND).toBe('VolumeBlocked')
    expect(SESSION_BLOCKED_KIND).toBe('SessionBlocked')
    expect(REFUSAL_STORM_KIND).toBe('RefusalStorm')
  })
  it('三类按用户拦截各有文案,其余为 null', () => {
    expect(userGuardLabel({ error_kind: 'VolumeBlocked' })).toBe('logs.volumeBlocked')
    expect(userGuardLabel({ error_kind: 'SessionBlocked' })).toBe('logs.sessionBlocked')
    expect(userGuardLabel({ error_kind: 'RefusalStorm' })).toBe('logs.refusalStorm')
    expect(userGuardLabel({ error_kind: 'BatchBlocked' })).toBeNull()
    expect(userGuardLabel({ error_kind: 'toString' })).toBeNull()
    expect(userGuardLabel({ error_kind: null })).toBeNull()
  })
})
