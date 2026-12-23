/**
 * Multi-replica production authentication journeys against two real Rust
 * `wyrd-server` replicas sharing one PostgreSQL database, Keycloak, and Dex
 * behind one stable public origin. Zero Node BFF is started.
 *
 * `identity_ui_e2e.rs` (`production_ui_journey`) boots the two Rust replicas
 * (configured with the same `WYRD_PUBLIC_URL`), configures Keycloak and Dex,
 * and launches this file via the shared Vitest launcher.
 */
import { createServer, request as httpRequest, type Server } from 'node:http';
import { chromium, type Browser as Chromium, type Page } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { createHumanUser } from './support/browser';

type Journey = {
  origin: string;
  /** Two real Rust `wyrd-server` replicas sharing one Postgres and `WYRD_PUBLIC_URL`. */
  servers: [string, string];
  ssoTenant: string;
  apiKeyTenant: string;
  ssoAdminKey: string;
  offAdminKey: string;
  offReaderKey: string;
  switchTenants: { keycloak: string; second: string; peer: string };
  /** Each provider's login form fields: Keycloak's admin and reader, and Dex's user. */
  users: Record<'admin' | 'reader' | 'dex', Record<string, string>>;
};

const journey = JSON.parse(process.env.WYRD_UI_JOURNEY ?? 'null') as Journey | null;
if (!journey?.origin || !journey?.servers || journey.servers.length < 2) {
  throw new Error('WYRD_UI_JOURNEY fixture missing required multi-replica Rust server metadata');
}

const keycloakIssuer = process.env.WYRD_KEYCLOAK_ISSUER ?? 'http://localhost:8180/realms/wyrd-test';
const dexIssuer = process.env.WYRD_DEX_ISSUER ?? 'http://localhost:5556';
const jwt = /eyJ[\w-]+\.[\w-]+\./;
const sessionCookie = (tenant: string) => `wyrd_session_${tenant}`;
const journeyTimeout = 60_000;
const LOCAL_PASSWORD = 'production-auth-local-password-1';

let chrome: Chromium;
/**
 * Test-only HTTP transport forwarder bound on `journey.origin` that forwards
 * real Chromium requests byte-for-byte to whichever Rust replica (`0` or `1`)
 * the test selects, without rendering pages or interpreting session state.
 */
let forwarder: Server | undefined;
let activeReplica: 0 | 1 = 0;
const routedReplicaLog: Array<{ replica: 0 | 1; method: string; path: string; status: number }> = [];

async function startOriginForwarder(): Promise<Server> {
  const listenUrl = new URL(journey!.origin);
  const targets = journey!.servers.map((raw) => new URL(raw));
  const server = createServer((req, res) => {
    const replica = activeReplica;
    const target = targets[replica];
    const reqPath = req.url ?? '/';
    const upstream = httpRequest(
      {
        hostname: target.hostname,
        port: Number(target.port),
        method: req.method,
        path: reqPath,
        headers: { ...req.headers, host: listenUrl.host },
      },
      (upRes) => {
        routedReplicaLog.push({
          replica,
          method: req.method ?? 'GET',
          path: reqPath,
          status: upRes.statusCode ?? 0,
        });
        res.writeHead(upRes.statusCode ?? 502, upRes.headers);
        upRes.pipe(res);
      },
    );
    upstream.on('error', (err) => {
      res.writeHead(502, { 'content-type': 'text/plain' });
      res.end(String(err));
    });
    req.pipe(upstream);
  });
  await new Promise<void>((resolve, reject) => {
    server.once('error', reject);
    server.listen(Number(listenUrl.port), '127.0.0.1', () => resolve());
  });
  return server;
}

/** Complete an IdP login form currently rendered in Chromium (Keycloak or Dex). */
async function submitProviderFormInBrowser(page: Page, user: Record<string, string>): Promise<void> {
  await page.waitForURL((url) => url.origin !== new URL(journey!.origin).origin);
  const usernameValue = user.username ?? user.login;
  await page.locator('input[name="username"], input[name="login"]').first().fill(usernameValue);
  await page.locator('input[name="password"]').first().fill(user.password);
  await page.locator('button[type="submit"], input[type="submit"]').first().click();
}

beforeAll(async () => {
  forwarder = await startOriginForwarder();
  chrome = await chromium.launch();
});
afterAll(async () => {
  await chrome?.close();
  if (forwarder) {
    await new Promise<void>((resolve) => forwarder!.close(() => resolve()));
  }
});

/** Forged forwarded headers that Rust must ignore because `WYRD_PUBLIC_URL` owns the origin. */
const hostileForwarding = { 'x-forwarded-proto': 'https', 'x-forwarded-host': 'evil.test' };

/**
 * Direct HTTP browser jar routed explicitly across Rust replica 0 or 1 while
 * presenting the shared `WYRD_PUBLIC_URL` origin, plus real Chromium rendering
 * routed to a chosen Rust replica. Records every replica handled for assertions.
 */
class DirectBrowser {
  readonly cookies = new Map<string, string>();
  readonly seen: string[] = [];
  readonly replicaLog: Array<{ replica: 0 | 1; method: string; path: string; status: number }> = [];

  async go(
    replica: 0 | 1,
    path: string,
    options: { method?: 'GET' | 'POST' | 'DELETE'; json?: unknown; origin?: string } = {},
  ): Promise<Response> {
    const method = options.method ?? (options.json !== undefined ? 'POST' : 'GET');
    const headers = new Headers({ accept: 'application/json, text/html', ...hostileForwarding });
    if (this.cookies.size) {
      headers.set('cookie', [...this.cookies].map(([k, v]) => `${k}=${v}`).join('; '));
    }
    if (method !== 'GET') {
      headers.set('origin', options.origin ?? journey!.origin);
      if (options.json !== undefined) {
        headers.set('content-type', 'application/json');
      }
    }
    const response = await fetch(journey!.servers[replica] + path, {
      method,
      headers,
      body: options.json === undefined ? undefined : JSON.stringify(options.json),
      redirect: 'manual',
    });
    this.replicaLog.push({ replica, method, path, status: response.status });
    for (const raw of response.headers.getSetCookie()) {
      this.seen.push(raw);
      const [pair] = raw.split(';');
      const name = pair.slice(0, pair.indexOf('='));
      const value = pair.slice(pair.indexOf('=') + 1);
      if (!value || /max-age=0/i.test(raw)) this.cookies.delete(name);
      else this.cookies.set(name, value);
    }
    this.seen.push(response.headers.get('location') ?? '');
    return response;
  }

  setCookie(name: string): string {
    const raw = this.seen.findLast((value) => value.startsWith(`${name}=`) && !/max-age=0/i.test(value));
    expect(raw, `${name} was set`).toBeDefined();
    return raw!;
  }

  /**
   * Open `path` in real Chromium under `journey.origin`, forwarding every
   * request to the chosen Rust `replica` without altering cookies or bodies.
   */
  async render(replica: 0 | 1, path: string): Promise<{ page: Page; close: () => Promise<void> }> {
    const target = new URL(journey!.servers[replica]);
    const context = await chrome.newContext();
    await context.route(`${journey!.origin}/**`, async (route) => {
      const url = new URL(route.request().url());
      await route.fulfill({ response: await route.fetch({ url: target.origin + url.pathname + url.search }) });
    });
    const sessions = [...this.cookies].filter(([name]) => name.startsWith('wyrd_session_'));
    if (sessions.length) {
      await context.addCookies(
        sessions.map(([name, value]) => ({
          name,
          value,
          url: journey!.origin,
          httpOnly: true,
          sameSite: 'Lax' as const,
        })),
      );
    }
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
    await page.goto(journey!.origin + path, { waitUntil: 'networkidle' });
    return { page, close: () => context.close() };
  }
}

function expectSafeCookie(raw: string, path = '/'): void {
  expect(raw).toMatch(/;\s*HttpOnly/i);
  expect(raw).not.toMatch(/;\s*Secure/i);
  expect(raw).toMatch(/;\s*SameSite=Lax/i);
  expect(raw).toMatch(new RegExp(`;\\s*Path=${path.replaceAll('/', '\\/')}(;|$)`, 'i'));
  expect(raw).not.toMatch(/;\s*Domain=/i);
}

function expectOpaque(value: string): void {
  expect(value).toMatch(/^[\w.~-]{32,}$/);
  expect(value).not.toMatch(jwt);
  expect(value).not.toContain('wyrd_');
}

function expectCleared(response: Response, tenant: string): void {
  const clears = response.headers.getSetCookie().filter((raw) => raw.startsWith(`${sessionCookie(tenant)}=`));
  expect(clears.length, `${response.url} clears ${sessionCookie(tenant)}`).toBeGreaterThan(0);
  for (const raw of clears) {
    expect(raw).toMatch(new RegExp(`^${sessionCookie(tenant)}=;`));
    expect(raw).toMatch(/;\s*Max-Age=0/i);
    expect(raw).toMatch(/;\s*Path=\/(;|$)/i);
  }
}

function expectKept(response: Response, tenant: string): void {
  expect(response.headers.getSetCookie().filter((raw) => raw.startsWith(`${sessionCookie(tenant)}=`))).toEqual([]);
}

async function providerLogin(authorization: string, user: Record<string, string>) {
  const jar = new Map<string, string>();
  const keep = (response: Response) => {
    for (const raw of response.headers.getSetCookie()) {
      const [pair] = raw.split(';');
      jar.set(pair.slice(0, pair.indexOf('=')), pair.slice(pair.indexOf('=') + 1));
    }
  };
  const cookie = () => [...jar].map(([k, v]) => `${k}=${v}`).join('; ');
  let url = authorization;
  let response = await fetch(url, { redirect: 'manual' });
  keep(response);
  while (response.status >= 300 && response.status < 400) {
    url = new URL(response.headers.get('location')!, url).toString();
    response = await fetch(url, { redirect: 'manual', headers: { cookie: cookie() } });
    keep(response);
  }
  const action = /action="([^"]+)"/.exec(await response.text())?.[1];
  expect(action, 'the provider renders its login form').toBeDefined();
  url = new URL(action!.replaceAll('&amp;', '&'), url).toString();
  response = await fetch(url, {
    method: 'POST',
    redirect: 'manual',
    headers: { cookie: cookie(), 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams(user),
  });
  for (;;) {
    keep(response);
    expect([302, 303], 'the provider accepts the credentials').toContain(response.status);
    url = new URL(response.headers.get('location')!, url).toString();
    if (url.startsWith(`${journey!.origin}/`)) return url;
    response = await fetch(url, { redirect: 'manual', headers: { cookie: cookie() } });
  }
}

async function beginSso(
  browser: DirectBrowser,
  replica: 0 | 1,
  tenant = journey!.ssoTenant,
  issuer = keycloakIssuer,
): Promise<string> {
  const methods = await browser.go(replica, `/auth/browser/methods?tenant=${encodeURIComponent(tenant)}`);
  expect(methods.status).toBe(200);
  expect(((await methods.json()) as { company_sso: boolean }).company_sso).toBe(true);

  const begun = await browser.go(replica, '/auth/browser/login', { json: { tenant } });
  expect(begun.status, await begun.clone().text()).toBe(200);
  expectSafeCookie(browser.setCookie('wyrd_login'), '/auth/callback');
  expect(browser.setCookie('wyrd_login')).toMatch(/;\s*Max-Age=300/i);
  expectOpaque(browser.cookies.get('wyrd_login')!);
  const { authorization_url: authorization } = (await begun.json()) as { authorization_url: string };
  expect(authorization.startsWith(issuer)).toBe(true);
  const query = new URL(authorization).searchParams;
  expect(query.get('redirect_uri')).toBe(`${journey!.origin}/auth/callback`);
  expect(query.get('code_challenge_method')).toBe('S256');
  expect(query.get('state')).toBeTruthy();
  return authorization;
}

async function providerReturn(authorization: string, user: Record<string, string>): Promise<string> {
  const callback = new URL(await providerLogin(authorization, user));
  expect(callback.origin + callback.pathname).toBe(`${journey!.origin}/auth/callback`);
  return callback.pathname + callback.search;
}

async function finishSso(browser: DirectBrowser, returned: string, replica: 0 | 1, tenant: string) {
  const done = await browser.go(replica, returned);
  expect(done.status, await done.clone().text()).toBe(303);
  expect(done.headers.get('location')).toBe(`/t/${tenant}`);
  expect(browser.cookies.has('wyrd_login')).toBe(false);
  const session = browser.cookies.get(sessionCookie(tenant))!;
  expectSafeCookie(browser.setCookie(sessionCookie(tenant)));
  expect(browser.setCookie(sessionCookie(tenant))).toMatch(/;\s*Max-Age=43200/i);
  expectOpaque(session);
  return session;
}

async function ssoLogin(
  browser: DirectBrowser,
  user: Record<string, string>,
  start: 0 | 1,
  finish: 0 | 1,
  tenant = journey!.ssoTenant,
  issuer = keycloakIssuer,
): Promise<string> {
  const returned = await providerReturn(await beginSso(browser, start, tenant, issuer), user);
  return finishSso(browser, returned, finish, tenant);
}

async function expectLoginFailed(browser: DirectBrowser, returned: string, tenant: string) {
  const failed = await browser.go(1, returned);
  expect(failed.status, await failed.clone().text()).toBe(303);
  expect(failed.headers.get('location')).toBe(`/t/${tenant}/login?login=failed`);
  expect(browser.cookies.has('wyrd_login')).toBe(false);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);
}

async function expectInvalidState(browser: DirectBrowser, returned: string, replica: 0 | 1 = 0) {
  const sessions = new Map(browser.cookies);
  const refused = await browser.go(replica, returned);
  expect(refused.status).toBe(400);
  expect(((await refused.json()) as { code: string }).code).toBe('WYRD_AUTH_400_INVALID_STATE');
  expect(refused.headers.getSetCookie()).toEqual([]);
  expect(browser.cookies).toEqual(sessions);
}

async function expectMixedCallbackRefused(
  browser: DirectBrowser,
  returned: string,
  state: string,
  tenant: string,
) {
  const query = new URL(returned, journey!.origin).searchParams;
  query.set('state', state);
  await expectLoginFailed(browser, `/auth/callback?${query}`, tenant);
}

async function exchangeKey(apiKey: string): Promise<{ access_token: string; tenant: string }> {
  const token = await fetch(`${journey!.servers[1]}/auth/token`, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: apiKey,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
    }),
  });
  expect(token.status).toBe(200);
  return (await token.json()) as { access_token: string; tenant: string };
}

async function asKey(apiKey: string, method: string, path: string): Promise<Response> {
  const { access_token, tenant } = await exchangeKey(apiKey);
  return fetch(`${journey!.servers[1]}/v1/tenants/${encodeURIComponent(tenant)}${path}`, {
    method,
    headers: { 'x-wyrd-access-token': `Bearer ${access_token}` },
  });
}

async function expectBrowserKeyLoginRefused(tenant: string, apiKey: string): Promise<void> {
  const direct = await fetch(`${journey!.servers[0]}/auth/browser/api-key`, {
    method: 'POST',
    headers: { origin: journey!.origin, 'content-type': 'application/json' },
    body: JSON.stringify({ tenant, api_key: apiKey }),
  });
  expect([404, 405]).toContain(direct.status);
  expect(direct.headers.getSetCookie().some((header) => header.includes('wyrd_session_'))).toBe(false);
}

async function expectSessionEnded(browser: DirectBrowser, replica: 0 | 1, tenant: string) {
  const check = await browser.go(replica, `/auth/browser/session?tenant=${encodeURIComponent(tenant)}`);
  expect(check.status).toBe(401);
  expectCleared(check, tenant);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);
}

async function expectNoSecrets(browser: DirectBrowser, tenant: string, session: string) {
  for (const path of [
    `/auth/browser/session?tenant=${encodeURIComponent(tenant)}`,
    `/v1/tenants/${encodeURIComponent(tenant)}/principals/me`,
  ]) {
    for (const replica of [0, 1] as const) {
      const response = await browser.go(replica, path);
      expect([200, 403], path).toContain(response.status);
      const body = await response.text();
      expect(body).not.toContain(session);
      expect(body).not.toMatch(jwt);
    }
  }
  for (const value of browser.seen.filter((seen) => !seen.startsWith('wyrd_'))) {
    expect(value).not.toContain(session);
    expect(value).not.toMatch(jwt);
  }
}

test('production SSO crosses replicas', async () => {
  const sso = journey.ssoTenant;

  // Missing or forged login bindings and retired `/login/callback` are refused without setting a session.
  const alice = new DirectBrowser();
  expect((await alice.go(0, `/auth/browser/session?tenant=${sso}`)).status).toBe(401);
  for (const login of [undefined, 'f'.repeat(64)]) {
    if (login) alice.cookies.set('wyrd_login', login);
    await expectInvalidState(alice, '/auth/callback?code=c&state=s', 1);
    expect(alice.cookies.has(sessionCookie(sso))).toBe(false);
  }
  alice.cookies.delete('wyrd_login');
  const retired = await alice.go(0, '/login/callback?code=c&state=s');
  expect(retired.status).toBe(404);
  expect(alice.cookies.has(sessionCookie(sso))).toBe(false);

  // Two logins in one browser: mismatched binding fails and spends the second login so replay fails too.
  await beginSso(alice, 0);
  const firstLogin = alice.cookies.get('wyrd_login')!;
  const stolen = await providerReturn(await beginSso(alice, 1), journey.users.admin);
  const secondLogin = alice.cookies.get('wyrd_login')!;
  alice.cookies.set('wyrd_login', firstLogin);
  await expectLoginFailed(alice, stolen, sso);
  alice.cookies.set('wyrd_login', secondLogin);
  await expectInvalidState(alice, stolen);
  alice.cookies.delete('wyrd_login');

  // Begun at replica 1, completed at replica 0; return is one-use even with its binding.
  const returned = await providerReturn(await beginSso(alice, 1), journey.users.admin);
  const binding = alice.cookies.get('wyrd_login')!;
  const session = await finishSso(alice, returned, 0, sso);
  const replay = new DirectBrowser();
  replay.cookies.set('wyrd_login', binding);
  await expectInvalidState(replay, returned, 1);
  expect(replay.cookies.has(sessionCookie(sso))).toBe(false);

  // Verify both Rust replicas handled requests and serve the embedded SPA + session cleanly.
  const both = await Promise.all([
    alice.go(0, `/auth/browser/session?tenant=${sso}`),
    alice.go(1, `/auth/browser/session?tenant=${sso}`),
  ]);
  expect(both.map((r) => r.status)).toEqual([200, 200]);
  expect(alice.replicaLog.some((e) => e.replica === 0)).toBe(true);
  expect(alice.replicaLog.some((e) => e.replica === 1)).toBe(true);
  await expectNoSecrets(alice, sso, session);

  // Real Chromium SSO across two live Rust replicas behind the stable `journey.origin` forwarder:
  // start login on replica 0, complete `/auth/callback` on replica 1, read Account on replica 0, and
  // sign out on replica 1 without any cookie injection.
  routedReplicaLog.length = 0;
  const realCtx = await chrome.newContext();
  const realPage = await realCtx.newPage();
  realPage.setDefaultTimeout(15_000);
  try {
    activeReplica = 0;
    await realPage.goto(`${journey.origin}/t/${sso}/login`);
    await realPage.getByRole('button', { name: 'Sign in with SSO', exact: true }).click();
    await realPage.waitForURL((url) => url.origin !== new URL(journey.origin).origin);
    // Switch the transport forwarder to replica 1 before the provider redirects back to /auth/callback.
    activeReplica = 1;
    await realPage.locator('input[name="username"], input[name="login"]').first().fill(journey.users.admin.username);
    await realPage.locator('input[name="password"]').first().fill(journey.users.admin.password);
    await realPage.locator('button[type="submit"], input[type="submit"]').first().click();
    await realPage.waitForURL(`${journey.origin}/t/${sso}`);

    // Read Account on replica 0 using the session minted on replica 1.
    // Capture Chromium's actual session cookie value (distinct from DirectBrowser's `session`)
    // and assert the rendered DOM never discloses Chromium's own session secret.
    activeReplica = 0;
    await realPage.goto(`${journey.origin}/t/${sso}/settings/account`);
    await expect.poll(() => realPage.getByTestId('profile').textContent()).toContain('Single sign-on');
    const chromiumCookie = (await realCtx.cookies(journey.origin)).find((c) => c.name === sessionCookie(sso))?.value;
    expect(chromiumCookie, 'Chromium must hold its own SSO session cookie').toBeTruthy();
    expect(chromiumCookie).not.toBe(session);
    const renderedHtml = await realPage.content();
    expect(renderedHtml).not.toContain(chromiumCookie!);
    expect(renderedHtml).not.toContain(session);

    // Sign out via the UI on replica 1 and verify session ended across replicas.
    activeReplica = 1;
    await realPage.getByRole('region', { name: 'Session' }).getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect.poll(() => new URL(realPage.url()).pathname).toBe(`/t/${sso}/login`);

    expect(
      routedReplicaLog.some((e) => e.replica === 0 && e.method === 'POST' && e.path === '/auth/browser/login'),
    ).toBe(true);
    expect(
      routedReplicaLog.some((e) => e.replica === 1 && e.method === 'GET' && e.path.startsWith('/auth/callback?')),
    ).toBe(true);
    expect(
      routedReplicaLog.some((e) => e.replica === 0 && e.method === 'GET' && e.path === `/v1/tenants/${sso}/principals/me`),
    ).toBe(true);
    expect(
      routedReplicaLog.some((e) => e.replica === 1 && e.method === 'POST' && e.path === '/auth/browser/logout'),
    ).toBe(true);
  } finally {
    await realCtx.close();
  }

  // Forged, old-credential, and cross-tenant cookies are refused and cleared.
  const oldCredential = encodeURIComponent(
    JSON.stringify({ tenant: sso, kind: 'refresh', credential: 'wyrd_rt_old' }),
  );
  for (const forgedValue of ['b'.repeat(64), oldCredential]) {
    const forged = new DirectBrowser();
    forged.cookies.set(sessionCookie(sso), forgedValue);
    await expectSessionEnded(forged, 1, sso);
  }
  const crossed = new DirectBrowser();
  crossed.cookies.set(sessionCookie(journey.apiKeyTenant), session);
  await expectSessionEnded(crossed, 0, journey.apiKeyTenant);

  // Cross-site mutation is refused with 403 WYRD_AUTH_403_ORIGIN_REFUSED before session mutation.
  const crossSite = await alice.go(1, '/auth/browser/logout', {
    json: { tenant: sso },
    origin: 'http://evil.test',
  });
  expect(crossSite.status).toBe(403);
  expect(((await crossSite.json()) as { code: string }).code).toBe('WYRD_AUTH_403_ORIGIN_REFUSED');
  expect(crossSite.headers.getSetCookie()).toEqual([]);

  // Browser API-key login is refused.
  await expectBrowserKeyLoginRefused(sso, journey.ssoAdminKey);

  // Logout kills only that login on both replicas while leaving a second login intact.
  const first = new DirectBrowser();
  const firstSession = await ssoLogin(first, journey.users.admin, 0, 1);
  const second = new DirectBrowser();
  await ssoLogin(second, journey.users.admin, 1, 0);
  const loggedOut = await first.go(1, '/auth/browser/logout', { json: { tenant: sso } });
  expect(loggedOut.status).toBe(204);
  expectCleared(loggedOut, sso);
  expect(first.cookies.has(sessionCookie(sso))).toBe(false);
  for (const replica of [0, 1] as const) {
    first.cookies.set(sessionCookie(sso), firstSession);
    await expectSessionEnded(first, replica, sso);
  }
  expect((await second.go(1, `/auth/browser/session?tenant=${sso}`)).status).toBe(200);
  expect((await second.go(0, `/auth/browser/session?tenant=${sso}`)).status).toBe(200);
}, journeyTimeout + 30_000);

test('OIDC-off credential UI', async () => {
  const tenant = journey.apiKeyTenant;
  const browser = new DirectBrowser();

  // Embedded SPA login page offers neither SSO nor browser API-key login when no provider is active.
  const { page, close } = await browser.render(0, `/t/${tenant}/login`);
  try {
    await page.getByLabel('Username').waitFor();
    expect(await page.getByRole('button', { name: 'Sign in with SSO' }).count()).toBe(0);
    expect(await page.locator('input[name="apiKey"]').count()).toBe(0);
  } finally {
    await close();
  }

  // Without an active connection, Rust refuses SSO login start without setting wyrd_login.
  const denied = await browser.go(0, '/auth/browser/login', { json: { tenant } });
  expect(denied.status).toBe(401);
  expect(browser.cookies.has('wyrd_login')).toBe(false);

  // Browser API-key login is refused for invalid, reader, and cross-tenant keys alike.
  await expectBrowserKeyLoginRefused(tenant, 'wyrd_not_a_key');
  await expectBrowserKeyLoginRefused(tenant, journey.offReaderKey);
  await expectBrowserKeyLoginRefused(tenant, journey.ssoAdminKey);

  // Foreign-origin password POST is refused with 403 before authentication.
  const crossSite = await browser.go(0, '/auth/browser/password/login', {
    json: { tenant, username: 'reader', password: LOCAL_PASSWORD },
    origin: 'http://evil.test',
  });
  expect(crossSite.status).toBe(403);
  expect(((await crossSite.json()) as { code: string }).code).toBe('WYRD_AUTH_403_ORIGIN_REFUSED');
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);

  // Local password login works across replicas and leaves headless API key exchange independent.
  const readerUsername = `${tenant}-reader-${crypto.randomUUID().slice(0, 8)}`;
  await createHumanUser(journey.servers[1], tenant, journey.offAdminKey, readerUsername, LOCAL_PASSWORD, [
    { role: 'viewer', scope: 'all' },
  ]);
  const login = await browser.go(1, '/auth/browser/password/login', {
    json: { tenant, username: readerUsername, password: LOCAL_PASSWORD },
  });
  expect(login.status, await login.clone().text()).toBe(200);
  expectSafeCookie(browser.setCookie(sessionCookie(tenant)));
  const readerSession = browser.cookies.get(sessionCookie(tenant))!;
  expectOpaque(readerSession);
  await expectNoSecrets(browser, tenant, readerSession);
  for (const seen of browser.seen) expect(seen).not.toContain(LOCAL_PASSWORD);

  const out = await browser.go(0, '/auth/browser/logout', { json: { tenant } });
  expect(out.status).toBe(204);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);
  browser.cookies.set(sessionCookie(tenant), readerSession);
  await expectSessionEnded(browser, 1, tenant);

  const readerDenied = await asKey(journey.offReaderKey, 'GET', '/identity/oidc/connections');
  expect(readerDenied.status).toBe(403);
  const adminHeadless = await asKey(journey.offAdminKey, 'GET', '/identity/oidc/connections');
  expect(adminHeadless.status).toBe(200);
}, journeyTimeout);

test('production multi-provider tenant switch', async () => {
  const { keycloak, second, peer } = journey.switchTenants;
  const browser = new DirectBrowser();

  const keycloakSession = await ssoLogin(browser, journey.users.admin, 0, 1, keycloak);
  const secondSession = await ssoLogin(browser, journey.users.dex, 1, 0, second, dexIssuer);
  expect(secondSession).not.toBe(keycloakSession);
  expect(browser.cookies.get(sessionCookie(keycloak))).toBe(keycloakSession);

  // Both replicas enumerate only live sessions and clear forged hints without harming live cookies.
  for (const replica of [0, 1] as const) {
    browser.cookies.set(sessionCookie('ui-ghost'), 'd'.repeat(64));
    const answer = await browser.go(replica, '/auth/browser/session');
    expect(answer.status).toBe(200);
    expectCleared(answer, 'ui-ghost');
    expectKept(answer, keycloak);
    expectKept(answer, second);
    const listed = ((await answer.json()) as { sessions: { tenant: string }[] }).sessions
      .map((s) => s.tenant)
      .sort();
    expect(listed).toEqual([second, keycloak].sort());
    expect(browser.cookies.has(sessionCookie('ui-ghost'))).toBe(false);
  }

  // Real Chromium multi-provider sign-in and workspace switching across replicas:
  // sign in to Keycloak workspace (start on replica 0 -> callback on replica 1),
  // sign in to Dex workspace (start on replica 1 -> callback on replica 0),
  // then switch Keycloak -> Dex (on replica 0) and Dex -> Keycloak (on replica 1) via Account's switcher.
  routedReplicaLog.length = 0;
  const switchCtx = await chrome.newContext();
  const switchPage = await switchCtx.newPage();
  switchPage.setDefaultTimeout(15_000);
  try {
    activeReplica = 0;
    await switchPage.goto(`${journey.origin}/t/${keycloak}/login`);
    await switchPage.getByRole('button', { name: 'Sign in with SSO', exact: true }).click();
    await switchPage.waitForURL((url) => url.origin !== new URL(journey.origin).origin);
    activeReplica = 1;
    await submitProviderFormInBrowser(switchPage, journey.users.admin);
    await switchPage.waitForURL(`${journey.origin}/t/${keycloak}`);

    activeReplica = 1;
    await switchPage.goto(`${journey.origin}/t/${second}/login`);
    await switchPage.getByRole('button', { name: 'Sign in with SSO', exact: true }).click();
    await switchPage.waitForURL((url) => url.origin !== new URL(journey.origin).origin);
    activeReplica = 0;
    await submitProviderFormInBrowser(switchPage, journey.users.dex);
    await switchPage.waitForURL(`${journey.origin}/t/${second}`);

    expect(routedReplicaLog.some((e) => e.replica === 0 && e.path.startsWith('/auth/callback?'))).toBe(true);
    expect(routedReplicaLog.some((e) => e.replica === 1 && e.path.startsWith('/auth/callback?'))).toBe(true);

    // Open Keycloak Account on replica 1, then delimit the log right before switching to Dex on replica 0.
    activeReplica = 1;
    await switchPage.goto(`${journey.origin}/t/${keycloak}/settings/account`);
    const kcSessionSection = switchPage.getByRole('region', { name: 'Session' });
    await expect.poll(() => kcSessionSection.textContent()).toContain('You are signed in to 2 workspaces.');
    routedReplicaLog.length = 0;
    activeReplica = 0;
    await kcSessionSection.locator('button:not([aria-current="true"])').filter({ hasNotText: 'Sign out' }).first().click();
    await expect.poll(() => new URL(switchPage.url()).pathname).toBe(`/t/${second}`);
    expect(
      routedReplicaLog.some((e) => e.replica === 0 && e.path === `/auth/browser/session?tenant=${second}`),
      'Keycloak -> Dex switch must resolve Dex session on replica 0',
    ).toBe(true);
    await expect.poll(() => switchPage.getByRole('button', { name: /^Signed in as / }).textContent()).toBeTruthy();

    // Open Dex Account on replica 0, then delimit the log right before switching back to Keycloak on replica 1.
    await switchPage.goto(`${journey.origin}/t/${second}/settings/account`);
    const dexSessionSection = switchPage.getByRole('region', { name: 'Session' });
    await expect.poll(() => dexSessionSection.textContent()).toContain('You are signed in to 2 workspaces.');
    routedReplicaLog.length = 0;
    activeReplica = 1;
    await dexSessionSection.locator('button:not([aria-current="true"])').filter({ hasNotText: 'Sign out' }).first().click();
    await expect.poll(() => new URL(switchPage.url()).pathname).toBe(`/t/${keycloak}`);
    expect(
      routedReplicaLog.some((e) => e.replica === 1 && e.path === `/auth/browser/session?tenant=${keycloak}`),
      'Dex -> Keycloak switch must resolve Keycloak session on replica 1',
    ).toBe(true);
    await expect.poll(() => switchPage.getByRole('button', { name: /^Signed in as / }).textContent()).toBeTruthy();
  } finally {
    await switchCtx.close();
  }

  // Wrong provider and same-issuer wrong tenant returns are refused.
  const attacker = new DirectBrowser();
  const dexReturn = await providerReturn(await beginSso(attacker, 0, second, dexIssuer), journey.users.dex);
  const keycloakState = new URL(await beginSso(attacker, 1, keycloak)).searchParams.get('state')!;
  await expectMixedCallbackRefused(attacker, dexReturn, keycloakState, keycloak);

  const peerReturn = await providerReturn(await beginSso(attacker, 0, peer), journey.users.admin);
  expect(new URL(peerReturn, journey.origin).searchParams.has('iss')).toBe(true);
  const secondState = new URL(await beginSso(attacker, 1, keycloak)).searchParams.get('state')!;
  await expectMixedCallbackRefused(attacker, peerReturn, secondState, keycloak);
  expect(attacker.cookies.has(sessionCookie(peer))).toBe(false);

  // Peer session joins enumeration, never opens another tenant, and logout kills only peer.
  const peerSession = await ssoLogin(browser, journey.users.admin, 1, 0, peer);
  const crossed = new DirectBrowser();
  crossed.cookies.set(sessionCookie(keycloak), peerSession);
  await expectSessionEnded(crossed, 0, keycloak);

  const peerOut = await browser.go(1, '/auth/browser/logout', { json: { tenant: peer } });
  expect(peerOut.status).toBe(204);
  expectCleared(peerOut, peer);
  expectKept(peerOut, keycloak);

  // Presenting the revoked peer cookie beside live sessions clears only the dead peer cookie.
  browser.cookies.set(sessionCookie(peer), peerSession);
  const afterPeerOut = await browser.go(0, '/auth/browser/session');
  expect(afterPeerOut.status).toBe(200);
  expectCleared(afterPeerOut, peer);
  expectKept(afterPeerOut, keycloak);
  expectKept(afterPeerOut, second);
  const remaining = ((await afterPeerOut.json()) as { sessions: { tenant: string }[] }).sessions
    .map((s) => s.tenant)
    .sort();
  expect(remaining).toEqual([second, keycloak].sort());

  // Logout of second tenant revokes only second while leaving keycloak live across replicas.
  const secondOut = await browser.go(1, '/auth/browser/logout', { json: { tenant: second } });
  expect(secondOut.status).toBe(204);
  browser.cookies.set(sessionCookie(second), secondSession);
  await expectSessionEnded(browser, 0, second);
  const finalList = await browser.go(1, '/auth/browser/session');
  expect(((await finalList.json()) as { sessions: { tenant: string }[] }).sessions.map((s) => s.tenant)).toEqual([
    keycloak,
  ]);
}, journeyTimeout);

test('production SSO account settings', async () => {
  const sso = journey.switchTenants.keycloak;
  const bob = new DirectBrowser();
  const session = await ssoLogin(bob, journey.users.reader, 0, 1, sso);
  const { page, close } = await bob.render(0, `/t/${sso}/settings/account`);
  try {
    await expect.poll(() => page.getByTestId('profile').textContent()).toContain('Single sign-on');
    expect(await page.getByRole('button', { name: 'Change password' }).count()).toBe(0);

    // Open Create key modal: default 30 days, 0 selected scopes.
    await page.getByRole('button', { name: 'Create key' }).click();
    const dialog = page.getByRole('dialog');
    expect(await dialog.getByLabel('Expires after (days)').inputValue()).toBe('30');
    expect(await dialog.locator('input[name="permission"]:checked').count()).toBe(0);

    await dialog.getByLabel('Name', { exact: true }).fill('sso-laptop');
    await dialog.locator('input[name="permission"][value="cards:read"]').check();
    await dialog.getByRole('button', { name: 'Create key' }).click();
    const shown = page.locator('[data-secret]');
    await expect.poll(() => shown.count()).toBe(1);
    const secret = (await shown.textContent()) ?? '';
    const used = await asKey(secret, 'GET', '/principals/me');
    expect(used.status).toBe(200);
    expect(((await used.json()) as { permissions: string[] }).permissions).toEqual(['cards:read']);

    await page.reload({ waitUntil: 'networkidle' });
    await expect.poll(() => page.locator('tbody tr', { hasText: 'sso-laptop' }).textContent()).toContain('Active');
    expect(await page.content()).not.toContain(secret);
    expect(await page.content()).not.toContain(session);
  } finally {
    await close();
  }
}, journeyTimeout);
