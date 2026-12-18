import { afterEach, describe, expect, test } from 'bun:test';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { parseUsage, UsageReader, type UsageFetch } from '../src/usage.ts';
import { Store } from '../src/store.ts';
import { Api } from '../src/server.ts';
import { ProcessManager } from '../src/procman.ts';
import type { Config } from '../src/config.ts';

const HOUR = 3_600_000;
const T0 = Date.parse('2026-11-05T00:00:00Z');
const dirs: string[] = [];
afterEach(() => { for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true }); });
const payload = () => ({
  five_hour: { utilization: 25, resets_at: '2026-11-05T05:00:00+00:00' },
  seven_day: { utilization: 40, resets_at: '2026-11-12T00:00:00.123Z' },
  cedar_ember: { eligible: true, next_grant_id: 'private-grant-id', grants: [{
    id: 'private-grant-id', label: 'Gift', resets_left: 2,
    starts_at: '2026-11-01T00:00:00Z', ends_at: '2026-12-01T00:00:00Z',
    paused: false, usable_now: false,
    clears: ['five_hour', 'seven_day'],
  }] },
});

function rig(request: UsageFetch) {
  const dir = mkdtempSync(join(tmpdir(), 'dsup-usage-'));
  dirs.push(dir);
  const store = new Store(dir);
  let now = T0;
  const creds = { accessToken: 'fake-access', refreshToken: 'fake-refresh', expiresAt: T0 + 24 * HOUR,
    deviceId: 'device', accountUuid: 'uuid' };
  store.upsert('a@test', 'r1', creds, 'http://proxy.test:8888', 18800);
  // 生产默认 6h;这些用例沿用 1h 来验证节流/刷新时序。
  const reader = new UsageReader(store, request, () => now, HOUR);
  return { store, reader, creds, setNow: (value: number) => { now = value; }, read: () => reader.read(store.get('a@test')!) };
}

describe('OAuth 用量协议解析', () => {
  test('从结构化 limits 读取 Fable 独立周窗口，不因 is_active=false 丢弃或混用总周用量', () => {
    const s = parseUsage({
      five_hour: null, seven_day: { utilization: 40, resets_at: null }, seven_day_fable: null,
      limits: [
        { kind: 'session', percent: 12, resets_at: '2026-11-10T05:00:00Z', is_active: false },
        { kind: 'weekly_all', percent: 45, resets_at: '2026-11-17T00:00:00Z' },
        { kind: 'weekly_scoped', percent: 84, resets_at: '2026-11-16T23:00:00Z',
          scope: { model: { id: null, display_name: 'Fable' } }, is_active: false },
      ],
    }, T0 / 1000);
    expect(s.windows).toEqual([
      { label: '5h', percent_used: 12, reset_at: Date.parse('2026-11-10T05:00:00Z') / 1000 },
      { label: '7d', percent_used: 40, reset_at: null },
      { label: '7d Fable', percent_used: 84, reset_at: Date.parse('2026-11-16T23:00:00Z') / 1000 },
    ]);
  });

  test('旧版独立窗口仍可读取；缺失、非法或未知模型窗口不推算 Fable 百分比', () => {
    expect(parseUsage({ seven_day_fable: { utilization: 18, resets_at: null } }, 100).windows)
      .toEqual([{ label: '7d Fable', percent_used: 18, reset_at: null }]);
    for (const percent of [null, '50', Infinity, NaN]) {
      expect(parseUsage({ seven_day: { utilization: 80 }, limits: [
        { kind: 'weekly_scoped', percent, scope: { model: { display_name: 'Fable' } } },
        { kind: 'weekly_scoped', percent: 50, scope: { model: { display_name: 'Unknown' } } },
      ] }, 100).windows).toEqual([{ label: '7d', percent_used: 80, reset_at: null }]);
    }
  });

  test('仅周额度的账号不制造 5h 窗口，同一窗口新旧字段同时返回时不重复', () => {
    const s = parseUsage({
      seven_day_fable: { utilization: 20, resets_at: null },
      limits: [
        { kind: 'weekly_all', percent: 60 },
        { kind: 'weekly_scoped', percent: 21, scope: { model: { display_name: 'Fable' } } },
        { kind: 'weekly_scoped', percent: 22, scope: { model: { id: 'claude-fable-5-2' } } },
      ],
    }, 100);
    expect(s.windows).toEqual([
      { label: '7d', percent_used: 60, reset_at: null },
      { label: '7d Fable', percent_used: 20, reset_at: null },
    ]);
  });

  test('百分比不重复乘 100，各窗口使用各自的 ISO 重置时间，卡保留余量与到期时间', () => {
    const s = parseUsage(payload(), T0 / 1000);
    expect(s.windows).toEqual([
      { label: '5h', percent_used: 25, reset_at: Date.parse('2026-11-05T05:00:00Z') / 1000 },
      { label: '7d', percent_used: 40, reset_at: Date.parse('2026-11-12T00:00:00Z') / 1000 },
    ]);
    expect(s.reset_cards?.grants[0]).toMatchObject({ resets_left: 2, usable_now: false,
      expires_at: Date.parse('2026-12-01T00:00:00Z') / 1000 });
    expect(s.reset_cards?.next_grant_id).toBe('private-grant-id');
  });

  test('没有重置卡、未知和 surface 限制保持不同；缺失日期不推算', () => {
    expect(parseUsage({ cedar_ember: null }, 10).reset_cards).toBeNull();
    expect(parseUsage({ cedar_ember: { eligible: true } }, 10).reset_cards).toBeNull();
    expect(parseUsage({ cedar_ember: { eligible: true, grants: [{ resets_left: '1' }] } }, 10).reset_cards).toBeNull();
    expect(parseUsage({ cedar_ember: { eligible: true, grants: [] } }, 10).reset_cards?.grants).toEqual([]);
    expect(parseUsage({ cedar_ember: { eligible: false, ineligible_reason: 'surface', grants: [] } }, 10)
      .reset_cards?.ineligible_reason).toBe('surface');
    expect(parseUsage({ five_hour: { utilization: 0, resets_at: 'bad' } }, 10).windows[0].reset_at).toBeNull();
  });
});

describe('只读查询与节流', () => {
  test('同账号并发和反复刷新只发一次 GET，沿用出口，不写凭据、不启动 dario', async () => {
    const calls: { url: string; init: Parameters<UsageFetch>[1] }[] = [];
    const r = rig(async (url, init) => { calls.push({ url, init }); return Response.json(payload()); });
    const file = r.store.accountFile(r.store.get('a@test')!);
    const before = readFileSync(file, 'utf8');
    const values = await Promise.all([r.read(), r.read(), r.read()]);
    await r.read();
    expect(calls).toHaveLength(1);
    expect(values[0]).toEqual(values[1]);
    expect(calls[0].url).toBe('https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1');
    expect(calls[0].init.method).toBe('GET');
    expect(calls[0].init.proxy).toEqual({ url: 'http://proxy.test:8888', respectNoProxy: false });
    expect(new Headers(calls[0].init.headers).get('authorization')).toBe('Bearer fake-access');
    expect(new Headers(calls[0].init.headers).get('user-agent')).toContain('claude-cli/');
    expect(readFileSync(file, 'utf8')).toBe(before);
    expect(JSON.stringify(values)).not.toContain('fake-access');
    expect(JSON.stringify(values)).not.toContain('fake-refresh');
  });

  test('过期后读取 dario 已更新的 access token；失败保留原快照并按 Retry-After 退避', async () => {
    let calls = 0;
    const tokens: (string | null)[] = [];
    const r = rig(async (_, init) => {
      tokens.push(new Headers(init.headers).get('authorization'));
      return ++calls === 1 ? Response.json(payload())
        : new Response('do not expose this body', { status: 429, headers: { 'retry-after': '7200' } });
    });
    const first = await r.read();
    const file = r.store.accountFile(r.store.get('a@test')!);
    writeFileSync(file, JSON.stringify({ ...r.creds, accessToken: 'rotated-access' }));
    r.setNow(T0 + HOUR + 1);
    expect(await r.read()).toEqual(first);
    expect(tokens).toEqual(['Bearer fake-access', 'Bearer rotated-access']);
    r.setNow(T0 + 2 * HOUR + 2);
    expect(await r.read()).toEqual(first);
    expect(calls).toBe(2);
    r.setNow(T0 + 3 * HOUR + 2);
    await r.read();
    expect(calls).toBe(3);
  });

  test('首次失败也节流；过期凭据不发请求、不尝试刷新', async () => {
    let calls = 0;
    const r = rig(async () => { calls++; throw new Error('secret'); });
    expect(await r.read()).toBeNull();
    expect(await r.read()).toBeNull();
    expect(calls).toBe(1);
    const file = r.store.accountFile(r.store.get('a@test')!);
    writeFileSync(file, JSON.stringify({ ...r.creds, expiresAt: T0 - 1 }));
    r.setNow(T0 + HOUR);
    expect(await r.read()).toBeNull();
    expect(calls).toBe(1);
  });

  test('换 rev 或出口使缓存失效，direct 显式禁用环境代理', async () => {
    const proxies: Parameters<UsageFetch>[1]['proxy'][] = [];
    const r = rig(async (_, init) => { proxies.push(init.proxy); return Response.json(payload()); });
    await r.read();
    r.store.update('a@test', { proxy: null });
    await r.read();
    r.store.upsert('a@test', 'r2', r.creds, null, 18800);
    await r.read();
    expect(proxies).toEqual([{ url: 'http://proxy.test:8888', respectNoProxy: false }, false, false]);
  });

  test('在途查询遇到重新登录时丢弃旧账号结果', async () => {
    let finish!: (r: Response) => void;
    const r = rig(() => new Promise<Response>((resolve) => { finish = resolve; }));
    const pending = r.read();
    r.store.upsert('a@test', 'r2', r.creds, null, 18800);
    finish(Response.json(payload()));
    expect(await pending).toBeNull();
  });

  test('真实 Bun fetch 在环境代理与 NO_PROXY 干扰下仍遵循账号出口（仅本机 HTTP）', async () => {
    let requests = 0;
    const mock = Bun.serve({ hostname: '127.0.0.1', port: 0, fetch(req) {
      requests++;
      expect(req.headers.get('authorization')).toBe('Bearer fake-access');
      return Response.json(payload());
    } });
    const keys = ['HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'NO_PROXY', 'http_proxy', 'https_proxy', 'all_proxy', 'no_proxy'];
    const saved = keys.map((key) => process.env[key]);
    try {
      for (const key of keys) delete process.env[key];
      process.env.HTTP_PROXY = 'http://127.0.0.1:1';
      const direct = rig((_, init) => fetch(mock.url, init));
      direct.store.update('a@test', { proxy: null });
      expect((await direct.read())?.windows[0].percent_used).toBe(25);

      process.env.NO_PROXY = '*';
      // Bun 对 loopback 目标有内建绕过；保留 .invalid 域名让本机代理接收绝对 URL。
      const proxied = rig((_, init) => fetch('http://usage.invalid:39001/api/oauth/usage', init));
      proxied.store.update('a@test', { proxy: mock.url.toString() });
      expect((await proxied.read())?.windows[0].percent_used).toBe(25);
      expect(requests).toBe(2);
    } finally {
      keys.forEach((key, i) => { if (saved[i] === undefined) delete process.env[key]; else process.env[key] = saved[i]; });
      mock.stop(true);
    }
  });
});

function apiRig(r: ReturnType<typeof rig>) {
  const cfg: Config = { host: '127.0.0.1', port: 0, apiKey: 'test-key-0123456789abcdef',
    darioCli: 'unused', bunBin: process.execPath, dataDir: r.store.dataDir,
    portMin: 18800, portMax: 18810, idleStopMs: 60000, startTimeoutMs: 1000,
    healthPollMs: 60000, stopTimeoutMs: 1000, maxBodyMb: 16 };
  const pm = new ProcessManager(cfg, r.store);
  const api = new Api(cfg, r.store, pm, () => {}, r.reader);
  return { api, pm, cfg };
}

test('管理 API 的 usage 路由需鉴权、只允许 GET，返回值不含凭据', async () => {
  const r = rig(async () => Response.json(payload()));
  const { api, pm, cfg } = apiRig(r);
  const request = (method: string, key?: string, id = 'a%40test') => api.handle(new Request(
    `http://sup/accounts/${id}/usage`, { method, headers: key ? { 'x-api-key': key } : {} }));
  expect((await request('GET')).status).toBe(401);
  expect((await request('POST', cfg.apiKey)).status).toBe(405);
  expect((await request('GET', cfg.apiKey, 'missing')).status).toBe(404);
  const response = await request('GET', cfg.apiKey);
  expect(response.status).toBe(200);
  const text = await response.text();
  expect(JSON.parse(text).reset_cards.grants[0].resets_left).toBe(2);
  expect(text).not.toContain('fake-access');
  expect(text).not.toContain('fake-refresh');
  expect(pm.view('a@test').state).toBe('stopped');
});

function usablePayload() {
  const p = payload();
  p.cedar_ember.grants[0].usable_now = true;
  return p;
}

test('明确用量封禁持久保存并经管理接口报告，普通限速/鉴权/超时不误报', async () => {
  for (const [status, message, expected] of [
    [403, 'This organization has been disabled.', 'suspended'],
    [401, 'OAuth token has expired', undefined],
    [403, 'permission denied', undefined],
    [429, 'rate limited', undefined],
    [504, 'timeout', undefined],
  ] as const) {
    let calls = 0;
    const r = rig(async () => { calls++; return Response.json({ error: { type: 'permission_error', message } }, { status }); });
    const { api, cfg } = apiRig(r);
    const response = await api.handle(new Request('http://sup/accounts/a%40test/usage', { headers: { 'x-api-key': cfg.apiKey } }));
    expect(response.status).toBe(expected ? 409 : 200);
    expect(r.store.get('a@test')!.accountIssue?.kind).toBe(expected);
    if (expected) {
      expect((await response.json() as any).account_issue.kind).toBe(expected);
      await api.handle(new Request('http://sup/accounts/a%40test/usage', { headers: { 'x-api-key': cfg.apiKey } }));
      expect(calls).toBe(1);
      const reopened = new Store(dirs[dirs.length - 1]);
      expect(reopened.get('a@test')!.accountIssue?.kind).toBe('suspended');
    }
  }
});

describe('确认后使用重置卡', () => {
  test('两张可用卡时可明确兑换第二张，不用 next_grant_id 替换所选 campaign', async () => {
    const posts: unknown[] = [];
    const r = rig(async (url, init) => {
      if (url.endsWith('/profile')) return Response.json({ organization: { uuid: 'org-demo' } });
      if (init.method === 'POST') {
        posts.push(JSON.parse(init.body as string));
        return Response.json({ result: 'reset' });
      }
      const p = usablePayload();
      p.cedar_ember.grants.push({ ...p.cedar_ember.grants[0], id: 'second-campaign',
        label: 'Fable launch reset', clears: ['five_hour', 'seven_day_fable'], ends_at: '2026-11-30T00:00:00Z' });
      return Response.json(p);
    });
    const { api, cfg, pm } = apiRig(r);
    const req = (confirmed: boolean) => api.handle(new Request('http://sup/accounts/a%40test/reset-card', {
      method: 'POST', headers: { 'x-api-key': cfg.apiKey, 'content-type': 'application/json' },
      body: JSON.stringify({ confirmed, grant_id: 'second-campaign', request_id: 'selected-second' }),
    }));
    expect((await req(false)).status).toBe(400);
    expect(posts).toHaveLength(0);
    const cards = (await r.read())?.reset_cards;
    expect(cards?.next_grant_id).toBe('private-grant-id');
    expect(cards?.grants[1]).toMatchObject({ id: 'second-campaign', usable_now: true,
      expires_at: Date.parse('2026-11-30T00:00:00Z') / 1000 });
    expect(posts).toHaveLength(0);
    expect(await (await req(true)).json()).toEqual({ result: 'reset' });
    expect(posts).toEqual([{ program: 'cedar_ember', grant_id: 'second-campaign', request_id: 'selected-second' }]);
    expect(pm.view('a@test').state).toBe('stopped');
  });

  test('Fable 卡保留范围和到期时间；兑换后回读上游，其他模型的周用量不被清零', async () => {
    let spent = false;
    const posts: unknown[] = [];
    const r = rig(async (url, init) => {
      if (url.endsWith('/profile')) return Response.json({ organization: { uuid: 'org-demo' } });
      if (init.method === 'POST') {
        posts.push(JSON.parse(init.body as string));
        spent = true;
        return Response.json({ result: 'reset' });
      }
      const p = usablePayload();
      p.five_hour.utilization = spent ? 0 : 90;
      p.seven_day.utilization = spent ? 30 : 80;
      p.cedar_ember.grants[0].label = 'Fable launch reset';
      p.cedar_ember.grants[0].clears = ['five_hour', 'seven_day_fable'];
      p.cedar_ember.grants[0].resets_left = spent ? 0 : 1;
      return Response.json({ ...p, limits: [
        { kind: 'weekly_scoped', percent: spent ? 0 : 100, resets_at: p.seven_day.resets_at,
          scope: { model: { display_name: 'Fable' } }, is_active: !spent },
      ] });
    });
    const before = await r.read();
    expect(before?.reset_cards?.grants[0]).toMatchObject({ label: 'Fable launch reset',
      clears: ['five_hour', 'seven_day_fable'], resets_left: 1 });
    expect((await r.reader.redeem(r.store.get('a@test')!, 'private-grant-id', 'fable-once')).result).toBe('reset');
    const after = await r.read();
    expect(after?.windows.map((w) => [w.label, w.percent_used])).toEqual([
      ['5h', 0], ['7d', 30], ['7d Fable', 0],
    ]);
    expect(after?.reset_cards?.grants[0].resets_left).toBe(0);
    expect(after?.reset_cards?.grants[0].expires_at).toBe(before?.reset_cards?.grants[0].expires_at);
    expect(posts).toEqual([{ program: 'cedar_ember', grant_id: 'private-grant-id', request_id: 'fable-once' }]);
  });

  test('未确认、缺参数或未鉴权都不发送任何上游请求', async () => {
    let calls = 0;
    const r = rig(async () => { calls++; return Response.json(usablePayload()); });
    const { api, cfg } = apiRig(r);
    const req = (body: unknown, key = cfg.apiKey) => api.handle(new Request('http://sup/accounts/a%40test/reset-card', {
      method: 'POST', headers: { 'x-api-key': key, 'content-type': 'application/json' }, body: JSON.stringify(body),
    }));
    expect((await req({ confirmed: false, grant_id: 'private-grant-id', request_id: 'req1' })).status).toBe(400);
    expect((await req({ confirmed: true })).status).toBe(400);
    expect((await req({ confirmed: true, grant_id: 'private-grant-id', request_id: 'req1' }, 'bad')).status).toBe(401);
    expect(calls).toBe(0);
  });

  test('从 profile 获取组织，沿用账号出口，准确提交一次并按 request_id 去重；成功使旧快照失效', async () => {
    const calls: { url: string; init: Parameters<UsageFetch>[1] }[] = [];
    let spent = false;
    const r = rig(async (url, init) => {
      calls.push({ url, init });
      if (url.includes('/usage?')) {
        const p = usablePayload();
        if (spent) p.cedar_ember.grants[0].resets_left = 1;
        return Response.json(p);
      }
      if (url.endsWith('/profile')) return Response.json({ organization: { uuid: 'org-demo' } });
      spent = true;
      return Response.json({ result: 'reset' });
    });
    const { api, cfg, pm } = apiRig(r);
    const body = { confirmed: true, grant_id: 'private-grant-id', request_id: 'req-once' };
    const request = () => api.handle(new Request('http://sup/accounts/a%40test/reset-card', {
      method: 'POST', headers: { 'x-api-key': cfg.apiKey, 'content-type': 'application/json' }, body: JSON.stringify(body),
    }));
    expect(await (await request()).json()).toEqual({ result: 'reset' });
    expect(await (await request()).json()).toEqual({ result: 'reset' });
    const posts = calls.filter((c) => c.init.method === 'POST');
    expect(posts).toHaveLength(1);
    expect(posts[0].url).toBe('https://api.anthropic.com/api/organizations/org-demo/reset_rate_limits');
    expect(JSON.parse(posts[0].init.body as string)).toEqual({ program: 'cedar_ember', grant_id: 'private-grant-id', request_id: 'req-once' });
    expect(posts[0].init.proxy).toEqual({ url: 'http://proxy.test:8888', respectNoProxy: false });
    expect(new Headers(posts[0].init.headers).get('authorization')).toBe('Bearer fake-access');
    expect((await r.read())?.reset_cards?.grants[0].resets_left).toBe(1);
    expect(pm.view('a@test').state).toBe('stopped');
  });

  test('HTTP 200 的 cooldown 不算成功；暂停、过期、未开始、用完、不可用、不符合条件或不存在的卡不会兑换', async () => {
    for (const state of ['cooldown', 'paused', 'expired', 'future', 'spent', 'conditional', 'ineligible', 'missing']) {
      let posts = 0;
      const r = rig(async (url, init) => {
        if (init.method === 'POST') { posts++; return Response.json({ result: 'cooldown' }); }
        if (url.endsWith('/profile')) return Response.json({ organization: { uuid: 'org' } });
        const p = usablePayload();
        if (state === 'paused') p.cedar_ember.grants[0].paused = true;
        if (state === 'expired') p.cedar_ember.grants[0].ends_at = '2026-11-01T00:00:00Z';
        if (state === 'future') p.cedar_ember.grants[0].starts_at = '2026-11-06T00:00:00Z';
        if (state === 'spent') p.cedar_ember.grants[0].resets_left = 0;
        if (state === 'conditional') p.cedar_ember.grants[0].usable_now = false;
        if (state === 'ineligible') p.cedar_ember.eligible = false;
        return Response.json(p);
      });
      const result = await r.reader.redeem(r.store.get('a@test')!, state === 'missing' ? 'other' : 'private-grant-id', 'req1');
      expect(result.result).toBe(state === 'cooldown' ? 'cooldown' : 'ineligible');
      expect(posts).toBe(state === 'cooldown' ? 1 : 0);
    }
  });

  test('投递超时不自动重试；只接受原 request_id 再确认，不消费第二张卡', async () => {
    const posts: any[] = [];
    let disappeared = false;
    const r = rig(async (url, init) => {
      if (url.endsWith('/profile')) return Response.json({ organization: { uuid: 'org' } });
      if (init.method === 'POST') {
        posts.push(JSON.parse(init.body as string));
        if (posts.length === 1) throw new Error('timeout after submission');
        return Response.json({ result: 'reset' });
      }
      const p = usablePayload();
      if (!disappeared) p.cedar_ember.grants.push({ ...p.cedar_ember.grants[0], id: 'second-campaign' });
      return Response.json(p);
    });
    const rec = r.store.get('a@test')!;
    expect(await r.reader.redeem(rec, 'second-campaign', 'original')).toEqual({ result: 'unconfirmed' });
    expect(posts).toHaveLength(1);
    disappeared = true;
    r.setNow(T0 + HOUR + 1);
    expect((await r.read())?.reset_cards?.grants.map((g) => g.id)).toEqual(['private-grant-id']);
    expect(await r.reader.redeem(rec, 'private-grant-id', 'original')).toEqual({ result: 'ineligible' });
    expect(await r.reader.redeem(rec, 'private-grant-id', 'new-id')).toEqual({ result: 'unconfirmed' });
    expect(await r.reader.redeem(rec, 'second-campaign', 'new-id')).toEqual({ result: 'unconfirmed' });
    expect(posts).toHaveLength(1);
    expect(await r.reader.redeem(rec, 'second-campaign', 'original')).toEqual({ result: 'reset' });
    expect(posts).toHaveLength(2);
    expect(posts[0]).toEqual(posts[1]);
    expect(posts[1]).toEqual({ program: 'cedar_ember', grant_id: 'second-campaign', request_id: 'original' });
  });
});
