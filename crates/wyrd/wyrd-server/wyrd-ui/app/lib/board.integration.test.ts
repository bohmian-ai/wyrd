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
import { createServer, request as forward, type IncomingMessage, type OutgoingHttpHeaders, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { chromium, type Browser, type BrowserContext, type Page, type Request, type Route } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { LIVE_MS } from './board';

type Tenant = { key: string; service: string; verifier: string; records: number; adminKey: string; prompt: string; dashboard: string };
type Fixture = { origin: string; server: string; seededAt: string; humanPassword: string; pullHeads: [string, string]; tenants: [Tenant, Tenant] };

const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
const [A, B] = fixture?.tenants ?? [];
const timeout = 120_000;

/** Poll `read` until its assertion passes, for longer than a navigation that discovers routes first takes. */
const eventually = <T>(read: () => T | Promise<T>, options?: { timeout?: number }) => expect.poll(read, { timeout: 15_000, interval: 100, ...options });

/** One upstream request the BFF made: its method, path with query, and for a query its SQL. */
type Upstream = { method: string; path: string; sql?: string };

/**
 * A reverse proxy in front of the Wyrd server that records every request
 * the BFF sends upstream, with each query's SQL.
 */
function recordingProxy() {
  const seen: Upstream[] = [];
  const target = new URL(fixture.server);
  const server = createServer((incoming: IncomingMessage, outgoing: ServerResponse) => {
    const path = incoming.url ?? '/';
    const entry: Upstream = { method: incoming.method ?? 'GET', path };
    seen.push(entry);
    if (path.startsWith('/v1/query')) {
      const chunks: Buffer[] = [];
      incoming.on('data', (chunk: Buffer) => chunks.push(chunk));
      incoming.on('end', () => (entry.sql = (JSON.parse(Buffer.concat(chunks).toString() || '{}') as { sql?: string }).sql));
    }
    const out = forward({ host: target.hostname, port: target.port, method: incoming.method, path, headers: { ...incoming.headers, host: target.host } }, (reply) => {
      outgoing.writeHead(reply.statusCode ?? 502, reply.headers);
      reply.pipe(outgoing);
    });
    out.on('error', () => outgoing.destroy());
    incoming.pipe(out);
  });
  return { seen, server };
}

let proxy: ReturnType<typeof recordingProxy>;
let bff: { url: string; stop: () => void };
let chrome: Browser;

beforeAll(async () => {
  proxy = recordingProxy();
  await new Promise<void>((resolve) => proxy.server.listen(0, '127.0.0.1', resolve));
  const upstream = `http://127.0.0.1:${(proxy.server.address() as AddressInfo).port}`;
  const port = await new Promise<number>((resolve) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as AddressInfo;
      probe.close(() => resolve(port));
    });
  });
  const child = spawn('node', ['build/index.js'], {
    env: { ...process.env, HOST: '127.0.0.1', PORT: String(port), ORIGIN: fixture.origin, WYRD_SERVER_URL: upstream },
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  bff = {
    url: await new Promise<string>((resolve, reject) => {
      child.stdout.on('data', (chunk: Buffer) => {
        process.stdout.write(chunk);
        if (/listening on/i.test(chunk.toString())) resolve(`http://127.0.0.1:${port}`);
      });
      child.once('exit', (code) => reject(new Error(`the BFF exited with ${code} before listening`)));
    }),
    stop: () => child.kill(),
  };
  chrome = await chromium.launch({ args: [`--host-rules=MAP ${new URL(fixture.origin).host} ${new URL(bff.url).host}`] });
}, timeout);

afterAll(async () => {
  await chrome?.close();
  bff?.stop();
  proxy?.server.close();
});

/** A signed-in page, its BFF data and support requests, and the requests a scenario holds. */
type Board = { context: BrowserContext; page: Page; requests: string[]; held: Set<Request>; idle: () => Promise<void>; forget: (request: Request) => void };

/**
 * A page signed in to both workspaces with their API keys, recording every
 * BFF data or support request. `idle` resolves once no request but a held
 * one (or route discovery's) has been in flight for half a second.
 */
async function signedIn(): Promise<Board> {
  const context = await chrome.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  for (const tenant of [B, A]) {
    await page.goto(`${fixture.origin}/t/${tenant.key}/login/api-key`, { waitUntil: 'networkidle' });
    await page.getByLabel('API key').fill(tenant.adminKey);
    await page.getByRole('button', { name: 'Sign in with API key' }).click();
    await page.waitForURL(`${fixture.origin}/t/${tenant.key}`);
  }
  const requests: string[] = [];
  const held = new Set<Request>();
  const flying = new Set<Request>();
  let last = Date.now();
  context.on('request', (request) => {
    // Route discovery's manifest fetch may never report its end; it reads no data.
    if (!new URL(request.url()).pathname.startsWith('/__manifest')) flying.add(request);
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

/** What one upstream query reads: the list, one facet's counts, or a chart. */
function kind(entry: Upstream): string {
  const sql = entry.sql ?? '';
  const facet = /^SELECT (\w+) AS value, count\(\*\)/.exec(sql);
  if (facet) return `facet:${facet[1]}`;
  return / LIMIT 51$/.test(sql) && !/GROUP BY/.test(sql) ? 'list' : 'chart';
}

/** The upstream queries, by `kind`, since `mark`. */
const queriesSince = (mark: number) => proxy.seen.slice(mark).filter((entry) => entry.path.startsWith('/v1/query')).map(kind);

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
    await open(board, logs(A));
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
    await eventually(() => page.locator('main').innerText()).toContain('70 executions');
    const verifySupport = await holding(board, /\/verify\/support\?/);
    await drag(page, 0.05, 0.3);
    await eventually(() => new URL(page.url()).searchParams.get('from')).not.toBeNull();
    await eventually(() => page.locator('main').innerText()).not.toContain('alpha-verifier');
    expect(await page.locator('main').innerText()).not.toContain('70 executions');
    const before = verifySupport.held.length;
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await eventually(() => verifySupport.held.length).toBeGreaterThan(before);
    for (let index = before; index < verifySupport.held.length; index += 1) await verifySupport.release(index);
    await eventually(() => page.locator('main').innerText()).toContain('70 executions');
    for (let index = 0; index < before; index += 1) await verifySupport.release(index);
    await board.idle();
    expect(await page.locator('main').innerText()).toContain('70 executions');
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

    // Logs: closing both defaults is an explicit empty choice that paging, sorting and the inspector keep.
    await open(board, logs(A));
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
    expect(calls(mark)).toEqual([`GET /auth/browser/session?tenant=${A.key}`, `POST /v1/verification/executions/${execution}/cancel`]);
  } finally {
    await context.close();
  }
}, timeout);

/** A browser context signed in to `A` as its local User by password and to `B` with its API key. */
async function humanInA() {
  const context = await chrome.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  await page.goto(`${fixture.origin}/t/${A.key}/login`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(`${A.service}-human`);
  await page.getByLabel('Password').fill(fixture.humanPassword);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(`${fixture.origin}/t/${A.key}`);
  await page.goto(`${fixture.origin}/t/${B.key}/login/api-key`, { waitUntil: 'networkidle' });
  await page.getByLabel('API key').fill(B.adminKey);
  await page.getByRole('button', { name: 'Sign in with API key' }).click();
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
      expect(count(upstream, 'GET /v1/principals/me'), `${path}: ${upstream.join(', ')}`).toBe(1);
      expect(html).toContain(`${A.service}-human`);
      // Only Account enumerates every live session, through its own read.
      expect(count(upstream, 'GET /auth/browser/session'), path).toBe(path.endsWith('/account') ? 1 : 0);
      if (path.endsWith('/account')) expect(html).toContain(B.key);
    }
    // A principal that is not a User shows as its API key.
    const { html, upstream } = await documentOf(context, `/t/${B.key}`);
    expect(count(upstream, selected(B))).toBe(1);
    expect(count(upstream, 'GET /v1/principals/me')).toBe(1);
    expect(html).toContain('>API key<');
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
    const listed = (await (await fetch(`${fixture.server}/v1/principals?limit=50`, { headers: auth })).json()) as { principals: { principal_id: string; name?: string | null }[] };
    const human = listed.principals.find((principal) => principal.name === `${A.service}-human`);
    expect(human, JSON.stringify(listed)).toBeTruthy();
    const granted = await fetch(`${fixture.server}/v1/access/bindings`, {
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
    expect(upstream.filter((entry) => !entry.path.startsWith('/v1/query')).map((entry) => `${entry.method} ${entry.path}`)).toEqual([`GET /auth/browser/session?tenant=${A.key}`]);
    for (const entry of upstream.filter((each) => each.path.startsWith('/v1/query'))) expect(entry.sql).toContain("requested_model['model']");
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
    // Observe Logs: Older, Newer, back to the same first page.
    await open(board, logs(A));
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
  const execute = new RegExp(`^/v1/analytics/dashboards/${A.dashboard}/execute$`);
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
  const asset = new RegExp(`^/v1/analytics/assets/${A.dashboard}$`);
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
