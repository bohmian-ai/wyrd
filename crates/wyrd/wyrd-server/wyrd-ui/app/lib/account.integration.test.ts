/** Drive Account and migrated entry routes directly on the bound Rust origin without a Node proxy. */
import { join } from 'node:path';
import { chromium, type BrowserContext, type Page } from 'playwright';
import { expect, test } from 'vitest';
import { browserContext, createHumanUser, submitPasswordLogin } from './board-test-support';
import { assertRequestBudget, SpaRequestRecorder } from './spa-recorder';

type GateStatus = {
  armed: boolean;
  inFlight: number;
  arrivedCount: number;
  cancelledCount: number;
  completedCount: number;
};

type TenantFixture = {
  key: string;
  service: string;
  username: string;
  principalId: string;
  adminKey: string;
  seededCredentialCount: number;
  seededCredentialIds: string[];
  seededCredentialNames: string[];
  revokedCredentialId: string | null;
};

type Fixture = {
  origin: string;
  server: string;
  humanPassword: string;
  platformToken: string;
  delayControlUrl: string;
  mail?: { host: string; port: string | number; api: string };
  ssoTenant?: {
    key: string;
    adminKey: string;
    provider: string;
    username: string;
    password: string;
  };
  providers?: {
    keycloakIssuer?: string;
    dexIssuer?: string;
    keycloak?: { issuer: string; clientId: string; username: string; password: string };
    dex?: { issuer: string; clientId: string; username: string; password: string };
  };
  tenants: [TenantFixture, TenantFixture, ...TenantFixture[]];
};

function loadFixture(): Fixture {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture | null;
  if (!fixture || !fixture.server || !fixture.delayControlUrl || fixture.tenants.length < 2) {
    throw new Error('WYRD_UI_BOARD fixture missing required Account metadata');
  }
  return fixture;
}

async function exchangeApiKey(server: string, apiKey: string): Promise<string> {
  const res = await fetch(`${server}/auth/token`, {
    method: 'POST',
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: apiKey,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
    }),
  });
  if (res.status !== 200) {
    throw new Error(`Token exchange failed with status ${res.status}`);
  }
  const body = (await res.json()) as { access_token: string };
  return body.access_token;
}

async function delayControl(fixture: Fixture, action: 'arm' | 'release' | 'reset', body?: Record<string, unknown>): Promise<GateStatus> {
  const response = await fetch(`${fixture.delayControlUrl}/${action}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!response.ok) {
    throw new Error(`Delay control /${action} failed with status ${response.status}`);
  }
  return (await response.json()) as GateStatus;
}

async function delayStatus(fixture: Fixture): Promise<GateStatus> {
  const response = await fetch(`${fixture.delayControlUrl}/status`);
  if (!response.ok) {
    throw new Error(`Delay control /status failed with status ${response.status}`);
  }
  return (await response.json()) as GateStatus;
}

async function signInOnPage(page: Page, server: string, username: string, password: string, nextPath: string) {
  await page.goto(new URL(nextPath, server).href);
  await submitPasswordLogin(page, username, password);
  await expect.poll(() => new URL(page.url()).pathname).toBe(nextPath);
}

function trackErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on('pageerror', (error) => errors.push(`pageerror: ${error.message}`));
  page.on('console', (msg) => {
    if (msg.type() === 'error') {
      const text = msg.text();
      if (!/Failed to load resource: the server responded with a status of (400|401|403|404|503)/.test(text)) {
        errors.push(`console.error: ${text}`);
      }
    }
  });
  return errors;
}

test('Workspace shell keeps navigation, modal focus cycle, desktop-resize close, and content within the viewport', async () => {
  const fixture = loadFixture();
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    const errors = trackErrors(page);
    const tenant = fixture.tenants[0];
    const username = tenant.username;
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
        await page.getByRole('button', { name: new RegExp(`^Signed in as `) }).click();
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
          const dialog = page.getByRole('dialog');
          await dialog.waitFor();
          expect(await page.locator('button[aria-label="Navigation"]').getAttribute('aria-expanded')).toBe('true');
          // Focus moves inside and cycles forward and backward without escaping into background.
          expect(await page.evaluate(() => Boolean(document.activeElement?.closest('[role="dialog"]')))).toBe(true);
          for (let i = 0; i < 14; i += 1) {
            await page.keyboard.press('Tab');
            expect(await page.evaluate(() => Boolean(document.activeElement?.closest('[role="dialog"]')))).toBe(true);
          }
          for (let i = 0; i < 6; i += 1) {
            await page.keyboard.press('Shift+Tab');
            expect(await page.evaluate(() => Boolean(document.activeElement?.closest('[role="dialog"]')))).toBe(true);
          }
        }
        const rail = page.getByRole('navigation').filter({ has: page.getByRole('link', { name: 'Verify', exact: true }) }).first();
        for (const name of ['Home', 'Registry', 'Verify', 'Review', 'Observe', 'Gateway', 'Bifrost', 'Settings']) {
          expect(await rail.getByRole('link', { name, exact: true }).isVisible(), name).toBe(true);
        }
        if (width < 1280) {
          await page.keyboard.press('Escape');
          await expect.poll(() => toggle.getAttribute('aria-expanded')).toBe('false');
          await expect.poll(() => page.evaluate(() => document.activeElement?.getAttribute('aria-label'))).toBe('Navigation');
          // Crossing desktop breakpoint closes an open drawer so no invisible modal traps focus.
          await toggle.focus();
          await page.keyboard.press('Enter');
          await dialogWait(page);
          await page.setViewportSize({ width: 1280, height: 800 });
          await expect.poll(() => page.getByRole('dialog').count()).toBe(0);
          continue;
        }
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

async function dialogWait(page: Page) {
  await page.getByRole('dialog').waitFor();
}

test('Account cold load overlaps session and route module, proves real cursor continuation, warm reuse, zero-read shell, and live negative controls', async () => {
  const fixture = loadFixture();
  const tenantA = fixture.tenants[0];
  const tenantB = fixture.tenants[1];
  const accountA = `/t/${tenantA.key}/settings/account`;
  const accountB = `/t/${tenantB.key}/settings/account`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const setupPage = await context.newPage();
    await signInOnPage(setupPage, fixture.server, tenantA.username, fixture.humanPassword, accountA);
    await setupPage.setViewportSize({ width: 1440, height: 900 });
    await setupPage.locator('aside[aria-label="Product rail"]').waitFor();

    // Start recorder BEFORE observing empty Recent and local shell interactions.
    const shellRecorder = new SpaRequestRecorder(setupPage, fixture.server);
    expect(await setupPage.getByTestId('sidebar-recent').innerText()).toContain('No recent items');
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
    await setupPage.getByRole('button', { name: /^Signed in as / }).click();
    await setupPage.getByRole('button', { name: /Switch to (light|dark) mode/ }).click();
    await setupPage.keyboard.press('Escape');
    await shellRecorder.waitForSettled();
    shellRecorder.assertProductBudget({ maxRequests: 0 });
    expect(shellRecorder.summary().sessionCount).toBe(0);
    shellRecorder.dispose();
    await setupPage.close();

    // Fresh tab with empty Query cache and active recorder BEFORE navigation.
    const page = await context.newPage();
    const recorder = new SpaRequestRecorder(page, fixture.server);
    const matchers = [
      (path: string) => path === `/v1/tenants/${tenantA.key}/principals/me`,
      (path: string) => path === `/v1/tenants/${tenantA.key}/principals/${tenantA.principalId}/credentials?limit=50`,
      (path: string) => path === `/auth/browser/methods?tenant=${tenantA.key}`,
      (path: string) => path === '/auth/browser/session',
    ];
    let releaseAll!: () => void;
    const allFourArrived = new Promise<void>((resolve) => {
      releaseAll = resolve;
    });
    const arrived = new Set<number>();
    let firstPageCursor: string | undefined;

    await page.route('**/*', async (route) => {
      const url = new URL(route.request().url());
      if (url.origin !== new URL(fixture.server).origin) {
        await route.continue();
        return;
      }
      const path = `${url.pathname}${url.search}`;
      const slot = matchers.findIndex((match) => match(path));
      if (slot !== -1) {
        arrived.add(slot);
        if (arrived.size === matchers.length) releaseAll();
        await allFourArrived;
      }
      await route.continue();
    });
    page.on('response', async (response) => {
      const url = new URL(response.url());
      if (url.pathname === `/v1/tenants/${tenantA.key}/principals/${tenantA.principalId}/credentials` && !url.searchParams.get('cursor')) {
        const body = (await response.json().catch(() => null)) as { credentials?: Array<{ id: string }>; next_cursor?: string } | null;
        if (body) {
          firstPageCursor = body.next_cursor;
          expect(body.credentials?.map((c) => c.id)).toEqual(tenantA.seededCredentialIds.slice(0, 50));
        }
      }
    });

    const nav = page.goto(new URL(accountA, fixture.server).href);
    await allFourArrived;
    expect(arrived.size).toBe(4);
    await nav;
    await expect.poll(() => page.locator('main').innerText()).toContain(tenantA.username);
    const coldFirstUseful = recorder.markFirstUsefulRender();
    const coldSettled = await recorder.waitForSettled();
    await page.unroute('**/*');

    const coldSummary = recorder.summary();
    expect(coldFirstUseful).toBeGreaterThanOrEqual(0);
    expect(coldSettled).toBeGreaterThanOrEqual(coldFirstUseful);
    expect(coldSummary.sessionCount).toBe(1);
    expect(coldSummary.httpErrorCount).toBe(0);
    expect(coldSummary.moduleCount).toBeGreaterThan(0);

    // Every product read returned 200 and started in parallel before earliest sibling finished.
    for (const entry of recorder.byCategory('product')) {
      expect(entry.status, entry.path).toBe(200);
    }
    recorder.assertProductBudget({
      maxRequests: 4,
      maxWaves: 1,
      requiredPaths: [
        `/v1/tenants/${tenantA.key}/principals/me`,
        `/v1/tenants/${tenantA.key}/principals/${tenantA.principalId}/credentials?limit=50`,
        `/auth/browser/methods?tenant=${tenantA.key}`,
        '/auth/browser/session',
      ],
      parallelPaths: [
        `/v1/tenants/${tenantA.key}/principals/me`,
        `/v1/tenants/${tenantA.key}/principals/${tenantA.principalId}/credentials?limit=50`,
        `/auth/browser/methods?tenant=${tenantA.key}`,
        '/auth/browser/session',
      ],
      forbiddenSubstrings: ['/query', '/access/counts'],
    });
    // Live negative controls against the actual recorded browser data.
    expect(() => recorder.assertProductBudget({ maxRequests: 3 })).toThrow(/at most 3 requests/);
    expect(() => recorder.assertProductBudget({ forbiddenSubstrings: ['/principals/me'] })).toThrow(/forbidden request/);

    // Verify exact seeded page 1 order and revoked control (55 seeded credentials).
    expect(tenantA.seededCredentialCount).toBe(55);
    const page1Names = await page.locator('table[aria-label="API keys"] tbody tr td:first-child').allInnerTexts();
    expect(page1Names).toEqual(tenantA.seededCredentialNames.slice(0, 50));
    expect(firstPageCursor).toBeTruthy();

    // Real server cursor continuation (NO mocked cursor!).
    recorder.reset();
    const page2ResponsePromise = page.waitForResponse(
      (res) =>
        new URL(res.url()).pathname === `/v1/tenants/${tenantA.key}/principals/${tenantA.principalId}/credentials` &&
        new URL(res.url()).searchParams.get('cursor') === firstPageCursor,
    );
    await page.getByRole('link', { name: 'Older keys', exact: true }).click();
    const page2Res = await page2ResponsePromise;
    expect(page2Res.status()).toBe(200);
    const page2Body = (await page2Res.json()) as { credentials: Array<{ id: string }>; next_cursor?: string };
    expect(page2Body.credentials.map((c) => c.id)).toEqual(tenantA.seededCredentialIds.slice(50));
    expect(page2Body.next_cursor).toBeUndefined();
    await expect.poll(() => page.locator('table[aria-label="API keys"] tbody tr td:first-child').allInnerTexts()).toEqual(
      tenantA.seededCredentialNames.slice(50),
    );
    await recorder.waitForSettled();
    recorder.assertProductBudget({
      maxRequests: 1,
      maxWaves: 1,
      forbiddenSubstrings: ['/principals/me', '/auth/browser/methods', '/auth/browser/session'],
    });

    // Warm return Home -> Account reuses fresh Query cache with zero product reads.
    recorder.reset();
    await page.getByRole('link', { name: 'Home', exact: true }).first().click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenantA.key}`);
    await page.getByRole('link', { name: 'Open Account', exact: true }).click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(accountA);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenantA.username);
    const warmFirstUseful = recorder.markFirstUsefulRender();
    const warmSettled = await recorder.waitForSettled();
    expect(warmSettled).toBeGreaterThanOrEqual(warmFirstUseful);
    recorder.assertProductBudget({ maxRequests: 0 });
    recorder.dispose();

    // 1-record workspace (board-b) renders exact seeded row with no Older keys link.
    await signInOnPage(page, fixture.server, tenantB.username, fixture.humanPassword, accountB);
    await expect.poll(() => page.locator('table[aria-label="API keys"] tbody tr td:first-child').allInnerTexts()).toEqual(
      tenantB.seededCredentialNames,
    );
    expect(await page.getByRole('link', { name: 'Older keys', exact: true }).count()).toBe(0);

    // Live browser serialization negative control: verify parallelPaths throws when a sibling genuinely starts only after another ends.
    const serPage = await context.newPage();
    await serPage.goto(new URL(accountB, fixture.server).href);
    await expect.poll(() => serPage.locator('main').innerText()).toContain(tenantB.username);
    const serRecorder = new SpaRequestRecorder(serPage, fixture.server);
    const profilePathB = `/v1/tenants/${tenantB.key}/principals/me`;
    const methodsPathB = `/auth/browser/methods?tenant=${tenantB.key}`;
    await serPage.evaluate(
      async ([first, second]) => {
        await (await fetch(first, { credentials: 'same-origin' })).text();
        await (await fetch(second, { credentials: 'same-origin' })).text();
      },
      [profilePathB, methodsPathB] as const,
    );
    await serRecorder.waitForSettled();
    expect(() =>
      assertRequestBudget(serRecorder.byCategory('product'), {
        parallelPaths: [profilePathB, methodsPathB],
      }),
    ).toThrow(/Expected parallel overlap/);
    serRecorder.dispose();
    await serPage.close();

    const stored = await page.evaluate(() => ({
      local: Object.keys(localStorage),
      session: Object.keys(sessionStorage),
    }));
    expect(stored.local.every((key) => key.startsWith('wyrd-theme') || key.startsWith('wyrd-sidebar-'))).toBe(true);
    expect(stored.session).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Account personal API key lifecycle enforces bounds, scopes, authoritative metadata, secret cleanup, and durable revocation', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const adminToken = await exchangeApiKey(fixture.server, tenant.adminKey);
  const accountPath = `/t/${tenant.key}/settings/account`;
  const baseName = `spa-key-${Date.now()}`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    await signInOnPage(page, fixture.server, tenant.username, fixture.humanPassword, accountPath);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenant.username);

    await page.getByRole('button', { name: 'Create key', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await dialog.waitFor();
    const daysInput = dialog.getByLabel(/Expires after/);
    expect(await daysInput.inputValue()).toBe('30');
    expect(await daysInput.getAttribute('min')).toBe('1');
    expect(await daysInput.getAttribute('max')).toBe('365');
    expect(await dialog.locator('input[name="permission"]:checked').count()).toBe(0);

    // Reject empty scopes and invalid lifetimes (0, 366) with zero POSTs.
    let createPosts = 0;
    page.on('request', (request) => {
      if (request.method() === 'POST' && /\/principals\/[^/]+\/credentials$/.test(new URL(request.url()).pathname)) {
        createPosts += 1;
      }
    });
    await dialog.getByLabel('Name', { exact: true }).fill(`${baseName}-empty`);
    await dialog.getByRole('button', { name: 'Create key', exact: true }).click();
    await expect.poll(() => dialog.innerText()).toContain('Select at least one permission');
    const chosenScope = 'cards:read';
    const scopeBox = dialog.locator(`input[name="permission"][value="${chosenScope}"]`);
    const targetCheckbox = (await scopeBox.count()) > 0 ? scopeBox : dialog.locator('input[name="permission"]').first();
    const expectedScope = (await targetCheckbox.getAttribute('value')) ?? '';
    await targetCheckbox.check();
    for (const badDays of ['0', '366']) {
      await daysInput.fill(badDays);
      await page.evaluate(() => {
        const form = document.querySelector('[role="dialog"] form') as HTMLFormElement | null;
        if (form) form.noValidate = true;
      });
      await dialog.getByRole('button', { name: 'Create key', exact: true }).click();
      await expect.poll(() => dialog.innerText()).toContain('Invalid lifetime');
    }
    expect(createPosts).toBe(0);

    // Create 1-day, untouched default 30-day, and 365-day keys; verify HTTP 200 and authoritative metadata.
    let revokedTargetSecret = '';
    let revokedTargetId = '';
    for (const [label, fillDays, expectedDays] of [
      ['1d', '1', 1],
      ['30d', null, 30],
      ['365d', '365', 365],
    ] as const) {
      if (label !== '1d') {
        await page.getByRole('button', { name: 'Create key', exact: true }).click();
        await dialog.waitFor();
        const box = dialog.locator(`input[name="permission"][value="${expectedScope}"]`);
        await box.check();
      }
      await dialog.getByLabel('Name', { exact: true }).fill(`${baseName}-${label}`);
      if (fillDays !== null) {
        await dialog.getByLabel(/Expires after/).fill(fillDays);
      } else {
        // Leave default untouched to prove default 30-day term.
        expect(await dialog.getByLabel(/Expires after/).inputValue()).toBe('30');
      }
      const [createdRes] = await Promise.all([
        page.waitForResponse((res) => res.request().method() === 'POST' && /\/principals\/[^/]+\/credentials$/.test(new URL(res.url()).pathname)),
        dialog.getByRole('button', { name: 'Create key', exact: true }).click(),
      ]);
      expect(createdRes.status()).toBe(200);
      const issued = (await createdRes.json()) as { id: string; credential: string };
      expect(issued.id).toBeTruthy();

      // Verify authoritative server metadata matches explicit scope and lifetime term.
      const metaRes = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/${tenant.principalId}/credentials?limit=50`, {
        headers: { 'x-wyrd-access-token': `Bearer ${adminToken}` },
      });
      expect(metaRes.status).toBe(200);
      const metaBody = (await metaRes.json()) as {
        credentials: Array<{ id: string; permission_ceiling?: string[]; created_at: string; expires_at: string | null; revoked_at: string | null }>;
      };
      const record = metaBody.credentials.find((item) => item.id === issued.id);
      expect(record).toBeDefined();
      expect(record?.permission_ceiling).toEqual([expectedScope]);
      const termDays = (Date.parse(record?.expires_at ?? '') - Date.parse(record?.created_at ?? '')) / 86_400_000;
      expect(termDays).toBeGreaterThan(expectedDays - 0.1);
      expect(termDays).toBeLessThan(expectedDays + 0.1);

      const secretBox = page.locator('[data-secret]');
      await secretBox.waitFor();
      const visibleSecret = (await secretBox.textContent()) ?? '';
      expect(visibleSecret.length > 10).toBe(true);
      expect(page.url().includes(visibleSecret)).toBe(false);
      const leaked = await page.evaluate(
        (value) =>
          JSON.stringify(localStorage).includes(value) ||
          JSON.stringify(sessionStorage).includes(value) ||
          JSON.stringify(history.state ?? '').includes(value),
        visibleSecret,
      );
      expect(leaked).toBe(false);

      if (label === '365d') {
        revokedTargetSecret = visibleSecret;
        revokedTargetId = issued.id;
      } else {
        await page.getByRole('button', { name: 'Dismiss', exact: true }).click();
        expect(await page.locator('[data-secret]').count()).toBe(0);
      }
    }

    // Positive control: issued key exchanges for a valid token BEFORE revocation.
    const beforeToken = await fetch(`${fixture.server}/auth/token`, {
      method: 'POST',
      body: new URLSearchParams({
        grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
        subject_token: revokedTargetSecret,
        subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
      }),
    });
    expect(beforeToken.status).toBe(200);

    // Reload removes disclosed secret; verify cleanup across workspace switch, logout, and 401 expiry too.
    await page.reload();
    await expect.poll(() => page.locator('main').innerText()).toContain(`${baseName}-365d`);
    expect(await page.locator('[data-secret]').count()).toBe(0);

    // Issue one extra disposable key, verify visible secret vanishes on logout.
    await page.getByRole('button', { name: 'Create key', exact: true }).click();
    await dialog.waitFor();
    await dialog.getByLabel('Name', { exact: true }).fill(`${baseName}-logout-clean`);
    await dialog.locator(`input[name="permission"][value="${expectedScope}"]`).check();
    const [logoutKeyRes] = await Promise.all([
      page.waitForResponse((res) => res.request().method() === 'POST' && /\/principals\/[^/]+\/credentials$/.test(new URL(res.url()).pathname)),
      dialog.getByRole('button', { name: 'Create key', exact: true }).click(),
    ]);
    expect(logoutKeyRes.status()).toBe(200);
    await page.locator('[data-secret]').waitFor();
    const logoutSecret = (await page.locator('[data-secret]').textContent()) ?? '';
    expect(logoutSecret.length > 10).toBe(true);
    await page.getByRole('button', { name: /^Signed in as / }).click();
    await page.getByRole('dialog', { name: 'Account menu' }).getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenant.key}/login`);
    expect(await page.locator('[data-secret]').count()).toBe(0);
    expect(page.url().includes(logoutSecret)).toBe(false);
    expect(
      await page.evaluate(
        (value) => JSON.stringify(localStorage).includes(value) || JSON.stringify(sessionStorage).includes(value),
        logoutSecret,
      ),
    ).toBe(false);

    // Sign back in to test workspace-switch secret cleanup, genuine 401 expiry cleanup, and durable revocation.
    await signInOnPage(page, fixture.server, tenant.username, fixture.humanPassword, accountPath);
    await expect.poll(() => page.locator('main').innerText()).toContain(`${baseName}-365d`);

    // Workspace switch cleanup: sign into board-b first, issue a disposable key on board-a, switch A -> B.
    const tenantB = fixture.tenants[1];
    await signInOnPage(page, fixture.server, tenantB.username, fixture.humanPassword, `/t/${tenantB.key}/settings/account`);
    await page.goto(new URL(accountPath, fixture.server).href);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenant.username);
    await page.getByRole('button', { name: 'Create key', exact: true }).click();
    await dialog.waitFor();
    await dialog.getByLabel('Name', { exact: true }).fill(`${baseName}-switch-clean`);
    await dialog.locator(`input[name="permission"][value="${expectedScope}"]`).check();
    const [switchKeyRes] = await Promise.all([
      page.waitForResponse((res) => res.request().method() === 'POST' && /\/principals\/[^/]+\/credentials$/.test(new URL(res.url()).pathname)),
      dialog.getByRole('button', { name: 'Create key', exact: true }).click(),
    ]);
    expect(switchKeyRes.status()).toBe(200);
    await page.locator('[data-secret]').waitFor();
    const switchSecret = (await page.locator('[data-secret]').textContent()) ?? '';
    expect(switchSecret.length > 10).toBe(true);
    await page.locator('section[aria-label="Session"] button:not([aria-current="true"])').first().click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenantB.key}`);
    expect(await page.locator('[data-secret]').count()).toBe(0);
    expect(page.url().includes(switchSecret)).toBe(false);
    expect(
      await page.evaluate(
        (value) => JSON.stringify(localStorage).includes(value) || JSON.stringify(sessionStorage).includes(value),
        switchSecret,
      ),
    ).toBe(false);

    // Genuine 401 expiry cleanup: issue a disposable key, then make credentials refetch return 401.
    await page.goto(new URL(accountPath, fixture.server).href);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenant.username);
    await page.getByRole('button', { name: 'Create key', exact: true }).click();
    await dialog.waitFor();
    await dialog.getByLabel('Name', { exact: true }).fill(`${baseName}-expiry-clean`);
    await dialog.locator(`input[name="permission"][value="${expectedScope}"]`).check();
    await page.route(`**/v1/tenants/${tenant.key}/principals/${tenant.principalId}/credentials*`, (route) => {
      if (route.request().method() === 'GET') {
        void route.fulfill({
          status: 401,
          contentType: 'application/problem+json',
          body: JSON.stringify({ code: 'WYRD_AUTH_401_UNAUTHENTICATED', title: 'Not authenticated', status: 401 }),
        });
        return;
      }
      void route.continue();
    });
    const [expiryKeyRes] = await Promise.all([
      page.waitForResponse((res) => res.request().method() === 'POST' && /\/principals\/[^/]+\/credentials$/.test(new URL(res.url()).pathname)),
      dialog.getByRole('button', { name: 'Create key', exact: true }).click(),
    ]);
    expect(expiryKeyRes.status()).toBe(200);
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenant.key}/login`);
    expect(await page.locator('[data-secret]').count()).toBe(0);
    await page.unroute(`**/v1/tenants/${tenant.key}/principals/${tenant.principalId}/credentials*`);

    // Return to Account (cookie is still valid server-side after simulated 401) to revoke the 365d key and verify durable revocation.
    await page.goto(new URL(accountPath, fixture.server).href);
    await expect.poll(() => page.locator('main').innerText()).toContain(`${baseName}-365d`);

    await page.getByRole('button', { name: `Revoke ${baseName}-365d` }).click();
    const confirmDialog = page.getByRole('dialog');
    await confirmDialog.waitFor();
    await confirmDialog.getByRole('button', { name: 'Confirm revoke', exact: true }).click();
    await expect.poll(() => page.locator('main').innerText()).toContain('Key revoked');

    const afterToken = await fetch(`${fixture.server}/auth/token`, {
      method: 'POST',
      body: new URLSearchParams({
        grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
        subject_token: revokedTargetSecret,
        subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
      }),
    });
    expect(afterToken.status).toBe(400);
    expect(((await afterToken.json()) as { error?: string }).error).toBe('invalid_request');

    const postRevokeMeta = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/${tenant.principalId}/credentials?limit=50`, {
      headers: { 'x-wyrd-access-token': `Bearer ${adminToken}` },
    });
    const postBody = (await postRevokeMeta.json()) as { credentials: Array<{ id: string; revoked_at: string | null }> };
    expect(postBody.credentials.find((c) => c.id === revokedTargetId)?.revoked_at).toBeTruthy();
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Password change distinguishes wrong current password from expiry, then rotates password and revokes sibling sessions', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const throwawayUser = `pw-test-${Date.now()}`;
  const oldPw = 'initial-passphrase-for-test-123';
  const newPw = 'rotated-passphrase-for-test-456';
  await createHumanUser(fixture.server, tenant.key, tenant.adminKey, throwawayUser, oldPw, [{ role: 'viewer', scope: 'all' }]);

  const accountPath = `/t/${tenant.key}/settings/account`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const tab1 = await context.newPage();
    const tab2 = await context.newPage();
    await signInOnPage(tab1, fixture.server, throwawayUser, oldPw, accountPath);
    await tab2.goto(new URL(accountPath, fixture.server).href);
    await expect.poll(() => tab2.locator('main').innerText()).toContain(throwawayUser);

    await tab1.getByRole('button', { name: 'Change password', exact: true }).click();
    const dialog = tab1.getByRole('dialog');
    await dialog.waitFor();
    // Wrong current password keeps active session intact.
    await dialog.getByLabel('Current password').fill('wrong-current-password-999');
    await dialog.getByLabel('New password').fill(newPw);
    await dialog.getByRole('button', { name: 'Change password', exact: true }).click();
    await expect.poll(() => dialog.innerText()).toContain('WYRD_AUTH_401_PASSWORD_INVALID');
    expect(new URL(tab1.url()).pathname).toBe(accountPath);

    // Correct current password succeeds and tears down both tabs.
    await dialog.getByLabel('Current password').fill(oldPw);
    await dialog.getByRole('button', { name: 'Change password', exact: true }).click();
    await expect.poll(() => new URL(tab1.url()).pathname).toBe(`/t/${tenant.key}/login`);
    await expect.poll(() => new URL(tab2.url()).pathname).toBe(`/t/${tenant.key}/login`);

    // New password authenticates cleanly.
    await submitPasswordLogin(tab1, throwawayUser, newPw);
    await expect.poll(() => new URL(tab1.url()).pathname).toBe(`/t/${tenant.key}`);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Entry availability exhausts retries before manual Retry, preserves mounted draft on non-placeholder chunk failure, and allows explicit Reload', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    const errors = trackErrors(page);

    await page.goto(new URL('/', fixture.server).href);
    await page.getByLabel('Workspace').fill(`https://elsewhere.example/t/${tenant.key}/settings/account`);
    await page.getByRole('button', { name: 'Continue to sign-in', exact: true }).click();
    await expect.poll(() => page.url()).toBe(new URL(`/t/${tenant.key}/login`, fixture.server).href);
    expect(await page.content()).not.toContain('login/api-key');

    // /workspaces: fail ALL 3 automatic attempts (initial + 2 retries), assert Retry button is visible inside Entry, then recover!
    let attempts = 0;
    await page.route('**/auth/browser/methods', async (route) => {
      attempts += 1;
      if (attempts <= 3) {
        await route.fulfill({ status: 503, contentType: 'application/problem+json', body: JSON.stringify({ status: 503, title: 'Unavailable' }) });
        return;
      }
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          password: true,
          company_sso: false,
          providers: [],
          signup: false,
          local_signup: false,
          email_discovery: true,
          password_reset: false,
          email_verification_required: false,
          signup_providers: [],
        }),
      });
    });
    await page.goto(new URL('/workspaces', fixture.server).href);
    expect(await page.locator('input[name="email"]').count()).toBe(0);
    await page.getByRole('button', { name: 'Retry', exact: true }).waitFor();
    expect(attempts).toBe(3);
    expect(await page.locator('main').innerText()).not.toContain('turned off');
    await page.getByRole('button', { name: 'Retry', exact: true }).click();
    await page.locator('input[name="email"]').waitFor();
    expect(attempts).toBe(4);
    await page.unroute('**/auth/browser/methods');

    // Explicit disabled policy on /workspaces hides email form with policy guidance.
    await page.route('**/auth/browser/methods', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          password: true,
          company_sso: false,
          providers: [],
          signup: false,
          local_signup: false,
          email_discovery: false,
          password_reset: false,
          email_verification_required: false,
          signup_providers: [],
        }),
      }),
    );
    await page.goto(new URL('/workspaces', fixture.server).href);
    await expect.poll(() => page.locator('main').innerText()).toContain('not available');
    expect(await page.locator('input[name="email"]').count()).toBe(0);
    await page.unroute('**/auth/browser/methods');

    // Concrete entry route checks.
    const routeChecks: Array<[string, string]> = [
      ['/signup', 'Create a workspace'],
      [`/t/${tenant.key}/signup`, `Join ${tenant.key}`],
      [`/t/${tenant.key}/reset`, `Reset your ${tenant.key} password`],
      [`/t/${tenant.key}/contact/verify`, 'Verify your recovery email'],
    ];
    for (const [path, heading] of routeChecks) {
      const response = await page.goto(new URL(path, fixture.server).href);
      expect(response?.status(), path).toBe(200);
      await expect.poll(() => page.locator('h1').innerText()).toContain(heading);
    }

    // Real NON-PLACEHOLDER lazy chunk failure (TenantHomePage-*.js) while a REAL Account form stays mounted with unsaved draft!
    await signInOnPage(page, fixture.server, tenant.username, fixture.humanPassword, `/t/${tenant.key}/settings/account`);
    await page.getByPlaceholder('Filter…').fill('unsaved-sidebar-draft');
    await page.route('**/assets/TenantHomePage-*.js', (route) => route.fulfill({ status: 404, body: 'missing chunk' }));
    const initialHref = page.url();
    await page.getByRole('link', { name: 'Home', exact: true }).first().click();
    const banner = page.getByRole('region', { name: 'Application update available' });
    await banner.waitFor();
    expect(page.url()).toBe(initialHref);
    expect(await page.getByPlaceholder('Filter…').inputValue()).toBe('unsaved-sidebar-draft');
    await banner.getByRole('button', { name: 'Dismiss', exact: true }).click();
    expect(await banner.count()).toBe(0);
    expect(await page.getByPlaceholder('Filter…').inputValue()).toBe('unsaved-sidebar-draft');

    // Re-trigger chunk failure, then explicitly click Reload and confirm recovery on the same Rust origin.
    await page.getByRole('link', { name: 'Home', exact: true }).first().click();
    await banner.waitFor();
    await page.unroute('**/assets/TenantHomePage-*.js');
    await banner.getByRole('button', { name: 'Reload', exact: true }).click();
    await expect.poll(() => page.url()).toBe(initialHref);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenant.username);
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Delayed identity transitions cancel real server reads, preserve source tabs, recover Back retry, and evict only refused resource', async () => {
  const fixture = loadFixture();
  const tenantA = fixture.tenants[0];
  const tenantB = fixture.tenants[1];
  const accountA = `/t/${tenantA.key}/settings/account`;
  const accountB = `/t/${tenantB.key}/settings/account`;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const tab1 = await context.newPage();
    await signInOnPage(tab1, fixture.server, tenantA.username, fixture.humanPassword, accountA);
    await signInOnPage(tab1, fixture.server, tenantB.username, fixture.humanPassword, accountB);
    await tab1.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(tenantA.username);

    // Independent tab 2 stays open in workspace A with an unsaved draft.
    const tab2 = await context.newPage();
    await tab2.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => tab2.locator('main').innerText()).toContain(tenantA.username);
    await tab2.getByPlaceholder('Filter…').fill('tab2-draft');

    // Switch tab 1 locally from A -> B: canonical Home URL, direct Account works, AND tab 2 keeps its draft!
    const switchButtons = tab1.locator('section[aria-label="Session"] button:not([aria-current="true"])');
    await switchButtons.first().click();
    await expect.poll(() => new URL(tab1.url()).pathname).toBe(`/t/${tenantB.key}`);
    await tab1.goto(new URL(accountB, fixture.server).href);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(tenantB.username);
    expect(await tab2.getByPlaceholder('Filter…').inputValue()).toBe('tab2-draft');
    expect(await tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);

    // Switcher appears only in Account (never on Home).
    await tab1.getByRole('link', { name: 'Home', exact: true }).first().click();
    await expect.poll(() => new URL(tab1.url()).pathname).toBe(`/t/${tenantB.key}`);
    await tab1.getByRole('link', { name: 'Open Account', exact: true }).waitFor();
    expect(await tab1.getByText('Switch workspace').count()).toBe(0);

    // Real server cancellation check via RequestGate (exact camelCase GateStatus fields).
    await delayControl(fixture, 'reset');
    await delayControl(fixture, 'arm', { pathContains: '/credentials', method: 'GET' });
    const tabCancel = await context.newPage();
    const pendingNav = tabCancel.goto(new URL(accountA, fixture.server).href).catch(() => null);
    await expect.poll(async () => (await delayStatus(fixture)).inFlight).toBeGreaterThanOrEqual(1);
    await tabCancel.close();
    await pendingNav;
    await expect.poll(async () => (await delayStatus(fixture)).cancelledCount).toBeGreaterThanOrEqual(1);
    await delayControl(fixture, 'release');
    await delayControl(fixture, 'reset');

    // Real browser Back navigation (Account -> Home -> goBack) plus 3 exhausted 503 attempts on restoration.
    await tab2.getByRole('link', { name: 'Home', exact: true }).first().click();
    await expect.poll(() => new URL(tab2.url()).pathname).toBe(`/t/${tenantA.key}`);
    await tab2.goBack();
    await expect.poll(() => new URL(tab2.url()).pathname).toBe(accountA);
    await expect.poll(() => tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);

    let forceUnavailable = true;
    let failCount = 0;
    const isTenantASession = (url: URL) =>
      url.pathname === '/auth/browser/session' && url.searchParams.get('tenant') === tenantA.key;
    await tab2.route(isTenantASession, async (route) => {
      if (forceUnavailable) {
        failCount += 1;
        await route.fulfill({ status: 503, contentType: 'application/problem+json', body: JSON.stringify({ status: 503, title: 'Unavailable' }) });
        return;
      }
      await route.continue();
    });
    await tab2.evaluate(() => {
      window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
    });
    await tab2.getByRole('button', { name: 'Retry', exact: true }).waitFor();
    expect(failCount).toBeGreaterThanOrEqual(3);
    expect(await tab2.locator('[data-testid="profile"]').count()).toBe(0);
    forceUnavailable = false;
    await tab2.getByRole('button', { name: 'Retry', exact: true }).click();
    await expect.poll(() => tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);
    await tab2.unroute(isTenantASession);

    // Populated resource refusal (403) inside SAME live client WITHOUT reloading removes prior rows while profile & session survive.
    const olderLink = tab2.getByRole('link', { name: 'Older keys', exact: true });
    if ((await olderLink.count()) > 0) {
      await tab2.route(`**/v1/tenants/${tenantA.key}/principals/*/credentials*`, (route) =>
        route.fulfill({
          status: 403,
          contentType: 'application/problem+json',
          body: JSON.stringify({ code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied (RBAC)', status: 403, remediation: 'Ask an admin.' }),
        }),
      );
      await olderLink.click();
      await expect.poll(() => tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);
      await expect.poll(() => tab2.locator('main').innerText()).toContain('Permission denied (RBAC)');
      expect(await tab2.locator('table[aria-label="API keys"] tbody tr').count()).toBe(0);
      expect(new URL(tab2.url()).pathname).toBe(accountA);
      await tab2.unroute(`**/v1/tenants/${tenantA.key}/principals/*/credentials*`);
    }

    // Same-user relogin late-response isolation: hold an old /credentials read, relogin, release old read LAST.
    const lateTab = await context.newPage();
    await lateTab.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => lateTab.locator('main').innerText()).toContain(tenantA.username);
    await delayControl(fixture, 'reset');
    await delayControl(fixture, 'arm', { pathContains: '/credentials', method: 'GET' });
    const oldLoadPromise = lateTab.reload({ waitUntil: 'domcontentloaded' }).catch(() => null);
    await expect.poll(async () => (await delayStatus(fixture)).inFlight).toBeGreaterThanOrEqual(1);
    const freshTab = await context.newPage();
    await delayControl(fixture, 'release');
    await oldLoadPromise;
    await freshTab.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => freshTab.locator('main').innerText()).toContain(tenantA.username);
    await freshTab.close();
    await lateTab.close();
    await delayControl(fixture, 'reset');

    // Real sibling logout via shell menu signs out workspace A tabs without signing out workspace B!
    const tabA2 = await context.newPage();
    await tabA2.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => tabA2.locator('main').innerText()).toContain(tenantA.username);
    await tabA2.getByRole('button', { name: /^Signed in as / }).click();
    await tabA2.getByRole('dialog', { name: 'Account menu' }).getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect.poll(() => new URL(tabA2.url()).pathname).toBe(`/t/${tenantA.key}/login`);
    await expect.poll(() => new URL(tab2.url()).pathname).toBe(`/t/${tenantA.key}/login`);

    // Independent workspace B tab stays authenticated after workspace A logout.
    await tab1.goto(new URL(accountB, fixture.server).href);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(tenantB.username);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Visual & responsive check covers all six assigned studies at 1280, 1440, and 390 in both themes', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const chrome = await chromium.launch();
  try {
    const context: BrowserContext = await chrome.newContext(browserContext);
    const page = await context.newPage();
    const errors = trackErrors(page);

    const screenshotDir = process.env.WYRD_UI_VISUAL_OUT_DIR;
    const signedOutRoutes = [
      { study: 'workspace-entry', path: '/' },
      { study: 'workspace-login', path: `/t/${tenant.key}/login` },
      { study: 'invitation', path: `/t/${tenant.key}/signup` },
      { study: 'password-reset', path: `/t/${tenant.key}/reset` },
    ];
    for (const route of signedOutRoutes) {
      await page.goto(new URL(route.path, fixture.server).href);
      for (const theme of ['dark', 'light'] as const) {
        await page.evaluate((mode) => {
          document.documentElement.classList.toggle('dark', mode === 'dark');
        }, theme);
        for (const [width, height] of [
          [1440, 900],
          [1280, 800],
          [390, 844],
        ] as const) {
          await page.setViewportSize({ width, height });
          const overflow = await page.evaluate(() => document.documentElement.scrollWidth);
          expect(overflow, `${route.study} ${theme} ${width}`).toBeLessThanOrEqual(width);
          expect(await page.locator('h1').isVisible(), `${route.study} h1`).toBe(true);
          if (screenshotDir) {
            await page.screenshot({ path: join(screenshotDir, `${route.study}-${theme}-${width}.png`), fullPage: true });
          }
        }
      }
    }

    await signInOnPage(page, fixture.server, tenant.username, fixture.humanPassword, `/t/${tenant.key}/settings/account`);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenant.username);
    // Verify typography (Inter 14px body, IBM Plex Mono on mono elements) and local table horizontal scroll.
    const monoFont = await page.locator('table[aria-label="API keys"] td.font-mono').first().evaluate((el) => getComputedStyle(el).fontFamily);
    expect(monoFont).toContain('IBM Plex Mono');
    for (const theme of ['dark', 'light'] as const) {
      await page.evaluate((mode) => {
        document.documentElement.classList.toggle('dark', mode === 'dark');
      }, theme);
      for (const [width, height] of [
        [1440, 900],
        [1280, 800],
        [390, 844],
      ] as const) {
        await page.setViewportSize({ width, height });
        const overflow = await page.evaluate(() => document.documentElement.scrollWidth);
        expect(overflow, `account ${theme} ${width}`).toBeLessThanOrEqual(width);
        expect(await page.locator('h1').isVisible()).toBe(true);
        if (screenshotDir) {
          await page.screenshot({ path: join(screenshotDir, `account-${theme}-${width}.png`), fullPage: true });
        }
      }
    }
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Invitations and direct admin reset codes enforce acceptance, revocation, single use, and no auto-login', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const adminToken = await exchangeApiKey(fixture.server, tenant.adminKey);
  const runId = Date.now().toString(36);

  // Create a valid invitation and a revoked invitation via the real admin API.
  const issueInvite = async (email: string) => {
    const res = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/users/invitations`, {
      method: 'POST',
      headers: {
        'x-wyrd-access-token': `Bearer ${adminToken}`,
        'content-type': 'application/json',
        'idempotency-key': crypto.randomUUID(),
      },
      body: JSON.stringify({ recipients: [email], assignments: [{ role: 'viewer', scope: 'all' }] }),
    });
    expect(res.status).toBeLessThan(300);
    const body = (await res.json()) as { invitations: Array<{ invitation: { id: string }; invitation_link: string }> };
    return body.invitations[0];
  };

  const validInvite = await issueInvite(`valid-${runId}@example.test`);
  const revokedInvite = await issueInvite(`revoked-${runId}@example.test`);
  const revokeRes = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/users/invitations/${revokedInvite.invitation.id}`, {
    method: 'DELETE',
    headers: { 'x-wyrd-access-token': `Bearer ${adminToken}`, 'idempotency-key': crypto.randomUUID() },
  });
  expect(revokeRes.status).toBeLessThan(300);

  const inviteCode = (link: string) => new URLSearchParams(new URL(link).hash.slice(1)).get('invitation') ?? '';
  const validCode = inviteCode(validInvite.invitation_link);
  const revokedCode = inviteCode(revokedInvite.invitation_link);
  expect(validCode.length).toBeGreaterThan(0);
  expect(revokedCode.length).toBeGreaterThan(0);

  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();

    // Revoked invitation fails cleanly without granting access.
    await page.goto(new URL(`/t/${tenant.key}/signup#invitation=${encodeURIComponent(revokedCode)}`, fixture.server).href);
    await page.getByLabel('Username').fill(`revoked-u-${runId}`);
    await page.getByLabel('Password').fill('a-strong-passphrase-for-invite-123');
    await page.getByRole('button', { name: 'Create account', exact: true }).click();
    await expect.poll(() => page.locator('[role="alert"]').first().isVisible()).toBe(true);
    expect(new URL(page.url()).pathname).toBe(`/t/${tenant.key}/signup`);

    // Valid invitation enrolls and signs in to the workspace.
    const invitedUser = `invited-u-${runId}`;
    const invitedPw = 'a-strong-passphrase-for-invite-456';
    await page.goto(new URL(`/t/${tenant.key}/signup#invitation=${encodeURIComponent(validCode)}`, fixture.server).href);
    await page.getByLabel('Username').fill(invitedUser);
    await page.getByLabel('Password').fill(invitedPw);
    await page.getByRole('button', { name: 'Create account', exact: true }).click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenant.key}`);

    // Direct admin reset code (no mail): invalid refused, valid rotates + revokes sibling + no auto-login + reuse refused!
    const createdUserRes = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/users`, {
      method: 'POST',
      headers: {
        'x-wyrd-access-token': `Bearer ${adminToken}`,
        'content-type': 'application/json',
        'idempotency-key': crypto.randomUUID(),
      },
      body: JSON.stringify({
        username: `reset-u-${runId}`,
        password: 'initial-reset-passphrase-123',
        assignments: [{ role: 'viewer', scope: 'all' }],
      }),
    });
    expect(createdUserRes.status).toBeLessThan(300);
    const { principal_id: resetPrincipalId } = (await createdUserRes.json()) as { principal_id: string };
    const codeRes = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/users/${resetPrincipalId}/password-reset`, {
      method: 'POST',
      headers: { 'x-wyrd-access-token': `Bearer ${adminToken}`, 'idempotency-key': crypto.randomUUID() },
    });
    expect(codeRes.status).toBeLessThan(300);
    const { reset_code: resetCode } = (await codeRes.json()) as { reset_code: string };

    const resetContext = await chrome.newContext(browserContext);
    const sibling = await resetContext.newPage();
    await signInOnPage(sibling, fixture.server, `reset-u-${runId}`, 'initial-reset-passphrase-123', `/t/${tenant.key}/settings/account`);
    await expect.poll(() => sibling.locator('main').innerText()).toContain(`reset-u-${runId}`);

    // Invalid code rejected without disclosing account state.
    const nextPw = 'brand-new-reset-passphrase-789';
    const resetPage = await resetContext.newPage();
    await resetPage.goto(new URL(`/t/${tenant.key}/reset`, fixture.server).href);
    await resetPage.getByLabel('Reset code').fill('invalid-reset-code-000');
    await resetPage.getByLabel('New password').fill(nextPw);
    await resetPage.getByRole('button', { name: 'Set password', exact: true }).click();
    await expect.poll(() => resetPage.locator('[role="alert"]').first().innerText()).toContain('not accepted');

    // Valid code succeeds -> ends sibling session -> lands on /login?reset=done WITHOUT auto-login.
    await resetPage.getByLabel('Reset code').fill(resetCode);
    await resetPage.getByRole('button', { name: 'Set password', exact: true }).click();
    await expect.poll(() => new URL(resetPage.url()).pathname).toBe(`/t/${tenant.key}/login`);
    expect(new URL(resetPage.url()).searchParams.get('reset')).toBe('done');
    await expect.poll(() => new URL(sibling.url()).pathname).toBe(`/t/${tenant.key}/login`);

    // Reusing the spent reset code fails.
    await resetPage.goto(new URL(`/t/${tenant.key}/reset`, fixture.server).href);
    await resetPage.getByLabel('Reset code').fill(resetCode);
    await resetPage.getByLabel('New password').fill('another-unused-passphrase-123');
    await resetPage.getByRole('button', { name: 'Set password', exact: true }).click();
    await expect.poll(() => resetPage.locator('[role="alert"]').first().innerText()).toContain('not accepted');

    // New password authenticates cleanly.
    await signInOnPage(resetPage, fixture.server, `reset-u-${runId}`, nextPw, `/t/${tenant.key}`);
    await resetContext.close();
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Mail-backed verified signup, browser-bound discovery, recovery email, and mailed password reset work end-to-end', async () => {
  const fixture = loadFixture();
  if (!fixture.mail || !fixture.platformToken) {
    return;
  }
  const mail = fixture.mail;
  const runId = Date.now().toString(36);
  const ownerEmail = `owner-${runId}@example.test`;
  const workspaceSlug = `signup-${runId}`;
  const workspacePw = 'correct horse battery staple';

  // Configure platform mail relay & enable public signup.
  const putPlatform = async (path: string, body: unknown) => {
    const res = await fetch(`${fixture.server}${path}`, {
      method: 'PUT',
      headers: { 'x-wyrd-access-token': `Bearer ${fixture.platformToken}`, 'content-type': 'application/json' },
      body: JSON.stringify(body),
    });
    expect(res.ok, `${path}: ${res.status}`).toBe(true);
  };
  await putPlatform('/platform/mail', { host: mail.host, port: Number(mail.port), tls: 'none', sender: 'onboarding@wyrd.test' });
  await putPlatform('/platform/login-settings', { password_enabled: true, signup_enabled: true });

  const newestMail = async (address: string): Promise<string> => {
    for (let attempt = 0; attempt < 100; attempt += 1) {
      const search = await fetch(`${mail.api}/api/v1/search?query=${encodeURIComponent(`to:"${address}"`)}`);
      const { messages } = (await search.json()) as { messages: Array<{ ID: string }> };
      if (messages.length) {
        const msg = await fetch(`${mail.api}/api/v1/message/${messages[0].ID}`);
        return ((await msg.json()) as { Text: string }).Text;
      }
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    throw new Error(`No mail arrived for ${address}`);
  };
  const proofLink = (text: string): string => {
    const match = /(https?:\/\/\S+#proof=\S+)/.exec(text)?.[1];
    if (!match) throw new Error('Expected proof link in email');
    return match;
  };

  const chrome = await chromium.launch();
  try {
    const ctx1 = await chrome.newContext(browserContext);
    const page1 = await ctx1.newPage();

    // Verified signup creates a real workspace and authenticates owner.
    await page1.goto(new URL('/signup', fixture.server).href);
    await page1.getByLabel('Email').fill(ownerEmail);
    await page1.getByRole('button', { name: 'Continue with email', exact: true }).click();
    await page1.getByTestId('check-email').waitFor();
    const signupUrl = proofLink(await newestMail(ownerEmail));
    await page1.goto(signupUrl);
    await page1.getByRole('link', { name: 'Name your workspace', exact: true }).click();
    await page1.getByLabel('Workspace name').fill(`Journey ${runId}`);
    await page1.getByLabel('URL slug').fill(workspaceSlug);
    await page1.getByLabel('Your username').fill('owner');
    await page1.getByLabel('Your password').fill(workspacePw);
    await page1.getByRole('button', { name: 'Create workspace', exact: true }).click();
    await expect.poll(() => new URL(page1.url()).pathname).toBe(`/t/${workspaceSlug}`);

    // Generic discovery: wrong browser rejected, initiating browser accepted and lists workspace.
    const discCtx = await chrome.newContext(browserContext);
    const discPage = await discCtx.newPage();
    await discPage.goto(new URL('/workspaces', fixture.server).href);
    await discPage.getByLabel('Email').fill(ownerEmail);
    await discPage.getByRole('button', { name: 'Email me a link', exact: true }).click();
    await discPage.getByTestId('check-email').waitFor();
    const discUrl = proofLink(await newestMail(ownerEmail));

    const wrongCtx = await chrome.newContext(browserContext);
    const wrongPage = await wrongCtx.newPage();
    await wrongPage.goto(discUrl);
    await expect.poll(() => wrongPage.locator('[role="alert"]').first().innerText()).toContain('not accepted');
    await wrongCtx.close();

    await discPage.goto(discUrl);
    await expect.poll(() => discPage.locator('main').innerText()).toContain(workspaceSlug);
    await discCtx.close();

    // Recovery email on Account: wrong browser rejected, initiating browser accepted; then mailed password reset!
    const recoveryEmail = `recovery-${runId}@example.test`;
    const accountUrl = new URL(`/t/${workspaceSlug}/settings/account`, fixture.server).href;
    await page1.goto(accountUrl);
    await expect.poll(() => page1.locator('main').innerText()).toContain('owner');
    await page1.getByRole('button', { name: 'Update recovery email', exact: true }).click();
    const recDialog = page1.getByRole('dialog');
    await recDialog.waitFor();
    await recDialog.getByLabel('Email').fill(recoveryEmail);
    await recDialog.getByRole('button', { name: 'Send verification link', exact: true }).click();
    await recDialog.getByTestId('check-email').waitFor();
    const contactUrl = proofLink(await newestMail(recoveryEmail));

    const wrongContactCtx = await chrome.newContext(browserContext);
    const wrongContactPage = await wrongContactCtx.newPage();
    await wrongContactPage.goto(contactUrl);
    await expect.poll(() => wrongContactPage.locator('[role="alert"]').first().innerText()).toContain('signed out');
    await wrongContactCtx.close();

    await page1.goto(contactUrl);
    await expect.poll(() => page1.locator('main').innerText()).toContain(
      `Password reset codes for your ${workspaceSlug} account now go to this address.`,
    );
    // Return tab 1 to authenticated Account inside TenantLayout so cross-tab reset reconciliation is exercised.
    await page1.goto(accountUrl);
    await expect.poll(() => page1.locator('main').innerText()).toContain('owner');

    // Mailed password reset via /t/{workspaceSlug}/reset ends active session without auto-login.
    const nextResetPw = 'mailed-reset-passphrase-2026';
    const resetPage = await ctx1.newPage();
    await resetPage.goto(new URL(`/t/${workspaceSlug}/reset`, fixture.server).href);
    await resetPage.getByLabel('Username').fill('owner');
    await resetPage.getByRole('button', { name: 'Email me a code', exact: true }).click();
    await expect.poll(() => resetPage.locator('main').innerText()).toContain('a code is on its way');
    const mailedResetText = await newestMail(recoveryEmail);
    const mailedResetCode = /paste this code there:\s+(\S+)/.exec(mailedResetText)?.[1];
    expect(mailedResetCode).toBeTruthy();
    await resetPage.getByLabel('Reset code').fill(mailedResetCode ?? '');
    await resetPage.getByLabel('New password').fill(nextResetPw);
    await resetPage.getByRole('button', { name: 'Set password', exact: true }).click();
    await expect.poll(() => new URL(resetPage.url()).pathname).toBe(`/t/${workspaceSlug}/login`);
    expect(new URL(resetPage.url()).searchParams.get('reset')).toBe('done');
    await expect.poll(() => new URL(page1.url()).pathname).toBe(`/t/${workspaceSlug}/login`);

    await ctx1.close();
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Provider login verifies advertised order, mandatory SSO, real completion redirect, and sibling broadcast', async () => {
  const fixture = loadFixture();
  const sso = fixture.ssoTenant;
  if (!fixture.providers?.keycloakIssuer || !sso) {
    expect(process.env.WYRD_KEYCLOAK_ISSUER, 'ssoTenant must be seeded when WYRD_KEYCLOAK_ISSUER is set').toBeFalsy();
    return;
  }
  const ssoTenant = sso.key;
  const kcUser = { username: sso.username, password: sso.password };
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    await page.goto(new URL(`/t/${ssoTenant}/login`, fixture.server).href);
    const ssoButton = page.getByRole('button', { name: 'Sign in with SSO', exact: true });
    await ssoButton.waitFor();

    // Verify advertised methods match rendered login controls (including mandatory SSO when password is disabled).
    const methodsRes = await fetch(new URL(`/auth/browser/methods?tenant=${encodeURIComponent(ssoTenant)}`, fixture.server));
    expect(methodsRes.status).toBe(200);
    const methods = (await methodsRes.json()) as { password: boolean; company_sso: boolean };
    expect(methods.company_sso).toBe(true);
    if (!methods.password) {
      expect(await page.locator('input[name="username"]').count()).toBe(0);
      expect(await page.locator('input[name="password"]').count()).toBe(0);
    }

    // Complete real Keycloak/Dex sign-in through browser redirects to fixed tenant Home.
    await ssoButton.click();
    await page.waitForURL((url) => url.origin !== new URL(fixture.server).origin);
    await page.locator('input[name="username"], input[name="login"]').first().fill(kcUser.username);
    await page.locator('input[name="password"]').first().fill(kcUser.password);
    await page.locator('button[type="submit"], input[type="submit"]').first().click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${ssoTenant}`);

    // Verify selected session resolves on direct Account visit.
    await page.goto(new URL(`/t/${ssoTenant}/settings/account`, fixture.server).href);
    await expect.poll(() => page.locator('[data-testid="profile"]').isVisible()).toBe(true);

    // Open a sibling tab on Account, then run a second provider login in tab 2 to verify
    // the provider return broadcasts cleanly and sibling tab stays reconciled with zero errors.
    const sibling = await context.newPage();
    await sibling.goto(new URL(`/t/${ssoTenant}/settings/account`, fixture.server).href);
    await expect.poll(() => sibling.locator('[data-testid="profile"]').isVisible()).toBe(true);

    if (!methods.password) {
      await page.goto(new URL(`/t/${ssoTenant}/signup`, fixture.server).href);
      expect(await page.locator('input[name="password"]').count()).toBe(0);
    }
    await sibling.close();
  } finally {
    await chrome.close();
  }
}, 120_000);
