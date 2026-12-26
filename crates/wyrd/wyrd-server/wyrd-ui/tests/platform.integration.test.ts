/**
 * Platform console journeys in a real Chromium against a bound Rust
 * `WyrdTestServer`. `identity_ui_e2e.rs` (`platform_ui_journey`) starts the
 * server over repository Postgres and Mailpit and runs this file with the
 * `WYRD_UI_PLATFORM` fixture. One loopback provider stands in for the platform
 * OIDC issuer and for Google; `clock` ages sessions in Postgres so the server's
 * own proof and expiry rules decide, never a mocked reply.
 */
import { mkdirSync } from 'node:fs';
import { createServer, type AddressInfo } from 'node:net';
import { join } from 'node:path';
import { chromium, type Browser, type BrowserContext, type Page, type Request, type Response } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { browserContext, exchangeApiKey, mailCount, newestMail } from './support/browser';
import { startFakeGoogle, type GoogleAccount } from './support/fake-google';
import { readSamples } from './support/charts';
import { holdRequest, holdResponse, requestTo } from './support/holds';
import { SpaRequestRecorder, computeWaves } from './support/recorder';

type Fixture = {
  origin: string;
  operator: string;
  google: string;
  clock: string;
  tenant: string;
  /** A replica that reads fleet metrics and keeps its own traces, and every value of its customer's work. */
  observed: { origin: string; customer: string[] };
  mail: { host: string; port: number; api: string };
};

const fixture = JSON.parse(process.env.WYRD_UI_PLATFORM ?? 'null') as Fixture;
if (!fixture?.origin || !fixture.operator || !fixture.clock || !fixture.google || !fixture.mail?.api || !fixture.observed?.customer.length) {
  throw new Error('WYRD_UI_PLATFORM fixture is missing required fields');
}

const journeyTimeout = 120_000;
const run = Date.now().toString(36);
const CONSOLE = `${fixture.origin}/platform/ui`;
/** The password administrator most journeys sign in as. */
const JORDAN = { name: `jordan-${run}`, password: 'jordan platform passphrase' };
let chrome: Browser;
let provider: { issuer: string; account: GoogleAccount };

/** Call one platform management route headlessly as the operator. */
async function headless(method: string, path: string, body?: unknown): Promise<unknown> {
  const response = await fetch(fixture.origin + path, {
    method,
    headers: {
      'x-wyrd-access-token': `Bearer ${fixture.operator}`,
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const answer = await response.json().catch(() => null);
  expect(response.ok, `${method} ${path}: ${JSON.stringify(answer)}`).toBe(true);
  return answer;
}

/** Move every platform session's proof, or its whole lifetime, into the past. */
async function age(what: 'proof' | 'session'): Promise<void> {
  expect((await fetch(`${fixture.clock}/age/${what}`, { method: 'POST' })).status).toBe(204);
}

/** Withdraw or give back every platform administrator's telemetry read. */
async function telemetryAccess(to: 'on' | 'off'): Promise<void> {
  expect((await fetch(`${fixture.clock}/telemetry/${to}`, { method: 'POST' })).status).toBe(204);
}

beforeAll(async () => {
  chrome = await chromium.launch();
  provider = await startFakeGoogle(Number(new URL(fixture.google).port));
  for (let attempt = 0; (await fetch(`${fixture.origin}/readyz`)).status !== 200; attempt++) {
    if (attempt === 240) throw new Error('the server never became ready');
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  await headless('POST', '/platform/admins', JORDAN);
}, 90_000);

afterAll(async () => {
  await chrome?.close();
});

/** A fresh browser profile and every request it sends. */
async function visitor(): Promise<{ context: BrowserContext; page: Page; requests: Request[] }> {
  const context = await chrome.newContext(browserContext);
  const requests: Request[] = [];
  context.on('request', (request) => requests.push(request));
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  return { context, page, requests };
}

/** Platform API reads and writes among `requests`, as `METHOD /path?query`. */
const platformCalls = (requests: readonly Request[]) =>
  requests
    .filter((request) => ['fetch', 'xhr'].includes(request.resourceType()))
    .map((request) => `${request.method()} ${request.url().slice(new URL(request.url()).origin.length)}`)
    .filter((call) => call.includes(' /platform/'));

async function signIn(page: Page, admin = JORDAN, origin = fixture.origin): Promise<void> {
  const home = `${origin}/platform/ui`;
  await page.goto(`${home}/login`);
  await page.getByLabel('Username').fill(admin.name);
  await page.getByLabel('Password', { exact: true }).fill(admin.password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(home);
  await heading(page, 'Overview');
}

const heading = (page: Page, name: string) => page.getByRole('heading', { level: 1, name }).waitFor();

const dialog = (page: Page, name: string | RegExp) => page.getByRole('dialog', { name });

/** The workspace limit the server holds. */
async function storedLimit(): Promise<number> {
  return ((await headless('GET', '/platform/login-settings')) as { signup_workspace_cap: number }).signup_workspace_cap;
}

/** Open the settings drawer and draft a new workspace limit. */
async function draftLimit(page: Page, limit: number): Promise<void> {
  await page.getByRole('button', { name: 'Edit settings' }).click();
  await page.getByLabel('Workspaces per person').fill(String(limit));
  await page.getByRole('button', { name: 'Save settings' }).click();
}

const drafted = (page: Page) => page.getByLabel('Workspaces per person').inputValue();

test('a platform operator signs in to the console and navigates it by route data', async () => {
  const { context, page, requests } = await visitor();
  const errors: string[] = [];
  page.on('pageerror', (error) => errors.push(error.message));
  try {
    // Signed out, every platform page leads to the platform's own sign-in, which offers what Rust offers.
    await page.goto(`${CONSOLE}/tenants`);
    await page.waitForURL(`${CONSOLE}/login`);
    await page.getByLabel('Username').waitFor();
    expect(await page.getByRole('button', { name: 'Sign in with platform SSO' }).count()).toBe(0);
    expect(await page.getByRole('link').count(), 'no signup, invitation, recovery or key entry').toBe(0);

    await page.getByLabel('Username').fill(JORDAN.name);
    await page.getByLabel('Password', { exact: true }).fill('not the platform passphrase');
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await page.getByText('Check your platform credentials and try again.').waitFor();

    await signIn(page);
    await page.goto(`${fixture.origin}/platform`);
    await page.waitForURL(CONSOLE);
    await heading(page, 'Overview');

    const sidebar = page.getByRole('navigation', { name: 'Platform' });
    expect(await sidebar.getByRole('link').allInnerTexts()).toEqual(['Overview', 'Workspaces', 'Admins', 'Sign-in providers', 'Mail', 'Performance']);
    for (const [label, path, read] of [
      ['Workspaces', '/tenants', ['GET /platform/tenants?limit=50']],
      ['Admins', '/admins', ['GET /platform/admins?limit=50&include_deleted=false']],
      ['Sign-in providers', '/providers', ['GET /platform/social/providers']],
      ['Mail', '/mail', ['GET /platform/mail']],
      // Already read in this session and changed by nothing since.
      ['Overview', '', []],
      ['Sign-in providers', '/providers', []],
      ['Mail', '/mail', []],
    ] as const) {
      requests.length = 0;
      await sidebar.getByRole('link', { name: label }).click();
      await page.waitForURL(CONSOLE + path);
      await heading(page, label);
      await page.waitForLoadState('networkidle');
      expect(await sidebar.getByRole('link', { name: label }).getAttribute('aria-current')).toBe('page');
      expect(platformCalls(requests), `${label} reads only what is not already fresh`).toEqual(read);
    }
    await page.getByRole('navigation', { name: 'Breadcrumb' }).getByText('Mail').waitFor();

    // Platform identity opens no workspace, and its cookie never travels to one.
    requests.length = 0;
    await page.goto(`${fixture.origin}/t/${fixture.tenant}`);
    await page.waitForURL((url) => url.pathname === `/t/${fixture.tenant}/login`);
    const workspaceCalls = requests.filter((request) => new URL(request.url()).pathname.startsWith('/auth/'));
    expect(workspaceCalls.length).toBeGreaterThan(0);
    for (const request of workspaceCalls) expect((await request.allHeaders()).cookie ?? '').not.toContain('platform');
    const tenantRead = await page.evaluate(async (tenant) => (await fetch(`/v1/tenants/${tenant}/principals/me`)).status, fixture.tenant);
    expect(tenantRead).toBe(401);

    // The browser holds one HttpOnly cookie and nothing a script or the wire could replay as a key.
    const cookies = await context.cookies(`${CONSOLE}/login`);
    expect(cookies.filter((cookie) => cookie.path === '/platform').map(({ httpOnly, sameSite }) => ({ httpOnly, sameSite }))).toEqual([
      { httpOnly: true, sameSite: 'Lax' },
    ]);
    const scripted = await page.evaluate(() => JSON.stringify([document.cookie, { ...localStorage }, { ...sessionStorage }]));
    expect(scripted).not.toMatch(/wyrd_global_|Bearer|eyJ/);

    // An expired session returns to sign-in and says so; signing out ends the session everywhere.
    await page.goto(CONSOLE);
    await heading(page, 'Overview');
    await age('session');
    await sidebar.getByRole('link', { name: 'Mail' }).click();
    await page.waitForURL(`${CONSOLE}/login?ended=true`);
    await page.getByText('Your platform session ended').waitFor();
    await signIn(page);
    // Another open window hears the sign-out; this one leaves without calling it an expiry.
    const elsewhere = await context.newPage();
    await elsewhere.goto(CONSOLE);
    await heading(elsewhere, 'Overview');
    requests.length = 0;
    await page.getByRole('button', { name: 'Sign out' }).click();
    await page.waitForURL(`${CONSOLE}/login`);
    await elsewhere.waitForURL(`${CONSOLE}/login?ended=true`);
    await page.getByLabel('Username').waitFor();
    expect(await page.getByText('Your platform session ended').count()).toBe(0);
    expect(platformCalls(requests).filter((call) => call.endsWith('/browser/session')), 'only the other window re-reads its session').toHaveLength(1);
    await elsewhere.close();
    await page.goto(CONSOLE);
    await page.waitForURL(`${CONSOLE}/login`);
    expect(errors).toEqual([]);
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('a password administrator confirms the pending change or keeps the draft', async () => {
  const { context, page, requests } = await visitor();
  try {
    await signIn(page);
    const before = await storedLimit();
    await age('proof');
    await draftLimit(page, before + 2);
    const confirm = dialog(page, 'Confirm and save settings');
    await confirm.getByText(`${JORDAN.name}`).waitFor();
    await confirm.getByText(`changes the workspace limit per person from ${before} to ${before + 2}`).waitFor();

    await confirm.getByLabel('Platform password').fill('not the platform passphrase');
    await confirm.getByRole('button', { name: 'Confirm and save' }).click();
    await confirm.getByText('Password not accepted. Try again.').waitFor();
    expect(await storedLimit()).toBe(before);

    await confirm.getByRole('button', { name: 'Cancel' }).click();
    await confirm.waitFor({ state: 'detached' });
    expect(await drafted(page), 'cancelling keeps the draft').toBe(String(before + 2));
    expect(await storedLimit()).toBe(before);

    requests.length = 0;
    await page.getByRole('button', { name: 'Save settings' }).click();
    await confirm.getByLabel('Platform password').fill(JORDAN.password);
    await confirm.getByRole('button', { name: 'Confirm and save' }).click();
    await page.getByText('Settings saved').waitFor();
    expect(await storedLimit()).toBe(before + 2);
    expect(platformCalls(requests)).toEqual([
      'PUT /platform/login-settings',
      'POST /platform/browser/password/reauth',
      'PUT /platform/login-settings',
    ]);

    // Inside the five minutes the same administrator is not asked again.
    await draftLimit(page, before);
    await page.getByText('Settings saved').waitFor();
    expect(await storedLimit()).toBe(before);
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('a platform SSO administrator confirms only as themselves and only while the change is pending', async () => {
  const maya = { sub: `maya-${run}`, email: `maya-${run}@example.test` };
  const robin = { sub: `robin-${run}`, email: `robin-${run}@example.test` };
  await headless('PUT', '/platform/oidc/connection', {
    issuer_url: provider.issuer,
    client_id: 'wyrd-platform',
    client_auth: { method: 'public' },
  });
  const { context, page, requests } = await visitor();
  try {
    // An unregistered identity is refused, never enrolled.
    provider.account = maya;
    await page.goto(`${CONSOLE}/login`);
    await page.getByRole('button', { name: 'Sign in with platform SSO' }).click();
    await page.waitForURL(`${CONSOLE}/login?refused=true`);
    await page.getByText('Sign-in failed').waitFor();

    await headless('POST', '/platform/admins', { name: 'Maya Chen', match_claim: maya.email });
    await headless('POST', '/platform/admins', { name: 'Robin Ellis', match_claim: robin.email });
    await page.getByRole('button', { name: 'Sign in with platform SSO' }).click();
    await page.waitForURL(CONSOLE);
    await page.getByText('Maya Chen').first().waitFor();

    const before = await storedLimit();
    await age('proof');
    await draftLimit(page, before + 3);
    const confirm = dialog(page, 'Confirm and save settings');
    const sso = confirm.getByRole('button', { name: 'Sign in with SSO' });
    await confirm.getByText('Sign in again with platform SSO in a new window.').waitFor();

    // A blocked window.
    await page.evaluate(() => {
      const open = window.open.bind(window);
      window.open = () => {
        window.open = open;
        return null;
      };
    });
    await sso.click();
    await confirm.getByText('The sign-in window was blocked. Allow pop-ups for this site and try again.').waitFor();

    // Another registered administrator comes back from the provider.
    provider.account = robin;
    await sso.click();
    await confirm.getByText('Sign in as Maya Chen to continue. Nothing was changed.').waitFor();
    expect(await storedLimit()).toBe(before);
    expect(await drafted(page), 'a live session keeps the draft').toBe(String(before + 3));
    expect(await page.getByText('Maya Chen').first().isVisible()).toBe(true);

    // The provider answers only after the change is cancelled: nothing is left to resume.
    provider.account = maya;
    let release = () => {};
    const held = new Promise<void>((resolve) => (release = resolve));
    await context.route(`${provider.issuer}/authorize**`, async (route) => {
      await held;
      await route.continue();
    });
    const opening = context.waitForEvent('page');
    await sso.click();
    const popup = await opening;
    await confirm.getByRole('button', { name: 'Waiting for SSO…' }).waitFor();
    await confirm.getByRole('button', { name: 'Cancel' }).click();
    await confirm.waitFor({ state: 'detached' });
    expect(platformCalls(requests).at(-1)).toBe('DELETE /platform/browser/oidc/reauth');
    requests.length = 0;
    const closed = popup.waitForEvent('close');
    const late = context.waitForEvent('response', (response) => response.url().endsWith('/oidc/callback'));
    release();
    await closed;
    await page.waitForLoadState('networkidle');
    expect(platformCalls(requests), 'a late return resumes nothing').toEqual(['POST /platform/browser/oidc/callback']);
    expect((await late).status(), 'a cancelled confirmation is refused by the server').toBe(401);
    expect(await drafted(page)).toBe(String(before + 3));
    expect(await storedLimit()).toBe(before);
    await context.unroute(`${provider.issuer}/authorize**`);

    // The proof was never reset, so the late return must not have refreshed it: the next change asks again.
    await page.getByRole('button', { name: 'Save settings' }).click();
    await confirm.waitFor();
    expect(await storedLimit()).toBe(before);
    // The same administrator, freshly proven while the change is still pending.
    await sso.click();
    await page.getByText('Settings saved').waitFor();
    expect(await storedLimit()).toBe(before + 3);

    // The session expires while the provider is still answering: the right person returns to nothing.
    await age('proof');
    await draftLimit(page, before + 5);
    await confirm.waitFor();
    let answer = () => {};
    const answering = new Promise<void>((resolve) => (answer = resolve));
    await context.route(`${provider.issuer}/authorize**`, async (route) => {
      await answering;
      await route.continue();
    });
    const asked = context.waitForEvent('request', (request) => request.url().startsWith(`${provider.issuer}/authorize`));
    await sso.click();
    await asked;
    await age('session');
    requests.length = 0;
    const refused = context.waitForEvent('response', (response) => response.url().endsWith('/oidc/callback'));
    answer();
    expect((await refused).status()).toBe(401);
    await page.waitForURL(`${CONSOLE}/login?ended=true`);
    await page.getByText('Your platform session ended').waitFor();
    expect(await page.getByRole('navigation').count(), 'the console is gone').toBe(0);
    expect(await page.getByRole('dialog').count(), 'and so is the confirmation').toBe(0);
    await page.waitForLoadState('networkidle');
    expect(platformCalls(requests).filter((call) => call.startsWith('PUT')), 'the pending change is never sent').toEqual([]);
    expect(await storedLimit()).toBe(before + 3);
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('a platform session that ended hides the console, whatever finds out', async () => {
  const { context, page } = await visitor();
  const ended = `${CONSOLE}/login?ended=true`;
  const confirm = dialog(page, 'Confirm and save settings');
  try {
    const before = await storedLimit();

    // A save finds out.
    await signIn(page);
    await age('session');
    await draftLimit(page, before + 4);
    await page.waitForURL(ended);

    // A confirmation finds out: the password was right, and still nothing is kept.
    await signIn(page);
    await age('proof');
    await draftLimit(page, before + 4);
    await confirm.waitFor();
    await age('session');
    await confirm.getByLabel('Platform password').fill(JORDAN.password);
    await confirm.getByRole('button', { name: 'Confirm and save' }).click();
    await page.waitForURL(ended);
    expect(await storedLimit()).toBe(before);
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('Back restores a live platform console and never one whose session ended elsewhere', async () => {
  // Only full Chromium keeps pages for Back, and only without Playwright's own switch against it.
  const full = await chromium.launch({ channel: 'chromium', ignoreDefaultArgs: ['--disable-back-forward-cache'] });
  try {
    const context = await full.newContext(browserContext);
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
    await signIn(page);
    // What is on the page as the browser freezes it and as it hands it back, after the console's own handling.
    await page.evaluate(() => {
      for (const type of ['pagehide', 'pageshow'] as const) {
        window.addEventListener(type, ({ persisted }) => {
          const seen = JSON.parse(sessionStorage.getItem('transitions') ?? '[]') as unknown[];
          const shown = document.querySelector('nav') !== null;
          sessionStorage.setItem('transitions', JSON.stringify([...seen, [type, { persisted, shown }]]));
        });
      }
    });
    const transitions = () => page.evaluate(() => JSON.parse(sessionStorage.getItem('transitions') ?? '[]') as unknown[]);
    const restored = [
      ['pagehide', { persisted: true, shown: false }],
      ['pageshow', { persisted: true, shown: false }],
    ];
    /** Leave the console and come back to the page the browser kept. */
    const awayAndBack = async (meanwhile: () => Promise<void>) => {
      await page.evaluate(() => sessionStorage.removeItem('transitions'));
      await page.goto(`${fixture.origin}/readyz`);
      await meanwhile();
      // `goBack` waits for a load that a restored page never has.
      await page.evaluate(() => history.back());
    };

    await awayAndBack(async () => {});
    await expect.poll(transitions).toEqual(restored);
    await heading(page, 'Overview');

    await awayAndBack(async () => {
      const signedOut = await context.request.post(`${fixture.origin}/platform/browser/logout`, { headers: { origin: fixture.origin } });
      expect(signedOut.status()).toBe(204);
    });
    await expect.poll(() => page.evaluate(() => window.location.href)).toBe(`${CONSOLE}/login?ended=true`);
    // The third is the console leaving for sign-in.
    expect((await transitions()).slice(0, 2)).toEqual(restored);
  } finally {
    await full.close();
  }
}, journeyTimeout);

test('a platform read that keeps failing offers a retry', async () => {
  const { context, page, requests } = await visitor();
  try {
    await signIn(page);
    await page.route('**/platform/mail', (route) => route.abort());
    requests.length = 0;
    await page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Mail' }).click();
    const retry = page.getByRole('button', { name: 'Retry' });
    await retry.waitFor();
    expect(platformCalls(requests), 'one read and two automatic retries').toEqual(Array(3).fill('GET /platform/mail'));
    await page.unroute('**/platform/mail');
    await retry.click();
    await page.getByRole('heading', { level: 2, name: 'SMTP relay' }).waitFor();
    expect(await retry.count()).toBe(0);
  } finally {
    await context.close();
  }
}, journeyTimeout);

/** Fill and send the create-workspace drawer. */
async function createWorkspace(page: Page, name: string, email: string): Promise<void> {
  await page.getByRole('button', { name: 'Create workspace' }).click();
  await page.getByLabel('Workspace name').fill(name);
  await page.getByLabel('First administrator’s email').fill(email);
  await page.getByRole('button', { name: 'Create and invite' }).click();
}

/** Accept an enrollment link in a fresh browser as a new password User. */
async function accept(link: string, username: string): Promise<string> {
  const { context, page } = await visitor();
  try {
    await page.goto(link);
    await page.getByLabel('Username').fill(username);
    await page.getByLabel('Password', { exact: true }).fill('a first administrator passphrase');
    await page.getByRole('button', { name: 'Create account' }).click();
    await Promise.race([page.waitForURL(/\/t\/[^/]+$/), page.getByRole('alert').first().waitFor()]);
    return new URL(page.url()).pathname;
  } finally {
    await context.close();
  }
}

async function openRow(page: Page, name: string): Promise<void> {
  await page.getByRole('button', { name: `Inspect ${name}` }).click();
  await page.getByRole('complementary', { name: `${name} details` }).waitFor();
}

/** Save the relay through the Mail page. */
async function saveRelay(page: Page, port: number): Promise<void> {
  await page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Mail' }).click();
  await page.getByRole('button', { name: /^(Set up|Replace) relay$/ }).click();
  await page.getByLabel('Host').fill(fixture.mail.host);
  await page.getByLabel('Port').fill(String(port));
  await page.getByRole('button', { name: /^Security/ }).click();
  await page.getByRole('option', { name: /^None/ }).click();
  await page.getByLabel('Sender address').fill('platform@wyrd.test');
  await page.getByRole('button', { name: 'Save relay' }).click();
  await page.getByRole('dialog').waitFor({ state: 'detached' });
}

const workspacesPage = (page: Page) => page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Workspaces' }).click();

test("an operator hands over, replaces, mails and resends a first administrator's invitation", async () => {
  const { context, page } = await visitor();
  await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: fixture.origin });
  const clipboard = () => page.evaluate(() => navigator.clipboard.readText());
  try {
    await signIn(page);
    await workspacesPage(page);

    // Mail is off: the link is handed over by the operator, once.
    const cedar = `cedar-labs-${run}`;
    await createWorkspace(page, `Cedar Labs ${run}`, 'casey@example.test');
    const ready = dialog(page, 'Invitation ready');
    await ready.getByText('Awaiting first administrator').waitFor();
    await ready.getByRole('button', { name: 'Copy setup link' }).click();
    const first = await expect.poll(clipboard).toContain(`/t/${cedar}/signup#invitation=`).then(clipboard);
    await ready.getByRole('button', { name: 'Done' }).click();
    expect(await page.content(), 'the link is shown nowhere else').not.toContain('#invitation=');

    // Reserving the same key again creates nothing.
    await createWorkspace(page, `Cedar Labs ${run}`, 'other@example.test');
    await page.getByText(`${cedar} is already in use. Choose another key.`).waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();

    // A replaced link is dead; the new one activates the workspace.
    await openRow(page, `Cedar Labs ${run}`);
    await page.getByRole('button', { name: 'Issue a new link' }).click();
    await ready.getByRole('button', { name: 'Copy setup link' }).click();
    await expect.poll(clipboard).not.toBe(first);
    const second = await clipboard();
    await ready.getByRole('button', { name: 'Done' }).click();
    expect(await accept(first, 'casey')).toBe(`/t/${cedar}/signup`);
    expect(await accept(second, 'casey')).toBe(`/t/${cedar}`);
    expect(await accept(second, 'mallory'), 'the link worked once').toBe(`/t/${cedar}/signup`);
    await page.reload();
    await page.getByRole('complementary').getByText('Active').waitFor();
    expect(await page.getByRole('button', { name: 'Issue a new link' }).count()).toBe(0);

    // The operator is no member of the workspace they created.
    const outside = await page.evaluate(async (slug) => (await fetch(`/v1/tenants/${slug}/principals/me`)).status, cedar);
    expect(outside).toBe(401);

    // A relay that refuses leaves the invitation pending; resending works once mail does.
    await saveRelay(page, 1);
    await page.getByLabel('Recipient').fill(`relay-${run}@example.test`);
    await page.getByRole('button', { name: 'Send test email' }).click();
    await page.getByText('Relay refused the message').waitFor();
    await workspacesPage(page);
    const owner = `owner-${run}@example.test`;
    await createWorkspace(page, `Oak ${run}`, owner);
    const declined = dialog(page, 'Mail relay declined the invitation');
    await declined.getByRole('button', { name: 'Resend invitation' }).waitFor();
    await headless('PUT', '/platform/mail', {
      host: fixture.mail.host,
      port: fixture.mail.port,
      tls: 'none',
      sender: 'platform@wyrd.test',
    });
    await declined.getByRole('button', { name: 'Resend invitation' }).click();
    const mailed = dialog(page, 'Invitation accepted by mail relay');
    await mailed.waitFor();
    expect(await mailed.getByRole('button', { name: 'Copy setup link' }).count()).toBe(0);
    await mailed.getByRole('button', { name: 'Done' }).click();
    const link = /(https?:\/\/\S+#invitation=\S+)/.exec(await newestMail(fixture.mail.api, owner))?.[1] ?? '';
    expect(await mailCount(fixture.mail.api, owner)).toBe(1);
    expect(await accept(link, 'owner')).toBe(`/t/oak-${run}`);

    // A revoked invitation stops working and gives the key back.
    await createWorkspace(page, `Elm ${run}`, `elm-${run}@example.test`);
    await mailed.getByRole('button', { name: 'Done' }).click();
    const revoked = /(https?:\/\/\S+#invitation=\S+)/.exec(await newestMail(fixture.mail.api, `elm-${run}@example.test`))?.[1] ?? '';
    await openRow(page, `Elm ${run}`);
    await page.getByRole('button', { name: 'Revoke invitation' }).click();
    await dialog(page, /^Revoke the invitation/).getByRole('button', { name: 'Revoke invitation' }).click();
    await page.getByRole('complementary').getByText('Failed').waitFor();
    expect(await accept(revoked, 'elm')).toBe(`/t/elm-${run}/signup`);

    await page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Mail' }).click();
    // The relay was replaced from outside this window, which a reload shows.
    await page.reload();
    await page.getByText(String(fixture.mail.port), { exact: true }).waitFor();
    await page.getByLabel('Recipient').fill(`relay-${run}@example.test`);
    await page.getByRole('button', { name: 'Send test email' }).click();
    await page.getByText('Relay accepted the message').waitFor();
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('platform directories page, filter and administer from one bounded read', async () => {
  // Fifty-one reservations put a second page behind the bounded first one.
  for (let n = 0; n < 51; n += 1) {
    await headless('POST', '/platform/tenants/reservations', {
      slug: `page-${run}-${n}`,
      display_name: `Paged ${run} ${n}`,
      owner_email: 'paged@example.test',
    });
  }
  const suspendable = `suspend-${run}`;
  await headless('POST', '/platform/tenants', { slug: suspendable, display_name: `Suspend ${run}` });
  const { context, page, requests } = await visitor();
  try {
    await signIn(page);
    await workspacesPage(page);
    await page.getByText('50 shown').waitFor();

    // Opening a row reads nothing more, and the URL restores it.
    requests.length = 0;
    await openRow(page, `Suspend ${run}`);
    expect(platformCalls(requests)).toEqual([]);
    await page.getByRole('link', { name: 'Older' }).click();
    await page.waitForURL(/after=/);
    await page.getByRole('link', { name: 'Newest' }).waitFor();
    expect(await page.getByRole('complementary', { name: /details/ }).count(), 'a new page selects nothing').toBe(0);
    await page.goBack();
    await page.getByRole('complementary', { name: `Suspend ${run} details` }).waitFor();

    // Search and status filter the whole directory on the server and drop the cursor.
    await page.getByRole('link', { name: 'Older' }).click();
    await page.waitForURL(/after=/);
    requests.length = 0;
    await page.getByLabel('Search workspaces').fill(`SUSPEND-${run}`);
    await page.getByText('1 shown').waitFor();
    expect(page.url()).not.toContain('after=');
    expect(platformCalls(requests)).toEqual([`GET /platform/tenants?limit=50&q=SUSPEND-${run}`]);
    await page.getByRole('button', { name: /^Status/ }).click();
    await page.getByRole('option', { name: 'Failed' }).click();
    await page.getByText('No matching entries').waitFor();
    await page.getByRole('button', { name: /^Status/ }).click();
    await page.getByRole('option', { name: 'All statuses' }).click();

    await openRow(page, `Suspend ${run}`);
    const inspector = page.getByRole('complementary', { name: `Suspend ${run} details` });
    await inspector.getByRole('button', { name: 'Suspend' }).click();
    await dialog(page, `Suspend Suspend ${run}?`).getByRole('button', { name: 'Suspend' }).click();
    await inspector.getByText('Suspended', { exact: true }).waitFor();
    await inspector.getByRole('button', { name: 'Resume' }).click();
    await dialog(page, `Resume Suspend ${run}?`).getByRole('button', { name: 'Resume' }).click();
    await inspector.getByText('Active', { exact: true }).waitFor();

    // The deployment's own workspace offers no suspension.
    await page.getByLabel('Search workspaces').fill('');
    const system = (
      (await headless('GET', '/platform/tenants')) as { tenants: { display_name: string; slug: string; protected: boolean }[] }
    ).tenants.find((tenant) => tenant.protected);
    expect(system, 'the deployment has a protected workspace').toBeTruthy();
    await page.getByLabel('Search workspaces').fill(system!.slug);
    await openRow(page, system!.display_name);
    await page.getByText('Suspension is unavailable.').waitFor();
    expect(await page.getByRole('complementary').getByRole('button', { name: 'Suspend' }).count()).toBe(0);

    // A local administrator is registered with their password in one request, and can use it.
    await page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Admins' }).click();
    const nora = { name: `nora-${run}`, password: 'nora platform passphrase' };
    await page.getByRole('button', { name: 'Add admin' }).click();
    await page.getByLabel('Name', { exact: true }).fill(nora.name);
    await page.getByRole('button', { name: /^Sign-in method/ }).click();
    await page.getByRole('option', { name: 'Password' }).click();
    await page.getByLabel('Initial password').fill('short');
    await page.getByRole('button', { name: 'Create admin' }).click();
    await page.getByText('Use 15 to 128 characters.').waitFor();
    await page.getByLabel('Initial password').fill(nora.password);
    requests.length = 0;
    await page.getByRole('button', { name: 'Create admin' }).click();
    await page.getByText(`${nora.name} can now administer this deployment.`).waitFor();
    expect(platformCalls(requests).filter((call) => !call.startsWith('GET'))).toEqual(['POST /platform/admins']);

    const second = await visitor();
    try {
      await signIn(second.page, nora);
      // Suspending an administrator ends the session they already hold.
      await openRow(page, nora.name);
      await page.getByRole('complementary').getByRole('button', { name: 'Suspend' }).click();
      await dialog(page, `Suspend ${nora.name}?`).getByRole('button', { name: 'Suspend' }).click();
      await page.getByText(`${nora.name} is now suspended.`).waitFor();
      await second.page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Admins' }).click();
      await second.page.waitForURL(`${CONSOLE}/login?ended=true`);
    } finally {
      await second.context.close();
    }

    // The current administrator can sign out but not suspend themselves; the root key is not a browser account.
    await openRow(page, JORDAN.name);
    const self = page.getByRole('complementary', { name: `${JORDAN.name} details` });
    await self.getByRole('button', { name: 'Sign out' }).waitFor();
    expect(await self.getByRole('button', { name: 'Suspend' }).count()).toBe(0);
  } finally {
    await context.close();
  }
}, journeyTimeout);

const GIB = 1024 ** 3;

test("a platform operator raises a workspace's limit without resetting its use", async () => {
  const slug = `quota-${run}`;
  const name = `Northstar ${run}`;
  const made = (await headless('POST', '/platform/tenants', { slug, display_name: name })) as {
    tenant: { id: string };
    admin: { credential: string };
  };
  const policy = `/platform/tenants/${made.tenant.id}/policy`;
  type Policy = {
    revision: string;
    resources: Record<string, unknown>;
    budgets: { origin: string; resource: string; limiting: boolean; limit_bytes: number }[];
    usage: { ingress_month: { bytes: number } };
  };
  const stored = async () => (await headless('GET', policy)) as Policy;
  const storedText = async () =>
    (await fetch(fixture.origin + policy, { headers: { 'x-wyrd-access-token': `Bearer ${fixture.operator}` } })).text();
  // A limit this page never edits, past what a double holds exactly, so another operator restates it.
  const EXACT = '9007199254740993';
  const { rawJSON } = JSON as unknown as { rawJSON: (text: string) => unknown };
  const exactStorage = { bytes: rawJSON(EXACT), on_exhaustion: 'reject' };
  const operatorPut = async (change: Record<string, unknown>) => {
    const { revision, resources } = await stored();
    await headless('PUT', policy, { expected_revision: revision, resources: { ...resources, object_storage: exactStorage, ...change } });
  };
  /** Send one request to the workspace's own plane, as its administrator. */
  const asWorkspace = async (method: string, path: string, body?: unknown): Promise<unknown> => {
    const token = await exchangeApiKey(fixture.origin, made.admin.credential);
    const answer = await fetch(`${fixture.origin}/v1/tenants/${slug}/tenant/${path}`, {
      method,
      headers: { 'x-wyrd-access-token': `Bearer ${token}`, 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    expect(answer.ok, await answer.clone().text()).toBe(true);
    return answer.json();
  };
  /** Replace the workspace's own rules. */
  const workspacePut = async (resources: Record<string, unknown>) =>
    asWorkspace('PUT', 'policy/resources', { expected_revision: (await stored()).revision, resources });
  const monthly = (gib: number) => ({ period: 'calendar_month_utc', bytes: gib * GIB, on_exhaustion: 'reject' });
  expect((await fetch(`${fixture.clock}/quota/${made.tenant.id}`, { method: 'POST' })).status).toBe(204);
  await operatorPut({ member_limit: 50, default_retention: { amount: 30, unit: 'days' } });

  const { context, page } = await visitor();
  const uncaught: string[] = [];
  page.on('pageerror', (error) => uncaught.push(String(error)));
  const recorder = new SpaRequestRecorder(page, fixture.origin);
  const shots = process.env.WYRD_UI_VISUAL_OUT_DIR;
  if (shots) mkdirSync(shots, { recursive: true });
  const ingress = page.getByRole('button', { name: 'Edit monthly ingress limit' });
  const editor = page.getByRole('region', { name: 'Monthly ingress limit' });
  const limit = editor.getByLabel('New platform limit (GiB)');
  const applyButton = editor.getByRole('button', { name: 'Apply override' });
  /**
   * Once the page has settled, everything it sent since the last call, whatever
   * its path or outcome, was `expected`, one after another in `waves`, beside
   * modules and assets, and nothing left this origin.
   */
  const sentOnly = async (step: string, expected: readonly string[], waves = expected.length) => {
    await recorder.waitForSettled();
    const sent = recorder.all().filter(({ category }) => category !== 'module' && category !== 'asset');
    expect(sent.map(({ method, path, status }) => `${method} ${path} ${status}`), step).toEqual(expected);
    expect(computeWaves(sent).length, `${step}: waves`).toBe(waves);
    const { firstUsefulRenderMs, settledMs } = recorder.summary();
    console.info(`resources ${step}: ${sent.length} requests, first render ${firstUsefulRenderMs ?? '-'} ms, settled ${settledMs} ms`);
    recorder.reset();
  };
  const read = `GET ${policy} 200`;
  /** The view fits every width in both themes with its editor reachable. */
  const capture = async (study: string) => {
    for (const theme of ['dark', 'light'] as const) {
      await page.evaluate((dark) => document.documentElement.classList.toggle('dark', dark), theme === 'dark');
      for (const [width, height] of [
        [1440, 900],
        [1280, 800],
        [390, 844],
      ] as const) {
        await page.setViewportSize({ width, height });
        expect(await page.evaluate(() => document.documentElement.scrollWidth), `${study} ${theme} ${width}`).toBeLessThanOrEqual(width);
        if (shots) await page.screenshot({ path: join(shots, `${study}-${theme}-${width}.png`), animations: 'disabled' });
        await ingress.scrollIntoViewIfNeeded();
        expect(await ingress.isVisible()).toBe(true);
      }
    }
    await page.setViewportSize({ width: 1440, height: 900 });
  };
  try {
    await signIn(page);
    await workspacesPage(page);
    await page.getByLabel('Search workspaces').fill(slug);
    // The narrowed directory replaces the rows, and with them an open inspector.
    await page.getByText('1 shown').waitFor();
    await openRow(page, name);
    await recorder.waitForSettled();
    recorder.reset();
    await page.getByRole('link', { name: 'Resource limits' }).click();
    await heading(page, name);
    await ingress.getByText('5 GiB of 5 GiB').waitFor();
    recorder.markFirstUsefulRender();
    await ingress.getByText('At limit').waitFor();
    await ingress.getByText('Plan allowance').waitFor();
    await ingress.getByText(/^Measured .* UTC$/).waitFor();
    // Storage nobody measured is unknown, never an unused allowance.
    const storage = page.getByRole('button', { name: 'Edit standalone storage limit' });
    await storage.getByText('Unknown').waitFor();
    await sentOnly('warm entry', [read]);
    await page.reload();
    await ingress.getByText('5 GiB of 5 GiB').waitFor();
    recorder.markFirstUsefulRender();
    await sentOnly('cold entry', [`GET ${new URL(page.url()).pathname} 200`, 'GET /platform/browser/session 200', read]);

    // The preview is worked out without asking the server, and a limit under the plan cannot be sent.
    await ingress.click();
    expect(await limit.inputValue(), 'the editor starts from the current value').toBe('5');
    expect(await applyButton.isDisabled()).toBe(true);
    await limit.fill('8');
    await editor.getByText('3 GiB available after refresh at current usage.').waitFor();
    await sentOnly('editing', []);
    await capture('quota-edit');

    // Another operator saves first: nothing is saved here, and the entry needs a second look.
    await operatorPut({ bifrost_ingress: monthly(6) });
    await applyButton.click();
    await editor.getByText('Policy changed · Nothing saved').waitFor();
    await sentOnly('conflict', [`PUT ${policy} 409`]);
    expect((await stored()).resources.bifrost_ingress).toEqual(monthly(6));
    await capture('quota-conflict');
    await editor.getByRole('button', { name: 'Reload policy' }).click();
    await editor.getByText('Platform override').locator('..').getByText('6 GiB').waitFor();
    expect(await limit.inputValue(), 'the entry is kept').toBe('8');
    await sentOnly('reload after conflict', [read]);

    // Applying again asks for fresh proof when the server wants it, then changes only this limit.
    const before = await stored();
    await age('proof');
    await applyButton.click();
    const confirm = dialog(page, 'Confirm and apply override');
    await confirm.getByText('8 GiB total').waitFor();
    await confirm.getByLabel('Platform password').fill(JORDAN.password);
    await confirm.getByRole('button', { name: 'Confirm and save' }).click();
    await page.getByText('Policy saved. Enforcement updates as replicas refresh.').waitFor();
    await ingress.getByText('5 GiB of 8 GiB').waitFor();
    await ingress.getByText('Within limit').waitFor();
    await ingress.getByText('Platform override').waitFor();
    await sentOnly('confirmed change', [`PUT ${policy} 403`, 'POST /platform/browser/password/reauth 200', `PUT ${policy} 200`, read]);
    const after = await stored();
    expect(after.resources).toEqual({ ...before.resources, bifrost_ingress: monthly(8) });
    expect(await storedText(), 'an unrelated limit keeps every digit').toContain(`"bytes":${EXACT}`);
    expect(after.usage.ingress_month.bytes, 'use is not reset').toBe(before.usage.ingress_month.bytes);
    await capture('quota-saved');

    // A tighter workspace budget keeps blocking, and the preview says so before anything is sent.
    await workspacePut({ bifrost_ingress: monthly(5) });
    await page.reload();
    await ingress.getByText('Workspace budget').waitFor();
    await ingress.getByText('At limit').waitFor();
    await ingress.click();
    await limit.fill('10');
    await editor.getByText('5 GiB · Reject').waitFor();
    await editor.getByText('The workspace budget still blocks ingress.').waitFor();
    await capture('quota-blocked');
    await workspacePut({});

    // Removing the override previews and restores the plan's allowance.
    await page.reload();
    await ingress.click();
    await editor.getByRole('button', { name: 'Remove override' }).click();
    await editor.getByText('New writes will be blocked after policy refresh. Existing data stays intact.').waitFor();
    await capture('quota-remove');
    await editor.getByRole('button', { name: 'Remove override' }).click();
    await ingress.getByText('5 GiB of 5 GiB').waitFor();
    await ingress.getByText('Plan allowance').waitFor();
    expect((await stored()).resources).toEqual({ ...before.resources, bifrost_ingress: null });
    const subscription = page.getByRole('region', { name: 'Subscription' });
    expect(await subscription.count(), 'a workspace without a plan has no billing period').toBe(0);

    // Once the workspace pays for a plan, its period and what it paid show here, in the same one read.
    const quoted = (await asWorkspace('GET', 'subscription')) as { catalog_revision: string; policy_revision: string; quoted_at: string };
    const { checkout } = (await asWorkspace('POST', 'subscription', {
      request_id: crypto.randomUUID(),
      plan: 'team',
      catalog_revision: quoted.catalog_revision,
      expected_revision: quoted.policy_revision,
      quoted_at: quoted.quoted_at,
      acknowledge_shorter_retention: true,
    })) as { checkout: { url: string } };
    const settled = await fetch(`${checkout.url}/settle`, { method: 'POST', body: new URLSearchParams({ outcome: 'confirm' }), redirect: 'manual' });
    expect(settled.status).toBe(303);
    await recorder.waitForSettled();
    recorder.reset();
    await page.reload();
    await subscription.getByText('Subscription · Team').waitFor();
    await subscription.getByText('$49.00 of $49.00').waitFor();
    recorder.markFirstUsefulRender();
    await sentOnly('subscribed entry', [`GET ${new URL(page.url()).pathname} 200`, 'GET /platform/browser/session 200', read]);
    await capture('quota-subscribed');
    expect(uncaught, 'the page threw nothing').toEqual([]);
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('a shared provider is offered only after its exact revision is tested and turned on', async () => {
  const { context, page } = await visitor();
  const save = async (id: string) => {
    await page.getByRole('button', { name: /^(Set up|Replace) client$/ }).click();
    await page.getByLabel('Client ID').fill(id);
    await page.getByLabel('Client secret').fill('google-secret');
    await page.getByRole('button', { name: 'Save client' }).click();
    await page.getByRole('dialog').waitFor({ state: 'detached' });
  };
  const google = page.getByRole('group', { name: 'Provider' }).getByRole('button', { name: /^Google/ });
  const state = () => google.innerText();
  const turnOn = page.getByRole('button', { name: 'Turn on' });
  try {
    await signIn(page);
    await page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Sign-in providers' }).click();
    await expect.poll(state).toContain('Not configured');
    await page.getByRole('button', { name: 'Set up client' }).click();
    await dialog(page, 'Set up Google client').waitFor();
    expect(await page.getByText('Saving turns off Google sign-in').count(), 'nothing is on yet to turn off').toBe(0);
    await page.getByRole('button', { name: 'Cancel' }).click();
    await save('wyrd-google');
    await expect.poll(state).toContain('Untested');
    expect(await turnOn.isDisabled()).toBe(true);
    expect(await page.content()).not.toContain('google-secret');

    // Closing the window without signing in proves nothing.
    await context.route(`${provider.issuer}/authorize**`, () => {});
    let opening = context.waitForEvent('page');
    await page.getByRole('button', { name: 'Test sign-in' }).click();
    await (await opening).close();
    await context.unroute(`${provider.issuer}/authorize**`);
    await page.getByText('Finish signing in, then return to this window.').waitFor();
    expect(await state()).toContain('Untested');

    opening = context.waitForEvent('page');
    await page.getByRole('button', { name: 'Test sign-in' }).click();
    const popup = await opening;
    await popup.getByText('sign-in test passed').waitFor();
    // The server's own page tells the console; nobody returns to it or closes anything.
    await expect.poll(state).toContain('Tested · off');
    await popup.close();
    await turnOn.click();
    await dialog(page, 'Turn on Google?').getByRole('button', { name: 'Turn on' }).click();
    await expect.poll(state).toContain('Enabled');
    // The overview read before these changes counts the provider now.
    const nav = page.getByRole('navigation', { name: 'Platform' });
    await nav.getByRole('link', { name: 'Overview' }).click();
    await page.getByText('1 of 2 enabled').waitFor();
    await nav.getByRole('link', { name: 'Sign-in providers' }).click();

    // A replacement goes offline at once and starts untested.
    await page.getByRole('button', { name: 'Replace client' }).click();
    await page.getByText('Saving turns off Google sign-in').waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await save('wyrd-google-2');
    await expect.poll(state).toContain('Untested');
    expect(await turnOn.isDisabled()).toBe(true);
  } finally {
    await context.close();
  }
}, journeyTimeout);

/** The telemetry reads among `requests`. */
const telemetryCalls = (requests: readonly Request[]) => {
  const calls = platformCalls(requests);
  const count = (call: string) => calls.filter((each) => each === call).length;
  return {
    status: count('GET /platform/telemetry/status'),
    metrics: count('POST /platform/telemetry/metrics/query'),
    traces: count('POST /platform/telemetry/traces/search'),
    others: calls.length - count('GET /platform/telemetry/status') - count('POST /platform/telemetry/metrics/query') - count('POST /platform/telemetry/traces/search'),
  };
};

/** A free loopback port. */
const freePort = () =>
  new Promise<number>((resolve) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as AddressInfo;
      probe.close(() => resolve(port));
    });
  });

/**
 * Wait until every request of the page now open is answered and none has followed for a moment.
 * One a replaced page left behind, such as a font, may never be answered.
 */
async function settled(requests: readonly Request[]): Promise<void> {
  for (let seen = -1; seen !== requests.length; ) {
    seen = requests.length;
    const opened = requests.findLastIndex((request) => request.isNavigationRequest());
    await Promise.all(requests.slice(Math.max(opened, 0)).map((request) => request.response()));
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
}

const PERFORMANCE = `${fixture.observed.origin}/platform/ui/performance`;
/** A visible Performance page rereads its metrics this often. */
const REFRESH_MS = 15_000;

/** Choose one option of a labelled menu. */
async function choose(page: Page, menu: string, option: string): Promise<void> {
  await page.getByRole('button', { name: menu }).click();
  await page.getByRole('option', { name: option }).click();
}

const section = (page: Page, name: string) => page.getByRole('navigation', { name: 'Performance sections' }).getByRole('button', { name });
const samples = (page: Page) => page.getByRole('table', { name: 'Slowest sampled traces' });
const failures = (page: Page) => page.getByRole('table', { name: 'Unsuccessful runs' });

test('configured telemetry: a replica change and Back reload metrics alone; a range change reloads the view', async () => {
  const { context, page, requests } = await visitor();
  try {
    await signIn(page, JORDAN, fixture.observed.origin);
    // Every read asks for the same window, so a chart differs only by whose values it holds.
    await page.clock.setFixedTime(Date.now());

    // Overview lists the fleet and reads no trace.
    requests.length = 0;
    await page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Performance' }).click();
    const fleet = page.getByRole('table', { name: 'Replicas' });
    await fleet.waitFor();
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 1, metrics: 1, traces: 0, others: 0 });
    expect(await fleet.getByRole('button').allInnerTexts()).toEqual(['replica-a', 'replica-b']);
    const fleetRows = await fleet.locator('tbody').innerText();
    requests.length = 0;
    await fleet.getByRole('button', { name: 'replica-b' }).click();
    await page.waitForURL((url) => url.searchParams.get('replica') === 'replica-b');
    expect(await fleet.locator('tbody').innerText(), 'the fleet stays while the replica is read').toBe(fleetRows);
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 0, metrics: 1, traces: 0, others: 0 });
    expect(await fleet.getByRole('button').allInnerTexts()).toEqual(['replica-a', 'replica-b']);
    await page.goBack();
    await page.waitForURL((url) => !url.searchParams.has('replica'));

    // A subsystem reads its status alone, then metrics and slowest traces side by side.
    await settled(requests);
    const status = await holdResponse(page, requestTo('GET', '/platform/telemetry/status'));
    requests.length = 0;
    await section(page, 'Bifrost').click();
    expect((await status.fetched).status).toBe(200);
    await page.waitForTimeout(300);
    expect(telemetryCalls(requests), 'nothing is read before the status answers').toEqual({ status: 1, metrics: 0, traces: 0, others: 0 });
    const metrics = await holdResponse(page, requestTo('POST', '/platform/telemetry/metrics/query'));
    const traces = await holdResponse(page, requestTo('POST', '/platform/telemetry/traces/search'));
    status.release();
    // Both are in flight at once: neither answer has reached the page yet.
    await Promise.all([metrics.fetched, traces.fetched]);
    metrics.release();
    traces.release();
    await samples(page).waitFor();
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 1, metrics: 1, traces: 1, others: 0 });
    const rows = samples(page).locator('tbody tr');
    expect(await rows.count(), 'the five slowest').toBe(5);
    const ranked = (JSON.parse((await traces.fetched).body) as { traces: { duration_ns: number }[] }).traces.map((trace) => trace.duration_ns);
    expect(ranked).toEqual([...ranked].sort((a, b) => b - a));

    // A replica changes what every chart draws and nothing a table lists; Back restores the fleet's charts.
    for (const [name, chart, table] of [
      ['Memory', 'Process memory', 'Where memory is held'],
      ['Verification', 'Run attempts', 'Unsuccessful runs'],
      ['Gateway', 'Calls by outcome', 'Failures by adapter'],
      ['Bifrost', 'Gate requests', 'Refusals and failures'],
    ] as const) {
      await section(page, name).click();
      const drawn = async () => readSamples(page.getByRole('img', { name: chart, exact: true }));
      const listed = () => page.getByRole('table', { name: table }).locator('tbody').innerText();
      await page.getByRole('table', { name: table }).waitFor();
      await settled(requests);
      const [chartBefore, tableBefore] = [await drawn(), await listed()];
      expect(chartBefore.length, chart).toBeGreaterThan(30);
      await choose(page, 'Replica', 'replica-b');
      await page.waitForURL((url) => url.searchParams.get('replica') === 'replica-b');
      await settled(requests);
      const scoped = await drawn();
      expect(scoped.length, chart).toBe(chartBefore.length);
      expect(scoped, `${chart} follows the replica`).not.toEqual(chartBefore);
      expect(await listed(), `${table} stays fleet-wide`).toBe(tableBefore);
      await page.goBack();
      await page.waitForURL((url) => !url.searchParams.has('replica'));
      await settled(requests);
      expect(await drawn(), `${chart} after Back`).toEqual(chartBefore);
      expect(await listed()).toBe(tableBefore);
    }
    // The unsuccessful runs name their replica, so the table shows whose series it holds.
    await section(page, 'Verification').click();
    for (const name of ['replica-a', 'replica-b']) await failures(page).getByText(new RegExp(`${name}.errored`, 'i')).waitFor();
    await section(page, 'Bifrost').click();
    await samples(page).waitFor();
    await settled(requests);
    const before = await samples(page).locator('tbody').innerText();
    requests.length = 0;
    await choose(page, 'Replica', 'replica-b');
    await page.waitForURL((url) => url.searchParams.get('replica') === 'replica-b');
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 0, metrics: 1, traces: 0, others: 0 });
    const body = requests.find((request) => request.url().endsWith('/metrics/query'))?.postDataJSON() as { panels: { panel: string; replica?: string }[] };
    expect(body.panels.filter(({ replica }) => replica === undefined).map(({ panel }) => panel)).toEqual(['fleet_replicas', 'bifrost_refusals']);
    expect(body.panels.filter(({ replica }) => replica === 'replica-b').length).toBe(4);
    expect(body.panels.length).toBeLessThanOrEqual(16);
    expect(await samples(page).locator('tbody').innerText(), 'the slowest traces stay fleet-wide').toBe(before);

    requests.length = 0;
    await page.goBack();
    await page.waitForURL((url) => !url.searchParams.has('replica'));
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 0, metrics: 1, traces: 0, others: 0 });
    expect(await samples(page).locator('tbody').innerText()).toBe(before);

    // Opened directly on one replica, the failures still name every one.
    await page.goto(`${PERFORMANCE}?section=verification&replica=replica-b`);
    for (const name of ['replica-a', 'replica-b']) await failures(page).getByText(new RegExp(`${name}.errored`, 'i')).waitFor();
    await settled(requests);

    requests.length = 0;
    await choose(page, 'Range', 'Last 1 hour');
    await page.waitForURL((url) => url.searchParams.get('range') === '1h' && url.searchParams.get('replica') === 'replica-b');
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 1, metrics: 1, traces: 1, others: 0 });
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('unconfigured telemetry: the page says so and reads nothing more', async () => {
  const { context, page, requests } = await visitor();
  try {
    await signIn(page);
    await page.clock.install();
    requests.length = 0;
    await page.goto(`${CONSOLE}/performance?section=verification`);
    await page.getByText('No telemetry history is configured').waitFor();
    await settled(requests);
    expect(telemetryCalls(requests)).toMatchObject({ status: 1, metrics: 0, traces: 0 });
    for (const control of [page.getByRole('button', { name: 'Replica' }), page.getByRole('button', { name: 'Range' }), page.getByRole('navigation', { name: 'Performance sections' })]) {
      expect(await control.count()).toBe(0);
    }

    // Two refresh intervals pass, a replica is named in the address, and Back returns: nothing is read.
    requests.length = 0;
    await page.clock.runFor(2 * REFRESH_MS + 1_000);
    await page.evaluate(() => {
      history.pushState(history.state, '', `${location.href}&replica=replica-b`);
      dispatchEvent(new PopStateEvent('popstate', { state: history.state }));
    });
    await page.waitForURL((url) => url.searchParams.get('replica') === 'replica-b');
    await page.getByText('No telemetry history is configured').waitFor();
    await page.goBack();
    await page.waitForURL((url) => !url.searchParams.has('replica'));
    await page.getByText('No telemetry history is configured').waitFor();
    await page.clock.runFor(REFRESH_MS + 1_000);
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 0, metrics: 0, traces: 0, others: 0 });
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('a refused telemetry status reads nothing further until access returns', async () => {
  const { context, page, requests } = await visitor();
  try {
    await signIn(page, JORDAN, fixture.observed.origin);
    await page.clock.install();
    await page.goto(`${PERFORMANCE}?section=bifrost`);
    const retry = page.getByRole('button', { name: 'Retry' });
    const span = page.getByText('bifrost.gate.query', { exact: true });
    await samples(page).getByRole('link').first().click();
    await span.first().waitFor();
    const traceUrl = page.url();
    await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Bifrost' }).click();
    await samples(page).waitFor();
    await settled(requests);

    // Withdrawn while the page is open: the next refresh is refused, everything it showed goes, and it stops asking.
    await telemetryAccess('off');
    requests.length = 0;
    await page.clock.runFor(REFRESH_MS);
    await retry.waitFor();
    expect(await page.getByRole('table').count(), 'metrics and traces leave together').toBe(0);
    await page.clock.runFor(3 * REFRESH_MS);
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 0, metrics: 1, traces: 0, others: 0 });

    // The trace read before the withdrawal is not kept for Back: the server is asked, and refuses.
    const detail = await holdResponse(page, (request) => request.url().includes('/platform/telemetry/traces/'));
    await page.goBack();
    await page.waitForURL(traceUrl);
    await page.getByText('Loading trace spans…').waitFor();
    expect((await detail.fetched).status).toBe(403);
    expect(await span.count(), 'nothing of the trace is shown while the server decides').toBe(0);
    detail.release();
    await retry.waitFor();
    expect(await span.count()).toBe(0);
    await page.goForward();
    await page.waitForURL((url) => url.pathname.endsWith('/performance'));
    await retry.waitFor();
    expect(await page.getByRole('table').count()).toBe(0);
    await settled(requests);
    await telemetryAccess('on');
    requests.length = 0;
    await retry.click();
    await samples(page).waitFor();
    await settled(requests);
    expect(telemetryCalls(requests), 'recovery starts from the status').toEqual({ status: 1, metrics: 1, traces: 1, others: 0 });

    // Refused by the trace search alone: the metrics still on their way are cancelled and never polled again.
    const metrics = await holdResponse(page, requestTo('POST', '/platform/telemetry/metrics/query'));
    const search = await holdRequest(page, requestTo('POST', '/platform/telemetry/traces/search'));
    requests.length = 0;
    await section(page, 'Gateway').click();
    expect((await metrics.fetched).status).toBe(200);
    await search.arrived;
    await telemetryAccess('off');
    search.release();
    await retry.waitFor();
    expect(await metrics.outcome).toBe('aborted');
    metrics.release();
    await page.clock.runFor(3 * REFRESH_MS);
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 1, metrics: 1, traces: 1, others: 0 });
    expect(await page.getByRole('table').count()).toBe(0);
    await telemetryAccess('on');
    await retry.click();
    await page.getByRole('table', { name: 'Failures by adapter' }).waitFor();
    await settled(requests);

    // Withdrawn before a view is entered: its status is refused and nothing follows.
    await telemetryAccess('off');
    requests.length = 0;
    const refused = page.waitForResponse((response) => response.url().endsWith('/platform/telemetry/status'));
    await section(page, 'Memory').click();
    expect((await refused).status()).toBe(403);
    await expect.poll(() => samples(page).count(), { message: 'withdrawn data leaves the page' }).toBe(0);
    await settled(requests);
    expect(telemetryCalls(requests)).toMatchObject({ status: 1, metrics: 0, traces: 0 });
    expect(await page.getByRole('table').count()).toBe(0);
    await telemetryAccess('on');
    await page.reload();
    await page.getByRole('heading', { level: 2, name: 'Slowest sampled traces' }).waitFor();
    await page.getByRole('table', { name: 'Where memory is held' }).waitFor();
  } finally {
    await telemetryAccess('off').then(() => telemetryAccess('on'));
    await context.close();
  }
}, journeyTimeout);

test('a visible page refreshes metrics alone, never twice at once and never while hidden', async () => {
  // Playwright keeps every page it manages visible. Attached without its defaults, Chromium hides a tab
  // that goes behind another, as it does for a person.
  const port = await freePort();
  const full = await chromium.launch({ channel: 'chromium', args: [`--remote-debugging-port=${port}`, '--window-size=1440,900'] });
  const attached = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { noDefaults: true });
  const context = attached.contexts()[0];
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  const requests: Request[] = [];
  page.on('request', (request) => requests.push(request));
  const visibility = () => page.evaluate(() => document.visibilityState);
  try {
    await signIn(page, JORDAN, fixture.observed.origin);
    await page.clock.install();
    await page.goto(`${PERFORMANCE}?section=bifrost`);
    await samples(page).waitFor();
    await settled(requests);
    const before = await samples(page).locator('tbody').innerText();

    requests.length = 0;
    const slow = await holdResponse(page, requestTo('POST', '/platform/telemetry/metrics/query'));
    await page.clock.runFor(REFRESH_MS);
    await slow.fetched;
    await page.clock.runFor(3 * REFRESH_MS);
    expect(telemetryCalls(requests), 'a slow refresh is never overtaken').toEqual({ status: 0, metrics: 1, traces: 0, others: 0 });
    slow.release();
    expect(await slow.outcome).toBe('received');
    await settled(requests);

    requests.length = 0;
    await page.clock.runFor(REFRESH_MS);
    await expect.poll(() => telemetryCalls(requests).metrics).toBe(1);
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 0, metrics: 1, traces: 0, others: 0 });
    expect(await samples(page).locator('tbody').innerText()).toBe(before);

    const other = await context.newPage();
    await other.bringToFront();
    await expect.poll(visibility).toBe('hidden');
    await settled(requests);
    requests.length = 0;
    await page.clock.runFor(4 * REFRESH_MS);
    await settled(requests);
    expect(telemetryCalls(requests), 'a hidden page reads nothing').toEqual({ status: 0, metrics: 0, traces: 0, others: 0 });
    // Coming back reads nothing by itself, after a long absence or a short one; the schedule does.
    await page.bringToFront();
    await expect.poll(visibility).toBe('visible');
    for (const absence of ['long', 'short']) {
      await settled(requests);
      expect(telemetryCalls(requests), `returning after a ${absence} absence`).toEqual({ status: 0, metrics: 0, traces: 0, others: 0 });
      await page.clock.runFor(REFRESH_MS);
      await expect.poll(() => telemetryCalls(requests).metrics).toBe(1);
      await settled(requests);
      expect(telemetryCalls(requests), 'the next scheduled refresh').toEqual({ status: 0, metrics: 1, traces: 0, others: 0 });
      await other.bringToFront();
      await expect.poll(visibility).toBe('hidden');
      requests.length = 0;
      await page.bringToFront();
      await expect.poll(visibility).toBe('visible');
    }
    await settled(requests);
    expect(telemetryCalls(requests)).toEqual({ status: 0, metrics: 0, traces: 0, others: 0 });
  } finally {
    await attached.close();
    await full.close();
  }
}, journeyTimeout);

test('an operational trace opens and returns with no customer data in any answer or view', async () => {
  const { context, page, requests } = await visitor();
  const bodies: Promise<string>[] = [];
  const collect = (response: Response) => {
    if (new URL(response.url()).pathname.startsWith('/platform/telemetry/')) bodies.push(response.text());
  };
  page.on('response', collect);
  const workspaceReads: string[] = [];
  page.on('request', (request) => {
    if (/^\/(v1|auth|t)\//.test(new URL(request.url()).pathname)) workspaceReads.push(request.url());
  });
  /** Every value the customer's work carried, in what the server sent or what the page holds. */
  const clean = (text: string, where: string) => {
    for (const [at, value] of fixture.observed.customer.entries()) expect(text.includes(value), `${where} holds customer value ${at}`).toBe(false);
  };
  try {
    await signIn(page, JORDAN, fixture.observed.origin);
    await page.goto(`${PERFORMANCE}?section=bifrost&range=1h&replica=replica-b`);
    await samples(page).waitFor();
    await settled(requests);
    clean(await page.content(), 'the slowest traces');
    const opened = samples(page).getByRole('link').last();
    await opened.scrollIntoViewIfNeeded();
    const left = await page.locator('main').evaluate((main) => main.scrollTop);
    const traceId = (await opened.getAttribute('href'))?.match(/traces\/([0-9a-f]{32})/)?.[1];
    expect(traceId).toBeTruthy();

    requests.length = 0;
    await opened.click();
    await page.waitForURL((url) => url.pathname.endsWith(`/performance/traces/${traceId}`));
    await page.getByText('Platform spans only').waitFor();
    await page.getByText('bifrost.gate.query', { exact: true }).first().waitFor();
    await settled(requests);
    expect(platformCalls(requests)).toEqual([`GET /platform/telemetry/traces/${traceId}`]);
    for (const view of ['Waterfall', 'Tree', 'Graph']) {
      await page.getByRole('navigation', { name: 'Trace views' }).getByRole('button', { name: view }).click();
      clean(await page.content(), `the ${view} view`);
    }

    await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Bifrost' }).click();
    await page.waitForURL((url) => url.pathname.endsWith('/performance'));
    const query = new URL(page.url()).searchParams;
    expect([query.get('section'), query.get('range'), query.get('replica')]).toEqual(['bifrost', '1h', 'replica-b']);
    await samples(page).waitFor();
    await expect.poll(() => page.locator('main').evaluate((main) => main.scrollTop)).toBe(left);

    await settled(requests);
    page.off('response', collect);
    expect(bodies.length).toBeGreaterThanOrEqual(5);
    for (const body of await Promise.all(bodies)) clean(body, 'a server answer');
    expect(workspaceReads).toEqual([]);

    // The customer's own exported trace does not exist here.
    const customerTrace = fixture.observed.customer.find((value) => /^[0-9a-f]{32}$/.test(value));
    const missing = page.waitForResponse((response) => response.url().endsWith(`/platform/telemetry/traces/${customerTrace}`));
    await page.goto(`${PERFORMANCE}/traces/${customerTrace}`);
    expect((await missing).status()).toBe(404);
  } finally {
    await context.close();
  }
}, journeyTimeout);

test('platform pages fit the approved studies in both themes and at every width', async () => {
  const { context, page } = await visitor();
  const shots = process.env.WYRD_UI_VISUAL_OUT_DIR;
  if (shots) mkdirSync(shots, { recursive: true });
  /** The page never scrolls sideways, and its named content stays on screen. */
  const capture = async (study: string, visible: () => Promise<boolean>) => {
    for (const theme of ['dark', 'light'] as const) {
      await page.evaluate((dark) => document.documentElement.classList.toggle('dark', dark), theme === 'dark');
      for (const [width, height] of [
        [1440, 900],
        [1280, 800],
        [390, 844],
      ] as const) {
        await page.setViewportSize({ width, height });
        expect(await page.evaluate(() => document.documentElement.scrollWidth), `${study} ${theme} ${width}`).toBeLessThanOrEqual(width);
        if (shots) await page.screenshot({ path: join(shots, `${study}-${theme}-${width}.png`), animations: 'disabled' });
        await expect.poll(visible, { message: `${study} ${theme} ${width}` }).toBe(true);
      }
    }
    await page.setViewportSize({ width: 1440, height: 900 });
  };
  const h1 = () => page.getByRole('heading', { level: 1 }).isVisible();
  try {
    await page.goto(`${CONSOLE}/login`);
    await page.getByLabel('Username').waitFor();
    await capture('platform-auth', () => page.getByRole('button', { name: 'Sign in', exact: true }).isVisible());
    await signIn(page);
    await capture('platform-overview', h1);
    await page.getByRole('button', { name: 'Edit settings' }).click();
    await capture('platform-overview-edit', () => page.getByRole('button', { name: 'Save settings' }).isVisible());
    await age('proof');
    await page.getByLabel('Workspaces per person').fill('9');
    await page.getByRole('button', { name: 'Save settings' }).click();
    const confirm = dialog(page, 'Confirm and save settings');
    await confirm.waitFor();
    await capture('platform-auth-confirm', () => confirm.getByRole('button', { name: 'Confirm and save' }).isVisible());
    await confirm.getByRole('button', { name: 'Cancel' }).click();
    for (const [path, study] of [
      ['/tenants', 'platform-directory'],
      ['/admins', 'platform-directory-admins'],
    ] as const) {
      await page.goto(CONSOLE + path);
      await page.getByRole('button', { name: /^Inspect/ }).first().click();
      const details = page.getByRole('complementary', { name: /details$/ });
      await details.waitFor();
      await capture(study, () => details.isVisible());
      await page.setViewportSize({ width: 390, height: 844 });
      expect(await page.getByRole('table').isVisible(), 'a narrow selection replaces the list').toBe(false);
      await page.getByRole('button', { name: 'Close details' }).click();
      await page.getByRole('table').waitFor();
      await page.setViewportSize({ width: 1440, height: 900 });
    }
    for (const [path, study] of [
      ['/providers', 'platform-config-providers'],
      ['/mail', 'platform-config-mail'],
    ] as const) {
      await page.goto(CONSOLE + path);
      await page.getByRole('heading', { level: 2 }).first().waitFor();
      await capture(study, h1);
    }

    await signIn(page, JORDAN, fixture.observed.origin);
    for (const [search, study] of [
      ['', 'performance-overview'],
      ['?replica=replica-b', 'performance-overview-replica'],
      ['?section=memory', 'performance-memory'],
      ['?section=verification', 'performance-verification'],
      ['?section=bifrost', 'performance-bifrost'],
      ['?section=bifrost&replica=replica-b', 'performance-bifrost-replica'],
      ['?section=gateway', 'performance-gateway'],
    ] as const) {
      await page.goto(PERFORMANCE + search);
      await page.getByText('Reading…').first().waitFor({ state: 'detached' });
      await page.getByRole('table').first().waitFor();
      await capture(study, h1);
    }
    await page.goto(`${PERFORMANCE}?section=bifrost`);
    await samples(page).scrollIntoViewIfNeeded();
    await capture('performance-samples', () => samples(page).isVisible());
    await samples(page).getByRole('link').first().click();
    await page.getByText('Platform spans only').waitFor();
    const trace = page.url();
    for (const view of ['waterfall', 'tree', 'graph'] as const) {
      await page.goto(`${trace}${view === 'waterfall' ? '' : `&view=${view}`}`);
      await page.getByText('bifrost.gate.query', { exact: true }).first().waitFor();
      await capture(`performance-trace-${view}`, h1);
    }
    await page.goto(CONSOLE);

    // Narrow navigation opens as a dialog, closes on Escape and returns focus.
    await page.setViewportSize({ width: 390, height: 844 });
    const menu = page.getByRole('button', { name: 'Navigation' });
    await menu.click();
    await dialog(page, 'Navigation').getByRole('link', { name: 'Workspaces' }).waitFor();
    await page.keyboard.press('Escape');
    await expect.poll(() => menu.evaluate((button) => button === document.activeElement)).toBe(true);
  } finally {
    await context.close();
  }
}, journeyTimeout);
