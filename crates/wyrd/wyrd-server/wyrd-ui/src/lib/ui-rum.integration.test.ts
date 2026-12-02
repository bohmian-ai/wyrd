/**
 * Real-browser RUM journeys. A customer shop served from loopback loads the
 * published `wyrd-ai/browser` build in Chromium and relays its batches through
 * its own backend, which ingests them as the shop's Service with the Node SDK.
 * The production BFF (`node build`) then shows what a real Wyrd server over
 * repository Postgres stored, and a counting hop between the BFF and the
 * server pins the RUM reads each page load issues. Nothing here mocks the
 * server, the relay, or the BFF.
 */
import { execFileSync, spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { createServer as createHttpServer, request as httpRequest, type IncomingHttpHeaders, type IncomingMessage, type ServerResponse } from 'node:http';
import { createServer } from 'node:net';
import { join, resolve } from 'node:path';
import { chromium, type Browser, type Page } from 'playwright';
import { expect, vi } from 'vitest';
import { serverTest } from '../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/server';
import { Rum, WyrdClient, WyrdError, type RumBatch, type RumEvent } from 'wyrd-ai';
import type { BrowserRum, RumDiagnostics } from 'wyrd-ai/browser';
import { exportOtlp } from '$lib/ui-signals.integration';
import type { RumExplored } from '$lib/rum-host';

vi.setConfig({ testTimeout: 300_000 });

/** The fixture tenant's key, the tenant the shop's Service and its readers live in. */
const TENANT = 'test-tenant-1';
/** The shop's RUM application. */
const APP = 'shop';
/** The published browser build and the one dependency it imports. */
const SDK_DIST = resolve('../../../../sdks/wyrd-sdk-ts/wyrd/dist');
const WEB_VITALS = resolve('../../../../sdks/wyrd-sdk-ts/wyrd/node_modules/web-vitals/dist/web-vitals.js');
/** The shop's minified script: `add` reads a property of an undefined argument. */
const APP_JS = 'function add(a,b){return a.b.c}\n';
/** The private map of `APP_JS` the shop's CI uploads; it names `src/math.ts`. */
const MAP = '{"version":3,"sources":["src/math.ts"],"sourceRoot":"webpack://","names":["add"],"mappings":"AAAA,UAAAA,iBACE;","sourcesContent":["secret source"]}';
/** Values the shop's page holds that collection must never carry. */
const SECRETS = ['cookie-secret', 'form-secret', 'body-secret', 'query-secret', 'token-secret'];

declare global {
  interface Window {
    wyrd: typeof import('wyrd-ai/browser');
    rum: BrowserRum;
  }
}

/** A free loopback port, so a server's URL is known before it starts. */
async function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const address = probe.address();
      probe.close(() => (typeof address === 'object' && address ? resolve(address.port) : reject(new Error('no port'))));
    });
  });
}

/** Listen with `handler` on a free loopback port. */
async function listen(handler: (req: IncomingMessage, res: ServerResponse) => void) {
  const server = createHttpServer(handler);
  const port = await freePort();
  await new Promise<void>((resolve) => server.listen(port, '127.0.0.1', resolve));
  return { url: `http://127.0.0.1:${port}`, stop: () => server.close() };
}

/** A request's whole body. */
async function body(req: IncomingMessage): Promise<Buffer> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) chunks.push(chunk as Buffer);
  return Buffer.concat(chunks);
}

/** The production BFF build in front of `serverUrl`; resolves once it listens. */
async function startBff(serverUrl: string): Promise<{ url: string; stop: () => void }> {
  const port = await freePort();
  const url = `http://127.0.0.1:${port}`;
  const child = spawn('node', ['build'], {
    env: { ...process.env, HOST: '127.0.0.1', PORT: String(port), ORIGIN: url, WYRD_SERVER_URL: serverUrl },
    stdio: ['ignore', 'pipe', 'inherit']
  });
  await new Promise<void>((resolve, reject) => {
    child.stdout.on('data', (chunk: Buffer) => /Listening on/.test(chunk.toString()) && resolve());
    child.once('exit', (code) => reject(new Error(`the BFF exited with ${code} before listening`)));
  });
  return { url, stop: () => child.kill() };
}

/** A loopback hop to `target` that records the method, path and query (less the time window) of every request it forwards. */
async function countingHop(target: string) {
  const seen: string[] = [];
  const hop = await listen((req, res) => {
    const url = new URL(req.url ?? '/', target);
    for (const key of ['from', 'to']) url.searchParams.delete(key);
    seen.push(`${req.method} ${url.pathname}${url.search}`);
    const upstream = httpRequest(new URL(req.url ?? '/', target), { method: req.method, headers: req.headers }, (answer) => {
      res.writeHead(answer.statusCode ?? 502, answer.headers);
      answer.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    req.pipe(upstream);
  });
  return {
    ...hop,
    /** The RUM reads forwarded since the last call, in order. */
    take(): string[] {
      const rum = seen.filter((each) => each.includes('/v1/rum/'));
      seen.length = 0;
      return rum;
    }
  };
}

/** One request the shop's backend or the third party received. */
type Received = { readonly method: string; readonly path: string; readonly headers: IncomingHttpHeaders };

/**
 * The customer's shop: its page, its published browser build, its API, and
 * its same-origin RUM relay, which ingests each batch as the shop's Service.
 * `relay` is `down` to answer 503, or `hung` to hold each batch until it is
 * set back to `up`. An `/api/` request carrying `traceparent` continues that
 * trace in the shop's backend span, exported over OTLP.
 */
async function startShop(rum: Rum, exportSpan: (traceparent: string) => Promise<void>) {
  const batches: RumBatch[] = [];
  const api: Received[] = [];
  const held: (() => void)[] = [];
  const shop = {
    relay: 'up' as 'up' | 'down' | 'hung',
    batches,
    api,
    setRelay(next: 'up' | 'down' | 'hung') {
      shop.relay = next;
      if (next !== 'hung') for (const release of held.splice(0)) release();
    }
  };
  const page = `<!doctype html><html><head><title>Shop</title>
<script type="importmap">{"imports":{"web-vitals":"/vendor/web-vitals.js"}}</script>
<script src="/assets/app.js"></script>
<script type="module">import * as wyrd from '/sdk/browser.js'; window.wyrd = wyrd;</script>
</head><body><h1>Shop</h1><p>A page with enough text to paint a contentful element.</p>
<form><label>Card <input id="card" name="card"></label></form><button id="buy" type="button">Buy</button></body></html>`;
  const served = await listen(async (req, res) => {
    const url = new URL(req.url ?? '/', 'http://shop');
    if (req.method === 'POST' && url.pathname === '/rum') {
      const batch = JSON.parse((await body(req)).toString()) as RumBatch;
      batches.push(batch);
      if (shop.relay === 'hung') await new Promise<void>((release) => held.push(release));
      if (shop.relay !== 'up') return void res.writeHead(503).end();
      try {
        const receipt = await rum.ingest(APP, batch);
        res.writeHead(202, { 'content-type': 'application/json' }).end(JSON.stringify(receipt));
      } catch (cause) {
        res.writeHead(cause instanceof WyrdError ? cause.status : 502).end();
      }
      return;
    }
    if (url.pathname.startsWith('/api/')) {
      await body(req);
      api.push({ method: req.method ?? '', path: url.pathname, headers: req.headers });
      const traceparent = req.headers.traceparent;
      if (typeof traceparent === 'string') await exportSpan(traceparent);
      return void res.writeHead(url.pathname === '/api/fail' ? 500 : 200, { 'content-type': 'application/json' }).end('{"ok":true}');
    }
    if (url.pathname.startsWith('/sdk/')) return void res.writeHead(200, { 'content-type': 'text/javascript' }).end(readFileSync(join(SDK_DIST, url.pathname.slice('/sdk/'.length))));
    if (url.pathname === '/vendor/web-vitals.js') return void res.writeHead(200, { 'content-type': 'text/javascript' }).end(readFileSync(WEB_VITALS));
    if (url.pathname === '/assets/app.js') return void res.writeHead(200, { 'content-type': 'text/javascript' }).end(APP_JS);
    res.writeHead(200, { 'content-type': 'text/html' }).end(page);
  });
  return Object.assign(shop, served);
}

/** A third-party origin the shop's page calls; it records what it was sent. */
async function startThirdParty() {
  const received: Received[] = [];
  const served = await listen((req, res) => {
    received.push({ method: req.method ?? '', path: new URL(req.url ?? '/', 'http://third').pathname, headers: req.headers });
    res.writeHead(200, { 'access-control-allow-origin': '*', 'content-type': 'text/plain' }).end('ok');
  });
  return { ...served, received };
}

/** One browser signed in to the fixture tenant with `apiKey` through the API-key page. */
async function signIn(browser: Browser, base: string, apiKey: string): Promise<Page> {
  const page = await (await browser.newContext()).newPage();
  await page.goto(`${base}/t/${TENANT}/login/api-key`);
  await page.getByLabel('API key').fill(apiKey);
  await page.getByRole('button', { name: 'Sign in with API key' }).click();
  await page.waitForURL(`${base}/t/${TENANT}`);
  return page;
}

/** The shop's page in a fresh browser context, its module build loaded. */
async function openShop(browser: Browser, url: string, init?: () => void): Promise<{ page: Page; loaded: string[] }> {
  const context = await browser.newContext();
  if (init) await context.addInitScript(init);
  const page = await context.newPage();
  const loaded: string[] = [];
  page.on('request', (request) => loaded.push(request.url()));
  await page.goto(url);
  await page.waitForFunction(() => 'wyrd' in window);
  return { page, loaded };
}

/** Every event the relay received, in arrival order. */
const relayed = (batches: readonly RumBatch[]) => batches.flatMap((batch) => batch.events);

/** Wait until `page`'s collector has delivered at least `count` events. */
const delivered = (page: Page, count: number) => page.waitForFunction((n) => window.rum.diagnostics().delivered >= n, count);

let built = false;

/** Builds the production BFF once for the file; a running host never sees its build replaced. */
const buildUi = () => {
  if (built) return;
  execFileSync('pnpm', ['exec', 'vite', 'build'], { stdio: 'inherit', env: { ...process.env, VITEST: '' } });
  built = true;
};

/** The built BFF behind a counting hop, a browser, the shop with its relay and third party, and the shop's readers. */
const test = serverTest().extend<{
  ui: {
    base: string;
    browser: Browser;
    hop: Awaited<ReturnType<typeof countingHop>>;
    shop: Awaited<ReturnType<typeof startShop>>;
    third: Awaited<ReturnType<typeof startThirdParty>>;
    rum: Rum;
    adminKey: string;
    analystKey: string;
    viewerKey: string;
    emptyKey: string;
    flush: () => void;
    /** Bifrost executions the server has run for the shop's tenant, or the empty tenant's; cumulative. */
    reads: (tenant?: 'empty') => number;
  };
}>({
  ui: [
    async ({ server }, use) => {
      buildUi();
      const adminKey = server.bootstrapService(['admin'], APP);
      const analystKey = server.scopedApiKey('rum_analyst', ['cards:read', 'bifrost_query:read']);
      const viewerKey = server.scopedApiKey('rum_viewer', ['cards:read']);
      const emptyTenant = server.seedTenant('rum-empty');
      const emptyKey = server.bootstrapServiceInTenant(emptyTenant, ['admin'], 'rum_empty_admin');
      const rum = await Rum.connect({ client: WyrdClient.connect({ serverUrl: server.baseUrl, credential: adminKey }) });
      await rum.putApplication(APP, { service: APP, environments: ['production'] });
      await rum.uploadSource(APP, { release: '1.0.0', minified_path: '/assets/app.js', debug_id: null }, new TextEncoder().encode(MAP));
      const exportSpan = async (traceparent: string) => {
        const [, traceId, parentSpanId] = traceparent.split('-');
        const start = BigInt(Date.now()) * 1_000_000n;
        await exportOtlp(server, adminKey, '/v1/traces', {
          resourceSpans: [
            {
              resource: { attributes: [{ key: 'service.name', value: { stringValue: APP } }] },
              scopeSpans: [
                {
                  scope: { name: 'shop-backend' },
                  spans: [{ traceId, spanId: crypto.randomUUID().replaceAll('-', '').slice(0, 16), parentSpanId, name: 'GET /api/cart', kind: 2, startTimeUnixNano: String(start), endTimeUnixNano: String(start + 2_000_000n), status: { code: 1 } }]
                }
              ]
            }
          ]
        });
      };
      const shop = await startShop(rum, exportSpan);
      const third = await startThirdParty();
      const hop = await countingHop(server.baseUrl);
      const bff = await startBff(hop.url);
      const browser = await chromium.launch();
      try {
        await use({ base: bff.url, browser, hop, shop, third, rum, adminKey, analystKey, viewerKey, emptyKey, flush: () => server.flushBifrost(), reads: (tenant) => server.bifrostReadDecisionCount(tenant ? emptyTenant : undefined) });
      } finally {
        await browser.close();
        bff.stop();
        hop.stop();
        shop.stop();
        third.stop();
      }
    },
    { scope: 'file' }
  ]
});

/** Full-page screenshots of `url` in light and dark at desktop and phone widths, as `rum-<name>-<mode>-<width>.png`, when `WYRD_UI_CAPTURE_DIR` is set. */
async function capture(page: Page, url: string, name: string) {
  const shots = process.env.WYRD_UI_CAPTURE_DIR;
  if (!shots) return;
  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 900 });
    for (const mode of ['light', 'dark'] as const) {
      await page.context().addCookies([{ name: 'wyrd-mode', value: mode, url }]);
      await page.goto(url, { waitUntil: 'networkidle' });
      await page.screenshot({ path: join(shots, `rum-${name}-${mode}-${width}.png`), fullPage: true });
    }
  }
  await page.setViewportSize({ width: 1280, height: 900 });
}

test('a shop collects through its relay and the explorer reads sessions, errors, traces and performance', async ({ ui }) => {
  const { page: shopPage, loaded } = await openShop(ui.browser, `${ui.shop.url}/?token=token-secret`);
  await shopPage.evaluate(() => {
    document.cookie = 'shop_session=cookie-secret';
    window.rum = window.wyrd.initBrowserRum({
      endpoint: '/rum',
      release: '1.0.0',
      environment: 'production',
      traceTargets: [{ origin: location.origin, pathPrefix: '/api/' }],
      batch: { flushIntervalMs: 60_000 }
    });
  });
  await shopPage.locator('#card').fill('form-secret');
  await shopPage.locator('#buy').click();
  await shopPage.evaluate(async (third) => {
    await fetch('/api/cart', { method: 'POST', body: 'card=body-secret' });
    await new Promise((done) => {
      const xhr = new XMLHttpRequest();
      xhr.open('GET', '/api/cart?coupon=query-secret');
      xhr.onloadend = done;
      xhr.send();
    });
    await fetch(`${third}/pixel`);
    await fetch('/api/fail').catch(() => undefined);
    history.pushState({}, '', '/checkout');
    window.rum.addAction('checkout', { durationMs: 12 });
    setTimeout(() => (window as unknown as { add: (a?: unknown) => unknown }).add());
    void Promise.reject(new Error('payment declined'));
    await new Promise((done) => setTimeout(done, 100));
    Object.defineProperty(document, 'visibilityState', { value: 'hidden', configurable: true });
    document.dispatchEvent(new Event('visibilitychange', { bubbles: true }));
    await window.rum.flush();
  }, ui.third.url);
  await delivered(shopPage, 1);
  const diagnostics: RumDiagnostics = await shopPage.evaluate(() => window.rum.diagnostics());
  expect([diagnostics.state, diagnostics.sampled, diagnostics.queued, diagnostics.in_flight, diagnostics.last_failure]).toEqual(['started', true, 0, 0, null]);

  // Only the shop's own origin served the page: the browser build and its one dependency, no native addon, no Wyrd server.
  const scripts = loaded.filter((url) => url.endsWith('.js')).map((url) => new URL(url).pathname);
  expect(scripts.sort()).toEqual(['/assets/app.js', '/sdk/browser.js', '/vendor/web-vitals.js']);
  expect(loaded.every((url) => url.startsWith(ui.shop.url) || url.startsWith(ui.third.url))).toBe(true);

  // Views, fetch and XHR resources, an uncaught error, an unhandled rejection, a named action and vitals arrived; nothing private did.
  const events = relayed(ui.shop.batches);
  const text = JSON.stringify(ui.shop.batches);
  for (const secret of SECRETS) expect(text).not.toContain(secret);
  expect(ui.shop.batches.every((batch) => batch.sdk.name === 'wyrd-ai/browser' && batch.sample_rate === 1)).toBe(true);
  const views = events.flatMap((event) => (event.kind === 'view' ? [[event.view.name, event.view.loading_type]] : []));
  expect(views).toEqual([
    ['/', 'initial'],
    ['/checkout', 'route_change']
  ]);
  const resources = events.flatMap((event) => (event.kind === 'resource' ? [event.resource] : []));
  expect(resources.map((each) => [each.initiator, each.method, each.url, each.status_code])).toEqual([
    ['fetch', 'POST', `${ui.shop.url}/api/cart`, 200],
    ['xhr', 'GET', `${ui.shop.url}/api/cart`, 200],
    ['fetch', 'GET', `${ui.third.url}/pixel`, 200],
    ['fetch', 'GET', `${ui.shop.url}/api/fail`, 500]
  ]);
  const errors = events.flatMap((event) => (event.kind === 'error' ? [`${event.error.source} ${event.error.type}`] : []));
  expect(errors.sort()).toEqual(['error TypeError', 'unhandled_rejection Error']);
  expect(events.some((event) => event.kind === 'action' && event.action.name === 'checkout' && event.action.duration_ms === 12)).toBe(true);
  const lcp = events.find((event): event is Extract<RumEvent, { kind: 'vital' }> => event.kind === 'vital' && event.vital.name === 'LCP');
  expect(lcp?.vital.unit).toBe('ms');

  // Only the shop's API received trace context; the third party got none and no preflight, and its request is still a resource.
  expect(ui.shop.api.filter((each) => each.path === '/api/cart').map((each) => typeof each.headers.traceparent)).toEqual(['string', 'string']);
  expect(ui.third.received.map((each) => [each.method, each.headers.traceparent])).toEqual([['GET', undefined]]);
  const traced = resources.filter((each) => each.url.endsWith('/api/cart'));
  expect(traced.map((each) => `00-${each.trace_id}-${each.span_id}-01`)).toEqual(ui.shop.api.filter((each) => each.path === '/api/cart').map((each) => each.headers.traceparent));
  expect(resources.find((each) => each.url.endsWith('/pixel'))?.trace_id).toBeNull();
  ui.flush();

  // The explorer: a URL without a window resolves one and redirects; the first paint is then one read of
  // the selector, the application, its view and any open drawer; later navigation reads only what changed.
  // Each read is the Bifrost executions its sections need: one for a list, one for an open drawer, seven
  // for Performance.
  const page = await signIn(ui.browser, ui.base, ui.adminKey);
  const root = `${ui.base}/t/${TENANT}/rum`;
  const reads = (...queries: string[]) => queries.map((query) => `GET /v1/rum/explorer?${query}`);
  ui.hop.take();
  let before = ui.reads();
  await page.goto(root);
  const sessionRow = page.getByRole('region', { name: 'Sessions' }).getByRole('row');
  await sessionRow.nth(1).waitFor();
  expect(await sessionRow.count()).toBe(2);
  expect(await sessionRow.nth(1).textContent()).toContain('100%');
  expect(new URL(page.url()).searchParams.has('from')).toBe(true);
  expect(await page.getByTestId('rum-setup').textContent()).toContain(`Service ${APP}`);
  expect(ui.hop.take()).toEqual(reads('tab=sessions&applications=true'));
  expect(ui.reads() - before).toBe(1);

  // Opening the session reads only its timeline, never the list again, and links the traced request to its backend trace.
  before = ui.reads();
  await sessionRow.nth(1).getByRole('link').click();
  const timeline = page.getByRole('list', { name: 'Session timeline' });
  await timeline.getByText('route change').waitFor();
  const sessionId = new URL(page.url()).searchParams.get('session');
  expect(ui.hop.take()).toEqual(reads(`app=${APP}&session=${sessionId}`));
  expect(ui.reads() - before).toBe(1);
  expect(await timeline.textContent()).toContain('checkout');
  const traceLink = timeline.getByRole('link', { name: /^Trace / }).first();
  const traceId = new URL((await traceLink.getAttribute('href')) ?? '', ui.base).searchParams.get('trace');
  expect(traceId).toBe(traced[0]?.trace_id);
  await capture(page, page.url(), 'session');

  // The backend continued that trace, and Observe shows it to this reader.
  await page.goto(`${ui.base}${(await traceLink.getAttribute('href')) ?? ''}`);
  await page.getByText('GET /api/cart').first().waitFor();
  ui.hop.take();

  // A deep link is one read with both executions; closing its drawer reads nothing.
  before = ui.reads();
  await page.goto(`${root}?session=${sessionId}`);
  await timeline.waitFor();
  expect(ui.hop.take()).toEqual(reads(`tab=sessions&session=${sessionId}&applications=true`));
  expect(ui.reads() - before).toBe(2);
  before = ui.reads();
  await page.keyboard.press('Escape');
  await expect.poll(() => new URL(page.url()).searchParams.has('session')).toBe(false);
  await timeline.waitFor({ state: 'detached' });
  expect(ui.hop.take()).toEqual([]);
  expect(ui.reads() - before).toBe(0);

  // Changing the range resolves a new window and rereads the view alone, never the selector.
  await page.getByRole('group', { name: 'Range' }).getByRole('button', { name: '6h' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('range')).toBe('6h');
  await expect.poll(() => ui.hop.take()).toEqual(reads(`app=${APP}&tab=sessions`));
  expect(ui.reads() - before).toBe(1);

  // Errors group by exact type and message and open their occurrences; an occurrence's stack resolves
  // against the uploaded map for a source reader.
  before = ui.reads();
  await page.goto(`${root}?tab=errors`);
  const groups = page.getByRole('region', { name: 'Errors' }).getByRole('row');
  await groups.nth(2).waitFor();
  expect(await groups.count()).toBe(3);
  expect(await groups.filter({ hasText: 'TypeError' }).textContent()).toContain('~1');
  expect(ui.hop.take()).toEqual(reads('tab=errors&applications=true'));
  expect(ui.reads() - before).toBe(1);
  before = ui.reads();
  await groups.filter({ hasText: 'TypeError' }).getByRole('link').click();
  const occurrences = page.getByRole('region', { name: 'Occurrence list' }).getByRole('row');
  await occurrences.nth(1).waitFor();
  expect(await occurrences.count()).toBe(2);
  const typeError = events.find((event): event is Extract<RumEvent, { kind: 'error' }> => event.kind === 'error' && event.error.type === 'TypeError');
  const group = new URLSearchParams({ error_type: 'TypeError', message: typeError?.error.message ?? '' });
  expect(ui.hop.take()).toEqual(reads(`app=${APP}&${group}`));
  expect(ui.reads() - before).toBe(1);
  before = ui.reads();
  await occurrences.nth(1).getByRole('link').first().click();
  await page.getByTestId('rum-mapping').waitFor();
  expect(await page.getByTestId('rum-mapping').textContent()).toBe('Resolved');
  const errorId = new URL(page.url()).searchParams.get('error');
  expect(ui.hop.take()).toEqual(reads(`app=${APP}&error=${errorId}`));
  expect(ui.reads() - before).toBe(1);
  const frames = page.getByRole('region', { name: 'Original frames' });
  expect(await frames.textContent()).toContain('webpack://src/math.ts');
  expect(await page.content()).not.toContain('secret source');
  await capture(page, page.url(), 'error');
  ui.hop.take();

  // Performance: each view's latest vitals with their measured views, and the slowest requests, from seven reads.
  before = ui.reads();
  await page.goto(`${root}?tab=performance`);
  const lcpTile = page.getByTestId('rum-vital-LCP');
  await lcpTile.waitFor();
  expect(await lcpTile.textContent()).toMatch(/measured views/);
  expect(await page.getByRole('region', { name: 'Slowest requests' }).textContent()).toContain('/api/fail');
  expect(await page.getByTestId('rum-sampled').textContent()).toContain('Sampled at 100% of sessions');
  expect(ui.hop.take()).toEqual(reads('tab=performance&applications=true'));
  expect(ui.reads() - before).toBe(7);

  // An error opened over performance adds its one execution, and closing it reads nothing.
  before = ui.reads();
  await page.goto(`${root}?tab=performance&error=${errorId}`);
  await page.getByTestId('rum-mapping').waitFor();
  expect(ui.hop.take()).toEqual(reads(`tab=performance&error=${errorId}&applications=true`));
  expect(ui.reads() - before).toBe(8);
  before = ui.reads();
  await page.keyboard.press('Escape');
  await expect.poll(() => new URL(page.url()).searchParams.has('error')).toBe(false);
  await page.getByTestId('rum-mapping').waitFor({ state: 'detached' });
  expect(ui.hop.take()).toEqual([]);
  expect(ui.reads() - before).toBe(0);
  await capture(page, page.url(), 'performance');
  await capture(page, root, 'sessions');

  // A reader of events without source access sees the mapping status, never the original frames.
  const analyst = await signIn(ui.browser, ui.base, ui.analystKey);
  await analyst.goto(`${root}?tab=errors&error=${errorId}`);
  await analyst.getByTestId('rum-mapping').waitFor();
  expect(await analyst.getByTestId('rum-mapping').textContent()).toBe('Resolved');
  expect(await analyst.getByTestId('rum-source-hidden').isVisible()).toBe(true);
  expect(await analyst.getByRole('region', { name: 'Original frames' }).count()).toBe(0);
  await capture(analyst, analyst.url(), 'error-source-hidden');
});

test('the explorer names an empty tenant, a missing application and a refused reader', async ({ ui }) => {
  const empty = await (await ui.browser.newContext()).newPage();
  await empty.goto(`${ui.base}/t/rum-empty/login/api-key`);
  await empty.getByLabel('API key').fill(ui.emptyKey);
  await empty.getByRole('button', { name: 'Sign in with API key' }).click();
  await empty.waitForURL(`${ui.base}/t/rum-empty`);
  ui.hop.take();
  const before = ui.reads('empty');
  await empty.goto(`${ui.base}/t/rum-empty/rum`);
  await empty.getByText('No browser applications yet').waitFor();
  expect(ui.hop.take()).toEqual(['GET /v1/rum/explorer?tab=sessions&applications=true']);
  expect(ui.reads('empty') - before).toBe(0);
  await capture(empty, empty.url(), 'empty');

  const admin = await signIn(ui.browser, ui.base, ui.adminKey);
  // A missing application costs its one lookup in one read; no doomed view or drawer read follows.
  ui.hop.take();
  const beforeGone = ui.reads();
  await admin.goto(`${ui.base}/t/${TENANT}/rum?app=gone&session=00000000-0000-4000-8000-000000000000`);
  await admin.getByText('No application named gone').waitFor();
  expect(ui.hop.take()).toEqual(['GET /v1/rum/explorer?app=gone&tab=sessions&session=00000000-0000-4000-8000-000000000000&applications=true']);
  expect(ui.reads() - beforeGone).toBe(0);
  expect(await admin.locator('ul.apps').getByRole('link', { name: APP, exact: true }).count()).toBe(1);

  // A reader refused the application's events is refused before any event read.
  const viewer = await signIn(ui.browser, ui.base, ui.viewerKey);
  const beforeViewer = ui.reads();
  await viewer.goto(`${ui.base}/t/${TENANT}/rum?tab=errors&error_type=TypeError&message=x&error=00000000-0000-4000-8000-000000000000`);
  await viewer.getByText('WYRD_PERMISSION_403_DENIED_RBAC').first().waitFor();
  expect(await viewer.getByText('Not authorized').count()).toBeGreaterThan(0);
  expect(ui.reads() - beforeViewer).toBe(0);
  await capture(viewer, viewer.url(), 'denied');
});

test('host controls start, stop, clear, sample, filter and redact collection', async ({ ui }) => {
  const before = ui.shop.batches.length;
  const { page } = await openShop(ui.browser, `${ui.shop.url}/orders/42`);
  const states = await page.evaluate(async () => {
    window.rum = window.wyrd.initBrowserRum({
      endpoint: '/rum',
      release: '1.0.0',
      environment: 'production',
      initialState: 'stopped',
      signals: ['view', 'action'],
      session: { storage: 'memory' },
      normalizeRoute: (url) => url.pathname.replace(/\/\d+/g, '/:id'),
      beforeSend: (event) => (event.kind === 'action' && event.action.name === 'private' ? null : { ...event, user_id: event.user_id === null ? null : 'redacted' }),
      batch: { flushIntervalMs: 60_000 }
    });
    window.rum.addAction('while-stopped');
    const stopped = window.rum.diagnostics();
    window.rum.start();
    window.rum.addAction('queued-then-cleared');
    window.rum.stop();
    window.rum.addAction('after-stop');
    const paused = window.rum.diagnostics();
    window.rum.clear();
    const cleared = window.rum.diagnostics();
    window.rum.start();
    window.rum.setUser('person@example.test');
    history.pushState({}, '', '/cart');
    window.rum.addAction('private');
    window.rum.addAction('kept');
    window.rum.addError(new Error('not a collected signal'));
    await window.rum.flush();
    return { stopped, paused, cleared, final: window.rum.diagnostics() };
  });
  expect([states.stopped.state, states.stopped.queued, states.stopped.sampled]).toEqual(['stopped', 0, null]);
  expect([states.paused.state, states.paused.queued]).toEqual(['stopped', 2]);
  expect([states.cleared.queued, states.cleared.dropped.cleared]).toEqual([0, 2]);
  expect([states.final.state, states.final.dropped.filtered, states.final.queued]).toEqual(['started', 1, 0]);

  const events = relayed(ui.shop.batches.slice(before));
  const names = events.map((event) => (event.kind === 'action' ? event.action.name : event.kind === 'view' ? `view ${event.view.name}` : event.kind));
  expect(names).toEqual(['view /cart', 'kept']);
  expect(events.find((event) => event.kind === 'action')?.user_id).toBe('redacted');
  expect(JSON.stringify(ui.shop.batches.slice(before))).not.toContain('person@example.test');

  // A session sampled out records nothing, and says so.
  const relayedBefore = ui.shop.batches.length;
  const { page: unsampled } = await openShop(ui.browser, ui.shop.url);
  const sampledOut = await unsampled.evaluate(async () => {
    window.rum = window.wyrd.initBrowserRum({ endpoint: '/rum', release: '1.0.0', environment: 'production', sessionSampleRate: 0, session: { storage: 'memory' } });
    window.rum.addAction('sampled-away');
    await window.rum.flush();
    return window.rum.diagnostics();
  });
  expect([sampledOut.sampled, sampledOut.queued, sampledOut.delivered]).toEqual([false, 0, 0]);
  expect(ui.shop.batches.length).toBe(relayedBefore);
});

test('a browser without vital support sends no vitals and an endpoint outage never blocks the page', async ({ ui }) => {
  const before = ui.shop.batches.length;
  const { page } = await openShop(ui.browser, `${ui.shop.url}/legacy`, () => {
    delete (globalThis as { PerformanceObserver?: unknown }).PerformanceObserver;
  });
  ui.shop.setRelay('hung');
  const during = await page.evaluate(async () => {
    window.rum = window.wyrd.initBrowserRum({
      endpoint: '/rum',
      release: '1.0.0',
      environment: 'production',
      session: { storage: 'memory' },
      batch: { flushIntervalMs: 60_000, retryDelayMs: 500, maxRetries: 3 }
    });
    window.rum.addAction('during-outage');
    void window.rum.flush();
    const started = performance.now();
    const answer = await fetch('/api/cart');
    return { status: answer.status, ms: performance.now() - started, diagnostics: window.rum.diagnostics() };
  });
  // The application's own request settles while the relay holds the batch.
  expect(during.status).toBe(200);
  expect(during.diagnostics.in_flight).toBeGreaterThan(0);

  ui.shop.setRelay('down');
  await page.waitForFunction(() => window.rum.diagnostics().failed_attempts >= 1);
  const failing = await page.evaluate(() => window.rum.diagnostics());
  expect(failing.last_failure).toBe('status 503');
  ui.shop.setRelay('up');
  await delivered(page, 3);
  const recovered = await page.evaluate(() => window.rum.diagnostics());
  expect([recovered.in_flight, recovered.dropped.retries_exhausted]).toEqual([0, 0]);

  // Every retried copy carried the same batch and event identities, so the server stored each event once.
  const copies = ui.shop.batches.slice(before);
  expect(new Set(copies.map((batch) => batch.batch_id)).size).toBeLessThan(copies.length);
  const view = relayed(copies).find((event): event is Extract<RumEvent, { kind: 'view' }> => event.kind === 'view');
  expect(view?.view.vital_support).toEqual({ lcp: false, inp: false, cls: false });
  expect(relayed(copies).some((event) => event.kind === 'vital')).toBe(false);
  ui.flush();
  const now = Date.now();
  const reader = await signIn(ui.browser, ui.base, ui.adminKey);
  const query = new URLSearchParams({ app: APP, from: new Date(now - 3_600_000).toISOString(), to: new Date(now + 60_000).toISOString(), session: view?.session_id ?? '' });
  const read = await reader.request.get(`${ui.base}/t/${TENANT}/rum/explorer?${query}`);
  const explored = (await read.json()) as RumExplored;
  expect(explored.timeline?.value?.events.map((event) => event.event.kind)).toEqual(['view', 'action', 'resource']);

  // A batch that never gets through is dropped after its retries, and the page says why.
  ui.shop.setRelay('down');
  await page.evaluate(() => window.rum.addAction('lost'));
  await page.evaluate(() => void window.rum.flush());
  await page.waitForFunction(() => window.rum.diagnostics().dropped.retries_exhausted > 0, undefined, { timeout: 30_000 });
  ui.shop.setRelay('up');
});

test('a reused XHR records each request once and a stopped page sends nothing as it hides', async ({ ui }) => {
  const before = ui.shop.batches.length;
  const { page } = await openShop(ui.browser, `${ui.shop.url}/reuse`);
  const states = await page.evaluate(async () => {
    window.rum = window.wyrd.initBrowserRum({ endpoint: '/rum', release: '1.0.0', environment: 'production', signals: ['view', 'resource', 'action'], session: { storage: 'memory' }, batch: { flushIntervalMs: 60_000 } });
    const xhr = new XMLHttpRequest();
    for (const [path, abort] of [['/api/one', false], ['/api/two', false], ['/api/three', true], ['/api/four', false]] as const) {
      await new Promise((done) => {
        xhr.onloadend = done;
        xhr.open('GET', path);
        xhr.send();
        if (abort) xhr.abort();
      });
    }
    // The page reuses the object from `onload`, so the first request's `loadend` trails into the second.
    await new Promise((done) => {
      xhr.onloadend = null;
      xhr.onload = () => {
        xhr.onload = done;
        xhr.open('GET', '/api/six');
        xhr.send();
      };
      xhr.open('GET', '/api/five');
      xhr.send();
    });
    // The page reuses the object from its own `onabort`, which runs before the SDK's abort listener.
    await new Promise((done) => {
      xhr.onload = null;
      xhr.onabort = () => {
        xhr.onabort = null;
        xhr.onload = done;
        xhr.open('GET', '/api/eight');
        xhr.send();
      };
      xhr.open('GET', '/api/seven');
      xhr.send();
      xhr.abort();
    });
    // The last request's own listeners finish dispatching before the page stops collection.
    await new Promise((done) => setTimeout(done));
    window.rum.addAction('held-while-stopped');
    window.rum.stop();
    Object.defineProperty(document, 'visibilityState', { value: 'hidden', configurable: true });
    document.dispatchEvent(new Event('visibilitychange', { bubbles: true }));
    window.dispatchEvent(new Event('pagehide'));
    await new Promise((done) => setTimeout(done, 300));
    const stopped = window.rum.diagnostics();
    window.rum.start();
    await window.rum.flush();
    window.rum.addAction('cleared');
    window.rum.stop();
    window.rum.clear();
    window.dispatchEvent(new Event('pagehide'));
    window.rum.start();
    window.dispatchEvent(new Event('pagehide'));
    await window.rum.flush();
    return { stopped, final: window.rum.diagnostics() };
  });

  // Nothing reached the relay while stopped; on resume the retained events arrived once, and the cleared action never did.
  const events = relayed(ui.shop.batches.slice(before));
  expect(new Set(events.map((event) => event.event_id)).size).toBe(events.length);
  const resources = events.flatMap((event) => (event.kind === 'resource' ? [[new URL(event.resource.url).pathname, event.resource.outcome]] : []));
  expect(resources).toEqual([
    ['/api/one', 'ok'],
    ['/api/two', 'ok'],
    ['/api/three', 'aborted'],
    ['/api/four', 'ok'],
    ['/api/five', 'ok'],
    ['/api/six', 'ok'],
    ['/api/seven', 'aborted'],
    ['/api/eight', 'ok']
  ]);
  expect(events.flatMap((event) => (event.kind === 'action' ? [event.action.name] : []))).toEqual(['held-while-stopped']);
  expect([states.stopped.state, states.stopped.queued, states.stopped.delivered]).toEqual(['stopped', 10, 0]);
  expect([states.final.state, states.final.queued, states.final.delivered, states.final.dropped.cleared]).toEqual(['started', 0, 10, 1]);
});

/** A fresh UUIDv7, the identity the server requires of batches and events. */
function uuid7(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  const ms = BigInt(Date.now());
  for (let i = 0; i < 6; i++) bytes[i] = Number((ms >> BigInt(8 * (5 - i))) & 0xffn);
  bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x70;
  bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/** One session's events at `at` milliseconds: a view of `page`, then each body in it, in sequence. */
function visit(page: string, at: number, bodies: readonly ({ kind: 'error'; error: { type: string; message: string } } | { kind: 'vital'; vital: { name: 'LCP' | 'CLS'; value: number } })[]): RumEvent[] {
  const session_id = uuid7();
  const view_id = uuid7();
  const event = (sequence: number) => ({ event_id: sequence ? uuid7() : view_id, session_id, view_id, sequence, client_time: new Date(at + sequence).toISOString(), user_id: null });
  return [
    { ...event(0), kind: 'view', view: { name: page, loading_type: 'initial', vital_support: { lcp: true, inp: true, cls: true } } },
    ...bodies.map((body, index): RumEvent =>
      body.kind === 'error'
        ? { ...event(index + 1), kind: 'error', error: { source: 'error', type: body.error.type, message: body.error.message, stack: null } }
        : { ...event(index + 1), kind: 'vital', vital: { metric_id: `${body.vital.name}-${view_id}`, name: body.vital.name, unit: body.vital.name === 'CLS' ? 'unitless' : 'ms', value: body.vital.value } }
    )
  ];
}

test('the explorer pages, filters and drills down within one resolved window, reading only what changed', async ({ ui }) => {
  // 52 sessions: one on /checkout with LCP and a zero CLS, one with 51 TypeErrors, and fifty sampled at half with an error each.
  const now = Date.now();
  const batch = (sample_rate: number, events: RumEvent[]): RumBatch => ({ batch_id: uuid7(), release: '1.0.0', environment: 'production', sample_rate, sdk: { name: 'wyrd-ai/browser', version: '0.1.0' }, events });
  const typeError = { kind: 'error', error: { type: 'TypeError', message: 'b is undefined' } } as const;
  const long = visit('/home', now - 900_000, Array.from({ length: 51 }, () => typeError));
  const extra = Array.from({ length: 50 }, (_, index) => visit('/home', now - 600_000 - index * 1_000, [{ kind: 'error', error: { type: 'Error', message: `boom ${String(index).padStart(2, '0')}` } }]));
  const focus = visit('/checkout', now - 1_000, [{ kind: 'vital', vital: { name: 'LCP', value: 300 } }, { kind: 'vital', vital: { name: 'CLS', value: 0 } }, typeError]);
  await ui.rum.putApplication('bulk', { service: APP, environments: ['production'] });
  try {
    await ui.rum.ingest('bulk', batch(1, long));
    await ui.rum.ingest('bulk', batch(0.5, extra.flat()));
    await ui.rum.ingest('bulk', batch(1, focus));
    ui.flush();
    const page = await signIn(ui.browser, ui.base, ui.adminKey);
    const reads = (query: string | RegExp) => [typeof query === 'string' ? `GET /v1/rum/explorer?${query}` : expect.stringMatching(query)];
    const span = () => ['from', 'to'].map((key) => new URL(page.url()).searchParams.get(key));
    const sessionRows = page.getByRole('region', { name: 'Sessions' }).getByRole('row');
    ui.hop.take();

    // A URL without a window is redirected to one resolved now; the first paint is one read of the first fifty sessions.
    let before = ui.reads();
    await page.goto(`${ui.base}/t/${TENANT}/rum?app=bulk`);
    await sessionRows.nth(50).waitFor();
    expect(await sessionRows.count()).toBe(51);
    expect(ui.hop.take()).toEqual(reads('app=bulk&tab=sessions&applications=true'));
    expect(ui.reads() - before).toBe(1);
    const resolved = span();
    expect(resolved.every(Boolean)).toBe(true);

    // The next page reads once over the same window.
    before = ui.reads();
    await page.getByRole('navigation', { name: 'Sessions pages' }).getByRole('link', { name: 'Next 50' }).click();
    await expect.poll(() => sessionRows.count()).toBe(3);
    expect(span()).toEqual(resolved);
    expect(ui.hop.take()).toEqual(reads(/^GET \/v1\/rum\/explorer\?app=bulk&tab=sessions&cursor=[^&]+$/));
    expect(ui.reads() - before).toBe(1);

    // The oldest session opens its timeline in one read, pages it in one more, and closes for none, keeping the list page.
    before = ui.reads();
    await page.getByTitle(long[0]?.session_id ?? '').click();
    const timeline = page.getByRole('list', { name: 'Session timeline' });
    await timeline.waitFor();
    expect(await timeline.getByRole('listitem').count()).toBe(50);
    await page.getByRole('navigation', { name: 'Timeline pages' }).getByRole('link', { name: 'Next 50' }).click();
    await expect.poll(() => timeline.getByRole('listitem').count()).toBe(2);
    expect(ui.hop.take()).toEqual([...reads(/^GET \/v1\/rum\/explorer\?app=bulk&session=[^&]+$/), ...reads(/^GET \/v1\/rum\/explorer\?app=bulk&session=[^&]+&event_cursor=[^&]+$/)]);
    expect(ui.reads() - before).toBe(2);
    before = ui.reads();
    await page.keyboard.press('Escape');
    await timeline.waitFor({ state: 'detached' });
    expect(new URL(page.url()).searchParams.has('cursor')).toBe(true);
    expect(ui.hop.take()).toEqual([]);
    expect(ui.reads() - before).toBe(0);

    // Performance is seven reads: each view's latest vitals with measured views, Unknown where none was, and the sampling span.
    before = ui.reads();
    await page.getByRole('navigation', { name: 'Browser views' }).getByRole('link', { name: 'Performance' }).click();
    await page.getByTestId('rum-vital-LCP').waitFor();
    expect(await page.getByTestId('rum-vital-LCP').textContent()).toMatch(/300ms.*1 measured views/);
    expect(await page.getByTestId('rum-vital-INP').textContent()).toMatch(/Unknown.*0 measured views/);
    expect(await page.getByTestId('rum-vital-CLS').textContent()).toMatch(/p75\s*0\s*1 measured views/);
    expect(await page.getByTestId('rum-sampled').textContent()).toContain('Sampled at 50%–100% of sessions');
    expect(span()).toEqual(resolved);
    expect(ui.hop.take()).toEqual(reads('app=bulk&tab=performance'));
    expect(ui.reads() - before).toBe(7);

    // A slow page opens the sessions that viewed it, with every event they recorded.
    before = ui.reads();
    await page.getByRole('region', { name: 'Slow page list' }).getByRole('link', { name: '/checkout' }).click();
    await page.getByTestId('rum-page-filter').waitFor();
    await expect.poll(() => sessionRows.count()).toBe(2);
    expect(await sessionRows.nth(1).getByRole('cell').nth(5).textContent()).toBe('4');
    expect(ui.hop.take()).toEqual(reads('app=bulk&tab=sessions&page=%2Fcheckout'));
    expect(ui.reads() - before).toBe(1);

    // Errors group the exact type and message, fifty to a page.
    const groupRows = page.getByRole('region', { name: 'Errors' }).getByRole('row');
    before = ui.reads();
    await page.getByRole('navigation', { name: 'Browser views' }).getByRole('link', { name: 'Errors' }).click();
    await groupRows.nth(50).waitFor();
    expect(await groupRows.count()).toBe(51);
    expect(await groupRows.nth(1).textContent()).toMatch(/TypeError.*b is undefined.*52.*~2/);
    await page.getByRole('navigation', { name: 'Errors pages' }).getByRole('link', { name: 'Next 50' }).click();
    await expect.poll(() => groupRows.count()).toBe(2);
    await page.getByRole('navigation', { name: 'Errors pages' }).getByRole('link', { name: 'First page' }).click();
    await expect.poll(() => groupRows.count()).toBe(51);
    expect(ui.hop.take()).toEqual([...reads('app=bulk&tab=errors'), ...reads(/^GET \/v1\/rum\/explorer\?app=bulk&tab=errors&cursor=[^&]+$/), ...reads('app=bulk&tab=errors')]);
    expect(ui.reads() - before).toBe(3);

    // A group's occurrences page in one read each, and an occurrence opens its error for one more and closes for none.
    const occurrenceRows = page.getByRole('region', { name: 'Occurrence list' }).getByRole('row');
    const group = 'error_type=TypeError&message=b+is+undefined';
    before = ui.reads();
    await groupRows.nth(1).getByRole('link').click();
    await occurrenceRows.nth(50).waitFor();
    expect(await occurrenceRows.count()).toBe(51);
    await page.getByRole('navigation', { name: 'Occurrences pages' }).getByRole('link', { name: 'Next 50' }).click();
    await expect.poll(() => occurrenceRows.count()).toBe(3);
    await occurrenceRows.nth(1).getByRole('link').first().click();
    await page.getByTestId('rum-mapping').waitFor();
    expect(await page.getByTestId('rum-mapping').textContent()).toBe('No stack');
    expect(ui.hop.take()).toEqual([...reads(`app=bulk&${group}`), ...reads(new RegExp(`^GET /v1/rum/explorer\\?app=bulk&${group.replaceAll('+', '\\+')}&occurrence_cursor=[^&]+$`)), ...reads(/^GET \/v1\/rum\/explorer\?app=bulk&error=[^&]+$/)]);
    expect(ui.reads() - before).toBe(3);
    before = ui.reads();
    await page.keyboard.press('Escape');
    await page.getByTestId('rum-mapping').waitFor({ state: 'detached' });
    expect(await occurrenceRows.count()).toBe(3);
    expect(ui.hop.take()).toEqual([]);
    expect(ui.reads() - before).toBe(0);
    expect(span()).toEqual(resolved);

    // The same URL opened directly is one request of three reads: groups, the occurrence page and the error.
    await occurrenceRows.nth(1).getByRole('link').first().click();
    await page.getByTestId('rum-mapping').waitFor();
    ui.hop.take();
    before = ui.reads();
    await page.reload();
    await page.getByTestId('rum-mapping').waitFor();
    expect(ui.hop.take()).toEqual(reads(new RegExp(`^GET /v1/rum/explorer\\?app=bulk&tab=errors&${group.replaceAll('+', '\\+')}&occurrence_cursor=[^&]+&error=[^&]+&applications=true$`)));
    expect(ui.reads() - before).toBe(3);

    // A forged occurrence page fails only its own panel; the groups beside it still render.
    const forged = new URL(page.url());
    forged.searchParams.set('occurrence_cursor', 'forged');
    forged.searchParams.delete('error');
    before = ui.reads();
    await page.goto(forged.href);
    await page.getByRole('region', { name: 'Occurrences' }).getByText('WYRD_RUM_400_INVALID_REQUEST').waitFor();
    expect(await groupRows.count()).toBe(51);
    expect(ui.reads() - before).toBe(1);

    // Refresh resolves a new window and closes the group; a new range does the same.
    await new Promise((done) => setTimeout(done, 5));
    ui.hop.take();
    before = ui.reads();
    await page.getByRole('button', { name: 'Refresh' }).click();
    await expect.poll(() => span()).not.toEqual(resolved);
    await expect.poll(() => new URL(page.url()).searchParams.has('error_type')).toBe(false);
    await expect.poll(() => ui.hop.take()).toEqual(reads('app=bulk&tab=errors'));
    expect(ui.reads() - before).toBe(1);
    const refreshed = span();
    before = ui.reads();
    await page.getByRole('group', { name: 'Range' }).getByRole('button', { name: '1h' }).click();
    await expect.poll(() => new URL(page.url()).searchParams.get('range')).toBe('1h');
    expect(span()).not.toEqual(refreshed);
    await expect.poll(() => ui.hop.take()).toEqual(reads('app=bulk&tab=errors'));
    expect(ui.reads() - before).toBe(1);
    await capture(page, page.url(), 'errors-paged');
  } finally {
    await ui.rum.deleteApplication('bulk');
  }
});

test('a tenant with more applications than one selector page reaches the next page in one request', async ({ ui }) => {
  // 101 more applications sort after the shop, so the first page is the shop and 99 of them.
  const names = Array.from({ length: 101 }, (_, index) => `zz-${String(index).padStart(3, '0')}`);
  for (const name of names) await ui.rum.putApplication(name, { service: APP, environments: ['production'] });
  const page = await signIn(ui.browser, ui.base, ui.adminKey);
  const selector = page.locator('#rum-app option');
  ui.hop.take();

  // The selected application past the first page is still shown and selected.
  await page.goto(`${ui.base}/t/${TENANT}/rum?app=zz-100`);
  await page.getByTestId('rum-setup').waitFor();
  expect(ui.hop.take()).toEqual(['GET /v1/rum/explorer?app=zz-100&tab=sessions&applications=true']);
  expect(await selector.count()).toBe(101);
  expect(await page.locator('#rum-app').inputValue()).toBe('zz-100');

  // "More applications" reads the next page once and appends it; the last page ends the control.
  await page.getByRole('button', { name: 'More applications' }).click();
  await expect.poll(() => selector.count()).toBe(102);
  expect(ui.hop.take()).toEqual(['GET /v1/rum/applications?after=zz-098']);
  expect(await selector.allTextContents()).toEqual(['shop', ...names]);
  expect(await page.getByRole('button', { name: 'More applications' }).count()).toBe(0);
  expect(await page.locator('#rum-app').inputValue()).toBe('zz-100');

  for (const name of names) await ui.rum.deleteApplication(name);
});
