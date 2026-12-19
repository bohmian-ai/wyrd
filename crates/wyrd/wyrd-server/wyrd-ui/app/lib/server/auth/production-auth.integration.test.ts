/**
 * Production BFF journeys over real HTTP. `identity_ui_e2e.rs` starts two Wyrd
 * server replicas over one Postgres, two `node build` BFF replicas sharing one
 * public origin (one per server replica), Keycloak (two realms), and Dex, then
 * runs this file with the `WYRD_UI_JOURNEY` fixture. Every request goes over
 * the wire; nothing here mocks the BFF or the server.
 *
 * Rust owns every browser session: `POST /auth/browser/login` binds a login
 * to this browser's `wyrd_login` cookie, the provider returns to Wyrd's
 * `/auth/callback` (forwarded by the BFF on the public origin), and the
 * callback sets an opaque `wyrd_session_<tenant>` cookie and answers `303` to
 * the tenant. The BFF forwards only the selected session cookie and the
 * trusted origin; it holds no token, key, or cache, so any replica — and a
 * replica started after sign-in — serves the session. Logout, deactivation,
 * and connection replacement end sessions at once, and every response that
 * finds a dead session — a page redirect, a resource refusal, Account's
 * enumeration — clears that tenant's cookie and no other.
 *
 * Page forms post to their route with an `intent` field, as the React pages
 * do. Confirmation dialogs open only in a browser, so the journeys read them
 * in a real Chromium signed in with the same cookies.
 */
import { spawn } from 'node:child_process';
import { createServer } from 'node:net';
import { chromium, type Browser as Chromium, type Page } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';

type Journey = {
  origin: string;
  /** The Wyrd replicas, in BFF order: each BFF forwards `/auth/*` to its own. */
  servers: [string, string];
  bffs: [string, string];
  ssoTenant: string;
  apiKeyTenant: string;
  ssoAdminKey: string;
  offAdminKey: string;
  offReaderKey: string;
  switchTenants: { keycloak: string; second: string; peer: string };
  replacementTenant: string;
  replacementOwnerKey: string;
  /** A recovery API key for the peer switch tenant's headless owner. */
  peerOwnerKey: string;
  /** Each provider's login form fields: Keycloak's admin and reader, and Dex's user. */
  users: Record<'admin' | 'reader' | 'dex', Record<string, string>>;
};

const journey = JSON.parse(process.env.WYRD_UI_JOURNEY ?? 'null') as Journey;
const keycloakIssuer = process.env.WYRD_KEYCLOAK_ISSUER ?? 'http://localhost:8180/realms/wyrd-test';
/** The second realm: a distinct issuer whose `alice` shares the first realm's email. */
const secondIssuer = `${keycloakIssuer.replace(/\/$/, '')}-2`;
/** Dex: the different provider the multi-provider switch tenant signs in through. */
const dexIssuer = process.env.WYRD_DEX_ISSUER ?? 'http://localhost:5556';
/** A clear-text JWT (access, refresh, or ID token). A `dir` JWE has an empty second part. */
const jwt = /eyJ[\w-]+\.[\w-]+\./;
const sessionCookie = (tenant: string) => `wyrd_session_${tenant}`;
/** Each journey drives many real logins and key verifications. */
const journeyTimeout = 60_000;

let chrome: Chromium;
beforeAll(async () => {
  chrome = await chromium.launch();
});
afterAll(async () => {
  await chrome?.close();
});

/**
 * Forged-origin headers a hostile browser sends on every request. Each BFF
 * establishes the public origin from its own configuration, so these never
 * reach a sign-in redirect, callback, or cookie.
 */
const hostileForwarding = { 'x-forwarded-proto': 'https', 'x-forwarded-host': 'evil.test' };

/**
 * A browser's cookie-less visit to a public-origin `/auth/*` URL, which BFF
 * `replica` forwards to its Wyrd replica; the redirect is returned, not followed.
 */
function gateway(url: string, replica: 0 | 1 = 0): Promise<Response> {
  const target = new URL(url);
  expect(target.origin).toBe(journey.origin);
  return fetch(journey.bffs[replica] + target.pathname + target.search, {
    redirect: 'manual',
    headers: hostileForwarding,
  });
}

/**
 * One browser behind a TCP load balancer: a host-only cookie jar for the
 * public origin, sent to whichever BFF replica a request is routed to. The jar
 * ignores cookie paths, so every cookie reaches every route: the BFF itself
 * must select which one Wyrd sees.
 */
class Browser {
  readonly cookies = new Map<string, string>();
  /** Every `Set-Cookie` and `Location` the BFFs returned, for leak checks. */
  readonly seen: string[] = [];

  async go(replica: 0 | 1 | string, path: string, options: { form?: Record<string, string>; json?: unknown; origin?: string } = {}): Promise<Response> {
    const headers = new Headers({ accept: 'text/html', ...hostileForwarding });
    if (this.cookies.size) headers.set('cookie', [...this.cookies].map(([k, v]) => `${k}=${v}`).join('; '));
    const posted = options.form !== undefined || options.json !== undefined;
    if (posted) {
      headers.set('content-type', options.form ? 'application/x-www-form-urlencoded' : 'application/json');
      headers.set('origin', options.origin ?? journey.origin);
    }
    const base = typeof replica === 'string' ? replica : journey.bffs[replica];
    const response = await fetch(base + path, {
      method: posted ? 'POST' : 'GET',
      headers,
      body: options.form ? new URLSearchParams(options.form) : posted ? JSON.stringify(options.json) : undefined,
      redirect: 'manual',
    });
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

  /** The raw `Set-Cookie` the last responses issued for `name`. */
  setCookie(name: string): string {
    const raw = this.seen.findLast((value) => value.startsWith(`${name}=`) && !/max-age=0/i.test(value));
    expect(raw, `${name} was set`).toBeDefined();
    return raw!;
  }

  /**
   * Open `path` in a real Chromium holding this browser's session cookies,
   * its public-origin requests connected to BFF `replica` as a load balancer
   * would. The page is ready once hydrated, so its dialogs have opened.
   */
  async render(replica: 0 | 1, path: string): Promise<{ page: Page; close: () => Promise<void> }> {
    const bff = new URL(journey.bffs[replica]);
    const context = await chrome.newContext();
    await context.route(`${journey.origin}/**`, async (route) => {
      const url = new URL(route.request().url());
      await route.fulfill({ response: await route.fetch({ url: bff.origin + url.pathname + url.search }) });
    });
    const sessions = [...this.cookies].filter(([name]) => name.startsWith('wyrd_session_'));
    await context.addCookies(sessions.map(([name, value]) => ({ name, value, url: journey.origin, httpOnly: true, sameSite: 'Lax' as const })));
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
    await page.goto(journey.origin + path, { waitUntil: 'networkidle' });
    return { page, close: () => context.close() };
  }
}

/** Host-only, HttpOnly, SameSite=Lax on `path`; not `Secure` on the journey's plain-http loopback origin. */
function expectSafeCookie(raw: string, path = '/'): void {
  expect(raw).toMatch(/;\s*HttpOnly/i);
  expect(raw).not.toMatch(/;\s*Secure/i);
  expect(raw).toMatch(/;\s*SameSite=Lax/i);
  expect(raw).toMatch(new RegExp(`;\\s*Path=${path.replaceAll('/', '\\/')}(;|$)`, 'i'));
  expect(raw).not.toMatch(/;\s*Domain=/i);
}

/** A Wyrd cookie value is an opaque identifier: no JSON, token, or key inside it. */
function expectOpaque(value: string): void {
  expect(value).toMatch(/^[\w.~-]{32,}$/);
  expect(value).not.toMatch(jwt);
  expect(value).not.toContain('wyrd_');
}

/** `response` itself clears `tenant`'s session cookie: an emptied, expired `Set-Cookie`. */
function expectCleared(response: Response, tenant: string): void {
  const clears = response.headers.getSetCookie().filter((raw) => raw.startsWith(`${sessionCookie(tenant)}=`));
  expect(clears.length, `${response.url} clears ${sessionCookie(tenant)}`).toBeGreaterThan(0);
  for (const raw of clears) {
    expect(raw).toMatch(new RegExp(`^${sessionCookie(tenant)}=;`));
    expect(raw).toMatch(/;\s*Max-Age=0/i);
    expect(raw).toMatch(/;\s*Path=\/(;|$)/i);
  }
}

/** `response` leaves `tenant`'s session cookie alone. */
function expectKept(response: Response, tenant: string): void {
  expect(response.headers.getSetCookie().filter((raw) => raw.startsWith(`${sessionCookie(tenant)}=`))).toEqual([]);
}

/**
 * Sign in at the provider's HTML login form and follow its redirects until
 * it returns to the public origin; returns that callback location.
 */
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
    if (url.startsWith(`${journey.origin}/`)) return url;
    response = await fetch(url, { redirect: 'manual', headers: { cookie: cookie() } });
  }
}

/**
 * Begin SSO at one replica: the sign-in page's company SSO form asks Wyrd to
 * begin the login, relays the `wyrd_login` binding cookie, and sends the
 * browser straight to the tenant's provider with Wyrd's own callback. Returns
 * the provider URL.
 */
async function beginSso(browser: Browser, replica: 0 | 1, tenant = journey.ssoTenant, issuer = keycloakIssuer): Promise<string> {
  const page = await (await browser.go(replica, `/t/${tenant}/login`)).text();
  expect(page).toContain('Sign in with SSO');
  expect(page).toContain('name="intent" value="sso"');
  const begun = await browser.go(replica, `/t/${tenant}/login`, { form: { intent: 'sso' } });
  expect(begun.status).toBe(303);
  expectSafeCookie(browser.setCookie('wyrd_login'), '/auth/callback');
  expect(browser.setCookie('wyrd_login')).toMatch(/;\s*Max-Age=300/i);
  expectOpaque(browser.cookies.get('wyrd_login')!);
  const authorization = begun.headers.get('location')!;
  expect(authorization.startsWith(issuer)).toBe(true);
  const query = new URL(authorization).searchParams;
  expect(query.get('redirect_uri')).toBe(`${journey.origin}/auth/callback`);
  expect(query.get('code_challenge_method')).toBe('S256');
  expect(query.get('state')).toBeTruthy();
  return authorization;
}

/** The provider's return to Wyrd's callback, as a path and query on the public origin. */
async function providerReturn(authorization: string, user: Record<string, string>): Promise<string> {
  const callback = new URL(await providerLogin(authorization, user));
  expect(callback.origin + callback.pathname).toBe(`${journey.origin}/auth/callback`);
  return callback.pathname + callback.search;
}

/**
 * Complete the provider return at BFF `replica`: Wyrd sets the tenant's
 * opaque session cookie, clears the login binding, and sends the browser home.
 * Returns the session cookie value.
 */
async function finishSso(browser: Browser, returned: string, replica: 0 | 1, tenant: string) {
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

/** Full SSO sign-in: begin at `start`, finish the callback at `finish`; returns the session cookie. */
async function ssoLogin(browser: Browser, user: Record<string, string>, start: 0 | 1, finish: 0 | 1, tenant = journey.ssoTenant, issuer = keycloakIssuer): Promise<string> {
  const returned = await providerReturn(await beginSso(browser, start, tenant, issuer), user);
  return finishSso(browser, returned, finish, tenant);
}

/**
 * A callback the server refuses after consuming its login: no session, the
 * binding cleared, and the browser sent to the tenant's sign-in problem.
 */
async function expectLoginFailed(browser: Browser, returned: string, tenant: string) {
  const failed = await browser.go(1, returned);
  expect(failed.status, await failed.clone().text()).toBe(303);
  expect(failed.headers.get('location')).toBe(`/t/${tenant}/login?login=failed`);
  expect(browser.cookies.has('wyrd_login')).toBe(false);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);
  // The sign-in page states the refusal and still offers company SSO.
  const page = await (await browser.go(0, `/t/${tenant}/login?login=failed`)).text();
  expect(page).toContain('role="alert"');
  expect(page).toContain('Sign in with SSO');
}

/** A callback whose login state is unknown or spent: the stable problem, and no cookie at all. */
async function expectInvalidState(browser: Browser, returned: string, replica: 0 | 1 = 0) {
  const sessions = new Map(browser.cookies);
  const refused = await browser.go(replica, returned);
  expect(refused.status).toBe(400);
  expect(((await refused.json()) as { code: string }).code).toBe('WYRD_AUTH_400_INVALID_STATE');
  expect(refused.headers.getSetCookie()).toEqual([]);
  expect(browser.cookies).toEqual(sessions);
}

/**
 * Replay one provider's genuine return to the common callback under another
 * login's state, as a mix-up or injection attacker would: every parameter the
 * provider sent (`code`, any RFC 9207 `iss`, and the rest) is kept and only
 * `state` is replaced. The browser holds that other login's binding, so the
 * server consumes it and then refuses the foreign code: no session.
 */
async function expectMixedCallbackRefused(browser: Browser, returned: string, state: string, tenant: string) {
  const query = new URL(returned, journey.origin).searchParams;
  query.set('state', state);
  await expectLoginFailed(browser, `/auth/callback?${query}`, tenant);
}

const LOCAL_PASSWORD = 'production-auth-local-password-1';

/** Exchange `apiKey` via RFC 8693 on the server and return its bearer token and resolved tenant slug. */
async function exchangeKey(apiKey: string): Promise<{ access_token: string; tenant: string }> {
  const token = await fetch(`${journey.servers[1]}/auth/token`, {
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

/** Call a tenant `/v1/tenants/{tenantKey}` API on the server as the holder of `apiKey` (RFC 8693 exchange). */
async function asKey(apiKey: string, method: string, path: string): Promise<Response> {
  const { access_token, tenant } = await exchangeKey(apiKey);
  return fetch(`${journey.servers[1]}/v1/tenants/${encodeURIComponent(tenant)}${path}`, {
    method,
    headers: { 'x-wyrd-access-token': `Bearer ${access_token}` },
  });
}

/** Create a local password User in `tenant` using `adminKey` and return its username. */
async function localHuman(tenant: string, adminKey: string, label: string, assignments: Array<{ role: string; scope: string }>): Promise<string> {
  const { access_token } = await exchangeKey(adminKey);
  const username = `${tenant}-${label}-${crypto.randomUUID().slice(0, 8)}`;
  const created = await fetch(`${journey.servers[1]}/v1/tenants/${encodeURIComponent(tenant)}/principals/users`, {
    method: 'POST',
    headers: {
      'x-wyrd-access-token': `Bearer ${access_token}`,
      'content-type': 'application/json',
      'idempotency-key': crypto.randomUUID(),
    },
    body: JSON.stringify({ username, password: LOCAL_PASSWORD, assignments }),
  });
  expect(created.status, await created.clone().text()).toBeLessThan(300);
  return username;
}

/** Sign `browser` in to `tenant` by local password on `replica`. */
function passwordLogin(browser: Browser, tenant: string, username: string, replica: 0 | 1 = 0): Promise<Response> {
  return browser.go(replica, `/t/${tenant}/login`, { form: { intent: 'password', username, password: LOCAL_PASSWORD } });
}

/** Assert both the removed BFF `/login/api-key` route and Rust `/auth/browser/api-key` refuse `apiKey` without setting a session cookie. */
async function expectBrowserKeyLoginRefused(tenant: string, apiKey: string): Promise<void> {
  const browser = new Browser();
  const page = await browser.go(1, `/t/${tenant}/login/api-key`);
  expect(page.status).toBe(404);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);

  const posted = await browser.go(0, `/t/${tenant}/login/api-key`, { form: { apiKey } });
  expect([404, 405]).toContain(posted.status);
  expect(posted.headers.getSetCookie().some((header) => header.includes('wyrd_session_'))).toBe(false);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);

  const direct = await fetch(`${journey.servers[0]}/auth/browser/api-key`, {
    method: 'POST',
    headers: { origin: journey.origin, 'content-type': 'application/json' },
    body: JSON.stringify({ tenant, api_key: apiKey }),
  });
  expect([404, 405]).toContain(direct.status);
  expect(direct.headers.getSetCookie().some((header) => header.includes('wyrd_session_'))).toBe(false);
}

/** The tenant keys Account's workspace switch offers. */
function chooserTenants(html: string): string[] {
  return [...html.matchAll(/<button\b[^>]*>/g)]
    .filter(([tag]) => tag.includes('name="tenantKey"'))
    .map(([tag]) => /value="([^"]+)"/.exec(tag)![1])
    .sort();
}

/** Account's session form, posted from `tenant`'s own account page. */
const account = (tenant: string) => `/t/${tenant}/settings/account`;

/**
 * `tenant`'s home page on `replica` sends the browser to sign-in at once and
 * that very redirect clears its cookie.
 */
async function expectSessionEnded(browser: Browser, replica: 0 | 1, tenant: string) {
  const page = await browser.go(replica, `/t/${tenant}`);
  expect(page.headers.get('location')).toBe(`/t/${tenant}/login`);
  expectCleared(page, tenant);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);
}

/** The page, its data channel and Account carry neither the session cookie nor any token. */
async function expectNoSecrets(browser: Browser, tenant: string, session: string) {
  for (const path of [`/t/${tenant}`, `/t/${tenant}.data`, account(tenant), `${account(tenant)}.data`]) {
    for (const replica of [0, 1] as const) {
      const response = await browser.go(replica, path);
      // Served to the session (a reader may be denied a page), never sent to sign-in.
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

/** A free loopback port. */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const address = server.address();
      server.close(() => (address && typeof address === 'object' ? resolve(address.port) : reject(new Error('no port'))));
    });
  });
}

/**
 * A BFF replica started after sign-in, as a rollout replaces one: the same
 * build and configuration as the fixture's first replica, in front of server
 * replica A. Resolves to its URL once it answers and a function that stops
 * it; rejects if the replica exits first.
 */
async function freshBff(): Promise<{ url: string; stop: () => void }> {
  const port = await freePort();
  const child = spawn('node', ['build/index.js'], {
    env: { ...process.env, HOST: '127.0.0.1', PORT: String(port), ORIGIN: journey.origin, WYRD_SERVER_URL: journey.servers[0] },
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  const url = await new Promise<string>((resolve, reject) => {
    child.stdout.on('data', (chunk: Buffer) => {
      process.stdout.write(chunk);
      if (/listening on/i.test(chunk.toString())) resolve(`http://127.0.0.1:${port}`);
    });
    child.once('exit', (code) => reject(new Error(`the fresh BFF exited with ${code} before listening`)));
  });
  return { url, stop: () => child.kill() };
}

test('production SSO crosses replicas', async () => {
  const sso = journey.ssoTenant;
  const settings = `/t/${sso}/settings/sign-in`;

  // A missing or forged login binding at an unknown state is the stable problem and sets nothing.
  const alice = new Browser();
  expect((await alice.go(0, `/t/${sso}`)).headers.get('location')).toBe(`/t/${sso}/login`);
  for (const login of [undefined, 'f'.repeat(64)]) {
    if (login) alice.cookies.set('wyrd_login', login);
    await expectInvalidState(alice, '/auth/callback?code=c&state=s', 1);
    expect(alice.cookies.has(sessionCookie(sso))).toBe(false);
  }
  alice.cookies.delete('wyrd_login');
  // The retired BFF callback no longer exists: it signs nobody in.
  const retired = await alice.go(0, '/login/callback?code=c&state=s');
  expect(retired.status).toBe(404);
  expect(alice.cookies.has(sessionCookie(sso))).toBe(false);

  // Two logins in one browser: the first login's binding cannot complete the second's
  // return, and that refusal spends the second login, so its own binding cannot replay it.
  await beginSso(alice, 0);
  const firstLogin = alice.cookies.get('wyrd_login')!;
  const stolen = await providerReturn(await beginSso(alice, 1), journey.users.admin);
  const secondLogin = alice.cookies.get('wyrd_login')!;
  alice.cookies.set('wyrd_login', firstLogin);
  await expectLoginFailed(alice, stolen, sso);
  alice.cookies.set('wyrd_login', secondLogin);
  await expectInvalidState(alice, stolen);
  alice.cookies.delete('wyrd_login');

  // Begun at replica 1, completed at replica 0; the return is one-use, even with its binding.
  const returned = await providerReturn(await beginSso(alice, 1), journey.users.admin);
  const binding = alice.cookies.get('wyrd_login')!;
  const session = await finishSso(alice, returned, 0, sso);
  const replay = new Browser();
  replay.cookies.set('wyrd_login', binding);
  await expectInvalidState(replay, returned, 1);
  expect(replay.cookies.has(sessionCookie(sso))).toBe(false);

  // Both replicas serve the session from the cookie alone, and so does a BFF replica
  // started only now: Rust resolves the session, no Node process holds it.
  const both = await Promise.all([alice.go(0, `/t/${sso}`), alice.go(1, `/t/${sso}`)]);
  expect(both.map((response) => response.status)).toEqual([200, 200]);
  const fresh = await freshBff();
  try {
    expect((await alice.go(fresh.url, settings)).status).toBe(200);
  } finally {
    fresh.stop();
  }
  await expectNoSecrets(alice, sso, session);
  expect(alice.cookies.get(sessionCookie(sso))).toBe(session);

  // Forged, cross-tenant, and old credential cookies are refused and cleared by the
  // redirect itself, never read as credentials: the cookie name is only a hint.
  const oldCredential = encodeURIComponent(JSON.stringify({ tenant: sso, kind: 'refresh', credential: 'wyrd_rt_old' }));
  for (const forgedValue of ['b'.repeat(64), oldCredential]) {
    const forged = new Browser();
    forged.cookies.set(sessionCookie(sso), forgedValue);
    await expectSessionEnded(forged, 1, sso);
  }
  const crossed = new Browser();
  crossed.cookies.set(sessionCookie(journey.apiKeyTenant), session);
  const crossedPage = await crossed.go(0, account(journey.apiKeyTenant));
  expect(crossedPage.headers.get('location')).toBe(`/t/${journey.apiKeyTenant}/login`);
  expectCleared(crossedPage, journey.apiKeyTenant);
  expect(crossed.cookies.has(sessionCookie(journey.apiKeyTenant))).toBe(false);
  // A mutation of a tenant this browser holds no session for changes nothing and asks for sign-in.
  const sessionless = await alice.go(0, `/t/${journey.apiKeyTenant}/settings/sign-in`, { form: { intent: 'deactivate' } });
  expect(sessionless.headers.get('location')).toBe(`/t/${journey.apiKeyTenant}/login`);

  // A cross-site form post is refused before any session is read or the action runs.
  // React Router's own action check answers a page form post first, as a bare 400.
  const crossSite = await alice.go(1, settings, { form: { intent: 'deactivate' }, origin: 'http://evil.test' });
  expect(crossSite.status).toBe(400);
  expect(crossSite.headers.getSetCookie()).toEqual([]);
  expect(await crossSite.text()).not.toContain('Danger zone');

  // A reader signs in on the same connection and is denied the admin action.
  const bob = new Browser();
  await ssoLogin(bob, journey.users.reader, 1, 0);
  expect((await bob.go(1, settings)).status).toBe(200);
  expect((await bob.go(0, settings, { form: { intent: 'deactivate' } })).status).toBe(403);

  // With SSO active, browser API-key sign-in is retired and refused on both BFF and Rust.
  await expectBrowserKeyLoginRefused(sso, journey.ssoAdminKey);

  // Switch: a tenant without a session in this browser goes to its login; one with a session opens.
  const toLogin = await alice.go(0, account(sso), { form: { intent: 'switch', tenantKey: journey.apiKeyTenant } });
  expect(toLogin.headers.get('location')).toBe(`/t/${journey.apiKeyTenant}/login`);
  const toSso = await alice.go(1, account(sso), { form: { intent: 'switch', tenantKey: sso } });
  expect(toSso.headers.get('location')).toBe(`/t/${sso}`);

  // Logout revokes only this login. Two logins of the same user: the first signs out at
  // replica 1, which revokes its session and clears its cookie.
  const first = new Browser();
  const firstSession = await ssoLogin(first, journey.users.admin, 0, 1);
  const second = new Browser();
  await ssoLogin(second, journey.users.admin, 1, 0);
  const loggedOut = await first.go(1, account(sso), { form: { intent: 'logout' } });
  expect(loggedOut.headers.get('location')).toBe(`/t/${sso}/login`);
  expectCleared(loggedOut, sso);
  expect(first.cookies.has(sessionCookie(sso))).toBe(false);
  expect((await first.go(0, `/t/${sso}`)).headers.get('location')).toBe(`/t/${sso}/login`);
  // The revoked session is dead on every replica: replaying its cookie ends it.
  for (const replica of [0, 1] as const) {
    first.cookies.set(sessionCookie(sso), firstSession);
    await expectSessionEnded(first, replica, sso);
  }
  // The other login of the same user is untouched.
  expect((await second.go(1, `/t/${sso}`)).status).toBe(200);
  expect((await second.go(0, `/t/${sso}`)).status).toBe(200);

  // Deactivate and Remove are links to a confirmation stating their impact, never an
  // immediate post; opening either and cancelling it changes nothing.
  const page = await (await alice.go(0, settings)).text();
  expect(page).toContain(`href="${settings}?confirm=deactivate"`);
  expect(page).toContain(`href="${settings}?confirm=remove"`);
  expect(page).not.toMatch(/name="intent" value="(deactivate|remove)"/);
  for (const asked of ['deactivate', 'remove']) {
    const { page: confirm, close } = await alice.render(1, `${settings}?confirm=${asked}`);
    try {
      const dialog = confirm.getByRole('dialog');
      await expect.poll(() => dialog.textContent(), { timeout: 10_000 }).toContain('can no longer get in');
      expect(await dialog.locator(`input[name="intent"][value="${asked}"]`).count(), asked).toBe(1);
      await dialog.getByRole('link', { name: 'Cancel' }).click();
      await confirm.waitForURL(journey.origin + settings);
      await expect.poll(() => confirm.getByRole('dialog').count()).toBe(0);
    } finally {
      await close();
    }
  }
  expect(await (await alice.go(0, settings)).text()).toContain('Danger zone');
  for (const [browser, replica] of [
    [alice, 1],
    [bob, 0],
    [second, 1],
  ] as const)
    expect((await browser.go(replica, `/t/${sso}`)).status).toBe(200);

  // Confirmed, the admin deactivates; every session signed in through that connection ends at once.
  // The page rendered for alice's own action already sends her to sign-in and clears her cookie.
  const deactivated = await alice.go(1, settings, { form: { intent: 'deactivate' } });
  expect(deactivated.headers.get('location')).toBe(`/t/${sso}/login`);
  expectCleared(deactivated, sso);
  expect(alice.cookies.has(sessionCookie(sso))).toBe(false);
  await expectSessionEnded(bob, 1, sso);
  await expectSessionEnded(second, 0, sso);
  // The operator's headless API key keeps working after SSO deactivation and observes no active connection.
  const after = await asKey(journey.ssoAdminKey, 'GET', '/identity/oidc/connections');
  expect(after.status).toBe(200);
  expect(((await after.json()) as { active: unknown }).active).toBeNull();
}, journeyTimeout + 30_000);

test('OIDC-off credential UI', async () => {
  const tenant = journey.apiKeyTenant;
  const login = `/t/${tenant}/login`;
  const settings = `/t/${tenant}/settings/sign-in`;
  const browser = new Browser();

  const recovery = `${login}/api-key`;
  // Without an Active connection the login page offers neither SSO nor browser API-key login.
  const page = await (await browser.go(0, login)).text();
  expect(page).not.toContain('Sign in with SSO');
  expect(page).not.toContain('name="apiKey"');
  expect(page).not.toContain(`href="${recovery}"`);
  // Without an Active connection, Wyrd begins no SSO login: the sign-in page renders the
  // problem without any browser key recovery link, and no login binding is set.
  const denied = await browser.go(0, login, { form: { intent: 'sso' } });
  expect(denied.status).toBe(401);
  const deniedPage = await denied.text();
  expect(deniedPage).toContain('role="alert"');
  expect(deniedPage).not.toContain(`href="${recovery}"`);
  expect(browser.cookies.has('wyrd_login')).toBe(false);

  // Browser API-key login is refused for unusable, reader, and cross-tenant keys alike.
  await expectBrowserKeyLoginRefused(tenant, 'wyrd_not_a_key');
  await expectBrowserKeyLoginRefused(tenant, journey.offReaderKey);
  await expectBrowserKeyLoginRefused(tenant, journey.ssoAdminKey);

  // A cross-site password sign-in post is refused; React Router's own action check answers it first.
  const crossSite = await browser.go(0, login, { form: { intent: 'password', username: 'reader', password: LOCAL_PASSWORD }, origin: 'http://evil.test' });
  expect(crossSite.status).toBe(400);
  expect(crossSite.headers.getSetCookie()).toEqual([]);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);

  // A local viewer signs in by password and is denied connection administration.
  const readerUsername = await localHuman(tenant, journey.offAdminKey, 'off-reader', [{ role: 'viewer', scope: 'all' }]);
  const reader = await passwordLogin(browser, tenant, readerUsername, 1);
  expect(reader.status).toBe(303);
  expect(reader.headers.get('location')).toBe(`/t/${tenant}`);
  expectSafeCookie(browser.setCookie(sessionCookie(tenant)));
  const readerSession = browser.cookies.get(sessionCookie(tenant))!;
  expectOpaque(readerSession);
  await expectNoSecrets(browser, tenant, readerSession);
  for (const seen of browser.seen) expect(seen).not.toContain(LOCAL_PASSWORD);
  expect((await browser.go(1, settings, { form: { intent: 'deactivate' } })).status).toBe(403);
  const out = await browser.go(0, account(tenant), { form: { intent: 'logout' } });
  expect(out.headers.get('location')).toBe(login);
  expect(browser.cookies.has(sessionCookie(tenant))).toBe(false);
  browser.cookies.set(sessionCookie(tenant), readerSession);
  await expectSessionEnded(browser, 1, tenant);
  // Headless API keys continue to exchange independently of browser sign-in/out.
  await asKey(journey.offReaderKey, 'GET', '/identity/oidc/connections');

  // A local admin signs in by password; staging an SSO candidate is allowed.
  const adminUsername = await localHuman(tenant, journey.offAdminKey, 'off-admin', [{ role: 'admin', scope: 'all' }]);
  const admin = await passwordLogin(browser, tenant, adminUsername, 0);
  expect(admin.headers.get('location')).toBe(`/t/${tenant}`);
  expect((await browser.go(1, settings)).status).toBe(200);
  const staged = await browser.go(0, settings, {
    form: {
      intent: 'stage',
      revision: '',
      issuer: keycloakIssuer,
      clientId: 'wyrd-human',
      clientAuth: 'Public',
      clientSecret: '',
      emailClaim: 'email',
      groupsClaim: 'groups',
      groupRoles: 'wyrd-admins = admin',
    },
  });
  expect(staged.status).toBe(200);
  const stagedPage = await (await browser.go(1, settings)).text();
  expect(stagedPage).toContain('wyrd-human');
  expect(stagedPage).not.toContain(journey.offAdminKey);
  const [stagedId] = [...stagedPage.matchAll(/name="id" value="([0-9a-f-]{36})"/g)].map(([, id]) => id);
  expect(stagedId).toBeDefined();

  // Another tenant's admin user cannot access this tenant, and its candidate is untouched.
  const otherAdmin = await localHuman(journey.ssoTenant, journey.ssoAdminKey, 'cross-tenant', [{ role: 'admin', scope: 'all' }]);
  const crossed = new Browser();
  const other = await passwordLogin(crossed, tenant, otherAdmin, 1);
  expect(other.status).toBe(401);
  expect(crossed.cookies.has(sessionCookie(tenant))).toBe(false);
  expect(crossed.cookies.has(sessionCookie(journey.ssoTenant))).toBe(false);
  expect(await (await browser.go(0, settings)).text()).toContain(stagedId);
}, journeyTimeout);

test('production multi-provider tenant switch', async () => {
  const { keycloak, second, peer } = journey.switchTenants;
  const browser = new Browser();

  // Independent sessions for two tenants on two different real providers, in one browser.
  const keycloakSession = await ssoLogin(browser, journey.users.admin, 0, 1, keycloak);
  const secondSession = await ssoLogin(browser, journey.users.dex, 1, 0, second, dexIssuer);
  expect(secondSession).not.toBe(keycloakSession);
  expect(browser.cookies.get(sessionCookie(keycloak))).toBe(keycloakSession);

  // Both replicas render a chooser of exactly this browser's sessions; a forged
  // session-cookie hint never renders, and Account's enumeration clears it.
  // (Your account renders for every member; the Dex tenant's role-less user is denied the home page.)
  for (const [replica, tenant] of [
    [0, keycloak],
    [1, second],
  ] as const) {
    browser.cookies.set(sessionCookie('ui-ghost'), 'd'.repeat(64));
    const page = await browser.go(replica, account(tenant));
    expect(page.status).toBe(200);
    expectCleared(page, 'ui-ghost');
    expectKept(page, keycloak);
    expectKept(page, second);
    expect(chooserTenants(await page.text())).toEqual([second, keycloak].sort());
    expect(browser.cookies.has(sessionCookie('ui-ghost'))).toBe(false);
  }

  // Switching takes the target's own session on either replica.
  const toSecond = await browser.go(1, account(keycloak), { form: { intent: 'switch', tenantKey: second } });
  expect(toSecond.status).toBe(303);
  expect(toSecond.headers.get('location')).toBe(`/t/${second}`);
  expect((await browser.go(1, account(second))).status).toBe(200);
  const toKeycloak = await browser.go(0, account(second), { form: { intent: 'switch', tenantKey: keycloak } });
  expect(toKeycloak.headers.get('location')).toBe(`/t/${keycloak}`);

  // Wrong provider and tenant: Dex's genuine return for the Dex tenant's login
  // cannot complete the Keycloak tenant's login, though the state and binding are genuine.
  const attacker = new Browser();
  const dexReturn = await providerReturn(await beginSso(attacker, 0, second, dexIssuer), journey.users.dex);
  const keycloakState = new URL(await beginSso(attacker, 1, keycloak)).searchParams.get('state')!;
  await expectMixedCallbackRefused(attacker, dexReturn, keycloakState, keycloak);

  // Same issuer and client, other tenant: Keycloak's genuine return — its own
  // `iss` included — for the peer tenant's login cannot complete the Keycloak
  // tenant's login either.
  const peerReturn = await providerReturn(await beginSso(attacker, 0, peer), journey.users.admin);
  expect(new URL(peerReturn, journey.origin).searchParams.has('iss')).toBe(true);
  const secondState = new URL(await beginSso(attacker, 1, keycloak)).searchParams.get('state')!;
  await expectMixedCallbackRefused(attacker, peerReturn, secondState, keycloak);
  expect(attacker.cookies.has(sessionCookie(peer))).toBe(false);

  // The same provider user signed in to the peer is a different tenant's
  // session: it joins this browser's chooser, but never opens the other tenant.
  const peerSession = await ssoLogin(browser, journey.users.admin, 1, 0, peer);
  expect(chooserTenants(await (await browser.go(1, account(keycloak))).text())).toEqual([second, keycloak, peer].sort());
  const crossed = new Browser();
  crossed.cookies.set(sessionCookie(keycloak), peerSession);
  const crossedPage = await crossed.go(0, `/t/${keycloak}`);
  expect(crossedPage.headers.get('location')).toBe(`/t/${keycloak}/login`);
  expectCleared(crossedPage, keycloak);
  expect(crossed.cookies.has(sessionCookie(keycloak))).toBe(false);
  expect((await browser.go(0, account(peer))).status).toBe(200);

  // Signing out of one tenant leaves the others signed in.
  const peerOut = await browser.go(1, account(peer), { form: { intent: 'logout' } });
  expect(peerOut.headers.get('location')).toBe(`/t/${peer}/login`);
  expectCleared(peerOut, peer);
  expectKept(peerOut, keycloak);
  expect(browser.cookies.has(sessionCookie(peer))).toBe(false);
  expect(chooserTenants(await (await browser.go(0, account(keycloak))).text())).toEqual([second, keycloak].sort());

  // The revoked peer cookie, presented again beside the live sessions, is cleared by
  // every response that finds it dead while the live second tenant keeps working:
  // Account's enumeration, the peer's own resource route, and its page redirect.
  browser.cookies.set(sessionCookie(peer), peerSession);
  const enumerated = await browser.go(1, account(keycloak));
  expect(enumerated.status).toBe(200);
  expectCleared(enumerated, peer);
  expectKept(enumerated, keycloak);
  expectKept(enumerated, second);
  expect(chooserTenants(await enumerated.text())).toEqual([second, keycloak].sort());
  browser.cookies.set(sessionCookie(peer), peerSession);
  const support = await browser.go(0, `/t/${peer}/observe/support`);
  expect(support.status).toBe(401);
  expect(((await support.json()) as { code: string }).code).toMatch(/^WYRD_AUTH_401_/);
  expectCleared(support, peer);
  expectKept(support, second);
  browser.cookies.set(sessionCookie(peer), peerSession);
  await expectSessionEnded(browser, 1, peer);
  const live = await browser.go(0, account(second));
  expect(live.status).toBe(200);
  expectKept(live, second);
  expect(browser.cookies.get(sessionCookie(second))).toBe(secondSession);

  // The public browser-session operations on this origin carry the session cookies to
  // Rust: enumeration lists each live tenant, and logout durably revokes only the selected one.
  /** The tenants the public enumeration answers live at `replica`, or its status. */
  const liveTenants = async (replica: 0 | 1, query = '') => {
    const answer = await browser.go(replica, `/auth/browser/session${query}`);
    if (!answer.ok) return answer.status;
    return ((await answer.json()) as { sessions: { tenant: string }[] }).sessions.map(({ tenant }) => tenant).sort();
  };
  expect(await liveTenants(0)).toEqual([second, keycloak].sort());
  expect(await liveTenants(1, `?tenant=${second}`)).toEqual([second]);
  const loggedOut = await browser.go(1, '/auth/browser/logout', { json: { tenant: second } });
  expect(loggedOut.status, await loggedOut.clone().text()).toBe(204);
  expect(browser.cookies.has(sessionCookie(second))).toBe(false);
  browser.cookies.set(sessionCookie(second), secondSession);
  expect(await liveTenants(0, `?tenant=${second}`)).toBe(401);
  expect(browser.cookies.has(sessionCookie(second))).toBe(false);
  expect(await liveTenants(1)).toEqual([keycloak]);
  expect(browser.cookies.get(sessionCookie(keycloak))).toBe(keycloakSession);
}, journeyTimeout);

test('production provider replacement settings', async () => {
  const tenant = journey.replacementTenant;
  const settings = `/t/${tenant}/settings/sign-in`;
  const alice = new Browser();
  const stage = () =>
    alice.go(0, settings, {
      form: { intent: 'stage', revision: '', issuer: secondIssuer, clientId: 'wyrd-human', clientAuth: 'Public', clientSecret: '', emailClaim: 'email', groupsClaim: '', groupRoles: '' },
    });
  /** The connections the remove confirmation offers, and the candidate revision its test form names. */
  const connections = async () => {
    const { page, close } = await alice.render(1, `${settings}?confirm=remove`);
    try {
      await page.getByRole('dialog').waitFor();
      const ids = await Promise.all((await page.locator('input[name="id"]').all()).map((input) => input.inputValue()));
      const test = page.locator('form:has(input[name="intent"][value="test"]) input[name="revision"]');
      return { ids, revision: (await test.count()) ? await test.inputValue() : undefined };
    } finally {
      await close();
    }
  };

  // Keycloak alice administers the tenant through its Active connection.
  const oldSession = await ssoLogin(alice, journey.users.admin, 0, 1, tenant);
  const [oldConnection] = (await connections()).ids;
  expect(oldConnection).toMatch(/^[0-9a-f-]{36}$/);

  // Stage a second-realm replacement, then remove that candidate through settings.
  expect((await stage()).status).toBe(200);
  const discarded = await connections();
  expect(discarded.ids).toHaveLength(2);
  const removed = await alice.go(1, settings, { form: { intent: 'remove', id: discarded.ids.find((id) => id !== oldConnection)! } });
  expect(removed.status).toBe(200);
  expect((await connections()).ids).toEqual([oldConnection]);

  // Stage again, test, and activate. Testing sends the browser to the second
  // realm for one real sign-in; its return to the server's callback marks the
  // revision tested and issues nothing. Activation demands a live recovery key
  // of this tenant: an unusable one is refused and the old connection stays Active.
  expect((await stage()).status).toBe(200);
  const { ids, revision } = await connections();
  expect(ids).toHaveLength(2);
  expect(revision).toBeDefined();
  expect(await (await alice.go(1, settings)).text()).toContain('Not tested');
  const tested = await alice.go(0, settings, { form: { intent: 'test', revision: revision! } });
  expect(tested.status).toBe(303);
  const testSignIn = tested.headers.get('location')!;
  expect(testSignIn.startsWith(secondIssuer)).toBe(true);
  const testReturn = await providerLogin(testSignIn, journey.users.admin);
  expect(testReturn.startsWith(`${journey.origin}/auth/callback?`)).toBe(true);
  const testCallback = await gateway(testReturn, 1);
  expect(testCallback.status, await testCallback.clone().text()).toBe(200);
  expect(await testCallback.text()).toContain('Connection test complete');
  expect(testCallback.headers.getSetCookie()).toEqual([]);
  expect(await (await alice.go(1, settings)).text()).toContain('Passed');
  for (const recoveryApiKey of ['wyrd_not_a_key', journey.ssoAdminKey]) {
    const refused = await alice.go(1, settings, { form: { intent: 'activate', revision: revision!, recoveryApiKey } });
    expect(refused.status).toBeGreaterThanOrEqual(400);
    expect(refused.status).toBeLessThan(500);
    expect((await connections()).ids).toEqual(ids);
  }
  // Activation retires the connection alice signed in through, so the page rendered for
  // her own action already reflects the server's answer: her session has ended, and
  // that answer sends her to sign-in and clears her cookie.
  const activated = await alice.go(0, settings, { form: { intent: 'activate', revision: revision!, recoveryApiKey: journey.replacementOwnerKey } });
  expect(activated.headers.get('location')).toBe(`/t/${tenant}/login`);
  expectCleared(activated, tenant);
  for (const seen of alice.seen) expect(seen).not.toContain(journey.replacementOwnerKey);

  // The retired connection's session ends at once on every replica.
  alice.cookies.set(sessionCookie(tenant), oldSession);
  await expectSessionEnded(alice, 1, tenant);
  alice.cookies.set(sessionCookie(tenant), oldSession);
  await expectSessionEnded(alice, 0, tenant);

  // The second realm's alice — same email — is a new User with none of the old authority.
  const replaced = new Browser();
  await ssoLogin(replaced, journey.users.admin, 1, 0, tenant, secondIssuer);
  for (const intent of ['deactivate', 'remove']) {
    const denied = await replaced.go(1, settings, { form: { intent, id: oldConnection } });
    expect(denied.status, intent).toBe(403);
  }

  // The owner's recovery key still administers: it sees the second realm Active and removes
  // the retired first-realm connection.
  const listed = await asKey(journey.replacementOwnerKey, 'GET', '/identity/oidc/connections');
  expect(listed.status).toBe(200);
  const view = (await listed.json()) as { active: { id: string; issuer: string } | null };
  expect(view.active?.issuer.replace(/\/$/, '')).toBe(secondIssuer);
  expect(view.active?.id).toBe(ids.find((id) => id !== oldConnection));
  const retiredConnection = `/identity/oidc/connections/${oldConnection}`;
  expect((await asKey(journey.replacementOwnerKey, 'DELETE', retiredConnection)).status).toBeLessThan(300);
  expect((await asKey(journey.replacementOwnerKey, 'DELETE', retiredConnection)).status).toBe(404);
  alice.cookies.set(sessionCookie(tenant), oldSession);
  expect((await alice.go(1, `/t/${tenant}`)).headers.get('location')).toBe(`/t/${tenant}/login`);
  // Removing the retired connection leaves the replacement's session live.
  expect((await replaced.go(0, settings)).status).toBe(200);
  expect((await replaced.go(1, settings)).status).toBe(200);

  // Browser API-key login is refused; a local human admin removes the Active connection through its
  // confirmation: cancelling keeps it, confirming deletes it and ends its sessions.
  await expectBrowserKeyLoginRefused(tenant, journey.replacementOwnerKey);
  const ownerUsername = await localHuman(tenant, journey.replacementOwnerKey, 'replace-owner', [{ role: 'admin', scope: 'all' }]);
  const owner = new Browser();
  const ownerLogin = await passwordLogin(owner, tenant, ownerUsername, 0);
  expect(ownerLogin.headers.get('location')).toBe(`/t/${tenant}`);
  const { page: confirm, close } = await owner.render(1, `${settings}?confirm=remove`);
  let active: string;
  try {
    const dialog = confirm.getByRole('dialog');
    await expect.poll(() => dialog.getByRole('heading').textContent()).toBe('Remove company SSO?');
    expect(await dialog.textContent()).toContain('client secret are deleted');
    active = await dialog.locator('input[name="id"]').inputValue();
    expect(active).toBe(view.active?.id);
    await dialog.getByRole('link', { name: 'Cancel' }).click();
    await confirm.waitForURL(journey.origin + settings);
  } finally {
    await close();
  }
  expect(await (await owner.go(0, settings)).text()).toContain('Danger zone');
  expect((await replaced.go(1, `/t/${tenant}`)).status).toBe(200);
  expect((await owner.go(1, settings, { form: { intent: 'remove', id: active } })).status).toBe(200);
  const reloaded = await (await owner.go(0, settings)).text();
  expect(reloaded).not.toContain('Danger zone');
  expect(reloaded).toContain('Not set up');
  await expectSessionEnded(replaced, 0, tenant);
}, journeyTimeout);

test('production SSO account settings', async () => {
  // The first journey deactivates the SSO tenant's connection; this tenant's stays active.
  const sso = journey.switchTenants.keycloak;
  // A genuine provider login as the viewer, who holds no tenant identity administration.
  const bob = new Browser();
  const session = await ssoLogin(bob, journey.users.reader, 0, 0, sso);
  const { page, close } = await bob.render(0, account(sso));
  try {
    await expect.poll(() => page.getByTestId('profile').textContent()).toContain('Single sign-on');
    expect(await page.getByLabel('Current password').count()).toBe(0);
    expect(await page.getByLabel('Expires after (days)').inputValue()).toBe('30');
    expect(await page.locator('input[name=permission]:checked').count()).toBe(0);

    // The fresh SSO session creates a key whose secret is shown once.
    await page.getByLabel('Name', { exact: true }).fill('sso-laptop');
    await page.locator('input[name=permission][value="cards:read"]').check();
    await page.getByRole('button', { name: 'Create key' }).click();
    const shown = page.locator('[data-secret]');
    await expect.poll(() => shown.count()).toBe(1);
    const secret = (await shown.textContent()) ?? '';
    const used = await asKey(secret, 'GET', '/principals/me');
    expect(used.status).toBe(200);
    expect(((await used.json()) as { permissions: string[] }).permissions).toEqual(['cards:read']);
    await page.goto(journey.origin + account(sso));
    expect(await page.content()).not.toContain(secret);
    expect(await page.locator('tbody tr', { hasText: 'sso-laptop' }).textContent()).toContain('Active');
    expect(await page.content()).not.toContain(session);
  } finally {
    await close();
  }
}, journeyTimeout);

test('production required company SSO settings', async () => {
  // The switch journey is done with this tenant; nothing after it signs in here.
  const tenant = journey.switchTenants.peer;
  const settings = `/t/${tenant}/settings/sign-in`;
  /** The policy form is the switch's confirmation, opened for the change the policy can take next. */
  const policyOf = async (browser: Browser, replica: 0 | 1) => {
    const html = await (await browser.go(replica, settings)).text();
    const required = html.includes('Company SSO is required');
    const { page, close } = await browser.render(replica, `${settings}?confirm=${required ? 'allow' : 'require'}`);
    try {
      const form = page.locator('form#policy');
      await form.waitFor();
      const field = (name: string) => form.locator(`input[name="${name}"]`).inputValue();
      return {
        html,
        required,
        fields: { intent: 'policy', require: await field('require'), revision: await field('revision'), connectionId: await field('connectionId'), connectionRevision: await field('connectionRevision') },
      };
    } finally {
      await close();
    }
  };

  // A company administrator reads the policy and its account warning on either replica.
  const alice = new Browser();
  await ssoLogin(alice, journey.users.admin, 0, 1, tenant);
  const before = await policyOf(alice, 1);
  expect(before.required).toBe(false);
  expect(before.html).toMatch(/\d+ (person has|people have) no company sign-in yet and would be locked out/);
  expect(before.fields.require).toBe('true');

  // Enabling needs the explicit confirmation; without it nothing changes.
  const unconfirmed = await alice.go(0, settings, { form: before.fields });
  expect(unconfirmed.status).toBe(400);
  expect((await policyOf(alice, 1)).required).toBe(false);

  // A reader is refused, browser API-key login is refused, and a password session is refused: none proves a company sign-in.
  const bob = new Browser();
  await ssoLogin(bob, journey.users.reader, 1, 0, tenant);
  const confirmed = { ...before.fields, confirm: 'on' };
  expect((await bob.go(0, settings, { form: confirmed })).status).toBe(403);
  await expectBrowserKeyLoginRefused(tenant, journey.peerOwnerKey);
  const localAdminUsername = await localHuman(tenant, journey.peerOwnerKey, 'peer-local-admin', [{ role: 'admin', scope: 'all' }]);
  const localAdmin = new Browser();
  const localLogin = await passwordLogin(localAdmin, tenant, localAdminUsername, 0);
  expect(localLogin.headers.get('location')).toBe(`/t/${tenant}`);
  const recovery = await localAdmin.go(1, settings, { form: confirmed });
  expect(recovery.status).toBe(403);
  const refusal = await recovery.text();
  expect(refusal).toContain('WYRD_AUTH_403_RECENT_LOGIN_REQUIRED');
  // The refusal offers a company sign-in; nothing is replayed after it.
  expect(refusal).toContain(`href="/t/${tenant}/login"`);
  expect((await policyOf(alice, 0)).required).toBe(false);

  // The confirmed change from replica 0 is the persisted policy on replica 1.
  const enabled = await alice.go(0, settings, { form: confirmed });
  expect(enabled.status, await enabled.clone().text()).toBe(200);
  const after = await policyOf(alice, 1);
  expect(after.required).toBe(true);
  expect(after.fields.require).toBe('false');
  expect(Number(after.fields.revision)).toBe(Number(before.fields.revision) + 1);
  // A signed-out visitor's sign-in page offers company SSO alone.
  const login = await (await new Browser().go(1, `/t/${tenant}/login`)).text();
  expect(login).not.toContain('name="password"');
  expect(login).toContain('Sign in with SSO');

  // A form read before the change is stale: it conflicts and changes nothing.
  const stale = await alice.go(1, settings, { form: { ...confirmed, require: 'false' } });
  expect(stale.status).toBe(409);
  expect(await stale.text()).toContain('WYRD_SPEC_409_CONFLICT');
  expect((await policyOf(alice, 0)).required).toBe(true);

  // Ordinary Disable with the fresh company sign-in, confirmed.
  const disabled = await alice.go(1, settings, { form: { ...after.fields, confirm: 'on' } });
  expect(disabled.status).toBe(200);
  expect((await policyOf(alice, 0)).required).toBe(false);
}, journeyTimeout);
