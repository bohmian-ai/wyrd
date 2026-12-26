/** Drive Account and migrated entry routes directly on the bound Rust origin without a Node proxy. */
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { chromium, type BrowserContext, type Locator, type Page } from 'playwright';
import { expect, test } from 'vitest';
import {
  browserContext,
  createHumanUser,
  exchangeApiKey,
  extractProofLink as proofLink,
  extractResetCode,
  newestMail,
  submitPasswordLogin,
} from './support/browser';
import type { HumanConnectionsResponse, OperatorConnectionPage } from '../spa/generated/contracts';
import { assertIntervalsOverlap, assertRequestBudget, SpaRequestRecorder } from './support/recorder';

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
  expiredInvitationCode?: string | null;
  expiredResetCode?: string | null;
};

type Fixture = {
  origin: string;
  server: string;
  humanPassword: string;
  platformToken: string;
  delayControlUrl: string;
  mail?: { host: string; port: string | number; api: string };
  discoveryPager?: { email: string; expectedPage1: string[]; expectedPage2: string[] };
  ssoTenant?: {
    key: string;
    adminKey: string;
    provider: string;
    username: string;
    password: string;
    expectedProviders?: string[];
    expectedMethods?: { password?: boolean; company_sso?: boolean; providers?: string[] };
  };
  mandatorySsoTenant?: {
    key: string;
    adminKey: string;
    provider: string;
    username: string;
    password: string;
    expectedMethods?: { password?: boolean; company_sso?: boolean; providers?: string[] };
  };
  providers?: {
    keycloakIssuer?: string;
    dexIssuer?: string;
    keycloak?: { issuer: string; clientId: string; username: string; password: string };
    dex?: { issuer: string; clientId: string; username: string; password: string };
  };
  secretsTenant?: SecretsFixture;
  tenants: [TenantFixture, TenantFixture, ...TenantFixture[]];
};

/** A workspace storing a secret with every owner, and the value to submit for each one the browser replaces. */
type SecretsFixture = TenantFixture & {
  seededSecrets: string[];
  replacements: { 'gw-replaced': string; 'ops-slack': string; 'ops-header': string; 'ops-basic': { username: string; password: string }; issuer: string };
  active: { issuer: string; clientId: string };
  staged: { issuer: string; clientId: string };
  issuers: { replaced: string; renewed: string };
};

function loadFixture(): Fixture {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture | null;
  if (!fixture || !fixture.server || !fixture.delayControlUrl || fixture.tenants.length < 2) {
    throw new Error('WYRD_UI_BOARD fixture missing required Account metadata');
  }
  return fixture;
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

/** Open Account from the header's account menu, as its deep link does, inside the current document. */
async function openAccount(page: Page) {
  await page.getByRole('button', { name: /Signed in as/ }).click();
  await page.getByRole('link', { name: 'Account', exact: true }).last().click();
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
    const [response] = await Promise.all([
      page.waitForResponse(profile.href),
      submitPasswordLogin(page, username, fixture.humanPassword),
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
        expect(railWidth).toBe(56);
        if (width === 1440) {
          const sidebarWidth = await page.locator('aside[aria-label="Workspace sidebar"]').evaluate((el) => el.getBoundingClientRect().width);
          const headerHeight = await page
            .locator('header')
            .filter({ has: page.getByRole('button', { name: /^Signed in as / }) })
            .first()
            .evaluate((el) => el.getBoundingClientRect().height);
          const statusHeight = await page.locator('footer[aria-label="Status bar"]').evaluate((el) => el.getBoundingClientRect().height);
          expect(sidebarWidth).toBe(208);
          expect(headerHeight).toBe(48);
          expect(statusHeight).toBe(24);
        }
        const body = await page.evaluate(() => [getComputedStyle(document.body).fontFamily, getComputedStyle(document.body).fontSize]);
        expect(body[0]).toContain('Inter');
        expect(body[1]).toBe('14px');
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
    await setupPage.getByPlaceholder('Jump to…').fill('Account');
    expect(await setupPage.locator('aside[aria-label="Workspace sidebar"]').getByRole('link', { name: 'Account', exact: true }).isVisible()).toBe(true);
    expect(await setupPage.locator('aside[aria-label="Workspace sidebar"]').getByRole('link', { name: 'Home', exact: true }).count()).toBe(0);
    await setupPage.getByPlaceholder('Jump to…').fill('');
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
    recorder.assertSessionBudget(1);

    // Lazy route JS module must overlap the selected-session request in wall time.
    const sessionRequest = recorder.byCategory('session')[0];
    const lazyModule = recorder
      .byCategory('module')
      .find((entry) => /AccountPage-|TenantLayout-/.test(entry.path));
    expect(sessionRequest, 'selected-session request recorded').toBeDefined();
    expect(lazyModule, 'lazy Account/TenantLayout route module recorded').toBeDefined();
    assertIntervalsOverlap(lazyModule!, sessionRequest!, 'lazy route module and selected session');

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
    // Live negative controls against the actual recorded browser data (product, forbidden, and session categories).
    expect(() => recorder.assertProductBudget({ maxRequests: 3 })).toThrow(/at most 3 requests/);
    expect(() => recorder.assertProductBudget({ forbiddenSubstrings: ['/principals/me'] })).toThrow(/forbidden request/);
    expect(() => recorder.assertSessionBudget(0)).toThrow(/selected-session/);

    // Verify exact seeded page 1 order and revoked control (55 seeded credentials).
    expect(tenantA.seededCredentialCount).toBe(55);
    const page1Names = await page.locator('table[aria-label="API keys"] tbody tr [data-testid="credential-name"]').allInnerTexts();
    expect(page1Names).toEqual(tenantA.seededCredentialNames.slice(0, 50));
    expect(firstPageCursor).toBeTruthy();

    // Real server cursor continuation (NO mocked cursor!): 0 session reads, exactly 1 credential GET.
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
    await expect.poll(() => page.locator('table[aria-label="API keys"] tbody tr [data-testid="credential-name"]').allInnerTexts()).toEqual(
      tenantA.seededCredentialNames.slice(50),
    );
    await recorder.waitForSettled();
    const cursorSummary = recorder.summary();
    recorder.assertSessionBudget(0);
    recorder.assertProductBudget({
      maxRequests: 1,
      maxWaves: 1,
      forbiddenSubstrings: ['/principals/me', '/auth/browser/methods', '/auth/browser/session'],
    });

    // Warm return Registry -> Account reuses active selected session AND fresh Query cache (0 session, 0 product reads).
    await page.getByRole('link', { name: 'Registry', exact: true }).first().click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenantA.key}/cards`);
    // Registry reads its own Cards; only the return is measured.
    await recorder.waitForSettled();
    recorder.reset();
    await openAccount(page);
    await expect.poll(() => new URL(page.url()).pathname).toBe(accountA);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenantA.username);
    const warmFirstUseful = recorder.markFirstUsefulRender();
    const warmSettled = await recorder.waitForSettled();
    const warmSummary = recorder.summary();
    expect(warmSettled).toBeGreaterThanOrEqual(warmFirstUseful);
    recorder.assertSessionBudget(0);
    recorder.assertProductBudget({ maxRequests: 0 });
    recorder.dispose();

    console.info(
      `TASK003_METRICS=${JSON.stringify({
        cold: {
          firstUsefulRenderMs: coldSummary.firstUsefulRenderMs,
          lastCompletedMs: coldSummary.lastCompletedMs,
          settledMs: coldSummary.settledMs,
          moduleCount: coldSummary.moduleCount,
          assetCount: coldSummary.assetCount,
          sessionCount: coldSummary.sessionCount,
          productCount: coldSummary.productCount,
          waveCount: coldSummary.productWaves.length,
        },
        cursor: {
          settledMs: cursorSummary.settledMs,
          sessionCount: cursorSummary.sessionCount,
          productCount: cursorSummary.productCount,
          waveCount: cursorSummary.productWaves.length,
        },
        warm: {
          firstUsefulRenderMs: warmSummary.firstUsefulRenderMs,
          lastCompletedMs: warmSummary.lastCompletedMs,
          settledMs: warmSummary.settledMs,
          sessionCount: warmSummary.sessionCount,
          productCount: warmSummary.productCount,
          waveCount: warmSummary.productWaves.length,
        },
      })}`,
    );

    // 1-record workspace (board-b) renders exact seeded row with no Older keys link.
    await signInOnPage(page, fixture.server, tenantB.username, fixture.humanPassword, accountB);
    await expect.poll(() => page.locator('table[aria-label="API keys"] tbody tr [data-testid="credential-name"]').allInnerTexts()).toEqual(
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
      const mutationRecorder = label === '1d' ? new SpaRequestRecorder(page, fixture.server) : null;
      const [createdRes] = await Promise.all([
        page.waitForResponse((res) => res.request().method() === 'POST' && /\/principals\/[^/]+\/credentials$/.test(new URL(res.url()).pathname)),
        dialog.getByRole('button', { name: 'Create key', exact: true }).click(),
      ]);
      expect(createdRes.status()).toBe(200);
      const issued = (await createdRes.json()) as { id: string; credential: string };
      expect(issued.id).toBeTruthy();
      if (mutationRecorder) {
        await mutationRecorder.waitForSettled();
        mutationRecorder.assertSessionBudget(0);
        const mutReqs = mutationRecorder.byCategory('product');
        mutationRecorder.assertProductBudget({
          maxRequests: 2,
          forbiddenSubstrings: ['/principals/me', '/auth/browser/methods', '/auth/browser/session'],
        });
        expect(mutReqs.every((entry) => /\/principals\/[^/]+\/credentials/.test(entry.path))).toBe(true);
        expect(mutReqs.filter((entry) => entry.method === 'POST')).toHaveLength(1);
        expect(mutReqs.filter((entry) => entry.method === 'GET')).toHaveLength(1);
        await expect.poll(() => page.locator('table[aria-label="API keys"]').innerText()).toContain(`${baseName}-${label}`);
        mutationRecorder.dispose();
      }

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
    await page.getByLabel('Username').waitFor();
    expect(await page.content()).not.toContain('login/api-key');

    // /workspaces: fail ALL 3 automatic attempts (initial + 2 retries) with recorder attached, assert Retry button is visible inside Entry, then recover!
    const retryRecorder = new SpaRequestRecorder(page, fixture.server);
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
    await retryRecorder.waitForSettled(650);
    expect(attempts).toBe(3);
    expect(retryRecorder.summary().httpErrorCount).toBe(3);
    expect(await page.locator('main').innerText()).not.toContain('turned off');
    await page.getByRole('button', { name: 'Retry', exact: true }).click();
    await page.locator('input[name="email"]').waitFor();
    await retryRecorder.waitForSettled(650);
    expect(attempts).toBe(4);
    retryRecorder.dispose();
    await page.unroute('**/auth/browser/methods');

    // Pending eligible entry GET cancels cleanly at BOTH browser recorder and real bound server when navigating away (zero retry).
    // Warm `/` first so HomeEntry's root methods query is cached, then navigate in-SPA via `Continue to sign-in` to `/t/{tenant}/login`
    // (dispatches `GET /auth/browser/methods?tenant={tenant}` held by the Rust gate) and press browser Back (`page.goBack()`).
    // Staying in-SPA unmounts LoginPage and aborts the fetch via TanStack Query's AbortSignal inside the live document,
    // reliably emitting browser `requestfailed` (`ERR_ABORTED`) alongside Rust server cancellation with zero competing methods fetch.
    await page.goto(new URL('/', fixture.server).href);
    await page.getByLabel('Workspace').waitFor();
    await page.waitForLoadState('networkidle');
    await delayControl(fixture, 'reset');
    await delayControl(fixture, 'arm', { pathContains: '/auth/browser/methods', method: 'GET' });
    const cancelRecorder = new SpaRequestRecorder(page, fixture.server);
    try {
      await page.getByLabel('Workspace').fill(tenant.key);
      await page.getByRole('button', { name: 'Continue to sign-in', exact: true }).click();
      await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenant.key}/login`);
      await expect.poll(async () => {
        const status = await delayStatus(fixture);
        return [status.arrivedCount, status.inFlight];
      }).toEqual([1, 1]);
      await page.goBack();
      await expect.poll(() => new URL(page.url()).pathname).toBe('/');
      await expect.poll(async () => {
        const status = await delayStatus(fixture);
        return [status.arrivedCount, status.cancelledCount, status.completedCount, status.inFlight];
      }).toEqual([1, 1, 0, 0]);
      const cancelSettledMs = await cancelRecorder.waitForSettled(650);
      const cancelGate = await delayStatus(fixture);
      const cancelledMethods = cancelRecorder
        .byCategory('product')
        .filter((entry) => entry.path === `/auth/browser/methods?tenant=${tenant.key}`);
      expect(cancelledMethods).toHaveLength(1);
      expect(cancelledMethods[0]).toMatchObject({
        method: 'GET',
        cancelled: true,
        failed: true,
      });
      expect(cancelledMethods[0].endMs).not.toBeNull();
      expect(cancelRecorder.summary().cancelledCount).toBeGreaterThanOrEqual(1);
      expect(cancelGate.arrivedCount).toBe(1);
      expect(cancelGate.cancelledCount).toBe(1);
      expect(cancelGate.completedCount).toBe(0);
      expect(cancelGate.inFlight).toBe(0);
      expect(cancelSettledMs - cancelledMethods[0].endMs!).toBeGreaterThanOrEqual(650);
      console.info(
        `TASK003_CANCEL_METRICS=${JSON.stringify({
          attempts: cancelledMethods.length,
          browserCancelled: cancelRecorder.summary().cancelledCount,
          serverArrived: cancelGate.arrivedCount,
          serverCancelled: cancelGate.cancelledCount,
          serverCompleted: cancelGate.completedCount,
          serverInFlight: cancelGate.inFlight,
          quietMs: Math.round(cancelSettledMs - cancelledMethods[0].endMs!),
          settledMs: cancelSettledMs,
        })}`,
      );
    } finally {
      cancelRecorder.dispose();
      await delayControl(fixture, 'release');
      await delayControl(fixture, 'reset');
    }

    // Real browser-bound discovery continuation recovery against 21 real Rust workspaces:
    // Mailpit proof -> real POST /workspaces/verify (20 items + real next_cursor + wyrd_discovery cookie)
    // -> fault-inject ONLY 3 transient 503s on GET /workspaces?cursor=* -> Retry hits real Rust server
    // and appends workspace #21 without duplicating page 1 or redeeming the proof twice.
    expect(fixture.mail, 'managed Mailpit fixture required for discovery continuation').toBeTruthy();
    expect(fixture.discoveryPager, 'seeded 21-workspace discoveryPager fixture required').toBeTruthy();
    const pager = fixture.discoveryPager!;
    const expectedAll = [...pager.expectedPage1, ...pager.expectedPage2];
    let verifyPosts = 0;
    let continuationAttempts = 0;
    const onVerifyReq = (req: { method(): string; url(): string }) => {
      if (req.method() === 'POST' && new URL(req.url()).pathname === '/auth/browser/workspaces/verify') {
        verifyPosts += 1;
      }
    };
    page.on('request', onVerifyReq);
    await page.route('**/auth/browser/workspaces?cursor=*', async (route) => {
      continuationAttempts += 1;
      if (continuationAttempts <= 3) {
        await route.fulfill({
          status: 503,
          contentType: 'application/problem+json',
          body: JSON.stringify({ status: 503, title: 'Temporarily unavailable', remediation: 'Try again.' }),
        });
        return;
      }
      await route.continue();
    });
    await page.goto(new URL('/workspaces', fixture.server).href);
    await page.getByLabel('Email').fill(pager.email);
    await page.getByRole('button', { name: 'Email me a link', exact: true }).click();
    await page.getByTestId('check-email').waitFor();
    const pagerProofUrl = proofLink(await newestMail(fixture.mail!.api, pager.email));
    const contRecorder = new SpaRequestRecorder(page, fixture.server);
    await page.goto(pagerProofUrl);
    await expect.poll(() => page.locator('ul[aria-label="Workspaces for this address"] li').count()).toBe(pager.expectedPage1.length);
    const page1ListText = await page.locator('ul[aria-label="Workspaces for this address"]').innerText();
    expect(page1ListText).toContain(pager.expectedPage1[0]);
    expect(page1ListText).toContain(pager.expectedPage1[pager.expectedPage1.length - 1]);
    await page.getByRole('button', { name: 'More workspaces', exact: true }).click();
    await page.getByRole('button', { name: 'Retry', exact: true }).waitFor();
    await contRecorder.waitForSettled(650);
    expect(continuationAttempts).toBe(3);
    expect(contRecorder.summary().httpErrorCount).toBe(3);
    expect(verifyPosts).toBe(1);
    expect(await page.locator('ul[aria-label="Workspaces for this address"] li').count()).toBe(pager.expectedPage1.length);
    expect(await page.locator('[role="alert"]').first().isVisible()).toBe(true);
    await page.getByRole('button', { name: 'Retry', exact: true }).click();
    await expect.poll(() => page.locator('ul[aria-label="Workspaces for this address"] li').count()).toBe(expectedAll.length);
    const renderedHrefs = await page
      .locator('ul[aria-label="Workspaces for this address"] a')
      .evaluateAll((links) => links.map((a) => new URL((a as HTMLAnchorElement).href).pathname));
    expect(renderedHrefs).toEqual(expectedAll.map((slug) => `/t/${slug}/login`));
    expect(verifyPosts).toBe(1);
    expect(continuationAttempts).toBe(4);
    contRecorder.dispose();
    page.off('request', onVerifyReq);
    await page.unroute('**/auth/browser/workspaces?cursor=*');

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

    // Real NON-PLACEHOLDER lazy chunk failure (HomePage-*.js) while a REAL Account form stays mounted with unsaved draft!
    await signInOnPage(page, fixture.server, tenant.username, fixture.humanPassword, `/t/${tenant.key}/settings/account`);
    await page.getByPlaceholder('Jump to…').fill('unsaved-sidebar-draft');
    await page.route('**/assets/HomePage-*.js', (route) => route.fulfill({ status: 404, body: 'missing chunk' }));
    const initialHref = page.url();
    await page.getByRole('link', { name: 'Home', exact: true }).first().click();
    const banner = page.getByRole('region', { name: 'Application update available' });
    await banner.waitFor();
    expect(page.url()).toBe(initialHref);
    expect(await page.getByPlaceholder('Jump to…').inputValue()).toBe('unsaved-sidebar-draft');
    await banner.getByRole('button', { name: 'Dismiss', exact: true }).click();
    expect(await banner.count()).toBe(0);
    expect(await page.getByPlaceholder('Jump to…').inputValue()).toBe('unsaved-sidebar-draft');

    // Re-trigger chunk failure, then explicitly click Reload and confirm recovery on the same Rust origin.
    await page.getByRole('link', { name: 'Home', exact: true }).first().click();
    await banner.waitFor();
    await page.unroute('**/assets/HomePage-*.js');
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
    // Install a document-start MutationObserver before initial navigation so any
    // transient private DOM reveal during back_forward restoration is captured
    // continuously rather than only at polling instants.
    const tab2 = await context.newPage();
    await tab2.addInitScript(
      ({ accountPath, privateUsername }: { accountPath: string; privateUsername: string }) => {
        const navEntry = performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming | undefined;
        const navType = navEntry?.type ?? null;
        const obs = {
          navType,
          pageshowEvents: [] as Array<{ persisted: boolean; isTrusted: boolean }>,
          privateReveals: [] as string[],
          armed: window.location.pathname === accountPath && navType === 'back_forward',
          observer: null as MutationObserver | null,
          disarm() {
            this.armed = false;
            this.observer?.disconnect();
            this.observer = null;
          },
        };
        const recordIfRevealed = () => {
          if (!obs.armed) return;
          if (document.querySelector('[data-testid="profile"]')) obs.privateReveals.push('profile');
          if (document.querySelector('table[aria-label="API keys"] tbody tr')) obs.privateReveals.push('credential-row');
          if (document.querySelector('[data-testid="sidebar-recent"]')) obs.privateReveals.push('sidebar-recent');
          if (document.body?.innerText?.includes(privateUsername)) obs.privateReveals.push('username');
        };
        (window as unknown as { __wyrdRestoreObs?: typeof obs }).__wyrdRestoreObs = obs;
        window.addEventListener('pageshow', (event) => {
          obs.pageshowEvents.push({ persisted: event.persisted, isTrusted: event.isTrusted });
          recordIfRevealed();
        });
        if (obs.armed) {
          const observer = new MutationObserver(() => recordIfRevealed());
          obs.observer = observer;
          // Observe `document` (always a valid Node at `document_start`, before `document.documentElement` exists).
          observer.observe(document, { childList: true, subtree: true, characterData: true });
          recordIfRevealed();
        }
      },
      { accountPath: accountA, privateUsername: tenantA.username },
    );
    await tab2.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => tab2.locator('main').innerText()).toContain(tenantA.username);
    await tab2.getByPlaceholder('Jump to…').fill('tab2-draft');

    // Switch tab 1 locally from A -> B WHILE a real A credential read is held inside Rust!
    await delayControl(fixture, 'reset');
    await delayControl(fixture, 'arm', { pathContains: '/credentials', method: 'GET' });
    await tab1.getByRole('link', { name: 'Older keys', exact: true }).click();
    await expect.poll(async () => (await delayStatus(fixture)).inFlight).toBeGreaterThanOrEqual(1);
    const switchButtons = tab1.locator('section[aria-label="Session"] button:not([aria-current="true"])');
    await switchButtons.first().click();
    await expect.poll(async () => (await delayStatus(fixture)).cancelledCount).toBeGreaterThanOrEqual(1);
    await expect.poll(() => new URL(tab1.url()).pathname).toBe(`/t/${tenantB.key}`);
    await delayControl(fixture, 'release');
    await delayControl(fixture, 'reset');
    await tab1.goto(new URL(accountB, fixture.server).href);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(tenantB.username);
    // The switch lands on Home, whose sidebar has no Recent list, so check it on Account.
    expect(await tab1.getByTestId('sidebar-recent').innerText()).toContain('No recent items');
    expect(await tab2.getByPlaceholder('Jump to…').inputValue()).toBe('tab2-draft');
    expect(await tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);

    // Switcher appears only in Account (never on Home).
    await tab1.getByRole('link', { name: 'Home', exact: true }).first().click();
    await expect.poll(() => new URL(tab1.url()).pathname).toBe(`/t/${tenantB.key}`);
    await tab1.getByRole('heading', { name: /Failed verifications/ }).waitFor();
    expect(await tab1.getByText('Switch workspace').count()).toBe(0);

    // Real cold-document `back_forward` restoration (Account -> / -> goBack; Chromium runs with
    // `--disable-back-forward-cache`, so this exercises history document restoration, not BFCache)
    // with held 503 session check installed BEFORE restoring and continuous MutationObserver privacy tracking.
    await tab2.goto(new URL('/', fixture.server).href);
    await expect.poll(() => new URL(tab2.url()).pathname).toBe('/');
    let forceUnavailable = true;
    let failCount = 0;
    let holdRetrySuccess = false;
    let retryRustStatus: number | null = null;
    let firstHeldStarted!: () => void;
    let releaseFirstHeld!: () => void;
    let retrySuccessStarted!: () => void;
    let releaseRetrySuccess!: () => void;
    const firstHeldArrived = new Promise<void>((resolve) => {
      firstHeldStarted = resolve;
    });
    const firstHeldGate = new Promise<void>((resolve) => {
      releaseFirstHeld = resolve;
    });
    const retrySuccessArrived = new Promise<void>((resolve) => {
      retrySuccessStarted = resolve;
    });
    const retrySuccessGate = new Promise<void>((resolve) => {
      releaseRetrySuccess = resolve;
    });
    const isTenantASession = (url: URL) =>
      url.pathname === '/auth/browser/session' && url.searchParams.get('tenant') === tenantA.key;
    await tab2.route(isTenantASession, async (route) => {
      if (forceUnavailable) {
        failCount += 1;
        if (failCount === 1) {
          firstHeldStarted();
          await firstHeldGate;
        }
        await route.fulfill({ status: 503, contentType: 'application/problem+json', body: JSON.stringify({ status: 503, title: 'Unavailable' }) });
        return;
      }
      if (holdRetrySuccess) {
        holdRetrySuccess = false;
        // Obtain the genuine Rust HTTP 200 response while browser delivery remains held,
        // keeping the document-start MutationObserver armed through the full confirmation
        // round-trip until the exact pre-delivery boundary.
        const realSessionResponse = await route.fetch();
        retryRustStatus = realSessionResponse.status();
        retrySuccessStarted();
        await retrySuccessGate;
        await route.fulfill({ response: realSessionResponse });
        return;
      }
      await route.continue();
    });
    const readRestoreObs = () =>
      tab2.evaluate(() => {
        const obs = (window as unknown as {
          __wyrdRestoreObs?: {
            armed: boolean;
            navType: string | null;
            pageshowEvents: Array<{ persisted: boolean; isTrusted: boolean }>;
            privateReveals: string[];
          };
        }).__wyrdRestoreObs;
        return obs
          ? { armed: obs.armed, navType: obs.navType, pageshowEvents: obs.pageshowEvents, privateReveals: obs.privateReveals }
          : null;
      });
    const backNav = tab2.goBack({ waitUntil: 'domcontentloaded' });
    await firstHeldArrived;
    // Restore pathname check + verify genuine back_forward navigation + zero private reveal from document start.
    expect(new URL(tab2.url()).pathname).toBe(accountA);
    const heldObs = await readRestoreObs();
    expect(heldObs?.navType).toBe('back_forward');
    expect(heldObs?.armed).toBe(true);
    expect(heldObs?.privateReveals).toEqual([]);
    expect(await tab2.locator('[data-testid="profile"]').count()).toBe(0);
    await expect.poll(() => tab2.locator('body').innerText()).toContain('Checking session');
    releaseFirstHeld();
    await backNav;
    await tab2.getByRole('button', { name: 'Retry', exact: true }).waitFor();
    expect(failCount).toBeGreaterThanOrEqual(3);
    expect(await tab2.locator('[data-testid="profile"]').count()).toBe(0);
    expect((await readRestoreObs())?.privateReveals).toEqual([]);
    // Hold browser delivery of manual Retry's genuine Rust HTTP 200 response until AFTER Rust confirms
    // and we verify the MutationObserver stayed armed with zero private reveals through confirmation.
    forceUnavailable = false;
    holdRetrySuccess = true;
    const confirmedSessionRes = tab2.waitForResponse(
      (res) => isTenantASession(new URL(res.url())) && res.status() === 200,
    );
    await tab2.getByRole('button', { name: 'Retry', exact: true }).click();
    await retrySuccessArrived;
    expect(retryRustStatus).toBe(200);
    expect(await tab2.locator('[data-testid="profile"]').count()).toBe(0);
    const preDeliveryObs = await readRestoreObs();
    expect(preDeliveryObs?.armed).toBe(true);
    expect(preDeliveryObs?.privateReveals).toEqual([]);
    await tab2.evaluate(() => {
      (window as unknown as { __wyrdRestoreObs?: { disarm(): void } }).__wyrdRestoreObs?.disarm();
    });
    releaseRetrySuccess();
    expect((await confirmedSessionRes).status()).toBe(200);
    await expect.poll(() => tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);

    // Preserve populated version-zero BFCache `pageshow` (persisted: true) regression check separately,
    // including Checking session while held and zero profile elements after exhaustion alongside Retry.
    forceUnavailable = true;
    failCount = 0;
    let bfHeldStarted!: () => void;
    let releaseBfHeld!: () => void;
    const bfHeldArrived = new Promise<void>((resolve) => {
      bfHeldStarted = resolve;
    });
    const bfHeldGate = new Promise<void>((resolve) => {
      releaseBfHeld = resolve;
    });
    await tab2.unroute(isTenantASession);
    await tab2.route(isTenantASession, async (route) => {
      if (forceUnavailable) {
        failCount += 1;
        if (failCount === 1) {
          bfHeldStarted();
          await bfHeldGate;
        }
        await route.fulfill({ status: 503, contentType: 'application/problem+json', body: JSON.stringify({ status: 503, title: 'Unavailable' }) });
        return;
      }
      await route.continue();
    });
    await tab2.evaluate(() => {
      window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
    });
    await bfHeldArrived;
    expect(await tab2.locator('[data-testid="profile"]').count()).toBe(0);
    await expect.poll(() => tab2.locator('body').innerText()).toContain('Checking session');
    releaseBfHeld();
    await tab2.getByRole('button', { name: 'Retry', exact: true }).waitFor();
    expect(failCount).toBeGreaterThanOrEqual(3);
    expect(await tab2.locator('[data-testid="profile"]').count()).toBe(0);
    forceUnavailable = false;
    await tab2.getByRole('button', { name: 'Retry', exact: true }).click();
    await expect.poll(() => tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);
    await tab2.unroute(isTenantASession);

    // Populated resource refusal (403) on the SAME normalized page-1 key WITHOUT reloading:
    // POST /credentials succeeds 200 and invalidates GET .../credentials?limit=50 (no cursor), which returns 403.
    // Re-visiting Account from Home afterward proves the cache entry was truly evicted (fresh GET runs).
    const adminTokenA = await exchangeApiKey(fixture.server, tenantA.adminKey);
    expect(await tab2.locator('table[aria-label="API keys"] tbody tr').count()).toBeGreaterThan(0);
    const isPage1Credentials = (url: URL) =>
      url.pathname === `/v1/tenants/${tenantA.key}/principals/${tenantA.principalId}/credentials` &&
      !url.searchParams.get('cursor');
    await tab2.route(isPage1Credentials, (route) => {
      if (route.request().method() === 'GET') {
        void route.fulfill({
          status: 403,
          contentType: 'application/problem+json',
          body: JSON.stringify({
            code: 'WYRD_PERMISSION_403_DENIED_RBAC',
            title: 'Permission denied (RBAC)',
            status: 403,
            remediation: 'Ask an admin.',
          }),
        });
        return;
      }
      void route.continue();
    });
    await tab2.getByRole('button', { name: 'Create key', exact: true }).click();
    const refuseDialog = tab2.getByRole('dialog');
    await refuseDialog.waitFor();
    await refuseDialog.getByLabel('Name', { exact: true }).fill(`refuse-refresh-${Date.now()}`);
    await refuseDialog.locator('input[name="permission"]').first().check();
    const [refusePostRes, refuseGetRes] = await Promise.all([
      tab2.waitForResponse((res) => res.request().method() === 'POST' && /\/credentials$/.test(new URL(res.url()).pathname)),
      tab2.waitForResponse((res) => res.request().method() === 'GET' && /\/credentials\?limit=50$/.test(`${new URL(res.url()).pathname}${new URL(res.url()).search}`)),
      refuseDialog.getByRole('button', { name: 'Create key', exact: true }).click(),
    ]);
    expect(refusePostRes.status()).toBe(200);
    expect(refuseGetRes.status()).toBe(403);
    await expect.poll(() => tab2.locator('main').innerText()).toContain('Permission denied (RBAC)');
    expect(await tab2.locator('table[aria-label="API keys"] tbody tr').count()).toBe(0);
    expect(await tab2.locator('[data-testid="profile"]').innerText()).toContain(tenantA.username);
    expect(new URL(tab2.url()).pathname).toBe(accountA);
    await tab2.unroute(isPage1Credentials);
    // Confirm the refused page-1 cache entry was truly evicted (returning from Home performs a fresh GET).
    await tab2.getByRole('link', { name: 'Home', exact: true }).first().click();
    await expect.poll(() => new URL(tab2.url()).pathname).toBe(`/t/${tenantA.key}`);
    const [evictedRefresh] = await Promise.all([
      tab2.waitForResponse((res) => res.request().method() === 'GET' && /\/credentials\?limit=50$/.test(`${new URL(res.url()).pathname}${new URL(res.url()).search}`)),
      openAccount(tab2),
    ]);
    expect(evictedRefresh.status()).toBe(200);
    await expect.poll(() => tab2.locator('table[aria-label="API keys"] tbody tr').count()).toBeGreaterThan(0);

    // Same-user relogin isolation via confirmed real cancellation (no synthetic 200 stub):
    // hold lateTab's first real /credentials GET inside the Rust RequestGate, create an
    // authoritative marker key, complete a genuine password relogin as alpha-human in reloginTab,
    // prove the held old request aborts in both browser (requestfailed /ABORTED/) and Rust
    // (cancelledCount === 1), prove the replacement QueryClient dispatches a fresh GET that returns
    // HTTP 200 with markerKeyName, and prove warm Home -> Account reuse with zero extra GETs.
    const lateTab = await context.newPage();
    const reloginTab = await context.newPage();
    const lateCredPath = `/v1/tenants/${tenantA.key}/principals/${tenantA.principalId}/credentials`;
    let trackedOldRequest: import('playwright').Request | null = null;
    let replacementRequest: import('playwright').Request | null = null;
    let resolveOldTerminal!: (outcome: 'cancelled') => void;
    let rejectOldTerminal!: (err: Error) => void;
    const oldReqTerminal = new Promise<'cancelled'>((resolve, reject) => {
      resolveOldTerminal = resolve;
      rejectOldTerminal = reject;
    });
    const onLateRequest = (req: import('playwright').Request) => {
      if (req.method() !== 'GET' || new URL(req.url()).pathname !== lateCredPath) return;
      if (!trackedOldRequest) {
        trackedOldRequest = req;
      } else if (!replacementRequest) {
        replacementRequest = req;
      }
    };
    const onLateRequestFailed = (req: import('playwright').Request) => {
      if (!trackedOldRequest || req !== trackedOldRequest) return;
      const errorText = req.failure()?.errorText ?? '';
      if (/ABORTED/i.test(errorText)) {
        resolveOldTerminal('cancelled');
      } else {
        rejectOldTerminal(new Error(`Unexpected failure for held relogin request: ${errorText}`));
      }
    };
    const onLateRequestFinished = (req: import('playwright').Request) => {
      if (!trackedOldRequest || req !== trackedOldRequest) return;
      rejectOldTerminal(new Error('Held pre-relogin credential request finished instead of cancelling'));
    };
    try {
      await lateTab.goto(new URL(accountA, fixture.server).href);
      await expect.poll(() => lateTab.locator('main').innerText()).toContain(tenantA.username);
      await delayControl(fixture, 'reset');
      await delayControl(fixture, 'arm', { pathContains: lateCredPath, method: 'GET' });
      lateTab.on('request', onLateRequest);
      lateTab.on('requestfailed', onLateRequestFailed);
      lateTab.on('requestfinished', onLateRequestFinished);

      const oldLoadPromise = lateTab.reload({ waitUntil: 'domcontentloaded' });
      await expect.poll(async () => {
        const status = await delayStatus(fixture);
        return [status.arrivedCount, status.inFlight, trackedOldRequest !== null];
      }).toEqual([1, 1, true]);

      const markerKeyName = `relogin-marker-${Date.now()}`;
      const markerRes = await fetch(`${fixture.server}${lateCredPath}`, {
        method: 'POST',
        headers: {
          'x-wyrd-access-token': `Bearer ${adminTokenA}`,
          'content-type': 'application/json',
          'idempotency-key': crypto.randomUUID(),
        },
        body: JSON.stringify({ name: markerKeyName, permission_ceiling: ['cards:read'], expires_in: 86400 }),
      });
      expect(markerRes.status).toBe(200);

      await reloginTab.goto(new URL(`/t/${tenantA.key}/login?next=${encodeURIComponent(accountA)}`, fixture.server).href);
      await submitPasswordLogin(reloginTab, tenantA.username, fixture.humanPassword);
      await expect.poll(() => new URL(reloginTab.url()).pathname).toBe(accountA);

      // Old held request must abort in browser and cancel at Rust before replacement completes.
      const reloginOldOutcome = await oldReqTerminal;
      expect(reloginOldOutcome).toBe('cancelled');
      await expect.poll(async () => {
        const status = await delayStatus(fixture);
        return [status.arrivedCount, status.cancelledCount, status.completedCount, status.inFlight, replacementRequest !== null];
      }).toEqual([2, 1, 0, 1, true]);
      await oldLoadPromise;

      const replacementResponsePromise = lateTab.waitForResponse(
        (res) => res.request() === replacementRequest,
      );
      await delayControl(fixture, 'release');
      const replacementResponse = await replacementResponsePromise;
      expect(replacementResponse.status()).toBe(200);
      const replacementBody = (await replacementResponse.json()) as { credentials: Array<{ name: string }> };
      expect(replacementBody.credentials.map((row) => row.name)).toContain(markerKeyName);
      await expect.poll(() => lateTab.getByTestId('credential-name').allTextContents()).toContain(markerKeyName);

      // Verify warm replacement cache reuse across SPA Home -> Account navigation and empty Recent.
      let postReloginCredGets = 0;
      const countPostReloginGets = (req: import('playwright').Request) => {
        if (req.method() === 'GET' && new URL(req.url()).pathname === lateCredPath) {
          postReloginCredGets += 1;
        }
      };
      lateTab.on('request', countPostReloginGets);
      try {
        await lateTab.getByRole('link', { name: 'Home', exact: true }).first().click();
        await expect.poll(() => new URL(lateTab.url()).pathname).toBe(`/t/${tenantA.key}`);
        await openAccount(lateTab);
        await expect.poll(() => new URL(lateTab.url()).pathname).toBe(accountA);
        await expect.poll(() => lateTab.getByTestId('credential-name').allTextContents()).toContain(markerKeyName);
        expect(postReloginCredGets).toBe(0);
        expect(await lateTab.getByTestId('sidebar-recent').innerText()).toContain('No recent items');
      } finally {
        lateTab.off('request', countPostReloginGets);
      }
      console.info(`TASK003_RELOGIN_OLD_OUTCOME=${reloginOldOutcome}`);
    } finally {
      lateTab.off('request', onLateRequest);
      lateTab.off('requestfailed', onLateRequestFailed);
      lateTab.off('requestfinished', onLateRequestFinished);
      await delayControl(fixture, 'release');
      await delayControl(fixture, 'reset');
      await reloginTab.close();
      await lateTab.close();
    }

    // Real sibling logout while a live Account read is held cancels the read at Rust and reconciles BOTH tabs (leaving B authenticated!).
    const tabA2 = await context.newPage();
    await tabA2.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => tabA2.locator('main').innerText()).toContain(tenantA.username);
    await delayControl(fixture, 'reset');
    await delayControl(fixture, 'arm', { pathContains: '/credentials', method: 'GET' });
    await tabA2.getByRole('button', { name: 'Create key', exact: true }).click();
    const logoutHoldDialog = tabA2.getByRole('dialog');
    await logoutHoldDialog.waitFor();
    await logoutHoldDialog.getByLabel('Name', { exact: true }).fill(`logout-hold-${Date.now()}`);
    await logoutHoldDialog.locator('input[name="permission"]').first().check();
    await Promise.all([
      tabA2.waitForResponse((res) => res.request().method() === 'POST' && /\/credentials$/.test(new URL(res.url()).pathname)),
      logoutHoldDialog.getByRole('button', { name: 'Create key', exact: true }).click(),
    ]);
    await expect.poll(async () => (await delayStatus(fixture)).inFlight).toBeGreaterThanOrEqual(1);
    await tab2.getByRole('button', { name: /^Signed in as / }).click();
    await tab2.getByRole('dialog', { name: 'Account menu' }).getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect.poll(async () => (await delayStatus(fixture)).cancelledCount).toBeGreaterThanOrEqual(1);
    await expect.poll(() => new URL(tab2.url()).pathname).toBe(`/t/${tenantA.key}/login`);
    await expect.poll(() => new URL(tabA2.url()).pathname).toBe(`/t/${tenantA.key}/login`);
    await delayControl(fixture, 'release');
    await delayControl(fixture, 'reset');

    // Independent workspace B tab stays authenticated after workspace A logout.
    await tab1.goto(new URL(accountB, fixture.server).href);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(tenantB.username);

    // Confirmed expiry sibling reconciliation: throwaway user with 2 tabs; session ends server-side,
    // tab 1 hits 401 -> broadcasts expired -> sibling tab 2 reconciles to login with zero loop.
    const expUser = `exp-sib-${Date.now()}`;
    const expPw = 'expire-sibling-passphrase-123';
    await createHumanUser(fixture.server, tenantA.key, tenantA.adminKey, expUser, expPw, [{ role: 'viewer', scope: 'all' }]);
    const expCtx = await chrome.newContext(browserContext);
    const expTab1 = await expCtx.newPage();
    const expTab2 = await expCtx.newPage();
    await signInOnPage(expTab1, fixture.server, expUser, expPw, accountA);
    await expTab2.goto(new URL(accountA, fixture.server).href);
    await expect.poll(() => expTab2.locator('[data-testid="profile"]').innerText()).toContain(expUser);
    let siblingSessionChecks = 0;
    expTab2.on('request', (req) => {
      if (req.url().includes(`/auth/browser/session?tenant=${tenantA.key}`)) siblingSessionChecks += 1;
    });
    // Revoke server session silently (no BroadcastChannel), then trigger a real credentials read in tab 1 -> real 401!
    const logoutStatus = await expTab1.evaluate(async (tenantKey) => {
      const res = await fetch('/auth/browser/logout', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ tenant: tenantKey }),
      });
      return res.status;
    }, tenantA.key);
    expect(logoutStatus).toBeLessThan(300);
    await expTab1.getByRole('button', { name: 'Create key', exact: true }).click();
    const expDialog = expTab1.getByRole('dialog');
    await expDialog.waitFor();
    await expDialog.getByLabel('Name', { exact: true }).fill(`exp-trigger-${Date.now()}`);
    await expDialog.locator('input[name="permission"]').first().check();
    await expDialog.getByRole('button', { name: 'Create key', exact: true }).click();
    await expect.poll(() => new URL(expTab1.url()).pathname).toBe(`/t/${tenantA.key}/login`);
    await expect.poll(() => new URL(expTab2.url()).pathname).toBe(`/t/${tenantA.key}/login`);
    expect(siblingSessionChecks).toBeGreaterThanOrEqual(1);
    expect(siblingSessionChecks).toBeLessThanOrEqual(2);
    // Unrelated workspace B remains authenticated after workspace A expiry.
    await tab1.goto(new URL(accountB, fixture.server).href);
    await expect.poll(() => tab1.locator('main').innerText()).toContain(tenantB.username);
    await expCtx.close();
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
    const summaryDir = screenshotDir ?? '/tmp/wyrd-task-003-visual-summary';
    mkdirSync(summaryDir, { recursive: true });
    const summary: Array<{ study: string; state: string; theme: string; width: number; overflow: number; consoleErrors: number }> = [];
    const capture = async (study: string, state: string) => {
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
          expect(overflow, `${study}/${state} ${theme} ${width}`).toBeLessThanOrEqual(width);
          expect(await page.locator('h1').isVisible(), `${study}/${state} h1`).toBe(true);
          summary.push({ study, state, theme, width, overflow, consoleErrors: errors.length });
          if (screenshotDir) {
            await page.screenshot({ path: join(screenshotDir, `${study}-${state}-${theme}-${width}.png`), fullPage: true, animations: 'disabled' });
          }
        }
      }
    };

    // 1. workspace-entry: available, disabled, unavailable
    await page.goto(new URL('/', fixture.server).href);
    await capture('workspace-entry', 'available');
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
    await capture('workspace-entry', 'disabled');
    await page.unroute('**/auth/browser/methods');
    await page.route('**/auth/browser/methods', (route) =>
      route.fulfill({ status: 503, contentType: 'application/problem+json', body: JSON.stringify({ status: 503, title: 'Unavailable' }) }),
    );
    await page.goto(new URL('/workspaces', fixture.server).href);
    await page.getByRole('button', { name: 'Retry', exact: true }).waitFor();
    await capture('workspace-entry', 'unavailable');
    await page.unroute('**/auth/browser/methods');

    // 2. workspace-login: default, failure, and mandatory SSO (when present)
    await page.goto(new URL(`/t/${tenant.key}/login`, fixture.server).href);
    await capture('workspace-login', 'default');
    await submitPasswordLogin(page, tenant.username, 'wrong-password-for-visual-check');
    await expect.poll(() => page.locator('[role="alert"]').first().isVisible()).toBe(true);
    await capture('workspace-login', 'failure');
    expect(fixture.mandatorySsoTenant, 'mandatorySsoTenant fixture required for visual audit').toBeTruthy();
    await page.goto(new URL(`/t/${fixture.mandatorySsoTenant!.key}/login`, fixture.server).href);
    await page.getByRole('button', { name: 'Sign in with SSO', exact: true }).waitFor();
    await capture('workspace-login', 'mandatory-sso');

    // 3. invitation: form & expired refusal
    await page.goto(new URL(`/t/${tenant.key}/signup`, fixture.server).href);
    await capture('invitation', 'default');
    expect(tenant.expiredInvitationCode, 'expiredInvitationCode fixture required for visual audit').toBeTruthy();
    await page.goto(new URL(`/t/${tenant.key}/signup#invitation=${encodeURIComponent(tenant.expiredInvitationCode!)}`, fixture.server).href);
    await page.getByLabel('Username').fill('visual-expired');
    await page.getByLabel('Password').fill('visual-expired-pass-123');
    await page.getByRole('button', { name: 'Create account', exact: true }).click();
    await expect.poll(() => page.locator('[role="alert"]').first().isVisible()).toBe(true);
    await capture('invitation', 'expired');

    // 4. password-reset: mail/direct-code entry
    await page.goto(new URL(`/t/${tenant.key}/reset`, fixture.server).href);
    await capture('password-reset', 'default');

    // 5. shells & 6. account: populated + workspace switcher, editor modal, recovery modal, empty credentials
    const tenantB = fixture.tenants[1];
    await signInOnPage(page, fixture.server, tenantB.username, fixture.humanPassword, `/t/${tenantB.key}/settings/account`);
    await signInOnPage(page, fixture.server, tenant.username, fixture.humanPassword, `/t/${tenant.key}/settings/account`);
    await expect.poll(() => page.locator('main').innerText()).toContain(tenant.username);
    expect(await page.locator('section[aria-label="Session"] button:not([aria-current="true"])').count()).toBeGreaterThanOrEqual(1);
    const monoFont = await page.locator('table[aria-label="API keys"] td.font-mono').first().evaluate((el) => getComputedStyle(el).fontFamily);
    expect(monoFont).toContain('IBM Plex Mono');
    const localScroll = await page.locator('table[aria-label="API keys"]').evaluate((table) => table.parentElement?.className ?? '');
    expect(localScroll).toContain('overflow-x-auto');
    // At narrow 390px viewport, verify local horizontal scroll wrapper absorbs table width while document stays overflow-free.
    await page.setViewportSize({ width: 390, height: 844 });
    const narrowTableMetrics = await page.locator('table[aria-label="API keys"]').evaluate((table) => {
      const wrap = table.parentElement;
      return {
        docOverflow: document.documentElement.scrollWidth,
        wrapScrollWidth: wrap?.scrollWidth ?? 0,
        wrapClientWidth: wrap?.clientWidth ?? 0,
      };
    });
    expect(narrowTableMetrics.docOverflow).toBeLessThanOrEqual(390);
    expect(narrowTableMetrics.wrapScrollWidth).toBeGreaterThan(narrowTableMetrics.wrapClientWidth);
    // Visible focus indicator check on keyboard navigation.
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.keyboard.press('Tab');
    const hasFocusStyle = await page.evaluate(() => {
      const el = document.activeElement;
      if (!el) return false;
      const style = getComputedStyle(el);
      return style.outlineStyle !== 'none' || style.boxShadow !== 'none';
    });
    expect(hasFocusStyle).toBe(true);
    await capture('shells', 'account-populated');
    await page.getByRole('button', { name: 'Create key', exact: true }).click();
    await page.getByRole('dialog').waitFor();
    await capture('account', 'editor-modal');
    await page.keyboard.press('Escape');
    const recBtn = page.getByRole('button', { name: /recovery email/i });
    expect(await recBtn.count(), 'recovery email button required for visual audit').toBeGreaterThan(0);
    await recBtn.first().click();
    await page.getByRole('dialog').waitFor();
    await capture('account', 'recovery');
    await page.keyboard.press('Escape');

    // Empty credentials state on a clean throwaway user across all 3 widths × 2 themes,
    // attaching error tracking BEFORE navigation and proving real empty 200 payload + `No keys yet`.
    const emptyUser = `empty-vis-${Date.now()}`;
    const emptyPw = 'empty-visual-pass-123';
    await createHumanUser(fixture.server, tenant.key, tenant.adminKey, emptyUser, emptyPw, [{ role: 'viewer', scope: 'all' }]);
    const emptyCtx = await chrome.newContext(browserContext);
    const emptyPage = await emptyCtx.newPage();
    const emptyErrors = trackErrors(emptyPage);
    const emptyCredsPromise = emptyPage.waitForResponse(
      (res) =>
        res.request().method() === 'GET' &&
        /\/v1\/tenants\/[^/]+\/principals\/[^/]+\/credentials\?limit=50$/.test(
          `${new URL(res.url()).pathname}${new URL(res.url()).search}`,
        ),
    );
    await signInOnPage(emptyPage, fixture.server, emptyUser, emptyPw, `/t/${tenant.key}/settings/account`);
    const emptyCredsRes = await emptyCredsPromise;
    expect(emptyCredsRes.status()).toBe(200);
    const emptyCredsBody = (await emptyCredsRes.json()) as { credentials: unknown[] };
    expect(emptyCredsBody.credentials).toEqual([]);
    await expect.poll(() => emptyPage.locator('main').innerText()).toContain(emptyUser);
    await expect.poll(() => emptyPage.locator('main').innerText()).toContain('No keys yet');
    expect(await emptyPage.locator('main').innerText()).not.toContain('Reading keys');
    expect(await emptyPage.locator('[role="alert"]').count()).toBe(0);
    for (const theme of ['dark', 'light'] as const) {
      await emptyPage.evaluate((mode) => {
        document.documentElement.classList.toggle('dark', mode === 'dark');
      }, theme);
      for (const [width, height] of [
        [1440, 900],
        [1280, 800],
        [390, 844],
      ] as const) {
        await emptyPage.setViewportSize({ width, height });
        const overflow = await emptyPage.evaluate(() => document.documentElement.scrollWidth);
        expect(overflow, `account/empty ${theme} ${width}`).toBeLessThanOrEqual(width);
        expect(await emptyPage.locator('main').innerText()).toContain('No keys yet');
        summary.push({ study: 'account', state: 'empty', theme, width, overflow, consoleErrors: emptyErrors.length });
        if (screenshotDir) {
          await emptyPage.screenshot({
            path: join(screenshotDir, `account-empty-${theme}-${width}.png`),
            fullPage: true,
            animations: 'disabled',
          });
        }
      }
    }
    expect(emptyErrors).toEqual([]);
    await emptyCtx.close();

    writeFileSync(join(summaryDir, 'visual-summary.json'), JSON.stringify({ capturedAt: new Date().toISOString(), entries: summary }, null, 2));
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

    // Expired invitation (backdated in Postgres by fixture) returns exact 401 WYRD_AUTH_401_ONE_TIME_CODE_INVALID
    // and grants zero authenticated session before proceeding to the valid invitation.
    expect(tenant.expiredInvitationCode, 'expiredInvitationCode fixture required').toBeTruthy();
    await page.goto(new URL(`/t/${tenant.key}/signup#invitation=${encodeURIComponent(tenant.expiredInvitationCode!)}`, fixture.server).href);
    await page.getByLabel('Username').fill(`expired-u-${runId}`);
    await page.getByLabel('Password').fill('a-strong-passphrase-for-invite-789');
    const [expiredInviteRes] = await Promise.all([
      page.waitForResponse(
        (res) => res.request().method() === 'POST' && new URL(res.url()).pathname === '/auth/browser/password/signup',
      ),
      page.getByRole('button', { name: 'Create account', exact: true }).click(),
    ]);
    expect(expiredInviteRes.status()).toBe(401);
    expect(
      (expiredInviteRes.request().postDataJSON() as { invitation_code?: string }).invitation_code ===
        tenant.expiredInvitationCode,
    ).toBe(true);
    const expiredInviteProblem = (await expiredInviteRes.json()) as { code?: string };
    expect(expiredInviteProblem.code).toBe('WYRD_AUTH_401_ONE_TIME_CODE_INVALID');
    await expect.poll(() => page.locator('[role="alert"]').first().isVisible()).toBe(true);
    expect(new URL(page.url()).pathname).toBe(`/t/${tenant.key}/signup`);
    const expiredSessionCheck = await page.evaluate(async (tenantKey) => {
      const res = await fetch(`/auth/browser/session?tenant=${encodeURIComponent(tenantKey)}`, { credentials: 'same-origin' });
      return res.status;
    }, tenant.key);
    expect(expiredSessionCheck).toBe(401);

    // Valid invitation enrolls and signs in to the workspace.
    const invitedUser = `invited-u-${runId}`;
    const invitedPw = 'a-strong-passphrase-for-invite-456';
    await page.goto(new URL(`/t/${tenant.key}/signup#invitation=${encodeURIComponent(validCode)}`, fixture.server).href);
    await page.getByLabel('Username').fill(invitedUser);
    await page.getByLabel('Password').fill(invitedPw);
    await page.getByRole('button', { name: 'Create account', exact: true }).click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenant.key}`);

    // Direct admin reset code (no mail): invalid refused, valid rotates + revokes sibling + no auto-login + reuse refused!
    const { principalId: resetPrincipalId } = await createHumanUser(
      fixture.server,
      tenant.key,
      tenant.adminKey,
      `reset-u-${runId}`,
      'initial-reset-passphrase-123',
      [{ role: 'viewer', scope: 'all' }],
    );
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

    // Expired reset code (backdated in Postgres by fixture) rejected cleanly without access.
    expect(tenant.expiredResetCode, 'expiredResetCode fixture required').toBeTruthy();
    await resetPage.getByLabel('Reset code').fill(tenant.expiredResetCode!);
    await resetPage.getByRole('button', { name: 'Set password', exact: true }).click();
    await expect.poll(() => resetPage.locator('[role="alert"]').first().innerText()).toContain('not accepted');
    expect(new URL(resetPage.url()).pathname).toBe(`/t/${tenant.key}/reset`);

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
  expect(fixture.mail, 'managed Mailpit fixture required for mail-backed acceptance journey').toBeTruthy();
  expect(fixture.platformToken, 'platformToken required for mail-backed acceptance journey').toBeTruthy();
  const mail = fixture.mail!;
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

  const chrome = await chromium.launch();
  try {
    const ctx1 = await chrome.newContext(browserContext);
    const page1 = await ctx1.newPage();

    // Verified signup creates a real workspace and authenticates owner.
    await page1.goto(new URL('/signup', fixture.server).href);
    await page1.getByLabel('Email').fill(ownerEmail);
    await page1.getByRole('button', { name: 'Continue with email', exact: true }).click();
    await page1.getByTestId('check-email').waitFor();
    const signupUrl = proofLink(await newestMail(mail.api, ownerEmail));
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
    const discUrl = proofLink(await newestMail(mail.api, ownerEmail));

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
    const contactUrl = proofLink(await newestMail(mail.api, recoveryEmail));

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
    const mailedResetText = await newestMail(mail.api, recoveryEmail);
    const mailedResetCode = extractResetCode(mailedResetText);
    await resetPage.getByLabel('Reset code').fill(mailedResetCode);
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
  expect(fixture.providers?.keycloakIssuer, 'managed Keycloak fixture required for provider acceptance journey').toBeTruthy();
  expect(fixture.ssoTenant, 'ssoTenant fixture required for provider acceptance journey').toBeTruthy();
  expect(fixture.mandatorySsoTenant, 'mandatorySsoTenant fixture required for provider acceptance journey').toBeTruthy();
  const sso = fixture.ssoTenant!;
  const mandatory = fixture.mandatorySsoTenant!;
  const ssoTenant = sso.key;
  const kcUser = { username: sso.username, password: sso.password };
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    await page.goto(new URL(`/t/${ssoTenant}/login`, fixture.server).href);
    const ssoButton = page.getByRole('button', { name: 'Sign in with SSO', exact: true });
    await ssoButton.waitFor();

    // Verify exact advertised provider button order matches fixture expectations.
    const expectedProviders = sso.expectedProviders ?? [];
    const providerLabels = await page
      .locator('button')
      .evaluateAll((buttons) =>
        buttons
          .map((btn) => btn.textContent?.trim() ?? '')
          .filter((text) => text.startsWith('Continue with ')),
      );
    const providerNames: Record<string, string> = { google: 'Google', github: 'GitHub', gitlab: 'GitLab', microsoft: 'Microsoft', okta: 'Okta' };
    expect(providerLabels).toEqual(expectedProviders.map((p) => `Continue with ${providerNames[p] ?? p}`));

    // Complete real Keycloak sign-in through browser redirects to fixed tenant Home.
    await ssoButton.click();
    await page.waitForURL((url) => url.origin !== new URL(fixture.server).origin);
    await page.locator('input[name="username"], input[name="login"]').first().fill(kcUser.username);
    await page.locator('input[name="password"]').first().fill(kcUser.password);
    await page.locator('button[type="submit"], input[type="submit"]').first().click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${ssoTenant}`);

    // Open sibling tab on Account AND unrelated board-a tab BEFORE running a second provider login.
    // Await BOTH Alice's initial profile AND empty page-1 credentials GET before issuing the marker
    // so the sibling's populated baseline cache is established before the second provider login.
    const sibling = await context.newPage();
    const initialProfilePromise = sibling.waitForResponse(
      (res) =>
        res.request().method() === 'GET' &&
        new URL(res.url()).pathname === `/v1/tenants/${ssoTenant}/principals/me`,
    );
    const initialCredentialsPromise = sibling.waitForResponse(
      (res) =>
        res.request().method() === 'GET' &&
        /^\/v1\/tenants\/[^/]+\/principals\/[^/]+\/credentials$/.test(new URL(res.url()).pathname) &&
        new URL(res.url()).searchParams.get('limit') === '50',
    );
    await sibling.goto(new URL(`/t/${ssoTenant}/settings/account`, fixture.server).href);
    const [initialProfile, initialCredentials] = await Promise.all([initialProfilePromise, initialCredentialsPromise]);
    expect(initialProfile.status()).toBe(200);
    expect(initialCredentials.status()).toBe(200);
    const alice = (await initialProfile.json()) as { principal_id: string; email?: string; username?: string };
    const initialKeys = (await initialCredentials.json()) as { credentials: unknown[] };
    expect(alice.email).toBe('alice@wyrd.test');
    expect(initialKeys.credentials).toEqual([]);
    await expect.poll(() => sibling.locator('[data-testid="profile"]').innerText()).toContain('alice@wyrd.test');
    await expect.poll(() => sibling.locator('main').innerText()).toContain('No keys yet');

    const unrelatedTenant = fixture.tenants[0];
    const unrelatedTab = await context.newPage();
    await signInOnPage(unrelatedTab, fixture.server, unrelatedTenant.username, fixture.humanPassword, `/t/${unrelatedTenant.key}/settings/account`);
    await expect.poll(() => unrelatedTab.locator('[data-testid="profile"]').isVisible()).toBe(true);

    const aliceCredPath = `/v1/tenants/${ssoTenant}/principals/${alice.principal_id}/credentials`;
    const isSsoSession = (url: URL) =>
      url.pathname === '/auth/browser/session' && url.searchParams.get('tenant') === ssoTenant;
    const isAlicePage1Creds = (url: URL) =>
      url.pathname === aliceCredPath && url.searchParams.get('limit') === '50' && !url.searchParams.get('cursor');
    const siblingEvents: Array<{ kind: 'session-req' | 'session-ok' | 'cred-req' | 'cred-ok'; request: import('playwright').Request }> = [];
    let unrelatedReconcileCount = 0;
    sibling.on('request', (req) => {
      if (req.method() !== 'GET') return;
      const url = new URL(req.url());
      if (isSsoSession(url)) siblingEvents.push({ kind: 'session-req', request: req });
      if (isAlicePage1Creds(url)) siblingEvents.push({ kind: 'cred-req', request: req });
    });
    sibling.on('response', (res) => {
      if (res.request().method() !== 'GET') return;
      const url = new URL(res.url());
      if (isSsoSession(url) && res.status() === 200) {
        siblingEvents.push({ kind: 'session-ok', request: res.request() });
      }
      if (isAlicePage1Creds(url) && res.status() === 200) {
        siblingEvents.push({ kind: 'cred-ok', request: res.request() });
      }
    });
    unrelatedTab.on('request', (req) => {
      if (req.url().includes(`/auth/browser/session?tenant=${unrelatedTenant.key}`)) unrelatedReconcileCount += 1;
    });

    // Ordinary Home visit must NOT broadcast a login change to sibling tabs.
    await page.goto(new URL(`/t/${ssoTenant}`, fixture.server).href);
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${ssoTenant}`);
    await page.waitForTimeout(300);
    expect(siblingEvents).toHaveLength(0);

    // Second provider login (use `?next=` so LoginPage renders SSO button even with active cookie)
    // completes back to fixed /t/{ssoTenant} and MUST broadcast to replace sibling's cached QueryClient:
    // seed a fresh server-authoritative marker key for Alice AFTER sibling loaded her cached empty keys,
    // verify zero intervening sibling credential requests, then verify ordered session-ok -> cred-req -> cred-ok
    // carrying sameViewerMarkerKey while leaving unrelated board-a untouched (0 checks).
    const ssoAdminToken = await exchangeApiKey(fixture.server, sso.adminKey);
    const sameViewerMarkerKey = `sso-same-viewer-marker-${Date.now()}`;
    const ssoMarkerRes = await fetch(`${fixture.server}${aliceCredPath}`, {
      method: 'POST',
      headers: {
        'x-wyrd-access-token': `Bearer ${ssoAdminToken}`,
        'content-type': 'application/json',
        'idempotency-key': crypto.randomUUID(),
      },
      body: JSON.stringify({ name: sameViewerMarkerKey, permission_ceiling: ['cards:read'], expires_in: 86400 }),
    });
    expect(ssoMarkerRes.status).toBe(200);
    expect(siblingEvents).toHaveLength(0);
    expect(await sibling.locator('main').innerText()).toContain('No keys yet');
    expect(await sibling.locator('main').innerText()).not.toContain(sameViewerMarkerKey);

    const siblingReconcileResponse = sibling.waitForResponse(
      (res) => res.request().method() === 'GET' && isSsoSession(new URL(res.url())) && res.status() === 200,
    );
    const siblingReplacementCreds = sibling.waitForResponse(
      (res) => res.request().method() === 'GET' && isAlicePage1Creds(new URL(res.url())) && res.status() === 200,
    );
    await page.goto(new URL(`/t/${ssoTenant}/login?next=${encodeURIComponent(`/t/${ssoTenant}`)}`, fixture.server).href);
    await page.getByRole('button', { name: 'Sign in with SSO', exact: true }).click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${ssoTenant}`);
    const [reconcileRes, replacementCredsRes] = await Promise.all([siblingReconcileResponse, siblingReplacementCreds]);
    expect(reconcileRes.status()).toBe(200);
    expect(replacementCredsRes.status()).toBe(200);
    const replacementCredsBody = (await replacementCredsRes.json()) as { credentials: Array<{ name: string }> };
    expect(replacementCredsBody.credentials.map((row) => row.name)).toContain(sameViewerMarkerKey);
    const sessionOkIdx = siblingEvents.findIndex((e) => e.kind === 'session-ok' && e.request === reconcileRes.request());
    const credReqIdx = siblingEvents.findIndex((e) => e.kind === 'cred-req' && e.request === replacementCredsRes.request());
    const credOkIdx = siblingEvents.findIndex((e) => e.kind === 'cred-ok' && e.request === replacementCredsRes.request());
    expect(sessionOkIdx).toBeGreaterThanOrEqual(0);
    expect(credReqIdx).toBeGreaterThan(sessionOkIdx);
    expect(credOkIdx).toBeGreaterThan(credReqIdx);
    expect(unrelatedReconcileCount).toBe(0);
    await expect.poll(() => sibling.locator('[data-testid="profile"]').innerText()).toContain('alice@wyrd.test');
    await expect.poll(() => sibling.getByTestId('credential-name').allTextContents()).toContain(sameViewerMarkerKey);

    // Changed-viewer provider completion: clear ONLY Keycloak's localhost SSO cookie (keeping 127.0.0.1 Wyrd cookies),
    // sign in via Keycloak as bob, and verify sibling switches from alice to bob while unrelated board-a stays untouched.
    const kcHost = new URL(fixture.providers!.keycloakIssuer!).hostname;
    await context.clearCookies({ domain: kcHost });
    const changedViewerResponse = sibling.waitForResponse(
      (res) => res.url().includes(`/auth/browser/session?tenant=${ssoTenant}`) && res.status() === 200,
    );
    await page.goto(new URL(`/t/${ssoTenant}/login?next=${encodeURIComponent(`/t/${ssoTenant}`)}`, fixture.server).href);
    await page.getByRole('button', { name: 'Sign in with SSO', exact: true }).click();
    await page.waitForURL((url) => url.origin !== new URL(fixture.server).origin);
    await page.locator('input[name="username"], input[name="login"]').first().fill('bob');
    await page.locator('input[name="password"]').first().fill('wyrd-test');
    await page.locator('button[type="submit"], input[type="submit"]').first().click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${ssoTenant}`);
    expect((await changedViewerResponse).status()).toBe(200);
    await expect.poll(() => sibling.locator('[data-testid="profile"]').innerText()).toContain('bob@wyrd.test');
    expect(await sibling.locator('[data-testid="profile"]').innerText()).not.toContain('alice@wyrd.test');
    expect(unrelatedReconcileCount).toBe(0);
    expect(await unrelatedTab.locator('[data-testid="profile"]').innerText()).toContain(unrelatedTenant.username);
    await sibling.close();
    await unrelatedTab.close();

    // Dedicated mandatory SSO tenant: wait for SSO button to confirm page loaded cleanly (not 503),
    // then assert password controls are absent on BOTH /login and /signup invitation.
    const mandatoryKey = mandatory!.key;
    await page.goto(new URL(`/t/${mandatoryKey}/login`, fixture.server).href);
    await page.getByRole('button', { name: 'Sign in with SSO', exact: true }).waitFor();
    expect(await page.locator('input[name="username"]').count()).toBe(0);
    expect(await page.locator('input[name="password"]').count()).toBe(0);
    const [mandatorySignupMethods] = await Promise.all([
      page.waitForResponse(
        (res) =>
          res.url().includes(`/auth/browser/methods?tenant=${mandatoryKey}`) &&
          res.status() === 200,
      ),
      page.goto(new URL(`/t/${mandatoryKey}/signup`, fixture.server).href),
    ]);
    expect(mandatorySignupMethods.status()).toBe(200);
    await page.getByRole('heading', { name: `Join ${mandatoryKey}` }).waitFor();
    await expect
      .poll(() => page.locator('main').innerText())
      .toMatch(/not available under this workspace|requires a sign-in provider/);
    expect(await page.locator('input[name="username"]').count()).toBe(0);
    expect(await page.locator('input[name="password"]').count()).toBe(0);
  } finally {
    await chrome.close();
  }
}, 120_000);

/** Sign a fresh workspace administrator in on `path`. */
async function signInAsAdmin(page: Page, fixture: Fixture, tenant: TenantFixture, path: string) {
  const username = `settings-admin-${crypto.randomUUID().slice(0, 8)}`;
  await createHumanUser(fixture.server, tenant.key, tenant.adminKey, username, fixture.humanPassword, [{ role: 'admin', scope: 'all' }]);
  await signInOnPage(page, fixture.server, username, fixture.humanPassword, path);
}

/** Every `/v1` and `/auth` request a page sends, as `METHOD path?query`. */
function apiRequests(page: Page): string[] {
  const sent: string[] = [];
  page.on('request', (request) => {
    const { pathname, search } = new URL(request.url());
    if (/^\/(v1|auth|platform)\//.test(pathname)) sent.push(`${request.method()} ${pathname}${search}`);
  });
  return sent;
}

/**
 * Read every API reply in full, headers included, before the page receives it.
 * A reply that cannot be read never reaches the page and fails the returned
 * check, which also waits for the replies still in flight.
 */
async function inspectReplies(page: Page, secrets: readonly string[]): Promise<() => Promise<void>> {
  const problems: string[] = [];
  let inspected = 0;
  await page.route(/\/(v1|auth)\//, async (route) => {
    const request = `${route.request().method()} ${route.request().url()}`;
    try {
      const response = await route.fetch();
      const body = await response.text();
      const reply = JSON.stringify(response.headersArray()) + body;
      if (secrets.some((secret) => reply.includes(secret))) problems.push(`${request} disclosed a stored secret`);
      inspected += 1;
      await route.fulfill({ response, body });
    } catch (cause) {
      problems.push(`${request} was not inspected: ${String(cause)}`);
      await route.abort().catch(() => undefined);
    }
  });
  return async () => {
    await page.waitForLoadState('networkidle');
    await page.unrouteAll({ behavior: 'wait' });
    expect(problems).toEqual([]);
    expect(inspected).toBeGreaterThan(0);
  };
}

/** Assert the page keeps none of `secrets` in its storage, address or document. */
async function expectNotKept(page: Page, secrets: readonly string[]) {
  const kept = await page.evaluate(() => JSON.stringify([{ ...localStorage }, { ...sessionStorage }, location.href, document.documentElement.outerHTML]));
  for (const secret of secrets) expect(kept).not.toContain(secret);
}

function secretsTenant(fixture: Fixture): SecretsFixture {
  if (!fixture.secretsTenant) throw new Error('WYRD_UI_BOARD fixture has no stored-secret workspace');
  return fixture.secretsTenant;
}

test('Data expiration sets and clears one table rule with one request each and rereads nothing', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[1];
  const path = `/t/${tenant.key}/settings/expiration`;
  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    await signInAsAdmin(page, fixture, tenant, path);
    const list = page.getByRole('table', { name: 'Data expiration' });
    const inherited = list.locator('tbody tr').filter({ has: page.getByRole('cell', { name: 'Inherit', exact: true }) });
    await inherited.first().waitFor();
    const name = (await inherited.first().getByRole('button').innerText()).trim();
    const row = list.locator('tbody tr').filter({ has: page.getByRole('button', { name, exact: true }) });
    const original = await row.locator('td').allInnerTexts();
    const [, namespace, table] = /^(.+)\.([^.]+)$/.exec(name)!;
    const rule = `/v1/tenants/${tenant.key}/bifrost/tables/${namespace}/${table}/expiration`;

    // Opening a table reads nothing; each change is one write, answered by the row it returns.
    await page.waitForLoadState('networkidle');
    const sent = apiRequests(page);
    await row.getByRole('button').click();
    const inspector = page.getByRole('complementary', { name: 'Table expiration' });
    await inspector.getByRole('radio', { name: 'Set a period' }).check();
    expect(await inspector.getByRole('button', { name: 'Save rule' }).isEnabled()).toBe(true);
    await inspector.getByLabel('Amount').fill('0');
    expect(await inspector.getByRole('button', { name: 'Save rule' }).isDisabled()).toBe(true);
    await inspector.getByLabel('Amount').fill('400');
    await inspector.getByRole('button', { name: /^Unit / }).click();
    await page.getByText('days', { exact: true }).last().click();
    await inspector.getByRole('button', { name: 'Save rule' }).click();
    await expect.poll(() => row.locator('td').allInnerTexts()).toEqual([name, '400 days', '400 days', 'Table rule']);
    await page.waitForLoadState('networkidle');
    expect(sent.map((request) => request.split(' ')[0])).toEqual(['PUT']);
    expect(decodeURIComponent(sent[0])).toBe(`PUT ${rule}`);

    await inspector.getByRole('radio', { name: 'Inherit default' }).check();
    await inspector.getByRole('button', { name: 'Use default' }).click();
    await expect.poll(() => row.locator('td').allInnerTexts()).toEqual(original);
    await page.waitForLoadState('networkidle');
    expect(sent.map(decodeURIComponent)).toEqual([`PUT ${rule}`, `DELETE ${rule}`]);

    // The server holds the cleared rule, and the link reopens the same table.
    await page.reload({ waitUntil: 'networkidle' });
    await expect.poll(() => row.locator('td').allInnerTexts()).toEqual(original);
    expect(await inspector.getByRole('radio', { name: 'Inherit default' }).isChecked()).toBe(true);

    // The workspace default changes every table without a rule, and clearing it restores them.
    const fallback = page.getByTestId('workspace-default');
    const saveDefault = async (choice: string, amount?: string) => {
      await page.getByRole('button', { name: 'Edit default' }).click();
      const dialog = page.getByRole('dialog');
      await dialog.getByRole('radio', { name: choice }).check();
      if (amount) await dialog.getByLabel('Amount').fill(amount);
      await dialog.getByRole('button', { name: 'Save default' }).click();
      await expect.poll(() => page.getByRole('dialog').count()).toBe(0);
    };
    await saveDefault('Set a period', '500');
    await expect.poll(() => fallback.innerText()).toBe('500 days');
    await expect.poll(() => row.locator('td').allInnerTexts()).toEqual([name, 'Inherit', '500 days', 'Workspace default']);
    await saveDefault('Use each table’s default');
    await expect.poll(() => row.locator('td').allInnerTexts()).toEqual(original);
    expect(errors).toEqual([]);

    // A role that only reads expiration sees the same rules with nothing to change them; a viewer is refused.
    const token = await exchangeApiKey(fixture.server, tenant.adminKey);
    const role = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/access/roles/expiration_reader`, {
      method: 'PUT',
      headers: { 'x-wyrd-access-token': `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ operations: [{ resource: 'table_expiration', action: 'read' }] }),
    });
    expect(role.status, await role.clone().text()).toBeLessThan(300);
    const reader = `expiration-reader-${crypto.randomUUID().slice(0, 8)}`;
    await createHumanUser(fixture.server, tenant.key, tenant.adminKey, reader, fixture.humanPassword, [{ role: 'expiration_reader', scope: 'all' }]);
    const reading = await (await chrome.newContext(browserContext)).newPage();
    await signInOnPage(reading, fixture.server, reader, fixture.humanPassword, path);
    await reading.getByRole('button', { name, exact: true }).click();
    const readOnly = reading.getByRole('complementary', { name: 'Table expiration' });
    await expect.poll(() => readOnly.innerText()).toContain('In force now');
    await reading.waitForLoadState('networkidle');
    expect(await readOnly.getByRole('radio').count()).toBe(0);
    expect(await reading.getByRole('button', { name: 'Edit default' }).count()).toBe(0);

    const viewer = await (await chrome.newContext(browserContext)).newPage();
    await signInOnPage(viewer, fixture.server, tenant.username, fixture.humanPassword, path);
    await expect.poll(() => viewer.locator('main').innerText()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(await viewer.getByRole('table').count()).toBe(0);
  } finally {
    await chrome.close();
  }
}, 90_000);

test('Secrets adds, replaces, renews and revokes a provider key without ever showing its value', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[1];
  const path = `/t/${tenant.key}/settings/secrets`;
  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    const values = [`first-${crypto.randomUUID()}`, `second-${crypto.randomUUID()}`];
    const sent = apiRequests(page);
    await signInAsAdmin(page, fixture, tenant, path);
    const table = page.getByRole('table', { name: 'Secrets' });
    const group = (name: string) => table.getByRole('rowgroup', { name });
    for (const name of ['Gateway provider keys', 'Notification connections', 'Company SSO', 'Trusted issuers']) {
      await expect.poll(() => group(name).innerText()).toContain('None stored');
    }
    // Four owners, one read each, and no workspace discovery beside the shell's own session read.
    await page.waitForLoadState('networkidle');
    const settings = sent.filter((request) => /credentials|connections|issuers/.test(request));
    expect(settings.map((request) => request.split(' ')[0]), settings.join('\n')).toEqual(['GET', 'GET', 'GET', 'GET']);
    expect(sent.filter((request) => request === 'GET /auth/browser/session')).toEqual([]);

    const repliesHoldNoSecret = await inspectReplies(page, values);
    const name = `openai-${crypto.randomUUID().slice(0, 8)}`;
    await page.getByRole('button', { name: 'Add provider key' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Name', { exact: true }).fill(name);
    const value = dialog.getByLabel('API key', { exact: true });
    expect(await value.getAttribute('type')).toBe('password');
    await value.fill(values[0]);
    await dialog.getByRole('button', { name: 'Save key' }).click();
    const row = group('Gateway provider keys').getByRole('row').filter({ hasText: name });
    await expect.poll(() => row.innerText()).toContain('Active');

    await row.getByRole('button').click();
    const inspector = page.getByRole('complementary', { name: 'Secret details' });
    expect(await inspector.innerText()).toContain('Managed by Wyrd');
    sent.length = 0;
    await inspector.getByRole('button', { name: 'Replace', exact: true }).click();
    expect(await dialog.getByLabel('New API key', { exact: true }).inputValue()).toBe('');
    await dialog.getByLabel('New API key', { exact: true }).fill(values[1]);
    await dialog.getByRole('button', { name: 'Replace', exact: true }).click();
    await page.getByText(`${name} replaced. The new value is in use.`).waitFor();
    await inspector.getByRole('button', { name: 'Renew encryption' }).click();
    await dialog.getByRole('button', { name: 'Renew encryption' }).click();
    await page.getByText(`Encryption renewed for ${name}. Its value is unchanged.`).waitFor();
    await page.waitForLoadState('networkidle');

    const rereadsOnlyKeys = () => expect(sent.filter((request) => request.startsWith('GET')).every((request) => /gateway/.test(request)), sent.join('\n')).toBe(true);
    rereadsOnlyKeys();

    // Linked from a page that does not list it, the key is looked up by name; the first page then lists it itself.
    const inventory = /\/views\/credentials/;
    await page.goto(new URL(`${path}?keys=${name}&secret=provider:${name}`, fixture.server).href);
    await inspector.getByRole('button', { name: 'Revoke', exact: true }).waitFor();
    expect(await row.count()).toBe(0);
    await group('Gateway provider keys').getByRole('link', { name: 'First page' }).click();
    await row.waitFor();
    await page.waitForLoadState('networkidle');

    // When a change's reread fails, neither that earlier lookup nor an open confirmation keeps the key within reach.
    let fail = () => {};
    const failing = new Promise<void>((resolve) => (fail = resolve));
    await page.route(inventory, async (route) => {
      await failing;
      await route.fulfill({ status: 503, contentType: 'application/problem+json', body: JSON.stringify({ status: 503, title: 'Unavailable' }) });
    });
    await inspector.getByRole('button', { name: 'Renew encryption' }).click();
    await dialog.getByRole('button', { name: 'Renew encryption' }).click();
    await page.getByText(`Encryption renewed for ${name}. Its value is unchanged.`).waitFor();
    await inspector.getByRole('button', { name: 'Revoke', exact: true }).click();
    await dialog.getByRole('button', { name: 'Revoke key' }).waitFor();
    fail();
    const reread = page.getByRole('button', { name: 'Retry: Gateway provider keys unavailable', includeHidden: true });
    await reread.waitFor();
    await dialog.waitFor({ state: 'detached' });
    expect([await inspector.count(), await row.count()]).toEqual([0, 0]);
    await page.unroute(inventory);
    sent.length = 0;
    await reread.click();
    await row.waitFor();
    expect(await dialog.count()).toBe(0);
    await inspector.getByRole('button', { name: 'Revoke', exact: true }).click();
    expect(await dialog.innerText()).toContain('Revocation is permanent.');
    await dialog.getByRole('button', { name: 'Revoke key' }).click();
    await expect.poll(() => row.innerText()).toContain('Revoked');
    expect(await inspector.getByRole('button', { name: /Replace|Renew|Revoke/ }).count()).toBe(0);

    // Each change rereads only the gateway keys.
    await page.waitForLoadState('networkidle');
    rereadsOnlyKeys();
    await expectNotKept(page, values);
    await repliesHoldNoSecret();
    expect(errors).toEqual([]);

    // A viewer is refused by each owner on its own, and no refused owner looks empty.
    const viewer = await (await chrome.newContext(browserContext)).newPage();
    await signInOnPage(viewer, fixture.server, tenant.username, fixture.humanPassword, path);
    const refused = viewer.getByRole('rowgroup', { name: 'Trusted issuers' });
    await expect.poll(() => refused.innerText()).toContain('Trusted issuers unavailable');
    expect(await refused.innerText()).not.toContain('None stored');
  } finally {
    await chrome.close();
  }
}, 90_000);

test('Notifications manages destinations and tests exactly the target it names', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const path = `/t/${tenant.key}/settings/integrations/notifications`;
  const api = `/v1/tenants/${tenant.key}`;
  const tokens = [`xoxb-${crypto.randomUUID()}`, `pd-${crypto.randomUUID()}`];
  const authorization = { 'x-wyrd-access-token': `Bearer ${await exchangeApiKey(fixture.server, tenant.adminKey)}`, 'content-type': 'application/json' };
  const send = async (method: string, route: string, body: unknown) => {
    const response = await fetch(`${fixture.server}${api}${route}`, { method, headers: authorization, body: JSON.stringify(body) });
    expect(response.status, await response.clone().text()).toBeLessThan(300);
  };
  await send('POST', '/operator-connections', { provider: 'slack', name: 'ops-slack', workspace_id: 'T0001', bot_token: tokens[0] });
  await send('POST', '/operator-connections', { provider: 'pager_duty', name: 'ops-pager', integration_key: tokens[1] });
  await send('PUT', '/access/roles/connection_reader', { operations: [{ resource: 'connections', action: 'read' }] });

  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    const sent = apiRequests(page);
    const tests: unknown[] = [];
    page.on('request', (request) => {
      if (request.url().endsWith('/destination-tests')) tests.push(request.postDataJSON());
    });
    const out = process.env.WYRD_UI_VISUAL_OUT_DIR;
    if (out) mkdirSync(out, { recursive: true });
    const capture = async (state: string) => {
      for (const theme of ['dark', 'light'] as const) {
        await page.evaluate((mode) => document.documentElement.classList.toggle('dark', mode === 'dark'), theme);
        for (const [width, height] of [
          [1440, 900],
          [1280, 800],
          [390, 844],
        ] as const) {
          await page.setViewportSize({ width, height });
          expect(await page.evaluate(() => document.documentElement.scrollWidth), `${state} ${theme} ${width}`).toBeLessThanOrEqual(width);
          if (out) await page.screenshot({ path: join(out, `notifications-${state}-${theme}-${width}.png`), animations: 'disabled' });
        }
      }
      await page.setViewportSize({ width: 1440, height: 900 });
    };
    await signInAsAdmin(page, fixture, tenant, path);
    const list = page.getByRole('table', { name: 'Destinations' });
    const editor = page.getByRole('complementary', { name: 'Destination editor' });
    const detail = page.getByRole('complementary', { name: 'Destination details' });
    const dialog = page.getByRole('dialog');
    const choose = async (menu: string, option: string) => {
      await editor.getByRole('button', { name: new RegExp(`^${menu} `) }).click();
      await page.getByText(option, { exact: true }).last().click();
    };
    const sendTest = async (outcome: string) => {
      await dialog.getByRole('button', { name: 'Send test notification' }).click();
      await dialog.getByText(outcome).waitFor({ timeout: 20_000 });
      expect(await dialog.getByRole('button', { name: 'Send test notification' }).count()).toBe(0);
    };
    const closeDialog = async () => {
      await dialog.getByRole('button', { name: 'Close', exact: true }).last().click();
      await dialog.waitFor({ state: 'detached' });
    };

    // Opening the page is one read of one bounded page; connections wait for an editor.
    await page.getByText('No destinations').waitFor();
    await page.waitForLoadState('networkidle');
    expect(sent.filter((request) => /destination|connection/.test(request))).toEqual([`GET ${api}/destinations?limit=50`]);

    const repliesHoldNoSecret = await inspectReplies(page, tokens);

    // A new draft is tested without being saved, and stays in the editor.
    await page.getByRole('button', { name: 'New destination' }).click();
    await editor.getByLabel('Name').fill('release-alerts');
    await choose('Connection', 'ops-slack');
    await editor.getByLabel('Channel ID').fill('C-DRAFT');
    await capture('create');
    await editor.getByRole('button', { name: 'Test', exact: true }).click();
    expect(await dialog.innerText()).toContain('Channel ID · C-DRAFT · ops-slack');
    expect(await dialog.innerText()).toContain('This posts a real message marked [Wyrd test] to the selected Slack channel.');
    await sendTest('Slack confirmed that the test message was posted.');
    await closeDialog();
    expect(await editor.getByLabel('Channel ID').inputValue()).toBe('C-DRAFT');
    expect(sent.filter((request) => request === `POST ${api}/destinations`)).toEqual([]);

    // Saving creates it; the unchanged saved target is then tested by name alone.
    await editor.getByLabel('Channel ID').fill('C-SAVED');
    await editor.getByRole('button', { name: 'Create destination' }).click();
    await page.getByText('release-alerts saved.').waitFor();
    await expect.poll(() => list.locator('tbody tr').count()).toBe(1);
    expect(await detail.innerText()).toContain('C-SAVED');
    const id = new URL(page.url()).searchParams.get('destination')!;
    await detail.getByRole('button', { name: 'Test', exact: true }).click();
    await sendTest('Slack confirmed that the test message was posted.');
    await closeDialog();
    await detail.getByRole('button', { name: 'Edit' }).click();
    await editor.getByRole('button', { name: 'Test', exact: true }).click();
    await dialog.getByRole('button', { name: 'Cancel' }).click();

    // An edited target is a draft of the saved one. Its unanswered test stays unknown and is not resent.
    await editor.getByLabel('Channel ID').fill('C-REFUSED');
    await editor.getByRole('button', { name: 'Test', exact: true }).click();
    await sendTest('Delivery failed.');
    await closeDialog();
    await editor.getByLabel('Channel ID').fill('C-SLOW');
    await editor.getByRole('button', { name: 'Test', exact: true }).click();
    await sendTest('Delivery is unknown.');
    await capture('unknown');
    await closeDialog();
    expect(await editor.getByLabel('Channel ID').inputValue()).toBe('C-SLOW');
    await editor.getByRole('button', { name: 'Cancel' }).click();
    expect(await detail.innerText()).toContain('C-SAVED');
    const draft = (channel_id: string, destination_id?: string) => ({
      target: 'draft',
      ...(destination_id && { destination_id }),
      channel: { kind: 'slack', connection: 'ops-slack', channel_id, text: '{{verifier_ref}} failed on {{subject_ref}}.' },
    });
    expect(tests).toEqual([draft('C-DRAFT'), { target: 'saved', destination_id: id, revision: 1 }, draft('C-REFUSED', id), draft('C-SLOW', id)]);

    // PagerDuty warns that a person may be paged, and cancelling sends nothing.
    await page.getByRole('button', { name: 'New destination' }).click();
    await choose('Provider', 'PagerDuty');
    await editor.getByLabel('Name').fill('payments-on-call');
    await choose('Connection', 'ops-pager');
    await editor.getByLabel('Route').fill('payments-primary');
    await choose('Severity', 'Critical');
    await editor.getByRole('button', { name: 'Create destination' }).click();
    await page.getByText('payments-on-call saved.').waitFor();
    await expect.poll(() => list.locator('tbody tr').count()).toBe(2);
    await capture('detail');
    await detail.getByRole('button', { name: 'Test', exact: true }).click();
    expect(await dialog.innerText()).toContain('PagerDuty may create an incident and page the on-call team.');
    await capture('test');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await dialog.waitFor({ state: 'detached' });
    expect(tests).toHaveLength(4);
    await detail.getByRole('button', { name: 'Test', exact: true }).click();
    await sendTest('PagerDuty accepted the test event. Paging is managed in PagerDuty.');
    await closeDialog();

    // A disabled destination cannot be tested, and an unreferenced one can be removed.
    await detail.getByRole('button', { name: 'Disable' }).click();
    const row = list.getByRole('row').filter({ hasText: 'payments-on-call' });
    await expect.poll(() => row.innerText()).toContain('Disabled');
    expect(await detail.getByRole('button', { name: 'Test', exact: true }).isDisabled()).toBe(true);
    await detail.getByRole('button', { name: 'Delete' }).click();
    await dialog.getByRole('button', { name: 'Delete destination' }).click();
    await page.getByText('payments-on-call deleted.').waitFor();
    await expect.poll(() => list.locator('tbody tr').count()).toBe(1);
    await expectNotKept(page, tokens);
    await repliesHoldNoSecret();
    expect(errors).toEqual([]);

    // Reading connections alone shows no destination, and never an empty list in its place.
    const outsider = `connection-reader-${crypto.randomUUID().slice(0, 8)}`;
    await createHumanUser(fixture.server, tenant.key, tenant.adminKey, outsider, fixture.humanPassword, [{ role: 'connection_reader', scope: 'all' }]);
    const refused = await (await chrome.newContext(browserContext)).newPage();
    await signInOnPage(refused, fixture.server, outsider, fixture.humanPassword, path);
    await refused.getByText('Destinations unavailable').waitFor();
    expect(await refused.getByText('No destinations').count()).toBe(0);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Notifications tests need exactly their own grants, with or without reading destinations', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const path = `/t/${tenant.key}/settings/integrations/notifications`;
  const headers = { 'x-wyrd-access-token': `Bearer ${await exchangeApiKey(fixture.server, tenant.adminKey)}`, 'content-type': 'application/json' };
  const send = async (method: string, route: string, body?: object) => {
    const response = await fetch(`${fixture.server}/v1/tenants/${tenant.key}${route}`, { method, headers, body: body && JSON.stringify(body) });
    expect(response.status, await response.clone().text()).toBeLessThan(300);
    return response.json();
  };
  const grants = { write: ['destinations', 'write'], invoke: ['destinations', 'invoke'], use: ['connections', 'use'] } as const;
  for (const [name, [resource, action]] of Object.entries(grants)) {
    await send('PUT', `/access/roles/notification_${name}`, { operations: [{ resource, action }] });
  }
  const slack = await send('POST', '/operator-connections', {
    provider: 'slack', name: 'exact-slack', workspace_id: 'T0002', bot_token: `xoxb-${crypto.randomUUID()}`,
  });
  const other = await send('POST', '/operator-connections', { provider: 'pager_duty', name: 'exact-pager', integration_key: `pd-${crypto.randomUUID()}` });
  const saved = await send('POST', '/destinations', {
    name: 'exact-alerts',
    channel: { kind: 'slack', connection: 'exact-slack', channel_id: 'C-EXACT', text: 'saved' },
  });
  const id: string = saved.destination_id;
  const [here, there] = [{ connection: slack.connection_id }, { connection: other.connection_id }];
  const only = { destination: id };

  const chrome = await chromium.launch();
  try {
    /** Open Notifications as a new user holding exactly `held`, with every test request the page sends. */
    const open = async (label: string, held: Partial<Record<keyof typeof grants, unknown>>) => {
      const username = `exact-${label}-${crypto.randomUUID().slice(0, 8)}`;
      const assignments = Object.entries(held).map(([name, scope]) => ({ role: `notification_${name}`, scope }));
      await createHumanUser(fixture.server, tenant.key, tenant.adminKey, username, fixture.humanPassword, assignments);
      const context = await chrome.newContext(browserContext);
      const page = await context.newPage();
      const tests: unknown[] = [];
      page.on('request', (request) => {
        if (request.url().endsWith('/destination-tests')) tests.push(request.postDataJSON());
      });
      await signInOnPage(page, fixture.server, username, fixture.humanPassword, path);
      await page.getByText('Destinations unavailable').waitFor();
      expect(await page.getByText('exact-alerts').count(), label).toBe(0);
      return { page, tests, close: () => context.close() };
    };
    const confirm = async (page: Page, target: string, outcome: string) => {
      const dialog = page.getByRole('dialog');
      await dialog.getByText(target).waitFor();
      await dialog.getByRole('button', { name: 'Send test notification' }).click();
      await dialog.getByText(outcome).waitFor();
      await dialog.getByRole('button', { name: 'Close', exact: true }).last().click();
      await dialog.waitFor({ state: 'detached' });
    };
    const testSaved = async (page: Page, outcome: string) => {
      await page.getByLabel('Destination ID').fill(id);
      await page.getByRole('main').getByRole('button', { name: 'Test', exact: true }).first().click();
      await confirm(page, `Destination ID · ${id}`, outcome);
    };
    const editor = (page: Page) => page.getByRole('complementary', { name: 'Destination editor' });
    /** Fill the open editor with an unsaved Slack target and test it. */
    const testDraft = async (page: Page, channel: string, outcome: string) => {
      await editor(page).getByText('Connections could not be listed.').waitFor();
      await editor(page).getByLabel('Connection').fill('exact-slack');
      await editor(page).getByLabel('Channel ID').fill(channel);
      await editor(page).getByRole('button', { name: 'Test', exact: true }).click();
      await confirm(page, `Channel ID · ${channel} · exact-slack`, outcome);
    };
    const testNew = async (page: Page, channel: string, outcome: string) => {
      await page.getByRole('button', { name: 'New destination' }).click();
      await testDraft(page, channel, outcome);
    };
    const testEdited = async (page: Page, channel: string, outcome: string) => {
      await page.getByLabel('Destination ID').fill(id);
      await page.getByRole('button', { name: 'Test edited settings' }).click();
      await testDraft(page, channel, outcome);
      expect(await editor(page).getByRole('button', { name: /Save|Create/ }).count()).toBe(0);
    };
    const posted = 'Slack confirmed that the test message was posted.';
    const draft = (channel_id: string, destination_id?: string) => ({
      target: 'draft',
      ...(destination_id && { destination_id }),
      channel: { kind: 'slack', connection: 'exact-slack', channel_id, text: '{{verifier_ref}} failed on {{subject_ref}}.' },
    });

    // Invoke on the one destination sends its saved target, and no edited one.
    const invoker = await open('invoke', { invoke: only });
    await testSaved(invoker.page, posted);
    const out = process.env.WYRD_UI_VISUAL_OUT_DIR;
    for (const [width, height] of [
      [1440, 900],
      [390, 844],
    ] as const) {
      await invoker.page.setViewportSize({ width, height });
      expect(await invoker.page.evaluate(() => document.documentElement.scrollWidth), `by ID ${width}`).toBeLessThanOrEqual(width);
      if (out) await invoker.page.screenshot({ path: join(out, `notifications-by-id-${width}.png`), animations: 'disabled' });
    }
    await invoker.page.setViewportSize({ width: 1440, height: 900 });
    await testEdited(invoker.page, 'C-DENIED', 'Nothing was sent.');
    expect(invoker.tests).toEqual([{ target: 'saved', destination_id: id }, draft('C-DENIED', id)]);
    await invoker.close();

    // Workspace write and invoke with use of the connection send a new draft and an edited one.
    const drafter = await open('draft', { write: 'all', invoke: 'all', use: here });
    await testNew(drafter.page, 'C-NEW', posted);
    await testEdited(drafter.page, 'C-EDITED', posted);
    expect(drafter.tests).toEqual([draft('C-NEW'), draft('C-EDITED', id)]);
    await drafter.close();

    // Each grant missing, narrowed to the saved destination, or on another connection refuses a new and an edited draft.
    for (const [label, held] of [
      ['no-write', { invoke: 'all', use: here }],
      ['no-invoke', { write: 'all', use: here }],
      ['no-use', { write: 'all', invoke: 'all' }],
      ['one-write', { write: only, invoke: 'all', use: here }],
      ['one-invoke', { write: 'all', invoke: only, use: here }],
      ['other-use', { write: 'all', invoke: 'all', use: there }],
    ] as const) {
      const denied = await open(label, held);
      await testNew(denied.page, 'C-DENIED', 'Nothing was sent.');
      await testEdited(denied.page, 'C-DENIED', 'Nothing was sent.');
      if (label === 'no-invoke') await testSaved(denied.page, 'Nothing was sent.');
      expect(denied.tests, label).toEqual([draft('C-DENIED'), draft('C-DENIED', id), ...(label === 'no-invoke' ? [{ target: 'saved', destination_id: id }] : [])]);
      await denied.close();
    }
    expect(await send('GET', `/destinations/${id}`)).toEqual(saved);
  } finally {
    await chrome.close();
  }
}, 180_000);

test('Notifications reads one page however many destinations it holds', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const path = `/t/${tenant.key}/settings/integrations/notifications`;
  const api = `/v1/tenants/${tenant.key}/destinations`;
  const headers = { 'x-wyrd-access-token': `Bearer ${await exchangeApiKey(fixture.server, tenant.adminKey)}`, 'content-type': 'application/json' };
  const send = async (method: string, route: string, body?: object) => {
    const response = await fetch(`${fixture.server}${route}`, { method, headers, body: body && JSON.stringify(body) });
    expect(response.status, await response.clone().text()).toBeLessThan(300);
    return response.status === 204 ? undefined : response.json();
  };
  for (const { destination_id } of (await send('GET', api)).destinations) await send('DELETE', `${api}/${destination_id}`);
  await send('POST', `/v1/tenants/${tenant.key}/operator-connections`, {
    provider: 'slack', name: 'many-slack', workspace_id: 'T0003', bot_token: `xoxb-${crypto.randomUUID()}`,
  });
  const ids: string[] = [];
  const nameOf = (index: number) => `many-${String(index).padStart(2, '0')}`;
  const fillTo = async (count: number) => {
    while (ids.length < count) {
      const channel = { kind: 'slack', connection: 'many-slack', channel_id: `C-${ids.length}`, text: 'many' };
      ids.push((await send('POST', api, { name: nameOf(ids.length), channel })).destination_id);
    }
  };

  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    await signInAsAdmin(page, fixture, tenant, path);
    await page.waitForLoadState('networkidle');
    const sent = apiRequests(page);
    const recorder = new SpaRequestRecorder(page, fixture.server);
    const rows = page.getByRole('table', { name: 'Destinations' }).locator('tbody tr');
    const names = () => rows.locator('button span.font-semibold').allInnerTexts();
    const detail = page.getByRole('complementary', { name: 'Destination details' });
    const enter = async (step: string, count: number, go: () => Promise<unknown>, useful: () => Promise<unknown>) => {
      sent.length = 0;
      recorder.reset();
      await go();
      await useful();
      recorder.markFirstUsefulRender();
      await recorder.waitForSettled();
      const { firstUsefulRenderMs, settledMs, sessionCount, productCount, productWaves } = recorder.summary();
      const cost = { step, count, firstUsefulRenderMs, settledMs, sessionCount, productCount, waves: productWaves.length };
      console.info(`notifications read cost ${JSON.stringify(cost)}`);
      return {
        destinations: sent.filter((request) => request.includes('/destinations')),
        outcomes: sent.filter((request) => request.includes('/destination-deliveries')),
        sessionCount,
        productCount,
        waves: productWaves.length,
      };
    };

    const measured = [];
    for (const count of [1, 50]) {
      await fillTo(count);
      const expected = Array.from({ length: count }, (_, index) => nameOf(index));
      const listed = () => expect.poll(names).toEqual(expected);
      const cold = await enter('cold', count, () => page.goto(new URL(path, fixture.server).href), listed);
      expect(cold.destinations, `cold ${count}`).toEqual([`GET ${api}?limit=50`]);
      // One read holds the latest outcome of every destination shown.
      expect(cold.outcomes, `cold ${count}`).toEqual([`POST /v1/tenants/${tenant.key}/destination-deliveries/latest`]);
      // That read names the rows the list returned, so it follows the list. An
      // unrelated read can overlap both, so the waves have a ceiling, not a count.
      recorder.assertProductBudget({ maxWaves: 2, maxRequests: 3 });
      expect(await page.getByText('More destinations').count()).toBe(0);

      // The row already carries its settings, so choosing it reads only what uses it.
      const last = count - 1;
      const chosen = await enter('select', count, () => rows.nth(last).click(), () => detail.getByText(`C-${last}`, { exact: true }).waitFor());
      expect(chosen, `select ${count}`).toEqual({ destinations: [], outcomes: [], sessionCount: 0, productCount: 1, waves: 1 });
      expect(sent, `select ${count}`).toEqual([`POST /v1/tenants/${tenant.key}/destination-references/search`]);
      expect(new URL(page.url()).searchParams.get('destination')).toBe(ids[last]);

      // Leaving and returning while the page is fresh reads nothing again.
      const link = (name: string) => page.getByRole('link', { name, exact: true }).first();
      await link('Secrets').click();
      await page.getByRole('heading', { name: 'Secrets', exact: true }).first().waitFor();
      await recorder.waitForSettled();
      const warm = await enter('warm', count, () => link('Notifications').click(), listed);
      expect(warm.destinations, `warm ${count}`).toEqual([]);
      measured.push([cold, warm].map(({ sessionCount, productCount }) => ({ sessionCount, productCount })));
    }
    expect(measured[1]).toEqual(measured[0]);

    // A link to a destination beyond the page costs that one read more.
    await fillTo(51);
    const beyond = await enter(
      'beyond', 51,
      () => page.goto(new URL(`${path}?destination=${ids[50]}`, fixture.server).href),
      () => detail.getByText('C-50', { exact: true }).waitFor(),
    );
    expect(beyond.destinations).toEqual([`GET ${api}?limit=50`, `GET ${api}/${ids[50]}`]);
    await page.getByRole('link', { name: 'More destinations' }).click();
    await expect.poll(names).toEqual([nameOf(50)]);
  } finally {
    await chrome.close();
  }
}, 180_000);

test('Settings security reads fail, retry and recover one at a time', async () => {
  const fixture = loadFixture();
  const tenant = secretsTenant(fixture);
  const settings = `/t/${tenant.key}/settings`;
  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    await signInAsAdmin(page, fixture, tenant, `${settings}/account`);
    await page.waitForLoadState('networkidle');
    const sent = apiRequests(page);

    /** Cut one read's connection, check the page around the failure, then retry that read alone. */
    const recovers = async (path: string, read: RegExp, title: string, meanwhile: () => Promise<void>) => {
      const failure = page.getByText(title, { exact: true });
      const retry = page.getByRole('button', { name: `Retry: ${title}` });
      await page.route(read, (route) => route.abort('connectionrefused'));
      sent.length = 0;
      await page.goto(new URL(settings + path, fixture.server).href);
      await failure.waitFor();
      await page.waitForLoadState('networkidle');
      expect(sent.filter((request) => read.test(request)), `${title}: one read and two automatic retries`).toHaveLength(3);
      await meanwhile();

      await page.unroute(read);
      await page.waitForLoadState('networkidle');
      sent.length = 0;
      await retry.click();
      await failure.waitFor({ state: 'detached' });
      await page.waitForLoadState('networkidle');
      expect(sent, `${title}: Retry sends the failed read alone`).toHaveLength(1);
      expect(sent[0]).toMatch(read);
    };

    const methods = page.getByRole('region', { name: 'Sign-in methods' });
    const policy = page.getByRole('region', { name: 'Workspace policy' });
    const require = policy.getByRole('button', { name: 'Require SSO', exact: true });
    const ending = (action: string) => page.getByRole('button', { name: action, exact: true });

    // Without the policy, only what depends on it is held back.
    await recovers('/sign-in', /\/identity\/login-policy$/, 'The workspace policy could not be read', async () => {
      expect(await methods.innerText()).toMatch(/Company SSO[\s\S]*Unknown[\s\S]*Available/);
      expect(await require.count()).toBe(0);
      await methods.getByRole('button', { name: 'Details', exact: true }).click();
      expect(await page.getByRole('dialog').innerText()).toContain(tenant.active.clientId);
      await page.getByRole('button', { name: 'Done', exact: true }).click();
      await page.getByText('Connection management', { exact: true }).click();
      expect([await ending('Deactivate').isDisabled(), await ending('Remove').isDisabled()]).toEqual([true, true]);
    });
    await require.waitFor();
    expect([await ending('Deactivate').isDisabled(), await ending('Remove').isDisabled()]).toEqual([false, false]);

    // Without the connections, the policy names the active one itself and can still change.
    await recovers('/sign-in', /\/identity\/oidc\/connections$/, 'The company connection could not be read', async () => {
      expect(await require.isEnabled()).toBe(true);
      expect(await methods.innerText()).toContain('Username and password');
      expect(await methods.getByRole('button', { name: /^(Set up|Details)$/ }).count()).toBe(0);
    });
    await methods.getByRole('button', { name: 'Details', exact: true }).waitFor();

    // Without the login page's methods, company sign-in is unaffected.
    await recovers('/sign-in', /\/auth\/browser\/methods\?/, 'The other sign-in methods could not be read', async () => {
      expect(await methods.innerText()).toContain('Unknown');
      expect(await methods.getByRole('button', { name: 'Details', exact: true }).isEnabled()).toBe(true);
      expect(await require.isEnabled()).toBe(true);
    });
    await expect.poll(() => methods.innerText()).toContain('Username and password');

    // The rules and the default they fall back to fail apart.
    const tables = page.getByRole('table', { name: 'Data expiration' });
    const fallback = page.getByTestId('workspace-default');
    const editDefault = page.getByRole('button', { name: 'Edit default' });
    await recovers('/expiration', /\/bifrost\/expiration\/default$/, 'The workspace default could not be read', async () => {
      await tables.waitFor();
      expect(await fallback.innerText()).toBe('Unavailable');
      expect(await editDefault.count()).toBe(0);
    });
    await editDefault.waitFor();
    await recovers('/expiration', /\/bifrost\/expiration(\?|$)/, 'Table rules could not be read', async () => {
      expect(await editDefault.isEnabled()).toBe(true);
      expect(await tables.count()).toBe(0);
    });
    await tables.waitFor();

    // A linked key beyond the listed page is one read of its own; the inventory stays whole without it.
    await recovers('/secrets?keys=gw-replaced&secret=provider:gw-renewed', /\/views\/credentials\?name=/, 'This key could not be read', async () => {
      expect(await page.getByRole('rowgroup', { name: 'Notification connections' }).innerText()).toContain('ops-slack');
      expect(await page.getByRole('button', { name: /^Retry/ }).count()).toBe(1);
    });
    await expect.poll(() => page.getByRole('complementary', { name: 'Secret details' }).innerText()).toContain('Managed by Wyrd');
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Each owner replaces or renews its own stored secret and keeps its settings', async () => {
  const fixture = loadFixture();
  const tenant = secretsTenant(fixture);
  const { replacements, active, staged, issuers } = tenant;
  const path = `/t/${tenant.key}/settings/secrets`;
  const api = `/v1/tenants/${tenant.key}`;
  const submitted = Object.values(replacements).flatMap((value) => (typeof value === 'string' ? [value] : Object.values(value)));
  const bare = (url: string) => url.replace(/\/$/, '');
  const token = await exchangeApiKey(fixture.server, tenant.adminKey);
  const operators = await fetch(`${fixture.server}${api}/operator-connections`, { headers: { 'x-wyrd-access-token': `Bearer ${token}` } });
  expect(operators.status).toBe(200);
  const { connections } = (await operators.json()) as OperatorConnectionPage;
  const operator = (name: string) => `${api}/operator-connections/${connections.find((each) => each.name === name)!.connection_id}`;

  const chrome = await chromium.launch();
  try {
    // A viewer may not replace any owner's secret; `SecretsWorkspace::verify` finds none of these values stored.
    const viewer = await (await chrome.newContext(browserContext)).newPage();
    await signInOnPage(viewer, fixture.server, tenant.username, fixture.humanPassword, path);
    const refusals: [string, string, unknown][] = [
      ['PUT', `${api}/admin/gateway/provider-credentials/gw-renewed`, { name: 'gw-renewed', provider: 'openai', source: { managed_secret: { secret: 'refused' } } }],
      ['PATCH', operator('ops-pager'), { provider: 'pager_duty', integration_key: 'refused' }],
      ['PUT', `${api}/admin/trusted-issuers/client-secret?issuer=${encodeURIComponent(issuers.renewed)}`, { client_secret: 'refused' }],
      ['PUT', `${api}/identity/oidc/candidate`, { issuer: staged.issuer, client_id: 'refused', client_auth: 'SecretPost', client_secret: 'refused', claim_mapping: { subject: 'sub' }, group_role_map: {} }],
    ];
    for (const [method, url, body] of refusals) {
      const answer = await viewer.evaluate(
        async ([method, url, body]) => {
          const response = await fetch(url, { method, headers: { 'content-type': 'application/json' }, body });
          return [response.status, ((await response.json()) as { code: string }).code];
        },
        [method, url, JSON.stringify(body)] as const,
      );
      expect(answer, `${method} ${url}`).toEqual([403, 'WYRD_PERMISSION_403_DENIED_RBAC']);
    }

    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    await signInAsAdmin(page, fixture, tenant, path);
    await page.waitForLoadState('networkidle');
    const secrets = [...tenant.seededSecrets, ...submitted];
    const repliesHoldNoSecret = await inspectReplies(page, secrets);
    await page.reload({ waitUntil: 'networkidle' });
    const sent = apiRequests(page);
    const inspector = page.getByRole('complementary', { name: 'Secret details' });
    const dialog = page.getByRole('dialog');
    const open = (owner: string, text: string) =>
      page.getByRole('rowgroup', { name: owner }).getByRole('row').filter({ hasText: text }).getByRole('button').click();

    /** Change one secret, and check it took one write to its owner and one reread of that owner. */
    const change = async (owner: string, name: string, fields: Record<string, string> | null, write: string, reread: string) => {
      await open(owner, name);
      sent.length = 0;
      const action = fields ? 'Replace' : 'Renew encryption';
      await inspector.getByRole('button', { name: action, exact: true }).click();
      for (const [label, value] of Object.entries(fields ?? {})) await dialog.getByLabel(label, { exact: true }).fill(value);
      await dialog.getByRole('button', { name: action, exact: true }).click();
      await dialog.waitFor({ state: 'detached' });
      await page.waitForLoadState('networkidle');
      expect(sent.map((request) => decodeURIComponent(request.split(' ')[0] === 'GET' ? request.split('?')[0] : request))).toEqual([write, `GET ${api}${reread}`]);
    };
    const keys = '/admin/gateway/provider-credentials';
    const inventory = '/admin/gateway/views/credentials';
    await change('Gateway provider keys', 'gw-replaced', { 'New API key': replacements['gw-replaced'] }, `PUT ${api}${keys}/gw-replaced`, inventory);
    await change('Gateway provider keys', 'gw-renewed', null, `POST ${api}${keys}/gw-renewed/renew-encryption`, inventory);
    const notifications = 'Notification connections';
    await change(notifications, 'ops-slack', { 'New bot token': replacements['ops-slack'] }, `PATCH ${operator('ops-slack')}`, '/operator-connections');
    await change(notifications, 'ops-header', { 'New header value': replacements['ops-header'] }, `PATCH ${operator('ops-header')}`, '/operator-connections');
    const { username, password } = replacements['ops-basic'];
    await change(notifications, 'ops-basic', { Username: username, 'New password': password }, `PATCH ${operator('ops-basic')}`, '/operator-connections');
    await change(notifications, 'ops-pager', null, `POST ${operator('ops-pager')}/renew-encryption`, '/operator-connections');
    const trusted = '/admin/trusted-issuers';
    const host = (url: string) => new URL(url).host;
    await change('Trusted issuers', host(issuers.replaced), { 'New client secret': replacements.issuer }, `PUT ${api}${trusted}/client-secret?issuer=${issuers.replaced}`, trusted);
    await change('Trusted issuers', host(issuers.renewed), null, `POST ${api}${trusted}/renew-encryption?issuer=${issuers.renewed}`, trusted);
    const company = '/identity/oidc/connections';
    const read = await fetch(`${fixture.server}${api}${company}`, { headers: { 'x-wyrd-access-token': `Bearer ${token}` } });
    expect(read.status).toBe(200);
    const activeId = ((await read.json()) as HumanConnectionsResponse).active!.id;
    await change('Company SSO', 'Active', null, `POST ${api}${company}/${activeId}/renew-encryption`, company);

    // While a replacement is staged, the active connection offers no second one from either page.
    expect(await inspector.innerText()).toContain(active.clientId);
    expect(await inspector.innerText()).toContain('A replacement is already staged.');
    expect(await inspector.getByRole('link').count()).toBe(0);

    // The staged row continues that connection, not the active one.
    await open('Company SSO', 'Staged');
    await expect.poll(() => inspector.innerText()).toContain(staged.clientId);
    await inspector.getByRole('link', { name: 'Continue in Sign-in' }).click();
    const wizard = page.getByRole('region', { name: 'Set up company SSO' });
    await wizard.getByText(staged.clientId, { exact: true }).waitFor();
    expect(await wizard.innerText()).toContain(staged.issuer);
    expect(await wizard.innerText()).not.toContain(active.clientId);
    await wizard.getByRole('button', { name: 'Edit details' }).click();
    const form = async () => [bare(await wizard.getByLabel('Issuer URL').inputValue()), await wizard.getByLabel('Client ID').inputValue()];
    expect(await form()).toEqual([bare(staged.issuer), staged.clientId]);
    await wizard.getByRole('button', { name: 'Close' }).click();
    await page.getByRole('button', { name: 'Details', exact: true }).click();
    expect(await dialog.innerText()).toContain(active.clientId);
    expect(await dialog.getByRole('button', { name: 'Replace connection' }).count()).toBe(0);
    await dialog.getByRole('button', { name: 'Done', exact: true }).click();

    // Discarding it makes the active connection replaceable again, starting from its own details.
    await page.getByRole('button', { name: 'Continue', exact: true }).click();
    await wizard.getByRole('button', { name: 'Discard candidate' }).click();
    await page.getByRole('region', { name: 'Sign-in methods' }).waitFor();
    await page.locator('aside[aria-label="Workspace sidebar"]').getByRole('link', { name: 'Secrets', exact: true }).click();
    await open('Company SSO', 'Active');
    await inspector.getByRole('link', { name: 'Replace in Sign-in' }).click();
    await wizard.getByLabel('Issuer URL').waitFor();
    expect(await form()).toEqual([bare(active.issuer), active.clientId]);

    await expectNotKept(page, secrets);
    await repliesHoldNoSecret();
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

/** Check a settings page fits every studied width in both themes, saving screenshots when asked. `titled` pages show their heading. */
async function captureStudy(page: Page, study: string, titled = true) {
  const out = process.env.WYRD_UI_VISUAL_OUT_DIR;
  if (out) mkdirSync(out, { recursive: true });
  for (const theme of ['dark', 'light'] as const) {
    await page.evaluate((mode) => document.documentElement.classList.toggle('dark', mode === 'dark'), theme);
    for (const [width, height] of [
      [1440, 900],
      [1280, 800],
      [390, 844],
    ] as const) {
      await page.setViewportSize({ width, height });
      expect(await page.evaluate(() => document.documentElement.scrollWidth), `${study} ${theme} ${width}`).toBeLessThanOrEqual(width);
      if (titled) expect(await page.locator('h1').isVisible(), `${study} ${theme} ${width} h1`).toBe(true);
      if (out) await page.screenshot({ path: join(out, `${study}-${theme}-${width}.png`), animations: 'disabled' });
    }
  }
  await page.setViewportSize({ width: 1440, height: 900 });
}

test('Settings security studies hold at 1280, 1440, and 390 in both themes', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[1];
  const settings = `/t/${tenant.key}/settings`;
  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    await signInAsAdmin(page, fixture, tenant, `${settings}/sign-in`);
    const capture = (study: string) => captureStudy(page, study);

    // The rail opens Overview; the sidebar reaches each Security page and marks the open one.
    const sidebar = page.locator('aside[aria-label="Workspace sidebar"]');
    const rail = page.locator('aside[aria-label="Product rail"]');
    expect(await rail.getByRole('link', { name: 'Settings', exact: true }).getAttribute('href')).toBe(settings);
    expect(await sidebar.getByRole('link', { name: 'Account', exact: true }).getAttribute('href')).toBe(`${settings}/account`);
    await page.getByRole('region', { name: 'Sign-in methods' }).waitFor();
    await capture('sign-in');
    await page.getByRole('button', { name: 'Set up', exact: true }).click();
    await page.getByLabel('Redirect URI').waitFor();
    await capture('sign-in-setup');

    await sidebar.getByRole('link', { name: 'Secrets', exact: true }).click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`${settings}/secrets`);
    expect(await sidebar.getByRole('link', { name: 'Secrets', exact: true }).getAttribute('aria-current')).toBe('page');
    await expect.poll(() => page.getByRole('rowgroup', { name: 'Trusted issuers' }).innerText()).toContain('None stored');
    await capture('secrets');

    await sidebar.getByRole('link', { name: 'Data expiration', exact: true }).click();
    await expect.poll(() => new URL(page.url()).pathname).toBe(`${settings}/expiration`);
    const first = page.getByRole('table', { name: 'Data expiration' }).locator('tbody tr').first();
    await first.waitFor();
    await capture('expiration');
    await first.getByRole('button').click();
    await page.getByRole('complementary', { name: 'Table expiration' }).waitFor();
    await capture('expiration-open');
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 90_000);

/** Choose `option` in the select menu named `menu` inside `scope`. */
async function choose(scope: Locator, menu: string, option: string) {
  await scope.getByRole('button', { name: new RegExp(`^${menu} `) }).click();
  await scope.getByRole('option', { name: option, exact: true }).click();
}

test('A viewer reads People on the next request after an administrator grants a scoped role', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[1];
  const settings = `/t/${tenant.key}/settings`;
  const role = `people_reader_${crypto.randomUUID().slice(0, 8)}`;
  const chrome = await chromium.launch();
  try {
    const member = `member-${crypto.randomUUID().slice(0, 8)}`;
    const { principalId } = await createHumanUser(fixture.server, tenant.key, tenant.adminKey, member, fixture.humanPassword, [{ role: 'viewer', scope: 'all' }]);
    const viewer = await (await chrome.newContext(browserContext)).newPage();
    await signInOnPage(viewer, fixture.server, member, fixture.humanPassword, `${settings}/people`);
    await expect.poll(() => viewer.locator('main').innerText()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(await viewer.getByRole('table').count()).toBe(0);

    // The administrator defines a role from the shared vocabulary.
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    const sent = apiRequests(page);
    const catalogReads = () => sent.filter((request) => request.includes('/v1/access/permissions'));
    await signInAsAdmin(page, fixture, tenant, `${settings}/roles`);
    await page.getByRole('button', { name: 'New role' }).click();
    const editor = page.getByRole('dialog', { name: 'New role' });
    const create = editor.getByRole('button', { name: 'Create role' });
    await editor.getByLabel('Name', { exact: true }).fill(role);
    expect(await create.isDisabled(), 'a role needs a permission').toBe(true);
    for (const permission of ['Administer Service accounts', 'Read Cards', 'Run Verifiers', 'Invoke destinations']) {
      await editor.getByRole('checkbox', { name: new RegExp(`^${permission}`) }).check();
    }
    await create.click();
    await expect.poll(() => page.getByRole('dialog').count()).toBe(0);
    const search = page.getByRole('searchbox', { name: 'Find roles by name' });
    await search.fill(role);
    const listed = page.getByRole('table', { name: 'Roles' }).locator('tbody tr').filter({ hasText: role });
    await expect.poll(() => listed.locator('td').allInnerTexts()).toEqual([role, 'Custom', '', '4 operations', '0', expect.stringContaining('Edit')]);
    expect(catalogReads()).toEqual([`GET /v1/access/permissions?tenant=${tenant.key}`]);

    // A second role with the same name is refused in place of replacing the first.
    await page.getByRole('button', { name: 'New role' }).click();
    await editor.getByLabel('Name', { exact: true }).fill(role);
    await editor.getByRole('checkbox', { name: /^Read audit log/ }).check();
    await create.click();
    await expect.poll(() => editor.innerText()).toContain(`A role named ${role} already exists.`);
    await editor.getByRole('button', { name: 'Cancel' }).click();
    // One conditional write decided it: no earlier read says whether the name is free.
    expect(sent.filter((request) => request.includes('/access/roles?name='))).toEqual([]);

    // Assigning it previews what each scope takes, without another read.
    await page.locator('aside[aria-label="Workspace sidebar"]').getByRole('link', { name: 'People', exact: true }).click();
    await page.getByRole('searchbox', { name: 'Search by name or email' }).fill(member);
    const people = page.getByRole('table', { name: 'People' });
    await expect.poll(() => people.locator('tbody tr').count()).toBe(1);
    await people.getByRole('button', { name: member, exact: true }).click();
    const details = page.getByRole('complementary', { name: 'Person details' });
    await details.getByRole('button', { name: 'Add role' }).click();
    const grant = page.getByRole('dialog', { name: `Add role to ${member}` });
    const add = grant.getByRole('button', { name: 'Add role', exact: true });
    await choose(grant, 'Role', role);
    const operations = (title: string) => grant.getByRole('region', { name: title }).locator('code').allInnerTexts();
    const granted = () => operations('Granted by this assignment');
    await expect.poll(async () => (await granted()).sort()).toEqual(['cards:read', 'destinations:invoke', 'service_accounts:write', 'verifier:run']);
    await page.waitForLoadState('networkidle');
    const before = sent.length;
    await choose(grant, 'Applies to', 'Card · All versions');
    expect(await granted()).toEqual(['cards:read']);
    expect(await add.isDisabled(), 'the Card is not named').toBe(true);
    await choose(grant, 'Card kind', 'Verifier');
    expect((await granted()).sort()).toEqual(['cards:read', 'verifier:run']);
    await choose(grant, 'Applies to', 'Card · One version');
    expect((await granted()).sort()).toEqual(['cards:read', 'verifier:run']);
    await choose(grant, 'Applies to', 'Notification destination');
    expect(await granted()).toEqual(['destinations:invoke']);
    expect((await operations('Excluded at this scope')).sort()).toEqual(['cards:read', 'service_accounts:write', 'verifier:run']);
    await choose(grant, 'Applies to', 'Notification connection');
    await grant.getByLabel('Connection ID').fill(crypto.randomUUID());
    expect(await granted()).toEqual([]);
    expect(await add.isDisabled(), 'nothing applies to a connection').toBe(true);
    await choose(grant, 'Applies to', 'Whole workspace');
    expect(sent.slice(before), 'a preview reads nothing').toEqual([]);

    // One write, then one reread of each answer it changed.
    await add.click();
    await expect.poll(() => details.innerText()).toContain(role);
    await page.waitForLoadState('networkidle');
    const base = `/v1/tenants/${tenant.key}`;
    const changed = sent.slice(before);
    expect(changed[0]).toBe(`POST ${base}/access/bindings`);
    expect(changed.filter((request) => request.startsWith(`GET ${base}/principals/${principalId}/access`))).toHaveLength(1);
    expect(changed.filter((request) => request.startsWith(`GET ${base}/principals?`))).toHaveLength(1);
    expect(changed.filter((request) => /invitations|credentials|counts|permissions/.test(request))).toEqual([]);
    await expect.poll(() => people.locator('tbody tr').innerText()).toContain('+1');

    // The same session's next request shows the actual members.
    await viewer.reload();
    await expect.poll(() => viewer.getByRole('table', { name: 'People' }).innerText()).toContain(member);
    // It manages accounts and does not administer the workspace, so nothing here grants or invites.
    await viewer.getByRole('table', { name: 'People' }).getByRole('button', { name: member, exact: true }).click();
    await expect.poll(() => viewer.getByRole('complementary', { name: 'Person details' }).innerText()).toContain(role);
    expect(await viewer.getByRole('button', { name: /^(Invite people|Add role)$/ }).count()).toBe(0);

    // The held role counts its member and cannot be deleted; removing the grant ends the access.
    await page.locator('aside[aria-label="Workspace sidebar"]').getByRole('link', { name: 'Roles', exact: true }).click();
    await search.fill(role);
    await expect.poll(() => listed.locator('td').nth(4).innerText()).toBe('1');
    await listed.getByRole('button', { name: `Delete ${role}` }).click();
    expect(await page.getByRole('dialog').getByRole('button', { name: 'Delete role' }).isDisabled()).toBe(true);
    await page.getByRole('dialog').getByRole('button', { name: 'Cancel' }).click();
    await listed.getByRole('link', { name: `1 with ${role}` }).click();
    await people.getByRole('button', { name: member, exact: true }).click();
    await details.getByRole('button', { name: `Remove ${role} at Whole workspace` }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Remove role' }).click();
    await expect.poll(() => details.innerText()).not.toContain(role);
    await viewer.reload();
    await expect.poll(() => viewer.locator('main').innerText()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(await viewer.getByRole('table').count()).toBe(0);
    expect(catalogReads()).toHaveLength(1);
    // Chromium logs the one refused create.
    expect(errors).toEqual(['console.error: Failed to load resource: the server responded with a status of 409 (Conflict)']);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Service accounts are created with or without one scoped role and refresh their counts once', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[1];
  const base = `/v1/tenants/${tenant.key}`;
  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    const sent = apiRequests(page);
    await signInAsAdmin(page, fixture, tenant, `/t/${tenant.key}/settings/service-accounts`);
    const table = page.getByRole('table', { name: 'Service accounts' });
    const details = page.getByRole('complementary', { name: 'Service account details' });
    await table.waitFor();
    const total = async () => Number(/(\d+) accounts? ·/.exec(await page.locator('main header').first().innerText())?.[1]);
    const start = await total();
    expect(start).toBeGreaterThan(0);
    const suffix = crypto.randomUUID().slice(0, 8);
    const secrets: string[] = [];

    const dialog = page.getByRole('dialog', { name: 'New service account' });
    const create = dialog.getByRole('button', { name: 'Create account' });
    /** Submit the open form, then check its one write, one reread and once-shown key. */
    const created = async (name: string, expected: number) => {
      await page.waitForLoadState('networkidle');
      const before = sent.length;
      await create.click();
      const ready = page.getByRole('dialog', { name: 'Service account created' });
      const key = await ready.locator('[data-secret]').innerText();
      secrets.push(key);
      await expect.poll(total).toBe(expected);
      await page.waitForLoadState('networkidle');
      expect(sent.slice(before)).toEqual([`POST ${base}/principals`, `GET ${base}/principals?kind=service&limit=100`]);
      await ready.getByRole('button', { name: 'Dismiss' }).click();
      await expect.poll(() => details.getByRole('heading', { level: 2 }).innerText()).toBe(name);
      await expectNotKept(page, secrets);
      return key;
    };

    // Credentials alone, restricted to a family: the restriction grants nothing.
    const plain = `plain-${suffix}`;
    await page.getByRole('button', { name: 'New service account' }).click();
    expect(await dialog.getByRole('checkbox', { name: 'Assign an initial role' }).isChecked()).toBe(false);
    await dialog.getByLabel('Name', { exact: true }).fill(plain);
    await dialog.getByLabel('Runtime family (optional)').fill(`family-${suffix}`);
    const plainKey = await created(plain, start + 1);
    await expect.poll(() => details.innerText()).toContain('No roles assigned.');
    expect(await details.innerText()).toContain(`Service / family-${suffix}`);
    const denied = await fetch(`${fixture.server}${base}/cards/inventory`, {
      headers: { 'x-wyrd-access-token': `Bearer ${await exchangeApiKey(fixture.server, plainKey)}` },
    });
    expect(denied.status).toBe(403);

    // A role at a target that does not exist is refused with nothing created and the form kept.
    const scoped = `scoped-${suffix}`;
    await page.getByRole('button', { name: 'New service account' }).click();
    await dialog.getByLabel('Name', { exact: true }).fill(scoped);
    await dialog.getByRole('checkbox', { name: 'Assign an initial role' }).check();
    expect(await create.isDisabled(), 'no role is chosen').toBe(true);
    await choose(dialog, 'Role', 'viewer');
    await choose(dialog, 'Applies to', 'Card · One version');
    await dialog.getByLabel('Card name').fill('unregistered');
    await dialog.getByLabel('Card UID').fill(crypto.randomUUID());
    await create.click();
    await dialog.getByRole('alert').waitFor();
    expect(await dialog.getByLabel('Name', { exact: true }).inputValue()).toBe(scoped);
    const absent = await fetch(`${fixture.server}${base}/principals?kind=service&name=${scoped}`, {
      headers: { 'x-wyrd-access-token': `Bearer ${await exchangeApiKey(fixture.server, tenant.adminKey)}` },
    });
    expect(((await absent.json()) as { principals: unknown[] }).principals).toEqual([]);

    // The same form with a family scope creates the account with exactly that grant.
    await choose(dialog, 'Applies to', 'Card · All versions');
    await dialog.getByLabel('Card name').fill(`repo-${suffix}`);
    const scopedKey = await created(scoped, start + 2);
    await expect.poll(() => details.innerText()).toContain(`Repository / repo-${suffix} · All versions`);

    // Another key is shown once, and revoking the first leaves the account working.
    await details.getByRole('button', { name: 'Issue key' }).click();
    const second = await details.locator('[data-secret]').innerText();
    secrets.push(second);
    await details.getByRole('button', { name: 'Dismiss' }).click();
    await expect.poll(() => page.locator('[data-secret]').count()).toBe(0);
    await expectNotKept(page, secrets);
    const keys = details.getByRole('region', { name: 'API keys' });
    await expect.poll(() => keys.getByRole('button', { name: /^Revoke key/ }).count()).toBe(2);
    await keys.getByRole('button', { name: /^Revoke key/ }).last().click();
    await page.getByRole('dialog').getByRole('button', { name: 'Revoke key' }).click();
    await expect.poll(() => keys.innerText()).toContain('Revoked');
    await expect(exchangeApiKey(fixture.server, scopedKey)).rejects.toThrow(/Token exchange failed/);
    await exchangeApiKey(fixture.server, second);

    // Suspension needs a reason and ends the remaining key.
    await details.getByRole('button', { name: 'Suspend' }).click();
    const confirm = page.getByRole('dialog', { name: `Suspend ${scoped}?` });
    await confirm.getByLabel('Reason').fill('Retired');
    await confirm.getByRole('button', { name: 'Suspend', exact: true }).click();
    await expect.poll(() => table.locator('tbody tr').filter({ hasText: scoped }).innerText()).toContain('Suspended');
    await expect.poll(() => details.getByRole('button', { name: /^(Issue key|Suspend)$/ }).count()).toBe(0);
    await expect(exchangeApiKey(fixture.server, second)).rejects.toThrow(/Token exchange failed/);
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Role pickers reach roles past the first page of 50', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const base = `/v1/tenants/${tenant.key}`;
  const token = await exchangeApiKey(fixture.server, tenant.adminKey);
  const names = Array.from({ length: 51 }, (_, index) => `zz_role_${String(index).padStart(2, '0')}`);
  for (const name of names) {
    const stored = await fetch(`${fixture.server}${base}/access/roles/${name}`, {
      method: 'PUT',
      headers: { 'x-wyrd-access-token': `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ operations: [{ resource: 'cards', action: 'read' }] }),
    });
    expect(stored.status, name).toBe(200);
  }
  const last = names[50];
  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    const sent = apiRequests(page);
    const roleReads = () => sent.filter((request) => request.includes('/access/roles'));
    await signInAsAdmin(page, fixture, tenant, `/t/${tenant.key}/settings/people`);
    await page.getByRole('table', { name: 'People' }).waitFor();
    /** Open the Role menu inside `scope`, read its second page and choose the last role. */
    const chooseLast = async (scope: Locator) => {
      await scope.getByRole('button', { name: /^Role / }).click();
      const options = scope.getByRole('option');
      await scope.getByRole('button', { name: 'More roles' }).waitFor();
      const first = await options.count();
      expect(await options.filter({ hasText: last }).count()).toBe(0);
      expect(roleReads()).toEqual([`GET ${base}/access/roles`]);
      // The keyboard reaches the button after the last option.
      await page.keyboard.press('End');
      await page.keyboard.press('Enter');
      await options.filter({ hasText: last }).waitFor();
      expect(roleReads()).toHaveLength(2);
      expect(roleReads()[1]).toContain(`GET ${base}/access/roles?after=`);
      expect(await options.nth(first).evaluate((option) => option === document.activeElement)).toBe(true);
      expect(await scope.getByRole('button', { name: 'More roles' }).count()).toBe(0);
      await scope.getByRole('option', { name: last, exact: true }).click();
    };

    await chooseLast(page.locator('main'));
    await page.waitForURL((url) => url.searchParams.get('role') === last);
    await expect.poll(() => page.locator('main').innerText()).toContain('No one matches');

    // The grant form pages the same way, and the role it finds can be assigned.
    await page.goto(`${fixture.server}/t/${tenant.key}/settings/people`);
    await page.getByRole('table', { name: 'People' }).waitFor();
    sent.length = 0;
    await page.reload();
    await page.getByRole('button', { name: 'Invite people' }).click();
    const dialog = page.getByRole('dialog', { name: 'Invite people' });
    await chooseLast(dialog);
    await expect.poll(() => dialog.getByRole('region', { name: 'Granted by this assignment' }).locator('code').allInnerTexts()).toEqual(['cards:read']);
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 90_000);

test('Access studies hold at 1280, 1440, and 390 in both themes', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[1];
  const settings = `/t/${tenant.key}/settings`;
  const chrome = await chromium.launch();
  try {
    const page = await (await chrome.newContext(browserContext)).newPage();
    const errors = trackErrors(page);
    await signInAsAdmin(page, fixture, tenant, `${settings}/people`);
    const sidebar = page.locator('aside[aria-label="Workspace sidebar"]');
    const people = page.getByRole('table', { name: 'People' });
    await people.waitFor();
    await captureStudy(page, 'people');
    await people.getByRole('button', { name: 'beta-human', exact: true }).click();
    await expect.poll(() => page.getByRole('complementary', { name: 'Person details' }).innerText()).toContain('Direct');
    await captureStudy(page, 'people-open', false);
    await page.getByRole('button', { name: 'Close details' }).click();
    await page.getByRole('button', { name: 'Invite people' }).click();
    const dialog = page.getByRole('dialog');
    await choose(dialog, 'Role', 'viewer');
    await choose(dialog, 'Applies to', 'Card · All versions');
    await captureStudy(page, 'people-invite', false);
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('button', { name: /^Invitations/ }).click();
    await captureStudy(page, 'people-invitations');

    await sidebar.getByRole('link', { name: 'Roles', exact: true }).click();
    await page.getByRole('table', { name: 'Roles' }).getByRole('button', { name: 'approver' }).click();
    await captureStudy(page, 'roles');
    await page.getByRole('button', { name: 'New role' }).click();
    await dialog.getByRole('checkbox', { name: /^Read Cards/ }).check();
    await captureStudy(page, 'roles-editor', false);
    await dialog.getByRole('button', { name: 'Cancel' }).click();

    await sidebar.getByRole('link', { name: 'Service accounts', exact: true }).click();
    await page.getByRole('table', { name: 'Service accounts' }).getByRole('button').first().click();
    await expect.poll(() => page.getByRole('complementary', { name: 'Service account details' }).innerText()).toContain('Created 20');
    await captureStudy(page, 'service-accounts', false);
    // Keys differ only at the end of their prefix, so none of it may be cut off.
    expect(await page.getByRole('region', { name: 'API keys' }).evaluate((keys) => keys.scrollWidth <= keys.clientWidth)).toBe(true);
    await page.getByRole('button', { name: 'New service account' }).click();
    await dialog.getByRole('checkbox', { name: 'Assign an initial role' }).check();
    await captureStudy(page, 'service-accounts-create', false);
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 90_000);

test('Account pages 51 active personal credentials across the 50-row boundary without rediscovery or unrelated counts', async () => {
  const fixture = loadFixture();
  const tenant = fixture.tenants[0];
  const username = `active51-${Date.now().toString(36)}`;
  const { principalId } = await createHumanUser(
    fixture.server,
    tenant.key,
    tenant.adminKey,
    username,
    fixture.humanPassword,
    [{ role: 'admin', scope: 'all' }],
  );

  // Sign in over HTTP to issue 51 active personal credentials through the real API and
  // independently retain every server-minted `{ id, name }` pair (never deriving the oracle from the listing endpoint).
  const loginRes = await fetch(`${fixture.server}/auth/browser/password/login`, {
    method: 'POST',
    headers: { origin: fixture.origin, 'content-type': 'application/json' },
    body: JSON.stringify({ tenant: tenant.key, username, password: fixture.humanPassword }),
  });
  expect(loginRes.status).toBe(200);
  const cookie = loginRes.headers
    .getSetCookie()
    .map((h) => h.split(';', 1)[0])
    .find((pair) => pair.startsWith(`wyrd_session_${tenant.key}=`));
  expect(cookie).toBeTruthy();

  const issuedKeys: Array<{ id: string; name: string }> = [];
  for (let i = 0; i < 51; i += 1) {
    const name = `active-key-${String(i).padStart(2, '0')}`;
    const issued = await fetch(
      `${fixture.server}/v1/tenants/${tenant.key}/principals/${principalId}/credentials`,
      {
        method: 'POST',
        headers: {
          cookie: cookie!,
          origin: fixture.origin,
          'content-type': 'application/json',
        },
        body: JSON.stringify({
          name,
          permission_ceiling: ['cards:read'],
          expires_in: 86_400 * 30,
        }),
      },
    );
    expect(issued.status, `key ${i}`).toBe(200);
    const issuedBody = (await issued.json()) as { id: string };
    expect(issuedBody.id).toBeTruthy();
    issuedKeys.push({ id: issuedBody.id, name });
  }

  // Independent oracle: newest-first ordering of the 51 issued credentials.
  const newestFirst = [...issuedKeys].reverse();
  const expectedPage1 = newestFirst.slice(0, 50);
  const expectedPage2 = newestFirst.slice(50);
  expect(expectedPage1).toHaveLength(50);
  expect(expectedPage2).toHaveLength(1);
  expect(new Set(issuedKeys.map((k) => k.id)).size).toBe(51);

  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    const errors = trackErrors(page);
    await signInOnPage(page, fixture.server, username, fixture.humanPassword, `/t/${tenant.key}/settings/account`);
    await page.locator('[data-testid="credential-name"]').first().waitFor();

    // Fresh cold Account load with recorder + live response capture:
    // assert 1 selected-session lookup, 1 session enumeration (no ?tenant=), and 0 /access/counts.
    const coldPage = await context.newPage();
    const recorder = new SpaRequestRecorder(coldPage, fixture.origin);
    const credPages: Array<{
      url: string;
      credentials: Array<{ id: string; name?: string; revoked_at: string | null }>;
      next_cursor?: string;
    }> = [];
    coldPage.on('response', async (res) => {
      const url = new URL(res.url());
      if (
        res.request().method() === 'GET' &&
        url.pathname === `/v1/tenants/${tenant.key}/principals/${principalId}/credentials` &&
        res.status() === 200
      ) {
        const body = (await res.json()) as {
          credentials: Array<{ id: string; name?: string; revoked_at: string | null }>;
          next_cursor?: string;
        };
        credPages.push({ url: `${url.pathname}${url.search}`, ...body });
      }
    });

    await coldPage.goto(new URL(`/t/${tenant.key}/settings/account`, fixture.server).href);
    await expect.poll(() => coldPage.locator('[data-testid="credential-name"]').count()).toBe(50);
    await expect.poll(() => credPages.length).toBe(1);

    const browserPage1 = credPages[0];
    expect(browserPage1.credentials.every((c) => c.revoked_at === null)).toBe(true);
    expect(browserPage1.next_cursor).toBeTruthy();
    expect(browserPage1.credentials.map((c) => c.id)).toEqual(expectedPage1.map((k) => k.id));
    expect(browserPage1.credentials.map((c) => c.name ?? '')).toEqual(expectedPage1.map((k) => k.name));
    const domPage1Names = await coldPage.locator('[data-testid="credential-name"]').allInnerTexts();
    expect(domPage1Names).toEqual(expectedPage1.map((k) => k.name));

    const isSessionEnumeration = (r: { method: string; path: string }) =>
      r.method === 'GET' && r.path === '/auth/browser/session';
    expect(recorder.byCategory('session')).toHaveLength(1);
    expect(recorder.all().filter(isSessionEnumeration)).toHaveLength(1);
    expect(recorder.all().some((r) => r.path.includes('/access/counts'))).toBe(false);

    // Follow real returned cursor to page 2: ONLY 1 credentials continuation request, 0 session enumerations/lookups/profile/access reads.
    recorder.reset();
    await coldPage.getByRole('link', { name: 'Older keys' }).click();
    await expect.poll(() => coldPage.locator('[data-testid="credential-name"]').count()).toBe(1);
    await expect.poll(() => credPages.length).toBe(2);

    const browserPage2 = credPages[1];
    expect(browserPage2.credentials).toHaveLength(1);
    expect(browserPage2.credentials[0].revoked_at).toBeNull();
    expect(browserPage2.next_cursor).toBeUndefined();
    expect(browserPage2.credentials.map((c) => c.id)).toEqual(expectedPage2.map((k) => k.id));
    expect(browserPage2.credentials.map((c) => c.name ?? '')).toEqual(expectedPage2.map((k) => k.name));
    const domPage2Names = await coldPage.locator('[data-testid="credential-name"]').allInnerTexts();
    expect(domPage2Names).toEqual(expectedPage2.map((k) => k.name));

    // Disjoint 50 + 1 union equals all 51 independently issued IDs.
    const seenIds = new Set([...browserPage1.credentials, ...browserPage2.credentials].map((c) => c.id));
    expect(seenIds.size).toBe(51);
    expect([...seenIds].sort()).toEqual(issuedKeys.map((k) => k.id).sort());

    const page2Reqs = recorder.byCategory('product');
    expect(page2Reqs).toHaveLength(1);
    expect(page2Reqs[0].path).toContain(`cursor=${encodeURIComponent(browserPage1.next_cursor!)}`);
    expect(recorder.byCategory('session')).toHaveLength(0);
    expect(recorder.all().filter(isSessionEnumeration)).toHaveLength(0);
    expect(recorder.all().some((r) => r.path.includes('/principals/me'))).toBe(false);
    expect(recorder.all().some((r) => r.path.includes('/access/counts'))).toBe(false);

    // Return to newest keys: warm cache hit with zero product reads, zero selected-session lookups,
    // and zero session enumerations after the navigation settles.
    recorder.reset();
    await coldPage.getByRole('link', { name: 'Newest keys' }).click();
    await expect.poll(() => coldPage.locator('[data-testid="credential-name"]').count()).toBe(50);
    await recorder.waitForSettled();
    expect(await coldPage.locator('[data-testid="credential-name"]').allInnerTexts()).toEqual(
      expectedPage1.map((k) => k.name),
    );
    expect(recorder.byCategory('product')).toHaveLength(0);
    expect(recorder.byCategory('session')).toHaveLength(0);
    expect(recorder.all().filter(isSessionEnumeration)).toHaveLength(0);

    expect(errors).toEqual([]);
    await context.close();
  } finally {
    await chrome.close();
  }
}, 120_000);

test('Rust deep link, ambiguous cookies, foreign origin mutation, workspace switch, and sign-out enforce embedded host isolation', async () => {
  const fixture = loadFixture();
  const [tenantA, tenantB] = fixture.tenants;
  const chrome = await chromium.launch();

  try {
    // 1. Direct protected Verify deep link serves 200 SPA shell and interactive password form with retained target.
    const anonContext = await chrome.newContext(browserContext);
    const anonPage = await anonContext.newPage();
    const anonErrors = trackErrors(anonPage);
    const deepPath = `/t/${tenantA.key}/verify?from=2026-12-23T00%3A00%3A00.000Z&to=2026-12-24T00%3A00%3A00.000Z&sort=started_at`;
    const docRes = await anonPage.goto(new URL(deepPath, fixture.server).href);
    expect(docRes?.status()).toBe(200);
    await expect.poll(() => new URL(anonPage.url()).pathname).toBe(`/t/${tenantA.key}/login`);
    expect(new URL(anonPage.url()).searchParams.get('next')).toBe(deepPath);
    await anonPage.getByLabel('Username').waitFor();
    await anonPage.getByLabel('Password', { exact: true }).waitFor();
    await submitPasswordLogin(anonPage, tenantA.username, fixture.humanPassword);
    await expect.poll(() => new URL(anonPage.url()).pathname + new URL(anonPage.url()).search).toBe(deepPath);
    expect(anonErrors).toEqual([]);
    await anonContext.close();

    // 2. Ambiguous cookies on protected reads, logout, and password change fail 400 without mutating either session or password.
    const isoUser = `ambig-${Date.now().toString(36)}`;
    await createHumanUser(fixture.server, tenantA.key, tenantA.adminKey, isoUser, fixture.humanPassword, [
      { role: 'viewer', scope: 'all' },
    ]);
    const loginOnce = async () => {
      const res = await fetch(`${fixture.server}/auth/browser/password/login`, {
        method: 'POST',
        headers: { origin: fixture.origin, 'content-type': 'application/json' },
        body: JSON.stringify({ tenant: tenantA.key, username: isoUser, password: fixture.humanPassword }),
      });
      expect(res.status).toBe(200);
      return res.headers
        .getSetCookie()
        .map((h) => h.split(';', 1)[0])
        .find((p) => p.startsWith(`wyrd_session_${tenantA.key}=`))!;
    };
    const cookie1 = await loginOnce();
    const cookie2 = await loginOnce();
    expect(cookie1).not.toBe(cookie2);
    const ambiguous = `${cookie1}; ${cookie2}`;

    const ambigSession = await fetch(`${fixture.server}/auth/browser/session?tenant=${tenantA.key}`, {
      headers: { cookie: ambiguous },
    });
    expect(ambigSession.status).toBe(400);
    const ambigLogout = await fetch(`${fixture.server}/auth/browser/logout`, {
      method: 'POST',
      headers: { cookie: ambiguous, origin: fixture.origin, 'content-type': 'application/json' },
      body: JSON.stringify({ tenant: tenantA.key }),
    });
    expect(ambigLogout.status).toBe(400);
    const ambigPassword = await fetch(`${fixture.server}/auth/browser/password/change`, {
      method: 'POST',
      headers: { cookie: ambiguous, origin: fixture.origin, 'content-type': 'application/json' },
      body: JSON.stringify({
        tenant: tenantA.key,
        current_password: fixture.humanPassword,
        new_password: 'ambiguous-must-not-change-password',
      }),
    });
    expect(ambigPassword.status).toBe(400);

    // Foreign-origin mutation is refused 403 before session mutation.
    const foreignLogout = await fetch(`${fixture.server}/auth/browser/logout`, {
      method: 'POST',
      headers: { cookie: cookie1, origin: 'http://evil.test', 'content-type': 'application/json' },
      body: JSON.stringify({ tenant: tenantA.key }),
    });
    expect(foreignLogout.status).toBe(403);
    expect(((await foreignLogout.json()) as { code: string }).code).toBe('WYRD_AUTH_403_ORIGIN_REFUSED');

    // Both sessions remain independently live and password is unchanged; single-cookie logout revokes only cookie1.
    expect(
      (await fetch(`${fixture.server}/auth/browser/session?tenant=${tenantA.key}`, { headers: { cookie: cookie1 } }))
        .status,
    ).toBe(200);
    expect(
      (await fetch(`${fixture.server}/auth/browser/session?tenant=${tenantA.key}`, { headers: { cookie: cookie2 } }))
        .status,
    ).toBe(200);
    const singleOut = await fetch(`${fixture.server}/auth/browser/logout`, {
      method: 'POST',
      headers: { cookie: cookie1, origin: fixture.origin, 'content-type': 'application/json' },
      body: JSON.stringify({ tenant: tenantA.key }),
    });
    expect(singleOut.status).toBe(204);
    expect(
      (await fetch(`${fixture.server}/auth/browser/session?tenant=${tenantA.key}`, { headers: { cookie: cookie1 } }))
        .status,
    ).toBe(401);
    expect(
      (await fetch(`${fixture.server}/auth/browser/session?tenant=${tenantA.key}`, { headers: { cookie: cookie2 } }))
        .status,
    ).toBe(200);

    // 3. Only Account enumerates & switches live workspaces; a revoked target routes to its login
    // after EXACTLY ONE selection check without leaking target content; both Account sign-out and
    // shell Account-menu sign-out revoke once, clear Recent & selected cookie, and preserve the peer session.
    const ctx = await chrome.newContext(browserContext);
    const pageA = await ctx.newPage();
    await signInOnPage(pageA, fixture.server, tenantA.username, fixture.humanPassword, `/t/${tenantA.key}/settings/account`);
    await signInOnPage(pageA, fixture.server, tenantB.username, fixture.humanPassword, `/t/${tenantB.key}/settings/account`);

    // Navigate back to tenantA Account while both cookies are present, then revoke tenantB's
    // server session out-of-band so Chromium still holds the now-stale tenantB cookie.
    await pageA.goto(new URL(`/t/${tenantA.key}/settings/account`, fixture.server).href);
    const switchRegion = pageA.getByRole('region', { name: 'Session' });
    await expect.poll(() => switchRegion.innerText()).toContain('You are signed in to 2 workspaces.');
    const cookieB = (await ctx.cookies(fixture.origin)).find((c) => c.name === `wyrd_session_${tenantB.key}`);
    expect(cookieB).toBeDefined();
    const revokedRes = await fetch(`${fixture.server}/auth/browser/logout`, {
      method: 'POST',
      headers: {
        cookie: `${cookieB!.name}=${cookieB!.value}`,
        origin: fixture.origin,
        'content-type': 'application/json',
      },
      body: JSON.stringify({ tenant: tenantB.key }),
    });
    expect(revokedRes.status).toBe(204);

    // Click the revoked target workspace in Account's switcher: MUST land on tenantB login after EXACTLY 1 selection check,
    // with zero transient protected tenantB content rendered at any point during document replacement.
    // Arm a document-start MutationObserver via addInitScript backed by sessionStorage so observation
    // survives window.location.assign into any target workspace document and through tenantB's login page.
    await pageA.evaluate(() => {
      window.sessionStorage.setItem('__wyrdRevokedSwitchArmed', '1');
      window.sessionStorage.setItem(
        '__wyrdRevokedSwitchObs',
        JSON.stringify({ observedPaths: [], revealed: [] }),
      );
    });
    await pageA.addInitScript(
      ({ targetKey, targetUser }: { targetKey: string; targetUser: string }) => {
        if (window.sessionStorage.getItem('__wyrdRevokedSwitchArmed') !== '1') return;
        const readState = (): {
          observedPaths: string[];
          revealed: string[];
        } => {
          try {
            const raw = window.sessionStorage.getItem('__wyrdRevokedSwitchObs');
            if (raw) return JSON.parse(raw) as {
              observedPaths: string[];
              revealed: string[];
            };
          } catch {
            // Fall through to default state.
          }
          return { observedPaths: [], revealed: [] };
        };
        const writeState = (state: {
          observedPaths: string[];
          revealed: string[];
        }) => {
          window.sessionStorage.setItem('__wyrdRevokedSwitchObs', JSON.stringify(state));
        };
        const path = window.location.pathname;
        if (!path.startsWith(`/t/${targetKey}`)) return;
        const initial = readState();
        initial.observedPaths.push(path);
        writeState(initial);
        const recordIfRevealed = () => {
          if (window.sessionStorage.getItem('__wyrdRevokedSwitchArmed') !== '1') return;
          const hits: string[] = [];
          if (document.querySelector('[data-testid="profile"]')) hits.push('profile');
          if (document.querySelector('table[aria-label="API keys"] tbody tr')) hits.push('credential-row');
          if (document.querySelector('[data-testid="sidebar-recent"]')) hits.push('sidebar-recent');
          if (document.body?.innerText?.includes(targetUser)) hits.push('target-username');
          if (hits.length > 0) {
            const state = readState();
            state.revealed.push(...hits);
            writeState(state);
          }
        };
        const observer = new MutationObserver(() => recordIfRevealed());
        observer.observe(document, { childList: true, subtree: true, characterData: true });
        document.addEventListener('DOMContentLoaded', recordIfRevealed);
        window.addEventListener('pagehide', () => {
          recordIfRevealed();
          observer.disconnect();
        });
        recordIfRevealed();
      },
      { targetKey: tenantB.key, targetUser: tenantB.username },
    );
    const switchRec = new SpaRequestRecorder(pageA, fixture.origin);
    switchRec.reset();
    await switchRegion.locator('button:not([aria-current="true"])').filter({ hasNotText: 'Sign out' }).first().click();
    await expect.poll(() => new URL(pageA.url()).pathname).toBe(`/t/${tenantB.key}/login`);
    await pageA.getByLabel('Username').waitFor();
    const switchObs = await pageA.evaluate(() => {
      const raw = window.sessionStorage.getItem('__wyrdRevokedSwitchObs');
      window.sessionStorage.removeItem('__wyrdRevokedSwitchArmed');
      window.sessionStorage.removeItem('__wyrdRevokedSwitchObs');
      return raw
        ? (JSON.parse(raw) as {
            observedPaths: string[];
            revealed: string[];
          })
        : null;
    });
    expect(switchObs).not.toBeNull();
    expect(switchObs!.observedPaths.length).toBeGreaterThanOrEqual(1);
    expect(switchObs!.observedPaths).toContain(`/t/${tenantB.key}/login`);
    expect(switchObs!.revealed).toEqual([]);
    expect(await pageA.locator('[data-testid="profile"]').count()).toBe(0);
    const targetSessionChecks = switchRec
      .all()
      .filter((r) => r.method === 'GET' && r.path === `/auth/browser/session?tenant=${tenantB.key}`);
    expect(targetSessionChecks).toHaveLength(1);

    // Sign back into tenantB so both workspaces are live again; test Account sign-out revokes B and preserves A.
    await signInOnPage(pageA, fixture.server, tenantB.username, fixture.humanPassword, `/t/${tenantB.key}/settings/account`);
    const recSignOut = new SpaRequestRecorder(pageA, fixture.origin);
    recSignOut.reset();
    await pageA.getByRole('region', { name: 'Session' }).getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect.poll(() => new URL(pageA.url()).pathname).toBe(`/t/${tenantB.key}/login`);
    expect(recSignOut.all().filter((r) => r.method === 'POST' && r.path.startsWith('/auth/browser/logout'))).toHaveLength(1);
    const cookiesAfterAccountOut = await ctx.cookies(fixture.origin);
    expect(cookiesAfterAccountOut.some((c) => c.name === `wyrd_session_${tenantB.key}`)).toBe(false);
    expect(cookiesAfterAccountOut.some((c) => c.name === `wyrd_session_${tenantA.key}`)).toBe(true);

    // Sign back into tenantB so BOTH A and B are live, open tenantA, then sign out via the SHELL Account menu dialog:
    // proves menu sign-out revokes A once, clears Recent & A cookie, and leaves B live!
    await signInOnPage(pageA, fixture.server, tenantB.username, fixture.humanPassword, `/t/${tenantB.key}`);
    await pageA.goto(new URL(`/t/${tenantA.key}/settings/account`, fixture.server).href);
    await expect.poll(() => pageA.getByTestId('profile').innerText()).toContain(tenantA.username);
    recSignOut.reset();
    await pageA.getByRole('button', { name: /^Signed in as / }).click();
    await pageA.getByRole('dialog', { name: 'Account menu' }).getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect.poll(() => new URL(pageA.url()).pathname).toBe(`/t/${tenantA.key}/login`);
    expect(recSignOut.all().filter((r) => r.method === 'POST' && r.path.startsWith('/auth/browser/logout'))).toHaveLength(1);
    const cookiesAfterMenuOut = await ctx.cookies(fixture.origin);
    expect(cookiesAfterMenuOut.some((c) => c.name === `wyrd_session_${tenantA.key}`)).toBe(false);
    expect(cookiesAfterMenuOut.some((c) => c.name === `wyrd_session_${tenantB.key}`)).toBe(true);
    await pageA.goto(new URL(`/t/${tenantB.key}/settings/account`, fixture.server).href);
    await expect.poll(() => pageA.getByTestId('profile').innerText()).toContain(tenantB.username);
    expect(await pageA.getByTestId('sidebar-recent').innerText()).toContain('No recent items');
    await ctx.close();
  } finally {
    await chrome.close();
  }
}, 120_000);
