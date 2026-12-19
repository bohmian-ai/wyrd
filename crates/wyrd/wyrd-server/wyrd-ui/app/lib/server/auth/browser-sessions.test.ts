// @vitest-environment node
import { afterEach, expect, test, vi } from 'vitest';
import { createCookieJar } from '~/server/cookies';
import { loader as tenantLayout } from '~/routes/tenant-layout';
import { loader as account } from '~/routes/tenant-settings-account';
import { action as login } from '~/routes/tenant-login';
import { requestGate, requireApiSession } from '~/server/session';
import type { CookieJar } from '../http';
import { BrowserSessions } from './browser-sessions';

process.env.WYRD_SERVER_URL = 'http://127.0.0.1:8080';

afterEach(() => vi.unstubAllGlobals());

const url = new URL('https://wyrd.example/t/acme');

/** A cookie jar over a map, recording each `set` and `delete` option. */
function jar(initial: Record<string, string> = {}) {
  const values = new Map(Object.entries(initial));
  const options = new Map<string, Record<string, unknown>>();
  const deleted: string[] = [];
  const cookies = {
    get: (name: string) => values.get(name),
    getAll: () => [...values].map(([name, value]) => ({ name, value })),
    set: (name: string, value: string, opts: Record<string, unknown>) => {
      values.set(name, value);
      options.set(name, opts);
    },
    delete: (name: string) => {
      values.delete(name);
      deleted.push(name);
    }
  } as unknown as CookieJar;
  return { cookies, values, options, deleted };
}

/** Stub `fetch` with `answer` and record each request. */
function server(answer: (request: Request) => Response) {
  const requests: Request[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: URL, init: RequestInit) => {
      const request = new Request(input, init);
      requests.push(request);
      return answer(request);
    })
  );
  return requests;
}

const view = {
  tenant: 'acme',
  tenant_id: 't-1',
  tenant_name: 'Acme',
  principal_id: 'p-1',
  principal_kind: 'user',
  username: null,
  credential: 'sso',
  permissions: ['cards:read'],
  expires_at: '2026-10-20T00:00:00Z'
};

test('sign-in relays the server login cookie and returns its provider URL', async () => {
  const requests = server(
    () =>
      new Response(JSON.stringify({ authorization_url: 'https://idp.example/authorize?state=s' }), {
        headers: {
          'set-cookie':
            'wyrd_login=binding; Path=/auth/callback; Max-Age=300; HttpOnly; SameSite=Lax; Secure'
        }
      })
  );
  const browser = jar({ wyrd_session_other: 'never-forwarded' });

  const target = await new BrowserSessions().begin('acme', url, browser.cookies);

  expect(target).toBe('https://idp.example/authorize?state=s');
  expect(requests[0].url).toBe('http://127.0.0.1:8080/auth/browser/login');
  expect(requests[0].headers.get('origin')).toBe('https://wyrd.example');
  expect(requests[0].headers.get('cookie')).toBeNull();
  expect(await requests[0].json()).toEqual({ tenant: 'acme' });
  expect(browser.values.get('wyrd_login')).toBe('binding');
  expect(browser.options.get('wyrd_login')).toMatchObject({
    path: '/auth/callback',
    maxAge: 300,
    httpOnly: true,
    secure: true,
    sameSite: 'lax'
  });
});

test('reading a session forwards only that tenant cookie and the trusted origin', async () => {
  const requests = server(() => Response.json({ sessions: [view] }));
  const browser = jar({ wyrd_session_acme: 'a.1', wyrd_session_other: 'b.2', theme: 'dark' });

  const session = await new BrowserSessions().read('acme', url, browser.cookies);

  expect(session?.context().tenant).toEqual({
    key: 'acme',
    name: 'Acme',
    tenantId: 't-1',
    permissions: ['cards:read']
  });
  expect(requests[0].url).toBe('http://127.0.0.1:8080/auth/browser/session?tenant=acme');
  expect(requests[0].headers.get('cookie')).toBe('wyrd_session_acme=a.1');
  expect(requests[0].headers.get('x-wyrd-access-token')).toBeNull();

  await session!.api('POST', '/cards', { name: 'c' });
  expect(requests[1].url).toBe('http://127.0.0.1:8080/v1/tenants/acme/cards');
  expect(requests[1].headers.get('cookie')).toBe('wyrd_session_acme=a.1');
  expect(requests[1].headers.get('origin')).toBe('https://wyrd.example');
  expect(requests[1].headers.get('x-forwarded-host')).toBe('wyrd.example');
  expect(requests[1].headers.get('x-forwarded-proto')).toBe('https');
});

test('a session the server refuses is cleared; an outage is the upstream problem', async () => {
  server(
    () =>
      new Response(JSON.stringify({ code: 'WYRD_AUTH_401_INVALID_TOKEN' }), {
        status: 401,
        headers: { 'set-cookie': 'wyrd_session_acme=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax' }
      })
  );
  const refused = jar({ wyrd_session_acme: 'dead', wyrd_session_other: 'live' });
  expect(await new BrowserSessions().read('acme', url, refused.cookies)).toBeNull();
  expect(refused.values.has('wyrd_session_acme')).toBe(false);
  expect(refused.values.get('wyrd_session_other')).toBe('live');

  server(() => new Response(null, { status: 503 }));
  const down = jar({ wyrd_session_acme: 'maybe-live' });
  await expect(new BrowserSessions().read('acme', url, down.cookies)).rejects.toMatchObject({
    status: 502
  });
  expect(down.values.get('wyrd_session_acme')).toBe('maybe-live');

  const none = server(() => Response.json({ sessions: [view] }));
  expect(await new BrowserSessions().read('acme', url, jar().cookies)).toBeNull();
  expect(none).toHaveLength(0);
});

test('logout revokes through the server and a failed logout is reported', async () => {
  const requests = server(
    () =>
      new Response(null, {
        status: 204,
        headers: { 'set-cookie': 'wyrd_session_acme=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax' }
      })
  );
  const browser = jar({ wyrd_session_acme: 'a.1', wyrd_session_other: 'b.2' });
  await new BrowserSessions().logout('acme', url, browser.cookies);
  expect(requests[0].url).toBe('http://127.0.0.1:8080/auth/browser/logout');
  expect(requests[0].headers.get('cookie')).toBe('wyrd_session_acme=a.1');
  expect(await requests[0].json()).toEqual({ tenant: 'acme' });
  expect(browser.values.has('wyrd_session_acme')).toBe(false);
  expect(browser.values.get('wyrd_session_other')).toBe('b.2');

  server(() => new Response(null, { status: 503 }));
  const kept = jar({ wyrd_session_acme: 'a.1' });
  await expect(new BrowserSessions().logout('acme', url, kept.cookies)).rejects.toMatchObject({
    status: 502
  });
});

test('an unreachable server is the upstream problem and tenant keys are validated', async () => {
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => {
      throw new TypeError('fetch failed');
    })
  );
  await expect(new BrowserSessions().begin('acme', url, jar().cookies)).rejects.toMatchObject({
    status: 502
  });
  await expect(new BrowserSessions().begin('Bad!', url, jar().cookies)).rejects.toMatchObject({
    status: 404
  });
});

test('metadata requires current live enumeration', async () => {
  const beta = { ...view, tenant: 'beta', tenant_id: 't-2', tenant_name: 'Beta', principal_id: 'p-2' };
  const selected = async (browser: ReturnType<typeof jar>) => {
    server(() => Response.json({ sessions: [view] }));
    return (await new BrowserSessions().read('acme', url, browser.cookies))!;
  };

  const live = jar({ wyrd_session_acme: 'a.1', wyrd_session_beta: 'b.2', theme: 'dark' });
  const session = await selected(live);
  const current = { ...view, principal_id: 'p-1', username: 'development', expires_at: '2026-10-21T00:00:00Z' };
  const requests = server(() => Response.json({ sessions: [beta, current] }));
  expect(await new BrowserSessions().metadata(session, url, live.cookies)).toEqual({
    subject: { id: 'p-1', name: 'development' },
    expiresAt: Date.parse('2026-10-21T00:00:00Z'),
    tenants: [
      { key: 'acme', name: 'Acme' },
      { key: 'beta', name: 'Beta' }
    ]
  });
  expect(requests[0].headers.get('cookie')).toBe('wyrd_session_acme=a.1; wyrd_session_beta=b.2');

  const down = jar({ wyrd_session_acme: 'a.1', wyrd_session_beta: 'b.2' });
  const before = await selected(down);
  server(
    () =>
      new Response(JSON.stringify({ code: 'WYRD_SPEC_503_SERVICE_UNAVAILABLE' }), { status: 503 })
  );
  await expect(new BrowserSessions().metadata(before, url, down.cookies)).rejects.toMatchObject({
    status: 502
  });
  expect(down.values.get('wyrd_session_acme')).toBe('a.1');
  expect(down.values.get('wyrd_session_beta')).toBe('b.2');

  const dead = jar({ wyrd_session_acme: 'a.1' });
  const revoked = await selected(dead);
  server(
    () =>
      new Response(JSON.stringify({ code: 'WYRD_AUTH_401_UNAUTHENTICATED' }), {
        status: 401,
        headers: { 'set-cookie': 'wyrd_session_acme=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax' }
      })
  );
  await expect(new BrowserSessions().metadata(revoked, url, dead.cookies)).rejects.toMatchObject({
    status: 401
  });
  expect(dead.values.has('wyrd_session_acme')).toBe(false);

  const sibling = jar({ wyrd_session_acme: 'a.1', wyrd_session_beta: 'b.2' });
  const gone = await selected(sibling);
  server(
    () =>
      new Response(JSON.stringify({ sessions: [beta] }), {
        headers: { 'set-cookie': 'wyrd_session_acme=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax' }
      })
  );
  await expect(new BrowserSessions().metadata(gone, url, sibling.cookies)).rejects.toMatchObject({
    status: 401
  });
  expect(sibling.values.has('wyrd_session_acme')).toBe(false);
  expect(sibling.values.get('wyrd_session_beta')).toBe('b.2');
});

/** Run `loaders` as one request through the root `requestGate`, answering what they return or throw as a Response. */
function through(request: Request, ...loaders: Array<(args: never) => Promise<unknown>>) {
  const args = { params: { tenantKey: 'acme' }, request } as never;
  const next = async () => {
    try {
      return Response.json(await Promise.all(loaders.map((loader) => loader(args))));
    } catch (thrown) {
      if (thrown instanceof Response) return thrown;
      throw thrown;
    }
  };
  return requestGate({ request, params: {}, context: {} as never, unstable_pattern: '' } as never, next) as Promise<Response>;
}

/** Each upstream read's path and query. */
const paths = (requests: Request[]) => requests.map((request) => new URL(request.url).pathname + new URL(request.url).search);

test('one Account document reads the selected session once and the profile once, and the shell shows the person', async () => {
  const profile = { display_name: 'Ada Reyes', username: null, email: 'ada@acme.test', authentication: 'sso', principal_id: 'p-1', permissions: [] };
  const requests = server((request) => {
    const { pathname } = new URL(request.url);
    if (pathname === '/v1/tenants/acme/principals/me') return Response.json(profile);
    if (pathname.startsWith('/v1/tenants/acme/principals/')) return Response.json({ items: [], next_cursor: null });
    if (pathname === '/auth/browser/methods') return Response.json({ email_discovery: false });
    return Response.json({ sessions: [view] });
  });

  const response = await through(new Request('https://wyrd.example/t/acme/settings/account', { headers: { cookie: 'wyrd_session_acme=a.1' } }), tenantLayout, account);
  const [shell, page] = (await response.json()) as [{ me: unknown }, { profile: { display_name: string } }];

  expect(shell.me).toEqual({ name: 'Ada Reyes', detail: 'ada@acme.test' });
  expect(page.profile.display_name).toBe('Ada Reyes');
  const read = paths(requests);
  expect(read.filter((path) => path === '/auth/browser/session?tenant=acme')).toHaveLength(1);
  expect(read.filter((path) => path === '/v1/tenants/acme/principals/me')).toHaveLength(1);
  // Account's enumeration of every signed-in workspace stays its own read.
  expect(read.filter((path) => path === '/auth/browser/session')).toHaveLength(1);

  // A later request checks the session again.
  await through(new Request('https://wyrd.example/t/acme', { headers: { cookie: 'wyrd_session_acme=a.1' } }), tenantLayout);
  expect(paths(requests).filter((path) => path === '/auth/browser/session?tenant=acme')).toHaveLength(2);
});

test('a refused profile read falls back to the workspace label in the shell', async () => {
  server((request) =>
    new URL(request.url).pathname === '/v1/tenants/acme/principals/me'
      ? Response.json({ status: 403, code: 'WYRD_AUTH_403_DENIED', title: 'Denied' }, { status: 403 })
      : Response.json({ sessions: [view] })
  );
  const response = await through(new Request(url, { headers: { cookie: 'wyrd_session_acme=a.1' } }), tenantLayout);
  expect(((await response.json()) as [{ me: unknown }])[0].me).toEqual({ name: 'Acme', detail: 'acme' });
});

test('a dead session is cleared on the sign-in redirect and the resource refusal, and a live sibling cookie is kept', async () => {
  server(() => Response.json({ title: 'Expired' }, { status: 401 }));
  const cookie = 'wyrd_session_acme=dead; wyrd_session_beta=live';

  const page = await through(new Request(url, { headers: { cookie } }), tenantLayout);
  expect([page.status, page.headers.get('location')]).toEqual([302, '/t/acme/login']);
  expect(page.headers.getSetCookie()).toEqual(['wyrd_session_acme=; Path=/; Max-Age=0']);

  const resource = await through(new Request(`${url}/observe/support`, { headers: { cookie } }), (args: { request: Request }) => requireApiSession('acme', args.request));
  expect(resource.status).toBe(401);
  expect(resource.headers.getSetCookie()).toEqual(['wyrd_session_acme=; Path=/; Max-Age=0']);
});

test('Account enumeration relays the clear Rust answers for a dead sibling session', async () => {
  server((request) => {
    const { pathname, search } = new URL(request.url);
    if (pathname === '/auth/browser/session' && !search)
      return Response.json({ sessions: [view] }, { headers: { 'set-cookie': 'wyrd_session_beta=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax' } });
    if (pathname === '/auth/browser/session') return Response.json({ sessions: [view] });
    if (pathname === '/auth/browser/methods') return Response.json({ email_discovery: false });
    if (pathname === '/v1/tenants/acme/principals/me') return Response.json({ display_name: 'Ada', email: null, authentication: 'sso' });
    return Response.json({ items: [], next_cursor: null });
  });
  const response = await through(
    new Request('https://wyrd.example/t/acme/settings/account', { headers: { cookie: 'wyrd_session_acme=a.1; wyrd_session_beta=dead' } }),
    account
  );
  expect(response.status).toBe(200);
  expect(response.headers.getSetCookie()).toEqual(['wyrd_session_beta=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax']);
});

test('a throttled password sign-in keeps its refusal and when to retry, and sets no cookie', async () => {
  const refusal = {
    type: 'https://wyrd.dev/problems/WYRD_AUTH_429_PASSWORD_ATTEMPTS',
    title: 'Too many password attempts',
    status: 429,
    detail: 'backend diagnostic 198.51.100.7',
    code: 'WYRD_AUTH_429_PASSWORD_ATTEMPTS',
    details: { retry_after_seconds: 840, source: '198.51.100.7' },
    remediation: 'Wait.'
  };
  server(
    () =>
      new Response(JSON.stringify(refusal), {
        status: 429,
        headers: { 'content-type': 'application/problem+json', 'retry-after': '840' }
      })
  );
  const form = new FormData();
  form.set('intent', 'password');
  form.set('username', 'ada');
  form.set('password', 'wrong');

  const result = (await login({
    params: { tenantKey: 'acme' },
    request: new Request(`${url}/login`, { method: 'POST', headers: { origin: url.origin }, body: form })
  } as never)) as unknown as { init: ResponseInit; data: { problem: Record<string, unknown> } };

  const headers = new Headers(result.init.headers);
  expect(result.init.status).toBe(429);
  expect(result.data.problem.code).toBe('WYRD_AUTH_429_PASSWORD_ATTEMPTS');
  expect(result.data.problem.details).toEqual({ retry_after_seconds: 840 });
  expect(headers.get('retry-after')).toBe('840');
  expect(JSON.stringify(result.data)).not.toContain('198.51.100.7');
  expect(headers.has('set-cookie')).toBe(false);
});

test('duplicate workspace cookies are preserved through the jar and forwarded to Rust without clearing on 400', async () => {
  const duplicateRequest = new Request(url, {
    headers: { cookie: 'wyrd_session_acme=a.1; wyrd_session_other=b.1; wyrd_session_acme=a.2' }
  });
  const requestJar = createCookieJar(duplicateRequest);
  expect(requestJar.cookies.getAll()).toEqual([
    { name: 'wyrd_session_acme', value: 'a.1' },
    { name: 'wyrd_session_other', value: 'b.1' },
    { name: 'wyrd_session_acme', value: 'a.2' }
  ]);

  const ambiguous = () =>
    new Response(
      JSON.stringify({
        code: 'WYRD_SPEC_400_VALIDATION',
        title: 'Invalid request',
        status: 400,
        details: { reason: 'browser_session_ambiguous' }
      }),
      { status: 400, headers: { 'content-type': 'application/problem+json' } }
    );
  const requests = server(ambiguous);
  const sessions = new BrowserSessions();

  await expect(sessions.read('acme', url, requestJar.cookies)).rejects.toMatchObject({ status: 400 });
  expect(requests[0].headers.get('cookie')).toBe('wyrd_session_acme=a.1; wyrd_session_acme=a.2');
  expect(requestJar.cookies.getAll()).toHaveLength(3);

  await expect(sessions.logout('acme', url, requestJar.cookies)).rejects.toMatchObject({ status: 400 });
  expect(requests[1].headers.get('cookie')).toBe('wyrd_session_acme=a.1; wyrd_session_acme=a.2');

  await expect(sessions.changePassword('acme', 'old-password-123', 'new-password-456', url, requestJar.cookies)).rejects.toMatchObject({ status: 400 });
  expect(requests[2].headers.get('cookie')).toBe('wyrd_session_acme=a.1; wyrd_session_acme=a.2');

  // Unrelated cookies stay filtered out and deleting a name removes every duplicate.
  requestJar.cookies.delete('wyrd_session_acme', { path: '/' });
  expect(requestJar.cookies.getAll()).toEqual([{ name: 'wyrd_session_other', value: 'b.1' }]);
});
