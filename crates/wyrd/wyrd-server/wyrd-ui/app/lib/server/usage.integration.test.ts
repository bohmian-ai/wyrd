/**
 * Settings → Usage in a real Chromium, through a production BFF (`node build`)
 * in front of a real Wyrd server. `identity_ui_e2e.rs::usage_ui_journey`
 * seeds a tenant whose administrator wrote three labels of 6 logical bytes
 * through the SDK and a member holding only `usage:read`, records their
 * usage, and runs this file with the `WYRD_UI_USAGE` fixture: the
 * `available` phase first, then, after it makes the deployment's accounting
 * unreadable, the `unavailable` phase. Nothing here mocks the BFF or the
 * server; each test signs in with a local human user's password on the tenant sign-in page.
 */
import { join } from 'node:path';
import { chromium, type BrowserContext, type Page } from 'playwright';
import { expect, test } from 'vitest';

type HumanUser = { username: string; password: string };

type Fixture = {
  origin: string;
  server: string;
  bff: string;
  tenant: string;
  otherTenant: string;
  adminKey: string;
  viewerKey: string;
  readerKey: string;
  adminUser: HumanUser;
  viewerUser: HumanUser;
  readerUser: HumanUser;
};

const fixture = JSON.parse(process.env.WYRD_UI_USAGE ?? 'null') as Fixture;
const timeout = 90_000;

/**
 * A Chromium context whose public-origin requests reach the BFF, as behind a
 * load balancer, signed in with `user`'s password on the tenant sign-in page, and the
 * list of every route-data load (`.data`) it requests from then on.
 */
async function signedIn(user: HumanUser): Promise<{ context: BrowserContext; page: Page; loads: string[]; close: () => Promise<void> }> {
  const chrome = await chromium.launch({ args: [`--host-rules=MAP ${new URL(fixture.origin).host} ${new URL(fixture.bff).host}`] });
  const context = await chrome.newContext();
  const loads: string[] = [];
  context.on('request', (request) => {
    const url = new URL(request.url());
    if (url.pathname.endsWith('.data')) loads.push(url.pathname + url.search);
  });
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  await page.goto(`${fixture.origin}/t/${fixture.tenant}/login`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(user.username);
  await page.getByLabel('Password').fill(user.password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(`${fixture.origin}/t/${fixture.tenant}`);
  loads.length = 0;
  return { context, page, loads, close: () => chrome.close() };
}

/** Full-page screenshots of `page` at desktop and phone width in light and dark, as `usage-<name>-<mode>-<width>.png`, when `WYRD_UI_CAPTURE_DIR` is set; switching the mode in place reads nothing. */
async function capture(page: Page, name: string) {
  const shots = process.env.WYRD_UI_CAPTURE_DIR;
  if (!shots) return;
  for (const width of [1440, 390]) {
    await page.setViewportSize({ width, height: 900 });
    for (const mode of ['light', 'dark'] as const) {
      await page.evaluate((next) => document.documentElement.classList.toggle('dark', next === 'dark'), mode);
      await page.screenshot({ path: join(shots, `usage-${name}-${mode}-${width}.png`), fullPage: true });
    }
  }
  await page.setViewportSize({ width: 1280, height: 720 });
}

/** The `By source` row of `label`. */
const sourceRow = (page: Page, label: string) => page.getByRole('region', { name: 'Accepted ingress by source' }).locator('tbody tr', { hasText: label });

test('available: a usage-only member reads, switches and exports exact usage for each month', async () => {
  const { page, loads, close } = await signedIn(fixture.readerUser);
  try {
    const usage = `${fixture.origin}/t/${fixture.tenant}/settings/usage`;
    await page.goto(usage, { waitUntil: 'networkidle' });
    // The current month's custom data is the three labels' 6 UTF-8 bytes, once.
    await expect.poll(() => sourceRow(page, 'Custom data').textContent()).toContain('6 bytes');
    expect(await page.getByTestId('retained-stored').textContent()).toMatch(/GB$/);
    const csv = decodeURIComponent((await page.getByTestId('usage-csv').getAttribute('href')) ?? '');
    const today = new Date().toISOString().slice(0, 10);
    expect(csv).toContain(`\n${today},custom_data,6\n`);

    // Hiding a source survives Table then Chart, and neither view nor export reads again.
    loads.length = 0;
    const legend = (name: string) => page.getByRole('button', { name, exact: true });
    await legend('Traces').click();
    expect(await legend('Traces').getAttribute('aria-pressed')).toBe('false');
    await page.getByRole('link', { name: 'Table' }).click();
    await expect.poll(() => page.getByRole('region', { name: 'Accepted ingress per day' }).count()).toBe(1);
    await page.getByRole('link', { name: 'Chart' }).click();
    await expect.poll(() => legend('Traces').count()).toBe(1);
    expect(await legend('Traces').getAttribute('aria-pressed')).toBe('false');
    expect(await legend('Custom data').getAttribute('aria-pressed')).toBe('true');
    expect(loads).toEqual([]);

    // Each earlier month is one route-data load, and reads that month alone.
    const [current, ...earlier] = await page.getByRole('group', { name: 'Billing period' }).getByRole('link').all();
    expect(earlier).toHaveLength(2);
    for (const [index, month] of earlier.entries()) {
      await month.click();
      await expect.poll(() => loads.length).toBe(index + 1);
      await expect.poll(() => month.getAttribute('aria-current')).toBe('true');
      await expect.poll(() => sourceRow(page, 'Custom data').textContent()).toContain('0 bytes');
      expect(loads[index]).toContain('period=');
    }
    await current.click();
    await expect.poll(() => loads.length).toBe(3);
    await expect.poll(() => sourceRow(page, 'Custom data').textContent()).toContain('6 bytes');
    await capture(page, 'chart');

    // The session is this tenant's alone: another tenant's Usage asks for its own sign-in.
    const elsewhere = await page.goto(`${fixture.origin}/t/${fixture.otherTenant}/settings/usage`);
    expect(new URL(page.url()).pathname).toBe(`/t/${fixture.otherTenant}/login`);
    expect(elsewhere?.ok()).toBe(true);
  } finally {
    await close();
  }
}, timeout);

test('available: a viewer without usage:read sees a refusal, never zero', async () => {
  const { page, close } = await signedIn(fixture.viewerUser);
  try {
    await page.goto(`${fixture.origin}/t/${fixture.tenant}/settings/usage`, { waitUntil: 'networkidle' });
    const problem = page.getByTestId('usage-problem');
    await expect.poll(() => problem.textContent()).toContain("You can't read usage in this workspace");
    expect(await problem.textContent()).not.toContain('Usage is unavailable');
    await capture(page, 'denied');
    expect(await page.getByTestId('usage-total').count()).toBe(0);
    expect(await page.getByTestId('usage-csv').count()).toBe(0);
  } finally {
    await close();
  }
}, timeout);

test('unavailable: unreadable accounting is a problem, never zero', async () => {
  const { page, close } = await signedIn(fixture.adminUser);
  try {
    await page.goto(`${fixture.origin}/t/${fixture.tenant}/settings/usage`, { waitUntil: 'networkidle' });
    const problem = page.getByTestId('usage-problem');
    await expect.poll(() => problem.textContent()).toContain('Usage is unavailable');
    expect(await problem.textContent()).not.toContain("You can't read usage");
    expect(await page.getByTestId('usage-total').count()).toBe(0);
    expect(await page.getByTestId('usage-csv').count()).toBe(0);
  } finally {
    await close();
  }
}, timeout);
