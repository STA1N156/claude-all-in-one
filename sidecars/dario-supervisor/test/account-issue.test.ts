import { expect, test } from 'bun:test';
import { accountIssue } from '../src/account-issue.ts';

test('只有明确账号处置才产生熔断事件', () => {
  expect(accountIssue(403, 'account suspended by upstream')?.kind).toBe('suspended');
  expect(accountIssue(400, '{"error":"invalid_grant"}')?.kind).toBe('credential_invalid');
  expect(accountIssue(401, '{"error":{"type":"token_revoked"}}')?.kind).toBe('credential_invalid');
  for (const [status, text] of [[401, 'unauthorized'], [403, 'permission denied'], [402, 'quota'],
    [429, 'account suspended'], [503, 'dario_overage_guard'], [504, 'timeout']] as const) {
    expect(accountIssue(status, text)).toBeUndefined();
  }
});
