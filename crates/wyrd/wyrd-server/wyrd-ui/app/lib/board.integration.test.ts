/**
 * The Verify and Observe boards in a real Chromium, through a production BFF
 * (`node build`) in front of a real Wyrd server. `identity_ui_e2e.rs::board_ui_journey`
 * seeds two workspaces whose filters match and whose records differ:
 * `board-a` with 70 logs and executions, more than one page, and `board-b`
 * with 3. This file starts the BFF behind a recording proxy to that server,
 * so each scenario counts the browser's requests to the BFF and the BFF's
 * requests upstream; a scenario holds a browser request with `page.route`
 * when it needs that reply late.
 */
import { spawn } from 'node:child_process';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer, request as forward, type OutgoingHttpHeaders } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { chromium, type Browser, type BrowserContext, type Page, type Request, type Route } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { pullHref } from '$lib/repositories-host';
import { LIVE_MS } from './board';
import { browserContext, kind, launch, userAgent, type Bff, type RecordingProxy, type Upstream } from './board-test-support';

type Tenant = { key: string; service: string; verifier: string; records: number; adminKey: string; prompt: string; dashboard: string };
type Fixture = { origin: string; server: string; seededAt: string; humanPassword: string; pullHeads: [string, string]; tenants: [Tenant, Tenant] };

const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
const [A, B] = fixture?.tenants ?? [];

/** `tenant`'s product route `path`, under the server's tenant mount. */
const v1 = (tenant: Tenant, path: string) => `/v1/tenants/${tenant.key}${path}`;

/** Whether upstream `path` is a query under any tenant's mount. */
const isQuery = (path: string) => /^\/v1\/tenants\/[^/]+\/query(?:[/?]|$)/.test(path);
const timeout = 120_000;

/** Poll `read` until its assertion passes, for longer than a navigation that discovers routes first takes. */
const eventually = <T>(read: () => T | Promise<T>, options?: { timeout?: number }) => expect.poll(read, { timeout: 15_000, interval: 100, ...options });

let proxy: RecordingProxy;
let bff: Bff;
let chrome: Browser;

beforeAll(async () => {
  ({ proxy, bff, chrome } = await launch({ server: fixture.server, origin: fixture.origin }));
}, timeout);

afterAll(async () => {
  await chrome?.close();
  bff?.stop();
  proxy?.server.close();
});

/** A signed-in page, its BFF data and support requests, and the requests a scenario holds. */
type Board = { context: BrowserContext; page: Page; requests: string[]; held: Set<Request>; idle: () => Promise<void>; forget: (request: Request) => void };

const adminUsers = new Map<string, Promise<string>>();

/** Create and cache one local admin User per tenant via its headless admin API key, for browser password sign-in. */
function adminHuman(tenant: Tenant): Promise<string> {
  let existing = adminUsers.get(tenant.key);
  if (!existing) {
    const username = `${tenant.service}-admin-ui-${crypto.randomUUID().slice(0, 8)}`;
    existing = api(tenant, 'POST', '/principals/users', {
      username,
      password: fixture.humanPassword,
      assignments: [{ role: 'admin', scope: 'all' }],
    }).then(({ status, body }) => {
      expect(status, JSON.stringify(body)).toBeLessThan(300);
      return username;
    });
    adminUsers.set(tenant.key, existing);
  }
  return existing;
}

/**
 * A page signed in to both workspaces as local human admins, recording every
 * BFF data or support request. `idle` resolves once no request but a held
 * one (or route discovery's) has been in flight for half a second.
 */
async function signedIn(): Promise<Board> {
  const context = await chrome.newContext(browserContext);
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  for (const tenant of [B, A]) {
    const username = await adminHuman(tenant);
    await page.goto(`${fixture.origin}/t/${tenant.key}/login`, { waitUntil: 'networkidle' });
    await page.getByLabel('Username').fill(username);
    await page.getByLabel('Password').fill(fixture.humanPassword);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await page.waitForURL(`${fixture.origin}/t/${tenant.key}`);
  }
  const requests: string[] = [];
  const held = new Set<Request>();
  const flying = new Set<Request>();
  let last = Date.now();
  context.on('request', (request) => {
    // A new document abandons its frame's requests, which Chromium may never report ended; none can change the new document.
    if (request.isNavigationRequest()) for (const each of flying) if (each.frame() === request.frame()) flying.delete(each);
    // Route discovery's manifest fetch and a static asset (a font Chromium stops wanting) may never report their end; neither reads data.
    const { pathname } = new URL(request.url());
    if (!pathname.startsWith('/__manifest') && !pathname.startsWith('/assets/')) flying.add(request);
    last = Date.now();
    const url = new URL(request.url());
    if (url.origin === fixture.origin && (url.pathname.endsWith('.data') || url.pathname.endsWith('/support'))) requests.push(url.pathname + url.search);
  });
  const done = (request: Request) => {
    flying.delete(request);
    last = Date.now();
  };
  context.on('requestfinished', done);
  context.on('requestfailed', done);
  const idle = () =>
    expect
      .poll(() => (Date.now() - last >= 500 ? [...flying].filter((request) => !held.has(request)).map((request) => request.url()) : ['busy']), { timeout: 15_000, interval: 100 })
      .toEqual([])
      .then(() => undefined);
  return { context, page, requests, held, idle, forget: (request) => void flying.delete(request) };
}

/** The upstream queries, by `kind`, since `mark`. */
const queriesSince = (mark: number) => proxy.seen.slice(mark).filter((entry) => isQuery(entry.path)).map(kind);

/**
 * Run `act`, wait for `until` to pass and then for the page to be idle, and
 * return the browser's BFF requests (route data and support) and the
 * upstream queries it caused.
 */
async function step({ requests, idle }: Board, act: () => Promise<unknown>, until: () => Promise<unknown>) {
  const mark = proxy.seen.length;
  requests.length = 0;
  await act();
  await until();
  await idle();
  return { browser: [...requests], upstream: queriesSince(mark) };
}

/** A browser request whose replies `page` holds until each is released, in any order. */
async function holding({ page, held: all, forget }: Board, pattern: RegExp) {
  const held: Route[] = [];
  const matches = (url: URL) => pattern.test(url.pathname + url.search);
  await page.route(
    matches,
    (route) => {
      all.add(route.request());
      held.push(route);
    },
  );
  return {
    held,
    /** Release the `index`th held request; a request the page already abandoned is let go. */
    release: (index: number) => {
      const request = held[index].request();
      all.delete(request);
      return held[index].continue().catch(() => forget(request));
    },
    /** Answer the `index`th held request with the BFF's refusal, a 403 problem; a request the page already abandoned is let go. */
    refuse: (index: number) => {
      const request = held[index].request();
      all.delete(request);
      return held[index]
        .fulfill({ status: 403, contentType: 'application/problem+json', body: JSON.stringify({ code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Superseded refusal', status: 403, detail: 'a superseded read was refused' }) })
        .catch(() => forget(request));
    },
    stop: () => page.unroute(matches),
  };
}

/** Add `to` as a new entry of the loaded document's history and move to it, as Forward does: the app follows it without loading a document. */
const route = (page: Page, to: string) =>
  page.evaluate((path) => {
    history.pushState(null, '', path);
    dispatchEvent(new PopStateEvent('popstate', { state: null }));
  }, to);

/** The record IDs (`<service>-NNN`) the main region shows, in order. */
async function shownIds(page: Page, service: string): Promise<string[]> {
  return (await page.locator('main').innerText()).match(new RegExp(`\\b${service}-\\d{3}\\b`, 'g')) ?? [];
}

/** The text of the facet rail's values. */
const railText = (page: Page) => page.getByText('Click a value to add it to WHERE').locator('..').innerText().catch(() => '');

/** The indices of the seeded logs of `tenant` inside `[from, to)`. */
function seededAt(tenant: Tenant, from: string, to: string): number[] {
  const now = BigInt(fixture.seededAt);
  const [lo, hi] = [BigInt(Date.parse(from)) * 1_000_000n, BigInt(Date.parse(to)) * 1_000_000n];
  return Array.from({ length: tenant.records }, (_, index) => index).filter((index) => {
    const at = now - 30_000_000_000n * BigInt(index + 1);
    return at >= lo && at < hi;
  });
}

/** How many seeded logs of `tenant` fall inside `[from, to)`. */
const seededIn = (tenant: Tenant, from: string, to: string) => seededAt(tenant, from, to).length;

/** Drag across the board's first chart from `start` to `end`, fractions of its width. */
async function drag(page: Page, start: number, end: number) {
  const box = (await page.locator('main canvas').first().boundingBox())!;
  const y = box.y + box.height / 2;
  await page.mouse.move(box.x + box.width * start, y);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width * ((start + end) / 2), y, { steps: 5 });
  await page.mouse.move(box.x + box.width * end, y, { steps: 5 });
  await page.mouse.up();
}

/** Load `path` as a new document and wait until it is hydrated and its board reads have settled. */
async function open({ page, idle }: Board, path: string) {
  await page.goto(`${fixture.origin}${path}`, { waitUntil: 'load' });
  await idle();
}

const logs = (tenant: Tenant, search = '') => `/t/${tenant.key}/observe?signal=logs${search}`;
const verify = (tenant: Tenant, search = '') => `/t/${tenant.key}/verify${search}`;

test('17: with equal bounds and selections, a same-document workspace change shows only the destination, holding its support and dropping the older replies', async () => {
  const board = await signedIn();
  const { page, context } = board;
  // One absolute window over every seeded record of both workspaces, so the workspace is the only input that differs.
  const seeded = Number(BigInt(fixture.seededAt) / 1_000_000n);
  const bounds = `&from=${new Date(seeded - 3_600_000).toISOString()}&to=${new Date(seeded + 60_000).toISOString()}`;
  const pathless = (href: string) => href.replace(/^.*\/t\/[^/]+\//, '');
  try {
    // Each board settles A with its support and facets, opens two more facets whose reads are held, and moves to B
    // in the same document with the same URL beside the workspace. The list names each workspace's own records;
    // only support counts them and names a Verifier.
    for (const [path, first, more, own, reading, source, destination] of [
      [logs, 'severity_text,service_name', 'severity_text,service_name,event_name,exception_type', 'beta-0', 'Reading timeline', ['alpha 70', 'ERROR 35', 'INFO 35'], ['beta 3', 'WARN 2', 'ERROR 1', 'not set 3']],
      [verify, 'verifier_card_uid', 'verifier_card_uid,subject_name,service_name', 'beta-prompt', 'Reading timelines', ['alpha-verifier@1.0.0 70'], ['beta-verifier@1.0.0 3', 'beta-prompt 3', 'not set 3']],
    ] as const) {
      const at = (tenant: Tenant, facets: string) => path(tenant, `${path === logs ? '&' : '?'}facets=${facets}${bounds}`);
      await open(board, at(A, first));
      await eventually(() => facetCounts(page)).toEqual(expect.arrayContaining([...source]));
      expect(await page.locator('main').innerText()).toContain('alpha-');

      // A reads its two new facets; both are held, to answer after A is gone.
      const support = await holding(board, /\/support\?/);
      await route(page, at(A, more));
      await eventually(() => support.held.length).toBe(2);
      const fromA = support.held.map((each) => each.request().url());
      expect(fromA.every((href) => href.includes(`/t/${A.key}/`))).toBe(true);

      // B with the same bounds and facets: its list commits while its support and facets are still held.
      await route(page, at(B, more));
      await eventually(() => page.locator('main').innerText()).toContain(own);
      await eventually(() => support.held.length).toBeGreaterThan(2);
      const toB = support.held.slice(2).map((each) => each.request().url());
      expect(toB.every((href) => href.includes(`/t/${B.key}/`))).toBe(true);
      // B starts its own reads although every input but the workspace equals A's.
      for (const href of fromA) expect(toB.map(pathless)).toContain(pathless(href));
      expect(await page.getByRole('status').filter({ hasText: reading }).count()).toBe(1);
      expect(await facetCounts(page)).toEqual([]);
      expect(await page.locator('main').innerText()).not.toContain('alpha');

      // A's late replies, one a success and one a refusal, never become B's answer or B's error.
      await support.release(0);
      await support.refuse(1);
      await board.idle();
      expect(await facetCounts(page)).toEqual([]);
      expect(await page.getByRole('alert').count()).toBe(0);
      expect(await page.locator('main').innerText()).not.toContain('alpha');

      // B's own replies settle it.
      await support.stop();
      for (let index = 2; index < support.held.length; index += 1) await support.release(index);
      await eventually(() => facetCounts(page)).toEqual(expect.arrayContaining([...destination]));
      expect(await page.locator('main').innerText()).not.toContain('alpha');

      // Back shows A's own answers again, and Forward B's.
      await page.goBack();
      await eventually(() => facetCounts(page)).toEqual(expect.arrayContaining([...source]));
      expect((await facetCounts(page)).join('\n')).not.toContain('beta');
      await page.goForward();
      await eventually(() => facetCounts(page)).toEqual(expect.arrayContaining([...destination]));
      expect(await page.locator('main').innerText()).not.toContain('alpha');
    }
  } finally {
    await context.close();
  }
}, timeout);

test('07: drag and reset show only the resulting window, whatever order support replies in', async () => {
  const board = await signedIn();
  const { page, context } = board;
  try {
    // Logs facets start closed; Service is opened in the URL so the rail counts the hour.
    await open(board, logs(A, '&facets=severity_text,service_name'));
    await eventually(() => railText(page)).toContain('70');
    const support = await holding(board, /\/observe\/support\?/);
    // Drag across the newest part of the hour, then reset, holding every support read.
    await drag(page, 0.75, 0.95);
    await eventually(() => new URL(page.url()).searchParams.get('from')).not.toBeNull();
    const zoomed = new URL(page.url()).searchParams;
    const inside = seededIn(A, zoomed.get('from')!, zoomed.get('to')!);
    expect(inside).toBeGreaterThan(0);
    expect(inside).toBeLessThan(A.records);
    await eventually(() => shownIds(page, A.service).then((ids) => ids.length)).toBe(Math.min(inside, 50));
    // While waiting, the old window's totals and counts are gone.
    expect(await railText(page)).not.toContain('70');
    const zoomReads = support.held.length;
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await eventually(() => new URL(page.url()).searchParams.get('from')).toBeNull();
    await eventually(() => support.held.length).toBeGreaterThan(zoomReads);
    // The reset window's replies first, then the superseded zoom's, late.
    for (let index = zoomReads; index < support.held.length; index += 1) await support.release(index);
    await eventually(() => railText(page)).toContain('70');
    for (let index = 0; index < zoomReads; index += 1) await support.release(index);
    await board.idle();
    expect(await railText(page)).toContain('70');
    expect(await railText(page)).not.toMatch(new RegExp(`alpha\\s+${inside}\\b`));
    await support.stop();
    expect((await shownIds(page, A.service)).slice(0, 2)).toEqual(['alpha-000', 'alpha-001']);

    // Verify: a window before every execution shows none, and its replies never show the whole hour's.
    await open(board, verify(A));
    await eventually(() => page.locator('main').innerText()).toContain('70 in range');
    const verifySupport = await holding(board, /\/verify\/support\?/);
    await drag(page, 0.05, 0.3);
    await eventually(() => new URL(page.url()).searchParams.get('from')).not.toBeNull();
    await eventually(() => page.locator('main').innerText()).not.toContain('alpha-verifier');
    expect(await page.locator('main').innerText()).not.toContain('70 in range');
    const before = verifySupport.held.length;
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await eventually(() => verifySupport.held.length).toBeGreaterThan(before);
    for (let index = before; index < verifySupport.held.length; index += 1) await verifySupport.release(index);
    await eventually(() => page.locator('main').innerText()).toContain('70 in range');
    for (let index = 0; index < before; index += 1) await verifySupport.release(index);
    await board.idle();
    expect(await page.locator('main').innerText()).toContain('70 in range');
    await verifySupport.stop();
  } finally {
    await context.close();
  }
}, timeout);

const traces = (tenant: Tenant, search = '') => `/t/${tenant.key}/observe?signal=traces${search}`;

/** What the Traces overview shows: the `Spans / min` headline, its traces detail, and the time axis under its charts. */
async function overview(page: Page) {
  const text = await page.getByRole('region', { name: 'Overview' }).innerText();
  const [, headline, detail] = /Spans \/ min\s+(\S+)\s+(≈\S+ traces)/i.exec(text) ?? [];
  return { headline, detail, ticks: (text.match(/\b\d\d:\d\d\b/g) ?? []).slice(0, 4) };
}

/** Each facet value the rail counts, as `value count`. */
const facetCounts = (page: Page) =>
  page.locator('nav[aria-label^="Filter "] li > button').evaluateAll((buttons) => buttons.map((button) => [...button.children].map((each) => each.textContent).join(' ')));

/** The axis labels a chart over `[from, to)` shows: four evenly spaced UTC `HH:MM`. */
const ticksOver = (from: string, to: string) => [0, 1, 2, 3].map((i) => new Date(Date.parse(from) + (i / 3) * (Date.parse(to) - Date.parse(from))).toISOString().slice(11, 16));

/** The rate `Spans / min` shows for `spans` over `minutes`, as the page formats it. */
const perMinute = (spans: number, minutes: number) => new Intl.NumberFormat('en-US', { maximumFractionDigits: 3 }).format(spans / minutes);

test('07 traces: Spans / min, totals, timeline and facets follow the brushed and reset window, whatever order support replies in', async () => {
  const board = await signedIn();
  const { page, context } = board;
  try {
    // The whole hour: every seeded span, at 70 per 60 minutes; Status counts each trace once.
    await open(board, traces(A, '&facets=status_code'));
    await eventually(() => overview(page).then((each) => each.headline)).toBe(perMinute(A.records, 60));
    expect((await overview(page)).detail).toBe(`≈${A.records} traces`);
    const hour = (await overview(page)).ticks;
    const span = (ticks: string[]) => (Date.parse(`1970-01-01T${ticks[3]}Z`) - Date.parse(`1970-01-01T${ticks[0]}Z`) + 86_400_000) % 86_400_000;
    expect(span(hour)).toBe(3_600_000);
    await eventually(() => facetCounts(page).then((counts) => counts.sort())).toEqual(['error ≈35', 'ok ≈35']);
    expect((await shownIds(page, A.service)).length).toBe(50);

    // Brush the newest part of the hour with its support held: the narrowed list commits, the hour's answers are gone.
    const support = await holding(board, /\/observe\/support\?/);
    await drag(page, 0.75, 0.95);
    await eventually(() => new URL(page.url()).searchParams.get('from')).not.toBeNull();
    const zoomed = new URL(page.url()).searchParams;
    const [from, to] = [zoomed.get('from')!, zoomed.get('to')!];
    const inside = seededAt(A, from, to);
    expect(inside.length).toBeGreaterThan(0);
    expect(inside.length).toBeLessThan(A.records);
    await eventually(() => shownIds(page, A.service)).toEqual(inside.map((index) => `${A.service}-${String(index).padStart(3, '0')}`));
    await eventually(() => support.held.length).toBeGreaterThanOrEqual(2);
    expect(await page.getByRole('status').filter({ hasText: 'Reading overview' }).count()).toBe(1);
    expect(await page.getByRole('region', { name: 'Overview' }).count()).toBe(0);
    expect(await page.locator('main').innerText()).not.toMatch(/≈70 traces|≈35/);
    expect(await facetCounts(page)).toEqual([]);

    // Its own support settles: the rate is its spans over its own minutes, its totals, axis and Status counts are its own.
    const zoomReads = support.held.length;
    for (let index = 0; index < zoomReads; index += 1) await support.release(index);
    const minutes = (Date.parse(to) - Date.parse(from)) / 60_000;
    await eventually(() => overview(page)).toEqual({ headline: perMinute(inside.length, minutes), detail: `≈${inside.length} traces`, ticks: ticksOver(from, to) });
    const errors = inside.filter((index) => index % 2 === 1).length;
    await eventually(() => facetCounts(page).then((counts) => counts.sort())).toEqual([`error ≈${errors}`, `ok ≈${inside.length - errors}`].filter((entry) => !entry.endsWith('≈0')));
    expect(await page.locator('main').innerText()).toContain(`≈${inside.length} traces`);

    // Brush again inside it, then reset with that brush's support still pending; the reset's replies come first,
    // then the superseded brush's, one as a success and one as a refusal.
    await drag(page, 0.2, 0.8);
    await eventually(() => new URL(page.url()).searchParams.get('from')).not.toBe(from);
    await eventually(() => support.held.length).toBeGreaterThanOrEqual(zoomReads + 2);
    const superseded = support.held.length;
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await eventually(() => new URL(page.url()).searchParams.get('from')).toBeNull();
    await eventually(() => support.held.length).toBeGreaterThanOrEqual(superseded + 2);
    for (let index = superseded; index < support.held.length; index += 1) await support.release(index);
    await eventually(() => overview(page).then((each) => each.headline)).toBe(perMinute(A.records, 60));
    await support.release(zoomReads);
    for (let index = zoomReads + 1; index < superseded; index += 1) await support.refuse(index);
    await board.idle();
    await support.stop();
    const restored = await overview(page);
    expect([restored.headline, restored.detail, span(restored.ticks)]).toEqual([perMinute(A.records, 60), `≈${A.records} traces`, 3_600_000]);
    expect((await facetCounts(page)).sort()).toEqual(['error ≈35', 'ok ≈35']);
    expect(await page.getByRole('alert').count()).toBe(0);
    expect((await shownIds(page, A.service)).slice(0, 2)).toEqual(['alpha-000', 'alpha-001']);
  } finally {
    await context.close();
  }
}, timeout);

test('08: facets follow the URL through paging, close, Back and Forward at two sizes, and Logs keeps an explicit empty choice', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const facet = (name: string) => page.getByRole('button', { name: new RegExp(`^[+−] ${name}$`, 'i') });
  const expanded = (name: string, open: boolean) => () => eventually(() => facet(name).getAttribute('aria-expanded')).toBe(String(open));
  const firstId = (id: string) => () => eventually(() => shownIds(page, id.split('-')[0]).then((ids) => ids[0])).toBe(id);
  try {
    const budgets: unknown[] = [];
    for (const tenant of [A, B]) {
      await open(board, logs(tenant));
      const opened = await step(board, () => facet('event_name').click(), expanded('event_name', true));
      expect(opened.browser).toEqual([expect.stringMatching(/\/observe\/support\?.*facet=event_name/)]);
      expect(opened.upstream).toEqual(['facet:event_name']);
      const closedHere = await step(board, () => facet('event_name').click(), expanded('event_name', false));
      expect(closedHere).toEqual({ browser: [], upstream: [] });
      budgets.push({ opened: opened.upstream, closed: closedHere.upstream });
    }
    // The same budgets at 70 records and at 3.
    expect(budgets[0]).toEqual(budgets[1]);

    // Open, page, close; then Back and Forward restore each entry's facet and its counts.
    await open(board, logs(A));
    await step(board, () => facet('event_name').click(), expanded('event_name', true));
    const paged = await step(board, () => page.getByRole('button', { name: 'Older ›' }).click(), firstId('alpha-050'));
    expect(paged.browser).toEqual([expect.stringMatching(/\/observe\.data\?/)]);
    expect(paged.upstream).toEqual(['list']);
    expect(await railText(page)).toContain('EVENT_NAME');
    expect(await step(board, () => facet('event_name').click(), expanded('event_name', false))).toEqual({ browser: [], upstream: [] });
    expect(await railText(page)).not.toContain('EVENT_NAME');
    const back = await step(board, () => page.goBack(), firstId('alpha-000'));
    expect(await facet('event_name').getAttribute('aria-expanded')).toBe('true');
    expect(back.upstream.sort()).toEqual(['facet:event_name', 'list']);
    expect(await railText(page)).toContain('EVENT_NAME');
    const forward = await step(board, () => page.goForward(), firstId('alpha-050'));
    expect(await facet('event_name').getAttribute('aria-expanded')).toBe('false');
    expect(forward.upstream).toEqual(['list']);
    expect(await railText(page)).not.toContain('EVENT_NAME');

    // Logs: closing both opened facets is an explicit empty choice that paging, sorting and the inspector keep.
    await open(board, logs(A, '&facets=severity_text,service_name'));
    for (const name of ['severity', 'service']) expect(await step(board, () => facet(name).click(), expanded(name, false))).toEqual({ browser: [], upstream: [] });
    const empty = () => new URL(page.url()).searchParams.get('facets');
    expect(empty()).toBe('');
    expect(await railText(page)).toBe('');
    const olderLogs = await step(board, () => page.getByRole('button', { name: 'Older ›' }).click(), firstId('alpha-050'));
    expect(empty()).toBe('');
    expect(olderLogs.upstream).toEqual(['list']);
    // Logs offers no sort control, so the oldest-first order is entered in the URL; the builders keep it.
    const ascending = new URL(page.url());
    ascending.searchParams.set('sort', 'time_unix_nano:asc');
    ascending.searchParams.delete('after');
    const sorted = await step(board, () => route(page, ascending.pathname + ascending.search), firstId('alpha-069'));
    expect(empty()).toBe('');
    expect(sorted.upstream).toEqual(['list']);
    await page.getByText('alpha-069').click();
    await eventually(() => new URL(page.url()).searchParams.get('log')).not.toBeNull();
    expect(empty()).toBe('');
    await page.getByRole('button', { name: 'Close log record' }).click();
    await eventually(() => new URL(page.url()).searchParams.get('log')).toBeNull();
    expect(empty()).toBe('');
    expect(new URL(page.url()).searchParams.get('sort')).toBe('time_unix_nano:asc');
    expect(await railText(page)).toBe('');
    expect((await shownIds(page, 'alpha'))[0]).toBe('alpha-069');

    // Verify keeps its default facets and reads an extra one once.
    await open(board, verify(A));
    await eventually(() => railText(page)).toContain('completed');
    const verifier = await step(board, () => facet('verifier').click(), expanded('verifier', true));
    expect(verifier.browser).toEqual([expect.stringMatching(/\/verify\/support\?.*facets=verifier_card_uid/)]);
    expect(verifier.upstream).toEqual(['facet:verifier_card_uid']);
    await eventually(() => railText(page)).toContain('alpha-verifier');
    expect(await step(board, () => facet('verifier').click(), expanded('verifier', false))).toEqual({ browser: [], upstream: [] });
    expect(await railText(page)).not.toContain('alpha-verifier');
    expect(await railText(page)).toContain('completed');
  } finally {
    await context.close();
  }
}, timeout);

/** The Verify list's shown executions, in order, each named by the exact time its row shows. */
const executionTimes = (page: Page) => page.locator('main tbody tr > td:first-child span[title]').evaluateAll((spans) => spans.map((span) => span.getAttribute('title') ?? ''));

/** Send `method` `path` to the BFF as a client at `origin` would, with `context`'s cookies, and read the answer's status and text. */
async function send(context: BrowserContext, method: string, origin: string, path: string, body?: string) {
  const cookie = (await context.cookies(fixture.origin)).map(({ name, value }) => `${name}=${value}`).join('; ');
  const headers: OutgoingHttpHeaders = { host: new URL(fixture.origin).host, origin, cookie, ...(body === undefined ? {} : { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) }) };
  return new Promise<{ status: number; text: string }>((resolve, reject) => {
    const sent = forward(`${bff.url}${path}`, { method, headers }, (reply) => {
      const chunks: Buffer[] = [];
      reply.on('data', (chunk: Buffer) => chunks.push(chunk));
      reply.on('end', () => resolve({ status: reply.statusCode ?? 0, text: Buffer.concat(chunks).toString() }));
    });
    sent.on('error', reject);
    sent.end(body);
  });
}

/** POST JSON `body` to the BFF at `path` from `origin` and read the answer's status and problem code. */
async function postAs(context: BrowserContext, origin: string, path: string, body: string) {
  const { status, text } = await send(context, 'POST', origin, path, body);
  return { status, body: JSON.parse(text || '{}') as { code?: string } };
}

/** The BFF's upstream calls since `mark`, as `METHOD path`. */
const calls = (mark: number) => proxy.seen.slice(mark).map((entry) => `${entry.method} ${entry.path}`);

test('03: the execution resource refuses a cancel from another origin before reading the session, and a same-origin cancel reaches its execution once', async () => {
  const board = await signedIn();
  const { page, context } = board;
  try {
    await open(board, verify(A));
    await page.locator('main tbody tr').first().locator('td').first().click();
    await eventually(() => new URL(page.url()).pathname).toMatch(new RegExp(`^/t/${A.key}/verify/executions/[^/]+$`));
    const execution = new URL(page.url()).pathname.split('/').pop();
    const path = `/t/${A.key}/verify/executions/${execution}/cancel`;

    let mark = proxy.seen.length;
    const refused = await postAs(context, 'https://elsewhere.example', path, '{}');
    expect(refused.status).toBe(403);
    expect(refused.body.code).toBe('WYRD_AUTH_403_ORIGIN_REFUSED');
    expect(calls(mark)).toEqual([]);

    mark = proxy.seen.length;
    const allowed = await postAs(context, fixture.origin, path, '{}');
    expect(allowed.body.code).not.toBe('WYRD_AUTH_403_ORIGIN_REFUSED');
    expect(calls(mark)).toEqual([`GET /auth/browser/session?tenant=${A.key}`, `POST ${v1(A, `/verification/executions/${execution}/cancel`)}`]);
  } finally {
    await context.close();
  }
}, timeout);

/** A browser context signed in to `A` as its local User by password and to `B` as its local admin User by password. */
async function humanInA() {
  const context = await chrome.newContext(browserContext);
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  await page.goto(`${fixture.origin}/t/${A.key}/login`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(`${A.service}-human`);
  await page.getByLabel('Password').fill(fixture.humanPassword);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(`${fixture.origin}/t/${A.key}`);
  const adminB = await adminHuman(B);
  await page.goto(`${fixture.origin}/t/${B.key}/login`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(adminB);
  await page.getByLabel('Password').fill(fixture.humanPassword);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(`${fixture.origin}/t/${B.key}`);
  return { context, page };
}

/** Load `path` as a whole document and return its HTML and the upstream calls its loaders made. */
async function documentOf(context: BrowserContext, path: string) {
  const mark = proxy.seen.length;
  const { status, text } = await send(context, 'GET', fixture.origin, path);
  expect(status).toBe(200);
  return { html: text, upstream: calls(mark) };
}

/** How many of `upstream` are exactly `call`. */
const count = (upstream: readonly string[], call: string) => upstream.filter((each) => each === call).length;

test('05: Home and Account documents read the selected session and the profile once, Account enumerates sessions apart, and the shell names a human or its API key', async () => {
  const { context } = await humanInA();
  const selected = (tenant: Tenant) => `GET /auth/browser/session?tenant=${tenant.key}`;
  try {
    for (const path of [`/t/${A.key}`, `/t/${A.key}/settings/account`]) {
      const { html, upstream } = await documentOf(context, path);
      expect(count(upstream, selected(A)), `${path}: ${upstream.join(', ')}`).toBe(1);
      expect(count(upstream, `GET ${v1(A, '/principals/me')}`), `${path}: ${upstream.join(', ')}`).toBe(1);
      expect(html).toContain(`${A.service}-human`);
      // Only Account enumerates every live session, through its own read.
      expect(count(upstream, 'GET /auth/browser/session'), path).toBe(path.endsWith('/account') ? 1 : 0);
      if (path.endsWith('/account')) expect(html).toContain(B.key);
    }
    // The local human admin in B shows as its username.
    const adminB = await adminHuman(B);
    const { html, upstream } = await documentOf(context, `/t/${B.key}`);
    expect(count(upstream, selected(B))).toBe(1);
    expect(count(upstream, `GET ${v1(B, '/principals/me')}`)).toBe(1);
    expect(html).toContain(`aria-label="Signed in as ${adminB}"`);
  } finally {
    await context.close();
  }
}, timeout);

/** An access token for `tenant`'s admin API key, from the server's token exchange. */
async function adminToken(tenant: Tenant): Promise<string> {
  const response = await fetch(`${fixture.server}/auth/token`, {
    method: 'POST',
    body: new URLSearchParams({ grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange', subject_token: tenant.adminKey, subject_token_type: 'urn:wyrd:oauth:token-type:api_key' }),
  });
  return ((await response.json()) as { access_token: string }).access_token;
}

test('05: the next request after an authority change reflects the current authority', async () => {
  const { context } = await humanInA();
  const people = `/t/${A.key}/settings/people`;
  try {
    // A viewer may not list the workspace's people.
    expect((await documentOf(context, people)).html).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    const token = await adminToken(A);
    const auth = { 'x-wyrd-access-token': `Bearer ${token}` };
    const listed = (await (await fetch(`${fixture.server}${v1(A, '/principals?limit=50')}`, { headers: auth })).json()) as { principals: { principal_id: string; name?: string | null }[] };
    const human = listed.principals.find((principal) => principal.name === `${A.service}-human`);
    expect(human, JSON.stringify(listed)).toBeTruthy();
    const granted = await fetch(`${fixture.server}${v1(A, '/access/bindings')}`, {
      method: 'POST',
      headers: { ...auth, 'content-type': 'application/json', 'idempotency-key': crypto.randomUUID() },
      body: JSON.stringify({ subject: { principal: { id: human!.principal_id, kind: 'user' } }, role: 'admin', scope: 'all' }),
    });
    expect(granted.status).toBeLessThan(300);
    // The same session's next request may.
    const after = await documentOf(context, people);
    expect(after.html).not.toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(after.html).toContain(`${A.service}-human`);
  } finally {
    await context.close();
  }
}, timeout);

test('05: Gateway Overview pages its models through the models resource alone', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const gatewayReads: string[] = [];
  page.on('request', (request) => {
    const url = new URL(request.url());
    if (url.origin === fixture.origin && (url.pathname.endsWith('.data') || url.pathname.includes('/settings/gateway'))) gatewayReads.push(url.pathname + url.search);
  });
  try {
    await open(board, `/t/${A.key}/settings/gateway`);
    const main = () => page.locator('main').innerText();
    await eventually(main).toContain('m00');
    expect(await main()).not.toContain('m50');
    gatewayReads.length = 0;
    const mark = proxy.seen.length;
    await page.getByRole('link', { name: 'Next models' }).click();
    await eventually(main).toContain('m50');
    await board.idle();
    expect(await main()).not.toContain('m00');
    expect(gatewayReads.map((path) => path.split('?')[0])).toEqual([`/t/${A.key}/settings/gateway/models.data`]);
    const upstream = proxy.seen.slice(mark);
    expect(upstream.filter((entry) => !isQuery(entry.path)).map((entry) => `${entry.method} ${entry.path}`)).toEqual([`GET /auth/browser/session?tenant=${A.key}`]);
    for (const entry of upstream.filter((each) => isQuery(each.path))) expect(entry.sql).toContain("requested_model['model']");
  } finally {
    await context.close();
  }
}, timeout);

test('10: an execution opens its exact Verifier version and its pull request at the generation that admitted it, from the page and from the Verify row', async () => {
  const board = await signedIn();
  const { page, context } = board;
  try {
    // Grouping by pull request is how Verify shows the pull request column.
    const grouped = verify(B, '?group=pull_request');
    const title = 'Open the review sets of policy#7';
    const pullRows = page.locator('tr', { has: page.getByTitle(title) });
    const pullAt = async (head: string) => {
      await eventually(() => new URL(page.url()).pathname).toBe(`/t/${B.key}/repositories/policy/pulls/7`);
      const search = new URL(page.url()).searchParams;
      expect(search.get('repository_id')).toBe('4242');
      await eventually(() => page.locator('main').innerText()).toContain(head.slice(0, 7));
      return search.get('set');
    };

    // Each pull request row opens the review set that admitted its execution: the
    // first generation's execution was superseded (cancelled), the second's is queued.
    await open(board, grouped);
    await eventually(() => pullRows.count()).toBe(2);
    await pullRows.filter({ hasText: 'cancelled' }).getByTitle(title).click();
    const first = await pullAt(fixture.pullHeads[0]);
    await open(board, grouped);
    await pullRows.filter({ hasText: 'queued' }).getByTitle(title).click();
    const second = await pullAt(fixture.pullHeads[1]);
    expect(first).toBeTruthy();
    expect(second).toBeTruthy();
    expect(second).not.toBe(first);

    // The same execution's page pins the same generation.
    await open(board, grouped);
    await pullRows.filter({ hasText: 'cancelled' }).locator('td').first().click();
    await eventually(() => new URL(page.url()).pathname).toMatch(new RegExp(`^/t/${B.key}/verify/executions/`));
    await page.getByRole('button', { name: 'policy#7' }).click();
    expect(await pullAt(fixture.pullHeads[0])).toBe(first);

    // The execution page's Verifier control opens the version it ran, though a newer one exists.
    await open(board, grouped);
    await page.locator('tr', { hasText: B.verifier }).first().locator('td').first().click();
    await eventually(() => new URL(page.url()).pathname).toMatch(new RegExp(`^/t/${B.key}/verify/executions/`));
    await page.getByRole('button', { name: B.verifier }).and(page.getByTitle(`Verifier/${B.verifier}@1.0.0`)).click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${B.key}/cards/detail`);
    const card = new URL(page.url()).searchParams;
    expect([card.get('kind'), card.get('name'), card.get('version')]).toEqual(['Verifier', B.verifier, '1.0.0']);
    await eventually(() => page.locator('main').innerText()).toContain(B.verifier);
    expect(await page.locator('main').innerText()).toMatch(/\b1\.0\.0\b/);
  } finally {
    await context.close();
  }
}, timeout);

test('09: Older then Newer returns to the first page, and a population or sort change starts over', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const ids = (from: number, count: number) => Array.from({ length: count }, (_, i) => `alpha-${String(from + i).padStart(3, '0')}`);
  const cursor = () => ['after', 'before'].some((key) => new URL(page.url()).searchParams.has(key));
  const showing = (expected: string[]) => () => eventually(() => shownIds(page, 'alpha')).toEqual(expected);
  const older = () => page.getByRole('button', { name: 'Older ›' }).click();
  const newer = () => page.getByRole('button', { name: '‹ Newer' }).click();
  try {
    // Observe Logs: Older, Newer, back to the same first page; Severity is opened for the population change below.
    await open(board, logs(A, '&facets=severity_text'));
    expect(await shownIds(page, 'alpha')).toEqual(ids(0, 50));
    await step(board, older, showing(ids(50, 20)));
    await step(board, newer, showing(ids(0, 50)));
    // A population change after paging starts at its first page.
    await step(board, older, showing(ids(50, 20)));
    expect(cursor()).toBe(true);
    await step(board, () => page.getByRole('button', { name: /^ERROR\b/ }).first().click(), showing(ids(0, 70).filter((_, i) => i % 2 === 1)));
    expect(cursor()).toBe(false);

    // Verify: the same round trip by each row's exact time, then a population change and a sort change each start over.
    await open(board, verify(A));
    const top = await executionTimes(page);
    expect(top).toHaveLength(50);
    const rest = () => executionTimes(page).then((now) => now.length === 20 && now.every((id) => !top.includes(id)));
    await step(board, older, () => eventually(rest).toBe(true));
    const tail = await executionTimes(page);
    await step(board, newer, () => eventually(() => executionTimes(page)).toEqual(top));
    await step(board, older, () => eventually(rest).toBe(true));
    expect(cursor()).toBe(true);
    await step(board, () => page.getByRole('button', { name: /^failed\b/ }).first().click(), () => eventually(() => executionTimes(page).then((now) => now.length)).toBe(23));
    expect(cursor()).toBe(false);
    await open(board, verify(A));
    await step(board, older, () => eventually(rest).toBe(true));
    expect(cursor()).toBe(true);
    await step(board, () => page.getByRole('columnheader', { name: /^Time/i }).getByRole('button').click(), () => eventually(() => new URL(page.url()).searchParams.get('sort')).not.toBeNull());
    expect(cursor()).toBe(false);
    expect(await executionTimes(page)).toEqual([...top, ...tail].reverse().slice(0, 50));
  } finally {
    await context.close();
  }
}, timeout);

const dashboard = (tenant: Tenant, search = '') => `/t/${tenant.key}/observe/dashboards/${tenant.dashboard}${search}`;

/** The value a stat panel shows. */
const stat = (page: Page, id: string) => page.getByTestId(`panel-${id}`).locator('p').innerText();

/** The upstream requests since `mark` whose method and path match. */
const upstreamSince = (mark: number, method: string, path: RegExp) => proxy.seen.slice(mark).filter((entry) => entry.method === method && path.test(entry.path));

test('07 dashboard: a drag reruns every panel in one batch, reset reuses the loaded answer, and the final range wins', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const execute = new RegExp(`^${v1(A, `/analytics/dashboards/${A.dashboard}/execute`)}$`);
  try {
    await open(board, dashboard(A));
    await eventually(() => stat(page, 'total')).toBe('70');
    expect(await stat(page, 'errors')).toBe('35');
    const runs = await holding(board, /\/observe\/dashboards\/[^/]+\/run$/);

    // A drag submits one run; reset drops it and shows the loaded hour again without another.
    let mark = proxy.seen.length;
    await drag(page, 0.05, 0.4);
    await eventually(() => runs.held.length).toBe(1);
    await eventually(() => stat(page, 'total')).toBe('Loading…');
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await eventually(() => stat(page, 'total')).toBe('70');
    expect(runs.held.length).toBe(1);

    // A second drag while the first is still held; its reply lands first, the abandoned one after it.
    await drag(page, 0.75, 0.95);
    await eventually(() => runs.held.length).toBe(2);
    const { range } = (runs.held[1].request().postDataJSON() as { selections: { range: { from: string; to: string } } }).selections;
    const inside = seededAt(A, range.from, range.to);
    expect(inside.length).toBeGreaterThan(0);
    expect(inside.length).toBeLessThan(A.records);
    await runs.release(1);
    await eventually(() => stat(page, 'total')).toBe(String(inside.length));
    await runs.release(0);
    await board.idle();
    expect(await stat(page, 'total')).toBe(String(inside.length));
    expect(await stat(page, 'errors')).toBe(String(inside.filter((index) => index % 2 === 1).length));
    await expect(page.getByTestId('panel-trend').locator('canvas').count()).resolves.toBeGreaterThan(0);
    // Only the second drag reached the server: one execution for every panel.
    expect(upstreamSince(mark, 'POST', execute)).toHaveLength(1);

    // Reset again: the loaded hour, with no run at all.
    mark = proxy.seen.length;
    const before = runs.held.length;
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await eventually(() => stat(page, 'total')).toBe('70');
    await board.idle();
    expect(runs.held.length).toBe(before);
    expect(upstreamSince(mark, 'POST', execute)).toHaveLength(0);
    await runs.stop();
  } finally {
    await context.close();
  }
}, timeout);

/** Each panel's grid column and row, by id. */
const bounds = (page: Page) =>
  page.locator('main article[data-testid^="panel-"]').evaluateAll((panels) => Object.fromEntries(panels.map((panel) => [panel.dataset.testid, `${(panel as HTMLElement).style.gridColumn} | ${(panel as HTMLElement).style.gridRow}`])));

test('13: narrow reading follows saved positions; Escape keeps the saved bounds unwritten; a kept keyboard edit saves and reloads exactly', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const asset = new RegExp(`^${v1(A, `/analytics/assets/${A.dashboard}`)}$`);
  const order = () => page.locator('main article[data-testid^="panel-"]').evaluateAll((panels) => panels.map((panel) => (panel as HTMLElement).dataset.testid));
  try {
    await open(board, dashboard(A));
    await eventually(() => stat(page, 'total')).toBe('70');
    // Wide, the panels keep their authored order and sit at their saved places.
    expect(await order()).toEqual(['panel-trend', 'panel-total', 'panel-errors']);
    const saved = { 'panel-trend': '1 / span 12 | 7 / span 6', 'panel-total': '1 / span 6 | 1 / span 6', 'panel-errors': '7 / span 6 | 1 / span 6' };
    expect(await bounds(page)).toEqual(saved);
    // Narrow, they stack in the saved reading order.
    await page.setViewportSize({ width: 600, height: 900 });
    await eventually(order).toEqual(['panel-total', 'panel-errors', 'panel-trend']);
    await page.setViewportSize({ width: 1440, height: 900 });

    // A keyboard preview cancelled by Escape writes nothing.
    await open(board, dashboard(A, '?edit=1'));
    let mark = proxy.seen.length;
    board.requests.length = 0;
    const errors = page.getByRole('button', { name: 'Move Errors in range' });
    await errors.focus();
    await page.keyboard.press('Shift+ArrowLeft');
    await eventually(() => bounds(page).then((all) => all['panel-errors'])).toBe('7 / span 5 | 1 / span 6');
    await page.keyboard.press('Escape');
    await eventually(() => bounds(page)).toEqual(saved);
    await errors.blur();
    await board.idle();
    expect(await bounds(page)).toEqual(saved);
    await expect(page.getByText('6×6 at 6,0').count()).resolves.toBe(1);
    expect(board.requests).toEqual([]);
    expect(upstreamSince(mark, 'PUT', asset)).toHaveLength(0);

    // A kept keyboard resize, saved, reloads with exactly those bounds.
    const trend = page.getByRole('button', { name: 'Move Records per bucket' });
    await trend.focus();
    await page.keyboard.press('Shift+ArrowDown');
    await page.keyboard.press('Enter');
    await eventually(() => page.getByText('12×7 at 0,6').count()).toBe(1);
    mark = proxy.seen.length;
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await eventually(() => new URL(page.url()).searchParams.get('edit')).toBeNull();
    expect(upstreamSince(mark, 'PUT', asset)).toHaveLength(1);
    await page.reload({ waitUntil: 'load' });
    await eventually(() => bounds(page)).toEqual({ ...saved, 'panel-trend': '1 / span 12 | 7 / span 7' });
    await expect(page.locator('body').innerText()).resolves.toMatch(/\br2\b/);
  } finally {
    await context.close();
  }
}, timeout);

/** Write `bodies` as `tenant`'s newest logs through public OTLP ingest, as an exporter would. */
async function ingest(tenant: Tenant, bodies: readonly string[]) {
  const now = BigInt(Date.now()) * 1_000_000n;
  const response = await fetch(`${fixture.server}/v1/logs`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-wyrd-api-key': tenant.adminKey },
    body: JSON.stringify({
      resourceLogs: [
        {
          resource: { attributes: [{ key: 'service.name', value: { stringValue: tenant.service } }] },
          scopeLogs: [{ scope: { name: 'board' }, logRecords: bodies.map((body, index) => ({ timeUnixNano: String(now - BigInt(index)), severityText: 'INFO', body: { stringValue: body } })) }],
        },
      ],
    }),
  });
  expect(response.ok).toBe(true);
}

/** The board's list reads (route data) among `requests`. */
const listReads = (requests: readonly string[]) => requests.filter((path) => /\/(observe|verify)\.data\?/.test(path));

test('06: Live holds an investigated list across ticks, counts distinct arrivals, resumes, and stops on Pause or departure', async () => {
  const board = await signedIn();
  const { page, context, requests } = board;
  const notice = page.getByRole('button', { name: /^Live paused/ });
  try {
    // An opened record holds the Logs list until Resume, while Live keeps reading.
    await open(board, logs(A, '&live=1'));
    expect((await shownIds(page, 'alpha'))[0]).toBe('alpha-000');
    await page.getByText('alpha-003').click();
    await eventually(() => new URL(page.url()).searchParams.get('log')).not.toBeNull();
    await eventually(() => notice.innerText()).toBe('Live paused · Resume');
    await ingest(A, ['alpha-new-1', 'alpha-new-2']);
    requests.length = 0;
    await eventually(() => notice.innerText(), { timeout: 3 * LIVE_MS }).toBe('Live paused · ↑ 2 new records');
    const shown = await shownIds(page, 'alpha');
    expect(shown.slice(0, 2)).toEqual(['alpha-000', 'alpha-001']);
    // Another tick with no arrival counts the same two once.
    const ticked = listReads(requests).length;
    await eventually(() => listReads(requests).length, { timeout: 2 * LIVE_MS }).toBeGreaterThan(ticked);
    await board.idle();
    expect(await notice.innerText()).toBe('Live paused · ↑ 2 new records');
    expect(await shownIds(page, 'alpha')).toEqual(shown);
    await notice.click();
    await eventually(() => page.locator('main').innerText()).toContain('alpha-new-1');
    expect(await notice.count()).toBe(0);
    await page.getByRole('button', { name: 'Close log record' }).click();

    // Hovering holds too, and leaving the list shows the latest rows.
    await page.locator('main table').hover();
    await eventually(() => notice.count()).toBe(1);
    await page.mouse.move(5, 5);
    await eventually(() => notice.count()).toBe(0);

    // A refresh whose list reply is held past a tick issues no second refresh; released, its list then its support are read.
    for (const path of [logs(A, '&live=1'), verify(A, '?live=1')]) {
      await open(board, path);
      const list = await holding(board, /\/(observe|verify)\.data\?/);
      requests.length = 0;
      await eventually(() => list.held.length, { timeout: 2 * LIVE_MS }).toBe(1);
      // Absence is observed over a whole Live period: no second refresh starts while this one waits.
      await page.waitForTimeout(LIVE_MS + 2_000);
      expect(list.held).toHaveLength(1);
      expect(requests).toEqual([expect.stringMatching(/\.data\?/)]);
      await list.stop();
      await list.release(0);
      await eventually(() => requests.some((path) => path.includes('/support?'))).toBe(true);
      await board.idle();
      expect(requests[0]).toMatch(/\.data\?/);
      expect(requests.slice(1).length).toBeGreaterThan(0);
      expect(requests.slice(1).every((path) => path.includes('/support?'))).toBe(true);
    }

    // Pause stops the cadence.
    await open(board, verify(A, '?live=1'));
    await page.getByRole('button', { name: 'Live', pressed: true }).click();
    await eventually(() => new URL(page.url()).searchParams.get('live')).toBeNull();
    await board.idle();
    requests.length = 0;
    await page.waitForTimeout(LIVE_MS + 2_000);
    expect(requests).toEqual([]);

    // Leaving retires the pending cycle: a held refresh released after departure updates nothing and schedules nothing.
    await open(board, logs(A, '&live=1'));
    const list = await holding(board, /\/observe\.data\?/);
    await eventually(() => list.held.length, { timeout: 2 * LIVE_MS }).toBe(1);
    await page.locator(`a[href="/t/${A.key}"]`).first().click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}`);
    await list.stop();
    await list.release(0);
    requests.length = 0;
    await page.waitForTimeout(LIVE_MS + 2_000);
    expect(requests).toEqual([]);
    expect(new URL(page.url()).pathname).toBe(`/t/${A.key}`);
  } finally {
    await context.close();
  }
}, 4 * timeout);

// TASK-001 journeys. They run after every control above, which counts the seeded 70/3 records; each one
// that writes seeds its own uniquely named records, and the order below keeps the Verify search before any
// new execution and Home's two-Service check before any further trace.

/** Send `method` to `tenant`'s product route `path` as its admin, JSON in and out, outside any counted interval. */
async function api<T = Record<string, unknown>>(tenant: Tenant, method: string, path: string, body?: unknown): Promise<{ status: number; body: T }> {
  const response = await fetch(`${fixture.server}${v1(tenant, path)}`, {
    method,
    headers: { 'x-wyrd-access-token': `Bearer ${await adminToken(tenant)}`, 'idempotency-key': crypto.randomUUID(), ...(body === undefined ? {} : { 'content-type': 'application/json' }) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: response.status, body: JSON.parse((await response.text()) || '{}') as T };
}

/**
 * GET `path` from the BFF as Chromium loads a document, with `context`'s cookies, and keep the HTML as it
 * streams: `text()` is what has arrived so far, `status()` the reply's status once its head is in, `ended()`
 * whether the body is complete, and `done` resolves with the status when it is.
 */
async function streamedDocument(context: BrowserContext, path: string) {
  const cookie = (await context.cookies(fixture.origin)).map(({ name, value }) => `${name}=${value}`).join('; ');
  const headers = { host: new URL(fixture.origin).host, cookie, accept: 'text/html', 'user-agent': userAgent };
  let text = '';
  let status = 0;
  let ended = false;
  const done = new Promise<number>((resolve, reject) => {
    const sent = forward(`${bff.url}${path}`, { method: 'GET', headers }, (reply) => {
      status = reply.statusCode ?? 0;
      reply.setEncoding('utf8');
      reply.on('data', (chunk: string) => (text += chunk));
      reply.on('end', () => {
        ended = true;
        resolve(status);
      });
    });
    sent.on('error', reject);
    sent.end();
  });
  return { text: () => text, status: () => status, ended: () => ended, done };
}

/** The absolute window from one hour before the seed through one minute after, as `&from=…&to=…`. */
const seededHour = () => {
  const seeded = Number(BigInt(fixture.seededAt) / 1_000_000n);
  return `&from=${new Date(seeded - 3_600_000).toISOString()}&to=${new Date(seeded + 60_000).toISOString()}`;
};


/** The columns one selected metric meaning sets in Observe's `where`. */
const S1_MEANING = ['metric_name', 'metric_type', 'unit', 'aggregation_temporality', 'is_monotonic'];

/**
 * Write two gauges for `tenant` through public OTLP ingest at `at` (ns), as an
 * exporter would: `<service>.audit` and `shared.audit`, both from Service
 * `<service>-audit`, each with its own `tier` value.
 */
async function s1Gauges(tenant: Tenant, at: bigint, values: [number, number]) {
  const point = (tier: string, value: number) => ({ timeUnixNano: String(at), asDouble: value, attributes: [{ key: 'tier', value: { stringValue: tier } }] });
  const response = await fetch(`${fixture.server}/v1/metrics`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-wyrd-access-token': `Bearer ${await adminToken(tenant)}` },
    body: JSON.stringify({
      resourceMetrics: [
        {
          resource: { attributes: [{ key: 'service.name', value: { stringValue: `${tenant.service}-audit` } }] },
          scopeMetrics: [
            {
              scope: { name: 'board' },
              metrics: [
                { name: `${tenant.service}.audit`, unit: '1', gauge: { dataPoints: [point(`${tenant.service}-tier`, values[0])] } },
                { name: 'shared.audit', unit: '1', gauge: { dataPoints: [point(`${tenant.service}-shared`, values[1])] } },
              ],
            },
          ],
        },
      ],
    }),
  });
  expect(response.ok, `metrics ingest: ${response.status}`).toBe(true);
}

/** `tenant`'s Metrics URL over the seeded hour, with one filter both workspaces share: a Service neither has. */
const s1Metrics = (tenant: Tenant) =>
  `/t/${tenant.key}/observe?signal=metrics${seededHour()}&where=${encodeURIComponent(JSON.stringify([{ column: 'service_name', value: 'nobody', not: true }]))}`;

/** `href` moved to `tenant` with the same bounds and shared filters, and without its metric selection, grouping, calculation, points or page. */
function s1Unselected(href: string, tenant: Tenant) {
  const url = new URL(href);
  const where = (JSON.parse(url.searchParams.get('where') ?? '[]') as { column: string; not?: boolean }[]).filter((clause) => clause.not || !S1_MEANING.includes(clause.column));
  url.searchParams.set('where', JSON.stringify(where));
  for (const name of ['by', 'agg', 'apart', 'view', 'points', 'after', 'before']) url.searchParams.delete(name);
  return url.pathname.replace(/^\/t\/[^/]+\//, `/t/${tenant.key}/`) + url.search;
}

/** `href` moved to `tenant` with every other parameter, its complete metric selection included, unchanged. */
const s1Same = (href: string, tenant: Tenant) => {
  const url = new URL(href);
  return url.pathname.replace(/^\/t\/[^/]+\//, `/t/${tenant.key}/`) + url.search;
};

test('metrics isolates workspace and late replies', async () => {
  // Both workspaces' gauges at the same instant inside the seeded hour, with different tiers and values.
  const at = BigInt(fixture.seededAt) - 120_000_000_000n;
  await s1Gauges(A, at, [11, 13]);
  await s1Gauges(B, at, [22, 24]);

  const board = await signedIn();
  const { page, context } = board;
  // Every metric-names read the browser makes, by workspace path: a request without facet, keys, cadence or chart.
  const names: string[] = [];
  page.on('request', (request) => {
    const url = new URL(request.url());
    if (url.origin === fixture.origin && /\/observe\/metrics$/.test(url.pathname) && !['facet', 'keys', 'cadence', 'chart'].some((mode) => url.searchParams.has(mode))) names.push(url.pathname);
  });
  const rail = () => page.getByRole('complementary', { name: 'Metrics' });
  /** The text of a locator that may be absent, read without waiting for it to appear. */
  const textOf = async (locator: ReturnType<Page['locator']>) => ((await locator.count()) ? locator.innerText() : '');
  const railNames = () => textOf(rail().getByRole('list', { name: 'Metric names' }));
  const seriesText = () => textOf(page.getByRole('region', { name: 'Series' }));
  const main = () => page.locator('main').innerText();
  const service = () => rail().getByLabel('Service');
  /** Open the Service choice and read the values it offers. */
  const serviceChoices = async () => {
    await service().focus();
    await eventually(() => service().locator('option').count()).toBeGreaterThan(1);
    return service().locator('option').allTextContents();
  };
  const groupByTier = async () => {
    await page.getByLabel('Add a group key').fill('attributes.tier');
    await page.getByLabel('Add a group key').press('Enter');
    await eventually(() => new URL(page.url()).searchParams.get('by')).toBe(JSON.stringify(['attributes.tier']));
  };
  const select = async (metric: string) => {
    await rail().getByRole('list', { name: 'Metric names' }).getByRole('link', { name: new RegExp(`^${metric.replace('.', '\\.')}\\b`) }).click();
    await eventually(() => page.getByRole('region', { name: metric }).count()).toBe(1);
  };
  const viewHeld: { stop?: () => Promise<void> } = {};
  try {
    // A: its own metric, selected, grouped by tier, with its Service choice read.
    await open(board, s1Metrics(A));
    await eventually(railNames).toContain(`${A.service}.audit`);
    expect(await railNames()).not.toContain(`${B.service}.audit`);
    await select(`${A.service}.audit`);
    await groupByTier();
    await eventually(() => seriesText()).toContain(`${A.service}-tier`);
    expect(await serviceChoices()).toEqual(expect.arrayContaining([`${A.service}-audit`]));
    const fromA = page.url();

    // B with A's bounds and shared filter but not A's selection, in the same document. While B's route data is
    // held, A's explorer is already gone.
    const destination = s1Unselected(fromA, B);
    const view = await holding(board, new RegExp(`^/t/${B.key}/observe\\.data`));
    viewHeld.stop = view.stop;
    names.length = 0;
    const mark = proxy.seen.length;
    await route(page, destination);
    await eventually(() => view.held.length).toBe(1);
    expect(await rail().count()).toBe(0);
    expect(await main()).not.toContain('alpha');
    await view.release(0);
    await view.stop();
    viewHeld.stop = undefined;

    // B reads its own names and shows no A label, selection, series or choice.
    await eventually(railNames).toContain(`${B.service}.audit`);
    await board.idle();
    expect(names).toContain(`/t/${B.key}/observe/metrics`);
    expect(proxy.seen.slice(mark).some((entry) => entry.sql?.includes('bifrost.metrics.series') && entry.status === 200)).toBe(true);
    expect(await main()).not.toContain('alpha');
    expect(await rail().locator('[aria-current="true"]').count()).toBe(0);
    expect(await page.getByRole('region', { name: 'Series' }).count()).toBe(0);
    expect(await main()).toContain('Choose a metric');
    const offered = await serviceChoices();
    expect(offered).toContain(`${B.service}-audit`);
    expect(offered).not.toContain(`${A.service}-audit`);

    // Back is A's full URL: its selection, grouping and series again, and nothing of B.
    await page.goBack();
    await eventually(() => page.url()).toBe(fromA);
    await eventually(() => seriesText()).toContain(`${A.service}-tier`);
    expect(await main()).not.toContain(B.service);

    // Again from a fresh A document whose names reply is held: B answers first, A's late reply changes nothing.
    const late = await holding(board, new RegExp(`^/t/${A.key}/observe/metrics\\?(?!.*\\b(facet|keys|cadence|chart)=)`));
    viewHeld.stop = late.stop;
    await open(board, new URL(fromA).pathname + new URL(fromA).search);
    await eventually(() => late.held.length).toBe(1);
    expect(await railNames()).toBe('');
    await route(page, destination);
    await eventually(railNames).toContain(`${B.service}.audit`);
    await late.release(0);
    await late.stop();
    viewHeld.stop = undefined;
    await board.idle();
    expect(await main()).not.toContain('alpha');
    expect(await page.getByRole('region', { name: 'Series' }).count()).toBe(0);
    await page.goBack();
    await eventually(railNames).toContain(`${A.service}.audit`);
    expect(await main()).not.toContain(B.service);

    // An identical complete selection of a metric both workspaces record: B shows only its own series and choices.
    await open(board, s1Metrics(A));
    await eventually(railNames).toContain('shared.audit');
    await select('shared.audit');
    await groupByTier();
    await eventually(() => seriesText()).toContain(`${A.service}-shared`);
    expect(await serviceChoices()).toEqual(expect.arrayContaining([`${A.service}-audit`]));
    const sharedA = page.url();
    await route(page, s1Same(sharedA, B));
    await eventually(() => seriesText()).toContain(`${B.service}-shared`);
    await board.idle();
    expect(await main()).not.toContain('alpha');
    const sharedOffered = await serviceChoices();
    expect(sharedOffered).toContain(`${B.service}-audit`);
    expect(sharedOffered).not.toContain(`${A.service}-audit`);

    // Control: a full reload of the same B URL shows the same, B's alone.
    await page.reload({ waitUntil: 'load' });
    await board.idle();
    await eventually(() => seriesText()).toContain(`${B.service}-shared`);
    expect(await main()).not.toContain('alpha');

    await page.goBack();
    await eventually(() => seriesText()).toContain(`${A.service}-shared`);
    expect(await main()).not.toContain(`${B.service}-shared`);
  } finally {
    await viewHeld.stop?.();
    proxy.releaseAll();
    await context.close();
  }
}, timeout);


/** The upstream entries since `mark`. */
const s2Since = (mark: number) => proxy.seen.slice(mark);

/** Entries as `METHOD path`, the form an exact-operations assertion compares. */
const s2Calls = (entries: readonly Upstream[]) => entries.map((entry) => `${entry.method} ${entry.path}`);

/** Whether `entry` reads an execution part beyond its compact status: details, publications, invocations or feedback, including a 404. */
const s2Part = (entry: Upstream) => /^\/v1\/tenants\/[^/]+\/verification\/executions\/[^/?]+\/(details|publications|invocations|feedback)/.test(entry.path);

test('execution opens compact then loads selected parts', async () => {
  const board = await signedIn();
  const { page, context, requests } = board;
  try {
    // A completed, passing, direct execution of A's exact Verifier version: no pull request, no drift.
    await open(board, verify(A));
    const row = page.locator('main tbody tr', { hasText: /\bpassed\b/ }).first();
    await eventually(() => row.count()).toBe(1);
    await board.idle();

    const mark = proxy.seen.length;
    requests.length = 0;
    const clicked = Date.now();
    await row.locator('td').first().click();
    await eventually(() => new URL(page.url()).pathname).toMatch(new RegExp(`^/t/${A.key}/verify/executions/[^/]+$`));
    const id = decodeURIComponent(new URL(page.url()).pathname.split('/').pop()!);
    const exact = page.getByRole('button', { name: A.verifier }).and(page.getByTitle(`Verifier/${A.verifier}@1.0.0`));
    await eventually(() => exact.count()).toBe(1);
    await expect(page.getByRole('tab', { name: /^Pipeline/ }).count()).resolves.toBe(1);
    await eventually(() => page.getByRole('button', { name: 'Refresh' }).isEnabled()).toBe(true);
    console.info(`execution ${id}: click to usable ${Date.now() - clicked} ms`);
    await board.idle();

    // One route data request; upstream, one session resolution, then the status, then the exact Verifier.
    expect(requests).toEqual([expect.stringMatching(new RegExp(`^/t/${A.key}/verify/executions/${id}\\.data`))]);
    const click = s2Since(mark);
    const expected = [`GET /auth/browser/session?tenant=${A.key}`, `GET ${v1(A, `/verification/executions/${id}`)}`, `GET ${v1(A, `/cards/by-ref?kind=Verifier&name=${A.verifier}&version=1.0.0`)}`];
    expect(s2Calls(click)).toEqual(expected);
    // Recorder control: a duplicated read must fail the same exact-operations assertion, and the matched Card read registers once.
    expect(() => expect(s2Calls([...click, click[2]])).toEqual(expected)).toThrow();
    expect(count(s2Calls(click), expected[2])).toBe(1);
    const [session, status, card] = click;
    expect([session.status, status.status, card.status]).toEqual([200, 200, 200]);
    expect(session.done!).toBeLessThan(status.seq);
    expect(status.done!).toBeLessThan(card.seq);
    expect(click.filter(s2Part)).toEqual([]);

    // Reload the same link as a document: the shell and profile count apart from the execution's own reads, which are the same two.
    const reloadMark = proxy.seen.length;
    requests.length = 0;
    await page.reload({ waitUntil: 'load' });
    await eventually(() => exact.count()).toBe(1);
    await board.idle();
    const ttfb = await page.evaluate(() => (performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming).responseStart);
    console.info(`execution ${id}: document TTFB ${Math.round(ttfb)} ms`);
    const reload = s2Since(reloadMark);
    const own = reload.filter((entry) => entry.path.startsWith(v1(A, '/verification/')) || entry.path.startsWith(v1(A, '/cards/')));
    const shell = s2Calls(reload.filter((entry) => !own.includes(entry)));
    console.info(`execution ${id}: document shell ${shell.join(', ')}`);
    expect(s2Calls(own)).toEqual(expected.slice(1));
    expect(count(shell, expected[0])).toBe(1);
    expect(reload.filter(s2Part)).toEqual([]);
    expect(requests).toEqual([]);
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}, timeout);

/** Whether `entry` is the pull request's review history query (P1). */
const s3History = (entry: Upstream) => isQuery(entry.path) && (entry.sql ?? '').startsWith('SELECT generation, observed_at, head_sha, title, full_name, admission_cause FROM bifrost.github.pull_request_reviews');

/** Whether `entry` is a query binding `generation`. */
const s3Binds = (entry: Upstream, generation: string) => isQuery(entry.path) && JSON.stringify(entry.params ?? []).includes(generation);

test('review opens explicit report and reuses history', async () => {
  const board = await signedIn();
  const { page, context, requests } = board;
  const reviews = page.getByRole('navigation', { name: 'Reviews of #7' });
  const members = page.getByRole('region', { name: /^Members of review / });
  const set = () => new URL(page.url()).searchParams.get('set');
  try {
    // The plain link resolves the identity once, then reads the history once and its latest review beside it, with no read after hydration.
    let mark = proxy.seen.length;
    await page.goto(`${fixture.origin}/t/${B.key}/repositories/policy/pulls/7`, { waitUntil: 'load' });
    await eventually(() => new URL(page.url()).searchParams.get('repository_id')).toBe('4242');
    await eventually(() => reviews.getByRole('link').count()).toBe(2);
    const identity = { host: new URL(page.url()).searchParams.get('host')!, repository_id: '4242' };
    requests.length = 0;
    await board.idle();
    expect(proxy.seen.slice(mark).filter(s3History)).toHaveLength(1);
    expect(requests).toEqual([]);
    expect(set()).toBeNull();
    const [latest, older] = await Promise.all([0, 1].map((index) => reviews.getByRole('link').nth(index).locator('span[title]').first().getAttribute('title')));
    expect(latest).toBeTruthy();
    expect(older).not.toBe(latest);
    // The latest review's member is queued: no preview until it settles.
    const queued = members.locator('tbody tr', { hasText: 'queued' });
    await eventually(() => queued.count()).toBe(1);
    expect(await queued.innerText()).toContain('after it settles');
    expect(await queued.getByRole('button', { name: 'Preview report' }).count()).toBe(0);

    // Pin the older generation: only its own members are read; the history is reused.
    mark = proxy.seen.length;
    const pinned = await step(board, () => reviews.getByRole('link', { name: new RegExp(`head ${fixture.pullHeads[0].slice(0, 7)}`) }).click(), () => eventually(set).toBe(older));
    expect(pinned.browser).toHaveLength(1);
    const pinMark = mark;
    const cancelled = members.locator('tbody tr', { hasText: 'cancelled' });
    await eventually(() => cancelled.count()).toBe(1);
    expect(proxy.seen.slice(mark).filter(s3History)).toEqual([]);
    expect(proxy.seen.slice(mark).some((entry) => s3Binds(entry, older!))).toBe(true);

    // The member's execution ID, read before the modal report hides the page behind it.
    const member = (await cancelled.locator('td').first().getByRole('link').getAttribute('title'))!;
    // Preview the cancelled member's report: one read of the execution's explicit report link, nothing on close.
    mark = proxy.seen.length;
    requests.length = 0;
    await cancelled.getByRole('button', { name: 'Preview report' }).click();
    const drawer = page.getByRole('dialog', { name: 'Review report' });
    await eventually(() => drawer.innerText()).toContain('No completed details to read');
    await board.idle();
    expect(requests).toEqual([expect.stringMatching(new RegExp(`^/t/${B.key}/verify/executions/${member}\\.data\\?.*\\bnode=report\\b`))]);
    const preview = proxy.seen.slice(mark);
    expect(count(s2Calls(preview), `GET /auth/browser/session?tenant=${B.key}`)).toBe(1);
    expect(count(s2Calls(preview), `GET ${v1(B, `/verification/executions/${member}`)}`)).toBe(1);
    // A cancelled member has no result: no details call, no feedback and no publications; its invocation fallback reads at most once.
    expect(preview.filter((entry) => /\/(details|feedback|publications)\b/.test(entry.path))).toEqual([]);
    expect(preview.filter((entry) => /\/invocations\b/.test(entry.path)).length).toBeLessThanOrEqual(1);
    expect(preview.filter(s3History)).toEqual([]);

    mark = proxy.seen.length;
    requests.length = 0;
    await drawer.getByRole('button', { name: 'Close' }).click();
    await eventually(() => drawer.count()).toBe(0);
    await board.idle();
    expect(requests).toEqual([]);
    expect(proxy.seen.slice(mark)).toEqual([]);

    // Return to the latest: the history and the latest page the document read are reused, so no query runs.
    const back = await step(board, () => page.getByRole('link', { name: /^Latest review / }).click(), () => eventually(set).toBeNull());
    expect(back.upstream).toEqual([]);
    expect(proxy.seen.slice(pinMark).filter(s3History)).toEqual([]);
    await eventually(() => queued.count()).toBe(1);
    expect(await members.getByRole('button', { name: 'Preview report' }).count()).toBe(0);

    // Pin again and open the explicit report on the execution page: its data request names node=report, and still no history query.
    mark = proxy.seen.length;
    await step(board, () => reviews.getByRole('link', { name: new RegExp(`head ${fixture.pullHeads[0].slice(0, 7)}`) }).click(), () => eventually(set).toBe(older));
    expect(proxy.seen.slice(mark).filter(s3History)).toEqual([]);
    expect(proxy.seen.slice(mark).some((entry) => s3Binds(entry, older!))).toBe(true);
    mark = proxy.seen.length;
    const opened = await step(board, () => cancelled.getByRole('link', { name: 'Open review report' }).click(), () => eventually(() => new URL(page.url()).searchParams.get('node')).toBe('report'));
    expect(new URL(page.url()).pathname).toBe(`/t/${B.key}/verify/executions/${member}`);
    expect(opened.browser).toEqual([expect.stringMatching(new RegExp(`^/t/${B.key}/verify/executions/${member}\\.data\\?.*\\bnode=report\\b`))]);
    const page2 = proxy.seen.slice(mark);
    expect(page2.filter((entry) => /\/(details|feedback|publications)\b/.test(entry.path))).toEqual([]);
    expect(page2.filter(s3History)).toEqual([]);

    // Continue the history after the newest of the two reviews, by the history cursor codec: one history read, and only the earlier head.
    const [newest] = await s5Rows(
      context,
      B,
      'SELECT generation, observed_at FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 GROUP BY generation, observed_at ORDER BY observed_at DESC, generation DESC LIMIT 1',
      [identity.host, identity.repository_id, 7],
    );
    expect(String(newest.generation)).toBe(latest);
    const continued = pullHref(`/t/${B.key}`, { repository: 'policy', number: 7, ...identity, history: [newest.observed_at as string, String(newest.generation)] });
    mark = proxy.seen.length;
    await open(board, continued);
    await eventually(() => reviews.getByRole('link').count()).toBe(1);
    await board.idle();
    expect(proxy.seen.slice(mark).filter(s3History)).toHaveLength(1);
    expect(await reviews.getByRole('link').first().innerText()).toContain(fixture.pullHeads[0].slice(0, 7));
    expect(await reviews.getByRole('link').first().locator('span[title]').first().getAttribute('title')).toBe(older);
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}, timeout);


/** Whether `entry` is one of Verify's or Observe's chart reads (not the list, not a facet). */
const s4Chart = (entry: Upstream) => isQuery(entry.path) && kind(entry) === 'chart';


/** A table row of rendered HTML that names `text`: rendered markup, never the streamed loader data beside it. */
const s4Row = (text: string) => new RegExp(`<tr[^>]*>(?:(?!</tr>)[\\s\\S])*${text}(?:(?!</tr>)[\\s\\S])*</tr>`);

/**
 * Fail the next upstream count of `facet` with a server problem, so the
 * BFF's support answer still succeeds and carries that one facet's error
 * beside every other facet's real count.
 */
function s4FailFacet(facet: string) {
  // The client rebuilds an uncatalogued code as an upstream failure under its own title, keeping the server's detail.
  const failed = proxy.gate((entry) => isQuery(entry.path) && kind(entry) === `facet:${facet}`, {
    status: 500,
    body: { type: 'about:blank', code: 'WYRD_VALA_500_QUERY_FAILED', title: 'Query failed', status: 500, detail: 'Facet read failed in s4' },
  });
  failed.release();
  return failed;
}

test('board support streams once and preserves facet errors', async () => {
  const board = await signedIn();
  const { page, context, requests } = board;
  const window = seededHour();
  const at = verify(A, `?${window.slice(1)}`);
  const five = ['chart', 'chart', 'facet:status', 'facet:verdict', 'list'];
  try {
    // An initial document starts support beside its list: with both charts held upstream, the list's rows arrive
    // in the streamed HTML while the document is still open, and support's facets have already been read.
    // The signed-in Home's own chart reads settle first, so the gates hold Verify's.
    await board.idle();
    const charts = [proxy.gate(s4Chart), proxy.gate(s4Chart)];
    let mark = proxy.seen.length;
    const document = await streamedDocument(context, at);
    await eventually(() => s4Row('alpha-prompt').test(document.text())).toBe(true);
    await Promise.all(charts.map((each) => each.arrived));
    expect(document.ended()).toBe(false);
    expect(queriesSince(mark).sort()).toEqual(five);
    proxy.releaseAll();
    expect(await document.done).toBe(200);
    expect(document.text()).toContain('alpha-verifier@1.0.0');
    // At Verify's defaults the document costs the list, Status, Verdict and the two charts: five analytical reads.
    expect(queriesSince(mark).sort()).toEqual(five);

    // In the browser the streamed support is the board's first answer: the page hydrates while the charts are still
    // held upstream, and neither hydration nor their late arrival reads support again.
    await board.idle();
    const held = [proxy.gate(s4Chart), proxy.gate(s4Chart)];
    mark = proxy.seen.length;
    requests.length = 0;
    await page.goto(`${fixture.origin}${at}`, { waitUntil: 'commit' });
    await Promise.all(held.map((each) => each.arrived));
    await page.waitForFunction(() => '__reactRouterDataRouter' in globalThis);
    await eventually(() => page.locator('main').innerText()).toContain('alpha-prompt');
    expect(await page.locator('main').innerText()).toContain('Reading timelines…');
    expect(requests.filter((path) => path.includes('/verify/support'))).toEqual([]);
    // React is live before support is released: the Filters toggle collapses and reopens the rail in client state alone.
    const filters = page.getByRole('button', { name: /^Filters\b/ });
    const toggled = requests.length;
    await filters.click();
    await eventually(() => filters.getAttribute('aria-expanded')).toBe('false');
    await filters.click();
    await eventually(() => filters.getAttribute('aria-expanded')).toBe('true');
    expect(await page.locator('main').innerText()).toContain('Reading timelines…');
    expect(requests.slice(toggled)).toEqual([]);
    proxy.releaseAll();
    await eventually(() => page.locator('main').innerText()).toContain('70 in range');
    await board.idle();
    expect(requests.filter((path) => path.includes('/verify/support'))).toEqual([]);
    expect(queriesSince(mark).sort()).toEqual(five);
    // Paging the same population reads the list alone.
    const older = await step(board, () => page.getByRole('button', { name: 'Older ›' }).click(), () => eventually(() => executionTimes(page).then((rows) => rows.length)).toBe(20));
    expect(older).toEqual({ browser: [expect.stringMatching(/\/verify\.data\?/)], upstream: ['list'] });

    // A data navigation asks for no document, so the board reads support from its own resource once, after the list.
    await open(board, logs(A));
    const entered = await step(board, () => route(page, at), () => eventually(() => page.locator('main').innerText()).toContain('70 in range'));
    expect(entered.browser).toEqual([expect.stringMatching(/\/verify\.data\?/), expect.stringMatching(/\/verify\/support\?(?!.*charts=0)/)]);
    expect(entered.upstream.sort()).toEqual(five);

    // A facet that failed inside a successful support answer is named on its own; its counted sibling stays usable.
    const failing = s4FailFacet('verdict');
    await page.getByRole('button', { name: /^completed\b/ }).first().click();
    await failing.arrived;
    await eventually(() => page.getByRole('alert').filter({ hasText: 'Facet read failed in s4' }).count()).toBe(1);
    await board.idle();
    expect(await page.getByRole('alert').filter({ hasText: 'Facet read failed in s4' }).innerText()).toMatch(/verdict/i);
    expect(await facetCounts(page)).toEqual(expect.arrayContaining(['completed 70']));
    expect((await facetCounts(page)).filter((value) => /^(passed|failed) /.test(value))).toEqual([]);
    expect(await page.getByRole('button', { name: /^completed\b/ }).first().isEnabled()).toBe(true);

    // Observe: an opened facet that failed inside its answer is named beside the counted one.
    await open(board, logs(A, `&facets=severity_text${window}`));
    await eventually(() => facetCounts(page)).toEqual(expect.arrayContaining(['ERROR 35']));
    const failingLogs = s4FailFacet('service_name');
    await page.getByRole('button', { name: /^[+−] service$/i }).click();
    await failingLogs.arrived;
    await eventually(() => page.getByRole('alert').filter({ hasText: 'Facet read failed in s4' }).count()).toBe(1);
    expect(await page.getByRole('alert').filter({ hasText: 'Facet read failed in s4' }).innerText()).toContain('Service');
    expect(await facetCounts(page)).toEqual(expect.arrayContaining(['ERROR 35']));

    // Logs with no explicit facets opens none: the list and its timeline, and no Severity or Service count.
    mark = proxy.seen.length;
    requests.length = 0;
    await open(board, logs(A, window));
    await eventually(() => shownIds(page, A.service).then((ids) => ids.length)).toBe(50);
    await board.idle();
    expect(queriesSince(mark).sort()).toEqual(['chart', 'list']);
    expect(requests.filter((path) => path.includes('/observe/support'))).toEqual([expect.not.stringContaining('facet=')]);

    // The Verifier facet names its exact record, by link, and filters by its exact UID.
    await open(board, verify(A, `?facets=verifier_card_uid${window}`));
    const record = page.getByRole('list', { name: 'Verifier records' }).getByRole('link', { name: `${A.verifier}@1.0.0` });
    await eventually(() => record.count()).toBe(1);
    const uid = await record.getAttribute('title');
    expect(uid).toBeTruthy();
    await record.click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/cards/detail`);
    const card = new URL(page.url()).searchParams;
    expect([card.get('kind'), card.get('name'), card.get('version'), card.get('uid')]).toEqual(['Verifier', A.verifier, '1.0.0', uid]);
    await page.goBack();
    await eventually(() => facetCounts(page)).toEqual(expect.arrayContaining([`${A.verifier}@1.0.0 70`]));
    await page.getByRole('button', { name: new RegExp(`^${A.verifier}@1\\.0\\.0\\b`) }).first().click();
    await eventually(() => JSON.parse(new URL(page.url()).searchParams.get('where') ?? '[]')).toEqual([{ column: 'verifier_card_uid', value: uid }]);
    await eventually(() => page.locator('main').innerText()).toContain('70 in range');
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}, timeout);


/** Run `sql` with `params` through the Query workbench's run operation as `context`'s session in `tenant`, outside any counted interval: its rows by column name. */
async function s5Rows(context: BrowserContext, tenant: Tenant, sql: string, params: readonly (string | number | boolean | null)[]) {
  const { status, text } = await send(context, 'POST', fixture.origin, `/t/${tenant.key}/query/api/run`, JSON.stringify({ sql, params: JSON.stringify(params), limit: '1000' }));
  expect(status, text).toBe(200);
  const { result } = JSON.parse(text) as { result: { columns: { name: string }[]; rows: unknown[][] } };
  return result.rows.map((row) => Object.fromEntries(result.columns.map((column, index) => [column.name, row[index]])));
}

/** An instant as comparable text: the list shows each row's recorded time, and both sides may spell it differently. */
const s5Instant = (value: unknown) => {
  const at = Date.parse(String(value));
  return Number.isNaN(at) ? String(value) : String(at);
};

/**
 * The Verify list's shown executions by ID, in order: the route's rows, which
 * the table shows by recorded time alone. While the table shows other times
 * than the route read, the answer names that, so `eventually` waits for both.
 */
const s5Shown = async (page: Page) => {
  const read = await page.evaluate(() => {
    type Rows = { columns: { name: string }[]; rows: unknown[][] };
    const router = (globalThis as unknown as { __reactRouterDataRouter?: { state: { loaderData: Record<string, { list?: { result: { state: string; data?: { rows: Rows } } } }> } } }).__reactRouterDataRouter;
    const result = router?.state.loaderData['routes/tenant-verify']?.list?.result;
    if (result?.state !== 'populated' || !result.data) return [];
    const { columns, rows } = result.data.rows;
    const [id, at] = ['execution_id', 'recorded_at'].map((name) => columns.findIndex((column) => column.name === name));
    return rows.map((row) => [String(row[id]), String(row[at])]);
  });
  const shown = (await executionTimes(page)).map(s5Instant);
  return JSON.stringify(read.map(([, at]) => s5Instant(at))) === JSON.stringify(shown) ? read.map(([id]) => id) : [`the table shows ${shown.length} rows the route did not read`];
};

/** The two chart headlines of the Verify timelines: each chart's total executions. */
const s5Headlines = (page: Page) => page.getByRole('region', { name: 'Timelines' }).locator('span[class*="text-[15px]"]').allInnerTexts();

/** Sign `page` in to `tenant` by password as `username`, landing on `next`: a new browser session in the same tab. */
async function s5SignIn(page: Page, tenant: Tenant, username: string, next: string) {
  await page.goto(`${fixture.origin}/t/${tenant.key}/login?next=${encodeURIComponent(next)}`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password').fill(fixture.humanPassword);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  const expected = new URL(next, fixture.origin);
  await page.waitForURL((url) => url.href === expected.href);
}

test('verify searches all panels and restores applied SQL', async () => {
  const board = await signedIn();
  const { page, context } = board;
  // One fixed window over every seeded execution, so the WHERE expression is the only input each case changes.
  const window = `&from=${new Date(Number(BigInt(fixture.seededAt) / 1_000_000n) - 3_600_000).toISOString()}&to=${new Date(Date.now() + 300_000).toISOString()}`;
  const facet = (uid: string) => `where=${encodeURIComponent(JSON.stringify([{ column: 'verifier_card_uid', value: uid }]))}`;
  const where = page.getByLabel('WHERE');
  const apply = () => page.getByRole('button', { name: 'Apply', exact: true }).click();
  const main = () => page.locator('main').innerText();
  try {
    // A: the oracle is the input records themselves, never a filtered page.
    const seeded = await s5Rows(context, A, 'SELECT execution_id, recorded_at, verifier_card_uid FROM bifrost.verification.execution_inputs WHERE subject_card_uid = $1 AND origin = $2', [A.prompt, 'direct']);
    expect(seeded).toHaveLength(70);
    const verifiers = [...new Set(seeded.map((row) => String(row.verifier_card_uid)))];
    expect(verifiers).toHaveLength(1);
    expect(new Set(seeded.map((row) => String(row.execution_id))).size).toBe(70);
    const known = String(seeded[0].execution_id);
    // Executions seeded in one burst may share a recorded instant, so each is compared by its ID.
    const expected = seeded.filter((row) => row.execution_id !== known).map((row) => String(row.execution_id));
    expect(expected).toHaveLength(69);

    // The exact Verifier facet and the expression together: 69 rows, 50 then 19, and every panel counts the same 69.
    await open(board, verify(A, `?${facet(verifiers[0])}&facets=verifier_card_uid${window}`));
    await eventually(main).toContain('70 in range');
    const expression = `origin = 'direct' AND execution_id <> '${known}'`;
    await where.fill(expression);
    let mark = proxy.seen.length;
    board.requests.length = 0;
    await apply();
    await eventually(main).toContain('69 in range');
    await eventually(() => s5Shown(page).then((shown) => shown.length)).toBe(50);
    await eventually(() => s5Headlines(page)).toEqual(['69', '69']);
    await board.idle();
    expect(new URL(page.url()).searchParams.get('where_sql')).toBe(expression);
    // List, both charts and every open facet ran with the known ID bound, never written into the SQL.
    const queries = proxy.seen.slice(mark).filter((entry) => isQuery(entry.path));
    expect(queries.map(kind).sort()).toEqual(['chart', 'chart', 'facet:status', 'facet:verdict', 'facet:verifier_card_uid', 'list']);
    for (const entry of queries) {
      expect(entry.sql).not.toContain(known);
      expect(entry.params).toContain(known);
      expect(entry.status).toBe(200);
    }
    expect(await facetCounts(page)).toEqual(expect.arrayContaining(['alpha-verifier@1.0.0 69']));
    const first = await s5Shown(page);
    await step(board, () => page.getByRole('button', { name: 'Older ›' }).click(), () => eventually(() => s5Shown(page).then((shown) => shown.length)).toBe(19));
    const rest = await s5Shown(page);
    expect([...first, ...rest].sort()).toEqual([...expected].sort());

    // Back restores the first page and the applied SQL; a reload keeps both.
    await page.goBack();
    await eventually(() => s5Shown(page)).toEqual(first);
    expect(await where.inputValue()).toBe(expression);
    await page.reload({ waitUntil: 'load' });
    await board.idle();
    expect(await where.inputValue()).toBe(expression);
    expect(await s5Shown(page)).toEqual(first);

    // An invalid edit is refused inline: the URL and the last results stay, and nothing is read.
    const applied = page.url();
    await where.fill(`${expression} AND`);
    const refused = await step(board, apply, () => eventually(() => page.getByRole('alert').filter({ hasText: /./ }).count()).toBeGreaterThan(0));
    expect(refused).toEqual({ browser: [], upstream: [] });
    expect(page.url()).toBe(applied);
    expect(await s5Shown(page)).toEqual(first);

    // Clear SQL drops only the expression: the Verifier facet stays and paging starts over.
    await step(board, () => page.getByRole('button', { name: 'Clear SQL' }).click(), () => eventually(main).toContain('70 in range'));
    const cleared = new URL(page.url()).searchParams;
    expect(cleared.get('where_sql')).toBeNull();
    expect(cleared.get('where')).toContain(verifiers[0]);
    expect(['after', 'before'].some((key) => cleared.has(key))).toBe(false);
    expect(await where.inputValue()).toBe('');

    // A malformed deep link shows a correctable error and reads nothing: no list, support or previous rows.
    mark = proxy.seen.length;
    board.requests.length = 0;
    await open(board, verify(A, `?where_sql=${encodeURIComponent("origin = 'direct'; SELECT 1")}${window}`));
    expect(await main()).toContain('input.where_sql');
    expect(await executionTimes(page)).toEqual([]);
    expect(proxy.seen.slice(mark).filter((entry) => isQuery(entry.path))).toEqual([]);
    expect(board.requests.filter((path) => path.includes('/support'))).toEqual([]);

    // B: the pending second-generation member stays visible under its Verifier facet and `verdict IS NULL`.
    const members = await s5Rows(
      context,
      B,
      'SELECT i.execution_id, i.recorded_at, i.verifier_card_uid, p.head_sha FROM bifrost.verification.execution_inputs i JOIN bifrost.github.pull_request_reviews p ON p.execution_id = i.execution_id',
      [],
    );
    const pending = members.find((row) => row.head_sha === fixture.pullHeads[1]);
    expect(pending, JSON.stringify(members)).toBeTruthy();
    const ofVerifier = members.filter((row) => row.verifier_card_uid === pending!.verifier_card_uid).map((row) => String(row.execution_id));
    await open(board, verify(B, `?${facet(String(pending!.verifier_card_uid))}${window}`));
    await where.fill('verdict IS NULL');
    await step(board, apply, () => eventually(() => s5Shown(page)).toContain(String(pending!.execution_id)));
    // The cancelled first generation may match too; nothing outside that Verifier's members does.
    for (const shown of await s5Shown(page)) expect(ofVerifier).toContain(shown);
  } finally {
    proxy.releaseAll();
    await context.close();
  }
  await s5ScopedViewer();
}, 4 * timeout);

/** FIND-TASK-001-4: a viewer scoped to B's Prompt family, signed in over a full reader in the same tab, sees and counts only its own executions. */
async function s5ScopedViewer() {
  const board = await signedIn();
  const { page, context } = board;
  const window = `&from=${new Date(Number(BigInt(fixture.seededAt) / 1_000_000n) - 3_600_000).toISOString()}&to=${new Date(Date.now() + 300_000).toISOString()}`;
  const kinds = "subject_kind IN ('Prompt','Repository')";
  const at = verify(B, `?where_sql=${encodeURIComponent(kinds)}&facets=verifier_card_uid,subject_name${window}`);
  const username = `beta-prompt-viewer-${crypto.randomUUID().slice(0, 8)}`;
  const main = () => page.locator('main').innerText();
  const sorted = (values: readonly string[]) => [...values].sort();
  try {
    const created = await api(B, 'POST', '/principals/users', {
      username,
      password: fixture.humanPassword,
      assignments: [{ role: 'viewer', scope: { card: { family: { kind: 'Prompt', name: 'beta-prompt' } } } }],
    });
    expect(created.status, JSON.stringify(created.body)).toBeLessThan(300);

    // The full reader sees three direct Prompt executions and both pull request members.
    const all = await s5Rows(context, B, 'SELECT execution_id, recorded_at, subject_kind FROM bifrost.verification.execution_inputs WHERE subject_kind IN ($1, $2)', ['Prompt', 'Repository']);
    const prompts = all.filter((row) => row.subject_kind === 'Prompt');
    expect(prompts).toHaveLength(3);
    expect(all.filter((row) => row.subject_kind === 'Repository')).toHaveLength(2);
    await open(board, at);
    await eventually(() => s5Shown(page).then(sorted)).toEqual(sorted(all.map((row) => String(row.execution_id))));
    await eventually(() => s5Headlines(page)).toEqual(['5', '5']);
    expect(await facetCounts(page)).toEqual(expect.arrayContaining(['beta-prompt 3', 'policy 2']));

    // A full reader's support read has been answered upstream, and that answer is held across the identity change.
    const late = proxy.gate((entry) => isQuery(entry.path) && kind(entry) === 'facet:service_name');
    const more = new URL(`${fixture.origin}${at}`);
    more.searchParams.set('facets', 'verifier_card_uid,subject_name,service_name');
    await route(page, more.pathname + more.search);
    expect((await late.arrived).status).toBe(200);

    // The viewer, by a fresh password sign-in in the same tab.
    await s5SignIn(page, B, username, at);
    await board.idle();
    await page.getByRole('button', { name: `Signed in as ${username}`, exact: true }).waitFor({ state: 'visible' });
    // Before counting anything the page shows, the viewer's own direct query sees the three Prompt executions only.
    const visible = await s5Rows(context, B, 'SELECT execution_id, recorded_at, subject_kind FROM bifrost.verification.execution_inputs WHERE subject_kind IN ($1, $2)', ['Prompt', 'Repository']);
    expect(sorted(visible.map((row) => String(row.execution_id))), 'the scoped viewer query differs: identify the fixture or server boundary').toEqual(sorted(prompts.map((row) => String(row.execution_id))));
    const own = sorted(prompts.map((row) => String(row.execution_id)));

    // Entry: exactly those rows, and support counting only them.
    const viewerSees = async () => {
      await eventually(() => s5Shown(page).then(sorted)).toEqual(own);
      await eventually(() => s5Headlines(page)).toEqual(['3', '3']);
      const counts = await facetCounts(page);
      expect(counts).toEqual(expect.arrayContaining(['beta-prompt 3']));
      expect(counts.join('\n')).not.toMatch(/policy|pr-review/);
      expect(await main()).not.toMatch(/policy|pr-review/);
    };
    await viewerSees();

    // The full reader's late answer never becomes the viewer's.
    late.release();
    await board.idle();
    await viewerSees();

    // Regrouped by Card, the only group is the Prompt's; refreshed, support still counts the viewer's rows.
    await page.getByRole('group', { name: 'Group by' }).getByRole('button', { name: 'Card', exact: true }).click();
    await eventually(() => new URL(page.url()).searchParams.get('group')).toBe('subject_name');
    await eventually(() => page.locator('main tbody th strong').allInnerTexts()).toEqual(['beta-prompt']);
    expect(sorted(await s5Shown(page))).toEqual(own);
    await page.reload({ waitUntil: 'load' });
    await board.idle();
    await viewerSees();
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}


/** Home's twelve observed Services read, its one trend read of exactly those names, and its failed-executions list, by their fixed SQL. */
const S7_SERVICES = 'ORDER BY errors DESC, operations DESC';
const S7_TRENDS = 'GROUP BY service_name, at';

/** A server-rendered document's text with React's adjacent-text separators removed, so composed phrases read as the page shows them. */
const s7Text = (html: string) => html.replace(/<!-- -->/g, '');

/** The upstream queries since `mark` whose SQL contains `needle`. */
const s7Queries = (mark: number, needle: string) => proxy.seen.slice(mark).filter((entry) => isQuery(entry.path) && (entry.sql ?? '').includes(needle));


/**
 * Run `act` while the proxy answers the upstream requests `refuses` names
 * with a `status` problem in place of the server's reply; every other
 * request passes through unchanged, and every one stays recorded.
 */
async function s7Refusing<T>(refuses: (method: string, path: string, sql: string) => boolean, status: number, act: () => Promise<T>): Promise<T> {
  const body =
    status === 403
      ? { type: 'about:blank', code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied', status, detail: 'refused for this check' }
      : { type: 'about:blank', code: 'WYRD_INTERNAL_500', title: 'Internal error', status, detail: 'failed for this check' };
  // A section reads each of its operations at most a few times per document; every match is answered at once.
  for (let index = 0; index < 4; index += 1) proxy.gate((entry) => refuses(entry.method, entry.path, entry.sql ?? ''), { status, body }).release();
  try {
    return await act();
  } finally {
    proxy.releaseAll();
  }
}

test('home streams independent results and links exact records', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const home = `/t/${A.key}`;
  const selection = new RegExp(`^${v1(A, '/analytics/home')}$`);
  const starters = new RegExp(`^${v1(A, '/analytics/dashboards/execute')}$`);
  const inventoryPath = new RegExp(`^${v1(A, '/cards/inventory')}$`);
  const lookup = new RegExp(`^${v1(A, '/cards/lookup')}$`);
  let clock: { stop: () => void; browser?: Browser; dir: string } | undefined;
  try {
    // A's Home is unset. Inventory is held: the failures and Services sections arrive in the document before it.
    // The signed-in page's own Home reads settle first, so the gate holds this document's inventory.
    await board.idle();
    let mark = proxy.seen.length;
    const inventory = proxy.gate((entry) => entry.method === 'GET' && inventoryPath.test(entry.path));
    const streamed = await streamedDocument(context, home);
    await inventory.arrived;
    await eventually(() => /aria-label="Failed executions"/.test(streamed.text()) && /aria-label="Observed services"/.test(streamed.text()), { timeout: 4_000 }).toBe(true);
    expect(streamed.status()).toBe(200);
    expect(streamed.text()).toContain('Reading Cards…');
    expect(streamed.text()).not.toContain('aria-label="Cards by kind"');
    inventory.release();
    await streamed.done;
    expect(streamed.text()).toContain('aria-label="Cards by kind"');
    expect(s7Text(streamed.text())).toMatch(/\d+ registered cards/);
    // One selection lookup, then one starter execution; each other section read once, the labels in one lookup.
    const [selected] = upstreamSince(mark, 'GET', selection);
    const [started] = upstreamSince(mark, 'POST', starters);
    expect(upstreamSince(mark, 'GET', selection)).toHaveLength(1);
    expect(upstreamSince(mark, 'POST', starters)).toHaveLength(1);
    expect(selected.done!).toBeLessThan(started.seq);
    expect(upstreamSince(mark, 'GET', inventoryPath)).toHaveLength(1);
    expect(upstreamSince(mark, 'POST', lookup)).toHaveLength(1);
    expect(s7Queries(mark, S7_SERVICES)).toHaveLength(1);
    expect(s7Queries(mark, S7_TRENDS)).toHaveLength(1);

    // One section fails at a time; it names its own problem, its summary never reads as healthy, and its siblings stay.
    const failures = (sql: string) => /\bverdict\b/.test(sql) && !sql.includes('date_bin');
    const cases = [
      { name: 'inventory', status: 403, refuses: (method: string, path: string) => method === 'GET' && inventoryPath.test(path), shows: 'No access to Cards', never: /\d+ registered cards/, keeps: ['aria-label="Failed executions"', 'aria-label="Observed services"'] },
      { name: 'services', status: 403, refuses: (_: string, path: string, sql: string) => isQuery(path) && sql.includes(S7_SERVICES), shows: 'No access to Services', never: /\d+ observed services?/, keeps: ['aria-label="Failed executions"', 'aria-label="Cards by kind"'] },
      { name: 'failures', status: 500, refuses: (_: string, path: string, sql: string) => isQuery(path) && failures(sql), shows: 'Failed verifications could not be read', never: /No failed verifications|failed verifications? in the last/, keeps: ['aria-label="Observed services"', 'aria-label="Cards by kind"'] },
      { name: 'selection', status: 403, refuses: (method: string, path: string) => method === 'GET' && selection.test(path), shows: 'Reset to starters', never: /Service operations · per bucket/, keeps: ['aria-label="Failed executions"', 'aria-label="Observed services"', 'aria-label="Cards by kind"'] },
    ];
    for (const each of cases) {
      mark = proxy.seen.length;
      const html = s7Text((await s7Refusing(each.refuses, each.status, () => documentOf(context, home))).html);
      expect(html, each.name).toContain(each.shows);
      expect(html, each.name).not.toMatch(each.never);
      for (const kept of each.keeps) expect(html, `${each.name} keeps ${kept}`).toContain(kept);
      if (each.name === 'services') expect(s7Queries(mark, S7_TRENDS), 'no trend read without Services').toHaveLength(0);
      if (each.name === 'failures') expect(upstreamSince(mark, 'POST', lookup), 'no label lookup without failures').toHaveLength(0);
      if (each.name === 'selection') expect(upstreamSince(mark, 'POST', starters), 'no execution for a refused selection').toHaveLength(0);
    }

    // Real empty Services: a second production BFF whose clock reads an hour before the seed, so `last=15m` ends before
    // the first seeded root. The Wyrd server's clock is unchanged; a separate Chromium carries this context's sign-in.
    const seededMs = Number(BigInt(fixture.seededAt) / 1_000_000n);
    const frozen = seededMs - 3_600_000;
    const dir = await mkdtemp(join(tmpdir(), 'wyrd-home-clock-'));
    const preload = join(dir, 'freeze.mjs');
    await writeFile(preload, 'const frozen = Number(process.env.WYRD_TEST_FROZEN_MS);\nDate.now = () => frozen;\n');
    const port = await new Promise<number>((resolve) => {
      const probe = createServer().listen(0, '127.0.0.1', () => {
        const { port } = probe.address() as AddressInfo;
        probe.close(() => resolve(port));
      });
    });
    const upstream = `http://127.0.0.1:${(proxy.server.address() as AddressInfo).port}`;
    const child = spawn('node', ['--import', pathToFileURL(preload).href, 'build/index.js'], {
      env: { ...process.env, HOST: '127.0.0.1', PORT: String(port), ORIGIN: fixture.origin, WYRD_SERVER_URL: upstream, WYRD_TEST_FROZEN_MS: String(frozen) },
      stdio: ['ignore', 'pipe', 'inherit'],
    });
    clock = { stop: () => child.kill(), dir };
    await new Promise<void>((resolve, reject) => {
      child.stdout.on('data', (chunk: Buffer) => /listening on/i.test(chunk.toString()) && resolve());
      child.once('exit', (code) => reject(new Error(`the frozen-clock BFF exited with ${code} before listening`)));
    });
    clock.browser = await chromium.launch({ args: [`--host-rules=MAP ${new URL(fixture.origin).host} 127.0.0.1:${port}`] });
    const early = await (await clock.browser.newContext({ ...browserContext, storageState: await context.storageState() })).newPage();
    mark = proxy.seen.length;
    await early.goto(`${fixture.origin}${home}?last=15m`, { waitUntil: 'load' });
    await eventually(() => early.locator('main').innerText()).toContain('No services reported telemetry in this window.');
    const [empty, ...again] = s7Queries(mark, S7_SERVICES);
    expect(again).toHaveLength(0);
    expect(empty.status).toBe(200);
    const [from, to] = (empty.params ?? []) as string[];
    const firstRoot = seededMs - 30_000 * A.records;
    expect(Date.parse(to) - Date.parse(from)).toBe(15 * 60_000);
    expect(Date.parse(to)).toBeLessThan(firstRoot);
    expect(await early.locator('main').innerText()).toContain('0 observed services');
    expect(s7Queries(mark, S7_TRENDS)).toHaveLength(0);
    await clock.browser.close();
    clock.stop();

    // Two Services: A gains a second root span of its own Service, and Home waits until it lists both.
    const second = `alpha-home-${crypto.randomUUID().slice(0, 8)}`;
    const trace = crypto.randomUUID().replace(/-/g, '');
    const start = BigInt(Date.now()) * 1_000_000n;
    const sent = await fetch(`${fixture.server}/v1/traces`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-wyrd-api-key': A.adminKey },
      body: JSON.stringify({
        resourceSpans: [
          {
            resource: { attributes: [{ key: 'service.name', value: { stringValue: second } }] },
            scopeSpans: [{ scope: { name: 'board' }, spans: [{ traceId: trace, spanId: trace.slice(0, 16), name: `${second}-root`, kind: 2, startTimeUnixNano: String(start), endTimeUnixNano: String(start + 1_000_000n), status: { code: 1 } }] }],
          },
        ],
      }),
    });
    expect(sent.ok).toBe(true);
    await eventually(async () => (await documentOf(context, home)).html.includes(second), { timeout: 60_000 }).toBe(true);
    mark = proxy.seen.length;
    expect(s7Text((await documentOf(context, home)).html)).toContain('2 observed services');
    expect(s7Queries(mark, S7_SERVICES)).toHaveLength(1);
    const trends = s7Queries(mark, S7_TRENDS);
    expect(trends).toHaveLength(1);
    expect((trends[0].params ?? []).slice(3).sort()).toEqual([A.service, second].sort());

    // A prerelease beside the stable versions: the kind link includes it, and Recently registered opens that exact version.
    const declared = await api<{ outcomes: { card_ref: { uid: string } }[] }>(A, 'POST', '/cards', {
      submissions: [{ apiVersion: 'wyrd/v1', kind: 'Prompt', metadata: { name: `${A.service}-prompt`, version: '3.0.0-rc.1' }, spec: { provider: 'openai', model: 'gpt-4o', messages: [{ role: 'user', content: '3.0.0-rc.1' }] }, artifacts: [] }],
    });
    expect(declared.status).toBeLessThan(300);
    const uid = declared.body.outcomes[0].card_ref.uid;
    await open(board, home);
    await page.getByRole('list', { name: 'Cards by kind' }).getByRole('link', { name: 'Prompt', exact: true }).click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/cards`);
    expect([new URL(page.url()).searchParams.get('kind'), new URL(page.url()).searchParams.get('prerelease')]).toEqual(['Prompt', '1']);
    await eventually(() => page.locator(`main [title="${uid}"]`).count()).toBeGreaterThan(0);
    await page.goBack();
    await eventually(() => new URL(page.url()).pathname).toBe(home);
    await page.getByRole('list', { name: 'Recently registered' }).getByRole('listitem').filter({ hasText: '3.0.0-rc.1' }).getByRole('link').click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/cards/detail`);
    const detail = new URL(page.url()).searchParams;
    expect([detail.get('kind'), detail.get('name'), detail.get('version'), detail.get('uid')]).toEqual(['Prompt', `${A.service}-prompt`, '3.0.0-rc.1', uid]);
    await eventually(() => page.locator('main').innerText()).toContain('3.0.0-rc.1');
    await page.goBack();
    await eventually(() => new URL(page.url()).pathname).toBe(home);

    // A failed row opens its own execution.
    const failedRow = page.getByRole('list', { name: 'Failed executions' }).getByRole('link').first();
    const execution = decodeURIComponent((await failedRow.getAttribute('href'))!.split('/').pop()!);
    await failedRow.click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/verify/executions/${encodeURIComponent(execution)}`);
    await eventually(() => page.locator('main').innerText()).toMatch(/failed/i);
    await page.goBack();
    await eventually(() => new URL(page.url()).pathname).toBe(home);
    await board.idle();

    // Services' Open in Query carries the executed SQL and its ordered typed binds, and Run executes exactly them.
    mark = proxy.seen.length;
    await open(board, home);
    const [source] = s7Queries(mark, S7_SERVICES);
    const href = new URL((await page.getByRole('link', { name: 'Open in Query →' }).getAttribute('href'))!, fixture.origin);
    expect(href.searchParams.get('sql')).toBe(source.sql);
    expect(JSON.parse(href.searchParams.get('params')!)).toEqual(source.params);
    await page.getByRole('link', { name: 'Open in Query →' }).click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/query`);
    mark = proxy.seen.length;
    await page.getByRole('button', { name: /^Run/ }).click();
    await eventually(() => s7Queries(mark, S7_SERVICES).length).toBe(1);
    const [ran] = s7Queries(mark, S7_SERVICES);
    expect([ran.sql, ran.params]).toEqual([source.sql, source.params]);
    await page.goBack();
    await eventually(() => new URL(page.url()).pathname).toBe(home);
    await board.idle();
  } finally {
    proxy.releaseAll();
    await clock?.browser?.close();
    clock?.stop();
    if (clock) await rm(clock.dir, { recursive: true, force: true });
    await context.close();
  }
}, 4 * timeout);

test('home retries selection without duplicating creation', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const home = `/t/${A.key}`;
  const charts = page.getByRole('region', { name: 'Home charts' });
  const remove = (title: string) => charts.getByRole('button', { name: `Remove ${title}` });
  const window = 'time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz';
  const stat = (sql: string) => ({ inline: { visualization: { type: 'stat', y: 'records' }, query: { inline: { sql, parameters: [{ binding: 'range_start' }, { binding: 'range_end' }] } } } });
  const title = `home-${crypto.randomUUID().slice(0, 8)}`;
  const selectionPut = new RegExp(`^${v1(A, '/analytics/home')}$`);
  const assets = new RegExp(`^${v1(A, '/analytics/assets')}$`);
  try {
    expect((await api(A, 'DELETE', '/analytics/home')).status).toBeLessThan(300);
    // A dashboard of this test's own, so no other journey's dashboard changes.
    const created = await api<{ summary: { id: string } }>(A, 'POST', '/analytics/assets', {
      title,
      definition: {
        kind: 'dashboard',
        spec: {
          default_range: { last: '1h' },
          panels: [
            { id: 'total', title: 'Records in range', layout: { x: 0, y: 0, w: 6, h: 6 }, chart: stat(`SELECT count(*) AS records FROM bifrost.logs.records WHERE ${window}`) },
            { id: 'errors', title: 'Errors in range', layout: { x: 6, y: 0, w: 6, h: 6 }, chart: stat(`SELECT count(*) AS records FROM bifrost.logs.records WHERE ${window} AND severity_text = 'ERROR'`) },
          ],
        },
      },
    });
    expect(created.status).toBeLessThan(300);
    const id = created.body.summary.id;
    const asset = new RegExp(`^${v1(A, `/analytics/assets/${id}`)}$`);

    // Show on Home from the dashboard's own page, then reload Home: it shows that dashboard.
    await open(board, `/t/${A.key}/observe/dashboards/${id}`);
    let mark = proxy.seen.length;
    await page.getByRole('button', { name: 'Show on Home' }).click();
    await eventually(() => page.locator('main').innerText()).toContain('Home now shows this dashboard.');
    expect(upstreamSince(mark, 'PUT', selectionPut)).toHaveLength(1);
    await open(board, home);
    await page.reload({ waitUntil: 'load' });
    await eventually(() => charts.innerText()).toContain(`Your charts · ${title}`);
    const revision = Number(/revision (\d+)/.exec(await charts.innerText())![1]);
    expect(await remove('Records in range').count()).toBe(1);
    expect(await remove('Errors in range').count()).toBe(1);

    // A second tab revises first; this tab's edit on the older revision is refused and keeps its draft until Reload.
    const other = await context.newPage();
    await other.goto(`${fixture.origin}${home}`, { waitUntil: 'load' });
    const otherCharts = other.getByRole('region', { name: 'Home charts' });
    await eventually(() => otherCharts.innerText()).toContain(`revision ${revision}`);
    mark = proxy.seen.length;
    await otherCharts.getByRole('button', { name: 'Remove Errors in range' }).click();
    await eventually(() => otherCharts.innerText()).toContain(`revision ${revision + 1}`);
    await remove('Records in range').click();
    await eventually(() => charts.innerText()).toContain(`Revision ${revision} is no longer current. Your layout of 1 chart is kept here`);
    expect(upstreamSince(mark, 'PUT', asset)).toHaveLength(2);
    expect(upstreamSince(mark, 'POST', assets)).toHaveLength(0);
    expect(await remove('Records in range').isDisabled()).toBe(true);
    await charts.getByRole('button', { name: 'Reload charts' }).click();
    await eventually(() => charts.innerText()).toContain(`revision ${revision + 1}`);
    expect(await remove('Errors in range').count()).toBe(0);
    expect(await remove('Records in range').isDisabled()).toBe(false);
    await other.close();

    // Removing the last chart saves an empty layout, which runs nothing and stays empty on reload.
    mark = proxy.seen.length;
    await remove('Records in range').click();
    await eventually(() => charts.innerText()).toContain('Your Home layout is empty.');
    expect(upstreamSince(mark, 'PUT', asset)).toHaveLength(1);
    expect(upstreamSince(mark, 'POST', /\/execute$/)).toHaveLength(0);
    mark = proxy.seen.length;
    await page.reload({ waitUntil: 'load' });
    await eventually(() => charts.innerText()).toContain(`revision ${revision + 2}`);
    expect(await charts.innerText()).toContain('Your Home layout is empty.');
    expect(upstreamSince(mark, 'POST', /\/execute$/)).toHaveLength(0);

    // Reset clears the selection alone; the dashboard is kept.
    mark = proxy.seen.length;
    await charts.getByRole('button', { name: 'Reset to starters' }).click();
    await eventually(() => charts.innerText()).toContain('Home shows its starter charts again. Your dashboard is kept.');
    expect(upstreamSince(mark, 'DELETE', selectionPut)).toHaveLength(1);
    expect(upstreamSince(mark, 'DELETE', asset)).toHaveLength(0);
    expect((await api(A, 'GET', `/analytics/assets/${id}`)).status).toBe(200);
    await eventually(() => remove('Completed verifications · by verdict').count()).toBe(1);

    // Editing the starters creates one dashboard; its selection is refused, and the retry selects it alone.
    mark = proxy.seen.length;
    await s7Refusing(
      (method, path) => method === 'PUT' && selectionPut.test(path),
      403,
      async () => {
        await remove('Completed verifications · by verdict').click();
        await eventually(() => charts.getByRole('button', { name: 'Select it again' }).count()).toBe(1);
      },
    );
    expect(upstreamSince(mark, 'POST', assets)).toHaveLength(1);
    const unselected = /saved as dashboard\s+(\S+),/.exec(await charts.innerText())![1];
    expect(await remove('Service operations · per bucket').isDisabled()).toBe(true);
    mark = proxy.seen.length;
    await charts.getByRole('button', { name: 'Select it again' }).click();
    await eventually(() => charts.innerText()).toContain('Your charts · Home');
    expect(upstreamSince(mark, 'POST', assets)).toHaveLength(0);
    const retried = upstreamSince(mark, 'PUT', selectionPut);
    expect(retried).toHaveLength(1);
    expect(retried[0].status).toBeLessThan(300);
    await page.reload({ waitUntil: 'load' });
    await eventually(() => charts.innerText()).toContain('Your charts · Home');
    expect(await remove('Service operations · per bucket').count()).toBe(1);
    expect(await remove('Completed verifications · by verdict').count()).toBe(0);
    expect(await charts.getByRole('link', { name: 'Edit or copy →' }).getAttribute('href')).toBe(`/t/${A.key}/observe/dashboards/${encodeURIComponent(unselected)}`);
  } finally {
    await api(A, 'DELETE', '/analytics/home');
    await context.close();
  }
}, 2 * timeout);


/** A name no other journey or rerun uses, for records this journey seeds. */
const s6Tag = () => `s6${Date.now().toString(36)}${Math.random().toString(36).slice(2, 6)}`;

/** `length` random lowercase hex digits: an OTLP trace (32) or span (16) id. */
const s6Hex = (length: number) => Array.from({ length }, () => Math.floor(Math.random() * 16).toString(16)).join('');

/** Write one OTLP/JSON export of `signal` as `tenant`, as an exporter would. */
async function s6Otlp(tenant: Tenant, signal: 'traces' | 'logs' | 'metrics', body: unknown) {
  const response = await fetch(`${fixture.server}/v1/${signal}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-wyrd-api-key': tenant.adminKey },
    body: JSON.stringify(body),
  });
  expect(response.ok, `${signal} ingest answered ${response.status}`).toBe(true);
}

/** Run `sql` with `params` as `tenant`'s admin, outside any counted interval, and return the answer's raw text. */
async function s6Query(tenant: Tenant, sql: string, params: unknown[]) {
  const response = await fetch(`${fixture.server}${v1(tenant, '/query')}`, {
    method: 'POST',
    headers: { 'x-wyrd-access-token': `Bearer ${await adminToken(tenant)}`, 'content-type': 'application/json' },
    body: JSON.stringify({ sql, params }),
  });
  expect(response.ok, `query answered ${response.status}`).toBe(true);
  return response.text();
}

/** Wait until `sql` over `params` returns every one of `values`. */
const s6Visible = (tenant: Tenant, sql: string, params: unknown[], values: readonly string[]) =>
  eventually(() => s6Query(tenant, sql, params).then((text) => values.filter((value) => !text.includes(value))), { timeout: 30_000 }).toEqual([]);

/** The trace page's and record reads' upstream queries since `mark`: the waterfall, a span's detail, a log record's detail and list reads. */
function s6Reads(mark: number) {
  const sql = proxy.seen.slice(mark).flatMap((entry) => (isQuery(entry.path) ? [entry] : []));
  return {
    waterfall: sql.filter((entry) => /AS parent_span_id/.test(entry.sql ?? '') && (entry.sql ?? '').includes('bifrost.traces.spans')).length,
    span: sql.filter((entry) => (entry.sql ?? '').startsWith('SELECT * FROM bifrost.traces.spans')).length,
    log: sql.filter((entry) => (entry.sql ?? '').startsWith('SELECT * FROM bifrost.logs.records')).length,
    list: sql.filter((entry) => kind(entry) === 'list').length,
  };
}

/** Record `page`'s requests to the trace page and the single-record resource, as path and search. */
function s6RecordRequests(page: Page) {
  const seen: string[] = [];
  page.on('request', (request) => {
    const url = new URL(request.url());
    if (url.origin === fixture.origin && /\/observe\/(span|traces\/)/.test(url.pathname)) seen.push(url.pathname + url.search);
  });
  return seen;
}

test('trace selection and correlated logs stay scoped', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const tag = s6Tag();
  const service = `${tag}-svc`;
  // Two traces whose roots share one span ID; each has a child, and each root has its own logs.
  const [t1, t2, shared, c1, c2] = [s6Hex(32), s6Hex(32), s6Hex(16), s6Hex(16), s6Hex(16)];
  const now = BigInt(Date.now()) * 1_000_000n;
  const span = (traceId: string, spanId: string, name: string, offset: bigint, parentSpanId?: string) => ({
    traceId,
    spanId,
    ...(parentSpanId ? { parentSpanId } : {}),
    name,
    kind: 2,
    startTimeUnixNano: String(now - offset),
    endTimeUnixNano: String(now - offset + 5_000_000n),
    status: { code: 1 },
  });
  const log = (traceId: string, body: string, offset: bigint) => ({ timeUnixNano: String(now - offset), severityText: 'INFO', traceId, spanId: shared, body: { stringValue: body } });
  const names = { root1: `${tag}-root-1`, child1: `${tag}-child-1`, root2: `${tag}-root-2`, child2: `${tag}-child-2` };
  const bodies = { first: `${tag}-log-1a`, second: `${tag}-log-1b`, other: `${tag}-log-2` };
  const resource = { attributes: [{ key: 'service.name', value: { stringValue: service } }] };
  await s6Otlp(A, 'traces', {
    resourceSpans: [
      {
        resource,
        scopeSpans: [
          {
            scope: { name: 'board' },
            spans: [
              span(t1, shared, names.root1, 4_000_000_000n),
              span(t1, c1, names.child1, 3_999_000_000n, shared),
              span(t2, shared, names.root2, 2_000_000_000n),
              span(t2, c2, names.child2, 1_999_000_000n, shared),
            ],
          },
        ],
      },
    ],
  });
  await s6Otlp(A, 'logs', {
    resourceLogs: [{ resource, scopeLogs: [{ scope: { name: 'board' }, logRecords: [log(t1, bodies.first, 3_000_000_000n), log(t1, bodies.second, 2_900_000_000n), log(t2, bodies.other, 1_000_000_000n)] }] }],
  });
  await s6Visible(A, 'SELECT name FROM bifrost.traces.spans WHERE service_name = $1', [service], Object.values(names));
  await s6Visible(A, 'SELECT body_text FROM bifrost.logs.records WHERE service_name = $1', [service], Object.values(bodies));

  const opened = s6RecordRequests(page);
  const spansTree = page.getByRole('tree', { name: 'Spans' });
  const item = (name: string) => spansTree.getByRole('treeitem').filter({ hasText: name });
  const detailOf = (name: string) => page.getByRole('heading', { level: 3, name });
  const spanParam = () => new URL(page.url()).searchParams.get('span');
  /** Run `act` until `until` and the page settle, and return the browser's trace and record requests and the upstream reads it caused. */
  const counted = async (act: () => Promise<unknown>, until: () => Promise<unknown>) => {
    const mark = proxy.seen.length;
    opened.length = 0;
    board.requests.length = 0;
    await act();
    await until();
    await board.idle();
    return { browser: [...opened], data: [...board.requests], reads: s6Reads(mark) };
  };
  try {
    // Follow a Traces row: the trace page reads its waterfall and the row's span, together, once each.
    const list = traces(A, `&where=${encodeURIComponent(JSON.stringify([{ column: 'service_name', value: service }]))}`);
    await open(board, list);
    await eventually(() => page.locator('main tbody tr').filter({ hasText: tag }).count()).toBe(2);
    const listUrl = new URL(page.url());
    const followed = await counted(
      () => page.locator('main tbody tr').filter({ hasText: names.root1 }).locator('td').first().click(),
      async () => {
        await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/observe/traces/${t1}`);
        await eventually(() => detailOf(names.root1).count()).toBe(1);
      },
    );
    expect(followed.reads).toEqual({ waterfall: 1, span: 1, log: 0, list: 0 });
    expect(spanParam()).toBe(shared);
    expect(new URL(page.url()).searchParams.get('back')).toBe(listUrl.pathname + listUrl.search);
    // Only this trace's spans, though the other trace's root has the same span ID.
    expect(await spansTree.innerText()).toContain(names.child1);
    expect(await spansTree.innerText()).not.toContain(tag + '-root-2');
    expect(await spansTree.innerText()).not.toContain(names.child2);
    expect(await item(names.root1).getAttribute('aria-selected')).toBe('true');

    // Another span reads only its record, through the single-record resource, never the waterfall.
    const changed = await counted(() => item(names.child1).click(), () => eventually(() => detailOf(names.child1).count()).toBe(1));
    expect(spanParam()).toBe(c1);
    expect(changed.reads).toEqual({ waterfall: 0, span: 1, log: 0, list: 0 });
    expect(changed.browser).toEqual([expect.stringMatching(/\/observe\/span(\.data)?\?/)]);
    expect(changed.browser[0]).toContain(`span=${c1}`);
    expect(await item(names.child1).getAttribute('aria-selected')).toBe('true');

    // Back restores the loaded span from the page's own answer, reading nothing.
    const back = await counted(() => page.goBack(), () => eventually(() => detailOf(names.root1).count()).toBe(1));
    expect(spanParam()).toBe(shared);
    expect(back.reads).toEqual({ waterfall: 0, span: 0, log: 0, list: 0 });
    expect(back.browser).toEqual([]);
    expect(await page.locator('main').innerText()).not.toContain(names.child2);

    // Clearing shows the trace's own facts and reads nothing.
    const cleared = await counted(
      () => page.getByRole('button', { name: 'Clear selection' }).click(),
      () => eventually(() => page.getByText('Select a span to read its record.').count()).toBe(1),
    );
    expect(spanParam()).toBeNull();
    expect(cleared.reads).toEqual({ waterfall: 0, span: 0, log: 0, list: 0 });
    expect(cleared.browser).toEqual([]);

    // The shared root again, then its logs: Logs filters to this trace and this span, so the other trace's log
    // under the same span ID is not among them.
    const reselected = await counted(() => item(names.root1).click(), () => eventually(() => detailOf(names.root1).count()).toBe(1));
    expect(reselected.reads).toEqual({ waterfall: 0, span: 0, log: 0, list: 0 });
    await page.getByRole('button', { name: 'Logs for this span' }).click();
    await eventually(() => new URL(page.url()).searchParams.get('signal')).toBe('logs');
    const where = JSON.parse(new URL(page.url()).searchParams.get('where') ?? '[]') as { column: string; value: unknown }[];
    // The list's unrelated Service filter stays beside the span's trace and span clauses.
    expect(where).toEqual([{ column: 'service_name', value: service }, { column: 'trace_id', value: t1 }, { column: 'span_id', value: shared }]);
    await eventually(() => page.locator('main').innerText()).toContain(bodies.second);
    await board.idle();
    expect(await page.locator('main').innerText()).toContain(bodies.first);
    expect(await page.locator('main').innerText()).not.toContain(bodies.other);

    // Open one log, held; switch to the other; its answer shows, the held one never replaces it; close, then release.
    const row = (body: string) => page.locator('main tbody tr').filter({ hasText: body }).locator('td').first();
    const inspector = page.getByRole('complementary', { name: 'Log record' });
    const mark = proxy.seen.length;
    board.requests.length = 0;
    const first = proxy.gate((entry) => entry.sql?.startsWith('SELECT * FROM bifrost.logs.records') ?? false);
    await row(bodies.first).click();
    await first.arrived;
    await row(bodies.second).click();
    await eventually(() => inspector.innerText()).toContain(bodies.second);
    expect(await inspector.innerText()).toContain(`trace ${t1}`);
    expect(await inspector.innerText()).not.toContain(bodies.first);
    await page.getByRole('button', { name: 'Close log record' }).click();
    await eventually(() => inspector.count()).toBe(0);
    expect(new URL(page.url()).searchParams.get('log')).toBeNull();
    first.release();
    await board.idle();
    expect(await inspector.count()).toBe(0);
    // The list was never read again: each log once, and no list read by the browser or upstream.
    expect(listReads(board.requests)).toEqual([]);
    expect(s6Reads(mark)).toEqual({ waterfall: 0, span: 0, log: 2, list: 0 });
    expect(await page.locator('main').innerText()).not.toContain(bodies.other);
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}, 2 * timeout);

/** The cells of `column` (by its header's title, the column name) in the first table inside `scope`, row by row. */
const s6Column = (scope: ReturnType<Page['locator']>, column: string) =>
  scope
    .locator('table')
    .first()
    .evaluate((table, name) => {
      const at = [...table.querySelectorAll('thead th')].findIndex((th) => th.getAttribute('title') === name);
      return [...table.querySelectorAll('tbody tr')].filter((tr) => tr.querySelector('td')).map((tr) => (tr.children[at] as HTMLElement | undefined)?.innerText.trim() ?? '');
    }, column);

/** The column names the first table inside `scope` heads, in order. */
const s6Headers = (scope: ReturnType<Page['locator']>) =>
  scope
    .locator('table')
    .first()
    .evaluate((table) => [...table.querySelectorAll('thead th[title]')].map((th) => th.getAttribute('title') ?? ''));

/** The newest upstream query whose SQL reads `table` and that `kind` names `which`. */
const s6Latest = (table: string, which?: string) =>
  [...proxy.seen].reverse().find((entry) => isQuery(entry.path) && (entry.sql ?? '').includes(table) && (which === undefined || kind(entry) === which));

/** Follow `link` to Query and require it to carry exactly `source`'s SQL and ordered binds and the exact page it left. */
async function s6HandOff(page: Page, link: ReturnType<Page['locator']>, source: Upstream | undefined) {
  expect(source, 'the source read was captured').toBeTruthy();
  const from = new URL(page.url());
  await link.click();
  await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/query`);
  const query = new URL(page.url()).searchParams;
  expect(query.get('sql')).toBe(source!.sql);
  expect(JSON.parse(query.get('params') ?? 'null')).toEqual(source!.params);
  expect(query.get('back')).toBe(from.pathname + from.search);
  // Back returns to the exact list.
  await page.getByRole('link', { name: 'Back' }).click();
  await eventually(() => page.url()).toBe(from.href);
}

test('explorers preserve table controls and executed queries', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const tag = s6Tag();
  const service = `${tag}-explore`;
  const now = BigInt(Date.now()) * 1_000_000n;
  // Twelve logs of its own Service, newest first by index, alternating two levels so grouping has two groups.
  const bodies = Array.from({ length: 12 }, (_, index) => `${tag}-log-${String(index).padStart(2, '0')}`);
  await s6Otlp(A, 'logs', {
    resourceLogs: [
      {
        resource: { attributes: [{ key: 'service.name', value: { stringValue: service } }] },
        scopeLogs: [{ scope: { name: 'board' }, logRecords: bodies.map((body, index) => ({ timeUnixNano: String(now - BigInt(index + 1) * 1_000_000_000n), severityText: index % 2 ? 'WARN' : 'INFO', body: { stringValue: body } })) }],
      },
    ],
  });
  // One gauge of its own, 60 points ten seconds apart, valued by age, for more than one page of recorded points.
  const gauge = `${tag}.gauge`;
  await s6Otlp(A, 'metrics', {
    resourceMetrics: [
      {
        resource: { attributes: [{ key: 'service.name', value: { stringValue: `${tag}-metrics` } }] },
        scopeMetrics: [
          { scope: { name: 'board' }, metrics: [{ name: gauge, unit: '1', gauge: { dataPoints: Array.from({ length: 60 }, (_, index) => ({ timeUnixNano: String(now - BigInt(index + 1) * 10_000_000_000n), asDouble: index })) } }] },
        ],
      },
    ],
  });
  await s6Visible(A, 'SELECT body_text FROM bifrost.logs.records WHERE service_name = $1', [service], bodies);
  await eventually(() => s6Query(A, 'SELECT metric_name FROM bifrost.metrics.points WHERE metric_name = $1', [gauge]).then((text) => text.split(gauge).length - 1), { timeout: 30_000 }).toBeGreaterThanOrEqual(60);

  const main = page.locator('main');
  const shown = () => main.innerText().then((text) => text.match(new RegExp(`${tag}-log-\\d\\d`, 'g')) ?? []);
  const param = (name: string) => new URL(page.url()).searchParams.get(name);
  try {
    await open(board, logs(A, `&where=${encodeURIComponent(JSON.stringify([{ column: 'service_name', value: service }]))}`));
    await eventually(shown).toEqual(bodies);

    // Sort by Time, oldest first: one list read, the rows reversed.
    const sorted = await step(board, () => main.getByRole('columnheader', { name: /^Time/ }).getByRole('button').click(), () => eventually(shown).toEqual([...bodies].reverse()));
    expect(param('sort')).toBe('time_unix_nano:asc');
    expect(sorted.upstream).toEqual(['list']);

    // A refused list read shows the server's refusal in place of the rows, never the last page; the next read shows them again.
    const refusal = proxy.gate((entry) => isQuery(entry.path) && kind(entry) === 'list' && (entry.sql ?? '').includes('bifrost.logs.records'), S8_REFUSED);
    refusal.release();
    await step(board, () => page.reload({ waitUntil: 'load' }), () => eventually(() => main.innerText()).toContain('the board proxy refused this read'));
    expect((await refusal.arrived).status).toBe(403);
    expect(await shown()).toEqual([]);
    await step(board, () => page.reload({ waitUntil: 'load' }), () => eventually(shown).toEqual([...bodies].reverse()));
    expect(param('sort')).toBe('time_unix_nano:asc');

    // Group by Severity, then ungroup: the same rows, under two group headings and then none.
    const groupBy = main.getByLabel('Group by');
    await step(board, () => groupBy.selectOption('severity_text'), () => eventually(() => param('group')).toBe('severity_text'));
    const headings = () => main.locator('tbody th[colspan]').allInnerTexts();
    await eventually(() => headings().then((each) => each.length)).toBe(2);
    expect(await headings()).toEqual(expect.arrayContaining([expect.stringMatching(/^INFO\s+6$/), expect.stringMatching(/^WARN\s+6$/)]));
    expect((await shown()).sort()).toEqual([...bodies].sort());
    await step(board, () => groupBy.selectOption(''), () => eventually(() => param('group')).toBeNull());
    expect(await headings()).toEqual([]);
    await eventually(shown).toEqual([...bodies].reverse());
    expect(param('sort')).toBe('time_unix_nano:asc');

    // Choose columns: the URL keeps the choice and the order, the table heads exactly those.
    await main.getByRole('button', { name: 'Columns', exact: true }).click();
    await step(board, () => main.getByRole('checkbox', { name: 'Exception', exact: true }).uncheck(), () => eventually(() => param('columns')).not.toBeNull());
    const columns = ['time_unix_nano', 'severity_text', 'service_name', 'body_text'];
    expect(JSON.parse(param('columns')!)).toEqual(columns);
    await eventually(() => s6Headers(main)).toEqual(columns);
    await main.getByRole('button', { name: 'Columns', exact: true }).click();
    expect(param('sort')).toBe('time_unix_nano:asc');
    expect(await shown()).toEqual([...bodies].reverse());

    // Wrap and a keyboard resize stay on the page: no request of any kind.
    const wrapped = await step(board, () => main.getByRole('button', { name: 'Wrap lines' }).click(), () => eventually(() => main.getByRole('button', { name: 'Wrap lines' }).getAttribute('aria-pressed')).toBe('true'));
    expect(wrapped).toEqual({ browser: [], upstream: [] });
    const handle = main.getByRole('separator', { name: 'Resize Message' });
    const resized = await step(
      board,
      async () => {
        await handle.focus();
        await page.keyboard.press('ArrowRight');
      },
      () => eventually(() => handle.getAttribute('aria-valuenow')).not.toBeNull(),
    );
    const width = Number(await handle.getAttribute('aria-valuenow'));
    await page.keyboard.press('ArrowRight');
    await eventually(() => handle.getAttribute('aria-valuenow')).toBe(String(width + 16));
    await board.idle();
    expect(resized).toEqual({ browser: [], upstream: [] });
    expect(board.requests).toEqual([]);

    // CSV holds exactly the shown columns and rows, in the shown order.
    const [download] = await Promise.all([page.waitForEvent('download'), main.getByRole('button', { name: 'CSV', exact: true }).click()]);
    const chunks: Buffer[] = [];
    for await (const chunk of await download.createReadStream()) chunks.push(chunk as Buffer);
    const [header, ...lines] = Buffer.concat(chunks).toString('utf8').split('\r\n');
    expect(header).toBe(columns.join(','));
    expect(lines.map((line) => line.split(',')[3])).toEqual(await s6Column(main, 'body_text'));
    expect(lines.map((line) => line.split(',')[3])).toEqual([...bodies].reverse());
    expect(lines.map((line) => line.split(',')[1])).toEqual(await s6Column(main, 'severity_text'));
    expect(lines.every((line) => line.split(',')[2] === service)).toBe(true);

    // Open in Query carries the list's executed SQL and binds, exactly as sent upstream, and returns here.
    await s6HandOff(page, main.getByRole('link', { name: 'Open in Query ↗' }), s6Latest('bifrost.logs.records', 'list'));
    await eventually(shown).toEqual([...bodies].reverse());
    expect(JSON.parse(param('columns')!)).toEqual(columns);
    await board.idle();

    // Metrics: the selected gauge's chart hands off its own executed plan.
    await open(board, `/t/${A.key}/observe?signal=metrics`);
    const mark = proxy.seen.length;
    await page.getByRole('list', { name: 'Metric names' }).getByRole('link').filter({ hasText: gauge }).click();
    const chart = page.getByRole('region', { name: gauge });
    await eventually(() => chart.count()).toBe(1);
    await board.idle();
    const chartLink = chart.getByRole('link', { name: 'Open in Query ↗' });
    const href = new URL((await chartLink.getAttribute('href'))!, fixture.origin).searchParams;
    const source = proxy.seen.slice(mark).find((entry) => entry.sql === href.get('sql'));
    await s6HandOff(page, chartLink, source);
    await eventually(() => chart.count()).toBe(1);
    await board.idle();

    // Recorded points page both ways by the server's cursors: newest 50, the oldest 10, then the newest 50 again.
    await page.getByRole('link', { name: 'Recorded points' }).click();
    const points = page.getByRole('dialog', { name: 'Recorded points' });
    const values = (from: number, count: number) => Array.from({ length: count }, (_, index) => String(from + index));
    await eventually(() => s6Column(points, 'double_value')).toEqual(values(0, 50));
    const next = await step(board, () => points.getByRole('button', { name: 'Next ›' }).click(), () => eventually(() => s6Column(points, 'double_value')).toEqual(values(50, 10)));
    expect(next.upstream.filter((each) => each === 'list')).toEqual(['list']);
    const previous = await step(board, () => points.getByRole('button', { name: '‹ Previous' }).click(), () => eventually(() => s6Column(points, 'double_value')).toEqual(values(0, 50)));
    expect(previous.upstream.filter((each) => each === 'list')).toEqual(['list']);
  } finally {
    await context.close();
  }
}, 2 * timeout);


/** Each Gateway Overview read, by the SQL `app/lib/gateway.ts` sends for it. */
const s8Reads = {
  tiles: (entry: Upstream) => /^SELECT count\(\*\) AS requests, /.test(entry.sql ?? ''),
  costs: (entry: Upstream) => /^SELECT currency, /.test(entry.sql ?? ''),
  outcomes: (entry: Upstream) => / AS succeeded, /.test(entry.sql ?? ''),
  latency: (entry: Upstream) => / AS p50_seconds, /.test(entry.sql ?? ''),
  models: (entry: Upstream) => /^SELECT requested_deployment AS deployment, .* LIMIT 51$/s.test(entry.sql ?? ''),
} as const;

/** What one Gateway query reads: an Overview panel, the model page, or that page's tokens or costs. */
const s8Kind = (entry: Upstream) =>
  Object.entries(s8Reads).find(([, matches]) => matches(entry))?.[0] ??
  (/^WITH amounts AS /.test(entry.sql ?? '') ? 'tokens' : /GROUP BY 1, 2, 3 /.test(entry.sql ?? '') ? 'model-costs' : 'other');

/** The Gateway queries since `mark`, by `s8Kind`. */
const s8Queries = (mark: number) => proxy.seen.slice(mark).filter((entry) => isQuery(entry.path)).map(s8Kind);

/** The models the model table shows, in order. */
const s8Models = (page: Page) => page.locator('div[data-testid="models"] tr[data-model]').evaluateAll((rows) => rows.map((row) => row.getAttribute('data-model') ?? ''));

/** A refusal the proxy answers in place of one upstream query, as the server refuses a read it may not run. */
const S8_REFUSED = { status: 403, body: { type: 'about:blank', title: 'Forbidden', status: 403, code: 'WYRD_PERMISSION_403_DENIED_RBAC', detail: 'the board proxy refused this read' } };

test('gateway streams siblings and pages a frozen window', async () => {
  const board = await signedIn();
  const { page, context, requests } = board;
  const overview = `/t/${A.key}/settings/gateway`;
  /** Which Overview panels show their answer, and how many model rows. */
  const drawn = async () => ({
    tiles: /refused by policy/i.test(await page.getByTestId('gateway-stats').innerText()),
    outcomes: await page.getByRole('img', { name: 'Requests by outcome, calls' }).isVisible(),
    latency: await page.getByRole('img', { name: 'Call latency, seconds' }).isVisible(),
    models: (await s8Models(page)).length,
  });
  const enter = () => page.goto(`${fixture.origin}${overview}`, { waitUntil: 'commit' });
  try {
    // Entering without `at` redirects to one frozen window; the redirect reads no panel, view or model page.
    await board.idle();
    let mark = proxy.seen.length;
    expect((await send(context, 'GET', fixture.origin, overview)).status).toBe(303);
    const redirected = calls(mark);
    expect(redirected.filter((call) => /^POST \/v1\/tenants\/[^/]+\/query(?:[/?]|$)/.test(call))).toEqual([]);
    expect(count(redirected, `GET ${v1(A, '/admin/gateway/views/overview')}`)).toBe(0);

    // Costs held: the tiles, both charts and the first 50 models are drawn, and costs alone are pending.
    const costs = proxy.gate(s8Reads.costs);
    mark = proxy.seen.length;
    await enter();
    await costs.arrived;
    await eventually(drawn).toEqual({ tiles: true, outcomes: true, latency: true, models: 50 });
    expect(await page.getByTestId('costs-pending').count()).toBe(1);
    const at = new URL(page.url()).searchParams.get('at');
    expect(at).toMatch(/^\d+$/);
    costs.release();
    await eventually(() => page.getByTestId('costs-pending').count()).toBe(0);
    await board.idle();
    expect(await page.getByTestId('costs-problem').count()).toBe(0);
    // Every panel and the model page read once, all over the one window.
    expect(s8Queries(mark).sort()).toEqual(['costs', 'latency', 'model-costs', 'models', 'outcomes', 'tiles', 'tokens']);
    const panels = proxy.seen.slice(mark).filter((entry) => Object.values(s8Reads).some((matches) => matches(entry)));
    expect(new Set(panels.map((entry) => JSON.stringify(entry.params?.slice(0, 2)))).size).toBe(1);

    // One refused panel shows its own refusal; its siblings still draw.
    proxy.gate(s8Reads.outcomes, S8_REFUSED).release();
    await enter();
    await eventually(() => page.getByTestId('outcomes-problem').count()).toBe(1);
    await eventually(drawn).toEqual({ tiles: true, outcomes: false, latency: true, models: 50 });
    await board.idle();
    expect(await page.getByTestId('latency-problem').count()).toBe(0);
    expect(await page.getByTestId('overview-problem').count()).toBe(0);

    // The model page held instead: every panel draws while the table alone is pending.
    const models = proxy.gate(s8Reads.models);
    await enter();
    await models.arrived;
    await eventually(drawn).toEqual({ tiles: true, outcomes: true, latency: true, models: 0 });
    expect(await page.getByTestId('models-pending').count()).toBe(1);
    models.release();
    await eventually(() => s8Models(page).then((shown) => shown.length)).toBe(50);
    await board.idle();
    const first = await s8Models(page);
    const frozen = new URL(page.url()).searchParams.get('at');

    // Next reads the model page alone, over the same window, and keeps `at`.
    mark = proxy.seen.length;
    requests.length = 0;
    await page.getByTestId('models-next').click();
    await eventually(() => s8Models(page)).toEqual([expect.stringMatching(/m50$/)]);
    await eventually(() => page.locator('div[data-testid="models"]').getAttribute('aria-busy')).toBeNull();
    await board.idle();
    expect(new URL(page.url()).searchParams.get('at')).toBe(frozen);
    expect(requests.map((path) => path.split('?')[0])).toEqual([`/t/${A.key}/settings/gateway/models.data`]);
    expect(s8Queries(mark).sort()).toEqual(['model-costs', 'models', 'tokens']);
    expect(calls(mark).filter((call) => !call.startsWith(`POST ${v1(A, '/query')}`))).toEqual([`GET /auth/browser/session?tenant=${A.key}`]);

    // Back shows the page the loader read, reading nothing.
    mark = proxy.seen.length;
    requests.length = 0;
    await page.goBack();
    await eventually(() => s8Models(page)).toEqual(first);
    await board.idle();
    expect(requests).toEqual([]);
    expect(calls(mark)).toEqual([]);

    // A model page held past a range change lands on no window but its own.
    const late = proxy.gate(s8Reads.models);
    await page.getByTestId('models-next').click();
    await late.arrived;
    await page.getByRole('group', { name: 'Range' }).getByRole('link', { name: '24 hours' }).click();
    await eventually(() => new URL(page.url()).searchParams.get('range')).toBe('24h');
    await eventually(() => new URL(page.url()).searchParams.get('at')).not.toBe(frozen);
    await eventually(() => s8Models(page)).toEqual(first);
    late.release();
    await board.idle();
    expect(await s8Models(page)).toEqual(first);
    expect(new URL(page.url()).searchParams.has('after')).toBe(false);
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}, timeout);

/** Post `fields` to the BFF's document `path` as `context`'s same-origin form would, discarding the answer (an issued key's secret) unread. */
async function s9Post(context: BrowserContext, path: string, fields: Record<string, string>) {
  const cookie = (await context.cookies(fixture.origin)).map(({ name, value }) => `${name}=${value}`).join('; ');
  const body = new URLSearchParams(fields).toString();
  const headers: OutgoingHttpHeaders = { host: new URL(fixture.origin).host, origin: fixture.origin, cookie, 'content-type': 'application/x-www-form-urlencoded', 'content-length': Buffer.byteLength(body) };
  return new Promise<number>((resolve, reject) => {
    const sent = forward(`${bff.url}${path}`, { method: 'POST', headers }, (reply) => {
      reply.resume();
      reply.on('end', () => resolve(reply.statusCode ?? 0));
    });
    sent.on('error', reject);
    sent.end(body);
  });
}

/** The key names the Account key table shows, in order. */
const s9Keys = (page: Page) => page.locator('[role="region"][aria-label="API keys"] tbody tr > td:first-child').allInnerTexts();

/** Whether `call` reads the signed-in User's own key page, `cursored` or the newest. */
const s9KeyRead = (call: string, cursored: boolean) => new RegExp(`^GET ${v1(A, '/principals')}/[^/]+/credentials\\?limit=50${cursored ? '&cursor=' : '$'}`).test(call);

test('account pages keys without rediscovery or unrelated counts', async () => {
  const { context, page } = await humanInA();
  const admin = await signedIn();
  const account = `/t/${A.key}/settings/account`;
  const browser: string[] = [];
  page.on('request', (request) => {
    const url = new URL(request.url());
    if (url.origin === fixture.origin && url.pathname.endsWith('.data')) browser.push(url.pathname + url.search);
  });
  const tag = Date.now().toString(36);
  try {
    // 51 active keys of the human's own, through the page's own create action; the secrets are never read.
    await page.goto(`${fixture.origin}${account}`, { waitUntil: 'networkidle' });
    const permission = (await page.locator('input[name="permission"]').first().getAttribute('value'))!;
    expect(permission).toBeTruthy();
    for (let index = 0; index < 51; index += 1) {
      expect(await s9Post(context, account, { intent: 'create', name: `s9-key-${tag}-${String(index).padStart(2, '0')}`, days: '30', permission })).toBe(200);
    }

    // Entry: the profile, the newest key page and the signed-in workspaces, enumerated once; no Settings counts.
    let mark = proxy.seen.length;
    await page.goto(`${fixture.origin}${account}`, { waitUntil: 'networkidle' });
    const entry = calls(mark);
    expect(count(entry, `GET ${v1(A, '/access/counts')}`), entry.join(', ')).toBe(0);
    expect(count(entry, 'GET /auth/browser/session'), entry.join(', ')).toBe(1);
    expect(entry.filter((call) => s9KeyRead(call, false))).toHaveLength(1);
    const workspaces = page.getByText('You are signed in to 2 workspaces.');
    expect(await workspaces.count()).toBe(1);
    const newest = await s9Keys(page);
    expect(newest).toHaveLength(50);

    // Older keys reads that key page alone, beside the page: no profile, discovery or counts.
    mark = proxy.seen.length;
    browser.length = 0;
    await page.getByRole('link', { name: 'Older keys' }).click();
    await eventually(() => s9Keys(page).then((shown) => shown.length > 0 && shown.every((name) => !newest.includes(name)))).toBe(true);
    await page.waitForLoadState('networkidle');
    expect(browser).toEqual([expect.stringMatching(new RegExp(`^${account}\\.data\\?only=keys&after=`))]);
    const older = calls(mark);
    expect(older.filter((call) => !s9KeyRead(call, true))).toEqual([`GET /auth/browser/session?tenant=${A.key}`]);
    expect(older.filter((call) => s9KeyRead(call, true))).toHaveLength(1);
    expect(await workspaces.count()).toBe(1);
    expect(new Set([...newest, ...(await s9Keys(page))]).size).toBeGreaterThanOrEqual(51);

    // Newest keys shows the page the page loader read, reading nothing.
    mark = proxy.seen.length;
    browser.length = 0;
    await page.getByRole('link', { name: 'Newest keys' }).click();
    await eventually(() => s9Keys(page)).toEqual(newest);
    await page.waitForLoadState('networkidle');
    expect(browser).toEqual([]);
    expect(calls(mark)).toEqual([]);
    expect(await workspaces.count()).toBe(1);

    // B's admin: 101 more uniquely named viewers give the principal choices a second page.
    for (let from = 0; from < 101; from += 10) {
      await Promise.all(
        Array.from({ length: Math.min(10, 101 - from) }, (_, offset) =>
          api(B, 'POST', '/principals/users', { username: `s9-viewer-${tag}-${String(from + offset).padStart(3, '0')}`, password: fixture.humanPassword, assignments: [{ role: 'viewer', scope: 'all' }] }).then(({ status }) => expect(status).toBeLessThan(300)),
        ),
      );
    }
    const firstChoices = await api<{ next?: string | null }>(B, 'GET', '/principals/choices');
    const cursor = firstChoices.body.next!;
    expect(cursor).toBeTruthy();
    const secondChoices = await api<{ choices: { label: string }[] }>(B, 'GET', `/principals/choices?after=${encodeURIComponent(cursor)}`);
    expect(secondChoices.body.choices.length).toBeGreaterThan(0);

    // Gateway Controls: More people and services appends that cursor's page, reading no counts and no first page again.
    const { page: settings } = admin;
    await open(admin, `/t/${B.key}/settings/gateway?tab=controls`);
    await settings.getByRole('button', { name: 'Add limit' }).click();
    mark = proxy.seen.length;
    await settings.getByTestId('more-principals').click();
    const callers = () => settings.getByLabel('Caller').first().locator('option').allInnerTexts();
    await eventually(callers).toEqual(expect.arrayContaining(secondChoices.body.choices.map((choice) => choice.label)));
    await admin.idle();
    const more = calls(mark);
    expect(count(more, `GET ${v1(B, '/access/counts')}`), more.join(', ')).toBe(0);
    expect(count(more, `GET ${v1(B, '/principals/choices')}?after=${encodeURIComponent(cursor)}`)).toBe(1);
    expect(count(more, `GET ${v1(B, '/principals/choices')}`)).toBe(0);
    expect(more.filter((call) => call.startsWith(`GET ${v1(B, '/admin/gateway/views/')}`))).toEqual([]);

    // Data expiration: Set then Clear one table's horizon, each answering its row, reading no counts.
    await open(admin, `/t/${B.key}/settings/expiration`);
    const horizon = settings.getByLabel(/^Horizon for /).first();
    const table = (await horizon.getAttribute('aria-label'))!.replace(/^Horizon for /, '');
    const clear = settings.getByRole('button', { name: `Clear the policy for ${table}` });
    const policy = new RegExp(`^${v1(B, '/bifrost/tables')}/[^/]+/[^/]+/expiration$`);
    mark = proxy.seen.length;
    await horizon.fill('400');
    // `has` is queried inside each row, where `first()` matches every row's own field: name this table's.
    await settings.locator('tr', { has: settings.getByLabel(`Horizon for ${table}`, { exact: true }) }).getByRole('button', { name: 'Set', exact: true }).click();
    await eventually(() => clear.count()).toBe(1);
    await admin.idle();
    expect(upstreamSince(mark, 'PUT', policy)).toHaveLength(1);
    expect(count(calls(mark), `GET ${v1(B, '/access/counts')}`)).toBe(0);
    mark = proxy.seen.length;
    await clear.click();
    await eventually(() => clear.count()).toBe(0);
    await admin.idle();
    expect(upstreamSince(mark, 'DELETE', policy)).toHaveLength(1);
    expect(count(calls(mark), `GET ${v1(B, '/access/counts')}`)).toBe(0);

    // An access change does read the counts again, and the identity: a new Service account is counted.
    // The section count is read before the drawer opens: its modal hides the rest of the page, the section list too.
    await open(admin, `/t/${B.key}/settings/service-accounts`);
    const services = settings
      .getByRole('navigation', { name: 'Settings', exact: true })
      .getByRole('link', { name: /^Service accounts/ });
    const before = Number(/(\d+)\s*$/.exec(await services.innerText())?.[1]);
    expect(Number.isInteger(before)).toBe(true);
    await settings.getByRole('link', { name: 'New service account' }).click();
    await eventually(() => new URL(settings.url()).searchParams.get('drawer')).toBe('new');
    mark = proxy.seen.length;
    await settings.getByRole('form', { name: 'Create a Service account' }).getByLabel('Name').fill(`s9-service-${tag}`);
    await settings.getByRole('button', { name: 'Create service account' }).click();
    await eventually(() => services.innerText()).toMatch(new RegExp(`\\b${before + 1}\\s*$`));
    await admin.idle();
    const changed = calls(mark);
    expect(count(changed, `GET ${v1(B, '/access/counts')}`), changed.join(', ')).toBe(1);
    expect(count(changed, `GET ${v1(B, '/principals/me')}`), changed.join(', ')).toBe(1);
  } finally {
    await context.close();
    await admin.context.close();
  }
}, 2 * timeout);


/**
 * Register, in A, a Prompt `live-<trial>-subject` and an assertion Verifier
 * `live-<trial>-check` in seed_board's shapes, and return their UIDs: each
 * Live trial judges its own Card with its own Verifier, so no other test's
 * executions enter its population.
 */
async function s4LiveSeed(trial: string) {
  const declare = async (card: Record<string, unknown>) => {
    const { status, body } = await api<{ outcomes: { card_ref: { uid: string } }[] }>(A, 'POST', '/cards', { submissions: [{ apiVersion: 'wyrd/v1', artifacts: [], ...card }] });
    expect(status, JSON.stringify(body)).toBeLessThan(300);
    return body.outcomes[0].card_ref.uid;
  };
  const subject = await declare({ kind: 'Prompt', metadata: { name: `live-${trial}-subject`, version: '1.0.0' }, spec: { provider: 'openai', model: 'gpt-4o', messages: [{ role: 'user', content: trial }] } });
  const verifier = await declare({
    kind: 'Verifier',
    metadata: { name: `live-${trial}-check`, version: '1.0.0' },
    spec: { inputs: { answer: { type: 'json' } }, requirements: [{ id: 'answer-is-one', statement: 'The answer is one.', check: { kind: 'assert', path: 'inputs.answer', operator: 'equals', expected: 1 } }] },
  });
  return { subject, verifier };
}
type S4Seed = Awaited<ReturnType<typeof s4LiveSeed>>;

/** Submit `count` passing direct verifications of `seed`, with seed_board's answer input, and return their execution IDs. */
async function s4Execute(seed: S4Seed, count = 1): Promise<string[]> {
  const ids: string[] = [];
  for (let index = 0; index < count; index += 1) {
    const { status, body } = await api<{ execution_id: string }>(A, 'POST', '/verification/execute', { verifier_card_uid: seed.verifier, card_uid: seed.subject, inputs: { answer: { kind: 'json', value: 1 } } });
    expect(status, JSON.stringify(body)).toBe(200);
    ids.push(body.execution_id);
  }
  return ids;
}

/** Wait until an authorized query as A's admin finds every execution of `ids` with its result, as Verify's list reads them. */
async function s4Visible(seed: S4Seed, ids: readonly string[]) {
  const token = await adminToken(A);
  const sql = 'SELECT i.execution_id FROM bifrost.verification.execution_inputs i JOIN bifrost.verification.results r ON r.execution_id = i.execution_id WHERE i.verifier_card_uid = $1';
  await eventually(
    async () => {
      const response = await fetch(`${fixture.server}${v1(A, '/query')}`, { method: 'POST', headers: { 'x-wyrd-access-token': `Bearer ${token}`, 'content-type': 'application/json' }, body: JSON.stringify({ sql, params: [seed.verifier] }) });
      const text = await response.text();
      return ids.filter((id) => !text.includes(id));
    },
    { timeout: 30_000 },
  ).toEqual([]);
}

/** Verify, Live, over exactly `seed`'s Verifier, and optionally one more clause. */
const s4Live = (seed: S4Seed, ...more: { column: string; value: string }[]) => verify(A, `?live=1&where=${encodeURIComponent(JSON.stringify([{ column: 'verifier_card_uid', value: seed.verifier }, ...more]))}`);

/**
 * One Live refresh with its list read held at the browser: `submit` runs
 * once nothing is in flight, then the refresh is let through only after
 * every ID of `visible` and every ID `submit` returned can be read upstream,
 * so it reads exactly them. A refresh with nothing submitted repeats the
 * arrivals already read. Returns the submitted IDs.
 */
async function s4Tick(board: Board, seed: S4Seed, visible: readonly string[], submit = async (): Promise<string[]> => []) {
  await board.idle();
  const list = await holding(board, /\/verify\.data\?/);
  let added: string[] = [];
  try {
    added = await submit();
    await eventually(() => list.held.length, { timeout: 3 * LIVE_MS }).toBe(1);
    await s4Visible(seed, [...visible, ...added]);
  } finally {
    await list.stop();
    if (list.held.length) await list.release(0);
  }
  await board.idle();
  return added;
}

test('verify holds distinct live arrivals', async () => {
  const board = await signedIn();
  const { page, context, requests } = board;
  const notice = page.getByRole('button', { name: /^Live paused/ });
  const region = page.locator('main table').locator('xpath=..');
  const rowCount = () => executionTimes(page).then((rows) => rows.length);
  const focusInside = () => region.evaluate((element) => element.contains(document.activeElement));
  const reasons = {
    hover: () => page.locator('main tbody tr').first().hover(),
    focus: () => page.getByRole('separator', { name: /^Resize / }).first().focus(),
    scroll: () => region.evaluate((element) => void (element.scrollTop = 60)),
  };

  /**
   * Open `trial`'s own population with `initial` rows, hold it by `engage`,
   * and deliver one new ID, the same ID again, then a second new ID across
   * three refreshes: the held rows never move and the notice counts 1, 1, 2.
   */
  const trial = async (name: string, engage: () => Promise<unknown>, initial = 2) => {
    const seed = await s4LiveSeed(name);
    const first = await s4Execute(seed, initial);
    await s4Visible(seed, first);
    await page.mouse.move(5, 5);
    await open(board, s4Live(seed));
    await eventually(rowCount).toBe(initial);
    const rows = await executionTimes(page);
    await engage();
    await eventually(() => notice.innerText()).toBe('Live paused · Resume');
    const [one] = await s4Tick(board, seed, first, () => s4Execute(seed));
    expect(await notice.innerText()).toBe('Live paused · ↑ 1 new executions');
    // The same arrival read again, nothing submitted, still counts once.
    await s4Tick(board, seed, [...first, one]);
    expect(await notice.innerText()).toBe('Live paused · ↑ 1 new executions');
    const [two] = await s4Tick(board, seed, [...first, one], () => s4Execute(seed));
    expect(await notice.innerText()).toBe('Live paused · ↑ 2 new executions');
    expect(await executionTimes(page)).toEqual(rows);
    return { seed, initial, seen: [...first, one, two] };
  };

  /** Resume while the reason still holds: the newest rows at once, nothing pending. */
  const resume = async (rows: number) => {
    await notice.dispatchEvent('click');
    await eventually(rowCount).toBe(rows);
    expect(await notice.count()).toBe(0);
  };

  try {
    // Hover holds; Resume adopts the newest rows though the pointer stays.
    const hovered = await trial('hover', reasons.hover);
    await resume(hovered.initial + 2);

    // Focus holds; a scope change during the hold shows the new scope's own rows, with no pending or hold.
    const focused = await trial('focus', reasons.focus);
    expect(await focusInside()).toBe(true);
    await step(board, () => route(page, s4Live(focused.seed, { column: 'verdict', value: 'passed' })), () => eventually(rowCount).toBe(focused.initial + 2));
    expect(await notice.count()).toBe(0);
    await s4Tick(board, focused.seed, focused.seen, () => s4Execute(focused.seed));
    expect(await rowCount()).toBe(focused.initial + 3);
    expect(await notice.count()).toBe(0);

    // Scrolling holds, over a list tall enough to scroll; Resume adopts, then Pause stops the cadence.
    await page.setViewportSize({ width: 1440, height: 320 });
    const scrolled = await trial('scroll', reasons.scroll, 12);
    await resume(scrolled.initial + 2);
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.getByRole('button', { name: 'Live', pressed: true }).click();
    await eventually(() => new URL(page.url()).searchParams.get('live')).toBeNull();
    await board.idle();
    requests.length = 0;
    await page.waitForTimeout(LIVE_MS + 2_000);
    expect(requests).toEqual([]);

    // Overlap: hover, focus, then the pointer leaves with focus kept inside. Pointer exit releases nothing.
    const overlap = async () => {
      await reasons.hover();
      await reasons.focus();
      await page.mouse.move(5, 5);
      expect(await focusInside()).toBe(true);
    };
    const both = await trial('overlap', overlap);
    expect(await focusInside()).toBe(true);
    // The last reason's release adopts the fresh rows.
    await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
    await eventually(rowCount).toBe(both.initial + 2);
    expect(await notice.count()).toBe(0);

    // The same overlap, then a scope change: the new scope's first refresh has no stale rows, pending IDs or hold.
    await overlap();
    await eventually(() => notice.innerText()).toBe('Live paused · Resume');
    const [four] = await s4Tick(board, both.seed, both.seen, () => s4Execute(both.seed));
    expect(await notice.innerText()).toBe('Live paused · ↑ 1 new executions');
    await step(board, () => route(page, s4Live(both.seed, { column: 'verdict', value: 'passed' })), () => eventually(rowCount).toBe(both.initial + 3));
    expect(await notice.count()).toBe(0);
    await s4Tick(board, both.seed, [...both.seen, four], () => s4Execute(both.seed));
    expect(await rowCount()).toBe(both.initial + 4);
    expect(await notice.count()).toBe(0);

    // Leaving unmounts the board: no further poll after the next interval.
    await page.locator(`a[href="/t/${A.key}"]`).first().click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}`);
    await board.idle();
    requests.length = 0;
    await page.waitForTimeout(LIVE_MS + 2_000);
    expect(requests.filter((path) => path.includes('/verify'))).toEqual([]);
  } finally {
    await context.close();
  }
}, 8 * timeout);

// TASK-002 journeys. They run after every journey above and seed only their own uniquely named records.

/** A tenant's session cookie name; tests read cookie names only, never values. */
const t2Cookie = (tenant: Tenant) => `wyrd_session_${tenant.key}`;

/** The names of the session cookies `context` holds for this origin. */
const t2CookieNames = (context: BrowserContext) => context.cookies(fixture.origin).then((cookies) => cookies.map(({ name }) => name).filter((name) => name.startsWith('wyrd_session_')));

/** Sign `page` in to `tenant` as its local human admin, landing on its Home. */
async function t2AdminSignIn(page: Page, tenant: Tenant) {
  await s5SignIn(page, tenant, await adminHuman(tenant), `/t/${tenant.key}`);
}

/** The visible current-tenant name in the shell: exactly one plain text element titled with the tenant key, outside any control. */
async function t2TenantText(page: Page, tenant: Tenant) {
  const shown = page.locator(`span[title="${tenant.key}"]`).filter({ visible: true });
  await eventually(() => shown.count()).toBe(1);
  expect(await shown.evaluate((element) => element.children.length === 0 && element.closest('a, button, select, form, [role="button"], [role="combobox"], [role="menu"], [role="listbox"]') === null)).toBe(true);
  const name = (await shown.innerText()).trim();
  expect(name.length).toBeGreaterThan(0);
  return name;
}

/** Fail if the page offers any workspace switch: a switch form, a tenant choice, or the Switch workspace row. */
async function t2NoSwitch(page: Page) {
  expect(await page.locator('input[name="intent"][value="switch"]').count()).toBe(0);
  expect(await page.locator('button[name="tenantKey"]').count()).toBe(0);
  expect(await page.getByText('Switch workspace').count()).toBe(0);
}

/**
 * Load `tenant`'s Home as a new document at `width` with navigation closed and
 * require one selected session lookup, no unscoped session enumeration, the
 * tenant's name as static text and no switch control in the shell or its
 * identity menu. `absent` names other tenants whose keyed name must not appear. Returns
 * the shown tenant name.
 */
async function t2Home(page: Page, tenant: Tenant, width: number, absent: readonly Tenant[] = []) {
  await page.setViewportSize({ width, height: 900 });
  const mark = proxy.seen.length;
  await page.goto(`${fixture.origin}/t/${tenant.key}`, { waitUntil: 'networkidle' });
  expect(new URL(page.url()).pathname).toBe(`/t/${tenant.key}`);
  const upstream = calls(mark);
  expect(count(upstream, `GET /auth/browser/session?tenant=${tenant.key}`), `${width}px: ${upstream.join(', ')}`).toBe(1);
  expect(count(upstream, 'GET /auth/browser/session'), `${width}px: ${upstream.join(', ')}`).toBe(0);
  const name = await t2TenantText(page, tenant);
  await t2NoSwitch(page);
  for (const other of absent) expect(await page.locator(`span[title="${other.key}"]`).count(), `${width}px shows ${other.key}`).toBe(0);
  if (width < 768) {
    const toggle = page.getByRole('button', { name: 'Navigation' });
    expect(await toggle.getAttribute('aria-expanded')).toBe('false');
    expect(await page.locator('#tenant-nav').isVisible()).toBe(false);
  } else {
    // The identity menu holds Account, theme and Sign out, and no workspace choice.
    await page.getByRole('button', { name: /^Signed in as / }).click();
    const menu = page.getByRole('dialog');
    await eventually(() => menu.count()).toBe(1);
    const items = await menu.locator('a, button').allInnerTexts();
    expect(items.map((each) => each.trim())).toEqual(['Account', expect.stringMatching(/^Switch to (dark|light) mode$/), 'Sign out']);
    await t2NoSwitch(page);
    for (const other of absent) expect(await menu.locator(`[title="${other.key}"], [value="${other.key}"]`).count()).toBe(0);
    await page.keyboard.press('Escape');
    await eventually(() => menu.count()).toBe(0);
  }
  return name;
}

/** Load `tenant`'s Account as a new document and return the upstream calls its loaders made. */
async function t2Account(page: Page, tenant: Tenant) {
  const mark = proxy.seen.length;
  await page.goto(`${fixture.origin}/t/${tenant.key}/settings/account`, { waitUntil: 'networkidle' });
  expect(new URL(page.url()).pathname).toBe(`/t/${tenant.key}/settings/account`);
  return calls(mark);
}

/** Whether `request` is a form POST to `tenant`'s Account action, as a document or React Router data request. */
const t2AccountPost = (tenant: Tenant) => (request: Request) => request.method() === 'POST' && new URL(request.url()).pathname.replace(/\.data$/, '') === `/t/${tenant.key}/settings/account`;

test('only Account switches live workspaces', async () => {
  const context = await chrome.newContext(browserContext);
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  const selectedA = `GET /auth/browser/session?tenant=${A.key}`;
  const selectedB = `GET /auth/browser/session?tenant=${B.key}`;
  const enumerate = 'GET /auth/browser/session';
  try {
    // Only the A human is signed in.
    await s5SignIn(page, A, `${A.service}-human`, `/t/${A.key}`);
    expect(await t2CookieNames(context)).toEqual([t2Cookie(A)]);
    const nameA = await t2Home(page, A, 1440);
    expect(await t2Home(page, A, 390)).toBe(nameA);
    await page.setViewportSize({ width: 1440, height: 900 });
    let upstream = await t2Account(page, A);
    expect(count(upstream, enumerate), upstream.join(', ')).toBe(1);
    expect(count(upstream, selectedA), upstream.join(', ')).toBe(1);
    await t2NoSwitch(page);

    // Add B as its local human admin; A's Home still reads only its own session and offers no switch.
    await t2AdminSignIn(page, B);
    const nameB = await t2TenantText(page, B);
    expect((await t2CookieNames(context)).sort()).toEqual([t2Cookie(A), t2Cookie(B)].sort());
    expect(await t2Home(page, A, 1440, [B])).toBe(nameA);
    expect(await t2Home(page, A, 390, [B])).toBe(nameA);
    await page.setViewportSize({ width: 1440, height: 900 });

    // Control: a switch posted from another origin is refused before any session read.
    let mark = proxy.seen.length;
    const foreign = await send(context, 'POST', 'https://elsewhere.example', `/t/${A.key}/settings/account`, JSON.stringify({ intent: 'switch', tenantKey: B.key }));
    // React Router rejects cross-origin document actions before requestGate.
    expect(foreign.status).toBe(400);
    expect(calls(mark)).toEqual([]);

    // A second tab on A's Home.
    const other = await context.newPage();
    other.setDefaultTimeout(15_000);
    await other.goto(`${fixture.origin}/t/${A.key}`, { waitUntil: 'networkidle' });
    const otherUrl = other.url();
    const identity = await other.getByRole('button', { name: /^Signed in as / }).getAttribute('aria-label');
    expect(identity).toBe(`Signed in as ${A.service}-human`);

    // From A's Account, B: one protected Account POST naming switch and B, then B's Home.
    upstream = await t2Account(page, A);
    expect(count(upstream, enumerate)).toBe(1);
    expect(await page.locator('button[name="tenantKey"]').evaluateAll((buttons) => buttons.map((button) => (button as HTMLButtonElement).value).sort())).toEqual([A.key, B.key].sort());
    const posts: Request[] = [];
    const onPost = (request: Request) => void (t2AccountPost(A)(request) && posts.push(request));
    page.on('request', onPost);
    mark = proxy.seen.length;
    const switching = page.waitForRequest(t2AccountPost(A));
    await page.locator(`button[name="tenantKey"][value="${B.key}"]`).click();
    const posted = await switching;
    await page.waitForURL(`${fixture.origin}/t/${B.key}`);
    await page.waitForLoadState('networkidle');
    page.off('request', onPost);
    expect(posts).toHaveLength(1);
    const fields = new URLSearchParams(posted.postData() ?? '');
    expect([fields.get('intent'), fields.get('tenantKey')]).toEqual(['switch', B.key]);
    expect((await posted.allHeaders()).origin).toBe(fixture.origin);
    expect(calls(mark).slice(0, 2)).toEqual([selectedA, selectedB]);
    expect(proxy.seen.slice(mark).find((entry) => `${entry.method} ${entry.path}` === selectedB)?.status).toBe(200);
    expect(await t2TenantText(page, B)).toBe(nameB);
    // The other tab still shows A, as the same User, at the same URL.
    expect(other.url()).toBe(otherUrl);
    expect(await other.getByRole('button', { name: /^Signed in as / }).getAttribute('aria-label')).toBe(identity);
    expect(await t2TenantText(other, A)).toBe(nameA);

    // A's Account stays open in the other tab with B as a choice.
    await t2Account(other, A);
    const staleChoice = other.locator(`button[name="tenantKey"][value="${B.key}"]`);
    expect(await staleChoice.count()).toBe(1);

    // An isolated copy of this browser, held in memory only, signs out of B through Account.
    const copy = await chrome.newContext({ ...browserContext, storageState: await context.storageState() });
    try {
      const signedOut = await copy.newPage();
      signedOut.setDefaultTimeout(15_000);
      await signedOut.goto(`${fixture.origin}/t/${B.key}/settings/account`, { waitUntil: 'networkidle' });
      await signedOut.locator('main').getByRole('button', { name: 'Sign out', exact: true }).click();
      await signedOut.waitForURL(`${fixture.origin}/t/${B.key}/login`);
    } finally {
      await copy.close();
    }
    // The original still presents B's now-revoked cookie.
    expect(await t2CookieNames(context)).toContain(t2Cookie(B));

    // The stale choice: the action asks the server for B's session, is refused, and lands on B's sign-in.
    mark = proxy.seen.length;
    const answered = other.waitForResponse((response) => t2AccountPost(A)(response.request()));
    const stale = other.waitForRequest(t2AccountPost(A));
    await staleChoice.click();
    const staleFields = new URLSearchParams((await stale).postData() ?? '');
    expect([staleFields.get('intent'), staleFields.get('tenantKey')]).toEqual(['switch', B.key]);
    await answered;
    const atAnswer = proxy.seen.length;
    await other.waitForURL(`${fixture.origin}/t/${B.key}/login`);
    await other.waitForLoadState('networkidle');
    expect(calls(mark).slice(0, 2)).toEqual([selectedA, selectedB]);
    const readsOfB = proxy.seen.slice(mark).filter((entry) => `${entry.method} ${entry.path}` === selectedB);
    expect(readsOfB).toHaveLength(1);
    expect(readsOfB[0].status).toBe(401);
    expect(proxy.seen.indexOf(readsOfB[0])).toBeLessThan(atAnswer);
    expect(await t2CookieNames(context)).toEqual([t2Cookie(A)]);
    const login = await other.locator('body').innerText();
    expect(login).not.toContain(B.verifier);
    expect(login).not.toContain(`${B.service}-`);
    expect(await other.getByRole('button', { name: /^Signed in as / }).count()).toBe(0);

    // A is still signed in, and its Account no longer offers B.
    await other.goto(`${fixture.origin}/t/${A.key}`, { waitUntil: 'networkidle' });
    expect(other.url()).toBe(otherUrl);
    expect(await other.getByRole('button', { name: /^Signed in as / }).getAttribute('aria-label')).toBe(identity);
    upstream = await t2Account(other, A);
    expect(count(upstream, enumerate)).toBe(1);
    await t2NoSwitch(other);
    expect(await other.locator(`span[title="${B.key}"], [value="${B.key}"]`).count()).toBe(0);
  } finally {
    await context.close();
  }
}, 2 * timeout);

/** The hrefs the shell's Recent shows, in order; empty when it shows none. */
const t2Recents = (page: Page) =>
  page
    .getByRole('navigation', { name: 'Recent' })
    .getByRole('link')
    .evaluateAll((links) => links.map((link) => link.getAttribute('href') ?? ''));

/** Require the shell to show no Recent section at all: no navigation, heading or entry. */
async function t2NoRecent(page: Page) {
  expect(await page.getByRole('navigation', { name: 'Recent' }).count()).toBe(0);
  expect(await page.getByRole('heading', { name: 'Recent', exact: true }).count()).toBe(0);
  expect(await page.getByText('Recent', { exact: true }).count()).toBe(0);
}

/** Open `tenant`'s newest execution from Verify in this tab and return the href it is open at. */
async function t2OpenExecution(page: Page, tenant: Tenant) {
  await page.goto(`${fixture.origin}${verify(tenant)}`, { waitUntil: 'networkidle' });
  await page.locator('main tbody tr').first().locator('td').first().click();
  await eventually(() => new URL(page.url()).pathname).toMatch(new RegExp(`^/t/${tenant.key}/verify/executions/[^/]+$`));
  await page.waitForLoadState('networkidle');
  const { pathname, search } = new URL(page.url());
  return pathname + search;
}

/** Switch this tab from `from` to `to` through `from`'s Account, landing on `to`'s Home. */
async function t2Switch(page: Page, from: Tenant, to: Tenant) {
  await page.goto(`${fixture.origin}/t/${from.key}/settings/account`, { waitUntil: 'networkidle' });
  await page.locator(`button[name="tenantKey"][value="${to.key}"]`).click();
  await page.waitForURL(`${fixture.origin}/t/${to.key}`);
  await page.waitForLoadState('networkidle');
}

test('either sign out clears all tab recents', async () => {
  const trials: { name: string; signOut: (page: Page) => Promise<unknown> }[] = [
    {
      name: 'identity menu',
      signOut: async (page) => {
        await page.getByRole('button', { name: /^Signed in as / }).click();
        await page.getByRole('dialog').getByRole('button', { name: 'Sign out', exact: true }).click();
      },
    },
    {
      name: 'Account Session',
      signOut: async (page) => {
        await page.goto(`${fixture.origin}/t/${A.key}/settings/account`, { waitUntil: 'networkidle' });
        await page.locator('main').getByRole('button', { name: 'Sign out', exact: true }).click();
      },
    },
  ];
  for (const trial of trials) {
    const { context, page } = await humanInA();
    try {
      // One real execution per tenant in this tab, then back to A.
      const inA = await t2OpenExecution(page, A);
      await eventually(() => t2Recents(page)).toEqual([inA]);
      const inB = await t2OpenExecution(page, B);
      await eventually(() => t2Recents(page)).toEqual([inB]);
      // Ordinary switches show each scope's own retained entry in turn, without signing out.
      await t2Switch(page, B, A);
      await eventually(() => t2Recents(page), { timeout: 5_000 }).toEqual([inA]);
      await t2Switch(page, A, B);
      await eventually(() => t2Recents(page), { timeout: 5_000 }).toEqual([inB]);
      await t2Switch(page, B, A);
      await eventually(() => t2Recents(page), { timeout: 5_000 }).toEqual([inA]);
      // The identity menu signs out from A's open record, so the outgoing record must not return.
      if (trial.name === 'identity menu') {
        await page.getByRole('navigation', { name: 'Recent' }).getByRole('link').first().click();
        await eventually(() => { const { pathname, search } = new URL(page.url()); return pathname + search; }).toBe(inA);
        await page.waitForLoadState('networkidle');
      }

      // The trial's form posts intent=logout to A's Account once, and lands on A's sign-in.
      const posts: Request[] = [];
      const onPost = (request: Request) => void (t2AccountPost(A)(request) && posts.push(request));
      page.on('request', onPost);
      await trial.signOut(page);
      await page.waitForURL(`${fixture.origin}/t/${A.key}/login`);
      await page.waitForLoadState('networkidle');
      page.off('request', onPost);
      expect(posts, trial.name).toHaveLength(1);
      expect(new URLSearchParams(posts[0].postData() ?? '').get('intent'), trial.name).toBe('logout');
      expect(await t2CookieNames(context), trial.name).toEqual([t2Cookie(B)]);

      // The same A User signs in again in the same tab: no Recent in A, nor in the still-live B.
      await page.getByLabel('Username').fill(`${A.service}-human`);
      await page.getByLabel('Password').fill(fixture.humanPassword);
      await page.getByRole('button', { name: 'Sign in', exact: true }).click();
      await page.waitForURL(`${fixture.origin}/t/${A.key}`);
      await page.waitForLoadState('networkidle');
      await t2NoRecent(page);
      await t2Switch(page, A, B);
      await t2NoRecent(page);
    } finally {
      await context.close();
    }
  }
}, 4 * timeout);

test('service scope hides only the Verify service column', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const base = `/t/${A.key}`;
  // A Service name no execution records, so the scoped read is an empty match.
  const service = `${s6Tag()}-svc`;
  const from = new Date(Number(BigInt(fixture.seededAt) / 1_000_000n) - 3_600_000).toISOString();
  const to = new Date(Date.now() + 300_000).toISOString();
  // The exact link a Service's Overview writes.
  const scoped = `${base}/verify?${new URLSearchParams({ from, to, where: JSON.stringify([{ column: 'service_name', value: service }]) })}`;
  const rail = `${base}/verify?${new URLSearchParams({ from, to })}`;
  const chip = page.locator('main [data-scope="service"]');
  const remove = page.getByRole('link', { name: `Remove Service scope ${service}` });
  const serviceHeader = page.locator('main th[title="service_name"]');
  const lists = (mark: number) => proxy.seen.slice(mark).filter((entry) => isQuery(entry.path) && kind(entry) === 'list');
  try {
    // Scoped: the named chip, the scope applied to the list read, an empty match and no Service column.
    let mark = proxy.seen.length;
    await open(board, scoped);
    expect(await chip.count()).toBe(1);
    expect(await chip.getAttribute('title')).toBe(`Service ${service}`);
    expect((await chip.locator('b').innerText()).trim()).toBe(service);
    expect(await remove.count()).toBe(1);
    // The scope is the chip alone, never also a removable filter.
    expect(await page.getByRole('link', { name: /^Remove Service filter / }).count()).toBe(0);
    let read = lists(mark);
    expect(read).toHaveLength(1);
    expect(JSON.stringify(read[0].params)).toContain(JSON.stringify(service));
    expect(await page.getByText('No executions recorded in this range.').count()).toBe(1);
    expect(await executionTimes(page)).toEqual([]);
    expect(await serviceHeader.count()).toBe(0);

    // Remove the chip by keyboard: only the Service constraint leaves the URL; the fixed window stays.
    mark = proxy.seen.length;
    await remove.focus();
    await page.keyboard.press('Enter');
    await eventually(() => new URL(page.url()).searchParams.get('where')).toBeNull();
    await board.idle();
    const removed = new URL(page.url());
    expect(removed.pathname).toBe(`${base}/verify`);
    expect(Object.fromEntries(removed.searchParams)).toEqual({ from, to });
    expect([...removed.searchParams.keys()].sort()).toEqual(['from', 'to']);
    expect(await chip.count()).toBe(0);
    read = lists(mark);
    expect(read).toHaveLength(1);
    expect(JSON.stringify(read[0].params)).not.toContain(service);
    // A populated page with the Service column visible again.
    await eventually(() => executionTimes(page).then((rows) => rows.length)).toBe(50);
    expect(await serviceHeader.count()).toBe(1);
    expect(await serviceHeader.isVisible()).toBe(true);
    expect((await serviceHeader.innerText()).trim()).toBe('Service');
    const rows = await executionTimes(page);
    const headers = await s6Headers(page.locator('main'));
    expect(headers).toContain('service_name');

    // The same as entering Verify's unfiltered list directly over the same window.
    await open(board, rail);
    expect(new URL(page.url()).pathname).toBe(removed.pathname);
    expect(Object.fromEntries(new URL(page.url()).searchParams)).toEqual({ from, to });
    expect(await chip.count()).toBe(0);
    expect(await executionTimes(page)).toEqual(rows);
    expect(await s6Headers(page.locator('main'))).toEqual(headers);
  } finally {
    await context.close();
  }
}, timeout);

/** A positive span ID as OTLP writes it: 16 hex digits, zero-padded. */
const t2Id = (n: number) => n.toString(16).padStart(16, '0');

/** The trace page's waterfall read, as `waterfallQuery` writes it. */
const T2_WATERFALL =
  "SELECT encode(span_id, 'hex') AS span_id, encode(parent_span_id, 'hex') AS parent_span_id, name, service_name, " +
  "start_time_unix_nano, duration_nano, status_code FROM bifrost.traces.spans WHERE trace_id = decode($1, 'hex') ORDER BY start_time_unix_nano, span_id";

/**
 * The span graph as drawn: the IDs of every rendered node and of those fully
 * inside the graph region, and for every rendered edge its ID and the
 * `source->target` its path geometry connects: it starts at the right edge
 * of its source node and ends at the left edge of its target, each at the
 * node's vertical middle, within the handle's few pixels.
 */
const t2Graph = (page: Page) =>
  page.getByRole('region', { name: 'Span graph' }).evaluate((region) => {
    const box = region.getBoundingClientRect();
    const nodes = [...region.querySelectorAll<HTMLElement>('.react-flow__node')].map((element) => {
      const rect = element.getBoundingClientRect();
      const [x, y] = (/translate\(\s*(-?[\d.]+)px,\s*(-?[\d.]+)px\)/.exec(element.style.transform) ?? ['', 'NaN', 'NaN']).slice(1).map(Number);
      const inside = rect.width > 0 && rect.height > 0 && rect.left >= box.left - 1 && rect.right <= box.right + 1 && rect.top >= box.top - 1 && rect.bottom <= box.bottom + 1;
      return { id: element.dataset.id ?? '', x, y, w: element.offsetWidth, h: element.offsetHeight, visible: inside && getComputedStyle(element).visibility !== 'hidden' };
    });
    const near = (a: number, b: number) => Math.abs(a - b) <= 4;
    const edges = [...region.querySelectorAll<SVGGElement>('.react-flow__edge')].map((edge) => {
      const numbers = (edge.querySelector('path.react-flow__edge-path')?.getAttribute('d')?.match(/-?\d+(?:\.\d+)?/g) ?? []).map(Number);
      const [sx, sy, tx, ty] = [numbers[0], numbers[1], numbers[numbers.length - 2], numbers[numbers.length - 1]];
      const source = nodes.filter((node) => near(node.x + node.w, sx) && near(node.y + node.h / 2, sy)).map((node) => node.id);
      const target = nodes.filter((node) => near(node.x, tx) && near(node.y + node.h / 2, ty)).map((node) => node.id);
      return { id: edge.dataset.id ?? '', drawn: `${source.join('|')}->${target.join('|')}` };
    });
    return {
      nodes: nodes.map((node) => node.id).sort(),
      visible: nodes.filter((node) => node.visible).map((node) => node.id).sort(),
      edges: edges.map((edge) => edge.id).sort(),
      drawn: edges.map((edge) => edge.drawn).sort(),
    };
  });

test('graph keeps directed parents orphans and cycles', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const tag = s6Tag();
  const services = { a: `${tag}-a`, b: `${tag}-b`, c: `${tag}-c` };
  const ids = Array.from({ length: 10 }, (_, at) => t2Id(at + 1));
  // Spans 3–7 share one name and Service, so the waterfall groups them; the graph must not.
  const nameOf = (n: number) => (n >= 3 && n <= 7 ? `${tag}-call` : `${tag}-span-${n}`);
  const serviceOf = (n: number) => (n <= 2 ? services.a : n <= 7 ? services.b : services.c);
  const fixtures = {
    A: { trace: s6Hex(32), parents: [[1, 2], [1, 3], [1, 4], [1, 5], [1, 6], [1, 7], [2, 8], [2, 9], [3, 10]] as [number, number][] },
    B: { trace: s6Hex(32), parents: [[1, 2], [1, 3], [1, 4], [1, 5], [1, 6], [1, 7], [99, 8], [10, 9], [9, 10]] as [number, number][] },
  };
  const expectedEdges = {
    A: ['1->2', '1->3', '1->4', '1->5', '1->6', '1->7', '2->8', '2->9', '3->10'],
    B: ['1->2', '1->3', '1->4', '1->5', '1->6', '1->7', '9->10', '10->9'],
  };
  const edgeIds = (pairs: string[]) => pairs.map((pair) => pair.split('->').map((n) => t2Id(Number(n))).join('->')).sort();
  // The root starts two minutes ago, inside the fixed window; each span starts 1ms after the previous and ends within the root.
  const origin = BigInt(Date.now() - 120_000) * 1_000_000n;
  const window = { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 300_000).toISOString() };
  for (const { trace, parents } of Object.values(fixtures)) {
    const parentOf = new Map(parents.map(([parent, child]) => [child, parent]));
    const span = (n: number) => ({
      traceId: trace,
      spanId: t2Id(n),
      ...(parentOf.has(n) ? { parentSpanId: t2Id(parentOf.get(n)!) } : {}),
      name: nameOf(n),
      kind: 1,
      startTimeUnixNano: String(origin + BigInt(n - 1) * 1_000_000n),
      endTimeUnixNano: String(n === 1 ? origin + 50_000_000n : origin + BigInt(n - 1) * 1_000_000n + 10_000_000n),
      status: { code: 1 },
    });
    const numbers = Array.from({ length: 10 }, (_, at) => at + 1);
    await s6Otlp(A, 'traces', {
      resourceSpans: Object.values(services).map((name) => ({
        resource: { attributes: [{ key: 'service.name', value: { stringValue: name } }] },
        scopeSpans: [{ scope: { name: 'board' }, spans: numbers.filter((n) => serviceOf(n) === name).map(span) }],
      })),
    });
  }

  const opened = s6RecordRequests(page);
  const graph = page.getByRole('region', { name: 'Span graph' });
  const inspector = page.getByRole('region', { name: 'Inspector' });
  const viewButton = (mode: 'waterfall' | 'tree' | 'graph') => page.getByRole('group', { name: 'View' }).getByRole('button', { name: new RegExp(`^${mode}$`, 'i') });
  const spanParam = () => new URL(page.url()).searchParams.get('span');
  const detailReads = (mark: number) => proxy.seen.slice(mark).filter((entry) => isQuery(entry.path) && (entry.sql ?? '').startsWith('SELECT * FROM bifrost.traces.spans'));
  /** Run `act` until `until` and the page settle; return the browser's trace and data requests and every upstream call it caused. */
  const counted = async (act: () => Promise<unknown>, until: () => Promise<unknown>) => {
    const mark = proxy.seen.length;
    opened.length = 0;
    board.requests.length = 0;
    await act();
    await until();
    await board.idle();
    return { browser: [...opened], data: [...board.requests], upstream: calls(mark), reads: s6Reads(mark), details: detailReads(mark) };
  };
  /** Switch the trace view to `mode`: it costs no browser request and no upstream call, and keeps the URL's span. */
  const switchTo = async (mode: 'waterfall' | 'tree' | 'graph') => {
    const before = page.url();
    const switched = await counted(() => viewButton(mode).click(), () => eventually(() => viewButton(mode).getAttribute('aria-pressed')).toBe('true'));
    expect(switched.browser, mode).toEqual([]);
    expect(switched.data, mode).toEqual([]);
    expect(switched.upstream, mode).toEqual([]);
    expect(page.url()).toBe(before);
  };
  /** The span IDs the current list view (waterfall or tree) marks selected. */
  const listSelected = () => page.getByRole('tree', { name: 'Spans' }).locator('[aria-selected="true"]').evaluateAll((rows) => rows.map((row) => row.getAttribute('data-span')));
  const graphSelected = () => graph.locator('button[data-span][aria-pressed="true"]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-span')));
  /** The inspector shows exactly span `n`'s record. */
  const inspecting = async (n: number) => {
    await eventually(() => inspector.innerText()).toContain(`span ${t2Id(n)}`);
    expect(await inspector.getByRole('heading', { level: 3 }).allInnerTexts()).toEqual([nameOf(n)]);
  };

  try {
    for (const [which, { trace, parents }] of Object.entries(fixtures) as ['A' | 'B', (typeof fixtures)['A']][]) {
      // The authorized waterfall read returns all ten spans with every recorded parent, including the absent 99.
      const expectedParents = Object.fromEntries(ids.map((id) => [id, null as string | null]));
      for (const [parent, child] of parents) expectedParents[t2Id(child)] = t2Id(parent);
      await eventually(
        () => s5Rows(context, A, T2_WATERFALL, [trace]).then((rows) => Object.fromEntries(rows.map((row) => [String(row.span_id), row.parent_span_id === null ? null : String(row.parent_span_id)]))),
        { timeout: 30_000 },
      ).toEqual(expectedParents);

      // The dedicated trace URL, directly: its waterfall is this exact read.
      const mark = proxy.seen.length;
      await open(board, `/t/${A.key}/observe/traces/${trace}?${new URLSearchParams(window)}`);
      const waterfalls = proxy.seen.slice(mark).filter((entry) => entry.sql === T2_WATERFALL);
      expect(waterfalls, which).toHaveLength(1);
      expect(waterfalls[0].params).toEqual([trace]);
      expect(waterfalls[0].status).toBe(200);
      expect(spanParam()).toBeNull();

      // The graph draws every span once, by its real ID, and each recorded link between loaded spans in its recorded direction.
      await switchTo('graph');
      await eventually(() => t2Graph(page).then((drawn) => drawn.edges)).toEqual(edgeIds(expectedEdges[which]));
      const drawn = await t2Graph(page);
      expect(drawn.nodes, which).toEqual([...ids].sort());
      expect(drawn.visible, which).toEqual([...ids].sort());
      expect(drawn.drawn, which).toEqual(edgeIds(expectedEdges[which]));
      if (which === 'B') {
        expect(drawn.edges.filter((edge) => edge.split('->').includes(t2Id(8)))).toEqual([]);
        expect(drawn.nodes).not.toContain(t2Id(99));
        expect(drawn.edges.filter((edge) => edge.split('->').includes(t2Id(99)))).toEqual([]);
      }
    }

    // On B's trace: select the cycle member 9, the orphan 8 and the grouped call 5 from the graph.
    for (const n of [9, 8, 5]) {
      const id = t2Id(n);
      const selected = await counted(() => graph.locator(`button[data-span="${id}"]`).click(), () => inspecting(n));
      expect(spanParam()).toBe(id);
      expect(selected.reads).toEqual({ waterfall: 0, span: 1, log: 0, list: 0 });
      expect(selected.details).toHaveLength(1);
      expect(JSON.stringify(selected.details[0].params)).toContain(id);
      expect(selected.browser).toEqual([expect.stringMatching(/\/observe\/span(\.data)?\?/)]);
      expect(new URLSearchParams(selected.browser[0].split('?')[1]).get('span')).toBe(id);
      expect(await graphSelected()).toEqual([id]);
      await switchTo('tree');
      expect(await listSelected()).toEqual([id]);
      await inspecting(n);
      await switchTo('waterfall');
      expect(await listSelected()).toEqual([id]);
      await inspecting(n);
      await switchTo('graph');
      expect(await graphSelected()).toEqual([id]);
      await inspecting(n);
    }

    // Back walks the selections in reverse: each restored span shows in the graph and inspector, and the trace is never read again.
    for (const n of [8, 9]) {
      const id = t2Id(n);
      const back = await counted(() => page.goBack(), () => inspecting(n));
      expect(spanParam()).toBe(id);
      expect(back.reads.waterfall).toBe(0);
      expect(back.reads.list).toBe(0);
      expect(back.details).toHaveLength(1);
      expect(back.browser).toEqual([expect.stringMatching(/\/observe\/span(\.data)?\?/)]);
      expect(new URLSearchParams(back.browser[0].split('?')[1]).get('span')).toBe(id);
      expect(JSON.stringify(back.details[0].params)).toContain(id);
      expect(await graphSelected()).toEqual([id]);
      await switchTo('tree');
      expect(await listSelected()).toEqual([id]);
      await switchTo('graph');
    }
    const cleared = await counted(() => page.goBack(), () => eventually(spanParam).toBeNull());
    expect(cleared.upstream).toEqual([]);
    expect(cleared.browser).toEqual([]);
    expect(await graphSelected()).toEqual([]);
    expect((await t2Graph(page)).edges).toEqual(edgeIds(expectedEdges.B));
  } finally {
    await context.close();
  }
}, 2 * timeout);

test('Rust deep link boots an interactive sign-in page without the Node host', async () => {
  const context = await chrome.newContext(browserContext);
  try {
    const page = await context.newPage();
    const errors: string[] = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const document = await page.goto(new URL(verify(A), fixture.server).href);
    expect(document?.status()).toBe(200);
    await page.getByLabel('Username').fill(`${A.service}-human`);
    await page.getByLabel('Password').fill(fixture.humanPassword);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await eventually(() => page.locator('main').innerText()).toContain('alpha-prompt');
    expect(new URL(page.url()).pathname).toBe(verify(A));
    expect(errors).toEqual([]);
  } finally {
    await context.close();
  }
}, timeout);

test('Verify loads the seeded first page through three tenant searches', async () => {
  const context = await chrome.newContext(browserContext);
  try {
    const page = await context.newPage();
    await s5SignIn(page, A, `${A.service}-human`, `/t/${A.key}`);
    await page.waitForLoadState('networkidle');
    const seeded = await s5Rows(context, A,
      'SELECT execution_id FROM bifrost.verification.execution_inputs WHERE subject_card_uid = $1 AND origin = $2 ORDER BY recorded_at DESC, execution_id DESC',
      [A.prompt, 'direct']);
    expect(seeded).toHaveLength(A.records);
    const expected = seeded.slice(0, 50).map((row) => String(row.execution_id));
    expect(new Set(expected).size).toBe(50);
    const held: Route[] = [];
    const observed: Request[] = [];
    await page.route(
      (url) => url.origin === fixture.origin && (url.pathname.startsWith('/v1/') || url.pathname === '/auth/browser/session'),
      (route) => {
        const request = route.request();
        observed.push(request);
        if (request.method() === 'POST') held.push(route);
        else return route.continue();
      },
    );
    const from = new Date(Number(BigInt(fixture.seededAt) / 1_000_000n) - 3_600_000);
    const to = new Date(Date.now() + 300_000);
    const params = new URLSearchParams({ from: from.toISOString(), to: to.toISOString(), where_sql: "origin = 'direct'" });
    const mark = proxy.seen.length;
    await page.goto(fixture.origin + verify(A, '?' + params), { waitUntil: 'domcontentloaded' });
    await eventually(() => held.length || proxy.seen.slice(mark).some((entry) => entry.sql)).toBeTruthy();
    expect(proxy.seen.slice(mark).filter((entry) => entry.sql)).toEqual([]);
    await eventually(() => held.length).toBe(3);
    expect(observed.map((request) => request.method())).toEqual(['GET', 'POST', 'POST', 'POST']);
    const session = new URL(observed[0].url());
    expect(session.pathname).toBe('/auth/browser/session');
    expect(session.searchParams.get('tenant')).toBe(A.key);
    expect((await observed[0].response())?.ok()).toBe(true);
    const reads = held.map((route) => route.request());
    expect(new Set(reads.map((request) => new URL(request.url()).pathname)).size).toBe(3);
    for (const request of reads) {
      expect(new URL(request.url()).pathname.startsWith(`/v1/tenants/${A.key}/`)).toBe(true);
      expect(request.postDataJSON()).toMatchObject({ where_sql: params.get('where_sql') });
    }
    // Fetch the real responses without releasing any to the application.
    const replies = await Promise.all(held.map(async (route) => {
      const response = await route.fetch();
      expect(response.ok()).toBe(true);
      return { route, response, body: await response.json() };
    }));
    const rows = replies.find(({ body }) => Array.isArray(body.items) && body.items[0]?.execution_id);
    expect(rows).toBeDefined();
    expect(rows!.body.items.map((item: { execution_id: string }) => item.execution_id)).toEqual(expected);
    expect(rows!.body.next_cursor).toBeTruthy();
    await rows!.route.fulfill({ response: rows!.response });
    const shown = page.getByRole('row').filter({ hasText: 'alpha-prompt' });
    await eventually(() => shown.count()).toBe(50);
    const paths = await shown.evaluateAll((elements) => elements.map((row) =>
      row.querySelector<HTMLAnchorElement>('a[href*="/verify/executions/"]')?.pathname));
    expect(paths).toEqual(expected.map((id) => `/t/${A.key}/verify/executions/${id}`));
    const support = replies.filter((reply) => reply !== rows);
    const values = support.find(({ route }) => {
      const fields = route.request().postDataJSON().fields;
      return Array.isArray(fields) && fields.includes('status') && fields.includes('verdict');
    });
    expect(values).toBeDefined();
    const summary = support.find((reply) => reply !== values)!;
    await summary.route.fulfill({ response: summary.response });
    await eventually(() => page.locator('main').innerText()).toContain(`${A.records} in range`);
    await values!.route.fulfill({ response: values!.response });
    await eventually(() => s5Headlines(page)).toEqual([String(A.records), String(A.records)]);
    await page.waitForLoadState('networkidle');
    expect(observed).toHaveLength(4);
    expect(proxy.seen.slice(mark).filter((entry) => entry.sql)).toEqual([]);
    expect(await page.locator('main').innerText()).not.toContain('beta-prompt');
  } finally {
    await context.close();
  }
}, timeout);

test('Verify opens the one execution selected by its exact WHERE value', async () => {
  const context = await chrome.newContext(browserContext);
  try {
    const page = await context.newPage();
    await s5SignIn(page, A, `${A.service}-human`, `/t/${A.key}`);
    const rows = await s5Rows(context, A, 'SELECT execution_id FROM bifrost.verification.execution_inputs WHERE subject_card_uid = $1 AND origin = $2', [A.prompt, 'direct']);
    expect(rows).toHaveLength(A.records);
    const id = String(rows.at(-1)!.execution_id);
    const params = new URLSearchParams({
      from: new Date(Number(BigInt(fixture.seededAt) / 1_000_000n) - 3_600_000).toISOString(),
      to: new Date(Date.now() + 300_000).toISOString(),
      where_sql: `execution_id = '${id}'`,
    });
    await page.goto(fixture.origin + verify(A, '?' + params), { waitUntil: 'networkidle' });
    const match = page.getByRole('row').filter({ hasText: 'alpha-prompt' });
    await eventually(() => match.count()).toBe(1);
    await match.getByRole('cell').first().click();
    await eventually(() => new URL(page.url()).pathname).toBe(`/t/${A.key}/verify/executions/${id}`);
  } finally {
    await context.close();
  }
}, timeout);
