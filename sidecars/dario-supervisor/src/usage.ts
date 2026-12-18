/** OAuth 用量与显式确认后的重置卡兑换。令牌只读，不刷新、不回写。 */
import { readFileSync } from 'node:fs';
import type { AccountRecord, Store } from './store.ts';
import { accountIssue } from './account-issue.ts';

const USAGE_URL = 'https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1';
const HOUR = 3_600_000;
/** 用量快照的缓存时长:6h 内同一账号只打一次上游(后台页面轮询不再放大流量)。 */
const USAGE_TTL_MS = 6 * HOUR;
const WINDOW_LABELS = {
  five_hour: '5h', seven_day: '7d', seven_day_fable: '7d Fable',
  seven_day_opus: '7d Opus', seven_day_sonnet: '7d Sonnet',
};

export interface ResetGrant {
  id: string;
  clears: string[];
  label: string | null;
  resets_left: number;
  starts_at: number | null;
  expires_at: number | null;
  paused: boolean;
  usable_now: boolean;
}

export interface UsageSnapshot {
  checked_at: number;
  windows: { label: string; percent_used: number; reset_at: number | null }[];
  reset_cards: {
    eligible: boolean;
    ineligible_reason: string | null;
    checked_at: number;
    next_grant_id: string | null;
    grants: ResetGrant[];
  } | null;
}

function timestamp(value: unknown): number | null {
  if (typeof value !== 'string') return null;
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? Math.floor(ms / 1000) : null;
}

export function parseUsage(body: Record<string, any>, checkedAt: number): UsageSnapshot {
  const byLabel = new Map<string, UsageSnapshot['windows'][number]>();
  for (const [key, label] of Object.entries(WINDOW_LABELS)) {
    const w = body[key];
    if (typeof w?.utilization === 'number' && Number.isFinite(w.utilization)) {
      byLabel.set(label, { label, percent_used: w.utilization, reset_at: timestamp(w.resets_at) });
    }
  }
  // Current OAuth responses carry model weeklies only in limits[]. is_active
  // identifies the binding limit; false does not mean the pool is unavailable.
  for (const limit of Array.isArray(body.limits) ? body.limits : []) {
    let label: string | undefined;
    if (limit?.kind === 'session') label = '5h';
    if (limit?.kind === 'weekly_all') label = '7d';
    if (limit?.kind === 'weekly_scoped') {
      const name = limit.scope?.model?.display_name ?? limit.scope?.model?.id;
      if (typeof name === 'string') {
        const family = /^(?:claude-)?(fable|opus|sonnet)\b/i.exec(name)?.[1]?.toLowerCase();
        if (family === 'fable') label = '7d Fable';
        if (family === 'opus') label = '7d Opus';
        if (family === 'sonnet') label = '7d Sonnet';
      }
    }
    if (label && !byLabel.has(label) && typeof limit.percent === 'number' && Number.isFinite(limit.percent)) {
      byLabel.set(label, { label, percent_used: limit.percent, reset_at: timestamp(limit.resets_at) });
    }
  }
  const windows = Object.values(WINDOW_LABELS).flatMap((label) => {
    const window = byLabel.get(label);
    return window ? [window] : [];
  });
  const c = body.cedar_ember;
  // 缺字段/未开放/协议变动都是未知，不拿它们冒充「没有重置卡」。
  const valid = typeof c?.eligible === 'boolean' && Array.isArray(c.grants)
    && c.grants.every((g: any) => Number.isInteger(g?.resets_left) && g.resets_left >= 0);
  return {
    checked_at: checkedAt, windows,
    reset_cards: valid ? {
      eligible: c.eligible,
      ineligible_reason: typeof c.ineligible_reason === 'string' ? c.ineligible_reason : null,
      checked_at: checkedAt,
      next_grant_id: typeof c.next_grant_id === 'string' ? c.next_grant_id : null,
      grants: c.grants.map((g: any) => ({
        id: typeof g.id === 'string' ? g.id : '',
        clears: Array.isArray(g.clears) ? g.clears.filter((v: unknown) => typeof v === 'string') : [],
        label: typeof g.label === 'string' ? g.label : null,
        resets_left: g.resets_left,
        starts_at: timestamp(g.starts_at), expires_at: timestamp(g.ends_at),
        paused: g.paused === true, usable_now: g.usable_now === true,
      })),
    } : null,
  };
}

export type UsageFetch = (url: string, init: RequestInit & {
  proxy: false | { url: string; respectNoProxy: false };
}) => Promise<Response>;
interface CacheEntry {
  identity: string;
  nextAt: number;
  value: UsageSnapshot | null;
  pending?: Promise<UsageSnapshot | null>;
}

export class UsageReader {
  private cache = new Map<string, CacheEntry>();
  private claims = new Map<string, { identity: string; requestId: string; grantId: string;
    uncertain: boolean; pending: Promise<{ result: string }> }>();

  constructor(
    private readonly store: Store,
    private readonly request: UsageFetch = (url, init) => fetch(url, init),
    private readonly now = Date.now,
    /** 缓存窗口;测试传短值验证节流,生产用 6h。 */
    private readonly ttlMs = USAGE_TTL_MS,
  ) {}

  forget(id: string): void { this.cache.delete(id); this.claims.delete(id); }

  private options(rec: AccountRecord, token: string): Parameters<UsageFetch>[1] {
    return {
      headers: { authorization: `Bearer ${token}`, accept: 'application/json',
        // 与 dario 聊天模板版本保持一致(生产模板 2.1.319),避免同一账号
        // 在辅助请求里自称旧版 Claude Code。
        'anthropic-beta': 'oauth-2025-04-20', 'user-agent': 'claude-cli/2.1.319 (external, cli)' },
      proxy: rec.proxy ? { url: rec.proxy, respectNoProxy: false } : false,
      redirect: 'error', signal: AbortSignal.timeout(10_000),
    };
  }

  /** request_id 是上游的幂等键；未知结果重试必须沿用同一个键。 */
  async redeem(rec: AccountRecord, grantId: string, requestId: string): Promise<{ result: string }> {
    const identity = JSON.stringify([rec.rev, rec.proxy]);
    const previous = this.claims.get(rec.id);
    let replay = false;
    if (previous?.identity === identity && previous.requestId === requestId) {
      if (previous.grantId !== grantId) return { result: 'ineligible' };
      if (!previous.uncertain) return previous.pending;
      replay = true;
    } else if (previous?.identity === identity && previous.uncertain) {
      return { result: 'unconfirmed' };
    }
    const pending = this.claim(rec, grantId, requestId, replay);
    const claim = { identity, requestId, grantId, uncertain: false, pending };
    this.claims.set(rec.id, claim);
    const result = await pending;
    claim.uncertain = ['unconfirmed', 'unavailable'].includes(result.result);
    return result;
  }

  private async claim(rec: AccountRecord, grantId: string, requestId: string, replay: boolean): Promise<{ result: string }> {
    if (!replay) {
      const snapshot = await this.read(rec);
      const cards = snapshot?.reset_cards;
      const grant = cards?.grants.find((g) => g.id === grantId);
      const now = Math.floor(this.now() / 1000);
      // next_grant_id 只是上游建议；按用户明确选择的 campaign 检查使用条件。
      if (!cards?.eligible || !grant || grant.resets_left < 1
        || grant.paused || !grant.usable_now || (grant.starts_at !== null && grant.starts_at > now)
        || (grant.expires_at !== null && grant.expires_at <= now)) return { result: 'ineligible' };
    }
    let submitted = false;
    try {
      const creds = JSON.parse(readFileSync(this.store.accountFile(rec), 'utf8'));
      if (rec.needsRelogin || !creds.accessToken || creds.expiresAt <= this.now()) return { result: 'signed_out' };
      const latest = this.store.get(rec.id);
      if (!latest || latest.rev !== rec.rev || latest.proxy !== rec.proxy) return { result: 'ineligible' };
      let org = creds.organizationId;
      if (typeof org !== 'string' || !org) {
        const profile = await this.request('https://api.anthropic.com/api/oauth/profile', {
          ...this.options(rec, creds.accessToken), method: 'GET',
        });
        if (!profile.ok) { await profile.body?.cancel(); return { result: 'profile_unavailable' }; }
        org = (await profile.json())?.organization?.uuid;
      }
      if (typeof org !== 'string' || !org) return { result: 'profile_unavailable' };
      submitted = true;
      const options = this.options(rec, creds.accessToken);
      const response = await this.request(`https://api.anthropic.com/api/organizations/${encodeURIComponent(org)}/reset_rate_limits`, {
        ...options, method: 'POST', signal: AbortSignal.timeout(20_000),
        headers: { ...options.headers, 'content-type': 'application/json' },
        body: JSON.stringify({ program: 'cedar_ember', grant_id: grantId, request_id: requestId }),
      });
      if (!response.ok) {
        await response.body?.cancel();
        return { result: response.status === 429 ? 'rate_limited'
          : [401, 403].includes(response.status) ? 'signed_out' : 'unconfirmed' };
      }
      const body = await response.json();
      const allowed = ['reset', 'already_used', 'not_limited', 'cooldown', 'ineligible', 'unavailable'];
      const result = allowed.includes(body?.result) ? body.result : 'unconfirmed';
      if (['reset', 'already_used'].includes(result)) {
        // 旧卡不能再被显示为未使用；下一次额度读取会回读上游。
        this.cache.delete(rec.id);
      }
      return { result };
    } catch {
      return { result: submitted ? 'unconfirmed' : 'profile_unavailable' };
    }
  }

  async read(rec: AccountRecord): Promise<UsageSnapshot | null> {
    const identity = JSON.stringify([rec.rev, rec.proxy]);
    let entry = this.cache.get(rec.id);
    if (!entry || entry.identity !== identity) {
      entry = { identity, nextAt: 0, value: null };
      this.cache.set(rec.id, entry);
    }
    if (entry.pending) return entry.pending;
    if (this.now() < entry.nextAt) return entry.value;
    const current = entry;
    current.pending = this.load(rec, current).finally(() => { delete current.pending; });
    return current.pending;
  }

  private async load(rec: AccountRecord, entry: CacheEntry): Promise<UsageSnapshot | null> {
    // 失败同样节流；429 的 Retry-After 可以延长这个窗口。没有自动重试。
    entry.nextAt = this.now() + this.ttlMs;
    try {
      const creds = JSON.parse(readFileSync(this.store.accountFile(rec), 'utf8'));
      if (rec.needsRelogin || typeof creds.accessToken !== 'string' || !creds.accessToken
        || typeof creds.expiresAt !== 'number' || creds.expiresAt <= this.now()) {
        // 停着的 dario 不因查询被唤醒；等正常聊天刷新令牌后再读。
        entry.nextAt = this.now() + 60_000;
        return entry.value;
      }
      const response = await this.request(USAGE_URL, {
        ...this.options(rec, creds.accessToken), method: 'GET',
      });
      if (!response.ok) {
        if (response.status === 429) {
          const raw = response.headers.get('retry-after');
          const delay = raw && /^\d+$/.test(raw) ? Number(raw) * 1000 : Date.parse(raw ?? '') - this.now();
          if (Number.isFinite(delay)) entry.nextAt = Math.max(entry.nextAt, this.now() + delay);
        }
        const issue = accountIssue(response.status, await response.text());
        const latest = this.store.get(rec.id);
        if (issue && latest?.rev === rec.rev && latest.proxy === rec.proxy) {
          this.store.update(rec.id, { accountIssue: issue });
        }
        return entry.value;
      }
      const body = await response.json();
      const latest = this.store.get(rec.id);
      // 查询期间发生删除、换号或换出口，不交付旧身份的结果。
      if (!latest || latest.rev !== rec.rev || latest.proxy !== rec.proxy || this.cache.get(rec.id) !== entry) return null;
      if (!body || typeof body !== 'object' || Array.isArray(body)) return entry.value;
      entry.value = parseUsage(body, Math.floor(this.now() / 1000));
    } catch {
      // 不返回上游正文、令牌或带代理密码的异常。旧快照仍保留原查询时间。
    }
    return entry.value;
  }
}
