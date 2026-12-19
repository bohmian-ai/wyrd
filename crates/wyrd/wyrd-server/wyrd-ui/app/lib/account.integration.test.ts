/** Drive Account directly on the bound Rust origin without the board proxy or Node host. */
import { chromium, type Page } from 'playwright';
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
    // Verify shell geometry and controls (56px rail, 208px sidebar, 48px header, 24px status bar).
    await setupPage.setViewportSize({ width: 1440, height: 900 });
    await setupPage.locator('aside[aria-label="Product rail"]').waitFor();
    const geometry = await setupPage.evaluate(() => {
      const rail = document.querySelector('aside[aria-label="Product rail"]')?.getBoundingClientRect();
      const sidebar = document.querySelector('aside[aria-label="Workspace sidebar"]')?.getBoundingClientRect();
      const header = document.querySelector('header')?.getBoundingClientRect();
      const status = document.querySelector('footer[aria-label="Status bar"]')?.getBoundingClientRect();
      return {
        railWidth: rail?.width ?? 0,
        sidebarWidth: sidebar?.width ?? 0,
        headerHeight: header?.height ?? 0,
        statusHeight: status?.height ?? 0,
      };
    });
    expect(geometry.railWidth).toBe(56);
    expect(geometry.sidebarWidth).toBe(208);
    expect(geometry.headerHeight).toBe(48);
    expect(geometry.statusHeight).toBe(24);
    expect(await setupPage.getByTestId('sidebar-recent').innerText()).toContain('No recent items');
    // Keyboard resize sidebar and filter navigation without extra backend reads.
    const separator = setupPage.getByRole('separator', { name: 'Resize sidebar' });
    await separator.focus();
    await setupPage.keyboard.press('ArrowRight');
    await expect.poll(async () => (await setupPage.locator('aside[aria-label="Workspace sidebar"]').boundingBox())?.width ?? 0).toBe(224);
    await setupPage.keyboard.press('ArrowLeft');
    await setupPage.getByPlaceholder('Filter…').fill('Account');
    expect(await setupPage.locator('aside[aria-label="Workspace sidebar"]').getByRole('link', { name: 'Account', exact: true }).isVisible()).toBe(true);
    expect(await setupPage.locator('aside[aria-label="Workspace sidebar"]').getByRole('link', { name: 'Home', exact: true }).count()).toBe(0);
    await setupPage.getByPlaceholder('Filter…').fill('');
    await setupPage.getByRole('button', { name: 'Collapse sidebar', exact: true }).click();
    await expect.poll(() => setupPage.locator('aside[aria-label="Workspace sidebar"]').count()).toBe(0);
    await setupPage.getByRole('button', { name: 'Expand sidebar', exact: true }).click();
    await expect.poll(() => setupPage.locator('aside[aria-label="Workspace sidebar"]').count()).toBe(1);
    await setupPage.close();

    // Fresh tab with empty Query cache and active recorder before navigation.
    const page = await context.newPage();
    const isApi = (_method: string, path: string) =>
      path.startsWith('/auth/browser/') || path.startsWith(`/v1/tenants/${tenant.key}/`);
    const recorder = new SpaRequestRecorder(page, fixture.server, isApi);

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
      if (new RegExp(`^/v1/tenants/${tenant.key}/principals/[^/]+/credentials\\?limit=50&cursor=page-2$`).test(path)) {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ credentials: [], next_cursor: null }),
        });
        return;
      }
      const slot = matchers.findIndex((match) => match(path));
      if (slot !== -1) {
        arrived.add(slot);
        if (arrived.size === matchers.length) releaseAll();
        await allFourArrived;
        if (slot === 1) {
          // Supply a second-page cursor so pagination repeats only the credentials request.
          const real = await route.fetch();
          const json = (await real.json()) as { credentials: unknown[]; next_cursor: string | null };
          await route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ ...json, next_cursor: 'page-2' }),
          });
          return;
        }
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

    // Strict non-overlapping waves: preceding session request, then all four parallel Account reads.
    const waves = recorder.waves(0);
    expect(waves).toHaveLength(2);
    expect(waves[1].requests).toHaveLength(4);

    // Credential cursor pagination repeats ONLY the credentials request.
    recorder.reset();
    await page.getByRole('link', { name: 'Older keys', exact: true }).click();
    await expect.poll(() => new URL(page.url()).searchParams.get('after')).toBe('page-2');
    await expect.poll(() => recorder.all().length).toBe(1);
    expect(recorder.all()[0].path).toMatch(/\/credentials\?limit=50&cursor=page-2$/);
    expect(recorder.count('GET', `/v1/tenants/${tenant.key}/principals/me`)).toBe(0);
    expect(recorder.count('GET', `/auth/browser/methods?tenant=${tenant.key}`)).toBe(0);
    expect(recorder.count('GET', '/auth/browser/session')).toBe(0);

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

test('Entry routes stay on origin, reject browser API keys, and preserve dirty state on real missing chunk errors', async () => {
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

    // Concrete entry route checks.
    const routeChecks: Array<[string, string]> = [
      ['/signup', 'Create a workspace'],
      ['/workspaces', 'Find your workspaces'],
      [`/t/${tenant.key}/signup`, `Join ${tenant.key}`],
      [`/t/${tenant.key}/reset`, `Reset your ${tenant.key} password`],
      [`/t/${tenant.key}/contact/verify`, 'Verify your recovery email'],
    ];
    for (const [path, heading] of routeChecks) {
      const response = await page.goto(new URL(path, fixture.server).href);
      expect(response?.status(), path).toBe(200);
      await expect.poll(() => page.locator('h1').innerText()).toContain(heading);
    }

    // Real missing lazy chunk triggers vite:preloadError while preserving dirty input without auto-reload.
    await signInOnPage(page, fixture.server, tenant.key, `${tenant.service}-human`, fixture.humanPassword, `/t/${tenant.key}/settings/account`);
    await page.getByPlaceholder('Filter…').fill('dirty-sidebar-draft');
    await page.route('**/assets/PlaceholderPage-*.js', (route) => route.fulfill({ status: 404, body: 'missing chunk' }));
    const initialHref = page.url();
    await page.getByRole('link', { name: 'Registry', exact: true }).click();
    const banner = page.getByRole('region', { name: 'Application update available' });
    await banner.waitFor();
    expect(await banner.getByRole('button', { name: 'Reload', exact: true }).isVisible()).toBe(true);
    expect(await page.getByPlaceholder('Filter…').inputValue()).toBe('dirty-sidebar-draft');
    expect(page.url()).toBe(initialHref);
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Real cross-tab logout reconciles sibling tab, resource refusal evicts only that section, and BFCache rechecks session', async () => {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
  const tenant = fixture.tenants[0];
  const username = `${tenant.service}-human`;
  const accountPath = `/t/${tenant.key}/settings/account`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const tab1 = await context.newPage();
    await signInOnPage(tab1, fixture.server, tenant.key, username, fixture.humanPassword, accountPath);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(username);

    // A 403 refusal on credentials evicts only the credentials section without signing out.
    await tab1.route(`**/v1/tenants/${tenant.key}/principals/*/credentials*`, (route) =>
      route.fulfill({
        status: 403,
        contentType: 'application/problem+json',
        body: JSON.stringify({ code: 'WYRD_AUTH_403_DENIED', title: 'Access denied', status: 403, remediation: 'Ask an admin.' }),
      }),
    );
    await tab1.reload();
    await expect.poll(() => tab1.locator('[data-testid="profile"]').innerText()).toContain(username);
    await expect.poll(() => tab1.locator('main').innerText()).toContain('Access denied');
    expect(new URL(tab1.url()).pathname).toBe(accountPath);
    await tab1.unroute(`**/v1/tenants/${tenant.key}/principals/*/credentials*`);

    // BFCache/pageshow restoration triggers fresh session reconciliation.
    const bfcacheCheck = tab1.waitForResponse((response) => {
      const url = new URL(response.url());
      return url.pathname === '/auth/browser/session' && url.searchParams.get('tenant') === tenant.key;
    });
    await tab1.evaluate(() => {
      window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
    });
    expect((await bfcacheCheck).status()).toBe(200);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(username);

    // Event for another tenant is ignored.
    await tab1.evaluate(() => {
      const channel = new BroadcastChannel('wyrd-session-events');
      channel.postMessage({ tenant: 'other-workspace', event: 'logout', nonce: 'other-1' });
      channel.close();
    });
    expect(await tab1.locator('main').innerText()).toContain(username);

    // Real server logout in tab 2 signs out both tabs and redirects tab 1 to login.
    const tab2 = await context.newPage();
    await tab2.goto(new URL(accountPath, fixture.server).href);
    await expect.poll(() => tab2.locator('main').innerText()).toContain(username);
    await tab2.getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect.poll(() => new URL(tab2.url()).pathname).toBe(`/t/${tenant.key}/login`);
    await expect.poll(() => new URL(tab1.url()).pathname).toBe(`/t/${tenant.key}/login`);
  } finally {
    await chrome.close();
  }
}, 120_000);
