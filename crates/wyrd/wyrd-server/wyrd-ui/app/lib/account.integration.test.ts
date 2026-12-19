/** Drive Account directly on the bound Rust origin without the board proxy or Node host. */
import { chromium, type Page, type Route } from 'playwright';
import { expect, test } from 'vitest';
import { browserContext } from './board-test-support';
import { SpaRequestRecorder } from './spa-recorder';

type Fixture = { server: string; humanPassword: string; tenants: [{ key: string; service: string }, ...unknown[]] };

async function signInOnPage(page: Page, server: string, tenantKey: string, username: string, password: string, nextPath: string) {
  await page.goto(new URL(nextPath, server).href);
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password').fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await expect.poll(() => new URL(page.url()).pathname).toBe(nextPath);
}

test('Workspace shell keeps navigation and content within the viewport', async () => {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    const errors: string[] = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const tenant = fixture.tenants[0];
    const username = `${tenant.service}-human`;
    const account = new URL(`/t/${tenant.key}/settings/account`, fixture.server);
    const profile = new URL(`/v1/tenants/${tenant.key}/principals/me`, fixture.server);
    let profileReads = 0;
    page.on('request', (request) => {
      if (request.url() === profile.href && request.method() === 'GET') profileReads++;
    });
    const entry = await page.goto(account.href);
    expect(entry?.status()).toBe(200);
    await page.getByLabel('Username').fill(username);
    await page.getByLabel('Password').fill(fixture.humanPassword);
    const [response] = await Promise.all([
      page.waitForResponse(profile.href),
      page.getByRole('button', { name: 'Sign in', exact: true }).click(),
    ]);
    expect(response.status()).toBe(200);
    expect(await response.json()).toMatchObject({ tenant: tenant.key, username });
    await expect.poll(() => page.locator('main').innerText()).toContain(username);
    expect(page.url()).toBe(account.href);
    expect(profileReads).toBe(1);
    const fonts = await page.evaluate(async () => {
      const names = ['Inter', 'IBM Plex Mono', 'Caprasimo'];
      return Promise.all(names.map(async (name) => (await document.fonts.load(`14px "${name}"`, 'Wyrd')).length > 0));
    });
    expect(fonts).toEqual([true, true, true]);
    const dark = () => page.evaluate(() => document.documentElement.classList.contains('dark'));
    const initial = await dark();
    for (const mode of [initial, !initial]) {
      await page.setViewportSize(browserContext.viewport);
      if (mode !== initial) {
        await page.getByRole('button', { name: /^Signed in as / }).click();
        await page.getByRole('button', { name: /Switch to (light|dark) mode/ }).click();
        await page.keyboard.press('Escape');
      }
      await expect.poll(dark).toBe(mode);
      for (const width of [1440, 1280, 390]) {
        await page.setViewportSize({ width, height: 900 });
        await page.evaluate(() => document.fonts.ready.then(() => true));
        expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
        const toggle = page.getByRole('button', { name: 'Navigation', exact: true });
        if (width < 1280) {
          await toggle.focus();
          await page.keyboard.press('Enter');
          await expect.poll(() => toggle.getAttribute('aria-expanded')).toBe('true');
        }
        const rail = page.getByRole('navigation').filter({ has: page.getByRole('link', { name: 'Verify', exact: true }) }).first();
        for (const name of ['Home', 'Registry', 'Verify', 'Review', 'Observe', 'Gateway', 'Bifrost', 'Settings']) {
          expect(await rail.getByRole('link', { name, exact: true }).isVisible(), name).toBe(true);
        }
        if (width < 1280) {
          await page.keyboard.press('Escape');
          await expect.poll(() => toggle.getAttribute('aria-expanded')).toBe('false');
          continue;
        }
        // The links may be inset inside the full-height rail.
        const railWidth = await rail.evaluate((nav) => {
          for (let element: Element | null = nav; element; element = element.parentElement) {
            const box = element.getBoundingClientRect();
            if (box.left === 0 && box.top === 0 && box.bottom >= innerHeight) return box.width;
          }
          return null;
        });
        expect.soft(railWidth).toBe(56);
        const body = await page.evaluate(() => [getComputedStyle(document.body).fontFamily, getComputedStyle(document.body).fontSize]);
        expect.soft(body[0]).toContain('Inter');
        expect.soft(body[1]).toBe('14px');
      }
    }
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Account cold load issues one session read then four parallel requests with zero Bifrost or count reads', async () => {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
  const tenant = fixture.tenants[0];
  const username = `${tenant.service}-human`;
  const accountPath = `/t/${tenant.key}/settings/account`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    // Establish session cookie first so login traffic does not skew the cold-load measurement.
    const setupPage = await context.newPage();
    await signInOnPage(setupPage, fixture.server, tenant.key, username, fixture.humanPassword, accountPath);
    await setupPage.close();

    // Fresh tab with empty Query cache and active recorder before navigation.
    const page = await context.newPage();
    const isApi = (_method: string, path: string) =>
      path.startsWith('/auth/browser/') || path.startsWith(`/v1/tenants/${tenant.key}/`);
    const recorder = new SpaRequestRecorder(page, fixture.server, isApi);

    const held: Route[] = [];
    const matchers = [
      (path: string) => path === `/v1/tenants/${tenant.key}/principals/me`,
      (path: string) => new RegExp(`^/v1/tenants/${tenant.key}/principals/[^/]+/credentials\\?limit=50$`).test(path),
      (path: string) => path === `/auth/browser/methods?tenant=${tenant.key}`,
      (path: string) => path === '/auth/browser/session',
    ];
    let releaseAll!: () => void;
    const allFourArrived = new Promise<void>((resolve) => {
      releaseAll = resolve;
    });
    const arrived = new Set<number>();

    await page.route('**/*', async (route) => {
      const url = new URL(route.request().url());
      if (url.origin !== new URL(fixture.server).origin) {
        await route.continue();
        return;
      }
      const path = `${url.pathname}${url.search}`;
      const slot = matchers.findIndex((match) => match(path));
      if (slot !== -1) {
        held.push(route);
        arrived.add(slot);
        if (arrived.size === matchers.length) releaseAll();
        await allFourArrived;
      }
      await route.continue();
    });

    const nav = page.goto(new URL(accountPath, fixture.server).href);
    await allFourArrived;
    expect(arrived.size).toBe(4);
    await nav;
    await expect.poll(() => page.locator('main').innerText()).toContain(username);

    const entries = recorder.all();
    expect(recorder.count('GET', `/auth/browser/session?tenant=${tenant.key}`)).toBe(1);
    expect(recorder.count('GET', `/v1/tenants/${tenant.key}/principals/me`)).toBe(1);
    expect(recorder.count('GET', `/auth/browser/methods?tenant=${tenant.key}`)).toBe(1);
    expect(recorder.count('GET', '/auth/browser/session')).toBe(1);
    expect(entries.filter((entry) => new RegExp(`^/v1/tenants/${tenant.key}/principals/[^/]+/credentials\\?limit=50$`).test(entry.path))).toHaveLength(1);
    expect(entries.some((entry) => entry.path.includes('/query') || entry.path.includes('/access/counts'))).toBe(false);

    // Exactly two waves: preceding session request, then all four parallel Account reads.
    expect(recorder.waves(50)).toHaveLength(2);
    expect(recorder.waves(50)[1].requests).toHaveLength(4);

    // Storage never holds credentials or remote workspace data.
    const stored = await page.evaluate(() => ({
      local: Object.keys(localStorage),
      session: Object.keys(sessionStorage),
    }));
    expect(stored.local.every((key) => key.startsWith('wyrd-theme') || key.startsWith('wyrd-sidebar-'))).toBe(true);
    expect(stored.session).toEqual([]);

    recorder.dispose();
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Account personal API key creation enforces 30-day default, explicit scopes, one-time display, and revocation', async () => {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
  const tenant = fixture.tenants[0];
  const username = `${tenant.service}-human`;
  const accountPath = `/t/${tenant.key}/settings/account`;
  const keyName = `spa-account-key-${Date.now()}`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    await signInOnPage(page, fixture.server, tenant.key, username, fixture.humanPassword, accountPath);
    await expect.poll(() => page.locator('main').innerText()).toContain(username);

    await page.getByRole('button', { name: 'Create key', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await dialog.waitFor();
    const daysInput = dialog.getByLabel(/Expires after/);
    expect(await daysInput.inputValue()).toBe('30');
    expect(await daysInput.getAttribute('min')).toBe('1');
    expect(await daysInput.getAttribute('max')).toBe('365');
    expect(await dialog.locator('input[name="permission"]:checked').count()).toBe(0);

    await dialog.getByLabel('Name', { exact: true }).fill(keyName);
    await dialog.locator('input[name="permission"]').first().check();
    await dialog.getByRole('button', { name: 'Create key', exact: true }).click();

    const secretBox = page.locator('[data-secret]');
    await secretBox.waitFor();
    const secret = (await secretBox.textContent()) ?? '';
    expect(secret.length).toBeGreaterThan(10);

    // Reload never brings the secret back and never writes it to storage or URL.
    await page.reload();
    await expect.poll(() => page.locator('main').innerText()).toContain(keyName);
    expect(await page.locator('[data-secret]').count()).toBe(0);
    expect(page.url()).not.toContain(secret);
    const leaked = await page.evaluate(
      (value) => JSON.stringify(localStorage).includes(value) || JSON.stringify(sessionStorage).includes(value),
      secret,
    );
    expect(leaked).toBe(false);

    // Revoke uses its own confirmation dialog.
    await page.getByRole('button', { name: `Revoke ${keyName}` }).click();
    const confirmDialog = page.getByRole('dialog');
    await confirmDialog.waitFor();
    await confirmDialog.getByRole('button', { name: 'Confirm revoke', exact: true }).click();
    await expect.poll(() => page.locator('main').innerText()).toContain('Key revoked');
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Entry routes stay on origin, reject browser API keys, and preserve dirty state on stale chunk errors', async () => {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
  const tenant = fixture.tenants[0];
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    const errors: string[] = [];
    page.on('pageerror', (error) => errors.push(error.message));

    await page.goto(new URL('/', fixture.server).href);
    await page.getByLabel('Workspace').fill(`https://elsewhere.example/t/${tenant.key}/settings/account`);
    await page.getByRole('button', { name: 'Continue to sign-in', exact: true }).click();
    await expect.poll(() => page.url()).toBe(new URL(`/t/${tenant.key}/login`, fixture.server).href);
    expect(await page.content()).not.toContain('login/api-key');

    // Dirty form survives vite:preloadError without an automatic reload.
    await page.getByLabel('Username').fill('dirty-user-draft');
    await page.evaluate(() => {
      window.dispatchEvent(new Event('vite:preloadError', { cancelable: true }));
    });
    const banner = page.getByRole('region', { name: 'Application update available' });
    await banner.waitFor();
    expect(await banner.getByRole('button', { name: 'Reload', exact: true }).isVisible()).toBe(true);
    expect(await page.getByLabel('Username').inputValue()).toBe('dirty-user-draft');

    // Remaining entry routes render cleanly without page errors.
    for (const path of ['/signup', '/workspaces', `/t/${tenant.key}/signup`, `/t/${tenant.key}/reset`, `/t/${tenant.key}/contact/verify`]) {
      const response = await page.goto(new URL(path, fixture.server).href);
      expect(response?.status(), path).toBe(200);
      await expect.poll(() => page.locator('h1').innerText()).not.toBe('');
    }
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Cross-tab logout clears matching tenant only and leaves unrelated tenant sessions untouched', async () => {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
  const tenant = fixture.tenants[0];
  const username = `${tenant.service}-human`;
  const accountPath = `/t/${tenant.key}/settings/account`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    await signInOnPage(page, fixture.server, tenant.key, username, fixture.humanPassword, accountPath);
    await expect.poll(() => page.locator('main').innerText()).toContain(username);

    // Event for another tenant is ignored.
    await page.evaluate(() => {
      const channel = new BroadcastChannel('wyrd-session-events');
      channel.postMessage({ tenant: 'other-workspace', event: 'logout', nonce: 'other-1' });
      channel.close();
    });
    await page.waitForTimeout(150);
    expect(await page.locator('main').innerText()).toContain(username);

    // Event for this tenant hides, clears, and reconciles against the server.
    const sessionCheck = page.waitForResponse((response) => {
      const url = new URL(response.url());
      return url.pathname === '/auth/browser/session' && url.searchParams.get('tenant') === tenant.key;
    });
    await page.evaluate((key) => {
      const channel = new BroadcastChannel('wyrd-session-events');
      channel.postMessage({ tenant: key, event: 'logout', nonce: 'same-1' });
      channel.close();
    }, tenant.key);
    expect((await sessionCheck).status()).toBe(200);
    await expect.poll(() => page.locator('main').innerText()).toContain(username);
  } finally {
    await chrome.close();
  }
}, 120_000);
