/**
 * Settings → Usage in a real Chromium against a bound Rust `WyrdTestServer`.
 *
 * `identity_ui_e2e.rs` (`usage_ui_journey`) seeds a workspace whose
 * administrator wrote three labels of 6 logical bytes through the SDK, with
 * pricing in effect this month and human members holding `usage:read` and
 * not, then runs this file with the `WYRD_UI_USAGE` fixture: the `available`
 * cases, the `cleanup` cases over a workspace holding 10 GiB of Files, the
 * `measured` case once that storage is measured again, the `hosted` case on a
 * second deployment selling plans through a simulated billing authority, the
 * `deleting` and `ended` cases over a workspace of that deployment, the
 * `recovery` cases there as one renewal stays unpaid, the last of them as the
 * platform operator, and, after it makes the deployment's accounting
 * unreadable, the `unavailable` case. Nothing here replaces a server response; one deletion's reply is
 * dropped after the server has answered it.
 */
import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { chromium, type Browser, type Locator, type Page } from 'playwright';
import { afterAll, afterEach, beforeAll, expect, test } from 'vitest';
import { browserContext, submitPasswordLogin } from './support/browser';
import { SpaRequestRecorder } from './support/recorder';

type Member = { username: string; password: string };
type Fixture = {
  origin: string;
  tenant: string;
  otherTenant: string;
  reader: Member;
  viewer: Member;
  admin: Member;
  largeTenant: string;
  largeReader: Member;
  storageTenant: string;
  storageAdmin: Member;
  billedTenant: string;
  staleCookie: string | null;
  operator: Member;
};

const fixture = JSON.parse(process.env.WYRD_UI_USAGE ?? 'null') as Fixture | null;
if (!fixture?.origin || !fixture.tenant || !fixture.otherTenant || !fixture.reader || !fixture.viewer || !fixture.admin || !fixture.largeTenant || !fixture.largeReader || !fixture.storageTenant || !fixture.storageAdmin || !fixture.billedTenant || !fixture.operator) {
  throw new Error('WYRD_UI_USAGE fixture is missing required fields');
}
const { origin, tenant, otherTenant, reader, viewer, admin, largeTenant, largeReader, storageTenant, storageAdmin, billedTenant, operator } = fixture;
const usagePage = (workspace: string) => `${origin}/t/${workspace}/settings/usage`;
const widths = [1440, 1280, 820, 390];
const timeout = 90_000;
let chrome: Browser;
/** Errors no page handled since the last case. */
const uncaught: string[] = [];

beforeAll(async () => {
  chrome = await chromium.launch();
});

afterAll(async () => {
  await chrome?.close();
});

afterEach(() => {
  expect(uncaught.splice(0), 'no page threw').toEqual([]);
});

/** Sign `member` in to `workspace` on a fresh profile and record every request the page sends from then on. */
async function signedIn(member: Member, workspace = tenant): Promise<{ page: Page; recorder: SpaRequestRecorder }> {
  const context = await chrome.newContext(browserContext);
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  page.on('pageerror', (error) => uncaught.push(String(error)));
  await page.goto(`${origin}/t/${workspace}/login`);
  await submitPasswordLogin(page, member.username, member.password);
  await page.waitForURL((url) => !url.pathname.endsWith('/login'));
  await page.waitForLoadState('networkidle');
  return { page, recorder: new SpaRequestRecorder(page, origin) };
}

/**
 * Once the page has settled, everything it sent since the last call was
 * `reports` usage reports of `workspace`, plus the shell's session and profile
 * reads and the one page load when it was a `cold` entry, beside modules and
 * assets: no other product read, and nothing to another origin. A cold entry
 * by an administrator where plans are `sold` also reads the subscription, in
 * the same wave. Returns the reports.
 */
async function settledReads(recorder: SpaRequestRecorder, reports: number, { cold = false, sold = false, workspace = tenant } = {}): Promise<URL[]> {
  await recorder.waitForSettled();
  const sent = recorder.all().map(({ method, path, category }) => ({ method, path, category }));
  const product = sent.filter(({ category }) => category === 'product');
  const profile = cold ? [`GET /v1/tenants/${workspace}/principals/me`] : [];
  expect(product.map(({ method, path }) => `${method} ${path.split('?')[0]}`).sort()).toEqual([
    ...profile,
    ...(sold ? [`GET /v1/tenants/${workspace}/tenant/subscription`] : []),
    ...Array(reports).fill(`GET /v1/tenants/${workspace}/usage`),
  ]);
  recorder.assertProductBudget({ maxWaves: Math.max(reports, cold ? 1 : 0) });
  expect(recorder.byCategory('session').length, 'session reads').toBe(cold ? 1 : 0);
  expect(recorder.byCategory('external'), 'nothing leaves this origin').toEqual([]);
  const document = cold ? [`GET /t/${workspace}/settings/usage`] : [];
  expect(sent.filter(({ category }) => category === 'other').map(({ method, path }) => `${method} ${path}`), 'page loads').toEqual(document);
  recorder.reset();
  return product.filter(({ path }) => path.includes('/usage')).map(({ path }) => new URL(path, origin));
}

/** Reach `target` with Tab alone, see its focus, and press `key` on it. */
async function pressWithKeyboard(page: Page, target: Locator, key: 'Enter' | 'Space') {
  const focused = () => target.evaluate((element) => element === document.activeElement);
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  for (let presses = 0; presses < 120 && !(await focused()); presses += 1) await page.keyboard.press('Tab');
  expect(await focused(), 'Tab reaches the control').toBe(true);
  const outlined = await target.evaluate((element) => {
    const style = getComputedStyle(element);
    return element.matches(':focus-visible') && style.outlineStyle !== 'none' && parseFloat(style.outlineWidth) > 0;
  });
  expect(outlined, 'the focused control is outlined').toBe(true);
  await page.keyboard.press(key);
}

/** At every checked width the page fits its viewport and no section cuts off its own content; a wide table scrolls inside its own box. */
async function nothingIsClipped(page: Page) {
  for (const width of widths) {
    await page.setViewportSize({ width, height: 940 });
    const clipped = () =>
      page.evaluate(() => {
        const cut: string[] = [];
        if (document.documentElement.scrollWidth > window.innerWidth) cut.push('page');
        for (const section of document.querySelectorAll('main section[aria-label]')) {
          const edge = section.getBoundingClientRect().right;
          for (const part of section.querySelectorAll('canvas, button, p, dt, dd, th, td')) {
            const scrolls = [...section.querySelectorAll('*')].some(
              (box) => box.contains(part) && box !== part && /auto|scroll/.test(getComputedStyle(box).overflowX) && box.scrollWidth > box.clientWidth,
            );
            if (!scrolls && part.getBoundingClientRect().right > edge + 0.5) cut.push(`${section.getAttribute('aria-label')}: ${part.textContent}`);
          }
        }
        return cut;
      });
    await expect.poll(clipped, { message: `${width}px` }).toEqual([]);
  }
  await page.setViewportSize(browserContext.viewport);
}

/** Screenshots tall enough for the whole page, at every checked width in both themes, when `WYRD_UI_CAPTURE_DIR` is set. */
async function capture(page: Page, name: string) {
  const directory = process.env.WYRD_UI_CAPTURE_DIR;
  if (!directory) return;
  for (const width of widths) {
    await page.setViewportSize({ width, height: 1800 });
    for (const mode of ['light', 'dark']) {
      await page.evaluate((dark) => document.documentElement.classList.toggle('dark', dark), mode === 'dark');
      // The theme transition and the chart's resize have settled.
      await page.waitForTimeout(400);
      await page.screenshot({ path: join(directory, `usage-${name}-${mode}-${width}.png`) });
    }
  }
  await page.evaluate(() => document.documentElement.classList.remove('dark'));
  await page.setViewportSize(browserContext.viewport);
}

const region = (page: Page, name: string) => page.getByRole('region', { name, exact: true });

/** The value a labelled list inside `within` gives `label`. */
function fact(within: Locator, label: string): Locator {
  return within.locator('dt', { hasText: new RegExp(`^${label}$`) }).locator('xpath=following-sibling::dd[1]');
}

/** Export the shown month with `trigger` and return the file's name and lines. */
async function exported(page: Page, trigger: () => Promise<void>): Promise<{ name: string; lines: string[] }> {
  const downloading = page.waitForEvent('download');
  await trigger();
  const download = await downloading;
  return { name: download.suggestedFilename(), lines: (await readFile(await download.path(), 'utf8')).split('\n') };
}

test('available: a usage-only member reads, switches and exports exact usage for each month', async () => {
  const { page, recorder } = await signedIn(reader);
  await page.goto(usagePage(tenant));
  const custom = region(page, 'Accepted by source').getByRole('row', { name: /^Custom data/ });
  await custom.getByText('6 B', { exact: true }).waitFor();
  await settledReads(recorder, 1, { cold: true });
  expect(await page.getByRole('link', { name: 'Usage', exact: true }).getAttribute('aria-current')).toBe('page');

  // What is stored now is measured; this month's storage time is not proven, so its charge is unknown rather than zero.
  await region(page, 'Storage now').getByText(/including 0 B of standalone objects/).waitFor();
  await region(page, 'Standalone storage time').getByText('Unknown', { exact: true }).waitFor();
  const charges = region(page, 'Estimated charges');
  expect(await charges.getByRole('definition').allTextContents()).toEqual(['$12.50', 'Unknown', 'Unknown', 'Unknown']);
  await capture(page, 'chart');

  await nothingIsClipped(page);

  // Hiding a source survives Table then Chart; neither these nor the export reads anything. Each works from the keyboard.
  const legend = page.getByRole('group', { name: 'Sources shown' });
  const source = (name: string) => legend.getByRole('button', { name, exact: true });
  await pressWithKeyboard(page, source('Traces'), 'Space');
  expect(await source('Traces').getAttribute('aria-pressed')).toBe('false');
  const views = page.getByRole('group', { name: 'Show as' });
  await pressWithKeyboard(page, views.getByRole('button', { name: 'Table' }), 'Enter');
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
  await nothingIsClipped(page);
  await views.getByRole('button', { name: 'Chart' }).click();
  await source('Traces').waitFor();
  expect(await source('Traces').getAttribute('aria-pressed')).toBe('false');
  expect(await source('Custom data').getAttribute('aria-pressed')).toBe('true');

  const file = await exported(page, () => pressWithKeyboard(page, page.getByRole('button', { name: 'Export CSV' }), 'Enter'));
  const today = new Date().toISOString().slice(0, 10);
  expect(file.name).toBe(`${tenant}-usage-${today.slice(0, 7)}.csv`);
  const [heading, ...rows] = file.lines;
  expect(heading).toBe('"date_utc","source","accepted_bytes"');
  expect(rows.filter((row) => row.includes('custom_data'))).toEqual([`"${today}","custom_data","6"`]);
  // Resizing, the view, the legend and the export read nothing.
  await settledReads(recorder, 0);

  // Each earlier month is one read of that month alone, and says its usage was never recorded.
  const months = page.getByRole('group', { name: 'Month' }).getByRole('button');
  expect(await months.count()).toBe(3);
  const now = new Date();
  for (const back of [1, 2]) {
    await pressWithKeyboard(page, months.nth(back), 'Space');
    await page.getByRole('alert').getByText(/was not recorded/).waitFor();
    await expect.poll(() => months.nth(back).getAttribute('aria-pressed')).toBe('true');
    const [read] = await settledReads(recorder, 1);
    expect(Object.fromEntries(read.searchParams)).toEqual({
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
  // A month already read is still fresh.
  await settledReads(recorder, 0);
  expect(await source('Traces').getAttribute('aria-pressed'), 'the hidden source stays hidden').toBe('false');

  // The session is this workspace's alone: another's page asks who is signed in there, loads its sign-in page and asks how to sign in, and nothing else.
  await page.goto(usagePage(otherTenant));
  await page.waitForURL((url) => url.pathname === `/t/${otherTenant}/login`);
  await recorder.waitForSettled();
  expect(await region(page, 'Accepted ingress').count()).toBe(0);
  expect(recorder.byCategory('external'), 'nothing leaves this origin').toEqual([]);
  const asked = recorder.all().filter(({ category }) => !['module', 'asset'].includes(category));
  expect(asked.map(({ method, path }) => `${method} ${path}`)).toEqual([
    `GET /t/${otherTenant}/settings/usage`,
    `GET /auth/browser/session?tenant=${otherTenant}`,
    `GET /t/${otherTenant}/login?next=${encodeURIComponent(`/t/${otherTenant}/settings/usage`)}`,
    `GET /auth/browser/methods?tenant=${otherTenant}`,
  ]);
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
  const { page, recorder } = await signedIn(viewer);
  await page.goto(usagePage(tenant));
  await showsOnly(page, 'You can’t read usage in this workspace', 'Usage is unavailable');
  // A refusal is not retried.
  await settledReads(recorder, 1, { cold: true });
  await capture(page, 'denied');
  await page.context().close();
}, timeout);

test('available: bytes past 2^53 stay exact in the totals, the table and the export', async () => {
  const { page, recorder } = await signedIn(largeReader, largeTenant);
  await page.goto(usagePage(largeTenant));
  // 2^53 + 1 custom bytes, which a double reads as 2^53. The month adds the workspace's own audit bytes, so its total is the exact sum of the rows.
  const accepted = region(page, 'Accepted by source');
  await accepted.getByRole('row', { name: /^Custom data/ }).getByText('9,007,199,254,740,993', { exact: true }).waitFor();
  await settledReads(recorder, 1, { cold: true, workspace: largeTenant });
  const bytes = await accepted.locator('tbody tr').evaluateAll((rows) => rows.map((row) => row.children[3].textContent ?? ''));
  const total = `${bytes.reduce((sum, text) => sum + BigInt(text.replaceAll(',', '')), 0n).toLocaleString('en-US')} bytes`;
  await region(page, 'Accepted ingress').getByTitle(total, { exact: true }).waitFor();

  await page.getByRole('group', { name: 'Show as' }).getByRole('button', { name: 'Table' }).click();
  const today = page.getByRole('table', { name: 'Accepted ingress per day' }).getByRole('row', { name: /\*/ });
  await today.getByTitle('9,007,199,254,740,993 bytes', { exact: true }).waitFor();
  await today.getByTitle(total, { exact: true }).waitFor();

  const { lines } = await exported(page, () => page.getByRole('button', { name: 'Export CSV' }).click());
  const date = new Date().toISOString().slice(0, 10);
  expect(lines).toContain(`"${date}","custom_data","9007199254740993"`);
  expect(lines).toContain(`"${date}","traces","2"`);
  await settledReads(recorder, 0);
  await page.context().close();
}, timeout);

/** Open Manage storage and wait for its first page. */
async function manageStorage(page: Page): Promise<Locator> {
  await pressWithKeyboard(page, region(page, 'Storage now').getByRole('button', { name: 'Manage storage' }), 'Enter');
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('table', { name: 'Stored objects' }).waitFor();
  return dialog;
}

/** The product requests sent since the last reset, as `METHOD path`. */
async function productReads(recorder: SpaRequestRecorder): Promise<string[]> {
  await recorder.waitForSettled();
  const sent = recorder.all().filter(({ category }) => category === 'product');
  recorder.reset();
  return sent.map(({ method, path }) => `${method} ${path.split('?')[0]}`);
}

const PENDING = 'Deleted · capacity refresh pending';
const storageApi = `/v1/tenants/${storageTenant}/storage`;

test('cleanup: a confirmed and an interrupted deletion free Files while capacity waits to be measured', async () => {
  const { page, recorder } = await signedIn(storageAdmin, storageTenant);
  await page.goto(usagePage(storageTenant));
  const now = region(page, 'Storage now');
  await now.getByText(/including 10\.0 GiB of standalone objects/).waitFor();
  // Opening the page lists nothing.
  await settledReads(recorder, 1, { cold: true, workspace: storageTenant });
  const dialog = await manageStorage(page);
  expect(await productReads(recorder)).toEqual([`GET ${storageApi}/objects`]);
  const files = dialog.getByRole('button', { name: /^Delete sha256:/ });
  expect(await files.count()).toBe(3);
  const card = dialog.getByRole('row', { name: /Prompt\/storage-prompt@1\.0\.0/ });
  await card.getByText('Deleted with its Card').waitFor();
  expect(await card.getByRole('button').count()).toBe(0);
  await capture(page, 'storage');

  // Cancelling sends nothing. The confirmation names the exact File.
  const small = dialog.getByRole('button', { name: /^Delete sha256:.*, 1\.0 GiB$/ });
  await small.first().click();
  await dialog.getByRole('heading', { name: 'Delete this File?' }).waitFor();
  await dialog.getByText(/^Upload wyu_[0-9a-f-]{36}$/).waitFor();
  await capture(page, 'storage-confirm');
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  expect(await productReads(recorder)).toEqual([]);

  await small.first().click();
  await dialog.getByRole('button', { name: 'Delete File' }).click();
  await dialog.getByText('Deleted', { exact: true }).waitFor();
  await dialog.getByText(PENDING).waitFor();
  const [confirmed, ...others] = await productReads(recorder);
  expect(others).toEqual([]);
  expect(confirmed).toMatch(new RegExp(`^DELETE ${storageApi}/files/wyu_[0-9a-f-]{36}$`));

  // The server deletes the File, but its answer never arrives.
  expect(await small.count()).toBe(1);
  await page.route(`**${storageApi}/files/*`, async (route) => {
    expect((await route.fetch()).status()).toBe(204);
    await route.abort('connectionreset');
  }, { times: 1 });
  await small.click();
  await dialog.getByRole('button', { name: 'Delete File' }).click();
  await dialog.getByText('Outcome unknown. Deleting again is safe.').waitFor();
  expect(await dialog.getByText('Deleted', { exact: true }).count(), 'only the confirmed deletion reads as deleted').toBe(1);
  await capture(page, 'storage-unknown');
  await small.click();
  await dialog.getByRole('button', { name: 'Delete File' }).click();
  await expect.poll(() => dialog.getByText('Deleted', { exact: true }).count()).toBe(2);
  expect(await dialog.getByText('Outcome unknown').count()).toBe(0);

  // Reading again never lowers capacity before it is measured.
  await dialog.getByRole('button', { name: 'Check again' }).click();
  await recorder.waitForSettled();
  await dialog.getByText(PENDING).waitFor();
  await page.keyboard.press('Escape');
  await dialog.waitFor({ state: 'detached' });
  await now.getByText(PENDING).waitFor();
  await now.getByText(/including 10\.0 GiB of standalone objects/).waitFor();
  await nothingIsClipped(page);
  await page.context().close();
}, timeout);

test('cleanup: a usage-only member is refused the listing', async () => {
  const { page } = await signedIn(reader);
  await page.goto(usagePage(tenant));
  await region(page, 'Storage now').getByRole('button', { name: 'Manage storage' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('alert').waitFor();
  expect(await dialog.getByRole('table').count()).toBe(0);
  expect(await dialog.getByText(/No stored objects/).count(), 'a refusal is not an empty list').toBe(0);
  await page.context().close();
}, timeout);

test('measured: capacity falls by the deleted Files once measured, and nothing is pending', async () => {
  const { page } = await signedIn(storageAdmin, storageTenant);
  await page.goto(usagePage(storageTenant));
  const now = region(page, 'Storage now');
  await now.getByText(/including 8\.0 GiB of standalone objects/).waitFor();
  const dialog = await manageStorage(page);
  expect(await dialog.getByRole('button', { name: /^Delete sha256:/ }).count()).toBe(1);
  expect(await page.getByText(PENDING).count()).toBe(0);

  // A Card's object is freed at its Card, so its row opens that exact Card.
  await dialog.getByRole('row', { name: /Prompt\/storage-prompt@1\.0\.0/ }).getByRole('link', { name: 'Open Card' }).click();
  await page.waitForURL((url) => url.pathname === `/t/${storageTenant}/cards/detail` && url.searchParams.get('name') === 'storage-prompt');
  await page.getByRole('heading', { name: 'storage-prompt' }).first().waitFor();
  await page.context().close();
}, timeout);

test('available: an administrator of a deployment that sells nothing is offered nothing', async () => {
  // With usage prices set, and with none.
  for (const workspace of [tenant, otherTenant]) {
    const { page, recorder } = await signedIn(admin, workspace);
    await page.goto(usagePage(workspace));
    await region(page, 'Accepted ingress').waitFor();
    await settledReads(recorder, 1, { cold: true, workspace });
    expect(await region(page, 'Subscription').count()).toBe(0);
    await page.context().close();
  }
}, timeout);

test('hosted: an administrator buys, upgrades and cancels a plan through the simulated checkout', async () => {
  const { page, recorder } = await signedIn(admin);
  await page.goto(usagePage(tenant));
  const subscription = region(page, 'Subscription');
  await subscription.getByText('No paid plan').waitFor();
  await settledReads(recorder, 1, { cold: true, sold: true });
  await nothingIsClipped(page);
  await capture(page, 'plans');
  const checkout = page.getByRole('heading', { name: 'Simulated checkout' });
  const onPlan = (plan: string) => expect.poll(() => fact(subscription, 'Current plan').textContent(), { timeout: 15_000 }).toBe(plan);
  /** Previews `plan` and accepts what it costs, and its shorter retention where it has one. */
  const accept = async (plan: string, accepting: string) => {
    await subscription.getByRole('button', { name: plan }).click();
    const understood = subscription.getByRole('checkbox', { name: 'I understand' });
    const proceed = subscription.getByRole('button', { name: accepting });
    if (await understood.count()) {
      expect(await proceed.isDisabled()).toBe(true);
      await understood.check();
    }
    await proceed.click();
  };

  // Looking at what a plan costs sends nothing, and a keyboard reaches all of it.
  await pressWithKeyboard(page, subscription.getByRole('button', { name: 'Choose Individual' }), 'Enter');
  const preview = subscription.getByRole('region', { name: 'Change to Individual' });
  await preview.getByText('$15.00 before tax').waitFor();
  await preview.getByText('Data is kept for 30 days').waitFor();
  expect(recorder.byCategory('product')).toEqual([]);
  await nothingIsClipped(page);
  await capture(page, 'preview');

  // A refused payment comes back to the same offer.
  await pressWithKeyboard(page, subscription.getByRole('checkbox', { name: 'I understand' }), 'Space');
  await pressWithKeyboard(page, preview.getByRole('button', { name: 'Continue to payment' }), 'Enter');
  await checkout.waitFor();
  await page.getByRole('button', { name: 'Refuse payment' }).click();
  await subscription.getByText('No paid plan').waitFor();

  // Leaving the payment page neither pays nor loses the change, which is the only one there can be.
  await accept('Choose Individual', 'Continue to payment');
  await checkout.waitFor();
  await page.goBack();
  await subscription.getByText('Waiting for payment of Individual · $15.00 now, before tax').waitFor();
  expect(await subscription.getByRole('button', { name: /^Choose/ }).count()).toBe(0);
  await nothingIsClipped(page);
  await capture(page, 'waiting');
  await subscription.getByRole('button', { name: 'Continue to payment' }).click();
  await page.getByRole('button', { name: 'Confirm and notify twice' }).click();

  // The confirmed term is the quoted one, for a whole month.
  await onPlan('Individual$15.00 per month');
  await fact(subscription, 'Ingress this period').getByText('25 GiB included').waitFor();
  await fact(subscription, 'Standalone storage').getByText('10 GiB limit').waitFor();
  await fact(subscription, 'Members').getByText('1 allowed').waitFor();
  const [starts, ends] = await subscription.locator('time').evaluateAll((times) => times.map((time) => new Date(time.getAttribute('datetime') ?? '')));
  expect(ends.getTime() - starts.getTime()).toBeGreaterThanOrEqual(28 * 24 * 60 * 60_000);
  expect(await fact(subscription, 'Paid before tax').textContent()).toBe('$15.00');
  expect(await fact(subscription, 'Tax at checkout').textContent()).toBe('$1.20');
  expect(await fact(subscription, 'Charged at checkout').textContent()).toBe('$16.20');
  await nothingIsClipped(page);
  await capture(page, 'subscribed');

  // Upgrading moments later costs the whole difference and keeps the dates.
  await accept('Choose Team', 'Continue to payment');
  await page.getByText('34 USD now').waitFor();
  await page.getByRole('button', { name: 'Confirm payment' }).click();
  await onPlan('Team$49.00 per month');
  const kept = await subscription.locator('time').evaluateAll((times) => times.map((time) => new Date(time.getAttribute('datetime') ?? '')));
  expect(kept).toEqual([starts, ends]);
  expect(await fact(subscription, 'Charged at checkout').textContent()).toBe('$52.92');

  // Cancelling is scheduled here, survives a refresh and can be undone.
  await accept('Cancel plan', 'Schedule cancellation');
  await subscription.getByText(/^Free starts /).waitFor();
  await page.reload();
  await subscription.getByText(/^Free starts /).waitFor();
  await onPlan('Team$49.00 per month');
  await nothingIsClipped(page);
  await capture(page, 'scheduled');
  await subscription.getByRole('button', { name: 'Keep Team' }).click();
  await subscription.getByRole('button', { name: 'Cancel plan' }).waitFor();
  expect(await subscription.getByText(/^Free starts /).count()).toBe(0);

  // Another workspace in the same browser shows its own subscription.
  await page.goto(`${origin}/t/${otherTenant}/login`);
  await submitPasswordLogin(page, admin.username, admin.password);
  await page.waitForURL((url) => !url.pathname.endsWith('/login'));
  await page.goto(usagePage(otherTenant));
  await subscription.getByText('No paid plan').waitFor();
  expect(await fact(subscription, 'Current plan').textContent()).toMatch(/^No paid plan/);
  await page.goto(usagePage(tenant));
  await subscription.getByText('Billing period').waitFor();

  // Signed out, the page and its subscription are gone.
  await page.goto(`${origin}/t/${tenant}/settings/account`);
  await page.getByRole('region', { name: 'Session' }).getByRole('button', { name: 'Sign out', exact: true }).click();
  await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenant}/login`);
  await page.goBack();
  await expect.poll(() => new URL(page.url()).pathname).toBe(`/t/${tenant}/login`);
  expect(await subscription.count()).toBe(0);
  await page.context().close();
}, timeout);

test('hosted: a change another administrator started is shown without its payment', async () => {
  const { page } = await signedIn(admin, 'ui-usage-shared');
  await page.goto(usagePage('ui-usage-shared'));
  const subscription = region(page, 'Subscription');
  await subscription.getByText('Waiting for payment of Team · $49.00 now, before tax').waitFor();
  await subscription.getByText(/ by another administrator, who alone can continue to its payment\. /).waitFor();
  expect(await subscription.getByRole('button', { name: 'Continue to payment' }).count()).toBe(0);
  expect(await subscription.getByRole('button', { name: /^Choose/ }).count()).toBe(0);
  await nothingIsClipped(page);
  await capture(page, 'waiting-shared');
  await page.context().close();
}, timeout);

test('hosted: a renewed workspace over its seats sees what it paid, what it owes and what to do', async () => {
  const { page, recorder } = await signedIn(admin, billedTenant);
  await page.goto(usagePage(billedTenant));
  const subscription = region(page, 'Subscription');
  await expect.poll(() => fact(subscription, 'Current plan').textContent()).toBe('Individual$15.00 per month');
  await settledReads(recorder, 1, { cold: true, sold: true, workspace: billedTenant });
  await subscription.getByText(/^2 members, 1 allowed\. Changes and new work are refused until 1 loses access\./).waitFor();
  await subscription.getByText(/^\$1\.00 will be added to the invoice after /).waitFor();
  const invoice = subscription.getByRole('region', { name: 'Latest invoice' });
  for (const [label, value] of [
    ['Renewal', /^\$15\.00Individual/],
    ['Ingress past the allowance', /^\$0\.59Individual · 0\.586 GiB extra/],
    ['Before tax', /^\$15\.59$/],
    ['Tax', /^\$1\.25$/],
    ['Total', /^\$16\.84$/],
    ['Payment', /^Paid /],
  ] as const) {
    expect(await fact(invoice, label).textContent(), label).toMatch(value);
  }
  await nothingIsClipped(page);
  await capture(page, 'invoice');

  // A preview takes the invoice's place, reached and left with a keyboard.
  await pressWithKeyboard(page, subscription.getByRole('button', { name: 'Choose Team' }), 'Enter');
  await subscription.getByRole('region', { name: 'Change to Team' }).waitFor();
  expect(await invoice.count()).toBe(0);
  await nothingIsClipped(page);
  await capture(page, 'upgrade');

  await page.context().close();
}, timeout);

test("deleting: an administrator verifies, schedules and undoes a workspace's deletion", async () => {
  const base = `${origin}/t/${otherTenant}`;
  const [name, value] = fixture!.staleCookie!.split(/=(.*)/s);
  const context = await chrome.newContext(browserContext);
  await context.addCookies([{ name, value, url: origin, httpOnly: true, sameSite: 'Lax' }]);
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  page.on('pageerror', (error) => uncaught.push(String(error)));
  await page.goto(`${base}/settings`);
  await page.getByText(/^Review the impact on .* and the 30-day recovery window\.$/).waitFor();
  await page.waitForLoadState('networkidle');
  await capture(page, 'deletion-overview');
  await pressWithKeyboard(page, page.getByRole('link', { name: 'Review deletion' }), 'Enter');

  // A sign-in from six minutes ago shows nothing to confirm until it is repeated, which returns here.
  await page.getByRole('heading', { name: 'Verify your identity' }).waitFor();
  expect(await page.getByRole('button', { name: 'Schedule deletion' }).count()).toBe(0);
  await capture(page, 'deletion-verify');
  await page.getByRole('link', { name: 'Continue to sign-in' }).click();
  await submitPasswordLogin(page, admin.username, admin.password);
  await page.waitForURL(`${base}/settings/delete`);

  // Only the exact name arms the button.
  const typed = page.getByRole('textbox', { name: /^Type .* to confirm$/ });
  const workspace = (await typed.evaluate((input) => (input as HTMLInputElement).labels![0].textContent))!.replace(/^Type (.*) to confirm$/s, '$1');
  const schedule = page.getByRole('button', { name: 'Schedule deletion' });
  await page.getByText(`${workspace} will stop accepting work immediately.`).waitFor();
  await page.getByText('Plan renewals stop').waitFor();
  // No relay is configured here, and the page says so before anyone relies on it.
  await page.getByText('This deployment can’t send email, so tell the other workspace admins yourself.').waitFor();
  await typed.fill(`${workspace} `);
  expect(await schedule.isDisabled()).toBe(true);
  await typed.fill(workspace);
  await nothingIsClipped(page);
  await capture(page, 'deletion-review');

  // A viewer who opens the same address is refused and schedules nothing.
  const { page: watching } = await signedIn(viewer, otherTenant);
  await watching.goto(`${base}/settings/delete`);
  await watching.getByText('Administrator access required').waitFor();
  expect(await watching.getByRole('button', { name: 'Schedule deletion' }).count()).toBe(0);

  await pressWithKeyboard(page, schedule, 'Enter');
  await page.getByRole('heading', { name: `${workspace} is scheduled for deletion` }).waitFor();
  await page.getByText('30 days remaining').waitFor();
  await page.getByText('This deployment can’t send email').waitFor();
  expect(await page.getByRole('navigation').count(), 'no page of the workspace is offered').toBe(0);
  await nothingIsClipped(page);
  await capture(page, 'deletion-pending');

  // Every address of the workspace now leads here, for the viewer without a way to undo it.
  await watching.goto(`${base}/cards`);
  await watching.getByRole('heading', { name: 'Administrator access required' }).waitFor();
  expect(await watching.getByRole('button').count()).toBe(0);
  await capture(watching, 'deletion-blocked');
  await page.goto(`${base}/observe`);

  await pressWithKeyboard(page, page.getByRole('button', { name: 'Restore workspace' }), 'Enter');
  await page.getByRole('heading', { name: `Restore ${workspace}?` }).waitFor();
  await capture(page, 'deletion-restore');
  await page.getByRole('button', { name: 'Confirm restore' }).click();
  await page.getByRole('heading', { name: `${workspace} was restored` }).waitFor();
  await page.getByText('Paid billing remains off').waitFor();
  await capture(page, 'deletion-restored');
  await page.getByRole('button', { name: `Open ${workspace}` }).click();
  await page.getByRole('navigation').first().waitFor();
  await watching.goto(`${base}/cards`);
  await watching.getByRole('navigation').first().waitFor();
  await watching.context().close();

  // Scheduled again, for the case that finds its recovery over.
  await page.goto(`${base}/settings/delete`);
  await typed.fill(workspace);
  await schedule.click();
  await page.getByText('30 days remaining').waitFor();
  await context.close();
}, timeout);

test('ended: nobody restores a workspace whose recovery is over', async () => {
  const { page } = await signedIn(admin, otherTenant);
  await page.getByRole('heading', { name: /^Recovery window ended for / }).waitFor();
  await page.getByText('Final checks are underway.').waitFor();
  expect(await page.getByRole('button').count()).toBe(0);
  await capture(page, 'deletion-ended');
  await page.context().close();
}, timeout);

/** The billed workspace's Usage page for its administrator, and the notice titled `title` on it. */
async function recovering(title: RegExp): Promise<{ page: Page; subscription: Locator; notice: Locator }> {
  const { page } = await signedIn(admin, billedTenant);
  await page.goto(usagePage(billedTenant));
  const subscription = region(page, 'Subscription');
  const notice = subscription.getByRole('alert').filter({ hasText: title });
  await notice.waitFor();
  return { page, subscription, notice };
}

test('recovery due: a failed renewal says what is owed by when, and an unavailable portal changes nothing', async () => {
  const due = /^Payment failed · resolve before \d{4}-\d\d-\d\d \d\d:\d\d UTC/;
  const { page, subscription, notice } = await recovering(due);
  await notice.getByText(/^The \$\d+\.\d\d invoice remains unpaid\. Normal access and metered billing continue until then\.$/).waitFor();
  await region(page, 'Accepted ingress').waitFor();
  await nothingIsClipped(page);
  await capture(page, 'due');
  await pressWithKeyboard(page, notice.getByRole('button', { name: 'Resolve payment' }), 'Enter');
  await subscription.getByText('Billing portal unavailable').waitFor();
  expect(new URL(page.url()).pathname).toBe(`/t/${billedTenant}/settings/usage`);
  expect(await notice.textContent()).toMatch(due);
  await nothingIsClipped(page);
  await capture(page, 'portal-unavailable');
  await page.context().close();
}, timeout);

test('recovery restricted: coming back from the portal proves nothing and a confirmed payment restores access', async () => {
  const { page, subscription, notice } = await recovering(/^Workspace restricted · payment overdue/);
  await region(page, 'Accepted ingress').waitFor();
  await nothingIsClipped(page);
  await capture(page, 'restricted');
  const portal = page.getByRole('heading', { name: 'Simulated billing portal' });
  await notice.getByRole('button', { name: 'Resolve payment' }).click();
  await portal.waitFor();
  await page.getByRole('link', { name: 'Return to Wyrd' }).click();
  await subscription.getByText('Verifying payment').waitFor();
  await subscription.getByRole('button', { name: 'Check status' }).click();
  await notice.waitFor();
  await nothingIsClipped(page);
  await capture(page, 'verifying');

  const renews = fact(subscription, 'Dates').locator('time').last();
  const before = await renews.getAttribute('datetime');
  await notice.getByRole('button', { name: 'Resolve payment' }).click();
  await portal.waitFor();
  await page.getByRole('button', { name: 'Pay outstanding invoices' }).click();
  await subscription.getByText('Payment confirmed · access restored').waitFor();
  expect(await notice.count()).toBe(0);
  expect(await subscription.getByText('Verifying payment').count()).toBe(0);
  expect(await renews.getAttribute('datetime')).toBe(before);
  await nothingIsClipped(page);
  await capture(page, 'recovered');
  await page.context().close();
}, timeout);

test('recovery closed: an administrator still reads usage and can only start a new subscription', async () => {
  const { page, subscription, notice } = await recovering(/^Subscription closed/);
  await notice.getByText(/Resuming service requires a new subscription\.$/).waitFor();
  await notice.getByRole('button', { name: 'Review outstanding invoice' }).waitFor();
  await region(page, 'Accepted ingress').waitFor();
  expect(await subscription.getByText('Current plan').count()).toBe(0);
  await subscription.getByRole('button', { name: 'Choose Individual' }).click();
  const preview = subscription.getByRole('region', { name: 'Change to Individual' });
  await preview.getByRole('button', { name: 'Continue to payment' }).waitFor();
  await preview.getByRole('button', { name: 'Close preview' }).click();
  await nothingIsClipped(page);
  await capture(page, 'closed');
  await page.context().close();
}, timeout);

test('recovery review: an ended recovery offers nothing and says nothing was erased', async () => {
  const { page, subscription, notice } = await recovering(/^Recovery period ended/);
  await notice.getByText(/It has not been automatically erased\.$/).waitFor();
  expect(await subscription.getByRole('button').count()).toBe(0);
  expect(await subscription.getByRole('alert').count(), 'nothing else is asked of anyone').toBe(1);
  expect(await page.getByText('Usage is unavailable').count(), 'the notice already says why').toBe(0);
  await nothingIsClipped(page);
  await capture(page, 'review');
  await page.context().close();
}, timeout);

test('recovery referral: the operator sees which workspace awaits review and since when', async () => {
  const context = await chrome.newContext(browserContext);
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  page.on('pageerror', (error) => uncaught.push(String(error)));
  await page.goto(`${origin}/platform/ui/login`);
  await submitPasswordLogin(page, operator.username, operator.password);
  await page.getByRole('navigation', { name: 'Platform' }).getByRole('link', { name: 'Workspaces' }).click();
  await page.getByLabel('Search workspaces').fill(billedTenant);
  await page.getByText('1 shown').waitFor();
  await page.getByRole('button', { name: /^Inspect / }).click();
  await page.getByRole('link', { name: 'Resource limits' }).click();
  const referral = region(page, 'Unpaid renewal');
  await referral.getByRole('heading', { name: /^Unpaid renewal · / }).waitFor();
  await referral.getByText('Self-service recovery ended. Nothing was erased.').waitFor();
  const day = async (label: string) => Date.parse((await fact(referral, label).textContent())!.replace(' UTC', 'Z').replace(' ', 'T'));
  const due = await day('Due');
  for (const [label, days] of [['Restricted', 14], ['Closed', 30], ['Operator review', 90]] as const) {
    expect(await day(label), label).toBe(due + days * 86_400_000);
  }
  await nothingIsClipped(page);
  await capture(page, 'referral');
  await context.close();
}, timeout);

test('unavailable: unreadable accounting is a problem, never zero', async () => {
  const { page, recorder } = await signedIn(reader);
  await page.goto(usagePage(tenant));
  await showsOnly(page, 'Usage is unavailable', 'You can’t read usage');
  // The first attempt and its two retries, then nothing more.
  await settledReads(recorder, 3, { cold: true });
  await capture(page, 'unavailable');
  await page.context().close();
}, timeout);
