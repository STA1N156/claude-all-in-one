import type { AccountRecord } from './store.ts';

export function accountIssue(status: number, body: string): AccountRecord['accountIssue'] | undefined {
  if (![400, 401, 403].includes(status)) return;
  let error: any;
  try { error = JSON.parse(body)?.error; } catch { /* a plain-text explicit suspension is also recognized */ }
  const tag = typeof error === 'string' ? error : error?.type;
  if (['invalid_grant', 'token_revoked', 'refresh_token_revoked'].includes(tag)) {
    return { kind: 'credential_invalid', at: Date.now() };
  }
  const message = (typeof error?.message === 'string' ? error.message : body).toLowerCase();
  if (['account_suspended', 'account_banned', 'organization_disabled', 'account_disabled'].includes(tag)
    || ['account suspended', 'account has been suspended', 'account is suspended', 'account has been disabled',
      'account is disabled', 'account has been banned', 'organization has been disabled',
      'organization is disabled', 'organization has been suspended'].some((phrase) => message.includes(phrase))) {
    return { kind: 'suspended', at: Date.now() };
  }
}
