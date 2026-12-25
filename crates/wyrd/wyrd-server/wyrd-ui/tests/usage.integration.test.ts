/**
 * Settings → Usage in a real Chromium against a bound Rust `WyrdTestServer`.
 *
 * `identity_ui_e2e.rs` (`usage_ui_journey`) seeds a workspace whose
 * administrator wrote three labels of 6 logical bytes through the SDK, with
 * pricing in effect this month and human members holding `usage:read` and
 * not, then runs this file with the `WYRD_UI_USAGE` fixture: the `available`
 * cases first and, after it makes the deployment's accounting unreadable, the
 * `unavailable` case. Nothing here replaces a server response.
 */
import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { chromium, type Browser, type Page } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { browserContext, submitPasswordLogin } from './support/browser';

type Member = { username: string; password: string };
type Fixture = { origin: string; tenant: string; otherTenant: string; reader: Member; viewer: Member };

const fixture = JSON.parse(process.env.WYRD_UI_USAGE ?? 'null') as Fixture | null;
if (!fixture?.origin || !fixture.tenant || !fixture.otherTenant || !fixture.reader || !fixture.viewer) {
  throw new Error('WYRD_UI_USAGE fixture is missing required fields');
}
const { origin, tenant, otherTenant, reader, viewer } = fixture;
const usagePath = `${origin}/t/${tenant}/settings/usage`;
const timeout = 90_000;
let chrome: Browser;

beforeAll(async () => {
  chrome = await chromium.launch();
});

afterAll(async () => {
  await chrome?.close();
});

/** Sign `member` in on a fresh profile and record every API request it sends from then on. */
async function signedIn(member: Member): Promise<{ page: Page; requests: URL[] }> {
  const context = await chrome.newContext(browserContext);
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  await page.goto(`${origin}/t/${tenant}/login`);
  await submitPasswordLogin(page, member.username, member.password);
  await page.waitForURL((url) => !url.pathname.endsWith('/login'));
  const requests: URL[] = [];
  context.on('request', (request) => {
    const url = new URL(request.url());
    if (/^\/(?:v1|auth)\//.test(url.pathname)) requests.push(url);
  });
  return { page, requests };
}

/** Full-page screenshots at desktop and phone width in both themes when `WYRD_UI_CAPTURE_DIR` is set. */
async function capture(page: Page, name: string) {
  const directory = process.env.WYRD_UI_CAPTURE_DIR;
  if (!directory) return;
  for (const width of [1440, 820, 390]) {
    await page.setViewportSize({ width, height: 940 });
    for (const mode of ['light', 'dark']) {
      await page.evaluate((dark) => document.documentElement.classList.toggle('dark', dark), mode === 'dark');
      // The theme transition and the chart's resize have settled.
      await page.waitForTimeout(400);
      await page.screenshot({ path: join(directory, `usage-${name}-${mode}-${width}.png`), fullPage: true });
    }
  }
  await page.evaluate(() => document.documentElement.classList.remove('dark'));
  await page.setViewportSize(browserContext.viewport);
}

const region = (page: Page, name: string) => page.getByRole('region', { name, exact: true });
const usageReads = (requests: readonly URL[]) => requests.filter((url) => url.pathname === `/v1/tenants/${tenant}/usage`);

test('available: a usage-only member reads, switches and exports exact usage for each month', async () => {
  const { page, requests } = await signedIn(reader);
  await page.goto(usagePath);
  const custom = region(page, 'Accepted by source').getByRole('row', { name: /^Custom data/ });
  await custom.getByText('6 B', { exact: true }).waitFor();
  expect(usageReads(requests), 'the page is one report').toHaveLength(1);
  expect(await page.getByRole('link', { name: 'Usage', exact: true }).getAttribute('aria-current')).toBe('page');

  // What is stored now is measured; this month's storage time is not proven, so its charge is unknown rather than zero.
  await region(page, 'Storage now').getByText(/including 0 B of standalone objects/).waitFor();
  await region(page, 'Standalone storage time').getByText('Unknown', { exact: true }).waitFor();
  const charges = region(page, 'Estimated charges');
  expect(await charges.getByRole('definition').allTextContents()).toEqual(['$12.50', 'Unknown', 'Unknown', 'Unknown']);
  await capture(page, 'chart');

  // At phone width the chart and its legend shrink with the page instead of being cut off.
  await page.setViewportSize({ width: 390, height: 940 });
  const cut = () =>
    region(page, 'Daily ingress').evaluate((section) => {
      const edge = section.getBoundingClientRect().right;
      return [...section.querySelectorAll('canvas, button')].filter((part) => part.getBoundingClientRect().right > edge).length;
    });
  await expect.poll(cut).toBe(0);
  await page.setViewportSize(browserContext.viewport);

  // Hiding a source survives Table then Chart; neither these nor the export reads anything.
  requests.length = 0;
  const legend = page.getByRole('group', { name: 'Sources shown' });
  const source = (name: string) => legend.getByRole('button', { name, exact: true });
  await source('Traces').click();
  expect(await source('Traces').getAttribute('aria-pressed')).toBe('false');
  const views = page.getByRole('group', { name: 'Show as' });
  await views.getByRole('button', { name: 'Table' }).click();
  const daily = page.getByRole('table', { name: 'Accepted ingress per day' });
  await daily.waitFor();
  const headings = await daily.getByRole('columnheader').allTextContents();
  expect(headings).toEqual([
    'Day (UTC)',
    'Traces',
    'Logs',
    'Metrics',
    'Verification evidence',
    'Gateway',
    'Custom data',
    'Other managed data',
    'Total',
  ]);
  expect(await daily.getByRole('row', { name: /\*/ }).getByRole('cell').nth(headings.indexOf('Custom data')).textContent()).toBe('6 B');
  await capture(page, 'table');
  await views.getByRole('button', { name: 'Chart' }).click();
  await source('Traces').waitFor();
  expect(await source('Traces').getAttribute('aria-pressed')).toBe('false');
  expect(await source('Custom data').getAttribute('aria-pressed')).toBe('true');

  const downloading = page.waitForEvent('download');
  await page.getByRole('button', { name: 'Export CSV' }).click();
  const download = await downloading;
  const today = new Date().toISOString().slice(0, 10);
  expect(download.suggestedFilename()).toBe(`${tenant}-usage-${today.slice(0, 7)}.csv`);
  const [heading, ...rows] = (await readFile(await download.path(), 'utf8')).split('\n');
  expect(heading).toBe('"date_utc","source","accepted_bytes"');
  expect(rows.filter((row) => row.includes('custom_data'))).toEqual([`"${today}","custom_data","6"`]);
  expect(requests.map(String), 'view, legend and export read nothing').toEqual([]);

  // Each earlier month is one read of that month alone, and says its usage was never recorded.
  const months = page.getByRole('group', { name: 'Month' }).getByRole('button');
  expect(await months.count()).toBe(3);
  const now = new Date();
  for (const back of [1, 2]) {
    await months.nth(back).click();
    await page.getByRole('alert').getByText(/was not recorded/).waitFor();
    await expect.poll(() => months.nth(back).getAttribute('aria-pressed')).toBe('true');
    const reads = usageReads(requests);
    expect(reads).toHaveLength(back);
    expect(Object.fromEntries(reads[back - 1].searchParams)).toEqual({
      from: new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth() - back, 1)).toISOString(),
      to: new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth() - back + 1, 1)).toISOString(),
      granularity: 'day',
    });
    await region(page, 'Accepted ingress').getByText('Unknown', { exact: true }).waitFor();
    expect(await custom.getByRole('cell').nth(2).textContent()).toBe('—');
    await charges.getByText('No pricing configured').waitFor();
  }
  await months.nth(0).click();
  await custom.getByText('6 B', { exact: true }).waitFor();
  expect(usageReads(requests), 'a month already read is still fresh').toHaveLength(2);
  expect(await source('Traces').getAttribute('aria-pressed'), 'the hidden source stays hidden').toBe('false');

  // The session is this workspace's alone.
  await page.goto(`${origin}/t/${otherTenant}/settings/usage`);
  await page.waitForURL((url) => url.pathname === `/t/${otherTenant}/login`);
  expect(await region(page, 'Accepted ingress').count()).toBe(0);
  await page.context().close();
}, timeout);

/** The page shows `title` and nothing that could read as usage. */
async function showsOnly(page: Page, title: string, other: string) {
  const problem = page.getByRole('alert').filter({ hasText: title });
  await problem.waitFor();
  expect(await problem.textContent()).not.toContain(other);
  for (const name of ['Accepted ingress', 'Daily ingress', 'Accepted by source', 'Storage now', 'Estimated charges']) {
    expect(await region(page, name).count(), name).toBe(0);
  }
  expect(await page.getByRole('button', { name: 'Export CSV' }).count()).toBe(0);
}

test('available: a viewer without usage:read sees a refusal, never zero', async () => {
  const { page, requests } = await signedIn(viewer);
  await page.goto(usagePath);
  await showsOnly(page, 'You can’t read usage in this workspace', 'Usage is unavailable');
  expect(usageReads(requests), 'a refusal is not retried').toHaveLength(1);
  await capture(page, 'denied');
  await page.context().close();
}, timeout);

test('unavailable: unreadable accounting is a problem, never zero', async () => {
  const { page } = await signedIn(reader);
  await page.goto(usagePath);
  await showsOnly(page, 'Usage is unavailable', 'You can’t read usage');
  await capture(page, 'unavailable');
  await page.context().close();
}, timeout);
