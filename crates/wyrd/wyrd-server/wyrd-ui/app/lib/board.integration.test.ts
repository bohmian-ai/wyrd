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
import { createServer, request as forward, type IncomingMessage, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { chromium, type Browser, type BrowserContext, type Page, type Request, type Route } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';

type Tenant = { key: string; service: string; verifier: string; records: number; adminKey: string; prompt: string };
type Fixture = { origin: string; server: string; seededAt: string; tenants: [Tenant, Tenant] };

const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
const [A, B] = fixture?.tenants ?? [];
const timeout = 120_000;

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
  await page.route(
    (url) => pattern.test(url.pathname + url.search),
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
    stop: () => page.unroute((url) => pattern.test(url.pathname + url.search)),
  };
}

/** Navigate within the loaded document, as an in-app link does. */
const route = (page: Page, to: string) => page.evaluate((path) => (window as unknown as { __reactRouterDataRouter: { navigate: (to: string) => Promise<void> } }).__reactRouterDataRouter.navigate(path), to);

/** The record IDs (`<service>-NNN`) the main region shows, in order. */
async function shownIds(page: Page, service: string): Promise<string[]> {
  return (await page.locator('main').innerText()).match(new RegExp(`\\b${service}-\\d{3}\\b`, 'g')) ?? [];
}

/** The text of the facet rail's values. */
const railText = (page: Page) => page.getByText('Click a value to add it to WHERE').locator('..').innerText().catch(() => '');

/** The seeded logs of `tenant` inside `[from, to)`. */
function seededIn(tenant: Tenant, from: string, to: string): number {
  const now = BigInt(fixture.seededAt);
  const [lo, hi] = [BigInt(Date.parse(from)) * 1_000_000n, BigInt(Date.parse(to)) * 1_000_000n];
  return Array.from({ length: tenant.records }, (_, index) => now - 30_000_000_000n * BigInt(index + 1)).filter((at) => at >= lo && at < hi).length;
}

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
  await page.goto(`${fixture.origin}${path}`);
  await page.waitForFunction(() => '__reactRouterDataRouter' in window);
  await idle();
}

const logs = (tenant: Tenant, search = '') => `/t/${tenant.key}/observe?signal=logs${search}`;
const verify = (tenant: Tenant, search = '') => `/t/${tenant.key}/verify${search}`;

test('17: a same-document workspace change shows only the destination, holding its support and dropping the older reply', async () => {
  const board = await signedIn();
  const { page, context } = board;
  try {
    // Each board's list names the workspace's own records before its support answers; its support adds the rest.
    // Only support names a Verifier, and only support fills the facet rail.
    for (const [path, own, answered] of [
      [logs, 'beta-0', () => railText(page)],
      [verify, 'beta-prompt', () => page.locator('main').innerText()],
    ] as const) {
      const settled = path === logs ? 'beta' : 'beta-verifier';
      // B's support is held from its first load, so B has never shown an answer.
      const support = await holding(board, /\/support\?/);
      await open(board, path(B));
      await expect.poll(() => page.locator('main').innerText()).toContain(own);
      const fromB = support.held.length;
      expect(fromB).toBeGreaterThan(0);
      // A, with its support in flight too.
      await route(page, path(A));
      await expect.poll(() => page.locator('main').innerText()).toContain('alpha-');
      await expect.poll(() => support.held.length).toBeGreaterThan(fromB);
      const fromA = support.held.length;
      // Back to B in the same document: B's support is held again, and A's older replies are released.
      await page.goBack();
      await expect.poll(() => page.locator('main').innerText()).toContain(own);
      await expect.poll(() => support.held.length).toBeGreaterThan(fromA);
      for (let index = 0; index < fromA; index += 1) await support.release(index);
      await board.idle();
      expect(await page.locator('main').innerText()).not.toContain('alpha');
      expect(await answered()).not.toContain(settled);
      expect(await railText(page)).toBe('');
      // B's own support settles normally.
      await support.stop();
      for (let index = fromA; index < support.held.length; index += 1) await support.release(index);
      await expect.poll(answered).toContain(settled);
      expect(await railText(page)).toContain(path === logs ? 'beta' : 'completed');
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
    await expect.poll(() => railText(page)).toContain('70');
    const support = await holding(board, /\/observe\/support\?/);
    // Drag across the newest part of the hour, then reset, holding every support read.
    await drag(page, 0.75, 0.95);
    await expect.poll(() => new URL(page.url()).searchParams.get('from')).not.toBeNull();
    const zoomed = new URL(page.url()).searchParams;
    const inside = seededIn(A, zoomed.get('from')!, zoomed.get('to')!);
    expect(inside).toBeGreaterThan(0);
    expect(inside).toBeLessThan(A.records);
    await expect.poll(() => shownIds(page, A.service).then((ids) => ids.length)).toBe(Math.min(inside, 50));
    // While waiting, the old window's totals and counts are gone.
    expect(await railText(page)).not.toContain('70');
    const zoomReads = support.held.length;
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await expect.poll(() => new URL(page.url()).searchParams.get('from')).toBeNull();
    await expect.poll(() => support.held.length).toBeGreaterThan(zoomReads);
    // The reset window's replies first, then the superseded zoom's, late.
    for (let index = zoomReads; index < support.held.length; index += 1) await support.release(index);
    await expect.poll(() => railText(page)).toContain('70');
    for (let index = 0; index < zoomReads; index += 1) await support.release(index);
    await board.idle();
    expect(await railText(page)).toContain('70');
    expect(await railText(page)).not.toMatch(new RegExp(`alpha\\s+${inside}\\b`));
    await support.stop();
    expect((await shownIds(page, A.service)).slice(0, 2)).toEqual(['alpha-000', 'alpha-001']);

    // Verify: a window before every execution shows none, and its replies never show the whole hour's.
    await open(board, verify(A));
    await expect.poll(() => page.locator('main').innerText()).toContain('70 executions');
    const verifySupport = await holding(board, /\/verify\/support\?/);
    await drag(page, 0.05, 0.3);
    await expect.poll(() => new URL(page.url()).searchParams.get('from')).not.toBeNull();
    await expect.poll(() => page.locator('main').innerText()).not.toContain('alpha-verifier');
    expect(await page.locator('main').innerText()).not.toContain('70 executions');
    const before = verifySupport.held.length;
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await expect.poll(() => verifySupport.held.length).toBeGreaterThan(before);
    for (let index = before; index < verifySupport.held.length; index += 1) await verifySupport.release(index);
    await expect.poll(() => page.locator('main').innerText()).toContain('70 executions');
    for (let index = 0; index < before; index += 1) await verifySupport.release(index);
    await board.idle();
    expect(await page.locator('main').innerText()).toContain('70 executions');
    await verifySupport.stop();
  } finally {
    await context.close();
  }
}, timeout);

test('08: facets follow the URL through paging, close, Back and Forward at two sizes, and Logs keeps an explicit empty choice', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const facet = (name: string) => page.getByRole('button', { name: new RegExp(`^[+−] ${name}$`, 'i') });
  const expanded = (name: string, open: boolean) => () => expect.poll(() => facet(name).getAttribute('aria-expanded')).toBe(String(open));
  const firstId = (id: string) => () => expect.poll(() => shownIds(page, id.split('-')[0]).then((ids) => ids[0])).toBe(id);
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
    await expect.poll(() => new URL(page.url()).searchParams.get('log')).not.toBeNull();
    expect(empty()).toBe('');
    await page.getByRole('button', { name: 'Close log record' }).click();
    await expect.poll(() => new URL(page.url()).searchParams.get('log')).toBeNull();
    expect(empty()).toBe('');
    expect(new URL(page.url()).searchParams.get('sort')).toBe('time_unix_nano:asc');
    expect(await railText(page)).toBe('');
    expect((await shownIds(page, 'alpha'))[0]).toBe('alpha-069');

    // Verify keeps its default facets and reads an extra one once.
    await open(board, verify(A));
    await expect.poll(() => railText(page)).toContain('completed');
    const verifier = await step(board, () => facet('verifier').click(), expanded('verifier', true));
    expect(verifier.browser).toEqual([expect.stringMatching(/\/verify\/support\?.*facets=verifier_card_uid/)]);
    expect(verifier.upstream).toEqual(['facet:verifier_card_uid']);
    await expect.poll(() => railText(page)).toContain('alpha-verifier');
    expect(await step(board, () => facet('verifier').click(), expanded('verifier', false))).toEqual({ browser: [], upstream: [] });
    expect(await railText(page)).not.toContain('alpha-verifier');
    expect(await railText(page)).toContain('completed');
  } finally {
    await context.close();
  }
}, timeout);

/** The executions the Verify route's loader data lists, in order. */
const executionIds = (page: Page) =>
  page.evaluate(() => {
    const router = (window as unknown as { __reactRouterDataRouter: { state: { loaderData: Record<string, { list?: { result: { data?: { rows: { columns: { name: string }[]; rows: unknown[][] } } } } }> } } }).__reactRouterDataRouter;
    const rows = router.state.loaderData['routes/tenant-verify']?.list?.result.data?.rows;
    const at = rows?.columns.findIndex((c) => c.name === 'execution_id') ?? -1;
    return rows?.rows.map((row) => String(row[at])) ?? [];
  });

test('09: Older then Newer returns to the first page, and a population or sort change starts over', async () => {
  const board = await signedIn();
  const { page, context } = board;
  const ids = (from: number, count: number) => Array.from({ length: count }, (_, i) => `alpha-${String(from + i).padStart(3, '0')}`);
  const cursor = () => ['after', 'before'].some((key) => new URL(page.url()).searchParams.has(key));
  const showing = (expected: string[]) => () => expect.poll(() => shownIds(page, 'alpha')).toEqual(expected);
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

    // Verify: the same round trip by execution ID, then a population change and a sort change each start over.
    await open(board, verify(A));
    const top = await executionIds(page);
    expect(top).toHaveLength(50);
    const rest = () => executionIds(page).then((now) => now.length === 20 && now.every((id) => !top.includes(id)));
    await step(board, older, () => expect.poll(rest).toBe(true));
    const tail = await executionIds(page);
    await step(board, newer, () => expect.poll(() => executionIds(page)).toEqual(top));
    await step(board, older, () => expect.poll(rest).toBe(true));
    expect(cursor()).toBe(true);
    await step(board, () => page.getByRole('button', { name: /^failed\b/ }).first().click(), () => expect.poll(() => executionIds(page).then((now) => now.length)).toBe(23));
    expect(cursor()).toBe(false);
    await open(board, verify(A));
    await step(board, older, () => expect.poll(rest).toBe(true));
    expect(cursor()).toBe(true);
    await step(board, () => page.getByRole('columnheader', { name: /^Time/i }).getByRole('button').click(), () => expect.poll(() => new URL(page.url()).searchParams.get('sort')).not.toBeNull());
    expect(cursor()).toBe(false);
    expect(await executionIds(page)).toEqual([...top, ...tail].reverse().slice(0, 50));
  } finally {
    await context.close();
  }
}, timeout);
