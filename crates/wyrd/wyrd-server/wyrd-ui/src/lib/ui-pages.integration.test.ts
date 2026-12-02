/**
 * Real-browser Observe journeys. The production BFF build (`node build`) runs
 * in front of a real Wyrd server started by `@wyrd/testing` over repository
 * Postgres; Chromium signs in through the API-key page and investigates
 * evidence exported over stock OTLP. Nothing here mocks the server or the BFF.
 */
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { closeSync, mkdtempSync, openSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { createServer as createHttpServer, request as httpRequest } from 'node:http';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { Client, StreamableHTTPClientTransport } from '@modelcontextprotocol/client';
import { chromium, type Browser, type Locator, type Page } from 'playwright';
import { test as base, expect, vi } from 'vitest';
import { AGREES, assistantTest, judgeReply } from '../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/assistant';
import { declared, fixture, groupExecution, runtimeAccount, scheduledResult, serverTest } from '../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/server';
import { Analytics, Bifrost, Cards, GithubConnection, Principals, WyrdClient, WyrdState, verify, type CardTypes } from 'wyrd-ai';
import { z } from 'zod';
import { bucketFor, loadExecution, loadFacetRail, loadLogTimeline, loadMetric, loadRecordDetail, loadRecordTable, loadTraceOverview, loadTraceWaterfall, overviewBucket, overviewQueries, type Executor, type Filter, type WireRequest } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { fmtClock, fmtMoney, fmtWhen, loadModels, loadPanels, windowOf } from '$lib/gateway';
import { OVERVIEW_RANGE, declarePolicy, exportOtlp, nanos, seedOverview, seedSignals } from '$lib/ui-signals.integration';
import { startFakeGoogle } from '$lib/fake-google.integration';
import type { ChartDefinition, Dashboard } from '$lib/dashboards-host';

vi.setConfig({ testTimeout: 300_000 });

/** The window the seeded evidence falls in. */
const RANGE = { from: '2026-10-19T00:00:00.000Z', to: '2026-10-19T12:00:00.000Z' };
const TRACE = '4bf92f3577b34da6a3ce929d0e0e4736';
const FOREIGN = 'a3ce929d0e0e47364bf92f3577b34da6';
const TENANT = 'ui-browser';

/** A free loopback port, so the BFF's ORIGIN is known before it starts. */
async function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const address = probe.address();
      probe.close(() => (typeof address === 'object' && address ? resolve(address.port) : reject(new Error('no port'))));
    });
  });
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

/** One supporting answer the gate holds back: what it reads, and how its answer ended. */
interface HeldAnswer {
  /** `sql` for a grouped query, `cards` for a Card lookup. */
  readonly kind: 'sql' | 'cards';
  readonly sql: string;
  /** `abandoned` when the BFF closed the answer before its end, as it does when it stops the read; `failed` when the gate broke it off. */
  readonly ended: Promise<'finished' | 'abandoned' | 'failed'>;
  /** Send the rest of the answer. */
  release(): void;
  /** Break the answer off, as a failed upstream read does. */
  fail(): void;
}

/** How `answer` has ended so far, `open` while the BFF still waits for it. */
const outcome = (answer: HeldAnswer) => Promise.race([answer.ended, Promise.resolve('open' as const)]);

/**
 * A loopback HTTP hop between the BFF and the server that, while holding,
 * keeps back part of each supporting answer: after the head (`body`, the
 * BFF's read is streaming) or before it (`head`, the BFF's request is still
 * waiting for the server). The BFF then either closes the answer (it stopped
 * the read) or reads it to the end once released (it kept reading).
 * Supporting answers are the grouped queries (facets, overview, timeline,
 * Verify's facets and charts) and, held at the head, the Card lookup; every
 * other request passes untouched. A hold given `only` holds just the queries
 * it matches, as supporting answers.
 */
async function supportGate(target: string) {
  const held: HeldAnswer[] = [];
  const supporting: string[] = [];
  const cardReads: { method: string; url: string; body: string }[] = [];
  const queries: string[] = [];
  let holding: false | 'head' | 'body' = false;
  let only: RegExp | undefined;
  const server = createHttpServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (chunk: Buffer) => chunks.push(chunk));
    req.on('end', () => {
      const body = Buffer.concat(chunks);
      if (/^\/v1\/cards(\/lookup|\/related|\/by-ref)?(\?|$)/.test(req.url ?? '')) cardReads.push({ method: req.method ?? '', url: req.url ?? '', body: body.toString() });
      const sql = req.method === 'POST' && req.url === '/v1/query' ? String((JSON.parse(body.toString()) as { sql?: string }).sql ?? '') : '';
      if (sql) queries.push(sql);
      const grouped = only ? only.test(sql) : /GROUPING SETS|grouping\(at\)|^SELECT \w+ AS value, (count|approx_distinct)|^SELECT date_bin|^WITH counts AS|^SELECT count\(\*\) AS spans, approx_distinct|^SELECT approx_percentile_cont/.test(sql);
      if (grouped) supporting.push(sql);
      const kind = grouped ? 'sql' : req.method === 'POST' && req.url === '/v1/cards/lookup' ? 'cards' : undefined;
      const stage = kind === 'sql' || (kind === 'cards' && holding === 'head') ? holding : false;
      let open = () => {};
      let broken = false;
      const gate = stage ? new Promise<void>((resolve) => (open = resolve)) : undefined;
      if (gate && kind) {
        const ended = new Promise<'finished' | 'abandoned' | 'failed'>((resolve) => res.once('close', () => resolve(broken ? 'failed' : res.writableFinished ? 'finished' : 'abandoned')));
        held.push({
          kind,
          sql,
          ended,
          release: open,
          fail: () => {
            broken = true;
            open();
          }
        });
      }
      const upstream = httpRequest(new URL(req.url ?? '/', target), { method: req.method, headers: req.headers }, async (answer) => {
        if (stage === 'head') await gate;
        if (!res.destroyed && !broken) {
          res.writeHead(answer.statusCode ?? 502, answer.headers);
          res.flushHeaders();
        }
        if (stage === 'body') await gate;
        if (res.destroyed) return answer.destroy();
        if (broken) return res.destroy();
        answer.pipe(res);
      });
      // The BFF closing its answer closes the server's request too.
      res.once('close', () => upstream.destroy());
      upstream.on('error', () => res.destroy());
      upstream.end(body);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as { port: number };
  return {
    url: `http://127.0.0.1:${port}`,
    held,
    /** How many supporting queries reached the gate so far. */
    supporting: () => supporting.length,
    /** Every Card list, lookup and related request that reached the gate, in order. */
    cardReads,
    /** The SQL of every query that reached the gate, in order. */
    queries,
    /** Hold supporting answers after their head (`true`), before it (`'head'`), or not at all; with `pattern`, only the queries it matches. */
    hold: (on: boolean | 'head', pattern?: RegExp) => {
      holding = on === true ? 'body' : on;
      only = pattern;
    },
    stop: () => server.close()
  };
}

/** One browser signed in to `tenant` with `apiKey` through the API-key page. */
/** Press Tab from the page's start until `target` holds focus, at most `stops` times; whether the keyboard reached it. */
async function tabsTo(page: Page, target: Locator, stops = 80): Promise<boolean> {
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  for (let at = 0; at < stops; at += 1) {
    await page.keyboard.press('Tab');
    if (await target.evaluate((el) => el === document.activeElement)) return true;
  }
  return false;
}

async function signIn(browser: Browser, base: string, tenant: string, apiKey: string): Promise<Page> {
  const page = await (await browser.newContext()).newPage();
  await page.goto(`${base}/t/${tenant}/login/api-key`);
  await page.getByLabel('API key').fill(apiKey);
  await page.getByRole('button', { name: 'Sign in with API key' }).click();
  await page.waitForURL(`${base}/t/${tenant}`);
  return page;
}

/** An invitation code for the built-in `role` of `tenant`, issued through the server by its administrator `adminKey`. */
async function invitation(serverUrl: string, adminKey: string, role: string): Promise<string> {
  const issued = await fetch(`${serverUrl}/v1/principals/users/invitations`, {
    method: 'POST',
    headers: {
      'x-wyrd-access-token': `Bearer ${await WyrdClient.connect({ serverUrl, credential: adminKey }).accessToken()}`,
      'content-type': 'application/json'
    },
    body: JSON.stringify({ recipients: ['person@example.test'], assignments: [{ role, scope: 'all' }] })
  });
  expect(issued.status).toBe(201);
  const { invitations } = (await issued.json()) as { invitations: { invitation_link: string }[] };
  return new URL(invitations[0].invitation_link).hash.replace('#invitation=', '');
}

/** A new browser signed in to `tenantKey` the normal human way: invitation signup, then the username and password form. */
async function humanSignIn(browser: Browser, base: string, tenantKey: string, code: string): Promise<Page> {
  const username = `person-${crypto.randomUUID().slice(0, 8)}`;
  const password = `correct horse ${crypto.randomUUID()}`;
  const enrolled = await browser.newContext();
  const signup = await enrolled.newPage();
  await signup.goto(`${base}/t/${tenantKey}/signup`);
  await signup.getByLabel('Invitation code').fill(code);
  await signup.getByLabel('Username').fill(username);
  await signup.getByLabel('Password').fill(password);
  await signup.getByRole('button', { name: 'Create account' }).click();
  await signup.waitForURL(`${base}/t/${tenantKey}`);
  await enrolled.close();
  const page = await (await browser.newContext()).newPage();
  await page.goto(`${base}/t/${tenantKey}/login`);
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password').fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(`${base}/t/${tenantKey}`);
  return page;
}

let built = false;

/**
 * Builds the production BFF that `startBff` runs, once for the file. A build
 * replaces `build/`, and a host still serving the previous one exits on its
 * first missing asset, so no journey rebuilds under a running host.
 */
const buildUi = () => {
  if (built) return;
  execFileSync('pnpm', ['exec', 'vite', 'build'], { stdio: 'inherit', env: { ...process.env, VITEST: '' } });
  built = true;
};

/** The built BFF, a browser, and a tenant holding one trace; the default tenant holds another. */
const test = serverTest().extend<{ ui: { base: string; browser: Browser; tenant: string; adminKey: string; readerKey: string; serverUrl: string } }>({
  ui: [
    async ({ server }, use) => {
      buildUi();
      const tenant = server.seedTenant(TENANT);
      const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-browser-admin');
      const readerKey = server.bootstrapServiceInTenant(tenant, [], 'ui-browser-unprivileged');
      await seedSignals(server, adminKey, { trace: TRACE, service: 'ui-agent' });
      await seedSignals(server, server.apiKey, { trace: FOREIGN, service: 'foreign-agent' });
      const bff = await startBff(server.baseUrl);
      const browser = await chromium.launch();
      try {
        await use({ base: bff.url, browser, tenant, adminKey, readerKey, serverUrl: server.baseUrl });
      } finally {
        await browser.close();
        bff.stop();
      }
    },
    { scope: 'file' }
  ]
});

/** The server-rendered HTML of `url` in `page`'s session, before any script runs. */
async function serverHtml(page: Page, url: string): Promise<string> {
  const response = await page.request.get(url);
  expect(response.status()).toBe(200);
  return response.text();
}

test('authenticated traces and spans', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const observe = `${ui.base}/t/${TENANT}/observe`;
  const signals = page.getByRole('navigation', { name: 'Signal' });

  // The rail links Observe and Verify; Traces is the default signal; the undelivered Ask stays visible and disabled.
  const rail = page.getByRole('navigation', { name: 'Destinations' });
  await rail.getByRole('link', { name: 'Observe' }).click();
  await page.waitForURL(`${observe}/overview`);
  await page.getByTestId('observe-tabs').getByRole('link', { name: 'Traces' }).click();
  await page.waitForURL((url) => url.pathname === new URL(observe).pathname);
  await expect.poll(() => signals.getByRole('link', { name: 'Traces' }).getAttribute('aria-current')).toBe('page');
  expect(await rail.getByRole('link', { name: 'Verify' }).getAttribute('href')).toBe(`/t/${TENANT}/verify`);
  expect(await page.getByRole('button', { name: /Find or ask/ }).isDisabled()).toBe(true);

  // The first HTML response already carries this tenant's rows: no script runs the list read. The overview streams after it.
  const ranged = `${observe}?from=${RANGE.from}&to=${RANGE.to}`;
  const html = await serverHtml(page, ranged);
  expect(html).toContain('invoke_agent support');
  expect(html).not.toContain('foreign-agent');

  // Trace roots of this tenant only, with the three overview charts under the same range.
  await page.goto(ranged);
  const list = page.locator('[data-panel="list"]');
  const overview = page.locator('[data-panel="overview"]');
  await expect.poll(() => list.textContent(), { timeout: 30_000 }).toContain('invoke_agent support');
  expect(await list.textContent()).not.toContain('foreign-agent');
  expect(await overview.getByRole('region').count()).toBe(3);
  await expect.poll(() => overview.textContent()).toMatch(/≈1 trace(?!s)/);
  // Trace counts are estimates and say so.
  expect(await page.locator('.listbar .counts [title="Estimated distinct traces"]').textContent()).toBe('≈1 trace');
  expect(await list.locator('tbody tr').count()).toBe(1);
  // Wrap, Columns and CSV sit in the list bar, once.
  const listbar = page.locator('.listbar');
  await expect.poll(() => listbar.locator('summary', { hasText: 'Columns' }).count()).toBe(1);
  expect(await listbar.getByRole('link', { name: 'CSV' }).count()).toBe(1);
  expect(await listbar.getByRole('button', { name: 'Wrap lines' }).count()).toBe(1);
  expect(await list.locator('summary', { hasText: 'Columns' }).count()).toBe(0);

  // Spans lists every span of the trace.
  await page.getByRole('group', { name: 'Rows' }).getByRole('link', { name: 'Spans' }).click();
  await expect.poll(() => list.locator('tbody tr').count()).toBe(3);
  expect(new URL(page.url()).searchParams.get('mode')).toBe('spans');

  // Filters fold and unfold; a facet value becomes a shareable WHERE clause.
  await page.getByRole('button', { name: /^Filters/ }).click();
  expect(await page.locator('[data-panel="facets"]').count()).toBe(0);
  await page.getByRole('button', { name: /^Filters/ }).click();
  // No facet is read until it is opened.
  const facets = page.locator('[data-panel="facets"]');
  expect(await facets.getByRole('button', { name: /chat ranker/ }).count()).toBe(0);
  await facets.getByRole('button', { name: '+ Name' }).click();
  await facets.getByRole('button', { name: /chat ranker/ }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('where')).toBe(JSON.stringify([{ column: 'name', value: 'chat ranker' }]));
  await expect.poll(() => list.locator('tbody tr').count()).toBe(1);
  await page.getByRole('link', { name: 'Remove name' }).click();
  await expect.poll(() => list.locator('tbody tr').count()).toBe(3);

  // An invalid draft is refused with its stable code and never replaces the applied view.
  const before = page.url();
  await page.getByLabel('WHERE').fill('no_such_column = 1');
  await page.getByLabel('WHERE').press('Enter');
  await expect.poll(() => page.getByRole('alert').textContent()).toContain('WYRD_VALA_400_QUERY_INVALID_SQL');
  expect(page.url()).toBe(before);
  expect(await list.locator('tbody tr').count()).toBe(3);
  // A valid draft is applied in its server-normalized form.
  await page.getByLabel('WHERE').fill('status_code=2');
  await page.getByLabel('WHERE').press('Enter');
  await expect.poll(() => new URL(page.url()).searchParams.get('where_sql')).toBe('status_code = 2');
  await expect.poll(() => list.locator('tbody tr').count()).toBe(1);
  expect(await list.textContent()).toContain('execute_tool search');

  // Opening the span shows the exact trace and its detail, server-rendered too; the state survives reload.
  await list.locator('tbody tr').first().click();
  const drawer = page.getByRole('dialog', { name: 'Trace' });
  await expect.poll(() => drawer.getByRole('tree').getByRole('treeitem').count(), { timeout: 30_000 }).toBe(3);
  expect(new URL(page.url()).searchParams.get('trace')).toBe(TRACE);
  expect(await serverHtml(page, page.url())).toContain('role="treeitem"');
  // The drawer is the wide trace surface: root and totals head it, beside Link, Expand and Close.
  expect(await drawer.locator('header').first().textContent()).toMatch(/trace [0-9a-f]{4}…[0-9a-f]{4}.*3 spans/s);
  expect(await drawer.locator('header').first().getByTitle(TRACE).count()).toBe(1);
  expect((await drawer.boundingBox())?.width).toBe(884);
  await drawer.getByRole('button', { name: /^Expand ↗$/ }).click();
  expect((await drawer.boundingBox())?.width).toBe(page.viewportSize()?.width);
  await drawer.getByRole('button', { name: /^Collapse ↗$/ }).click();
  expect(await drawer.getByRole('button', { name: 'Link' }).count()).toBe(1);
  await page.reload();
  await expect.poll(() => page.getByRole('dialog', { name: 'Trace' }).getByRole('tab').count()).toBeGreaterThan(0);
  await page.getByRole('button', { name: 'Close Trace' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.has('trace')).toBe(false);
  expect(new URL(page.url()).searchParams.get('where_sql')).toBe('status_code = 2');

  // Open in Query shows the exact SQL and binds; a rerun is authorized and bounded; Back restores Observe.
  const observed = page.url();
  await list.getByRole('button', { name: 'Open in Query' }).click();
  await page.waitForURL(/\/query\?/);
  expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toContain('(status_code = 2)');
  expect(await page.getByLabel('Bind $1', { exact: true }).inputValue()).toBe(RANGE.from);
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => page.getByRole('status').textContent()).toMatch(/success · 1 rows/);
  await page.getByRole('link', { name: '← Back' }).click();
  await page.waitForURL(observed);

  // Zoom halves the applied range around its centre for every panel; Back and reload restore the committed range.
  await page.getByRole('button', { name: 'Zoom in' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('from')).toBe('2026-10-19T03:00:00.000Z');
  expect(new URL(page.url()).searchParams.get('to')).toBe('2026-10-19T09:00:00.000Z');
  await expect.poll(() => overview.getByRole('button', { name: 'Reset zoom' }).textContent()).toContain('03:00:00 – 09:00:00');
  await page.reload();
  expect(new URL(page.url()).searchParams.get('from')).toBe('2026-10-19T03:00:00.000Z');
  await page.goBack();
  await page.waitForURL(observed);

  // Hovering a chart floats its tooltip without moving the page; a drag across the middle half
  // zooms every panel to that half of the applied range, and the Zoomed badge resets it.
  await page.goto(observed);
  const plot = overview.locator('svg.plot').first();
  const box = (await plot.boundingBox())!;
  const tall = (await overview.boundingBox())!.height;
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await expect.poll(() => overview.locator('.tooltip').count()).toBeGreaterThan(0);
  expect((await overview.boundingBox())!.height).toBe(tall);
  await page.mouse.move(box.x + box.width * 0.25, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width * 0.75, box.y + box.height / 2, { steps: 5 });
  await page.mouse.up();
  await expect.poll(() => new URL(page.url()).searchParams.get('from')).not.toBe(RANGE.from);
  const near = (name: string, at: string) => Math.abs(Date.parse(new URL(page.url()).searchParams.get(name)!) - Date.parse(at)) < 10 * 60_000;
  expect(near('from', '2026-10-19T03:00:00Z') && near('to', '2026-10-19T09:00:00Z')).toBe(true);
  await overview.getByRole('button', { name: 'Reset zoom' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.has('from')).toBe(false);
  await page.goto(observed);

  // The time picker commits a preset or a validated custom range, in the chosen zone.
  const picker = page.getByRole('button', { name: /^Time range/ });
  await picker.click();
  const dialog = page.getByRole('dialog', { name: 'Time range' });
  await dialog.getByLabel('From').fill('yesterday-ish');
  await dialog.getByRole('button', { name: 'Apply range' }).click();
  await expect.poll(() => dialog.getByRole('alert').textContent()).toContain('From is not');
  expect(page.url()).toBe(observed);
  await dialog.getByLabel('From').fill('2026-10-19 01:00');
  await dialog.getByLabel('To').fill('2026-10-19T11:00:00Z');
  await dialog.getByRole('button', { name: 'Apply range' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('from')).toBe('2026-10-19T01:00:00.000Z');
  expect(new URL(page.url()).searchParams.get('to')).toBe('2026-10-19T11:00:00.000Z');
  await expect.poll(() => list.locator('tbody tr').count()).toBe(1);
  await picker.click();
  await dialog.getByRole('button', { name: 'Last 6 hours' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('last')).toBe('6h');
  expect(new URL(page.url()).searchParams.has('from')).toBe(false);
  await picker.click();
  await expect.poll(() => dialog.textContent()).toContain('01:00:00 → 11:00:00');
  await dialog.press('Escape');
  // At 390px the open picker keeps every control inside the viewport.
  const size = page.viewportSize();
  await page.setViewportSize({ width: 390, height: 844 });
  await picker.click();
  const panel = await dialog.boundingBox();
  expect(panel && panel.x >= 0 && panel.x + panel.width <= 390).toBe(true);
  for (const name of ['From', 'To']) {
    const field = await dialog.getByLabel(name).boundingBox();
    expect(field && field.x >= 0 && field.x + field.width <= 390).toBe(true);
  }
  for (const name of ['UTC', 'Local', 'Apply range', 'Last 6 hours']) {
    const control = await dialog.getByRole('button', { name }).first().boundingBox();
    expect(control && control.x >= 0 && control.x + control.width <= 390).toBe(true);
  }
  await dialog.press('Escape');
  if (size) await page.setViewportSize(size);
  await page.goBack();
  await expect.poll(() => list.locator('tbody tr').count()).toBe(1);

  // Live holds what is on screen while it is read.
  await page.getByRole('button', { name: 'Live' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('live')).toBe('1');
  await expect.poll(() => list.getByRole('status').textContent()).toMatch(/Live/);

  // An empty range is truthful, not blank.
  await page.goto(`${observe}?from=2026-10-18T00:00:00.000Z&to=2026-10-18T12:00:00.000Z`);
  await expect.poll(() => list.textContent()).toContain('No root spans in bifrost.traces.spans');
  // A malformed range is refused with its field, before any read.
  expect(await serverHtml(page, `${observe}?from=2026-10-19T00:00:00Z&to=yesterday`)).toContain('WYRD_SPEC_400_VALIDATION');

  // A principal holding no role sees each panel denied with its stable code, in the first response.
  const viewer = await signIn(ui.browser, ui.base, TENANT, ui.readerKey);
  expect(await serverHtml(viewer, ranged)).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
  await viewer.goto(ranged);
  await expect.poll(() => viewer.locator('[data-panel="list"]').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
});

test('authenticated logs investigation', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const logs = `${ui.base}/t/${TENANT}/observe?signal=logs&from=${RANGE.from}&to=${RANGE.to}`;
  expect(await serverHtml(page, logs)).toContain('search timed out');
  await page.goto(logs);
  const list = page.locator('[data-panel="list"]');

  // The recorded record of this tenant only, with its recorded severity, and a severity timeline under the same filters.
  await expect.poll(() => list.textContent(), { timeout: 30_000 }).toContain('search timed out');
  expect(await list.textContent()).toContain('ERROR');
  expect(await list.textContent()).not.toContain('foreign-agent');
  const timeline = page.locator('[data-panel="timeline"]');
  await expect.poll(() => timeline.textContent()).toMatch(/Records per/);
  expect(await timeline.getByLabel('Key').textContent()).toMatch(/info.*warn.*error/);
  expect(await timeline.getByRole('application').getAttribute('aria-label')).toMatch(/: error$/);
  expect(await timeline.getByRole('button', { name: /Open in Query/ }).count()).toBe(0);

  // An opened Severity facet filters the timeline and the records alike.
  await page.locator('[data-panel="facets"]').getByRole('button', { name: '+ Severity' }).click();
  await page.locator('[data-panel="facets"]').getByRole('button', { name: /ERROR/ }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('where')).toBe(JSON.stringify([{ column: 'severity_text', value: 'ERROR' }]));
  await expect.poll(() => list.locator('tbody tr').count()).toBe(1);

  // Wrap is a reader control over the rows already read; Columns is kept in the URL.
  await list.getByRole('button', { name: 'Wrap lines' }).click();
  expect(await list.getByRole('button', { name: 'Wrap lines' }).getAttribute('aria-pressed')).toBe('true');
  await list.locator('summary', { hasText: 'Columns' }).click();
  await list.locator('label[title="body_text"] input').uncheck();
  await expect.poll(() => list.locator('th[title="body_text"]').count()).toBe(0);
  expect(JSON.parse(new URL(page.url()).searchParams.get('columns') ?? '[]')).not.toContain('body_text');
  await page.goBack();
  await expect.poll(() => list.locator('th[title="body_text"]').count()).toBe(1);
  // One record fills one keyset page: neither Newer nor Older has a cursor.
  const pager = list.getByRole('navigation', { name: 'Pages' });
  expect([await pager.getByRole('button', { name: /Newer/ }).isDisabled(), await pager.getByRole('button', { name: /Older/ }).isDisabled()]).toEqual([true, true]);

  // The record opens by its exact identity beside the list, with its body and recorded fields.
  await list.locator('tbody tr').first().click();
  const aside = page.getByRole('complementary', { name: 'Log record' });
  await expect.poll(() => aside.textContent(), { timeout: 30_000 }).toContain('search timed out');
  expect(JSON.parse(new URL(page.url()).searchParams.get('log') ?? '{}')).toMatchObject({ time_unix_nano: expect.any(String), wyrd_row_id: expect.any(String) });
  expect(await serverHtml(page, page.url())).toContain('aria-label="Log record"');

  // Open trace leaves Logs in history; Back returns to the same record.
  const opened = page.url();
  await aside.getByRole('button', { name: /Open trace/ }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('trace')).toBe(TRACE);
  expect(new URL(page.url()).searchParams.get('signal')).toBeNull();
  await expect.poll(() => page.getByRole('dialog', { name: 'Trace' }).getByRole('treeitem').count(), { timeout: 30_000 }).toBe(3);
  await page.goBack();
  await page.waitForURL(opened);
  await expect.poll(() => page.getByRole('complementary', { name: 'Log record' }).textContent()).toContain('search timed out');

  // A detail field filters or excludes into WHERE; excluding the only service leaves a truthful empty list.
  await page.getByRole('complementary', { name: 'Log record' }).getByRole('button', { name: 'Exclude' }).click();
  await expect.poll(() => JSON.parse(new URL(page.url()).searchParams.get('where') ?? '[]')).toContainEqual({ column: 'service_name', value: 'ui-agent', not: true });
  await expect.poll(() => list.textContent()).toContain('No rows in bifrost.logs.records');
  expect(new URL(page.url()).searchParams.has('log')).toBe(false);

  // A principal holding no role sees the Logs panels denied with their stable code.
  const viewer = await signIn(ui.browser, ui.base, TENANT, ui.readerKey);
  await viewer.goto(logs);
  await expect.poll(() => viewer.locator('[data-panel="timeline"]').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
});

/** Integers past 2^53, which a JSON number cannot carry exactly. */
const UNSAFE = ['9007199254740993', '9007199254740995'] as const;

test('authenticated metrics investigation', async ({ server, ui }) => {
  // One metric name recorded with two meanings and unsafe integers; a steady counter; every recorded structure with unsafe nested counts.
  const point = (at: string, value: Record<string, unknown>) => ({ timeUnixNano: nanos(at), ...value });
  const scope = { name: 'wyrd-ui-metrics' };
  const resource = (service: string) => ({ attributes: [{ key: 'service.name', value: { stringValue: service } }] });
  const route = (value: string) => [{ key: 'route', value: { stringValue: value } }];
  await exportOtlp(server, ui.adminKey, '/v1/metrics', {
    resourceMetrics: [
      {
        resource: resource('ui-agent'),
        scopeMetrics: [
          {
            scope,
            metrics: [
              {
                name: 'ui.queue',
                unit: '1',
                sum: {
                  aggregationTemporality: 2,
                  isMonotonic: true,
                  dataPoints: [
                    point('2026-10-19T04:00:00Z', { asInt: UNSAFE[0] }),
                    point('2026-10-19T04:01:00Z', { asInt: UNSAFE[1], exemplars: [{ timeUnixNano: nanos('2026-10-19T04:01:00Z'), asDouble: 7.5, filteredAttributes: route('/exemplar') }] }),
                    // The same instant with another point dimension: a separate series, never summed.
                    point('2026-10-19T04:00:00Z', { asInt: '5', attributes: route('not set') })
                  ]
                }
              },
              {
                name: 'ui.latency',
                unit: 's',
                histogram: {
                  aggregationTemporality: 1,
                  dataPoints: [point('2026-10-19T04:00:00Z', { count: '9007199254740995', sum: 1.5, bucketCounts: [UNSAFE[0], '2'], explicitBounds: [1] })]
                }
              },
              {
                name: 'ui.spread',
                unit: 'ms',
                exponentialHistogram: {
                  aggregationTemporality: 2,
                  dataPoints: [
                    point('2026-10-19T04:00:00Z', { count: '9007199254740996', sum: 4, scale: 1, zeroCount: '0', positive: { offset: 2, bucketCounts: [UNSAFE[0], '1'] }, negative: { offset: -1, bucketCounts: ['2'] } })
                  ]
                }
              },
              // Mixed int64 and double samples in two windows that round to one double: Max compares them exactly.
              { name: 'ui.low', unit: '1', gauge: { dataPoints: [point('2026-10-19T04:00:00Z', { asInt: '-9007199254740993' }), point('2026-10-19T05:00:00Z', { asDouble: -9007199254740992 })] } },
              { name: 'ui.high', unit: '1', gauge: { dataPoints: [point('2026-10-19T04:00:00Z', { asInt: UNSAFE[0] }), point('2026-10-19T05:00:00Z', { asDouble: 9007199254740992 })] } },
              // A gauge whose series record `before` early on 17 October and `after` at its midday, outside the shared range: group keys follow the selected range.
              {
                name: 'ui.shift',
                unit: '1',
                gauge: {
                  dataPoints: [
                    point('2026-10-17T02:00:00Z', { asDouble: 1, attributes: [{ key: 'before', value: { stringValue: 'early' } }] }),
                    point('2026-10-17T12:00:00Z', { asDouble: 2, attributes: [{ key: 'after', value: { stringValue: 'midday' } }] })
                  ]
                }
              },
              {
                name: 'ui.window',
                unit: 'ms',
                summary: { dataPoints: [point('2026-10-19T04:00:00Z', { count: UNSAFE[1], sum: 12.25, quantileValues: [{ quantile: 0.5, value: 3 }, { quantile: 0.99, value: 9 }] })] }
              }
            ]
          }
        ]
      },
      // A counter exported every 30 seconds through the range's last half hour, one per second.
      {
        resource: resource('ui-ticker'),
        scopeMetrics: [
          {
            scope,
            metrics: [
              {
                name: 'ui.ticks',
                unit: '1',
                sum: {
                  aggregationTemporality: 2,
                  isMonotonic: true,
                  dataPoints: Array.from({ length: 61 }, (_, at) => ({ startTimeUnixNano: nanos('2026-10-19T11:00:00Z'), ...point(new Date(Date.parse('2026-10-19T11:30:00Z') + at * 30_000).toISOString(), { asInt: String(at * 30) }) }))
                }
              }
            ]
          }
        ]
      },
      { resource: resource('ui-worker'), scopeMetrics: [{ scope, metrics: [{ name: 'ui.queue', unit: 'By', gauge: { dataPoints: [point('2026-10-19T04:00:00Z', { asDouble: 2.5 }), point('2026-10-19T04:01:00Z', { asInt: '100' })] } }] }] },
      // A service recorded as the text "not set", and a resource with no service at all.
      { resource: resource('not set'), scopeMetrics: [{ scope, metrics: [{ name: 'ui.queue', unit: 'By', gauge: { dataPoints: [point('2026-10-19T04:00:00Z', { asDouble: 1 })] } }] }] },
      { resource: { attributes: [] }, scopeMetrics: [{ scope, metrics: [{ name: 'ui.queue', unit: 'By', gauge: { dataPoints: [point('2026-10-19T04:00:00Z', { asDouble: 2 })] } }] }] }
    ]
  });
  server.flushBifrost();

  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const metrics = `${ui.base}/t/${TENANT}/observe?signal=metrics&from=${RANGE.from}&to=${RANGE.to}`;
  /** Metrics with one meaning selected: its name, type and unit, plus any temporality and monotonicity. */
  const selecting = (metric: string, type: string, unit: string, ...more: { column: string; value: unknown }[]) =>
    `${metrics}&where=${encodeURIComponent(JSON.stringify([{ column: 'metric_name', value: metric }, { column: 'metric_type', value: type }, { column: 'unit', value: unit }, ...more]))}`;
  const COUNTER = [{ column: 'aggregation_temporality', value: 2 }, { column: 'is_monotonic', value: true }];
  // Every Metrics request the page makes after the first HTML, by its mode.
  const requests: URLSearchParams[] = [];
  page.on('request', (request) => {
    const url = new URL(request.url());
    if (url.pathname.endsWith('/observe/metrics')) requests.push(url.searchParams);
    if (url.pathname.endsWith('/ui/load') && request.postData()?.includes('"FacetRail"')) requests.push(new URLSearchParams({ facet: '1' }));
  });
  const modes = () => requests.map((params) => ['cadence', 'chart', 'keys', 'facet', 'q'].find((mode) => params.has(mode)));
  await page.goto(metrics);
  const list = page.locator('[data-panel="list"]');
  const rail = page.locator('[data-panel="metrics"]');

  // No raw points by default; Recorded points opens the bounded list on request, and closing it leaves the board.
  // The rail lists each recorded meaning of a name apart, with its type, temporality and unit; no chart until one is chosen.
  const names = rail.getByRole('list', { name: 'Metric names' }).getByRole('link');
  await expect.poll(() => names.count(), { timeout: 30_000 }).toBeGreaterThan(0);
  expect(await list.count()).toBe(0);
  await rail.getByRole('link', { name: 'Recorded points' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('points')).toBe('1');
  const points = page.getByRole('dialog', { name: 'Recorded points' });
  // Points page newest first through real cursors: fifty of the counter's sixty fill the first page, and Older reads its other ten and every older point, exact integers included.
  const pointRows = list.locator('tbody tr');
  await expect.poll(() => list.textContent(), { timeout: 30_000 }).toContain('Showing 50 points');
  expect(await pointRows.count()).toBe(50);
  await list.getByRole('navigation', { name: 'Pages' }).getByRole('button', { name: /Older/ }).click();
  await expect.poll(() => new URL(page.url()).searchParams.has('after')).toBe(true);
  await expect.poll(() => list.textContent(), { timeout: 30_000 }).toContain(UNSAFE[1]);
  expect([await pointRows.filter({ hasText: 'ui.ticks' }).count(), await list.textContent()]).toEqual([10, expect.stringContaining(UNSAFE[0])]);
  expect(await list.getByRole('navigation', { name: 'Pages' }).getByRole('button', { name: /Older/ }).isDisabled()).toBe(true);
  await page.getByRole('button', { name: 'Close Recorded points' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.has('points')).toBe(false);
  expect(await list.count()).toBe(0);
  expect(await names.allTextContents()).toEqual(
    expect.arrayContaining([
      expect.stringMatching(/ui\.latency\s*histogram · delta · s/),
      expect.stringMatching(/ui\.queue\s*gauge · By/),
      expect.stringMatching(/ui\.queue\s*sum · counter · 1/),
      expect.stringMatching(/ui\.spread\s*exponential_histogram · ms/)
    ])
  );
  expect(await page.locator('[data-panel="series"]').count()).toBe(0);
  // The rail searches on the server, ignoring case, and says so when nothing holds the text.
  await rail.getByRole('searchbox', { name: 'Find a metric' }).fill('SPR');
  await expect.poll(() => names.allTextContents(), { timeout: 30_000 }).toEqual([expect.stringContaining('ui.spread')]);
  await rail.getByRole('searchbox', { name: 'Find a metric' }).fill('no-such-metric');
  await expect.poll(() => rail.textContent(), { timeout: 30_000 }).toContain('No metric names hold “no-such-metric”.');
  await rail.getByRole('searchbox', { name: 'Find a metric' }).fill('');
  // Service and Card choices are read only when the reader opens one, and a choice narrows the rail.
  expect(modes()).not.toContain('facet');
  const service = rail.getByLabel('Service');
  await service.focus();
  await expect.poll(() => service.locator('option').allTextContents(), { timeout: 30_000 }).toEqual(expect.arrayContaining(['any', 'ui-agent', 'ui-worker', 'not set']));
  expect(modes().filter((mode) => mode === 'facet')).toHaveLength(1);
  await service.selectOption({ label: 'ui-worker' });
  await expect.poll(() => names.allTextContents(), { timeout: 30_000 }).toEqual([expect.stringMatching(/ui\.queue\s*gauge · By/)]);
  expect(await service.inputValue()).toBe('"ui-worker"');

  // One series exported under two Service releases is indexed under each accepted context, so the rail lists it under either.
  const client = WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey });
  const cards = await Cards.connect({ client });
  await cards.declareFromPath(fixture('cards/observe_a_run/observed-model.yaml'));
  const releases = [
    declared(await cards.declareFromPath(fixture('cards/observe_a_run/observed-service.yaml'))),
    declared(await cards.declareFromPath(fixture('cards/observe_a_run/observed-service-2.yaml')))
  ];
  const { key } = await runtimeAccount({ kind: 'Service', name: 'observed-service' }, client);
  for (const release of releases)
    await exportOtlp(
      server,
      key,
      '/v1/metrics',
      { resourceMetrics: [{ resource: resource('ui-rooted'), scopeMetrics: [{ scope, metrics: [{ name: 'ui.rooted', unit: '1', gauge: { dataPoints: [point('2026-10-19T04:00:00Z', { asInt: '3' })] } }] }] }] },
      { 'x-wyrd-workload-uid': release.uid }
    );
  server.flushBifrost();
  for (const release of releases) {
    await page.goto(`${metrics}&where=${encodeURIComponent(JSON.stringify([{ column: 'workload_card_uid', value: release.uid }]))}`);
    await expect.poll(() => names.allTextContents(), { timeout: 30_000 }).toEqual([expect.stringContaining('ui.rooted')]);
  }
  await page.goto(metrics);
  await expect.poll(() => names.count(), { timeout: 30_000 }).toBeGreaterThan(1);

  // Selecting a counter plots its reset-aware rate across its series; with no samples near the range's end its cadence probe measures nothing, so nothing more is read.
  requests.length = 0;
  await names.filter({ hasText: /ui\.queue\s*sum · counter · 1/ }).click();
  const chart = page.locator('[data-panel="series"]');
  const legend = chart.locator('table.legend tbody tr');
  await expect.poll(() => legend.count(), { timeout: 30_000 }).toBe(1);
  expect(await chart.locator('.metric').textContent()).toContain('sum · counter · 1 · rate per second, reset-aware · sum across series');
  const calculation = chart.getByRole('group', { name: 'Calculation' });
  expect(await calculation.getByRole('link').allTextContents()).toEqual(['default', 'sum', 'mean', 'min', 'max', 'every series']);
  await expect.poll(modes).toEqual(['cadence']);
  // Another route at the same instant stays its own series.
  await calculation.getByRole('link', { name: 'every series' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('apart')).toBe('1');
  await expect.poll(async () => (await legend.allTextContents()).join('\n'), { timeout: 30_000 }).toContain('ui-agent');
  // The key list offers what the metric's series record, read only once the reader opens the picker; an attribute key splits the rate by route.
  await calculation.getByRole('link', { name: 'default' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.has('apart')).toBe(false);
  const keys = chart.getByRole('group', { name: 'Group series by' });
  expect(await chart.locator('datalist#group-keys option[value="attributes.route"]').count()).toBe(0);
  expect(modes()).not.toContain('keys');
  await keys.getByLabel('Add a group key').fill('attr');
  await expect.poll(() => chart.locator('datalist#group-keys option[value="attributes.route"]').count()).toBe(1);
  expect(modes().filter((mode) => mode === 'keys')).toHaveLength(1);
  await keys.getByLabel('Add a group key').fill('attributes.route');
  await keys.getByLabel('Add a group key').press('Enter');
  await expect.poll(() => new URL(page.url()).searchParams.get('by')).toBe(JSON.stringify(['attributes.route']));
  expect(await serverHtml(page, page.url())).not.toContain('to_json');

  // A gauge plots each window's last point: every series apart names its recorded resource, and the worker's 2.5 then 100 in one window plot 100.
  await page.goto(selecting('ui.queue', 'gauge', 'By'));
  await expect.poll(() => legend.count(), { timeout: 30_000 }).toBe(1);
  expect(await chart.locator('.metric').textContent()).toContain('gauge · By · latest value per window · mean across series');
  await calculation.getByRole('link', { name: 'every series' }).click();
  await expect.poll(() => legend.count(), { timeout: 30_000 }).toBe(3);
  const rows = await legend.allTextContents();
  expect(rows.find((row) => row.includes('ui-worker'))).toMatch(/100(\.0+)?\s*100(\.0+)?\s*100(\.0+)?/);
  // Unticking a series hides its line; the table and the chart name the same series.
  const lines = () => chart.locator('svg.plot polyline').count();
  expect(await lines()).toBe(3);
  await chart.getByRole('checkbox').first().uncheck();
  await expect.poll(() => chart.textContent()).toContain('2 shown');
  expect(await lines()).toBe(2);
  // An explicit aggregation applies across series; a group key keeps the services apart, an unset service and the text "not set" two groups.
  await calculation.getByRole('link', { name: 'max' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('agg')).toBe('max');
  await expect.poll(() => legend.count()).toBe(1);
  await keys.getByLabel('Add a group key').fill('service_name');
  await keys.getByLabel('Add a group key').press('Enter');
  await expect.poll(() => new URL(page.url()).searchParams.get('by')).toBe(JSON.stringify(['service_name']));
  await expect.poll(() => legend.count()).toBe(3);
  // Captions name only the cells that differ; the service is the last of them.
  const services = (await legend.locator('th[scope="row"]').allTextContents()).map((caption) => caption.trim().split(' · ').at(-1));
  expect(services.toSorted()).toEqual(['not set', 'ui-worker', '∅']);

  // Max of samples that round to one double is the exactly larger one, whichever representation it has, in the first response too.
  for (const [metric, max] of [['ui.low', '-9007199254740992'], ['ui.high', UNSAFE[0]]] as const) {
    await page.goto(selecting(metric, 'gauge', '1'));
    await expect.poll(() => legend.count(), { timeout: 30_000 }).toBe(1);
    const [, , latest, largest] = await legend.first().locator('td, th').allTextContents();
    expect([latest.trim(), largest.trim().replace(/\.0+$/, '')]).toEqual([expect.stringMatching(/^-?9007199254740992(\.0+)?$/), max]);
    expect(await serverHtml(page, page.url())).toContain(max);
  }

  // A cumulative counter exported every 30 seconds first plots at the fallback resolution, then its cadence probe refines it with one more chart read.
  const ticks = selecting('ui.ticks', 'sum', '1', ...COUNTER);
  requests.length = 0;
  const refreshed = page.waitForResponse((response) => new URL(response.url()).searchParams.get('chart') === '30');
  await page.goto(ticks);
  expect(await (await refreshed).json()).toMatchObject({ resolution: { step: 150, window: 180, refinable: true } });
  await expect.poll(modes).toEqual(['cadence', 'chart']);
  await expect.poll(() => legend.count()).toBe(1);
  // A refresh still running when the reader moves on never replaces the newer chart.
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  let delivered = () => {};
  const answered = new Promise<void>((resolve) => (delivered = resolve));
  const late = (url: URL) => url.pathname.endsWith('/observe/metrics') && url.searchParams.get('chart') === '30';
  await page.route(late, async (route) => {
    const response = await route.fetch();
    await held;
    await route.fulfill({ response }).catch(() => {});
    delivered();
  });
  await page.goto(ticks);
  await expect.poll(() => requests.filter((params) => params.get('chart') === '30').length).toBe(2);
  await names.filter({ hasText: /ui\.queue\s*gauge · By/ }).click();
  await expect.poll(() => chart.locator('.metric h2').textContent()).toBe('ui.queue');
  release();
  await answered;
  await page.evaluate(() => new Promise(requestAnimationFrame));
  expect(await chart.locator('.metric').textContent()).toContain('gauge · By');
  await page.unroute(late);

  // An explicit-bucket histogram opens on Percentiles: Mean and the three percentiles of its one layout, with no cadence probe for a delta timeline.
  requests.length = 0;
  await page.goto(selecting('ui.latency', 'histogram', 's', { column: 'aggregation_temporality', value: 1 }));
  await expect.poll(() => legend.count(), { timeout: 30_000 }).toBe(4);
  const views = chart.getByRole('group', { name: 'View' });
  expect(await views.getByRole('link').allTextContents()).toEqual(['Percentiles', 'Observation rate', 'Distribution']);
  expect(await views.getByRole('link', { name: 'Percentiles' }).getAttribute('aria-current')).toBe('true');
  expect(await calculation.getByRole('link').allTextContents()).toEqual(['default', 'every series']);
  expect(await chart.locator('.metric').textContent()).toContain('mean of recorded sums and p50, p95, p99 estimated from buckets');
  expect((await legend.locator('th[scope="row"]').allTextContents()).map((caption) => caption.trim().split(' · ').at(-1)).toSorted()).toEqual(['mean', 'p50', 'p95', 'p99']);
  expect(modes()).toEqual([]);
  // A hidden line belongs to one view: Observation rate draws its own line, and returning keeps the reader's choice there.
  await chart.getByRole('checkbox').first().uncheck();
  await expect.poll(() => chart.textContent()).toContain('3 shown');
  await views.getByRole('link', { name: 'Observation rate' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('view')).toBe('rate');
  await expect.poll(() => chart.locator('.metric').textContent(), { timeout: 30_000 }).toContain('observations per second');
  await expect.poll(() => legend.count()).toBe(1);
  expect(await lines()).toBe(1);
  await page.goBack();
  await expect.poll(() => new URL(page.url()).searchParams.has('view')).toBe(false);
  await expect.poll(() => chart.textContent(), { timeout: 30_000 }).toContain('3 shown');
  // Distribution plots whole-range bars per bucket, and Percentiles' group and apart choices apply to it too.
  await views.getByRole('link', { name: 'Distribution' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('view')).toBe('distribution');
  await expect.poll(() => chart.locator('.metric').textContent(), { timeout: 30_000 }).toContain('observations per bucket over the range');
  await calculation.getByRole('link', { name: 'every series' }).click();
  await expect.poll(() => chart.locator('.metric').textContent(), { timeout: 30_000 }).toContain('largest series apart');
  expect(new URL(page.url()).searchParams.get('view')).toBe('distribution');
  expect(modes()).toEqual([]);
  // Exponential histograms and summaries are listed under Recorded points rather than plotted.
  await page.goto(selecting('ui.window', 'summary', 'ms'));
  await expect.poll(() => page.getByText('Inspect under Recorded points').count(), { timeout: 30_000 }).toBe(1);
  expect(await chart.count()).toBe(0);

  // Every structure's points list exact nested counts.
  const structures = ['metric_name', 'histogram_count', 'bucket_counts', 'explicit_bounds', 'positive_buckets', 'negative_buckets', 'summary_count', 'summary_sum', 'quantile_values', 'exemplars'];
  await page.goto(`${selecting('ui.latency', 'histogram', 's', { column: 'aggregation_temporality', value: 1 })}&columns=${encodeURIComponent(JSON.stringify(structures))}&points=1`);
  await expect.poll(() => chart.textContent(), { timeout: 30_000 }).toContain('mean of recorded sums and p50, p95, p99 estimated from buckets');
  await expect.poll(() => list.textContent()).toContain(`["${UNSAFE[0]}","2"]`);
  expect(await list.textContent()).toContain('9007199254740995');
  // Without the metric filter the inspector lists every recorded structure.
  await page.goto(`${metrics}&where=${encodeURIComponent(JSON.stringify([{ column: 'metric_name', value: 'ui.ticks', not: true }]))}&columns=${encodeURIComponent(JSON.stringify(structures))}&points=1`);
  await expect.poll(() => list.textContent()).toContain(`"bucket_counts":["${UNSAFE[0]}","1"]`);
  const all = await list.textContent();
  expect(all).toContain('"offset":-1');
  expect(all).toContain(UNSAFE[1]);
  expect(all).toContain('12.25');
  expect(all).toContain('0.99');
  expect(all).toContain('/exemplar');
  // Revealing one more structure goes through Columns into the URL.
  await list.locator('summary', { hasText: 'Columns' }).click();
  await list.locator('label[title="exponential_zero_count"] input').check();
  await expect.poll(() => JSON.parse(new URL(page.url()).searchParams.get('columns') ?? '[]')).toContain('exponential_zero_count');

  // Through a gate that holds the cadence probe and the group-key read: a newer metric or leaving Observe stops each upstream.
  const gate = await supportGate(ui.serverUrl);
  const bff = await startBff(gate.url);
  try {
    const held = await signIn(ui.browser, bff.url, TENANT, ui.adminKey);
    const gated = (url: string) => url.replace(ui.base, bff.url);
    const heldNames = held.locator('[data-panel="metrics"]').getByRole('list', { name: 'Metric names' }).getByRole('link');
    const heldChart = held.locator('[data-panel="series"]');
    gate.hold(true, /^SELECT max\(samples\) AS samples/);
    // A newer metric supersedes the held cadence probe: its upstream read is closed unread and the newer chart shows.
    await held.goto(gated(ticks));
    await expect.poll(() => gate.held.length, { timeout: 30_000 }).toBe(1);
    await heldNames.filter({ hasText: /ui\.queue\s*gauge · By/ }).click();
    await expect.poll(() => outcome(gate.held[0]), { timeout: 30_000 }).toBe('abandoned');
    await expect.poll(() => heldChart.locator('.metric h2').textContent(), { timeout: 30_000 }).toBe('ui.queue');
    // Leaving Observe while a cadence probe is held closes it too.
    await held.goto(gated(ticks));
    await expect.poll(() => gate.held.length, { timeout: 30_000 }).toBe(2);
    await held.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Verify' }).click();
    await held.waitForURL(/\/verify/);
    await expect.poll(() => outcome(gate.held[1]), { timeout: 30_000 }).toBe('abandoned');
    // The group-key read starts when the reader opens the picker, and a newer metric stops it.
    gate.hold(true, /^SELECT to_json\(attributes\) AS attributes/);
    await held.goto(gated(selecting('ui.queue', 'gauge', 'By')));
    await heldChart.getByRole('group', { name: 'Group series by' }).getByLabel('Add a group key').focus();
    await expect.poll(() => gate.held.length, { timeout: 30_000 }).toBe(3);
    await heldNames.filter({ hasText: /ui\.ticks/ }).first().click();
    await expect.poll(() => outcome(gate.held[2]), { timeout: 30_000 }).toBe('abandoned');
    // Zooming into a range without `before` stops the held key read for the whole day and offers only the narrower range's keys, held or settled.
    const day = `${ui.base}/t/${TENANT}/observe?signal=metrics&from=2026-10-17T00:00:00.000Z&to=2026-10-18T00:00:00.000Z&where=${encodeURIComponent(JSON.stringify([{ column: 'metric_name', value: 'ui.shift' }, { column: 'metric_type', value: 'gauge' }, { column: 'unit', value: '1' }]))}`;
    const picker = heldChart.getByRole('group', { name: 'Group series by' }).getByLabel('Add a group key');
    const offeredKeys = () => heldChart.locator('datalist#group-keys option').evaluateAll((options) => options.map((option) => (option as HTMLOptionElement).value));
    const zoomIn = held.getByRole('button', { name: 'Zoom in', exact: true });
    const narrower = () => new URL(held.url()).searchParams.get('from') === '2026-10-17T06:00:00.000Z';
    await held.goto(gated(day));
    await picker.focus();
    await expect.poll(() => gate.held.length, { timeout: 30_000 }).toBe(4);
    await zoomIn.click();
    await expect.poll(narrower).toBe(true);
    await expect.poll(() => outcome(gate.held[3]), { timeout: 30_000 }).toBe('abandoned');
    await picker.focus();
    await expect.poll(() => gate.held.length, { timeout: 30_000 }).toBe(5);
    gate.held[3].release();
    gate.held[4].release();
    await expect.poll(offeredKeys, { timeout: 30_000 }).toContain('attributes.after');
    expect(await offeredKeys()).not.toContain('attributes.before');
    gate.hold(false);
    await held.goto(gated(day));
    await picker.focus();
    await expect.poll(offeredKeys, { timeout: 30_000 }).toContain('attributes.before');
    await zoomIn.click();
    await expect.poll(narrower).toBe(true);
    await picker.focus();
    await expect.poll(offeredKeys, { timeout: 30_000 }).toContain('attributes.after');
    expect(await offeredKeys()).not.toContain('attributes.before');
    for (const answer of gate.held) answer.release();
    await held.context().close();
  } finally {
    bff.stop();
    gate.stop();
  }
});

/** The canonical palette, resolved per mode to the `rgb(r, g, b)` a computed style reports. */
const PALETTE = JSON.parse(readFileSync(resolve(import.meta.dirname, '../../brand/palette.json'), 'utf8')) as { tokens: Record<string, { light: string; dark: string }> };
const rgb = (mode: 'light' | 'dark', token: string) => {
  const hex = PALETTE.tokens[token][mode];
  return `rgb(${[1, 3, 5].map((at) => parseInt(hex.slice(at, at + 2), 16)).join(', ')})`;
};

/** Every box of `locator`, in document order. */
const boxes = async (locator: ReturnType<Page['locator']>) =>
  Promise.all((await locator.all()).map(async (each) => (await each.boundingBox()) ?? { x: NaN, y: NaN, width: NaN, height: NaN }));
/** One computed style property of every element `locator` matches. */
const computed = (locator: ReturnType<Page['locator']>, property: string) =>
  locator.evaluateAll((elements, name) => elements.map((element) => getComputedStyle(element).getPropertyValue(name)), property);

test('Observe Overview investigates one population and opens each signal with its context', async ({ server, ui }) => {
  const tenant = 'ui-overview';
  const adminKey = server.bootstrapServiceInTenant(server.seedTenant(tenant), ['admin'], 'ui-overview-admin');
  await seedOverview(server, adminKey);
  // Thirteen more Services, each answering one server span inside a trace it does not start: fifteen names in all.
  const workers = Array.from({ length: 13 }, (_, n) => `payments-reconciliation-worker-${String(n).padStart(2, '0')}`);
  await exportOtlp(server, adminKey, '/v1/traces', {
    resourceSpans: workers.map((name, n) => ({
      resource: { attributes: [{ key: 'service.name', value: { stringValue: name } }, { key: 'service.version', value: { stringValue: '1.0.0' } }, { key: 'deployment.environment', value: { stringValue: 'production' } }] },
      scopeSpans: [{ scope: { name: 'wyrd-ui-overview-workers' }, spans: [{ traceId: `d${String(n).padStart(31, '0')}`, spanId: `d${String(n).padStart(15, '0')}`, parentSpanId: 'a000000000000001', name: 'reconcile', kind: 2, startTimeUnixNano: nanos('2026-10-20T02:00:00Z'), endTimeUnixNano: nanos('2026-10-20T02:00:00Z', 5_000_000n), status: { code: 1 } }] }]
    }))
  });
  server.flushBifrost();
  const page = await signIn(ui.browser, ui.base, tenant, adminKey);
  const base = `/t/${tenant}`;
  const range = `from=${encodeURIComponent(OVERVIEW_RANGE.from)}&to=${encodeURIComponent(OVERVIEW_RANGE.to)}`;
  const overview = `${ui.base}${base}/observe/overview?${range}`;
  const stat = (name: string) => page.getByTestId(`stat-${name}`).locator('.v');
  const search = () => Object.fromEntries(new URL(page.url()).searchParams);

  // the rail's Observe opens the Overview; the obsolete GenAI tab is gone.
  const rail = page.getByRole('navigation', { name: 'Destinations' });
  expect(await rail.getByRole('link', { name: 'Observe' }).getAttribute('href')).toBe(`${base}/observe/overview`);
  await rail.getByRole('link', { name: 'Observe' }).click();
  await page.waitForURL(`${ui.base}${base}/observe/overview`);
  expect(await rail.getByRole('link', { name: 'Observe' }).getAttribute('aria-current')).toBe('page');
  const tabs = page.getByTestId('observe-tabs');
  expect(await tabs.getByRole('link').allTextContents()).toEqual(['Overview', 'Logs', 'Metrics', 'Traces', 'Dashboards']);

  // ten observed roots over the seeded range; fifteen traced Service names, checkout's two versions counted once, past the twelve-row preview.
  await page.goto(overview);
  await expect.poll(() => stat('requests').textContent(), { timeout: 30_000 }).toBe('10');
  await expect.poll(() => stat('errors').textContent()).toBe('20%');
  await expect.poll(() => stat('services').textContent()).toBe('15');
  const services = page.getByRole('region', { name: 'Services table' });
  // The preview is the twelve highest error rates, then names: both checkout versions, inventory and the first nine workers.
  await expect.poll(() => services.locator('tbody tr').evaluateAll((rows) => rows.map((row) => `${row.getAttribute('data-service')} ${row.getAttribute('data-env')}`))).toEqual([
    'checkout staging',
    'checkout production',
    'inventory production',
    ...workers.slice(0, 9).map((name) => `${name} production`)
  ]);
  expect(await services.locator('tr[data-env="staging"] td.num').allTextContents()).toEqual(['1', '1', '100%', '1 s']);

  // A chart opens its own SQL and binds in Query, and Back returns to the Overview.
  const requestsChart = page.getByRole('region', { name: 'Requests', exact: true });
  // The mock's trend: a 140px plot with a unit, value and time axes, and each series' latest value.
  expect(await requestsChart.locator('text.unit').textContent()).toBe('spans');
  expect(Math.round((await requestsChart.locator('svg.plot').boundingBox())!.height)).toBe(140);
  expect(await requestsChart.locator('ul.latest li').count()).toBeGreaterThan(0);
  await requestsChart.getByRole('button', { name: /Open in Query/ }).click();
  await page.waitForURL(/\/query\?/);
  expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toContain('parent_span_id IS NULL');
  expect(await page.getByLabel('Bind $1', { exact: true }).inputValue()).toBe(OVERVIEW_RANGE.from);
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => page.getByRole('status').textContent()).toMatch(/success · 2 rows/);
  await page.getByRole('link', { name: '← Back' }).click();
  await page.waitForURL(overview);
  // Brushing a chart narrows every section to the brushed range, in the URL.
  const plot = requestsChart.locator('svg.plot').first();
  await expect.poll(() => plot.count(), { timeout: 30_000 }).toBe(1);
  const box = (await plot.boundingBox())!;
  await page.mouse.move(box.x + box.width * 0.25, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width * 0.75, box.y + box.height / 2, { steps: 5 });
  await page.mouse.up();
  await expect.poll(() => new URL(page.url()).searchParams.get('from')).not.toBe(OVERVIEW_RANGE.from);
  expect(new URL(page.url()).pathname).toBe(`${base}/observe/overview`);
  await page.goBack();
  await page.waitForURL(overview);

  // Environment and Service selections live in the URL; reload and Back keep each step.
  await page.getByLabel('Environment', { exact: true }).selectOption('staging');
  await page.waitForURL((url) => url.searchParams.get('environment') === 'staging');
  await expect.poll(() => stat('requests').textContent()).toBe('1');
  // The count and the preview narrow together.
  await expect.poll(() => stat('services').textContent()).toBe('1');
  await expect.poll(() => services.locator('tbody tr').count()).toBe(1);
  await page.reload();
  await expect.poll(() => stat('requests').textContent()).toBe('1');
  expect(await page.getByLabel('Environment', { exact: true }).inputValue()).toBe('staging');
  await page.goBack();
  await page.waitForURL((url) => !url.searchParams.has('environment'));
  await expect.poll(() => stat('requests').textContent()).toBe('10');
  await page.getByLabel('Service', { exact: true }).selectOption('inventory');
  await page.waitForURL((url) => url.searchParams.get('service') === 'inventory');
  // inventory starts no trace: no root requests, and its own nine server spans in its row.
  await expect.poll(() => stat('requests').textContent()).toBe('—');
  await expect.poll(() => page.locator('tr[data-service="inventory"] td.num').first().textContent()).toBe('9');
  await page.goBack();
  await expect.poll(() => stat('requests').textContent()).toBe('10');

  // A range preset changes every section's range and keeps the selection.
  await page.getByLabel('Service', { exact: true }).selectOption('checkout');
  await page.waitForURL((url) => url.searchParams.get('service') === 'checkout');
  await page.getByRole('navigation', { name: 'Range' }).getByRole('link', { name: '7d' }).click();
  await page.waitForURL((url) => url.searchParams.get('last') === '7d' && !url.searchParams.has('from'));
  expect(search().service).toBe('checkout');
  await page.goBack();
  await expect.poll(() => stat('requests').textContent()).toBe('10');

  // Each signal link opens the existing page over the same range, Service and environment.
  const row = page.locator('tr[data-service="checkout"][data-env="production"]');
  await row.getByTestId('open-traces').click();
  await page.waitForURL((url) => url.pathname === `${base}/observe` && url.searchParams.has('where'));
  expect(search()).toMatchObject({ from: OVERVIEW_RANGE.from, to: OVERVIEW_RANGE.to });
  expect(JSON.parse(search().where)).toEqual([{ column: 'service_name', value: 'checkout' }, { column: 'deployment_environment', value: 'production' }]);
  await expect.poll(() => page.locator('[data-panel="list"]').textContent(), { timeout: 30_000 }).toContain('POST /checkout');
  const signals = page.getByRole('navigation', { name: 'Signal' });
  expect(await signals.getByText('GenAI').count()).toBe(0);
  // The signal page's Overview tab returns with the same context.
  await signals.getByRole('link', { name: 'Overview' }).click();
  await page.waitForURL((url) => url.pathname === `${base}/observe/overview`);
  expect(search()).toMatchObject({ from: OVERVIEW_RANGE.from, to: OVERVIEW_RANGE.to, service: 'checkout', environment: 'production' });
  await expect.poll(() => stat('requests').textContent()).toBe('9');
  await page.goto(overview);
  await expect.poll(() => stat('requests').textContent()).toBe('10');
  await row.getByTestId('open-logs').click();
  await page.waitForURL((url) => url.searchParams.get('signal') === 'logs');
  expect(JSON.parse(search().where)).toEqual([{ column: 'service_name', value: 'checkout' }, { column: 'deployment_environment', value: 'production' }]);
  await page.goBack();
  // A recent failure opens its exact trace; a Service opens its exact Service Card version.
  await page.getByTestId('failure-trace').first().click();
  await page.waitForURL((url) => url.searchParams.get('trace') === `${'e'.repeat(30)}09`);
  await expect.poll(() => page.getByRole('dialog').textContent(), { timeout: 30_000 }).toContain('POST /checkout');
  await page.goBack();
  expect(await row.getByTestId('service-link').getAttribute('href')).toBe(`${base}/cards/detail?kind=Service&name=checkout&version=1.0.0`);

  // Save as dashboard persists an editable copy through the shared analytics API; the built-in Overview is unchanged.
  const analytics = await Analytics.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: adminKey }) });
  const owned = async () => (await analytics.list({ kind: 'dashboard' })).assets.map((each) => each.id);
  expect(await owned()).toEqual([]);
  await page.goto(`${overview}&service=checkout&environment=production`);
  await expect.poll(() => stat('requests').textContent()).toBe('9');
  await page.getByTestId('save-dashboard').click();
  await page.waitForURL((url) => url.pathname.startsWith(`${base}/observe/dashboards/`) && url.searchParams.get('edit') === '1');
  const copyId = decodeURIComponent(new URL(page.url()).pathname.split('/').pop()!);
  expect(await owned()).toEqual([copyId]);
  const copy = await analytics.get(copyId);
  expect([copy.title, copy.revision, copy.summary.access.edit]).toEqual(['Observe Overview · checkout · production', 1, true]);
  const spec = copy.definition.kind === 'dashboard' ? copy.definition.spec : undefined;
  expect(spec?.panels.map((panel) => panel.title)).toEqual(['Requests', 'Error rate', 'Latency']);
  expect(spec?.variables?.map((variable) => [variable.name, variable.default])).toEqual([['service', 'checkout'], ['environment', 'production']]);
  expect('from' in spec!.default_range && [Date.parse(spec!.default_range.from), Date.parse(spec!.default_range.to)]).toEqual([Date.parse(OVERVIEW_RANGE.from), Date.parse(OVERVIEW_RANGE.to)]);
  // The viewer's execution of the persisted copy counts the same population the Overview showed.
  const executed = await analytics.executeDashboard(copyId);
  const requestsRun = executed.panels.find((panel) => panel.id === 'requests')!;
  expect(requestsRun.outcome.state).toBe('populated');
  const rowsOf = (run: typeof requestsRun) => (run.outcome.state === 'populated' ? (run.outcome.result as unknown as { columns: { name: string }[]; rows: unknown[][] }) : { columns: [], rows: [] });
  const counted = rowsOf(requestsRun);
  const at = counted.columns.findIndex((column) => column.name === 'requests');
  expect(counted.rows.reduce((sum, row) => sum + Number(row[at]), 0)).toBe(9);
  expect(executed.panels.map((panel) => panel.outcome.state)).toEqual(['populated', 'populated', 'populated']);
  // The copy opens in the browser with its three panels drawn, and an edit saves a new revision of it alone.
  await page.getByRole('application', { name: /^Requests: / }).waitFor({ timeout: 30_000 });
  await page.getByLabel('Name').fill('Checkout in production');
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await page.waitForURL((url) => !url.searchParams.has('edit'));
  await page.getByRole('heading', { name: 'Checkout in production' }).waitFor();
  expect([(await analytics.get(copyId)).revision, (await analytics.get(copyId)).title]).toEqual([2, 'Checkout in production']);
  await page.goto(overview);
  await expect.poll(() => stat('requests').textContent()).toBe('10');
  await expect.poll(() => page.getByRole('region', { name: 'Requests', exact: true }).locator('svg.plot').count()).toBe(1);
  expect(await owned()).toEqual([copyId]);

  // a principal that may read traces but not logs keeps every trace section, with the refusal named.
  const tracesOnly = { resource: 'bifrost_query', action: 'read', scope: { bifrost: { schema: { catalog: 'bifrost', schema: 'traces' } } } };
  // Scoped keys live in the fixture tenant, whose own signals sit outside the seeded Overview range.
  await seedOverview(server, server.apiKey);
  const reader = await signIn(ui.browser, ui.base, server.tenantSlug, server.scopedApiKey('ui_overview_traces', [tracesOnly]));
  await reader.goto(`${ui.base}/t/${server.tenantSlug}/observe/overview?${range}`);
  await expect.poll(() => reader.getByTestId('stat-requests').locator('.v').textContent(), { timeout: 30_000 }).toBe('10');
  await expect.poll(() => reader.getByTestId('stat-logs').textContent()).toMatch(/not readable.*WYRD_VALA_403_QUERY_FORBIDDEN/is);
  await expect.poll(() => reader.locator('tr[data-service="checkout"][data-env="production"]').textContent()).toContain('9');
  await reader.context().close();

  // A held source holds only its own sections: with the three trend reads held, the tiles, Services and failures render beside them.
  const gate = await supportGate(server.baseUrl);
  const bff = await startBff(gate.url);
  try {
    const held = await signIn(ui.browser, bff.url, tenant, adminKey);
    // Every browser request the Overview makes for itself: the page and, per selection, one request per section.
    const asked: URL[] = [];
    held.on('request', (request) => new URL(request.url()).pathname.startsWith(`${base}/observe/overview`) && asked.push(new URL(request.url())));
    const sections = () => asked.filter((url) => url.pathname.endsWith('/overview/support')).map((url) => url.searchParams.get('section'));
    const abandoned = ['abandoned', 'abandoned', 'abandoned'];
    gate.hold(true);
    await held.goto(`${bff.url}${base}/observe/overview?${range}`, { waitUntil: 'commit' });
    await expect.poll(() => gate.held.length, { timeout: 30_000 }).toBe(3);
    await expect.poll(() => held.getByTestId('stat-requests').locator('.v').textContent(), { timeout: 30_000 }).toBe('10');
    await expect.poll(() => held.getByTestId('stat-services').locator('.v').textContent()).toBe('15');
    await expect.poll(() => held.getByRole('region', { name: 'Services table' }).locator('tbody tr').count()).toBe(12);
    await expect.poll(() => held.getByTestId('observe-failures').textContent()).toContain('failed POST /checkout');
    for (const trend of ['Requests', 'Error rate', 'Latency']) expect(await held.getByRole('region', { name: trend, exact: true }).textContent()).toContain('Running query');
    // The first selection is the document and ten section requests, one per section.
    expect(asked.map((url) => url.pathname.split('/').pop())).toEqual(['overview', ...Array(10).fill('support')]);
    expect([...sections()].sort()).toEqual(['environmentChoices', 'errorRate', 'failures', 'latency', 'logTotals', 'requests', 'serviceChoices', 'serviceCount', 'services', 'totals']);
    // A newer selection supersedes the held trends: their upstream reads are closed unread, and the newer tiles render.
    await held.getByLabel('Environment', { exact: true }).selectOption('staging');
    expect(await Promise.all(gate.held.slice(0, 3).map((answer) => answer.ended))).toEqual(abandoned);
    await expect.poll(() => gate.held.length, { timeout: 30_000 }).toBe(6);
    await expect.poll(() => held.getByTestId('stat-requests').locator('.v').textContent()).toBe('1');
    // The newer selection is one data request and ten section requests, each section asked once more.
    await expect.poll(() => sections().length).toBe(20);
    expect(asked.filter((url) => url.pathname.endsWith('/__data.json'))).toHaveLength(1);
    expect(asked).toHaveLength(22);
    expect(asked.slice(11).every((url) => url.pathname.endsWith('/__data.json') || url.searchParams.get('environment') === 'staging')).toBe(true);
    // The old trends never replace the newer selection's: they still read.
    for (const trend of ['Requests', 'Error rate', 'Latency']) expect(await held.getByRole('region', { name: trend, exact: true }).textContent()).toContain('Running query');
    // Leaving while the newer trends are held closes their upstream reads, and the next page is usable; returning draws the newer selection.
    await held.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Verify' }).click();
    await held.waitForURL(/\/verify/);
    expect(await Promise.all(gate.held.slice(3, 6).map((answer) => answer.ended))).toEqual(abandoned);
    gate.hold(false);
    for (const answer of gate.held) answer.release();
    await held.goBack();
    await expect.poll(() => held.getByRole('region', { name: 'Requests', exact: true }).locator('svg.plot').count(), { timeout: 30_000 }).toBe(1);
    expect(await held.getByTestId('stat-requests').locator('.v').textContent()).toBe('1');
    await held.context().close();
  } finally {
    bff.stop();
    gate.stop();
  }

  // both modes at every agreed width keep the composition inside the viewport.
  for (const mode of ['light', 'dark'] as const) {
    await page.context().addCookies([{ name: 'wyrd-mode', value: mode, url: ui.base }]);
    for (const width of [320, 390, 768, 1000, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      await page.goto(overview);
      await expect.poll(() => stat('requests').textContent(), { timeout: 30_000 }).toBe('10');
      expect(await page.locator('.app-root').getAttribute('data-mode')).toBe(mode);
      expect(await page.evaluate(() => document.documentElement.scrollWidth), `${mode} ${width}`).toBeLessThanOrEqual(width);
      for (const region of ['Services', 'Recent failures']) expect(await page.getByRole('region', { name: region, exact: true }).isVisible()).toBe(true);
      // A long Service name keeps its row one line high, ending in an ellipsis, and its title names it in full.
      const links = page.getByTestId('service-link');
      await expect.poll(() => links.count()).toBe(12);
      const named = await links.evaluateAll((each) => each.map((link) => ({ height: Math.round(link.getBoundingClientRect().height), full: link.getAttribute('title') === link.textContent, cut: link.scrollWidth > link.clientWidth })));
      expect(new Set(named.map((link) => link.height)).size, `${mode} ${width}`).toBe(1);
      expect(named.every((link) => link.full)).toBe(true);
      if (width === 390) expect(named.some((link) => link.cut)).toBe(true);
      if (process.env.WYRD_UI_CAPTURE_DIR) await page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `overview-${mode}-${width}.png`), fullPage: true });
    }
  }
  // By keyboard alone, from Tab and Enter: a range preset, the Environment selector and a Service row's signal link.
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(overview);
  await expect.poll(() => stat('requests').textContent(), { timeout: 30_000 }).toBe('10');
  const environment = page.getByLabel('Environment', { exact: true });
  await expect.poll(() => environment.locator('option').count(), { timeout: 30_000 }).toBeGreaterThan(1);
  expect(await tabsTo(page, environment)).toBe(true);
  await page.keyboard.press('ArrowDown');
  await page.waitForURL((url) => url.searchParams.has('environment'));
  const traces = page.getByTestId('open-traces').first();
  await expect.poll(() => traces.count(), { timeout: 30_000 }).toBe(1);
  expect(await tabsTo(page, traces)).toBe(true);
  await page.keyboard.press('Enter');
  await page.waitForURL((url) => url.pathname === `${base}/observe` && url.searchParams.has('where'));
  await page.goBack();
  await expect.poll(() => stat('requests').textContent(), { timeout: 30_000 }).not.toBe('…');
  expect(await tabsTo(page, page.getByRole('navigation', { name: 'Range' }).getByRole('link', { name: '7d' }))).toBe(true);
  await page.keyboard.press('Enter');
  await page.waitForURL((url) => url.searchParams.get('last') === '7d');
  await page.context().close();
});

test('observe boards match approved canvas', async ({ server, ui }) => {
  // Two recorded services on one gauge, so the Metrics board plots the first two series roles.
  await exportOtlp(server, ui.adminKey, '/v1/metrics', {
    resourceMetrics: ['ui-agent', 'ui-worker'].map((service, index) => ({
      resource: { attributes: [{ key: 'service.name', value: { stringValue: service } }] },
      scopeMetrics: [{ scope: { name: 'wyrd-ui-canvas' }, metrics: [{ name: 'ui.canvas', unit: '1', gauge: { dataPoints: [0, 1].map((minute) => ({ timeUnixNano: nanos(`2026-10-19T05:0${minute}:00Z`), asDouble: index + minute })) } }] }]
    }))
  });
  server.flushBifrost();
  const page = await humanSignIn(ui.browser, ui.base, TENANT, await invitation(ui.serverUrl, ui.adminKey, 'admin'));
  const observe = `${ui.base}/t/${TENANT}/observe?from=${RANGE.from}&to=${RANGE.to}`;
  const capture = async (board: string, mode: string, width: number) =>
    process.env.WYRD_UI_CAPTURE_DIR && page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `${board}-${mode}-${width}.png`), fullPage: true });

  for (const mode of ['dark', 'light'] as const) {
    await page.context().addCookies([{ name: 'wyrd-mode', value: mode, url: ui.base }]);
    const token = (name: string) => rgb(mode, name);
    for (const width of [1440, 390]) {
      await page.setViewportSize({ width, height: 900 });
      const desktop = width === 1440;

      // Traces. The selected theme is the rendered one, and light is really light, before any colour is compared.
      await page.goto(observe);
      const list = page.locator('[data-panel="list"]');
      await expect.poll(() => list.textContent(), { timeout: 30_000 }).toContain('invoke_agent support');
      expect(await page.locator('.app-root').getAttribute('data-mode')).toBe(mode);
      const canvas = await computed(page.locator('.app-root'), 'background-color');
      expect(canvas).toEqual([token('--bg')]);
      const lightness = canvas[0].match(/\d+/g)?.map(Number) ?? [];
      expect(lightness.every((channel) => (mode === 'light' ? channel > 200 : channel < 40))).toBe(true);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);

      // The navigation rail and the applied WHERE carry their own canvas roles.
      const nav = page.getByRole('complementary', { name: 'Primary' });
      expect(await computed(nav, 'background-color')).toEqual([token('--nav-surface')]);
      expect((await nav.boundingBox())?.width).toBe(desktop ? 212 : width);
      expect(await computed(page.locator('form.where'), 'border-top-color')).toEqual([token('--selected-border')]);

      // Overview, list bar, then list; three 56px plots on one baseline on desktop, stacked inside the screen on mobile.
      const overview = page.locator('[data-panel="overview"]');
      const [top, bar, rows] = await boxes(page.locator('[data-panel="overview"], .listbar, [data-panel="list"]'));
      expect(top.y < bar.y && bar.y < rows.y).toBe(true);
      const plots = await boxes(overview.locator('.box'));
      expect(plots.map((plot) => plot.height)).toEqual([56, 56, 56]);
      const bottoms = plots.map((plot) => plot.y + plot.height);
      if (desktop) expect(new Set(bottoms).size).toBe(1);
      else expect(bottoms[0] < bottoms[1] && bottoms[1] < bottoms[2]).toBe(true);
      expect(plots.every((plot) => plot.x >= 0 && plot.x + plot.width <= width)).toBe(true);
      const [spans, errors, duration] = await overview.getByRole('region').all();
      expect(new Set(await computed(spans.locator('rect.segment'), 'fill'))).toEqual(new Set([token('--series-3')]));
      expect(new Set(await computed(errors.locator('rect.segment'), 'fill'))).toEqual(new Set([token('--danger')]));
      expect(new Set(await computed(overview.locator('rect.segment'), 'opacity'))).toEqual(new Set(['1']));
      expect(await computed(duration.locator('svg.plot polyline'), 'stroke')).toEqual([token('--observe'), token('--declare')]);
      expect(await duration.getByLabel('Key').textContent()).toMatch(/p95.*p50/);
      expect(await computed(errors.locator('.headline'), 'color')).toEqual([token('--danger')]);
      expect(await page.locator('.listbar .counts').textContent()).toMatch(/^≈1 trace · /);
      await capture('traces', mode, width);

      // The time picker opens on the panel surface, inside the screen.
      await page.getByRole('button', { name: /^Time range/ }).click();
      const picker = page.getByRole('dialog', { name: 'Time range' });
      expect(await computed(picker, 'background-color')).toEqual([token('--surface')]);
      const panel = await picker.boundingBox();
      expect(panel && panel.x >= 0 && panel.x + panel.width <= width).toBe(true);
      await capture('timepicker', mode, width);
      await picker.press('Escape');

      // Spans: every matching span of the range, filters open.
      await page.goto(`${observe}&mode=spans`);
      await expect.poll(() => list.locator('tbody tr').count(), { timeout: 30_000 }).toBe(3);
      expect(await page.locator('[data-panel="facets"]').count()).toBe(1);
      expect(await page.locator('.listbar .counts').textContent()).toMatch(/^3 spans match · p95 /);
      expect(await list.locator('th').allTextContents()).toEqual(['Start ↓', 'Name', 'Service', 'Trace', 'Parent', 'Duration', 'Status']);
      expect(await list.getByTitle(TRACE).first().textContent()).toBe(`${TRACE.slice(0, 4)}…${TRACE.slice(-4)}`);
      expect(await list.locator('.foot').textContent()).toMatch(/Showing 3 spans · a trace id opens that trace/);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
      await capture('spans', mode, width);

      // The waterfall: 884px drawer (the screen on mobile), 28px rows on the 300/110/flex/64 grid, bars by recorded service and error.
      await page.goto(`${observe}&trace=${TRACE}`);
      const drawer = page.getByRole('dialog', { name: 'Trace' });
      const spanRows = drawer.getByRole('tree').getByRole('treeitem');
      await drawer.getByRole('button', { name: 'Expand all' }).click({ timeout: 30_000 });
      await expect.poll(() => spanRows.count(), { timeout: 30_000 }).toBe(3);
      expect((await drawer.boundingBox())?.width).toBe(Math.min(884, width));
      expect(new Set((await boxes(spanRows)).map((row) => row.height))).toEqual(new Set([28]));
      if (desktop) {
        const grid = (await computed(spanRows.first(), 'grid-template-columns'))[0].split(' ').map((column) => Math.round(parseFloat(column)));
        expect([grid[0], grid[1], grid[3]]).toEqual([300, 110, 64]);
      }
      const bars = Object.fromEntries(
        await spanRows.evaluateAll((items) => items.map((item) => [item.querySelector('.select')?.getAttribute('title'), getComputedStyle(item.querySelector('.bar') as Element).backgroundColor]))
      );
      expect(bars).toEqual({ 'invoke_agent support': token('--declare'), 'chat ranker': token('--declare'), 'execute_tool search': token('--danger') });
      const key = drawer.getByRole('list', { name: 'Services' });
      expect((await key.locator('li').allTextContents()).map((item) => item.trim())).toEqual(['ui-agent', '✕ error']);
      expect(await computed(key.locator('i'), 'background-color')).toEqual([token('--declare'), token('--danger')]);
      // The header shortens the trace id and keeps it whole as its title; the selected error span opens its detail.
      expect(await drawer.locator('.facts').getByTitle(TRACE).textContent()).toBe(`${TRACE.slice(0, 4)}…${TRACE.slice(-4)}`);
      await drawer.locator('button.select[title="execute_tool search"]').click();
      await expect.poll(() => drawer.locator('.span').textContent(), { timeout: 30_000 }).toContain('execute_tool search');
      await capture('waterfall', mode, width);

      // Logs: one 64px severity band in the named fills, then facets, records and the record side by side (stacked on mobile).
      await page.goto(`${observe}&signal=logs`);
      const timeline = page.locator('[data-panel="timeline"]');
      await expect.poll(() => list.textContent(), { timeout: 30_000 }).toContain('search timed out');
      expect((await timeline.locator('.box').boundingBox())?.height).toBe(64);
      expect(await computed(timeline.locator('rect.segment'), 'fill')).toEqual([token('--danger')]);
      expect(new Set(await computed(timeline.locator('rect.segment'), 'opacity'))).toEqual(new Set(['1']));
      expect(await computed(timeline.getByLabel('Key').locator('i'), 'background-color')).toEqual([token('--border'), token('--level-info'), token('--warn'), token('--danger'), token('--muted')]);
      expect(await timeline.locator('h3').textContent()).toMatch(/· drag to zoom$/);
      expect(await timeline.getByRole('button', { name: /Open in Query/ }).count()).toBe(0);
      // Group by sits in the records header with Wrap lines, Columns and CSV; severities read in their level's colour.
      expect(await list.locator('.bar').getByLabel('Group by').count()).toBe(1);
      expect(await computed(list.locator('tbody td .level-error'), 'color')).toEqual([token('--danger')]);
      // An opened Severity facet reads its values in their level's colour too.
      await page.locator('[data-panel="facets"]').getByRole('button', { name: '+ Severity' }).click();
      await expect.poll(() => computed(page.locator('[data-panel="facets"] .value.error'), 'color')).toEqual([token('--danger')]);
      await list.locator('tbody tr').first().click();
      const aside = page.getByRole('complementary', { name: 'Log record' });
      await expect.poll(() => aside.textContent(), { timeout: 30_000 }).toContain('search timed out');
      const [facets, records, record] = await boxes(page.locator('.work > [data-panel="facets"], .work > [data-panel="list"], .work > aside'));
      if (desktop) {
        expect(facets.x + facets.width <= records.x && records.x + records.width <= record.x).toBe(true);
        expect(Math.abs(records.y - record.y)).toBeLessThan(1);
        expect(record.width).toBeLessThanOrEqual(400);
        // Beside the open record, the count and its tools still share one header row.
        const [count, tools] = await boxes(list.locator('.bar > span'));
        expect(Math.abs(count.y + count.height / 2 - (tools.y + tools.height / 2))).toBeLessThan(2);
      } else expect(facets.y < records.y && records.y + records.height <= record.y).toBe(true);
      expect([facets, records, record].every((region) => region.x >= 0 && region.x + region.width <= width)).toBe(true);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
      await capture('logs', mode, width);

      // Metrics: a 240px rail, then the chart card above the series card; no raw points until asked for.
      // Every series apart, so both services' lines are drawn; the default merges them into one.
      await page.goto(`${observe}&signal=metrics&apart=1&where=${encodeURIComponent(JSON.stringify([{ column: 'metric_name', value: 'ui.canvas' }, { column: 'metric_type', value: 'gauge' }, { column: 'unit', value: '1' }]))}`);
      const series = page.locator('[data-panel="series"]');
      await expect.poll(() => series.locator('table.legend tbody tr').count(), { timeout: 30_000 }).toBe(2);
      if (desktop) expect((await page.locator('[data-panel="metrics"]').boundingBox())?.width).toBe(240);
      const [plotCard, seriesCard] = await series.locator('.chart > .frame').all();
      const [plotBox, seriesBox] = [await plotCard.boundingBox(), await seriesCard.boundingBox()];
      expect(plotBox && seriesBox && plotBox.y + plotBox.height <= seriesBox.y).toBe(true);
      expect(await plotCard.locator('table.legend').count()).toBe(0);
      expect(new Set((await boxes(seriesCard.locator('table.legend tbody tr'))).map((row) => row.height))).toEqual(new Set([28]));
      expect(await computed(plotCard.locator('svg.plot polyline'), 'stroke')).toEqual([token('--declare'), token('--observe')]);
      expect(await computed(series.getByRole('group', { name: 'Calculation' }).locator('[aria-current="true"]'), 'border-top-color')).toEqual([token('--selected-border')]);
      // The calculation choices share the metric name's header row on desktop; the zoom hint reads under the plot.
      if (desktop) {
        const [name, calculation] = [await series.locator('.metric').boundingBox(), await series.getByRole('group', { name: 'Calculation' }).boundingBox()];
        expect(name && calculation && calculation.y < name.y + name.height && calculation.x > name.x + name.width - 1).toBe(true);
      }
      expect(await plotCard.locator('.note').textContent()).toBe('Drag across the chart to zoom every Observe view to that window.');
      expect(await page.locator('[data-panel="list"]').count()).toBe(0);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
      await capture('metrics', mode, width);
      await page.getByRole('link', { name: 'Recorded points' }).click();
      const inspector = page.getByRole('dialog', { name: 'Recorded points' });
      await expect.poll(() => inspector.locator('[data-panel="list"] tbody tr').count(), { timeout: 30_000 }).toBe(4);
      expect((await inspector.boundingBox())?.width).toBe(Math.min(884, width));
      await capture('metrics-points', mode, width);
      await inspector.press('Escape');
      await expect.poll(() => new URL(page.url()).searchParams.has('points')).toBe(false);
    }
  }
});

/** A password the server's policy accepts, unique per call. */
const strongPassword = () => `correct horse ${crypto.randomUUID()}`;

/** The profile `key` resolves to, read through the SDK straight from the server. */
const meWith = async (serverUrl: string, key: string) =>
  (await Principals.connect({ client: WyrdClient.connect({ serverUrl, credential: key }) })).me();

/** The fixed viewport of the lifecycle journeys' screenshots. */
const LIFECYCLE_VIEWPORT = { width: 1440, height: 900 };

/** Full-page screenshots of `page` in light and dark at its current viewport, as `lifecycle-<name>-<mode>.png`, when `WYRD_UI_CAPTURE_DIR` is set. */
async function captureLifecycle(page: Page, name: string) {
  const shots = process.env.WYRD_UI_CAPTURE_DIR;
  for (const mode of ['light', 'dark'] as const) {
    await page.evaluate((next) => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = next), mode);
    if (shots) await page.screenshot({ path: join(shots, `lifecycle-${name}-${mode}.png`), fullPage: true });
  }
  await page.evaluate(() => delete (document.querySelector('.app-root') as HTMLElement).dataset.mode);
}

/** The console pages under `root` compared with the approved mock, as `<prefix>-<state>-<mode>-<width>.png`, when `WYRD_UI_CAPTURE_DIR` is set. */
async function captureAdmin(page: Page, root: string, states: readonly string[], prefix = 'admin', widths: readonly number[] = [1280, 390]) {
  const shots = process.env.WYRD_UI_CAPTURE_DIR;
  if (!shots) return;
  for (const width of widths) {
    await page.setViewportSize({ width, height: 900 });
    for (const state of states) {
      for (const mode of ['light', 'dark'] as const) {
        // The mode is the reader's stored choice, so a hydrated page keeps it.
        await page.context().addCookies([{ name: 'wyrd-mode', value: mode, url: root }]);
        await page.goto(state ? `${root}/${state}` : root, { waitUntil: 'networkidle' });
        await page.screenshot({ path: join(shots, `${[prefix, state.replace(/[^a-z0-9]+/g, '-')].filter(Boolean).join('-')}-${mode}-${width}.png`), fullPage: true });
      }
    }
  }
}

/**
 * Live on `board` (`observe` or `verify`) at `search`, in a new page of
 * `page`'s session on a fake clock. Its support is held through two more tick
 * opportunities, then failed, then held and released: each refresh starts
 * only after the previous one's support settled. Pausing, and leaving after
 * resuming, stop the ticks.
 */
async function liveWaitsForSupport(browser: Browser, page: Page, gate: Awaited<ReturnType<typeof supportGate>>, at: string, board: 'observe' | 'verify') {
  const context = await browser.newContext({ storageState: await page.context().storageState(), viewport: LIFECYCLE_VIEWPORT });
  const live = await context.newPage();
  try {
    await live.clock.install();
    const refreshes: string[] = [];
    live.on('request', (request) => new URL(request.url()).pathname.endsWith(`/${board}/__data.json`) && refreshes.push(request.url()));
    const facets = live.locator(board === 'observe' ? '[data-panel="facets"]' : '[aria-label="Filter executions"]');
    await live.goto(at);
    await expect.poll(() => facets.getByRole('button').count(), { timeout: 30_000 }).toBeGreaterThan(0);
    // The page's own timers run only as the clock does: wait while it advances in steps far shorter than a tick.
    const running = <T,>(read: () => T | Promise<T>) =>
      expect.poll(async () => {
        await live.clock.runFor(50);
        return read();
      });
    gate.held.length = 0;
    gate.hold(true);
    // The first tick refreshes the list, then holds on its support across two more tick opportunities.
    await live.clock.runFor(10_000);
    await running(() => gate.held.length).toBeGreaterThan(0);
    const first = gate.held.length;
    await live.clock.runFor(25_000);
    expect([refreshes.length, gate.held.length]).toEqual([1, first]);
    // A reread of the population the board shows marks nothing as updating, so Live never flickers.
    expect(await live.locator('[aria-busy="true"]').count()).toBe(0);
    // A failed support read releases the next refresh, and is shown as failed.
    for (const answer of gate.held) answer.fail();
    await running(() => live.locator('[data-state="error"]').count()).toBeGreaterThan(0);
    await live.clock.runFor(10_000);
    await running(() => gate.held.length).toBe(2 * first);
    expect(refreshes).toHaveLength(2);
    // So does a successful one.
    gate.hold(false);
    for (const answer of gate.held.slice(first)) answer.release();
    await running(() => live.locator('[data-state="error"]').count()).toBe(0);
    await live.clock.runFor(10_000);
    await running(() => refreshes.length).toBe(3);
    // Pausing stops the ticks; the pause itself is the one more list read.
    await live.locator('button.live').click();
    await expect.poll(() => new URL(live.url()).searchParams.get('live')).toBeNull();
    const paused = refreshes.length;
    await live.clock.runFor(60_000);
    expect(refreshes.length).toBe(paused);
    // Nothing was stopped: the held refreshes' support ended as the gate ended it.
    expect(await Promise.all(gate.held.map((answer) => answer.ended))).toEqual([...Array(first).fill('failed'), ...Array(first).fill('finished')]);
    // Resumed, then left: no tick of the page that went.
    await live.locator('button.live').click();
    await expect.poll(() => new URL(live.url()).searchParams.get('live')).toBe('1');
    await live.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: board === 'observe' ? 'Verify' : 'Observe' }).click();
    await live.waitForURL((url) => !url.pathname.endsWith(`/${board}`));
    const left = refreshes.length;
    await live.clock.runFor(60_000);
    // Three ticks, the pause and the resume: five list reads, then none.
    expect([left, refreshes.length]).toEqual([5, 5]);
    return { refreshes: refreshes.length, held: gate.held.length };
  } finally {
    await context.close();
  }
}

test('Observe reads support once per population, stops it when superseded or left, and Live waits for it', async ({ server, ui }) => {
  const slug = 'ui-lifecycle';
  const tenant = server.seedTenant(slug);
  const key = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-lifecycle-admin');
  await seedSignals(server, key, { trace: TRACE, service: 'ui-agent' });
  // Fifty-two more root spans, so the traces list has an older page.
  const steps = Array.from({ length: 52 }, (_, n) => String(n).padStart(2, '0'));
  await exportOtlp(server, key, '/v1/traces', {
    resourceSpans: [
      {
        resource: { attributes: [{ key: 'service.name', value: { stringValue: 'ui-worker' } }] },
        scopeSpans: [
          {
            scope: { name: 'wyrd-ui-lifecycle' },
            spans: steps.map((n) => ({
              traceId: `${'e'.repeat(30)}${n}`,
              spanId: `${'f'.repeat(14)}${n}`,
              name: `step-${n}`,
              kind: 1,
              startTimeUnixNano: nanos(`2026-10-19T06:${n}:00Z`),
              endTimeUnixNano: nanos(`2026-10-19T06:${n}:00Z`, 5_000_000n),
              status: { code: 1 }
            }))
          }
        ]
      }
    ]
  });
  server.flushBifrost();
  const gate = await supportGate(ui.serverUrl);
  const bff = await startBff(gate.url);
  try {
    const page = await signIn(ui.browser, bff.url, slug, key);
    await page.setViewportSize(LIFECYCLE_VIEWPORT);
    const reads: string[] = [];
    page.on('request', (request) => new URL(request.url()).pathname.endsWith('/support') && reads.push(new URL(request.url()).pathname));
    const query = () => Object.fromEntries(new URL(page.url()).searchParams);
    const list = page.locator('[data-panel="list"]');
    const rows = list.locator('tbody tr');
    const facets = page.locator('[data-panel="facets"]');
    const overview = page.locator('[data-panel="overview"]');
    const observe = `${bff.url}/t/${slug}/observe?from=${RANGE.from}&to=${RANGE.to}`;
    const ended = (answers: readonly HeldAnswer[]) => Promise.all(answers.map((answer) => answer.ended));

    // The first HTML carries the list and streams the overview after it; no facet is read until it is opened.
    // Sign-in lands on Home, whose own grouped reads are not Observe's.
    const landed = gate.supporting();
    await page.goto(observe);
    await expect.poll(() => overview.getByRole('region').count(), { timeout: 30_000 }).toBe(3);
    expect([await rows.count(), reads, gate.supporting() - landed]).toEqual([50, [], 5]);
    await facets.getByRole('button', { name: '+ Service' }).click();
    await expect.poll(() => facets.textContent()).toContain('ui-worker');
    // Each population reads three charts and two totals, plus one read for the opened facet.
    const population = gate.supporting() - landed;
    expect(population).toBe(6);
    const counts = await facets.textContent();

    // Paging, sorting and shown columns read only the list: no support read, and the facets and overview stay as they were.
    await list.getByRole('navigation', { name: 'Pages' }).getByRole('button', { name: /Older/ }).click();
    await expect.poll(query).toHaveProperty('after');
    await expect.poll(() => rows.count()).toBe(3);
    await list.locator('th button.sort').first().click();
    await expect.poll(query).toHaveProperty('sort');
    await page.locator('.listbar summary', { hasText: 'Columns' }).click();
    await page.locator('.listbar label input:checked').last().uncheck();
    await expect.poll(query).toHaveProperty('columns');
    await expect.poll(() => rows.count()).toBe(50);
    expect([reads, gate.supporting(), await facets.textContent(), await overview.getByRole('region').count()]).toEqual([[], landed + population, counts, 3]);

    // A range change is another population: its list is shown at once and its support is read once, after the list.
    gate.hold(true);
    await page.getByRole('button', { name: 'Zoom in' }).click();
    await expect.poll(() => gate.held.length).toBe(population);
    await expect.poll(() => rows.count()).toBeGreaterThan(0);
    expect(reads).toHaveLength(1);
    // Meanwhile the old facets and overview stay, each marked as updating, and the list stays usable.
    const pending = (section: typeof facets) => section.locator('[aria-busy="true"]', { has: page.getByRole('status', { name: 'Updating' }) });
    await expect.poll(() => Promise.all([pending(facets).count(), pending(overview).count()])).toEqual([1, 1]);
    // The list bar's counts are the old population's too, so they are marked as well.
    expect(await page.locator('.listbar .counts').getAttribute('aria-busy')).toBe('true');
    await expect.poll(() => list.locator('th button.sort').first().isEnabled()).toBe(true);
    await captureLifecycle(page, 'observe-updating');
    // A newer range supersedes it: its upstream queries are closed unread, and the newer ones are read.
    await page.getByRole('button', { name: 'Zoom in' }).click();
    await expect.poll(() => gate.held.length).toBe(2 * population);
    expect(await ended(gate.held.slice(0, population))).toEqual(Array(population).fill('abandoned'));
    expect(reads).toHaveLength(2);
    const zoomed = page.url();
    // Leaving while it is read closes its upstream queries too.
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Verify' }).click();
    await page.waitForURL(`${bff.url}/t/${slug}/verify`);
    expect(await ended(gate.held.slice(population, 2 * population))).toEqual(Array(population).fill('abandoned'));

    // Back to that range: nothing settled for it, so its list is shown with its support explicitly loading, until it settles.
    await page.goBack();
    await page.waitForURL(zoomed);
    await expect.poll(() => gate.held.length).toBeGreaterThanOrEqual(3 * population);
    await expect.poll(() => rows.count()).toBeGreaterThan(0);
    await expect.poll(() => facets.getByText('Counting…').count()).toBe(1);
    await expect.poll(() => overview.locator('[data-state="loading"]', { hasText: 'Reading the overview' }).count()).toBe(1);
    await captureLifecycle(page, 'observe-loading');
    gate.hold(false);
    for (const answer of gate.held) answer.release();
    await expect.poll(() => facets.textContent()).toContain('ui-worker');
    await expect.poll(() => page.locator('[aria-busy="true"]').count()).toBe(0);
    expect([await facets.textContent(), await overview.getByRole('region').count()]).not.toEqual([counts, 0]);
    await captureLifecycle(page, 'observe-settled');

    // A failed support read says so beside the list it did not remove, and shows no counts at all rather than zeros.
    gate.held.length = 0;
    gate.hold(true);
    await page.getByRole('button', { name: 'Zoom out' }).click();
    await expect.poll(() => gate.held.length).toBe(population);
    for (const answer of gate.held) answer.fail();
    gate.hold(false);
    // The opened facet says its own read failed, beside the list.
    await expect.poll(() => facets.getByText(/\(WYRD_\w+\)$/).count()).toBe(1);
    // Each overview chart says its read failed, with no count in its place.
    expect([await rows.count() > 0, await facets.getByRole('button', { name: /ui-worker/ }).count(), await overview.locator('[data-state="error"]').count()]).toEqual([true, 0, 3]);
    expect(await overview.textContent()).not.toMatch(/\d+ traces?|% of traces|p95 \d/);
    await captureLifecycle(page, 'observe-support-error');

    // Support still waiting for the server's answer is stopped too: superseded, then left, each request is closed before any head.
    gate.held.length = 0;
    gate.hold('head');
    await page.getByRole('button', { name: 'Zoom in' }).click();
    await expect.poll(() => gate.held.length).toBe(population);
    await expect.poll(() => rows.count()).toBeGreaterThan(0);
    await page.getByRole('button', { name: 'Zoom in' }).click();
    await expect.poll(() => gate.held.length).toBe(2 * population);
    await expect.poll(() => Promise.all(gate.held.slice(0, population).map(outcome))).toEqual(Array(population).fill('abandoned'));
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Verify' }).click();
    await page.waitForURL(`${bff.url}/t/${slug}/verify`);
    await expect.poll(() => Promise.all(gate.held.slice(population, 2 * population).map(outcome))).toEqual(Array(population).fill('abandoned'));
    gate.hold(false);
    for (const answer of gate.held) answer.release();

    // Live waits for its support before its next refresh, and stops when paused or left.
    await liveWaitsForSupport(ui.browser, page, gate, `${observe}&live=1`, 'observe');

    // Back restores the filter, range, open span and scroll position, at the page's height, while support is read again.
    await page.goto(observe);
    await facets.getByRole('button', { name: '+ Service' }).click({ timeout: 30_000 });
    await facets.getByRole('button', { name: /ui-worker/ }).click({ timeout: 30_000 });
    await expect.poll(query).toHaveProperty('where');
    await expect.poll(() => rows.count()).toBe(50);
    await page.setViewportSize({ width: LIFECYCLE_VIEWPORT.width, height: 600 });
    await rows.last().scrollIntoViewIfNeeded();
    const left = { url: page.url(), scroll: await page.evaluate(() => window.scrollY), height: await page.evaluate(() => document.documentElement.scrollHeight) };
    expect(left.scroll).toBeGreaterThan(0);
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Verify' }).click();
    await page.waitForURL(/\/verify/);
    await expect.poll(() => page.locator('[data-state="loading"]').count()).toBe(0);
    gate.held.length = 0;
    gate.hold(true);
    await page.goBack();
    await page.waitForURL(left.url);
    await expect.poll(() => gate.held.length).toBe(population);
    await expect.poll(() => page.evaluate(() => window.scrollY)).toBe(left.scroll);
    expect(await page.evaluate(() => document.documentElement.scrollHeight)).toBeGreaterThanOrEqual(left.height);
    await captureLifecycle(page, 'observe-back');
    gate.hold(false);
    for (const answer of gate.held) answer.release();
    // The facet opened before leaving is open again and reread.
    await expect.poll(() => facets.getByRole('button', { name: /ui-worker/ }).count()).toBe(1);

    // By keyboard alone, from Tab and Enter: the list pages, a facet opens, its value filters, and a row opens its trace.
    await page.goto(observe);
    await expect.poll(() => rows.count(), { timeout: 30_000 }).toBe(50);
    expect(await tabsTo(page, list.getByRole('navigation', { name: 'Pages' }).getByRole('button', { name: /Older/ }), 200)).toBe(true);
    await page.keyboard.press('Enter');
    await expect.poll(query).toHaveProperty('after');
    expect(await tabsTo(page, facets.getByRole('button', { name: '+ Service' }), 200)).toBe(true);
    await page.keyboard.press('Enter');
    const worker = facets.getByRole('button', { name: /ui-worker/ });
    await expect.poll(() => worker.count(), { timeout: 30_000 }).toBe(1);
    expect(await tabsTo(page, worker, 200)).toBe(true);
    await page.keyboard.press('Enter');
    await expect.poll(query).toHaveProperty('where');
    await expect.poll(() => rows.count()).toBe(50);
    expect(await tabsTo(page, rows.first(), 200)).toBe(true);
    await page.keyboard.press('Enter');
    await expect.poll(query).toHaveProperty('trace');
  } finally {
    gate.hold(false);
    for (const answer of gate.held) answer.release();
    bff.stop();
    gate.stop();
  }
});

test('local signup and personal settings', async ({ server, ui }) => {
  const tenantKey = 'ui-local';
  const tenant = server.seedTenant(tenantKey);
  const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-local-admin');
  const code = await invitation(ui.serverUrl, adminKey, 'editor');
  const login = `${ui.base}/t/${tenantKey}/login`;
  // Longer than 128 UTF-16 units, decomposed: the server counts NFC characters, so the form must not cut it.
  const password = `${'𝒜'.repeat(64)} cafe\u0301 ${crypto.randomUUID().slice(0, 8)}`;

  const context = await ui.browser.newContext();
  const page = await context.newPage();
  const logged: string[] = [];
  page.on('console', (message) => logged.push(message.text()));
  try {
    // A wrong invitation code is refused without creating the account.
    await page.goto(login);
    await page.getByRole('link', { name: 'Sign up with an invitation' }).click();
    await page.getByLabel('Invitation code').fill('A'.repeat(43));
    await page.getByLabel('Username').fill('ui-person');
    await page.getByLabel('Password').fill(password);
    await page.getByRole('button', { name: 'Create account' }).click();
    await expect.poll(() => page.getByRole('alert').count()).toBe(1);
    expect(page.url()).toContain('/signup');

    await page.getByLabel('Invitation code').fill(code);
    await page.getByLabel('Password').fill(password);
    // The keyboard reveals and conceals the password without changing it.
    const field = page.getByLabel('Password');
    await page.getByRole('button', { name: 'Show password' }).focus();
    await page.keyboard.press('Enter');
    expect(await field.getAttribute('type')).toBe('text');
    expect(await field.inputValue()).toBe(password);
    await page.keyboard.press('Space');
    expect(await field.getAttribute('type')).toBe('password');
    expect(await field.inputValue()).toBe(password);
    await page.getByRole('button', { name: 'Create account' }).click();
    await page.waitForURL(`${ui.base}/t/${tenantKey}`);
    expect(page.url()).not.toContain(code);

    // The sidebar names the person by username, and the name block leads to their own account page, which an editor without SSO administration may open.
    expect(await page.locator('.me .who b').textContent()).toBe('ui-person');
    await page.locator('.me .who').click();
    const account = `${ui.base}/t/${tenantKey}/settings/account`;
    await page.waitForURL(account);
    await expect.poll(() => page.getByTestId('profile').textContent()).toContain('ui-person');
    expect(await page.getByTestId('profile').textContent()).toContain('Password');
    await expect.poll(() => page.getByText('No keys yet').count()).toBe(1);
    expect(await page.getByLabel('Expires after (days)').inputValue()).toBe('30');
    expect(await page.locator('input[name=permission]:checked').count()).toBe(0);

    // A key with no permissions chosen is refused; one with a ceiling is shown once.
    await page.getByLabel('Name').fill('laptop');
    await page.getByRole('button', { name: 'Create key' }).click();
    await expect.poll(() => page.getByRole('alert').count()).toBe(1);
    await page.getByLabel('Name').fill('laptop');
    await page.locator('input[name=permission][value="cards:read"]').check();
    await page.getByRole('button', { name: 'Create key' }).click();
    const shown = page.locator('[data-secret]');
    await expect.poll(() => shown.count()).toBe(1);
    const secret = (await shown.textContent()) ?? '';
    expect(secret.length).toBeGreaterThan(40);
    expect((await meWith(ui.serverUrl, secret)).permissions).toEqual(['cards:read']);

    await page.getByRole('button', { name: 'Dismiss' }).click();
    expect(await shown.count()).toBe(0);
    await page.goto(account);
    expect(await page.content()).not.toContain(secret);
    expect(await serverHtml(page, account)).not.toContain(secret);
    const row = page.locator('tbody tr', { hasText: 'laptop' });
    expect(await row.textContent()).toContain('Active');
    expect(await row.textContent()).toContain('cards:read');

    // Revoke reports success and the key stops working.
    await row.getByRole('button', { name: 'Revoke laptop' }).click();
    await expect.poll(() => page.getByText('Key revoked.').count()).toBe(1);
    expect(await page.locator('tbody tr', { hasText: 'laptop' }).textContent()).toContain('Revoked');
    await expect(meWith(ui.serverUrl, secret)).rejects.toMatchObject({ code: 'WYRD_AUTH_401_API_KEY_INVALID' });

    // A password change ends the session; only the new password signs in.
    const next = strongPassword();
    await page.getByLabel('Current password').fill(password);
    await page.getByLabel('New password').fill(next);
    await page.getByRole('button', { name: 'Change password' }).click();
    await page.waitForURL(login);
    expect((await page.request.get(account, { maxRedirects: 0 })).status()).toBe(303);
    await page.getByLabel('Username').fill('ui-person');
    await page.getByLabel('Password').fill(password);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await expect.poll(() => page.getByRole('alert').count()).toBe(1);
    expect(await page.getByLabel('Username').inputValue()).toBe('ui-person');
    expect(await page.getByLabel('Password').inputValue()).toBe('');
    await page.getByLabel('Password').fill(next);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await page.waitForURL(`${ui.base}/t/${tenantKey}`);

    // Another tenant's sign-in does not admit this User.
    const foreign = await (await ui.browser.newContext()).newPage();
    await foreign.goto(`${ui.base}/t/${TENANT}/login`);
    await foreign.getByLabel('Username').fill('ui-person');
    await foreign.getByLabel('Password').fill(next);
    await foreign.getByRole('button', { name: 'Sign in', exact: true }).click();
    await expect.poll(() => foreign.getByRole('alert').count()).toBe(1);
    expect(foreign.url()).toContain('/login');

    // Repeated wrong guesses are throttled: sign-in and password change both say when to try again.
    const guess = strongPassword();
    const guesser = await (await ui.browser.newContext()).newPage();
    await guesser.goto(login);
    const throttled = async (target: Page, submit: () => Promise<void>) => {
      const [response] = await Promise.all([target.waitForResponse((r) => r.request().method() === 'POST'), submit()]);
      return response;
    };
    let refused = await throttled(guesser, async () => {
      await guesser.getByLabel('Username').fill('ui-person');
      await guesser.getByLabel('Password').fill(guess);
      await guesser.getByRole('button', { name: 'Sign in', exact: true }).click();
    });
    for (let attempt = 0; refused.status() !== 429 && attempt < 10; attempt++) {
      refused = await throttled(guesser, async () => {
        await guesser.getByLabel('Password').fill(guess);
        await guesser.getByRole('button', { name: 'Sign in', exact: true }).click();
      });
    }
    expect(refused.status()).toBe(429);
    expect(Number(refused.headers()['retry-after'])).toBeGreaterThan(0);
    await expect.poll(() => guesser.getByRole('alert').textContent()).toMatch(/Try again in \d+ (seconds|minutes?)\./);
    expect(await guesser.content()).not.toContain(guess);
    await page.goto(account);
    const change = await throttled(page, async () => {
      await page.getByLabel('Current password').fill(next);
      await page.getByLabel('New password').fill(strongPassword());
      await page.getByRole('button', { name: 'Change password' }).click();
    });
    expect(change.status()).toBe(429);
    expect(Number(change.headers()['retry-after'])).toBeGreaterThan(0);
    await expect.poll(() => page.getByRole('alert').textContent()).toMatch(/Try again in \d+ (seconds|minutes?)\./);
    expect(await page.content()).not.toContain(next);

    for (const value of [code, password, next, secret, guess]) expect(logged.join('\n')).not.toContain(value);
  } finally {
    await context.close();
  }
});

test('authenticated card browsing and prompt comparison', async ({ ui }) => {
  const cards = await Cards.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey }) });
  const ui_cards = (name: string) => fixture(`cards/ui_cards/${name}`);
  const model = declared(await cards.declareFromPath(fixture('cards/declare_and_pull/support-model.yaml')));
  await cards.declareFromPath(ui_cards('support-reply-1.0.0.yaml'));
  const prompt = declared(await cards.declareFromPath(ui_cards('support-reply-1.1.0.yaml')));
  const agent = declared(await cards.declareFromPath(ui_cards('reply-agent.yaml')));
  // The default tenant's Prompt is never listed here.
  const theirs = declared(await (await Cards.connect()).declareFromPath(fixture('cards/gateway_inference/ask-prompt.yaml')));

  const page = await humanSignIn(ui.browser, ui.base, TENANT, await invitation(ui.serverUrl, ui.adminKey, 'admin'));
  const inventory = `${ui.base}/t/${TENANT}/cards`;
  await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Cards' }).click();
  await page.waitForURL(inventory);
  const rows = page.getByRole('table', { name: 'Card versions' }).locator('.row');
  const mine = rows.filter({ hasText: prompt.name });
  await expect.poll(() => mine.count()).toBe(2);
  expect(await rows.filter({ hasText: agent.name }).count()).toBe(1);
  expect(await page.getByRole('region', { name: 'Cards', exact: true }).textContent()).not.toContain(theirs.name);

  // Kind and name filters live in the URL; Back restores them.
  await page.getByRole('navigation', { name: 'Kind' }).getByRole('button', { name: 'Prompt', exact: true }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('kind')).toBe('Prompt');
  await expect.poll(() => rows.filter({ hasText: agent.name }).count()).toBe(0);
  expect(new Set(await rows.locator('.kind').allTextContents())).toEqual(new Set(['Prompt']));
  await page.getByRole('textbox', { name: /^Filter Cards/ }).fill('reply-agent');
  await page.getByRole('textbox', { name: /^Filter Cards/ }).press('Enter');
  await expect.poll(() => page.getByRole('region', { name: 'Cards', exact: true }).textContent()).toContain('No Cards match');
  await page.goBack();
  await expect.poll(() => mine.count()).toBe(2);
  expect(new URL(page.url()).searchParams.get('q')).toBeNull();
  expect(new URL(page.url()).searchParams.get('kind')).toBe('Prompt');
  // An invalid filter is the server's stable refusal.
  await page.getByRole('textbox', { name: /^Filter Cards/ }).fill('name = = "x"');
  await page.getByRole('textbox', { name: /^Filter Cards/ }).press('Enter');
  await expect.poll(() => page.getByRole('region', { name: 'Cards', exact: true }).textContent()).toContain('WYRD_SPEC_400_VALIDATION');
  await page.goBack();

  // A row opens its exact version; Back returns to the filtered rows.
  // The whole row is the target; it opens that exact version.
  await page.getByRole('link', { name: `Open Prompt/${prompt.name}@1.1.0` }).click();
  await page.waitForURL((url) => url.pathname.endsWith('/cards/detail') && url.searchParams.get('version') === '1.1.0');
  expect(new URL(page.url()).searchParams.get('uid')).toBe(prompt.uid);
  const definition = page.getByRole('region', { name: 'Prompt', exact: true });
  await expect.poll(() => definition.textContent()).toContain('Cite the policy section you rely on.');
  expect(await page.getByRole('region', { name: 'Variables', exact: true }).textContent()).toMatch(/ticket.*tone/);
  expect(await page.getByRole('region', { name: 'Used by', exact: true }).textContent()).toContain(`${agent.name}@1.0.0`);
  // The closed header still says when the server registered this exact version, from the same exact Card read.
  const registered = page.locator('.meta time');
  expect(await registered.locator('xpath=..').textContent()).toMatch(/^registered /);
  expect(Date.now() - Date.parse((await registered.getAttribute('datetime')) ?? '')).toBeLessThan(3_600_000);
  // The overview compares nothing; the Versions tab lists the family highest first, and a comparison starts only once a version is chosen.
  expect(await page.getByRole('region', { name: /^Changes from/ }).count()).toBe(0);
  const sections = page.getByRole('navigation', { name: `${prompt.name} sections` });
  await sections.getByRole('link', { name: /^Versions/ }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('tab')).toBe('versions');
  const versions = page.getByRole('region', { name: 'Versions', exact: true });
  await expect.poll(() => versions.locator('tbody tr td:first-child').allTextContents()).toEqual(['v1.1.0', 'v1.0.0']);
  expect(await page.getByRole('region', { name: /^Changes from/ }).count()).toBe(0);
  await versions.getByRole('link', { name: 'compare with v1.0.0' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('compare')).toBe('1.0.0');
  const changes = page.getByRole('region', { name: /^Changes from/ });
  await expect.poll(() => changes.textContent()).toContain('v1.0.0 → v1.1.0');
  expect(await changes.getByRole('group', { name: 'response_format', exact: true }).locator('[data-line="added"]').textContent()).toContain('+ verdict');
  await sections.getByRole('link', { name: 'Overview' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('tab')).toBeNull();
  // A Prompt records no telemetry: its primary action opens the Agent using it.
  expect(await page.getByRole('button', { name: /Open in Observe/ }).count()).toBe(0);
  expect(await page.getByRole('link', { name: `Open ${agent.name}`, exact: true }).getAttribute('href')).toContain(`name=${agent.name}`);

  // The version chooser opens on demand; choosing another version replaces the whole reference, and that version has no Agent.
  await page.getByRole('link', { name: `Choose another version of ${prompt.name}` }).click();
  const chooser = page.getByRole('navigation', { name: `Versions of ${prompt.name}` });
  await expect.poll(() => chooser.getByRole('link').allTextContents()).toEqual(['v1.1.0', 'v1.0.0']);
  await chooser.getByRole('link', { name: 'v1.0.0' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('version')).toBe('1.0.0');
  expect(new URL(page.url()).searchParams.get('uid')).toBeNull();
  await expect.poll(() => page.getByRole('region', { name: 'Used by', exact: true }).textContent()).toContain('No registered Agent uses this Prompt version.');
  expect(await definition.textContent()).not.toContain('Cite the policy section');

  // Tabs keep the exact reference: YAML, then Files.
  await sections.getByRole('link', { name: 'YAML' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('tab')).toBe('yaml');
  await expect.poll(() => page.getByRole('region', { name: 'YAML', exact: true }).textContent()).toContain('version: "1.0.0"');
  await sections.getByRole('link', { name: 'Files' }).click();
  await expect.poll(() => page.getByRole('region', { name: 'Files', exact: true }).textContent()).toContain('Registration recorded no files for this version.');
  expect(new URL(page.url()).searchParams.get('version')).toBe('1.0.0');

  // The Agent's relationships open the exact Prompt it uses.
  await page.goto(`${ui.base}/t/${TENANT}/cards/detail?kind=Agent&name=${agent.name}&version=1.0.0`);
  // The Agent's own page shows the exact Prompt it runs, so reading it needs no second page.
  await expect.poll(() => page.getByRole('region', { name: `Prompt ${prompt.name}@1.1.0`, exact: true }).textContent()).toContain('Cite the policy section you rely on.');
  const related = page.getByRole('region', { name: 'Relationships', exact: true });
  await related.getByRole('link', { name: `references Prompt/${prompt.name}@1.1.0#${prompt.uid}` }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('uid')).toBe(prompt.uid);
  // A file-carrying Model's overview lists what registration recorded.
  await page.goto(`${ui.base}/t/${TENANT}/cards/detail?kind=Model&name=${model.name}&version=${model.version}`);
  await expect.poll(() => page.getByRole('region', { name: /^Artifacts/ }).textContent()).toContain('support-model.bin');

  // An invalid identity is a validation error, an absent version not found, and another tenant's Card absent; none falls back to latest.
  const detail = `${ui.base}/t/${TENANT}/cards/detail`;
  expect(await serverHtml(page, `${detail}?kind=Prompt&name=${prompt.name}`)).toContain('WYRD_SPEC_400_VALIDATION');
  expect(await serverHtml(page, `${detail}?kind=Prompt&name=${prompt.name}&version=latest`)).toContain('WYRD_SPEC_400_VALIDATION');
  expect(await serverHtml(page, `${detail}?kind=Prompt&name=${prompt.name}&version=9.9.9`)).toContain('WYRD_REGISTRY_404_CARD_NOT_FOUND');
  expect(await serverHtml(page, `${detail}?kind=Prompt&name=${theirs.name}&version=${theirs.version}`)).toContain('WYRD_REGISTRY_404_CARD_NOT_FOUND');

  // A principal holding no role sees the inventory and detail denied with the stable code.
  const viewer = await signIn(ui.browser, ui.base, TENANT, ui.readerKey);
  await viewer.goto(inventory);
  await expect.poll(() => viewer.getByRole('region', { name: 'Cards', exact: true }).textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
  expect(await serverHtml(viewer, `${detail}?kind=Prompt&name=${prompt.name}&version=1.1.0`)).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
});

test('Used by pages a Prompt with 51 Agents: one bounded related read per page and every Agent reachable', async ({ ui }) => {
  const cards = await Cards.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey }) });
  const dir = mkdtempSync(join(tmpdir(), 'wyrd-ui-used-by-'));
  writeFileSync(join(dir, 'paged-prompt.yaml'), ['apiVersion: wyrd/v1', 'kind: Prompt', 'metadata: {name: paged-prompt, version: 1.0.0}', 'spec:', '  provider: openai', '  model: gpt-test', '  messages:', '  - role: user', '    content: Answer the question.', ''].join('\n'));
  await cards.declareFromPath(join(dir, 'paged-prompt.yaml'));
  const agents = Array.from({ length: 51 }, (_, index) => `paged-agent-${String(index).padStart(2, '0')}`);
  for (let first = 0; first < agents.length; first += 20)
    await Promise.all(
      agents.slice(first, first + 20).map((name) => {
        const path = join(dir, `${name}.yaml`);
        writeFileSync(path, ['apiVersion: wyrd/v1', 'kind: Agent', `metadata: {name: ${name}, version: 1.0.0}`, 'spec:', '  prompt: {kind: Prompt, name: paged-prompt, version: 1.0.0}', '  execution_route: {kind: native}', ''].join('\n'));
        return cards.declareFromPath(path);
      })
    );
  const gate = await supportGate(ui.serverUrl);
  const bff = await startBff(gate.url);
  try {
    const page = await signIn(ui.browser, bff.url, TENANT, ui.adminKey);
    const usedBy = page.getByRole('region', { name: 'Used by', exact: true });
    // Used by's own related reads; Relationships pages its inbound Cards apart.
    const related = () =>
      gate.cardReads
        .filter((read) => read.url === '/v1/cards/related')
        .map((read) => JSON.parse(read.body) as { cursor: string | null; card_ref: { name: string }; kinds: string[] })
        .filter((read) => read.kinds.includes('Agent'));
    gate.cardReads.length = 0;
    await page.goto(`${bff.url}/t/${TENANT}/cards/detail?kind=Prompt&name=paged-prompt&version=1.0.0`);
    // The first page is the first 50 Agents in order, read in one related read, with no error row for the 51st.
    await expect.poll(() => usedBy.locator('tbody tr').count()).toBe(50);
    expect(await usedBy.locator('tbody tr').first().textContent()).toContain('paged-agent-00@1.0.0');
    expect(await usedBy.textContent()).not.toContain('WYRD_');
    expect(related()).toEqual([expect.objectContaining({ card_ref: expect.objectContaining({ name: 'paged-prompt' }), cursor: null })]);
    expect(gate.cardReads.filter((read) => read.url === '/v1/cards/lookup')).toEqual([]);
    // The next page continues from the server's cursor: one more related read, holding only the 51st Agent.
    gate.cardReads.length = 0;
    await usedBy.getByRole('link', { name: 'Next page' }).click();
    await expect.poll(() => new URL(page.url()).searchParams.get('related')).toBeTruthy();
    await expect.poll(() => usedBy.locator('tbody tr').count()).toBe(1);
    expect(await usedBy.locator('tbody tr').first().textContent()).toContain('paged-agent-50@1.0.0');
    expect(await usedBy.getByRole('link', { name: 'Next page' }).count()).toBe(0);
    expect(related()).toEqual([expect.objectContaining({ cursor: new URL(page.url()).searchParams.get('related') })]);
    // Back returns to the first page.
    await page.goBack();
    await expect.poll(() => usedBy.locator('tbody tr').count()).toBe(50);
  } finally {
    bff.stop();
    gate.stop();
  }
});

test('a Prompt with 1001 referring Agents pages them in Used by: a bounded root, one related read per page, every Agent reached once and none in Relationships', async ({ ui }) => {
  const client = WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey });
  const cards = await Cards.connect({ client });
  const dir = mkdtempSync(join(tmpdir(), 'wyrd-ui-relationships-'));
  writeFileSync(join(dir, 'wide-prompt.yaml'), ['apiVersion: wyrd/v1', 'kind: Prompt', 'metadata: {name: wide-prompt, version: 1.0.0}', 'spec:', '  provider: openai', '  model: gpt-test', '  messages:', '  - role: user', '    content: Answer the question.', ''].join('\n'));
  await cards.declareFromPath(join(dir, 'wide-prompt.yaml'));
  const agents = Array.from({ length: 1001 }, (_, index) => `wide-agent-${String(index).padStart(4, '0')}`);
  // One declaration has one root, so each Agent is its own declaration, 50 at a time.
  for (let first = 0; first < agents.length; first += 50)
    await Promise.all(
      agents.slice(first, first + 50).map((name) => {
        const path = join(dir, `${name}.yaml`);
        writeFileSync(path, ['apiVersion: wyrd/v1', 'kind: Agent', `metadata: {name: ${name}, version: 1.0.0}`, 'spec:', '  prompt: {kind: Prompt, name: wide-prompt, version: 1.0.0}', '  execution_route: {kind: native}', ''].join('\n'));
        return cards.declareFromPath(path);
      })
    );
  // The Card read answers the Card and its outbound edges alone, however many Agents reference it.
  const token = await client.accessToken();
  const root = await fetch(`${ui.serverUrl}/v1/cards/by-ref?kind=Prompt&name=wide-prompt&version=1.0.0`, { headers: { 'x-wyrd-access-token': `Bearer ${token}` } });
  const body = await root.text();
  const relationships = (JSON.parse(body) as { card: { relationships?: Record<string, unknown> } }).card.relationships ?? {};
  expect(Object.keys(relationships).filter((key) => key.startsWith('inbound'))).toEqual([]);
  expect(body.length).toBeLessThan(4096);

  const gate = await supportGate(ui.serverUrl);
  const bff = await startBff(gate.url);
  try {
    const page = await signIn(ui.browser, bff.url, TENANT, ui.adminKey);
    const list = page.getByRole('region', { name: 'Used by', exact: true });
    const others = page.getByRole('region', { name: 'Relationships', exact: true });
    const shown = () => list.locator('tbody a').allTextContents();
    const related = () => gate.cardReads.filter((read) => read.url === '/v1/cards/related').map((read) => JSON.parse(read.body) as { kinds: string[]; cursor: string | null });
    const inboundPages = () => related().filter((read) => read.kinds.includes('Agent')).map((read) => read.cursor);
    const reached: string[] = [];
    const budgets: number[] = [];
    gate.cardReads.length = 0;
    await page.goto(`${bff.url}/t/${TENANT}/cards/detail?kind=Prompt&name=wide-prompt&version=1.0.0`);
    for (;;) {
      await expect.poll(() => list.locator('tbody a').count()).toBeGreaterThan(0);
      const cursor = new URL(page.url()).searchParams.get('related');
      const rows = await shown();
      // Each page reads the root once, by its exact identity alone, and exactly one inbound related page from the URL's cursor.
      const roots = gate.cardReads.filter((read) => read.url.startsWith('/v1/cards/by-ref?') && new URLSearchParams(read.url.split('?')[1]).get('name') === 'wide-prompt');
      expect(roots.map((read) => read.url)).toEqual(['/v1/cards/by-ref?kind=Prompt&name=wide-prompt&version=1.0.0']);
      expect(inboundPages()).toEqual([cursor]);
      // Relationships reads every other inbound kind, so no Agent is listed twice.
      expect(related().filter((read) => !read.kinds.includes('Agent')).map((read) => read.kinds)).toEqual([expect.not.arrayContaining(['Agent'])]);
      expect(await others.textContent()).not.toContain('wide-agent-');
      budgets.push(gate.cardReads.length);
      reached.push(...rows);
      const next = list.getByRole('link', { name: 'Next page' });
      if ((await next.count()) === 0) break;
      expect(rows).toHaveLength(50);
      gate.cardReads.length = 0;
      await next.click();
      await expect.poll(() => new URL(page.url()).searchParams.get('related')).not.toBe(cursor);
      await expect.poll(async () => (await shown())[0]).not.toBe(rows[0]);
    }
    // 21 pages: 20 full pages and one holding the last Agent; every Agent once, with no row replayed across pages.
    expect(budgets).toHaveLength(21);
    expect(new Set(budgets)).toEqual(new Set([3]));
    expect(reached).toHaveLength(1001);
    expect(new Set(reached)).toEqual(new Set(agents.map((name) => `${name}@1.0.0`)));
    expect(await list.textContent()).not.toContain('WYRD_');
  } finally {
    bff.stop();
    gate.stop();
  }
});

test('an exact Verifier Card page draws its declared graph and where it runs', async ({ ui }) => {
  const cards = await Cards.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey }) });
  // A Service bound to a three-step Verifier, and a second version of a small Verifier.
  const receipt = await cards.declareFromPath(fixture('cards/verifier_building_blocks/policy-desk.yaml'));
  const review = declared(receipt, 'policy-review');
  const promise = fixture('cards/declare_and_pull/no-refund-promise.yaml');
  const older = declared(await cards.declareFromPath(promise));
  const next = join(mkdtempSync(join(tmpdir(), 'wyrd-ui-verifier-')), 'no-refund-promise.yaml');
  writeFileSync(next, readFileSync(promise, 'utf8').replace('version: 1.0.0', 'version: 1.1.0'));
  await cards.declareFromPath(next);

  const page = await humanSignIn(ui.browser, ui.base, TENANT, await invitation(ui.serverUrl, ui.adminKey, 'admin'));
  const detail = `${ui.base}/t/${TENANT}/cards/detail`;
  await page.goto(`${detail}?kind=Verifier&name=${review.name}&version=${review.version}`);
  const graph = page.getByRole('region', { name: 'Graph', exact: true });
  const node = (key: string) => graph.locator(`[data-node="${key}"]`);
  const selected = () => graph.locator('[data-node][aria-pressed="true"]').evaluateAll((nodes) => nodes.map((each) => each.getAttribute('data-node')));

  // The declaration as registered: description, stage headings, every node and dependency.
  await expect.poll(() => graph.locator('[data-node]').count()).toBe(14);
  expect(await page.getByText('A support answer follows its refund policy and was looked up, not guessed.').count()).toBe(1);
  expect(await graph.locator('[data-stage]').allTextContents()).toEqual(['Inputs', 'Steps', 'After all steps']);
  expect(await graph.locator('[data-edge]').count()).toBe(13);
  expect(await node('step:refund-rules').textContent()).toContain('needs policy-text');
  expect(await graph.textContent()).not.toMatch(/passed|failed|running/i);
  // The page itself shows no result; its one link to them opens Verify filtered to this exact Verifier version.
  expect(await page.getByRole('link', { name: 'Results in Verify' }).getAttribute('href')).toMatch(/\/verify\?where=.*verifier_card_uid/);

  // Selecting a step shows its declaration; arrow keys move the selection and focus with it.
  await node('step:refund-rules').click();
  expect(await selected()).toEqual(['step:refund-rules']);
  await expect.poll(() => page.getByRole('region', { name: 'Step refund-rules', exact: true }).textContent()).toContain('timeout_seconds: 5');
  await page.keyboard.press('ArrowRight');
  expect(await selected()).toEqual(['req:follows-policy']);
  expect(await page.evaluate(() => document.activeElement?.getAttribute('data-node'))).toBe('req:follows-policy');
  await expect.poll(() => page.getByRole('region', { name: 'Requirement follows-policy', exact: true }).textContent()).toContain('judged after every step');
  await page.keyboard.press('ArrowLeft');
  expect((await selected())[0]).toMatch(/^(step|req):(refund-rules|limit-found|answer-facts)$/);

  // Nothing is authored: a drag across a node moves no node relative to another, and Delete removes none.
  const gap = async () => ((await node('step:refund-rules').boundingBox())?.x ?? NaN) - ((await node('input:answer').boundingBox())?.x ?? NaN);
  const before = await gap();
  const box = await node('step:refund-rules').boundingBox();
  if (!box) throw new Error('the step has no box');
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width / 2 + 90, box.y + box.height / 2 + 30, { steps: 6 });
  await page.mouse.up();
  await page.keyboard.press('Delete');
  expect(await gap()).toBeCloseTo(before, 0);
  expect(await graph.locator('[data-node]').count()).toBe(14);
  expect(await graph.locator('[data-edge]').count()).toBe(13);

  // Zoom is a view control only.
  const zoom = graph.locator('[data-zoom]');
  await graph.getByRole('button', { name: 'Fit' }).click();
  const fitted = await zoom.textContent();
  await graph.getByRole('button', { name: 'Zoom in' }).click();
  expect(await zoom.textContent()).not.toBe(fitted);
  await graph.getByRole('button', { name: '100%' }).click();
  expect(await zoom.textContent()).toBe('100%');
  await graph.getByRole('button', { name: 'Fit' }).click();
  expect(await zoom.textContent()).toBe(fitted);

  // A phone-width screen keeps every node; the graph pans instead of shrinking below its minimum.
  await page.setViewportSize({ width: 390, height: 800 });
  await page.reload();
  await expect.poll(() => graph.locator('[data-node]').count()).toBe(14);
  expect(await zoom.textContent()).toBe('60%');
  await node('req:follows-policy').focus();
  await page.keyboard.press('Enter');
  expect(await selected()).toEqual(['req:follows-policy']);
  await page.setViewportSize({ width: 1280, height: 720 });

  // Where it runs: the Service's own binding, which opens that exact Service.
  const runs = page.getByRole('region', { name: 'Runs on', exact: true });
  await expect.poll(() => runs.textContent()).toContain('the whole Card · explicit invocation only');
  await page.getByRole('navigation', { name: `${review.name} sections` }).getByRole('link', { name: 'YAML' }).click();
  await expect.poll(() => page.getByRole('region', { name: 'YAML', exact: true }).textContent()).toContain('kind: Verifier');
  await page.getByRole('navigation', { name: `${review.name} sections` }).getByRole('link', { name: 'Graph' }).click();
  await runs.getByRole('button', { name: 'policy-desk@1.0.0' }).click();
  await page.waitForURL((url) => url.searchParams.get('kind') === 'Service' && url.searchParams.get('name') === 'policy-desk');

  // An older version draws its own graph and changes nothing; the chooser lists the family highest first, and choosing the newest is exact.
  await page.goto(`${detail}?kind=Verifier&name=${older.name}&version=1.0.0`);
  await expect.poll(() => graph.locator('[data-node]').count()).toBe(2);
  expect(await runs.textContent()).toContain('No binding runs this exact version.');
  expect(await page.getByText(/You are viewing/).count()).toBe(0);
  await page.getByRole('link', { name: `Choose another version of ${older.name}` }).click();
  const chooser = page.getByRole('navigation', { name: `Versions of ${older.name}` });
  await expect.poll(() => chooser.getByRole('link').allTextContents()).toEqual(['v1.1.0', 'v1.0.0']);
  await chooser.getByRole('link', { name: 'v1.1.0' }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get('version')).toBe('1.1.0');
  expect(new URL(page.url()).searchParams.get('chooser')).toBeNull();

  // A missing version is not found and never another version; a principal holding no role is denied.
  expect(await serverHtml(page, `${detail}?kind=Verifier&name=${review.name}&version=9.9.9`)).toContain('WYRD_REGISTRY_404_CARD_NOT_FOUND');
  const viewer = await signIn(ui.browser, ui.base, TENANT, ui.readerKey);
  expect(await serverHtml(viewer, `${detail}?kind=Verifier&name=${review.name}&version=${review.version}`)).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
});

test('an exact execution page keeps its selection through refresh, downloads a retained file and cancels once', async ({ server, ui }) => {
  // The fixture tenant's unfinished execution: four retained outputs, no result.
  const tenant = 'test-tenant-1';
  const { executionId } = server.holdPublications('ui-page-held');
  server.flushBifrost();
  const at = (base: string) => `${ui.base}/t/${base}/verify/executions/${executionId}`;
  const page = await signIn(ui.browser, ui.base, tenant, server.apiKey);
  const status = () => page.locator('[data-execution-status]').getAttribute('data-execution-status');
  const query = () => Object.fromEntries(new URL(page.url()).searchParams);
  const capture = (name: string) => captureExecution(page, name);

  await page.goto(at(tenant));
  await expect.poll(status).toBe('running');
  const graph = page.getByRole('region', { name: 'Graph', exact: true });
  await expect.poll(() => graph.locator('[data-node]').count()).toBe(2);
  // Unfinished: recorded state only, and no verdict anywhere on the page.
  expect(await page.locator('[data-verdict]').getAttribute('data-verdict')).toBe('');
  expect(await page.locator('main').textContent()).not.toMatch(/\b(passed|failed)\b/);
  await capture('running');

  // Every retained output, then one exact intermediate publication of one producer attempt; the URL holds the selection.
  await page.getByRole('button', { name: 'All retained outputs', exact: true }).click();
  await expect.poll(query).toEqual({ node: 'outputs' });
  const outputs = page.getByRole('region', { name: 'Retained outputs', exact: true });
  await expect.poll(() => outputs.locator('tbody tr').count()).toBe(4);
  // The page lists the same recorded identities the shared loader reads: status, and each output with its producer.
  const loaded = await loadExecution({ executionId, node: 'outputs' }, { executor: nodeExecutor(WyrdClient.connect()) });
  if (loaded.result.state !== 'populated' || loaded.result.data.publications?.state !== 'populated') throw new Error('the execution and its outputs load');
  expect(await status()).toBe(loaded.result.data.status.status);
  expect(await outputs.locator('tbody tr').evaluateAll((rows) => rows.map((row) => [...row.querySelectorAll('td')].slice(0, 2).map((cell) => cell.textContent?.trim())))).toEqual(
    loaded.result.data.publications.data.items.map((each) => [each.name, each.producer.step_id])
  );
  await outputs.getByRole('button', { name: 'tree', exact: true }).click();
  const selection = { node: 'step:draft', attempt: '1', output: 'tree' };
  await expect.poll(query).toEqual(selection);
  const preview = page.locator('[data-preview="tree"]');
  await expect.poll(() => preview.textContent()).toContain('nested/b.md');
  await capture('publication');

  // Refresh rereads recorded state and moves nothing: same zoom, same node positions, same selection.
  await graph.getByRole('button', { name: 'Zoom in' }).click();
  const zoom = await graph.locator('[data-zoom]').textContent();
  const placed = () => graph.locator('[data-node]').evaluateAll((nodes) => nodes.map((node) => JSON.stringify(node.getBoundingClientRect())));
  const before = await placed();
  await page.getByRole('button', { name: 'Refresh' }).click();
  await expect.poll(() => page.getByRole('button', { name: 'Refresh' }).isEnabled()).toBe(true);
  expect([await graph.locator('[data-zoom]').textContent(), await placed(), query()]).toEqual([zoom, before, selection]);
  // A reload and a copied link restore the same producer attempt and output from the URL alone.
  await page.reload();
  await expect.poll(() => preview.textContent()).toContain('nested/b.md');
  expect(query()).toEqual(selection);
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await page.getByRole('button', { name: /Copy link/ }).click();
  await expect.poll(() => page.locator('main').textContent()).toContain('Link copied');
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  expect(copied).toBe(page.url());
  const pasted = await page.context().newPage();
  await pasted.goto(copied);
  await expect.poll(() => pasted.locator('[data-preview="tree"]').textContent()).toContain('nested/b.md');
  expect(await pasted.locator('[data-producer]').getAttribute('data-producer')).toBe('attempt 1');
  await pasted.close();

  // A slow answer for an older selection never replaces a newer one: the older read is held until the newer is shown.
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  let late = 0;
  let delivered = () => {};
  const answered = new Promise<void>((resolve) => (delivered = resolve));
  const older = (url: URL) => url.pathname.endsWith('__data.json') && url.searchParams.get('node') === 'outputs';
  await page.route(older, async (route) => {
    late += 1;
    const response = await route.fetch();
    await held;
    // A navigation the page already replaced may have dropped this request; either way the older answer is finished.
    await route.fulfill({ response }).catch(() => {});
    delivered();
  });
  await page.getByRole('button', { name: 'All retained outputs', exact: true }).click();
  await expect.poll(() => late).toBe(1);
  const newer = graph.locator('[data-node="req:drift"]');
  await newer.click();
  await expect.poll(query).toEqual({ node: 'req:drift' });
  await expect.poll(() => newer.getAttribute('aria-pressed')).toBe('true');
  release();
  await answered;
  await page.evaluate(() => new Promise(requestAnimationFrame));
  expect([query(), await newer.getAttribute('aria-pressed')]).toEqual([{ node: 'req:drift' }, 'true']);
  expect(await page.getByRole('region', { name: 'Retained outputs', exact: true }).count()).toBe(0);
  await page.unroute(older);
  await page.goto(`${at(tenant)}?${new URLSearchParams(selection)}`);
  await expect.poll(() => preview.textContent()).toContain('nested/b.md');

  // A retained file leaves through the host as a download; the page stays where it is.
  const [download] = await Promise.all([page.waitForEvent('download'), preview.locator('tr', { hasText: 'nested/b.md' }).getByRole('button', { name: 'Download' }).click()]);
  expect([download.suggestedFilename(), readFileSync(await download.path(), 'utf8')]).toEqual(['b.md', 'beta']);
  expect(query()).toEqual(selection);

  // A retained text file previews as inert text beside its manifest.
  await page.getByRole('button', { name: 'Preview' }).first().click();
  await expect.poll(query).toEqual({ ...selection, output: 'report' });
  await expect.poll(() => page.locator('[data-preview="report"] [data-text] pre').textContent()).toBe('# Report\n');
  expect(await page.locator('[data-preview="report"] h1').count()).toBe(0);
  await capture('text');
  await page.getByRole('button', { name: 'Preview' }).nth(1).click();
  await expect.poll(query).toEqual(selection);

  // Completed details are not available before a result, and say so.
  await page.getByRole('button', { name: 'Load completed details' }).click();
  await expect.poll(query).toEqual({ ...selection, details: '1' });
  await expect.poll(() => page.locator('[data-part="Completed details"]').textContent()).toContain('Details are recorded when the execution completes');

  // Back returns to the earlier selection with its preview, and Forward to the later one.
  await page.goBack();
  await expect.poll(query).toEqual(selection);
  await expect.poll(() => page.locator('[data-preview="tree"]').count()).toBe(1);
  await page.goForward();
  await expect.poll(query).toEqual({ ...selection, details: '1' });

  // Another tenant's session finds no such execution; a viewer's cancel is refused and nothing changes.
  const other = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  expect(await serverHtml(other, at(TENANT))).toContain('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND');
  const viewer = await signIn(ui.browser, ui.base, tenant, server.bootstrapService(['viewer'], 'ui-page-viewer'));
  await viewer.goto(at(tenant));
  await viewer.getByRole('button', { name: 'Cancel execution' }).click();
  await expect.poll(() => viewer.locator('main').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
  expect(await viewer.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('running');

  // Cancel: one request, then the recorded status; the selection and the retained outputs stay.
  const cancels: string[] = [];
  page.on('request', (request) => request.url().endsWith('/cancel') && cancels.push(request.method()));
  await page.getByRole('button', { name: 'Cancel execution' }).dblclick();
  await expect.poll(status).toBe('cancelled');
  await expect.poll(() => page.locator('main').textContent()).toContain('Recorded status: cancelled');
  expect(cancels).toEqual(['POST']);
  expect(query()).toEqual({ ...selection, details: '1' });
  await expect.poll(() => preview.textContent()).toContain('nested/b.md');
  await capture('cancelled');

  // Reopened after settlement, on a phone-width screen: cancelled, no verdict, the same outputs.
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto(`${at(tenant)}?node=outputs`);
  await expect.poll(status).toBe('cancelled');
  expect(await outputs.locator('tbody tr').count()).toBe(4);
  expect(await page.locator('[data-verdict]').textContent()).toContain('no recorded verdict');
  expect(await page.getByRole('button', { name: 'Cancel execution' }).count()).toBe(0);
  await capture('settled');
  await page.setViewportSize({ width: 1280, height: 720 });

  // An execution that does not exist is a stable problem, never an empty page.
  expect(await serverHtml(page, `${ui.base}/t/${tenant}/verify/executions/0192f0a0-0000-7000-8000-000000000000`)).toContain('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND');
});

/** The repository root, where `mise run dev:full` runs. */
const REPO = resolve(import.meta.dirname, '../../../../../..');

/** Whether anything still answers HTTP on this loopback port. */
async function answers(port: number): Promise<boolean> {
  return fetch(`http://127.0.0.1:${port}/`, { signal: AbortSignal.timeout(2_000) }).then(
    () => true,
    () => false
  );
}

/** The `Traces` total the overview shows, or NaN while it loads. */
async function traceTotal(page: Page): Promise<number> {
  // The count is a headline's own detail, marked "≈" as an estimate; the panel's whole text runs the headline value into it.
  const details = await page.locator('[data-panel="overview"] .detail').allTextContents();
  const count = details.map((text) => /^≈?(\d[\d,]*) traces?$/.exec(text)?.[1]).find(Boolean);
  return Number(count?.replaceAll(',', '') ?? NaN);
}

/** Draw an execution page in both themes and, when a capture directory is set, keep a full-page screenshot of each. */
async function captureExecution(page: Page, name: string) {
  for (const mode of ['light', 'dark'] as const) {
    await page.evaluate((next) => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = next), mode);
    if (process.env.WYRD_UI_CAPTURE_DIR) await page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `execution-${name}-${mode}-${page.viewportSize()?.width}.png`), fullPage: true });
  }
}

/** How many requests the judging provider has received in this file. */
let judgeRequests = 0;
/** A fresh server that runs Verifiers, with the assistant Service registered. */
const judged = assistantTest({ perTest: true, judge: () => ((judgeRequests += 1), judgeReply(AGREES)) });

judged('a completed execution page shows the recorded judgment, loads details only when asked, and stays completed', async ({ server, state }) => {
  // A real Run verification that fails its assertion.
  const submitted = await state.run('agent').observe.submit('answer-check', { answer: 'no' });
  if (submitted.kind !== 'queued') throw new Error('answer-check queues an execution');
  await submitted.execution.wait({ timeoutMs: 60_000 });
  server.flushBifrost();
  const executionId = submitted.execution.id;
  const tenant = 'test-tenant-1';
  const judgedBefore = judgeRequests;
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await signIn(browser, bff.url, tenant, server.apiKey);
    const url = `${bff.url}/t/${tenant}/verify/executions/${executionId}`;
    const query = () => Object.fromEntries(new URL(page.url()).searchParams);
    await page.goto(url);

    // Lifecycle and verdict are separate facts, and a settled execution offers no cancel.
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('completed');
    expect(await page.locator('[data-verdict]').getAttribute('data-verdict')).toBe('failed');
    expect(await page.getByRole('button', { name: 'Cancel execution' }).count()).toBe(0);

    // The page shows the identities and judgment the shared loader reads for the same execution.
    const loaded = await loadExecution({ executionId }, { executor: nodeExecutor(WyrdClient.connect()) });
    if (loaded.result.state !== 'populated' || loaded.result.data.definition.state !== 'populated') throw new Error('the execution and its Verifier load');
    const { status, definition } = loaded.result.data;
    const judgment = status.result?.outcome.requirements.find((each) => each.id === 'says-yes');
    expect(loaded.input.node).toBe('req:says-yes');
    const main = page.locator('main');
    expect(await main.textContent()).toContain(executionId);
    expect(await main.textContent()).toContain(`${definition.data.ref.name}@${definition.data.ref.version}`);
    const requirement = page.getByRole('region', { name: 'Requirement says-yes', exact: true });
    expect(await requirement.locator('[data-outcome]').getAttribute('data-outcome')).toBe(judgment?.outcome);
    expect(await requirement.textContent()).toContain(judgment?.reason);

    // Completed details are read only when asked for; the compact judgment was readable before them.
    expect(await page.locator('[data-details]').count()).toBe(0);
    // While the details read is slow, the compact judgment and the graph stay readable and no details are drawn.
    let release = () => {};
    const slow = new Promise<void>((resolve) => (release = resolve));
    let waiting = 0;
    const details = (target: URL) => target.pathname.endsWith('__data.json') && target.searchParams.get('details') === '1';
    await page.route(details, async (route) => {
      waiting += 1;
      await slow;
      await route.continue();
    });
    await page.getByRole('button', { name: 'Load completed details' }).click();
    await expect.poll(() => waiting).toBe(1);
    expect(await page.locator('[data-details]').count()).toBe(0);
    expect(await requirement.locator('[data-outcome]').getAttribute('data-outcome')).toBe(judgment?.outcome);
    expect(await requirement.textContent()).toContain(judgment?.reason);
    expect(await page.getByRole('region', { name: 'Graph', exact: true }).locator('[data-node]').count()).toBeGreaterThan(0);
    release();
    await expect.poll(query).toMatchObject({ details: '1' });
    await expect.poll(() => page.locator('[data-details]').count()).toBeGreaterThan(0);
    await page.unroute(details);
    expect(await requirement.locator('[data-outcome]').getAttribute('data-outcome')).toBe('failed');

    // A cancel that arrives after completion changes nothing: the terminal state and its judgment stand on reopen.
    const late = await page.request.post(`${url}/cancel`, { headers: { origin: bff.url } });
    expect(await late.json()).toEqual({ execution_id: executionId, status: 'completed' });
    await page.goto(url);
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('completed');
    expect(await page.locator('[data-verdict]').getAttribute('data-verdict')).toBe('failed');

    // Inspecting created no work: the tenant still holds exactly the one execution it submitted.
    server.flushBifrost();
    const [executions] = await nodeExecutor(WyrdClient.connect()).run([{ op: 'bifrost.query', sql: 'SELECT DISTINCT execution_id FROM bifrost.verification.execution_inputs', params: [], max_rows: 10 }]);
    expect(executions).toMatchObject({ ok: true, value: { rows: [[executionId]] } });
    // Nor did it ask a provider anything: the judging provider received no request while the page was inspected.
    expect(judgeRequests).toBe(judgedBefore);
  } finally {
    await browser.close();
    bff.stop();
  }
});

judged('session, drift and cited judgments open as pages: members in recorded order, selection kept on return, declared baseline, and refused context said in place', async ({ server, assistant, state }) => {
  const cards = await Cards.connect();
  const token = await WyrdClient.connect().accessToken();
  /** The one binding of `owner` whose status carries `field`: a schedule or a session end. */
  const bindingWith = async (owner: Exclude<Parameters<Cards['get']>[0], string>, field: string) => {
    for (const id of (await cards.get(owner)).status?.verification?.binding_ids ?? []) {
      const response = await fetch(`${server.baseUrl}/v1/verification/bindings/${id}`, { headers: { 'x-wyrd-access-token': `Bearer ${token}` } });
      if (((await response.json()) as Record<string, unknown>)[field]) return id;
    }
    throw new Error(`${owner.name} has no binding with ${field}`);
  };
  // A judged answer that cites its input.
  const submitted = await state.run('agent').observe.submit('answer-judged', { answer: 'yes' });
  if (submitted.kind !== 'queued') throw new Error('answer-judged queues an execution');
  await submitted.execution.wait({ timeoutMs: 60_000 });
  // A scheduled drift window far from its fitted baseline.
  const latency = (await cards.get({ kind: 'Verifier', name: 'latency-drift', version: '1.0.0' })).metadata.uid as string;
  server.waitForBaseline(latency, 90_000);
  await state.startBifrost();
  for (let sample = 0; sample < 100; sample += 1) await state.run('model').observe.submit('latency-drift', { latency: 99 });
  await state.shutdown();
  server.flushBifrost();
  const schedule = await bindingWith(assistant.service, 'next_run_at');
  server.makeBindingDue(schedule);
  const drifted = (await scheduledResult(server, schedule, 90_000)).execution_id;
  // A session of three turns, judged together when it ends.
  const support = await cards.declareFromPath(fixture('cards/verify_in_real_time/support.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-page-session-'));
  await cards.pull(support.root, bundle);
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: (await runtimeAccount({ kind: 'Service', name: support.root.name })).key }) });
  await desk.startBifrost();
  for (const turn of [1, 2, 3]) await desk.run('agent').observe.verify('turn-check', { turn, answer: `answer ${turn}` }, { positional: true, group_id: 'ui-page-conversation' });
  await desk.shutdown();
  const session = await groupExecution(server, await bindingWith(declared(support), 'group_end'), 90_000);
  server.flushBifrost();
  const members = session.group?.sources.turns.execution_ids ?? [];
  expect(members).toHaveLength(3);

  const tenant = 'test-tenant-1';
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await signIn(browser, bff.url, tenant, server.apiKey);
    const at = (id: string, search = '') => `${bff.url}/t/${tenant}/verify/executions/${id}${search}`;
    const path = () => new URL(page.url()).pathname + new URL(page.url()).search;

    // Session: the source lists its pinned members in recorded order.
    await page.goto(at(session.execution_id, '?node=input%3Aturns'));
    const listed = page.getByRole('list', { name: 'Members of turns' }).getByRole('button');
    await expect.poll(() => listed.allTextContents()).toEqual(members);
    expect(await page.locator('[data-verdict]').getAttribute('data-verdict')).toBe('passed');
    await captureExecution(page, 'session');
    // Opening a member is its own exact page; Back returns to the session with the same source selected and the same members.
    await listed.nth(1).click();
    await expect.poll(path).toBe(new URL(at(members[1])).pathname);
    await expect.poll(() => page.locator('main').textContent()).toContain(members[1]);
    await page.goBack();
    await expect.poll(path).toBe(new URL(at(session.execution_id)).pathname + '?node=input%3Aturns');
    await expect.poll(() => listed.allTextContents()).toEqual(members);
    expect(await page.locator('[data-node="input:turns"]').getAttribute('aria-pressed')).toBe('true');

    // Drift: the recorded verdict, window and features, with the baseline the exact Verifier declares.
    await page.goto(at(drifted));
    const drift = page.locator('[data-drift]');
    await expect.poll(() => drift.count()).toBe(1);
    expect(await drift.textContent()).toContain('Window');
    expect(await drift.locator('[data-declared]').textContent()).toContain('Declared baseline and condition');
    expect(await page.getByRole('region', { name: 'Drift features' }).locator('tbody tr').first().textContent()).toContain('latency');
    expect(await page.locator('[data-verdict]').getAttribute('data-verdict')).toBe('failed');
    await captureExecution(page, 'drift');
    await page.setViewportSize({ width: 390, height: 800 });
    await captureExecution(page, 'drift');
    await page.setViewportSize({ width: 1280, height: 720 });

    // A cited judgment names the slot and position it cites.
    await page.goto(at(submitted.execution.id, '?node=req%3Aagrees'));
    const agrees = page.getByRole('region', { name: 'Requirement agrees', exact: true });
    await expect.poll(() => agrees.locator('[data-outcome]').getAttribute('data-outcome')).toBe('passed');
    expect(await agrees.locator('li .mono').allTextContents()).toEqual(['answer']);
    await captureExecution(page, 'judged');

    // Execution read covers the judgment with its window and history; the Verifier that declares the baseline is a separate Card and stays refused.
    const narrow = await signIn(browser, bff.url, tenant, server.scopedApiKey('ui_page_narrow', ['executions:read']));
    await narrow.goto(at(drifted));
    await expect.poll(() => narrow.getByRole('region', { name: 'Drift features' }).locator('tbody tr').count()).toBeGreaterThan(0);
    expect(await narrow.locator('[data-drift] [data-part="Window and history"]').count()).toBe(0);
    expect(await narrow.locator('[data-drift] [data-declared]').count()).toBe(0);
    expect(await narrow.locator('main').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    await captureExecution(narrow, 'drift-refused');
  } finally {
    await browser.close();
    bff.stop();
  }
});

judged('the Verify dashboard filters, groups, brushes, pages, opens an execution and returns to the same list', async ({ server, assistant, state }) => {
  const cards = await Cards.connect();
  const submit = async (verifier: string, answer: string) => {
    const submitted = await state.run('agent').observe.submit(verifier, { answer });
    if (submitted.kind !== 'queued') throw new Error(`${verifier} queues an execution`);
    await submitted.execution.wait({ timeoutMs: 60_000 });
    return submitted.execution.id;
  };
  // One failed and one passed Run execution, one still running, and 53 direct turns: three of one conversation, fifty of none.
  const refused = await submit('answer-check', 'no');
  await submit('answer-judged', 'yes');
  const support = await cards.declareFromPath(fixture('cards/verify_in_real_time/support.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-verify-page-'));
  await cards.pull(support.root, bundle);
  const { key } = await runtimeAccount({ kind: 'Service', name: support.root.name });
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await desk.startBifrost();
  for (let turn = 1; turn <= 53; turn += 1)
    await desk.run('agent').observe.verify('turn-check', { turn, answer: `answer ${turn}` }, { positional: true, ...(turn <= 3 ? { group_id: 'ui-verify-conversation' } : {}) });
  await desk.shutdown();
  // A hosted Verifier, whose step can be held waiting for memory.
  const capacity = await cards.declareFromPath(fixture('cards/verification_capacity/capacity-desk.yaml'));
  const capacityBundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-verify-capacity-'));
  await cards.pull(capacity.root, capacityBundle);
  const capacityRoot = declared(capacity);
  const counter = WyrdState.fromPath(capacityBundle, { client: WyrdClient.connect({ credential: (await runtimeAccount({ kind: 'Service', name: capacityRoot.name })).key, workloadUid: capacityRoot.uid }) });
  await counter.startBifrost();
  // The ended conversation is judged once as its own group execution: 56 accepted executions so far.
  await vi.waitFor(
    async () => {
      server.flushBifrost();
      const [read] = await nodeExecutor(WyrdClient.connect()).run([{ op: 'bifrost.query', sql: 'SELECT count(DISTINCT execution_id) FROM bifrost.verification.execution_inputs', params: [], max_rows: 1 }]);
      expect(read.ok && Number(read.value.rows[0][0])).toBe(56);
    },
    { timeout: 90_000, interval: 1_000 }
  );

  // 201 Verifiers no execution names, sorted by name ahead of the judged ones: a first page of 200 Verifiers by name would hold none of the shown ones.
  const unrelatedDir = mkdtempSync(join(tmpdir(), 'wyrd-ui-verify-unrelated-'));
  const unrelated = new Set<string>();
  for (let first = 1; first <= 201; first += 20) {
    const batch = Array.from({ length: Math.min(20, 202 - first) }, (_, offset) => first + offset);
    const receipts = await Promise.all(
      batch.map((index) => {
        const path = join(unrelatedDir, `unrelated-${index}.yaml`);
        writeFileSync(
          path,
          ['apiVersion: wyrd/v1', 'kind: Verifier', `metadata: {name: aaa-unrelated-${String(index).padStart(3, '0')}, version: 1.0.0}`, 'spec:', '  inputs: {answer: {type: json}}', '  requirements:', '    - id: says-yes', '      statement: The answer is "yes"', '      check: {kind: assert, path: inputs.answer, operator: equals, expected: "yes"}', ''].join('\n')
        );
        return cards.declareFromPath(path);
      })
    );
    for (const receipt of receipts) unrelated.add(declared(receipt).uid);
  }
  expect(unrelated.size).toBe(201);

  const tenant = 'test-tenant-1';
  buildUi();
  // Every server read passes through the support gate, which holds supporting queries only when asked.
  const gate = await supportGate(server.baseUrl);
  const bff = await startBff(gate.url);
  const browser = await chromium.launch();
  let memory: { release(): void } | undefined;
  try {
    const page = await signIn(browser, bff.url, tenant, server.apiKey);
    const list = `${bff.url}/t/${tenant}/verify`;
    const query = () => Object.fromEntries(new URL(page.url()).searchParams);
    const rows = page.locator('[aria-label="executions rows"] tbody tr:not(.group)');
    const rail = page.getByRole('navigation', { name: 'Filter executions' });
    const where = page.getByLabel('WHERE: read-only projection of the active filters');

    // The 57th execution: under contended memory each claim returns it to the queue, so it stays queued or pending with no result.
    memory = server.occupyHostedMemory(64 << 20);
    const claimed = await counter.run('agent').observe.submit('adds-one', { answer: 2 });
    if (claimed.kind !== 'queued') throw new Error('adds-one queues an execution');
    const pending = claimed.execution.id;
    server.flushBifrost();

    // Verify is a destination of the tenant shell; it opens on the newest page of every accepted execution.
    gate.cardReads.length = 0;
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Verify' }).click();
    await page.waitForURL(list);
    await expect.poll(() => rows.count()).toBe(50);
    expect(await where.textContent()).toContain('select facet values to filter');
    // The charts stream in after the list.
    for (const title of ['Executions', 'By Verifier']) await expect.poll(() => page.getByRole('region', { name: title }).locator('svg.plot').count()).toBe(1);
    // Status and Verdict are counted as the page opens; the Verifier facet is counted once opened, and names its Verifiers from their Cards.
    await expect.poll(() => rail.getByRole('heading').allTextContents()).toEqual(['Status', 'Verdict']);
    await expect.poll(() => gate.cardReads.filter((read) => read.url === '/v1/cards/lookup').length).toBe(1);
    await page.getByRole('list', { name: 'More facets' }).getByRole('button', { name: '+ Verifier' }).click();
    await expect.poll(() => rail.getByRole('button', { name: /turn-check@1\.0\.0/ }).count()).toBe(1);
    await expect.poll(() => rail.getByRole('button', { name: /answer-check@/ }).count()).toBe(1);
    // Past 201 unrelated Verifiers, each read names its Verifiers with one lookup of only the UIDs it shows, never a Verifier listing.
    const lookups = gate.cardReads.filter((read) => read.url === '/v1/cards/lookup');
    expect(lookups).toHaveLength(2);
    expect(gate.cardReads.filter((read) => read.method === 'GET' && read.url.startsWith('/v1/cards?'))).toEqual([]);
    const asked = lookups.map((lookup) => (JSON.parse(lookup.body) as { uids: string[] }).uids);
    expect(asked[1]).toContain(assistant.answerCheck.uid);
    for (const uids of asked) expect(new Set(uids).size).toBe(uids.length);
    expect(asked.flat().filter((uid) => unrelated.has(uid))).toEqual([]);
    const unfinished = rail.getByRole('button', { name: /^(queued|pending) 1$/ });
    await expect.poll(() => unfinished.count()).toBe(1);
    await captureExecution(page, 'verify-dashboard');

    // The unfinished execution is found by its recorded status, and its own page shows it unfinished.
    await unfinished.click();
    await expect.poll(() => rows.count()).toBe(1);
    await expect.poll(() => rows.first().textContent()).toContain('none');
    await rows.first().click();
    await page.waitForURL(`${list}/executions/${pending}`);
    expect(['queued', 'pending']).toContain(await page.locator('[data-execution-status]').getAttribute('data-execution-status'));
    await page.goBack();
    await expect.poll(() => rows.count()).toBe(1);
    await page.getByRole('link', { name: 'Clear' }).click();
    await page.waitForURL(list);
    await expect.poll(() => rows.count()).toBe(50);

    // Pages are real cursors: Older reads the next 50 after the last row's order keys, the address holds the cursor, and Newer returns to the first page.
    await expect.poll(() => page.getByText('Showing 50 executions').count()).toBe(1);
    // Verifier names stream in after the rows; read the page once they have.
    await expect.poll(() => rows.getByText('turn-check').count()).toBeGreaterThan(0);
    const firstPage = await rows.locator('td:not(.pin-status)').allTextContents();
    // Paging is reached and pressed from the keyboard.
    expect(await tabsTo(page, page.getByRole('button', { name: 'Older ›' }), 200)).toBe(true);
    await page.keyboard.press('Enter');
    await expect.poll(() => 'after' in query()).toBe(true);
    await expect.poll(() => rows.count()).toBe(7);
    expect(await page.getByRole('button', { name: 'Older ›' }).isDisabled()).toBe(true);
    expect(await tabsTo(page, page.getByRole('button', { name: '‹ Newer' }), 200)).toBe(true);
    await page.keyboard.press('Enter');
    await expect.poll(() => 'before' in query()).toBe(true);
    await expect.poll(() => rows.count()).toBe(50);
    await expect.poll(() => rows.locator('td:not(.pin-status)').allTextContents()).toEqual(firstPage);

    // Open a row and come back: the same rows of the same list, at the same scroll position.
    await page.setViewportSize({ width: 1280, height: 420 });
    await rows.last().scrollIntoViewIfNeeded();
    // The first row by everything but its status, which the runner may still move on while capacity is contended.
    const identity = () => rows.first().locator('td:not(.pin-status)').allTextContents();
    const before = { url: page.url(), first: await identity(), scroll: await page.evaluate(() => window.scrollY) };
    expect(before.scroll).toBeGreaterThan(0);
    await rows.last().click();
    await page.waitForURL(/\/verify\/executions\//);
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('completed');
    await page.goBack();
    await page.waitForURL(before.url);
    await expect.poll(() => rows.count()).toBe(50);
    // Card names stream in after the rows.
    await expect.poll(identity).toEqual(before.first);
    await expect.poll(() => page.evaluate(() => window.scrollY)).toBe(before.scroll);
    await page.setViewportSize({ width: 1280, height: 720 });

    // Status and verdict filters combine; the WHERE box projects them and the list starts from its first rows.
    await rail.getByRole('button', { name: /failed/ }).click();
    await expect.poll(() => rows.count()).toBe(1);
    expect(query()).not.toHaveProperty('before');
    await rail.getByRole('button', { name: /completed/ }).click();
    await expect.poll(async () => (await where.textContent())?.trim()).toBe("verdict = 'failed' AND status = 'completed'");
    await expect.poll(() => rows.count()).toBe(1);
    await expect.poll(() => rows.first().textContent()).toContain('answer-check');
    // The failed execution opens as its exact page; Back restores both filters.
    await rows.first().click();
    await page.waitForURL(`${list}/executions/${refused}`);
    await expect.poll(() => page.locator('[data-verdict]').getAttribute('data-verdict')).toBe('failed');
    await page.goBack();
    await expect.poll(async () => (await where.textContent())?.trim()).toBe("verdict = 'failed' AND status = 'completed'");
    await page.getByRole('link', { name: 'Clear' }).click();
    await page.waitForURL(list);
    await expect.poll(() => rows.count()).toBe(50);

    // The same investigation by keyboard: a facet value filters on Enter, the focused row opens the execution on Enter, and Back returns.
    await rail.getByRole('button', { name: /failed/ }).focus();
    await page.keyboard.press('Enter');
    await expect.poll(async () => (await where.textContent())?.trim()).toBe("verdict = 'failed'");
    await expect.poll(() => rows.count()).toBe(1);
    await rows.first().focus();
    await page.keyboard.press('Enter');
    await page.waitForURL(`${list}/executions/${refused}`);
    await page.goBack();
    await expect.poll(async () => (await where.textContent())?.trim()).toBe("verdict = 'failed'");

    // The executions table fits its own region rather than scrolling sideways inside it.
    const region = page.locator('[aria-label="executions rows"]');
    await expect.poll(() => region.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);

    // On a phone-width screen the page does not scroll sideways: the table keeps readable columns and scrolls inside its labeled region, which the keyboard reaches and scrolls; a facet still filters.
    await page.setViewportSize({ width: 390, height: 844 });
    await expect.poll(() => region.evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(true);
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    expect(Math.min(...(await region.locator('thead th').evaluateAll((heads) => heads.map((head) => head.getBoundingClientRect().width))))).toBeGreaterThanOrEqual(64);
    expect(await tabsTo(page, region)).toBe(true);
    await page.keyboard.press('End');
    await page.keyboard.press('ArrowRight');
    await expect.poll(() => region.evaluate((el) => el.scrollLeft)).toBeGreaterThan(0);
    await rail.getByRole('button', { name: /completed/ }).click();
    await expect.poll(async () => (await where.textContent())?.trim()).toBe("verdict = 'failed' AND status = 'completed'");
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.getByRole('link', { name: 'Clear' }).click();
    await page.waitForURL(list);
    await expect.poll(() => rows.count()).toBe(50);

    // Grouping arranges the same rows under their session; it adds no row and no judgment.
    await page.getByRole('group', { name: 'Group by' }).getByRole('button', { name: 'session' }).click();
    await expect.poll(query).toMatchObject({ group: 'group_id' });
    await expect.poll(() => page.locator('[aria-label="executions rows"] tr.group').count()).toBeGreaterThan(0);
    await expect.poll(() => rows.count()).toBe(50);

    // Either chart brushes the range every panel reads; Reset zoom returns to the preset.
    for (const title of ['Executions', 'By Verifier']) {
      const box = await page.getByRole('region', { name: title }).locator('svg.plot').boundingBox();
      if (!box) throw new Error(`${title} draws no plot to brush`);
      await page.mouse.move(box.x + box.width * 0.5, box.y + box.height / 2);
      await page.mouse.down();
      await page.mouse.move(box.x + box.width * 0.99, box.y + box.height / 2, { steps: 5 });
      await page.mouse.up();
      await expect.poll(() => 'from' in query() && 'to' in query()).toBe(true);
      // The brushed window is the applied range of the whole dashboard, and the grouping is kept.
      const { from, to, group } = query();
      expect([Date.parse(to) > Date.parse(from), group]).toEqual([true, 'group_id']);
      await expect.poll(() => page.locator('[data-panel="charts"] .zoomed').textContent()).toBe(`${from.slice(0, 19)}Z → ${to.slice(0, 19)}Z`);
      await page.getByRole('button', { name: 'Reset zoom' }).click();
      await expect.poll(() => 'from' in query()).toBe(false);
      await expect.poll(() => rows.count()).toBe(50);
    }

    // A brush over the early part of the day, before any execution was accepted, empties the list; Reset zoom brings the rows back.
    const early = await page.getByRole('region', { name: 'Executions' }).locator('svg.plot').boundingBox();
    if (!early) throw new Error('Executions draws no plot to brush');
    await page.mouse.move(early.x + early.width * 0.05, early.y + early.height / 2);
    await page.mouse.down();
    await page.mouse.move(early.x + early.width * 0.3, early.y + early.height / 2, { steps: 5 });
    await page.mouse.up();
    await expect.poll(() => 'from' in query()).toBe(true);
    await expect.poll(() => rows.count()).toBe(0);
    await page.getByRole('button', { name: 'Reset zoom' }).click();
    await expect.poll(() => 'from' in query()).toBe(false);
    await expect.poll(() => rows.count()).toBe(50);

    // A slow load that a newer choice supersedes never replaces it: the newer selection is what stays shown.
    let release = () => {};
    const slow = new Promise<void>((resolve) => (release = resolve));
    let waiting = 0;
    const filtered = (target: URL) => target.pathname.endsWith('__data.json') && (target.searchParams.get('where') ?? '').includes('failed');
    await page.route(filtered, async (route) => {
      waiting += 1;
      await slow;
      // The browser has already abandoned the superseded request by the time it is released.
      await route.continue().catch(() => {});
    });
    await rail.getByRole('button', { name: /failed/ }).click();
    await expect.poll(() => waiting).toBe(1);
    await page.getByRole('group', { name: 'Group by' }).getByRole('button', { name: 'Service' }).click();
    await expect.poll(query).toEqual({ group: 'service_name' });
    release();
    await page.unroute(filtered);
    await expect.poll(() => page.locator('[aria-label="executions rows"] tr.group').first().textContent()).toMatch(/executions? · /);
    expect(query()).toEqual({ group: 'service_name' });
    await expect.poll(() => rows.count()).toBe(50);
    expect(await where.textContent()).toContain('select facet values to filter');

    // The narrow layout keeps every control and the table reachable.
    await page.setViewportSize({ width: 390, height: 844 });
    await expect.poll(() => rows.count()).toBe(50);
    expect(await page.getByRole('button', { name: 'Paused' }).isVisible()).toBe(true);
    await captureExecution(page, 'verify-dashboard');
    await page.setViewportSize({ width: 1280, height: 720 });

    // Support is read once per population: paging, sorting and grouping read only the list, and the facets and charts stay as they were.
    await page.setViewportSize(LIFECYCLE_VIEWPORT);
    await page.goto(list);
    await expect.poll(() => rail.getByRole('button', { name: /failed/ }).count(), { timeout: 30_000 }).toBe(1);
    const reads: string[] = [];
    page.on('request', (request) => new URL(request.url()).pathname.endsWith('/support') && reads.push(new URL(request.url()).pathname));
    const ended = (answers: readonly HeldAnswer[]) => Promise.all(answers.map((answer) => answer.ended));
    const supported = { queries: gate.supporting(), rail: await rail.textContent(), charts: await page.locator('[data-panel="charts"] svg.plot').count() };
    await page.getByRole('button', { name: 'Older ›' }).click();
    await expect.poll(() => rows.count()).toBe(7);
    await page.locator('[aria-label="executions rows"] th button.sort').first().click();
    await expect.poll(query).toHaveProperty('sort');
    await page.getByRole('group', { name: 'Group by' }).getByRole('button', { name: 'session' }).click();
    await expect.poll(query).toMatchObject({ group: 'group_id' });
    await expect.poll(() => rows.count()).toBeGreaterThan(0);
    expect([reads, gate.supporting(), await rail.textContent(), await page.locator('[data-panel="charts"] svg.plot').count()]).toEqual([[], supported.queries, supported.rail, supported.charts]);

    // A filter is another population: the list is shown at once and its support is read once, after the list.
    await page.goto(list);
    await expect.poll(() => rail.getByRole('button', { name: /failed/ }).count(), { timeout: 30_000 }).toBe(1);
    reads.length = 0;
    gate.held.length = 0;
    gate.hold(true);
    await rail.getByRole('button', { name: /failed/ }).click();
    await expect.poll(() => gate.held.length).toBeGreaterThan(0);
    await expect.poll(() => rows.count()).toBe(1);
    // Verify support is one read per population: a statement for each of the two open facets and each chart.
    const population = gate.held.length;
    expect([population, reads.length]).toEqual([4, 1]);
    // Meanwhile the old facets and charts stay, each marked as updating, and the list stays usable.
    const updating = (panel: string) => page.locator(`[data-panel="${panel}"] [aria-busy="true"]`, { has: page.getByRole('status', { name: 'Updating' }) });
    await expect.poll(() => Promise.all([updating('facets').count(), updating('charts').count()])).toEqual([1, 1]);
    expect(await page.locator('.listbar .total').getAttribute('aria-busy')).toBe('true');
    // The list never pages or counts against the old total.
    expect([await page.getByRole('button', { name: 'Older ›' }).isDisabled(), await page.locator('[data-panel="list"]').textContent()]).toEqual([true, expect.not.stringMatching(/Showing 1 of \d/)]);
    await expect.poll(() => rows.first().isVisible()).toBe(true);
    await captureLifecycle(page, 'verify-updating');
    // A newer filter supersedes it: its upstream queries are closed unread.
    await rail.getByRole('button', { name: /completed/ }).click();
    await expect.poll(() => gate.held.length).toBe(2 * population);
    expect(await ended(gate.held.slice(0, population))).toEqual(Array(population).fill('abandoned'));
    const narrowed = page.url();
    // Leaving while it is read closes its upstream queries too.
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Observe' }).click();
    // The Overview it opens reads grouped queries of its own; the gate lets those through.
    gate.hold(false);
    for (const answer of gate.held.slice(2 * population)) answer.release();
    await page.waitForURL(/\/observe/);
    expect(await ended(gate.held.slice(population, 2 * population))).toEqual(Array(population).fill('abandoned'));
    gate.hold(true);
    // Back to that filter: nothing settled for it, so its list is shown with its support explicitly loading, until it settles.
    await page.goBack();
    await page.waitForURL(narrowed);
    await expect.poll(() => rows.count()).toBe(1);
    await expect.poll(() => page.locator('[data-state="loading"]', { hasText: 'Counting the facets' }).count()).toBe(1);
    await captureLifecycle(page, 'verify-loading');
    gate.hold(false);
    for (const answer of gate.held) answer.release();
    await expect.poll(async () => (await where.textContent())?.trim()).toBe("verdict = 'failed' AND status = 'completed'");
    await expect.poll(() => rail.getByRole('button', { name: /failed/ }).count()).toBe(1);
    await expect.poll(() => page.locator('[aria-busy="true"]').count()).toBe(0);
    await captureLifecycle(page, 'verify-settled');

    // A failed support read says so beside the list it did not remove, and shows no counts at all rather than zeros.
    gate.held.length = 0;
    gate.hold(true);
    await page.getByRole('link', { name: 'Clear' }).click();
    await page.waitForURL(list);
    await expect.poll(() => gate.held.length).toBe(population);
    for (const answer of gate.held) answer.fail();
    gate.hold(false);
    await expect.poll(() => page.locator('[data-state="error"]').count()).toBeGreaterThan(0);
    expect([await rows.count(), await rail.getByRole('button').count()]).toEqual([50, 0]);
    await captureLifecycle(page, 'verify-support-error');

    // Support still waiting for the server's answer is stopped too: superseded, then left, each request is closed before any head. Verifier names wait for that answer, so none is asked for.
    const kinds = (answers: readonly HeldAnswer[]) => answers.map((answer) => answer.kind).sort();
    await page.goto(list);
    await expect.poll(() => rail.getByRole('button', { name: /failed/ }).count(), { timeout: 30_000 }).toBe(1);
    gate.held.length = 0;
    gate.hold('head');
    await rail.getByRole('button', { name: /failed/ }).click();
    await expect.poll(() => kinds(gate.held)).toEqual(Array(population).fill('sql'));
    await expect.poll(() => rows.count()).toBe(1);
    await rail.getByRole('button', { name: /completed/ }).click();
    await expect.poll(() => gate.held.length).toBe(2 * population);
    expect(kinds(gate.held.slice(population))).toEqual(Array(population).fill('sql'));
    await expect.poll(() => Promise.all(gate.held.slice(0, population).map(outcome))).toEqual(Array(population).fill('abandoned'));
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Observe' }).click();
    gate.hold(false);
    for (const answer of gate.held.slice(2 * population)) answer.release();
    await page.waitForURL(/\/observe/);
    await expect.poll(() => Promise.all(gate.held.slice(population, 2 * population).map(outcome))).toEqual(Array(population).fill('abandoned'));
    for (const answer of gate.held) answer.release();

    // An opened facet's own read is stopped when the facet is closed, when the population changes and when the page is left, while the list stays usable.
    const more = page.getByRole('list', { name: 'More facets' });
    const facetRead = async (stop: () => Promise<unknown>) => {
      await page.goto(list);
      await expect.poll(() => rail.getByRole('button', { name: /failed/ }).count(), { timeout: 30_000 }).toBe(1);
      gate.held.length = 0;
      gate.hold(true);
      await more.getByRole('button', { name: '+ Verifier' }).click();
      await expect.poll(() => gate.held.length).toBe(1);
      gate.hold(false);
      expect([await rows.count(), await outcome(gate.held[0])]).toEqual([50, 'open']);
      await stop();
      await expect.poll(() => outcome(gate.held[0])).toBe('abandoned');
      gate.held[0].release();
    };
    await facetRead(() => more.getByRole('button', { name: '− Verifier' }).click());
    await facetRead(async () => {
      await rail.getByRole('button', { name: /failed/ }).click();
      await expect.poll(() => rows.count()).toBe(1);
    });
    await facetRead(async () => {
      await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Observe' }).click();
      await page.waitForURL(/\/observe/);
    });

    // Live waits for its support before its next refresh, and stops when paused or left.
    await liveWaitsForSupport(browser, page, gate, `${list}?live=1`, 'verify');

    // Back from an execution restores the shown rows and scroll position, at the page's height, while support is read again.
    await page.goto(list);
    await expect.poll(() => rail.getByRole('button', { name: /failed/ }).count(), { timeout: 30_000 }).toBe(1);
    await page.setViewportSize({ width: LIFECYCLE_VIEWPORT.width, height: 600 });
    await rows.last().scrollIntoViewIfNeeded();
    const left = { url: page.url(), scroll: await page.evaluate(() => window.scrollY), height: await page.evaluate(() => document.documentElement.scrollHeight) };
    expect(left.scroll).toBeGreaterThan(0);
    await rows.last().click();
    await page.waitForURL(/\/verify\/executions\//);
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('completed');
    gate.held.length = 0;
    gate.hold(true);
    await page.goBack();
    await page.waitForURL(left.url);
    await expect.poll(() => gate.held.length).toBe(population);
    await expect.poll(() => page.evaluate(() => window.scrollY)).toBe(left.scroll);
    expect([await rows.count(), await page.evaluate(() => document.documentElement.scrollHeight) >= left.height, await rail.getByRole('button', { name: /failed/ }).count()]).toEqual([50, true, 1]);
    await captureLifecycle(page, 'verify-back');
    gate.hold(false);
    for (const answer of gate.held) answer.release();
    await page.setViewportSize({ width: 1280, height: 720 });

    // Results in Verify on the exact Verifier Card page opens the list for that Verifier version only.
    await page.goto(`${bff.url}/t/${tenant}/cards/detail?kind=Verifier&name=answer-check&version=1.0.0`);
    await page.getByRole('link', { name: 'Results in Verify' }).click();
    await page.waitForURL((url) => url.pathname === `/t/${tenant}/verify` && url.searchParams.has('where'));
    await expect.poll(async () => (await where.textContent())?.trim()).toBe(`verifier_card_uid = '${assistant.answerCheck.uid}'`);
    await expect.poll(() => rows.count()).toBe(1);
    await expect.poll(() => rows.first().textContent()).toContain('answer-check');
  } finally {
    gate.hold(false);
    for (const answer of gate.held) answer.release();
    await browser.close();
    bff.stop();
    gate.stop();
    memory?.release();
    await counter.shutdown();
  }
});

/**
 * The environment of a development command with its config home at `config`.
 * The development environment starts its own server, so this file's test
 * server address and key, stubbed on the process by earlier tests, are left out.
 * So is the test runner's own marker: with it set, the development UI would
 * resolve Svelte as a test does and share this run's dependency cache.
 */
function devEnv(config: string) {
  const { WYRD_SERVER_URL: _url, WYRD_GRPC_URL: _grpc, WYRD_API_KEY: _key, VITEST: _vitest, ...ambient } = process.env;
  return { ...ambient, WYRD_CONFIG_HOME: config };
}

/** Starts `mise run dev:full` in its own process group, writing to a log file in `config`. */
function devFull(config: string, env: Record<string, string> = {}) {
  // Output goes to a file, never a pipe this process must drain: a blocked test would stall every service writing to it.
  const log = join(config, `dev-full-${Date.now()}.log`);
  const out = openSync(log, 'w');
  const child = spawn('mise', ['run', 'dev:full', '--requests', '20', '--concurrency', '2'], {
    cwd: REPO,
    env: { ...devEnv(config), ...env },
    detached: true,
    stdio: ['ignore', out, out]
  });
  closeSync(out);
  const exited = new Promise<number | null>((done) => child.once('exit', (code) => done(code)));
  return {
    log,
    exited,
    output: () => readFileSync(log, 'utf8'),
    /** Ctrl-C, as a developer stops it. */
    async interrupt() {
      if (child.exitCode === null) process.kill(-child.pid!, 'SIGINT');
      await exited;
    }
  };
}

base('development environment lifecycle', { timeout: 2_400_000 }, async () => {
  // The launcher's ports are fixed; another service on one would be mistaken for this environment.
  for (const port of [8080, 3000, 8000, 1080]) expect(await answers(port), `port ${port} is already serving; stop that service first`).toBe(false);
  // A config home of its own: startup replaces the dev key there, never in the developer's.
  const config = mkdtempSync(join(tmpdir(), 'wyrd-dev-'));

  // A UI that cannot start ends startup with an error and stops everything it started.
  const broken = devFull(config, { WYRD_UI_PORT: '70000' });
  try {
    expect(await broken.exited, broken.log).not.toBe(0);
    expect(broken.output(), broken.log).toContain('the UI exited before it was ready');
    expect(broken.output()).not.toContain('UI ready');
  } finally {
    await broken.interrupt();
  }
  for (const port of [8080, 1080]) expect(await answers(port), `port ${port} after a failed UI start`).toBe(false);

  // A setup refused after the services are ready leaves them running for diagnosis and starts nothing that depends on it.
  const refused = devFull(config, { WYRD_API_KEY: 'wyrd_not_a_key' });
  try {
    await vi.waitFor(() => expect(refused.output()).toMatch(/batch {8}(not sent|passed|FAILED)/), { timeout: 1_500_000, interval: 1_000 });
    expect(refused.output(), refused.log).toContain('example app  not started: setup FAILED');
    expect(refused.output()).toContain('batch        not sent: setup FAILED');
    expect(refused.output()).not.toContain('scripts.batch');
    expect(await answers(8000), 'example app after a failed setup').toBe(false);
    expect((await fetch('http://127.0.0.1:8080/readyz')).ok).toBe(true);
    expect((await fetch('http://127.0.0.1:3000/t/dev/login')).ok).toBe(true);
    expect((await fetch('http://127.0.0.1:1080/mockserver/ready')).ok).toBe(true);
  } finally {
    await refused.interrupt();
  }
  for (const port of [8080, 3000, 8000]) expect(await answers(port), `port ${port} after Ctrl-C`).toBe(false);

  const child = devFull(config);
  const output = child.output;
  const log = child.log;
  const browser = await chromium.launch();
  try {
    // The UI's sign-in is reported ready before the example app is set up or its batch sent.
    await vi.waitFor(() => expect(output()).toContain('UI ready     http://127.0.0.1:3000/t/dev/login (sign in as development / development-local)'), { timeout: 1_500_000, interval: 1_000 });
    expect(output()).not.toMatch(/batch {8}/);
    expect(statSync(join(config, 'credentials.toml')).mode & 0o777).toBe(0o600);

    // The seeded development User signs in normally and reaches personal Settings.
    const page = await (await browser.newContext()).newPage();
    await page.goto('http://127.0.0.1:3000/t/dev/login');
    await page.getByLabel('Username').fill('development');
    await page.getByLabel('Password').fill('development-local');
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await page.waitForURL('http://127.0.0.1:3000/t/dev');
    await page.goto('http://127.0.0.1:3000/t/dev/settings/account');
    await expect.poll(() => page.getByTestId('profile').textContent()).toContain('Password');

    // One command runs the batch to terminal evidence and reports usable URLs.
    await vi.waitFor(() => expect(output()).toMatch(/batch {8}(passed|FAILED)/), { timeout: 1_500_000, interval: 1_000 });
    expect(output(), log).toContain('batch        passed');
    // Pull request review registration runs beside the app and batch without holding either up.
    expect(output()).toContain('review       registers bohmian-ai/wyrd-example-py once GitHub is connected');
    expect(output()).toContain('UI           http://127.0.0.1:3000/t/dev/login (sign in as development / development-local)');
    expect(output()).not.toContain('/login/api-key');
    for (const port of [8080, 3000, 8000, 1080]) expect(await answers(port), `port ${port}`).toBe(true);

    // The signed-in browser reaches the batch's retained traces, logs and metrics.
    const observe = 'http://127.0.0.1:3000/t/dev/observe';
    // Metrics lists raw points only in its Recorded points inspector.
    for (const view of ['signal=traces', 'signal=logs', 'signal=metrics&points=1']) {
      await page.goto(`${observe}?${view}&last=1h`);
      await expect.poll(() => page.locator('[data-panel="list"] tbody tr').count(), { timeout: 120_000 }).toBeGreaterThan(0);
    }

    // An appended batch reaches the running environment without a restart.
    await page.goto(`${observe}?last=1h`);
    await expect.poll(() => traceTotal(page), { timeout: 60_000 }).toBeGreaterThan(0);
    const before = await traceTotal(page);
    execFileSync('mise', ['run', 'dev:batch', '--requests', '4', '--concurrency', '2'], { cwd: REPO, env: devEnv(config), stdio: 'inherit' });
    // Each reload is read only once its overview has loaded.
    await vi.waitFor(
      async () => {
        await page.reload();
        await expect.poll(() => traceTotal(page), { timeout: 30_000 }).not.toBeNaN();
        expect(await traceTotal(page)).toBeGreaterThan(before);
      },
      { timeout: 180_000, interval: 2_000 }
    );

    // Setup seeded the Cards board through public registration: the rail opens it, a Prompt compares its versions and lists its Agent.
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Cards' }).click();
    await page.waitForURL('http://127.0.0.1:3000/t/dev/cards');
    const cards = page.getByRole('region', { name: 'Cards', exact: true });
    await expect.poll(() => cards.locator('.row', { hasText: 'support-reply' }).count()).toBe(2);
    expect(await cards.locator('.row', { hasText: 'reply-agent' }).count()).toBe(1);
    await cards.getByRole('link', { name: 'Open Prompt/support-reply@1.1.0' }).click();
    await page.waitForURL((url) => url.pathname === '/t/dev/cards/detail' && url.searchParams.get('version') === '1.1.0');
    await expect.poll(() => page.getByRole('region', { name: 'Used by', exact: true }).textContent()).toContain('reply-agent@1.0.0');
    await page.getByRole('navigation', { name: 'support-reply sections' }).getByRole('link', { name: /^Versions/ }).click();
    await page.getByRole('region', { name: 'Versions', exact: true }).getByRole('link', { name: 'compare with v1.0.0' }).click();
    await expect.poll(() => page.getByRole('region', { name: /^Changes from/ }).textContent()).toContain('v1.0.0 → v1.1.0');
    await page.goto('http://127.0.0.1:3000/t/dev/cards/detail?kind=Model&name=support-model&version=1.0.0');
    await expect.poll(() => page.getByRole('region', { name: /^Artifacts/ }).textContent()).toContain('support-model.bin');

    // The running app answers one question and queues a real `follows-policy` check; that execution opens by its exact URL with recorded state, its Verifier and its graph.
    const asked = await fetch('http://127.0.0.1:8000/ask', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ question: 'When will my order ship?', order_id: 'A-1001' }) });
    const reply = (await asked.json()) as { submit?: { execution_id: string } };
    expect(reply.submit?.execution_id, `the app answered ${asked.status}`).toEqual(expect.any(String));
    const reviewed = reply.submit?.execution_id as string;
    await page.goto(`http://127.0.0.1:3000/t/dev/verify/executions/${reviewed}`);
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status'), { timeout: 60_000 }).toMatch(/^(queued|running|completed)$/);
    expect(await page.locator('main').textContent()).toContain(reviewed);
    // Its Verifier is named once retained metadata is visible, so the page is reread until then.
    const reread = async () => {
      await page.reload();
      return page.locator('main').textContent();
    };
    await expect.poll(reread, { timeout: 120_000, interval: 3_000 }).toContain('follows-policy@');
    await expect.poll(() => page.getByRole('region', { name: 'Graph', exact: true }).locator('[data-node]').count()).toBeGreaterThan(0);

    // Sign-out ends the session.
    await page.locator('.me .who').click();
    await page.getByRole('button', { name: 'Sign out' }).click();
    await page.waitForURL(/\/login$/);
  } finally {
    await browser.close();
    // Ctrl-C stops every owned child: the app first, so its telemetry drains.
    await child.interrupt();
  }
  for (const port of [8080, 3000, 8000]) expect(await answers(port), `port ${port} after Ctrl-C`).toBe(false);
});

/** A fresh deployment whose GitHub App is the backend test owner's loopback GitHub. */
const connected = serverTest({ githubApp: true, perTest: true });
/** The same deployment, which also runs Verifiers. */
const reviewing = serverTest({ githubApp: true, perTest: true, verificationRuntime: true });

/** Draw a page in both themes at desktop and phone width and, when a capture directory is set, keep a full-page screenshot of each. */
async function captureRepositories(page: Page, name: string) {
  for (const width of [1440, 390]) {
    await page.setViewportSize({ width, height: 800 });
    // The page never scrolls sideways; wide tables scroll inside their own region.
    expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth), `${name} at ${width}`).toBeLessThanOrEqual(1);
    for (const mode of ['light', 'dark'] as const) {
      await page.evaluate((next) => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = next), mode);
      if (process.env.WYRD_UI_CAPTURE_DIR) await page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `repositories-${name}-${mode}-${width}.png`), fullPage: true });
    }
  }
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.evaluate(() => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = 'light'));
}

connected('a tenant connects GitHub from Settings, reads its Repository Cards apart from GitHub access, and disconnects without losing them', async ({ server }) => {
  // GitHub: installation 101 selects three repositories and the signed-in GitHub user may install it.
  const github = server.githubApp;
  github.addInstallation(101, [
    { id: 1, fullName: 'acme/api' },
    { id: 2, fullName: 'acme/web' },
    { id: 3, fullName: 'acme/docs' }
  ]);
  github.addUser('octo', [101]);
  github.signIn('octo');
  github.installTarget(101);
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'repositories_ui_admin');
  const admin = WyrdClient.connect({ credential: adminKey });
  const cards = await Cards.connect({ client: admin });
  const declare = (fullName: string, policy: string) => declarePolicy(cards, github.host, fullName, policy);
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const base = `${bff.url}/t/${tenant}`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    const main = page.locator('main');
    /** The index rows as their four named cells: the first word of each. */
    const rows = () =>
      page
        .getByRole('region', { name: 'Repositories', exact: true })
        .locator('tbody tr')
        .evaluateAll((all) =>
          all.map((row) => {
            const [repository, version, access, verification] = [...row.querySelectorAll('td')].map((cell) => cell.querySelector('.link, .st, .mono')?.textContent?.replace(/^[^\w]+/, '').trim());
            return { repository, version, access, verification };
          })
        );
    const noSecrets = async (url: string) => {
      const html = (await serverHtml(page, url)) + (await page.content());
      for (const secret of github.secrets()) expect(html).not.toContain(secret);
    };

    // From Verify, Repositories is its own workspace beside Cards. Nothing is connected or registered yet.
    await page.goto(`${base}/verify`);
    await page.getByRole('link', { name: 'Repositories', exact: true }).click();
    await page.waitForURL(`${base}/repositories`);
    await expect.poll(() => main.textContent()).toContain('GitHub is not connected.');
    expect(await main.textContent()).toContain('No Repository Card is registered and the GitHub connection reaches no repository.');
    await page.getByRole('button', { name: 'GitHub connection' }).click();
    await page.waitForURL(`${base}/settings/integrations/github`);
    await expect.poll(() => main.textContent()).toContain('Not connected');

    // Wyrd-first: Connect leaves for GitHub, which returns to the server's own setup and callback; Settings then reads the connection back.
    await page.getByRole('button', { name: 'Connect GitHub' }).click();
    await page.waitForURL(/\/v1\/integrations\/github\/callback/);
    expect(JSON.parse((await page.locator('body').textContent()) ?? '')).toMatchObject({ state: 'active', installation_id: 101 });
    await page.goto(`${base}/settings/integrations/github`);
    await expect.poll(() => main.textContent()).toContain('Connected');
    const access = page.getByRole('region', { name: 'Repository access', exact: true });
    // Connecting registered nothing: each reachable repository has no Card.
    expect(await access.locator('tbody tr').count()).toBe(3);
    expect(await access.locator('.tag').allTextContents()).toEqual(['no Card', 'no Card', 'no Card']);
    expect(await page.getByRole('link', { name: /Manage access on GitHub/ }).getAttribute('href')).toBe(`https://${github.host}/apps/wyrd-test-app/installations/new`);
    await noSecrets(`${base}/settings/integrations/github`);
    await captureRepositories(page, 'settings-connected');

    // The tenant declares two versions of `api` and an empty policy for `web` through the normal declaration; `docs` stays undeclared.
    await cards.declareFromPath(fixture('cards/verify_in_real_time/answer-check.yaml'));
    const first = await declare('acme/api', 'minimal');
    const second = await declare('acme/api', 'changed');
    await declare('acme/web', 'empty');
    // A pull request of `acme/api` admits one execution per selected binding; this deployment runs no Verifier, so both stay pending.
    github.setPullRequest(1, 7, 'b1', 'a1');
    expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'opened')).toBe(202);

    // The index states registration, access and readiness per repository.
    await page.goto(`${base}/repositories`);
    await expect.poll(rows).toEqual([
      { repository: 'api', version: second.version, access: 'Granted', verification: 'Ready' },
      { repository: 'web', version: expect.any(String), access: 'Granted', verification: 'Not configured' },
      { repository: 'acme/docs', version: '', access: 'Granted', verification: 'Not declared' }
    ]);
    await noSecrets(`${base}/repositories`);
    await captureRepositories(page, 'index');

    // Search and Show live in the URL and travel into the detail page and back.
    await page.getByRole('searchbox', { name: 'Filter repositories' }).fill('acme');
    await page.getByRole('searchbox', { name: 'Filter repositories' }).press('Enter');
    await page.waitForURL(`${base}/repositories?q=acme`);
    await page.getByRole('group', { name: 'Show' }).getByRole('button', { name: 'Ready' }).click();
    await page.waitForURL(`${base}/repositories?q=acme&show=ready`);
    await expect.poll(rows).toEqual([{ repository: 'api', version: second.version, access: 'Granted', verification: 'Ready' }]);
    await page.getByRole('button', { name: 'api', exact: true }).click();
    await page.waitForURL(`${base}/repositories/api?version=${second.version}&back=%3Fq%3Dacme%26show%3Dready`);
    await expect.poll(() => main.textContent()).toContain('✓ selected');
    await captureRepositories(page, 'detail');

    // Viewing the older version changes the URL only; the selected policy is still the server's.
    await page.getByRole('link', { name: `${second.version} ▾` }).click();
    await expect.poll(() => new URL(page.url()).searchParams.get('chooser')).toBe('');
    const choices = page.locator('nav.choices');
    await expect.poll(() => choices.getByRole('link').allTextContents()).toEqual([`${second.version} · selected`, first.version]);
    await choices.getByRole('link', { name: first.version, exact: true }).click();
    await page.waitForURL(new RegExp(`/repositories/api\\?version=${first.version.replaceAll('.', '\\.')}&`));
    expect(new URL(page.url()).searchParams.get('chooser')).toBeNull();
    await expect.poll(() => main.textContent()).toContain('not selected · viewing only');
    expect((await cards.get({ kind: 'Repository', name: 'api', version: second.version })).status?.repository?.selected).toBe(true);
    await page.getByRole('tab', { name: 'wyrd.toml' }).click();
    await expect.poll(() => new URL(page.url()).searchParams.get('declaration')).toBe('toml');
    expect(await page.getByRole('tabpanel').textContent()).toContain(`# Projection of Repository/api@${first.version}, not the declared file.`);

    // Activity is this Repository's executions: the row opens the exact execution, and Verify opens filtered to the same Card.
    const activity = page.getByRole('region', { name: 'Verification activity', exact: true });
    await expect
      .poll(
        async () => {
          server.flushBifrost();
          await page.reload();
          return activity.locator('tbody tr').count();
        },
        { timeout: 30_000, interval: 1_000 }
      )
      .toBe(2);
    for (const text of await activity.locator('tbody tr').allTextContents()) expect(text).toContain('queued');
    const detailUrl = page.url();
    await activity.locator('tbody tr').first().click();
    await page.waitForURL(/\/verify\/executions\/[^/?]+$/);
    const executionId = decodeURIComponent(new URL(page.url()).pathname.split('/').pop() as string);
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('pending');
    await page.goto(detailUrl);
    await activity.getByRole('link', { name: 'View all in Verify' }).click();
    await page.waitForURL(/\/verify\?/);
    expect(JSON.parse(new URL(page.url()).searchParams.get('where') ?? '[]')).toEqual([{ column: 'repository', value: 'api' }]);
    await expect.poll(() => page.getByRole('region', { name: 'executions rows' }).locator('tbody tr').count()).toBe(2);
    await page.goto(detailUrl);
    await page.getByRole('link', { name: 'Verifier definition' }).click();
    await page.waitForURL(/\/cards\/detail\?kind=Verifier&name=code-review&/);
    await page.goto(detailUrl);

    // The way back restores the index state the reader left.
    await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Repositories' }).click();
    await page.waitForURL(`${base}/repositories?q=acme&show=ready`);
    await expect.poll(rows).toEqual([{ repository: 'api', version: second.version, access: 'Granted', verification: 'Ready' }]);

    // A reachable repository without a Card explains how to declare one; a declared, unknown or malformed id names nothing.
    await page.getByRole('group', { name: 'Show' }).getByRole('button', { name: 'No Card' }).click();
    await page.getByRole('button', { name: 'acme/docs' }).click();
    await page.waitForURL(new RegExp('/repositories/github/3\\?back='));
    await expect.poll(() => main.textContent()).toContain('wyrd declare wyrd.toml');
    await captureRepositories(page, 'undeclared');
    for (const id of ['1', '999']) {
      const html = await serverHtml(page, `${base}/repositories/github/${id}`);
      expect(html).toContain('WYRD_SPEC_404_NOT_FOUND');
      expect(html).not.toContain('acme/');
    }
    expect(await serverHtml(page, `${base}/repositories/nowhere?version=1.0.0`)).toMatch(/WYRD_[A-Z]+_404_/);

    // A viewer reads the Cards but not the connection: the refusal is shown as such, with the access request as its only control and no guessed access.
    const viewer = await signIn(browser, bff.url, tenant, server.bootstrapService(['viewer'], 'repositories_ui_viewer'));
    await viewer.goto(`${base}/settings/integrations/github`);
    await expect.poll(() => viewer.locator('main').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(await viewer.locator('main').getByRole('button').allTextContents()).toEqual(['Copy access request']);
    expect(await viewer.locator('main').textContent()).not.toContain('acme/');
    await viewer.goto(`${base}/repositories`);
    await expect.poll(() => viewer.locator('main').textContent()).toContain('GitHub connection unavailable');
    expect(await viewer.getByRole('button', { name: 'api', exact: true }).count()).toBe(1);
    expect(await viewer.locator('main').textContent()).not.toContain('acme/docs');
    // Its direct requests to the host actions are refused by the server and change nothing.
    for (const method of ['POST', 'DELETE'] as const) {
      const refused = await viewer.request.fetch(`${base}/settings/integrations/github/connection`, { method, headers: { origin: bff.url } });
      expect([refused.status(), ((await refused.json()) as { code: string }).code]).toEqual([403, 'WYRD_PERMISSION_403_DENIED_RBAC']);
    }
    await viewer.context().close();

    // Manage connection leads from the Repository to Settings. Disconnect asks first in a modal dialog; cancelling sends nothing.
    await page.goto(detailUrl);
    await page.getByRole('link', { name: 'Manage connection' }).click();
    await page.waitForURL(`${base}/settings/integrations/github`);
    const sent: string[] = [];
    let release = () => {};
    await page.route(`${base}/settings/integrations/github/connection`, async (route) => {
      if (route.request().method() !== 'DELETE') return route.continue();
      sent.push(route.request().method());
      await new Promise<void>((resolve) => (release = resolve));
      await route.continue();
    });
    const disconnect = page.getByRole('button', { name: 'Disconnect', exact: true });
    await disconnect.click();
    const dialog = page.getByRole('dialog', { name: 'Disconnect GitHub?' });
    expect(await dialog.evaluate((element) => element.matches(':modal'))).toBe(true);
    // The dialog sits in the middle of the viewport.
    const box = (await dialog.boundingBox())!;
    expect(Math.abs(box.x + box.width / 2 - 640)).toBeLessThan(2);
    expect(await dialog.textContent()).toContain('Unfinished executions for those repositories are cancelled.');
    expect(await dialog.textContent()).toContain('Repository Cards and versions are unchanged.');
    // Keyboard: focus starts on Cancel, and Escape closes without disconnecting.
    expect(await page.evaluate(() => document.activeElement?.textContent)).toBe('Cancel');
    await page.keyboard.press('Escape');
    expect(await dialog.count()).toBe(0);
    await disconnect.click();
    await captureRepositories(page, 'disconnect-dialog');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    expect(sent).toEqual([]);

    // Confirmed: one request while pending, then the page reads the connection back as not connected.
    await disconnect.click();
    await dialog.getByRole('button', { name: 'Disconnect GitHub' }).click();
    await expect.poll(() => disconnect.isDisabled()).toBe(true);
    expect(sent).toEqual(['DELETE']);
    release();
    await expect.poll(() => main.textContent()).toContain('Not connected');
    expect(sent).toEqual(['DELETE']);
    await page.unroute(`${base}/settings/integrations/github/connection`);

    // The Cards, their selected policy and the recorded execution stay; access is gone, nothing new starts, and the unfinished executions were cancelled.
    await page.goto(`${base}/repositories`);
    await expect.poll(rows).toEqual([
      { repository: 'api', version: second.version, access: 'No connection', verification: 'Inactive' },
      { repository: 'web', version: expect.any(String), access: 'No connection', verification: 'Inactive' }
    ]);
    await captureRepositories(page, 'index-disconnected');
    await page.goto(`${base}/verify/executions/${encodeURIComponent(executionId)}`);
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status'), { timeout: 30_000 }).toBe('cancelled');
    // The Card's status no longer carries access; the page says so without guessing why.
    await page.goto(detailUrl);
    await expect.poll(() => main.textContent()).toContain('Repository access is unavailable.');
    await expect
      .poll(
        async () => {
          server.flushBifrost();
          await page.reload();
          return (await activity.locator('tbody tr').allTextContents()).map((text) => /cancelled/.test(text));
        },
        { timeout: 30_000, interval: 1_000 }
      )
      .toEqual([true, true]);

    // GitHub-first: starting from GitHub's own install page returns through the same server callback, and the Cards regain access.
    await page.goto(`http://${github.host}/apps/wyrd-test-app/installations/new`);
    await page.waitForURL(/\/v1\/integrations\/github\/callback/);
    expect(JSON.parse((await page.locator('body').textContent()) ?? '')).toMatchObject({ state: 'active', installation_id: 101 });
    await page.goto(`${base}/repositories`);
    await expect.poll(rows).toEqual([
      { repository: 'api', version: second.version, access: 'Granted', verification: 'Ready' },
      { repository: 'web', version: expect.any(String), access: 'Granted', verification: 'Not configured' },
      { repository: 'acme/docs', version: '', access: 'Granted', verification: 'Not declared' }
    ]);
  } finally {
    await browser.close();
    bff.stop();
  }
});

/** Connect installation 101 from Settings as the signed-in administrator on `page`. */
reviewing('TASK-006: an approver reads each waiting approval in the execution page and approves one and rejects another through its buttons', async ({ server }) => {
  // Setup: `release-signoff` runs on pull request 7 of `acme/web`, parked on its `review` and `release` approvals and its deferred `ci` input.
  const github = server.githubApp;
  github.addInstallation(101, [{ id: 2, fullName: 'acme/web' }]);
  github.addUser('octo', [101]);
  github.signIn('octo');
  github.installTarget(101);
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'approval_ui_admin');
  const admin = WyrdClient.connect({ credential: adminKey });
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const base = `${bff.url}/t/${tenant}`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    await connectGithub(page, base);
    await (await Cards.connect({ client: admin })).declareFromPath(fixture('cards/approvals/repeated-repository.yaml'));
    github.setPullRequest(2, 7, 'b2'.repeat(20), 'a1'.repeat(20));
    const [executionId] = (await (await GithubConnection.connect({ client: admin })).reviewPullRequest({ host: github.host, repository_id: '2', number: 7 }, 'task-006-browser')).executions;
    const execution = await verify.Execution.connect(executionId, { client: admin });
    const occurrences = async () => (await execution.status()).approvals ?? [];
    await vi.waitFor(async () => expect((await occurrences()).map((each) => each.status)).toEqual(['pending', 'pending']), { timeout: 30_000, interval: 200 });
    const [review, release] = await occurrences();

    // As in the mock: the status is tagged waiting for input and for approval with no verdict, the input node is not provided yet, and both approval steps wait for approval.
    await page.goto(`${base}/verify/executions/${executionId}?node=step%3Areview`);
    const reviewBox = page.locator(`[data-approval="${review.approval_id}"]`);
    await expect.poll(() => reviewBox.textContent()).toContain('Reviewed?');
    expect(await page.locator('[data-verdict]').textContent()).toBe('none while running');
    expect(await page.locator('[data-blocked="awaiting_input"]').textContent()).toBe('waiting for input ci');
    expect(await page.locator('[data-blocked="awaiting_approval"]').textContent()).toBe('waiting for approval');
    expect(await page.locator('[data-node="input:ci"]').textContent()).toContain('not provided yet');
    expect(await page.locator('g.dep.awaited').count()).toBe(1);
    for (const step of ['review', 'release']) expect(await page.locator(`[data-node="step:${step}"]`).textContent()).toContain('waiting for approval');
    await captureRepositories(page, 'execution-approval-pending');

    // This session's cookie with a missing or foreign Origin: a decision and a cancel are refused before anything is forwarded, and nothing changes. Reads stay readable.
    const decision = `${base}/verify/executions/${executionId}/approvals/${review.approval_id}`;
    for (const headers of [{}, { origin: 'http://evil.test' }] as Record<string, string>[]) {
      const refused = await page.request.post(decision, { data: { decision: 'approved' }, headers });
      expect([refused.status(), ((await refused.json()) as { code: string }).code]).toEqual([403, 'WYRD_AUTH_403_ORIGIN_REFUSED']);
      const cancel = await page.request.post(`${base}/verify/executions/${executionId}/cancel`, { headers });
      expect([cancel.status(), ((await cancel.json()) as { code: string }).code]).toEqual([403, 'WYRD_AUTH_403_ORIGIN_REFUSED']);
    }
    expect([(await execution.status()).status, (await occurrences()).map((each) => each.status)]).toEqual(['waiting', ['pending', 'pending']]);
    expect((await page.request.get(`${base}/verify/executions/${executionId}`)).status()).toBe(200);

    // Approve the review with a reason through its button: the receipt is reported and the reread shows it approved.
    await reviewBox.getByLabel('Reason (optional)').fill('reviewed the diff');
    await reviewBox.getByRole('button', { name: 'Approve' }).click();
    await expect.poll(() => page.locator('[data-decision-notice]').textContent(), { timeout: 30_000 }).toMatch(new RegExp(`^Accepted by the server: approved ${review.approval_id} \\(decided by \\S+ at \\S+\\)\\. The same execution continues; no new work was started\\.$`));
    await expect.poll(() => reviewBox.locator('[data-approval-status]').textContent()).toContain('approved');
    expect(await reviewBox.getByRole('button', { name: 'Approve' }).count()).toBe(0);

    // Reject the release with no reason from its own step, using the keyboard: only that occurrence is decided.
    await page.goto(`${base}/verify/executions/${executionId}?node=step%3Arelease`);
    const releaseBox = page.locator(`[data-approval="${release.approval_id}"]`);
    await releaseBox.getByRole('button', { name: 'Reject' }).focus();
    await page.keyboard.press('Enter');
    await expect.poll(() => releaseBox.locator('[data-approval-status]').textContent(), { timeout: 30_000 }).toContain('rejected');
    // Resending the same decision, as after a lost answer, replays the server's receipt and records nothing new.
    const replay = await page.request.post(`${base}/verify/executions/${executionId}/approvals/${release.approval_id}`, { data: { decision: 'rejected' }, headers: { origin: new URL(base).origin } });
    expect([replay.status(), ((await replay.json()) as { status: string }).status]).toEqual([200, 'rejected']);
    expect((await occurrences()).map((each) => [each.approval_id, each.status, each.reason])).toEqual([
      [review.approval_id, 'approved', 'reviewed the diff'],
      [release.approval_id, 'rejected', null]
    ]);
    expect((await execution.status()).execution_id).toBe(executionId);
    await captureRepositories(page, 'execution-approval-decided');
  } finally {
    await browser.close();
    bff.stop();
  }
});

reviewing('a person reads a completed code review report in the execution page and assesses one finding through its form, and a viewer only reads it', async ({ server }) => {
  // Setup: `reports-findings` ran directly for the `review-desk` Service; its `review` step answered one code review report with findings F-1 and F-2.
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'feedback_ui_admin');
  const viewerKey = server.bootstrapService(['viewer'], 'feedback_ui_viewer');
  const admin = WyrdClient.connect({ credential: adminKey });
  const cards = await Cards.connect({ client: admin });
  const receipt = await cards.declareFromPath(fixture('cards/finding_feedback/review-desk.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-review-desk-'));
  await cards.pull(receipt.root, bundle);
  const root = declared(receipt);
  const { key } = await runtimeAccount({ kind: 'Service', name: root.name });
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key, workloadUid: root.uid }) });
  await desk.startBifrost();
  const { execution_id: executionId, outcome } = await desk.run('agent').observe.verify('reports-findings', { answer: 2 });
  await desk.shutdown();
  server.flushBifrost();
  expect(outcome.verdict).toBe('passed');
  const execution = await verify.Execution.connect(executionId, { client: admin });
  const before = (await execution.details()).outcome;
  const target = { step: 'review', finding: 'F-1' };
  const feedbackUri = `${server.baseUrl}/v1/verification/executions/${executionId}/feedback`;
  const asAdmin = async (init: RequestInit = {}): Promise<RequestInit> => ({ ...init, headers: { 'content-type': 'application/json', 'x-wyrd-access-token': `Bearer ${await admin.accessToken()}` } });
  const feedback = async (): Promise<{ mine?: unknown; others: unknown[] }> => (await fetch(`${feedbackUri}?step=review&finding=F-1`, await asAdmin())).json();

  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const base = `${bff.url}/t/${tenant}`;
    const opened = `${base}/verify/executions/${executionId}?node=report&finding=F-1`;
    const page = await signIn(browser, bff.url, tenant, adminKey);

    // The finding named in the link is the one open, with an empty form whose choice is required.
    await page.goto(opened);
    const finding = page.locator('[data-finding="F-1"]');
    await expect.poll(() => finding.getAttribute('open')).not.toBeNull();
    const form = finding.locator('[data-feedback-form]');
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    expect(await form.getByRole('alert').textContent()).toContain('Choose an assessment before submitting.');
    expect((await feedback()).mine).toBeUndefined();

    // A first save is stored and read back after reload as revision 1, for this exact finding.
    await form.getByLabel('Incorrect').check();
    await form.getByLabel('Note (optional)').fill('Working is shown.');
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    const saved = finding.locator('[data-feedback-saved]');
    await expect.poll(() => saved.textContent(), { timeout: 30_000 }).toContain('revision 1');
    await page.reload();
    expect(await saved.locator('[data-feedback-assessment]').getAttribute('data-feedback-assessment')).toBe('incorrect');
    expect(await saved.locator('[data-feedback-note]').textContent()).toBe('Working is shown.');
    expect(await saved.locator('[data-feedback-target]').textContent()).toBe(`${executionId} · steps.review.output · F-1`);
    await captureRepositories(page, 'execution-report-feedback-saved');

    // Changing it names the revision read, so it becomes revision 2.
    await finding.getByRole('button', { name: 'Change feedback' }).click();
    await form.getByLabel('Correct', { exact: true }).check();
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    await expect.poll(() => saved.textContent(), { timeout: 30_000 }).toContain('revision 2');

    // Saved elsewhere meanwhile, a change from this stale page conflicts and overwrites nothing; a reload offers the newer value to correct.
    const newer: unknown = await (await fetch(feedbackUri, await asAdmin({ method: 'PUT', body: JSON.stringify({ target, assessment: 'not_actionable', expected_revision: 2 }) }))).json();
    await finding.getByRole('button', { name: 'Change feedback' }).click();
    await form.getByLabel('Incorrect').check();
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    await expect.poll(() => finding.textContent(), { timeout: 30_000 }).toContain('WYRD_VERIFICATION_409_FEEDBACK_CONFLICT');
    expect((await feedback()).mine).toEqual(newer);
    await page.reload();
    expect(await saved.textContent()).toContain('revision 3');

    // A viewer reads the assessment as another reviewer's. The server refuses the viewer's save, which stores nothing, and the form becomes read only.
    const viewer = await signIn(browser, bff.url, tenant, viewerKey);
    await viewer.goto(opened);
    const theirs = viewer.locator('[data-finding="F-1"]');
    await expect.poll(() => theirs.locator('[data-feedback-others]').textContent()).toContain('Not actionable');
    await theirs.getByLabel('Correct', { exact: true }).check();
    await theirs.getByRole('button', { name: 'Submit feedback' }).click();
    await expect.poll(() => theirs.textContent(), { timeout: 30_000 }).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(await theirs.locator('[data-feedback-form]').count()).toBe(0);
    expect(await theirs.locator('[data-feedback-readonly]').count()).toBe(1);
    expect((await feedback()).others).toEqual([]);
    await captureRepositories(viewer, 'execution-report-feedback-viewer');

    // Fifty-one other reviewers assess F-1 and one assesses only F-2. The first page shows fifty; the server's cursor reaches the last, beside the reader's own; F-2's stays on F-2.
    const assess = async (credential: string, body: unknown) => {
      const reviewer = WyrdClient.connect({ credential });
      const response = await fetch(feedbackUri, { method: 'PUT', body: JSON.stringify(body), headers: { 'content-type': 'application/json', 'x-wyrd-access-token': `Bearer ${await reviewer.accessToken()}` } });
      expect(response.ok).toBe(true);
    };
    for (let index = 0; index < 51; index += 1) await assess(server.bootstrapService(['admin'], `feedback_ui_reviewer_${index}`), { target, assessment: 'correct', note: `reviewer ${index}` });
    await assess(server.bootstrapService(['admin'], 'feedback_ui_rounding'), { target: { step: 'review', finding: 'F-2' }, assessment: 'incorrect', note: 'Only about rounding.' });
    await page.goto(opened);
    const others = finding.locator('[data-feedback-others]');
    await expect.poll(() => others.locator('li').count()).toBe(50);
    expect(await others.locator('.label').textContent()).toBe('Other reviewers · 50+');
    expect(await others.textContent()).toContain('reviewer 0');
    expect(await others.textContent()).not.toContain('reviewer 50');
    await others.getByRole('button', { name: 'Next page of other reviewers' }).click();
    await page.waitForURL((url) => url.searchParams.get('finding') === 'F-1' && url.searchParams.has('feedback'));
    await expect.poll(() => others.locator('li').count()).toBe(1);
    expect(await others.textContent()).toContain('reviewer 50');
    expect(await others.getByRole('button', { name: 'Next page of other reviewers' }).count()).toBe(0);
    expect(await finding.textContent()).not.toContain('Only about rounding.');
    expect(await saved.textContent()).toContain('revision 3');
    await page.goto(`${base}/verify/executions/${executionId}?node=report&finding=F-2`);
    const rounding = page.locator('[data-finding="F-2"] [data-feedback-others]');
    await expect.poll(() => rounding.locator('li').count()).toBe(1);
    expect(await rounding.textContent()).toContain('Only about rounding.');

    // A note of 1,500 astral characters typed into the form is saved and read back whole. 2,001 are refused before sending, keeping the draft and the saved note; 2,000 ordinary characters are at the bound and save.
    await page.goto(opened);
    await finding.getByRole('button', { name: 'Change feedback' }).click();
    await form.getByLabel('Correct', { exact: true }).check();
    const note = form.getByLabel('Note (optional)');
    const type = async (text: string) => {
      await note.fill('');
      await note.focus();
      await page.keyboard.insertText(text);
    };
    const astral = '\u{1F600}'.repeat(1500);
    await type(astral);
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    await expect.poll(() => saved.textContent(), { timeout: 30_000 }).toContain('revision 4');
    await page.reload();
    expect(await saved.locator('[data-feedback-note]').textContent()).toBe(astral);
    await finding.getByRole('button', { name: 'Change feedback' }).click();
    await type('\u{1F600}'.repeat(2001));
    expect(await form.getByRole('alert').textContent()).toContain('The note is 2001 characters; the server keeps at most 2000.');
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    expect([...(await note.inputValue())]).toHaveLength(2001);
    expect((await feedback()).mine).toMatchObject({ note: astral, revision: 4 });
    await type('a'.repeat(2000));
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    await expect.poll(() => saved.textContent(), { timeout: 30_000 }).toContain('revision 5');
    expect((await feedback()).mine).toMatchObject({ note: 'a'.repeat(2000), revision: 5 });

    // An unknown finding is reported missing, and no other finding opens in its place.
    await page.goto(`${base}/verify/executions/${executionId}?node=report&finding=F-9`);
    await expect.poll(() => page.locator('[data-finding-missing]').count()).toBe(1);
    expect(await page.locator('details.finding[data-finding][open]').count()).toBe(0);

    // Feedback never changes the report or its verdict.
    expect((await execution.details()).outcome).toEqual(before);
  } finally {
    await browser.close();
    bff.stop();
  }
});

reviewing('a person follows a pull request into its code review report, reads each finding with its retained source and unapplied suggestion, follows the producer step and returns to the finding and the pull request', async ({ server }) => {
  // Setup: `acme/web` binds `pull-request-review` to pull requests. Pull request 7 changes src/handler.ts; the review step answers one report with F-1 (high, located, with evidence and a suggestion) and F-2 (low, no location).
  const github = server.githubApp;
  const FULL_NAME = 'acme/web';
  github.addInstallation(101, [{ id: 1, fullName: FULL_NAME }]);
  github.addUser('octo', [101]);
  github.signIn('octo');
  github.installTarget(101);
  const [baseSha, headSha] = ['b1'.repeat(20), 'a1'.repeat(20)];
  const USER = 'export function lookupUser(id: string): string {\n  return id;\n}\n';
  const handler = (id: string) => `import { lookupUser } from "./user";\n\nexport const handle = (id: string) => lookupUser(${id});\n`;
  const blob = (text: string) => createHash('sha1').update(`blob ${Buffer.byteLength(text)}\0${text}`).digest('hex');
  const serve = (path: string, value: unknown) => github.serveRepository(1, path, Buffer.from(typeof value === 'string' ? value : JSON.stringify(value)));
  const commit = (sha: string, tree: string, files: Record<string, string>) => {
    serve(`/git/commits/${sha}`, { sha, tree: { sha: tree }, committer: { date: '2026-03-01T00:00:00Z' } });
    for (const text of Object.values(files)) serve(`/git/blobs/${blob(text)}`, text);
    serve(`/git/trees/${tree}?recursive=1`, { sha: tree, truncated: false, tree: Object.entries(files).map(([path, text]) => ({ path, mode: '100644', type: 'blob', sha: blob(text), size: Buffer.byteLength(text) })) });
  };
  serve('', { id: 1, full_name: FULL_NAME, default_branch: 'main', private: true });
  serve('/pulls?state=closed&base=main&sort=updated&direction=desc&per_page=100&page=1', []);
  serve('/branches/main', { name: 'main', commit: { sha: baseSha, commit: { tree: { sha: '71'.repeat(20) }, committer: { date: '2026-02-01T12:00:00Z' } } } });
  commit(baseSha, '71'.repeat(20), { 'src/user.ts': USER, 'src/handler.ts': handler('id') });
  commit(headSha, '81'.repeat(20), { 'src/user.ts': USER, 'src/handler.ts': handler('id.trim()') });
  serve(`/compare/${baseSha}...${headSha}`, {
    status: 'ahead', base_commit: { sha: baseSha }, merge_base_commit: { sha: baseSha }, commits: [{ sha: headSha }],
    files: [{ filename: 'src/handler.ts', status: 'modified', sha: blob(handler('id.trim()')), patch: '@@ -1,3 +1,3 @@\n import { lookupUser } from "./user";\n \n-export const handle = (id: string) => lookupUser(id);\n+export const handle = (id: string) => lookupUser(id.trim());' }]
  });
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'pull_review_admin');
  const admin = WyrdClient.connect({ credential: adminKey });
  const cards = await Cards.connect({ client: admin });
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const base = `${bff.url}/t/${tenant}`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    await connectGithub(page, base);
    const repository = (await declarePolicy(cards, github.host, FULL_NAME, 'reviewed')).name;
    github.setPullRequest(1, 7, baseSha, headSha);
    const set = await (await GithubConnection.connect({ client: admin })).reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, 'reviewed');
    const [member] = set.executions;
    expect((await (await verify.Execution.connect(member, { client: admin })).wait({ timeoutMs: 60_000 })).outcome.verdict).toBe('passed');

    // The pull request lists its one review member; its link opens that execution, and the report entry selects the report and reads details on demand.
    const pull = `${base}/repositories/${repository}/pulls/7`;
    const members = page.getByRole('region', { name: /^Members of review / }).locator('tbody tr');
    await expect
      .poll(async () => {
        server.flushBifrost();
        await page.goto(pull);
        return members.count();
      }, { timeout: 30_000, interval: 500 })
      .toBe(1);
    // The rendered list asks nothing of its members' pages; hovering a member's link loads that exact page, and clicking it reuses that load.
    const destination: string[] = [];
    page.on('request', (request) => new URL(request.url()).pathname.startsWith(`/t/${tenant}/verify/executions/`) && destination.push(new URL(request.url()).pathname));
    await page.reload();
    await expect.poll(() => members.count(), { timeout: 30_000 }).toBe(1);
    expect(destination).toEqual([]);
    const memberLink = members.first().getByRole('link').first();
    await memberLink.hover();
    await expect.poll(() => destination.length).toBe(1);
    expect(destination[0]).toContain(`/verify/executions/${member}`);
    await memberLink.click();
    const memberPage = `${base}/verify/executions/${member}`;
    await page.waitForURL(memberPage);
    await expect.poll(() => page.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('completed');
    expect(destination).toHaveLength(1);
    await page.getByRole('button', { name: 'Code review report', exact: true }).click();
    await page.waitForURL(`${memberPage}?node=report`);
    const report = page.locator('[data-report]');
    await expect.poll(() => report.locator('[data-report-summary]').textContent(), { timeout: 30_000 }).toContain('The handler trims ids but still compares them case-sensitively.');
    expect(await report.locator('[data-count]').evaluateAll((all) => all.map((each) => [each.getAttribute('data-count'), each.querySelector('b')?.textContent]))).toEqual(
      expect.arrayContaining([['high', '1'], ['low', '1']])
    );
    expect(await report.locator('[data-coverage]').getAttribute('data-coverage')).toBe('incomplete');
    expect(await report.textContent()).toContain('Tests were not read.');

    // F-1 opens with its located head line, its evidence and the unapplied replacement beside the retained current line.
    const first = report.locator('[data-finding="F-1"]');
    await first.locator('summary').first().click();
    await page.waitForURL(`${memberPage}?node=report&finding=F-1`);
    const located = first.locator('[data-anchor="location:src/handler.ts:3"]');
    expect(await located.textContent()).toContain('lookupUser(id.trim())');
    expect(await located.locator('[data-language-label]').textContent()).toBe('TypeScript');
    expect(await located.locator('[data-anchor-placement]').textContent()).toBe('changed line');
    expect(await first.locator('[data-anchor="evidence:src/user.ts:2"] [data-anchor-placement]').textContent()).toBe('context');
    expect(await first.locator('[data-anchor="evidence:src/user.ts:2"]').textContent()).toContain('return id;');
    const suggestion = first.locator('[data-suggestion]');
    await suggestion.locator('summary').click();
    expect(await suggestion.getByLabel('Current lines').textContent()).toContain('lookupUser(id.trim())');
    expect(await suggestion.getByLabel('Suggested replacement').textContent()).toContain('id.trim().toLowerCase()');
    expect(await first.locator('[data-on-github]').getAttribute('data-on-github')).toBe('inline');
    const second = report.locator('[data-finding="F-2"]');
    expect(await second.textContent()).toContain('No source location.');
    expect(await second.getAttribute('open')).toBeNull();
    await captureRepositories(page, 'execution-report-pull-request');

    // The raw report value is the step's own JSON.
    await report.locator('[data-raw] > summary').click();
    expect(await report.locator('[data-raw]').textContent()).toContain('"id": "F-2"');

    // The producer step opens the authored review step, and Back to finding returns to F-1 open.
    await report.getByRole('button', { name: 'Producer step · review' }).click();
    await expect.poll(() => page.locator('[data-node="step:review"]').getAttribute('aria-pressed')).toBe('true');
    await page.getByRole('button', { name: 'Back to finding F-1' }).click();
    await page.waitForURL(`${memberPage}?node=report&finding=F-1`);
    await expect.poll(() => page.locator('[data-finding="F-1"]').getAttribute('open')).not.toBeNull();

    // Reload and a copied link keep the same finding open; an unknown finding opens nothing in its place.
    await page.reload();
    await expect.poll(() => page.locator('[data-finding="F-1"]').getAttribute('open'), { timeout: 30_000 }).not.toBeNull();
    await page.getByRole('button', { name: 'Copy link' }).click();
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(`${memberPage}?node=report&finding=F-1`);
    await page.goto(`${memberPage}?node=report&finding=F-9`);
    await expect.poll(() => page.locator('[data-finding-missing]').count(), { timeout: 30_000 }).toBe(1);
    expect(await page.locator('details.finding[data-finding][open]').count()).toBe(0);

    // The pull request on the page returns to the review that admitted it, by its provider identity.
    await page.getByRole('button', { name: `${repository}#7` }).click();
    await page.waitForURL(`${pull}?${new URLSearchParams({ host: github.host, repository_id: '1', set: set.generation })}`);
  } finally {
    await browser.close();
    bff.stop();
  }
});

async function connectGithub(page: Page, base: string) {
  await page.goto(`${base}/settings/integrations/github`);
  await page.getByRole('button', { name: 'Connect GitHub' }).click();
  await page.waitForURL(/\/v1\/integrations\/github\/callback/);
}

/** Choose `role` at the `kind`/`name` Card family in the grant fields inside `form`. */
async function chooseFamilyGrant(form: ReturnType<Page['locator']>, role: string, kind: string, name: string) {
  // The invitation lists Roles as choices; the account drawer offers one select.
  if (await form.getByRole('group', { name: 'Role', exact: true }).count()) await form.getByRole('radio', { name: new RegExp(`^${role}\\b`) }).check();
  else await form.getByLabel('Role', { exact: true }).selectOption(role);
  await form.getByLabel('Applies to').selectOption('card_family');
  await form.getByLabel('Card kind').selectOption(kind);
  await form.getByLabel('Card name').fill(name);
}

/** Open one account's drawer from its Settings list, by the name the list shows. */
async function openAccount(page: Page, name: string) {
  await page.getByRole('link', { name: new RegExp(`^${name}\\b`) }).first().click();
  const drawer = page.getByRole('dialog', { name });
  await drawer.waitFor();
  return drawer;
}

/** Open the invitation drawer on Settings → People. */
async function openInvite(page: Page) {
  await page.getByRole('link', { name: 'Invite people' }).click();
  return page.getByRole('form', { name: 'Invite people' });
}

reviewing('Alice is given payments in Settings and sees only payments in her browser, CLI and SDK, then gains and loses ledger without signing in again', async ({ server }) => {
  const github = server.githubApp;
  /** The head commits of the payments and ledger pull requests. */
  const HEAD = 'a1'.repeat(20);
  const LEDGER_HEAD = 'a2'.repeat(20);
  github.addInstallation(101, [
    { id: 1, fullName: 'acme/payments' },
    { id: 2, fullName: 'acme/ledger' }
  ]);
  github.addUser('octo', [101]);
  github.signIn('octo');
  github.installTarget(101);
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'access_ui_admin');
  const admin = WyrdClient.connect({ credential: adminKey });
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const base = `${bff.url}/t/${tenant}`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    await connectGithub(page, base);
    await cards.declareFromPath(fixture('cards/verify_in_real_time/answer-check.yaml'));
    // Each Repository is gated on CI results published after its review starts, so its review retains evidence and produces a result.
    await cards.declareFromPath(fixture('cards/deferred_evidence/ci-gate.yaml'));
    const paymentsCard = await declarePolicy(cards, github.host, 'acme/payments', 'gated');
    const ledger = await declarePolicy(cards, github.host, 'acme/ledger', 'gated');
    github.setPullRequest(1, 7, 'b1'.repeat(20), HEAD);
    github.setPullRequest(2, 9, 'b2'.repeat(20), LEDGER_HEAD);
    expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'opened')).toBe(202);
    expect(github.deliverPullRequest(server.baseUrl, 101, 2, 9, 'opened')).toBe(202);

    // Settings leads to People. The administrator invites a user with viewer at the payments family: no IdP, no tenant-wide default.
    await page.goto(`${base}/settings`);
    await page.getByRole('link', { name: /^People\b/ }).click();
    await page.waitForURL(`${base}/settings/people`);
    const invite = await openInvite(page);
    await invite.getByLabel('Email addresses').fill('alice@example.test\ncarol@example.test');
    await chooseFamilyGrant(invite, 'viewer', 'Repository', 'payments');
    await page.getByRole('button', { name: 'Send invitations' }).click();
    const links = page.locator('[data-secret]');
    await expect.poll(() => links.count()).toBe(2);
    await expect.poll(() => page.getByText('Wyrd does not email invitations until an operator configures a mail relay.').count()).toBe(1);
    const aliceLink = (await links.first().textContent()) ?? '';
    expect(aliceLink.startsWith(`${base}/signup#invitation=`)).toBe(true);
    // The drawer keeps the links until the administrator closes it.
    await page.keyboard.press('Escape');
    await page.getByRole('dialog', { name: 'Invite people' }).waitFor({ state: 'detached' });
    await page.getByRole('group', { name: 'Filter' }).getByRole('link', { name: /^Invited/ }).click();
    const pending = page.getByRole('region', { name: 'Pending invitations' });
    await expect.poll(() => pending.getByRole('row', { name: /carol@example\.test/ }).textContent()).toContain('Not emailed');

    // Alice opens her copied link and sets her own password; the server created her account and exactly the invited binding.
    const password = strongPassword();
    const alice = await (await browser.newContext()).newPage();
    await alice.goto(aliceLink);
    await expect.poll(() => alice.getByLabel('Invitation code').inputValue()).toHaveLength(43);
    await alice.getByLabel('Username').fill('alice');
    await alice.getByLabel('Password').fill(password);
    await alice.getByRole('button', { name: 'Create account' }).click();
    await alice.waitForURL(base);
    const account = (await principals.list({ kind: 'user' })).principals.find((principal) => principal.name === 'alice' || principal.email === 'alice');
    if (!account) throw new Error('the server lists no alice');
    const payments = { card: { family: { kind: 'Repository', name: 'payments' } } };
    expect((await principals.bindings({ principal_id: account.principal_id })).bindings).toMatchObject([
      { subject: { principal: { id: account.principal_id, kind: 'user' } }, role: 'viewer', scope: payments, source: 'direct' }
    ]);

    // People shows the same account, role and scope the server holds, removable because it is direct.
    await page.goto(`${base}/settings/people`);
    const grants = (await openAccount(page, 'alice')).locator('[data-binding]');
    await expect.poll(() => grants.count()).toBe(1);
    const row = (await grants.first().textContent()) ?? '';
    for (const text of ['viewer', 'Repository/payments', 'every version, including future ones', 'Remove']) expect(row).toContain(text);

    // The tenant's own administrative account is not offered in People, and a direct request to remove its admin binding is refused.
    server.tenantAdminKey();
    const admins = (await principals.bindings({ role: 'admin' })).bindings;
    const listed = new Set((await principals.list({})).principals.map((principal) => principal.principal_id));
    const [held] = admins.filter((binding) => 'principal' in binding.subject && !listed.has(binding.subject.principal.id));
    const refused = await page.request.post(`${base}/settings/people?/unbind`, { form: { bindingId: held.id }, headers: { origin: bff.url } });
    expect(await refused.json()).toMatchObject({ type: 'failure', status: 400 });
    expect((await principals.bindings({ role: 'admin' })).bindings.map((binding) => binding.id)).toContain(held.id);

    // Alice signs in with her username and password. Her Repositories index holds payments and nothing of ledger.
    const her = await (await browser.newContext()).newPage();
    await her.goto(`${base}/login`);
    await her.getByLabel('Username').fill('alice');
    await her.getByLabel('Password').fill(password);
    await her.getByRole('button', { name: 'Sign in', exact: true }).click();
    await her.waitForURL(base);
    await her.goto(`${base}/repositories`);
    const index = her.getByRole('region', { name: 'Repositories', exact: true });
    await expect.poll(() => index.locator('tbody tr').count()).toBe(1);
    expect(await index.textContent()).toContain('payments');
    expect(await her.locator('main').textContent()).not.toContain('ledger');

    // The ledger Repository she was not granted reads as no such Card, and GitHub setup and People administration are refused.
    await her.goto(`${base}/repositories/ledger?version=${ledger.version}`);
    expect(await her.locator('main').textContent()).toContain('WYRD_REGISTRY_404_CARD_NOT_FOUND');
    await her.goto(`${base}/settings/integrations/github`);
    expect(await her.locator('main').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    await her.goto(`${base}/settings/people`);
    expect(await her.locator('main').textContent()).toContain("You can't administer people in this workspace");
    expect(await her.getByRole('form').count()).toBe(0);

    // She starts a CLI login in a terminal and approves its code in the browser she is signed in to: no provider is involved.
    const config = mkdtempSync(join(tmpdir(), 'wyrd-ui-alice-'));
    const cliEnv = { ...process.env, WYRD_CONFIG_HOME: config, WYRD_API_KEY: '', WYRD_TENANT: tenant, WYRD_SERVER_URL: server.baseUrl };
    const login = spawn(join(REPO, 'target/debug/wyrd'), ['auth', 'login', '--server', server.baseUrl, '--tenant', tenant, '--no-browser'], { env: cliEnv });
    let terminal = '';
    login.stderr.on('data', (chunk: Buffer) => (terminal += chunk.toString()));
    const finished = new Promise<number | null>((done) => login.on('close', done));
    await vi.waitFor(() => expect(terminal).toMatch(/\/auth\/device\?\S*user_code=/), { timeout: 30_000 });
    const verification = new URL(/https?:\/\/\S+\/auth\/device\?\S+/.exec(terminal)![0]);
    await her.goto(`${bff.url}${verification.pathname}${verification.search}`);
    await her.getByRole('button', { name: 'Approve and sign in' }).click();
    await expect.poll(() => her.getByRole('heading').textContent()).toBe('Login approved');
    expect(await finished, terminal).toBe(0);

    // The terminal's login and the SDK that reads it carry the same grant: payments only.
    const terminalList = execFileSync(join(REPO, 'target/debug/wyrd'), ['list', '--kind', 'Repository'], { env: cliEnv }).toString();
    expect(terminalList).toContain('payments');
    expect(terminalList).not.toContain('ledger');
    vi.stubEnv('WYRD_CONFIG_HOME', config);
    vi.stubEnv('WYRD_API_KEY', undefined);
    vi.stubEnv('WYRD_TENANT', tenant);
    const hers = await Cards.connect({ client: WyrdClient.connect() });
    expect((await hers.list({ kind: 'Repository' })).items.map((card) => card.name)).toEqual(['payments']);
    await expect(hers.get(ledger)).rejects.toMatchObject({ code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' });

    // Each pull request left one retained review: one execution, the only member of its generation. The administrator reads both.
    const REVIEWS = 'SELECT execution_id, pr_number, repository_id, generation, head_sha FROM bifrost.github.pull_request_reviews ORDER BY execution_id';
    const MEMBERS = 'SELECT count(*) AS members FROM bifrost.verification.execution_inputs';
    const Review = z.object({ execution_id: z.string(), pr_number: z.coerce.number(), repository_id: z.string(), generation: z.string(), head_sha: z.string() });
    const Members = z.object({ members: z.coerce.number() });
    const everything = await Bifrost.connect({ client: admin });
    let reviews: z.infer<typeof Review>[] = [];
    await expect
      .poll(
        async () => {
          server.flushBifrost();
          reviews = await everything.sql(REVIEWS, [], Review);
          return reviews.map((review) => review.pr_number).sort();
        },
        { timeout: 30_000, interval: 500 }
      )
      .toEqual([7, 9]);
    const review = reviews.find((found) => found.pr_number === 7)!;
    const hidden = reviews.find((found) => found.pr_number === 9)!;
    expect(review).toMatchObject({ repository_id: '1', head_sha: HEAD });
    expect(await everything.sql(MEMBERS, [], Members)).toEqual([{ members: 2 }]);
    /** What a reader of payments alone is answered for one member execution: its pull request, or no such execution. */
    const member = { execution_id: review.execution_id, status: 'pending' as string, pull_request: { number: 7, repository_id: '1', head: { sha: HEAD } } };
    const absent = 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND';

    // CI publishes each pull request's results; both reviews resume, pass and retain that evidence, their result and its requirement outcomes.
    const evidence = await verify.Evidence.connect({ client: admin });
    const published = { payments: await evidence.publish('ci', { status: 'green', for: 'acme/payments' }, { repository: 'acme/payments', commit: HEAD }), ledger: await evidence.publish('ci', { status: 'green', for: 'acme/ledger' }, { repository: 'acme/ledger', commit: LEDGER_HEAD }) };
    const RESULTS = 'SELECT execution_id, verdict FROM bifrost.verification.results';
    const EVIDENCE = `SELECT evidence_id, value -> 'value' ->> 'for' AS repository FROM bifrost.verification.evidence`;
    const OUTCOMES = 'SELECT execution_id, output FROM bifrost.verification.execution_outputs';
    const Result = z.object({ execution_id: z.string(), verdict: z.string() });
    const Evidence = z.object({ evidence_id: z.string(), repository: z.string() });
    const Outcome = z.object({ execution_id: z.string(), output: z.object({ requirements: z.array(z.object({ id: z.string(), outcome: z.string(), actual: z.unknown() })) }) });
    const produced = ['results', 'evidence', 'execution_outputs'];
    const counted = (reader: Bifrost) => Promise.all(produced.map(async (table) => (await reader.sql(`SELECT count(*) AS members FROM bifrost.verification.${table}`, [], Members))[0].members));
    await expect
      .poll(
        async () => {
          server.flushBifrost();
          return counted(everything);
        },
        { timeout: 30_000, interval: 500 }
      )
      .toEqual([2, 2, 2]);
    expect((await everything.sql(EVIDENCE, [], Evidence)).map((row) => row.repository).sort()).toEqual(['acme/ledger', 'acme/payments']);
    member.status = 'completed';

    // Her SDK reads the payments review set and its evidence, counts one member, and finds nothing on a later page: ledger adds no row, count or page.
    const herData = await Bifrost.connect({ client: WyrdClient.connect() });
    expect(await herData.sql(REVIEWS, [], Review)).toEqual([review]);
    expect(await herData.sql(MEMBERS, [], Members)).toEqual([{ members: 1 }]);
    expect(await herData.sql(`${REVIEWS} LIMIT 10 OFFSET 1`, [], Review)).toEqual([]);
    expect(await herData.sql("SELECT inputs -> 'head' ->> 'sha' AS head FROM bifrost.verification.execution_inputs", [], z.object({ head: z.string() }))).toEqual([{ head: HEAD }]);
    // The produced review is hers to read too: the payments result, the evidence CI published for it and its requirement outcome. Ledger's are in no row, count or page, nor found by their ids.
    expect(await herData.sql(RESULTS, [], Result)).toEqual([{ execution_id: review.execution_id, verdict: 'passed' }]);
    expect(await herData.sql(EVIDENCE, [], Evidence)).toEqual([{ evidence_id: published.payments.evidence_id, repository: 'acme/payments' }]);
    expect(await herData.sql(OUTCOMES, [], Outcome)).toEqual([{ execution_id: review.execution_id, output: { requirements: [{ id: 'green', outcome: 'passed', actual: 'green' }] } }]);
    expect(await counted(herData)).toEqual([1, 1, 1]);
    for (const hiddenRead of [`${RESULTS} LIMIT 10 OFFSET 1`, `${EVIDENCE} LIMIT 10 OFFSET 1`, `${RESULTS} WHERE execution_id = '${hidden.execution_id}'`, `${OUTCOMES} WHERE execution_id = '${hidden.execution_id}'`, `${EVIDENCE} WHERE evidence_id = '${published.ledger.evidence_id}'`]) {
      expect(await herData.sql(hiddenRead, [], z.unknown()), hiddenRead).toEqual([]);
    }

    // Her terminal reads the same set, opens its member, and is told ledger's execution does not exist.
    const terminalRun = (args: string[]) => execFileSync(join(REPO, 'target/debug/wyrd'), args, { env: cliEnv, stdio: ['ignore', 'pipe', 'pipe'] }).toString();
    expect(terminalRun(['query', '--sql', REVIEWS]).trim().split('\n').map((line) => Review.parse(JSON.parse(line)))).toEqual([review]);
    expect(JSON.parse(terminalRun(['query', '--sql', MEMBERS]))).toEqual({ members: 1 });
    expect(terminalRun(['query', '--sql', EVIDENCE]).trim().split('\n').map((line) => JSON.parse(line))).toEqual([{ evidence_id: published.payments.evidence_id, repository: 'acme/payments' }]);
    expect(JSON.parse(terminalRun(['execution', 'status', '--execution-id', review.execution_id]))).toMatchObject(member);
    expect(() => terminalRun(['execution', 'status', '--execution-id', hidden.execution_id])).toThrow(absent);

    // The Python SDK reading her saved login is answered the same member and count.
    const python = execFileSync(
      join(REPO, 'sdks/wyrd-sdk-python/.venv/bin/python'),
      ['-c', 'import json, sys\nfrom wyrd.bifrost import Bifrost\nreader = Bifrost.connect()\nprint(json.dumps([reader.sql(query).to_arrow().to_pylist() for query in sys.argv[1:]]))', "SELECT execution_id FROM bifrost.verification.execution_inputs WHERE origin = 'pull_request'", MEMBERS, RESULTS],
      { env: cliEnv }
    ).toString();
    expect(JSON.parse(python)).toEqual([[{ execution_id: review.execution_id }], [{ members: 1 }], [{ execution_id: review.execution_id, verdict: 'passed' }]]);

    // An MCP host signed in as her reads the same set and member, and is refused ledger's execution.
    const mcp = new Client({ name: 'wyrd-ui-journey', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
    await mcp.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: WyrdClient.connect().httpAuth }));
    const tool = async (name: string, args: Record<string, unknown>) => (await mcp.callTool({ name, arguments: args })).structuredContent;
    expect(await tool('bifrost.query', { sql: REVIEWS })).toMatchObject({ rows: [[review.execution_id, expect.anything(), '1', review.generation, HEAD]], terminal: { row_count: 1 } });
    expect(await tool('bifrost.query', { sql: MEMBERS })).toMatchObject({ rows: [[1]] });
    expect(await tool('bifrost.query', { sql: RESULTS })).toMatchObject({ rows: [[review.execution_id, 'passed']], terminal: { row_count: 1 } });
    expect(await tool('verification.get_execution', { execution_id: review.execution_id })).toMatchObject(member);
    await expect(tool('verification.get_execution', { execution_id: hidden.execution_id })).rejects.toThrow(absent);
    await mcp.close();

    // In her browser the payments Repository lists that one execution, and its row opens the member: completed, owned by payments.
    await her.goto(`${base}/repositories/payments?version=${paymentsCard.version}`);
    const activity = her.getByRole('region', { name: 'Verification activity', exact: true }).locator('tbody tr');
    await expect.poll(() => activity.count(), { timeout: 30_000 }).toBe(1);
    // The row names its pull request, which opens the exact review that admitted it by provider identity: one member, passed, and nothing of ledger.
    const identity = new URLSearchParams({ host: github.host, repository_id: '1' });
    const pinned = `${base}/repositories/payments/pulls/7?${identity}`;
    await activity.first().getByRole('button', { name: 'payments#7' }).click();
    await her.waitForURL(`${pinned}&set=${review.generation}`);
    const setMembers = her.getByRole('region', { name: /^Members of review / }).locator('tbody tr');
    await expect.poll(() => setMembers.count(), { timeout: 30_000 }).toBe(1);
    expect(await setMembers.first().textContent()).toContain('passed');
    expect(await her.locator('main').textContent()).not.toContain('ledger');
    // Ledger's pull request, which she was not granted, reads exactly as one of a Repository that does not exist.
    const noSet = async (repository: string) => {
      await her.goto(`${base}/repositories/${repository}/pulls/9`);
      await expect.poll(() => her.locator('main').textContent()).toContain('WYRD_SPEC_404_NOT_FOUND');
      return ((await her.locator('main').textContent()) ?? '').replaceAll(repository, '');
    };
    expect(await noSet('ledger')).toBe(await noSet('nosuch'));
    // The member of the payments review opens as its own execution: completed, owned by payments.
    await her.goto(pinned);
    await setMembers.first().getByRole('link').first().click();
    await her.waitForURL(`${base}/verify/executions/${review.execution_id}`);
    await expect.poll(() => her.locator('[data-execution-status]').getAttribute('data-execution-status')).toBe('completed');
    // Without the Verifier's definition she still selects the recorded requirement; a reload keeps it selected and Back returns to the same review set.
    const recorded = her.getByRole('group', { name: 'Recorded without the definition' });
    await recorded.getByRole('button', { name: /Requirement green/ }).click();
    await her.waitForURL(/node=req(%3A|:)green/);
    await her.reload();
    await expect.poll(() => recorded.getByRole('button', { name: /Requirement green/ }).getAttribute('aria-pressed')).toBe('true');
    expect(await her.locator('main').textContent()).toContain('Recorded judgment');
    expect(await her.locator('[data-node]').count()).toBe(0);
    await her.goBack();
    await her.goBack();
    await her.waitForURL(pinned);
    await expect.poll(() => setMembers.count()).toBe(1);
    await her.goForward();
    await her.waitForURL(`${base}/verify/executions/${review.execution_id}`);
    // The Verifier that review ran is a Card she was not granted: its definition is refused on the member's page, by its own link and to her SDK, while the administrator reads it.
    const verifier = { kind: 'Verifier', name: 'ci-gate', version: '1.0.0' } as const;
    await cards.get(verifier);
    await expect.poll(() => her.locator('main').textContent()).toContain('Verifier definition: No card matches the supplied identity');
    await her.goto(`${base}/cards/detail?kind=Verifier&name=ci-gate&version=1.0.0`);
    await expect.poll(() => her.locator('main').textContent()).toContain('WYRD_REGISTRY_404_CARD_NOT_FOUND');
    await expect(hers.get(verifier)).rejects.toMatchObject({ code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' });
    // Verify lists the payments execution alone, and ledger's execution opened by its link reads exactly as one that never existed.
    await her.goto(`${base}/verify`);
    const inVerify = her.getByRole('region', { name: 'executions rows' }).locator('tbody tr');
    await expect.poll(() => inVerify.count(), { timeout: 30_000 }).toBe(1);
    expect(await inVerify.first().textContent()).toContain('payments');
    expect(await her.locator('main').textContent()).not.toContain('ledger');
    const opened = async (id: string) => {
      await her.goto(`${base}/verify/executions/${id}`);
      await expect.poll(() => her.locator('main').textContent()).toContain(absent);
      return ((await her.locator('main').textContent()) ?? '').replaceAll(id, '');
    };
    expect(await opened(hidden.execution_id)).toBe(await opened(`${hidden.execution_id.slice(0, -4)}0000`));

    // Alice follows a link to ledger. The page offers a request to copy: her account, the tenant, the action and the link she opened. Copying sends nothing.
    await her.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    const copied = async (url: string) => {
      await her.goto(url);
      const sent: string[] = [];
      // The page's own static script and style files may still be loading; anything else would be a message leaving the browser.
      const record = (request: { url(): string }) => request.url().includes('/_app/immutable/') || sent.push(request.url());
      her.on('request', record);
      await her.getByRole('button', { name: 'Copy access request' }).click();
      await expect.poll(() => her.getByRole('button', { name: 'Copied' }).count()).toBe(1);
      her.off('request', record);
      expect(sent).toEqual([]);
      return her.evaluate(() => navigator.clipboard.readText());
    };
    const request = (target: string) =>
      ['Wyrd access request', 'Account: alice', `Tenant: ${tenant}`, 'Requested action: Read this Repository', `Target: ${target}`, 'Please grant this in Settings → Access, or tell me if the target is wrong.'].join('\n');
    const ledgerUrl = `${base}/repositories/ledger?version=${ledger.version}`;
    expect(await copied(ledgerUrl)).toBe(request(ledgerUrl));
    // A Repository that does not exist gets the same problem code and the same request, differing only by the link she typed.
    const unknownUrl = `${base}/repositories/nosuch?version=${ledger.version}`;
    expect(await copied(unknownUrl)).toBe(request(unknownUrl));
    expect(await her.locator('main').textContent()).toContain('WYRD_REGISTRY_404_CARD_NOT_FOUND');

    // The administrator grants ledger over HTTP. Alice's same browser session, CLI login and SDK client gain it without signing in again.
    await principals.bind({ subject: { principal: { id: account.principal_id, kind: 'user' } }, role: 'viewer', scope: { card: { family: { kind: 'Repository', name: 'ledger' } } } });
    const ledgerInBrowser = async () => {
      await her.goto(ledgerUrl);
      return !((await her.locator('main').textContent()) ?? '').includes('WYRD_REGISTRY_404_CARD_NOT_FOUND');
    };
    const ledgerInSdk = () => hers.get(ledger).then(() => true, () => false);
    const ledgerInCli = () => execFileSync(join(REPO, 'target/debug/wyrd'), ['list', '--kind', 'Repository'], { env: cliEnv }).toString().includes('ledger');
    await expect.poll(ledgerInBrowser, { timeout: 30_000 }).toBe(true);
    await expect.poll(ledgerInSdk, { timeout: 30_000 }).toBe(true);
    await expect.poll(ledgerInCli, { timeout: 30_000 }).toBe(true);
    // The same grant opens ledger's review set in the session she already has.
    await her.goto(`${base}/repositories/ledger/pulls/9`);
    await expect.poll(() => her.getByRole('region', { name: /^Members of review / }).locator('tbody tr').count(), { timeout: 30_000 }).toBe(1);

    // The administrator removes that binding in People. Alice loses ledger everywhere and keeps payments.
    await page.goto(`${base}/settings/people`);
    await openAccount(page, 'alice');
    await page.getByRole('button', { name: 'Remove viewer at Repository/ledger · every version, including future ones from alice' }).click();
    await expect.poll(() => grants.count()).toBe(1);
    await expect.poll(ledgerInBrowser, { timeout: 30_000 }).toBe(false);
    await expect.poll(ledgerInSdk, { timeout: 30_000 }).toBe(false);
    await expect.poll(ledgerInCli, { timeout: 30_000 }).toBe(false);
    await her.goto(`${base}/repositories/ledger/pulls/9`);
    await expect.poll(() => her.locator('main').textContent(), { timeout: 30_000 }).toContain('WYRD_SPEC_404_NOT_FOUND');
    expect((await hers.list({ kind: 'Repository' })).items.map((card) => card.name)).toEqual(['payments']);

    // The administrator requests a fresh review of payments #7. Her pull request link follows the new set; the first set stays listed.
    const rerequested = await (await GithubConnection.connect({ client: admin })).reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, 'alice-rerequest');
    const setRows = her.getByRole('navigation', { name: 'Reviews of #7' }).getByRole('link');
    await expect
      .poll(
        async () => {
          server.flushBifrost();
          await her.goto(`${base}/repositories/payments/pulls/7`);
          return setRows.count();
        },
        { timeout: 30_000, interval: 500 }
      )
      .toBe(2);
    expect(await setRows.first().getAttribute('aria-current')).toBe('true');
    expect(await setRows.first().textContent()).toContain('latest');
    await captureRepositories(her, 'pull-latest');
    // A set row reads as body text, as the heading does, not in the link colour.
    const textColour = (locator: Locator) => locator.evaluate((element) => getComputedStyle(element).color);
    expect(await textColour(setRows.first().locator('span').first())).toBe(await textColour(her.getByRole('heading', { level: 1 })));
    // She selects the earlier review: the URL pins it, a reload stays on it, and its member is the first review's execution.
    const earlierSet = `${pinned}&set=${review.generation}`;
    await setRows.nth(1).click();
    await her.waitForURL(earlierSet);
    await her.reload();
    await expect.poll(() => her.getByRole('status').textContent()).toContain('You are viewing earlier review');
    await captureRepositories(her, 'pull-pinned');
    expect(rerequested.generation).not.toBe(review.generation);
    await her.getByRole('region', { name: /^Members of review / }).locator('tbody tr').first().getByRole('link').first().click();
    await her.waitForURL(`${base}/verify/executions/${review.execution_id}`);
    // The member names its pull request and leads back to its own set, not the latest; Back returns there too.
    await her.getByRole('button', { name: 'payments#7' }).click();
    await her.waitForURL(earlierSet);
    await her.goBack();
    await her.goBack();
    await her.waitForURL(earlierSet);
    await expect.poll(() => setRows.nth(1).getAttribute('aria-current')).toBe('true');

    // Her browser holds no credential a script can read.
    expect(await her.evaluate(() => `${document.cookie} ${JSON.stringify(localStorage)} ${JSON.stringify(sessionStorage)}`)).not.toMatch(/wyrd_session|eyJ|wyrd_[a-z]+_[A-Za-z0-9]{16}/);
    // An administrator signed in with the tenant's API key is named as that, never by its principal id.
    expect(await page.locator('.me .who b').textContent()).toBe('API key');
    await captureAdmin(page, `${base}/settings`, ['people', 'people?filter=invited', 'people?drawer=invite', 'service-accounts', 'roles', 'roles?open=viewer', 'sign-in', 'sign-in?setup=1', 'secrets', 'integrations']);
    await captureAdmin(her, `${base}/settings`, ['account'], 'user');
  } finally {
    vi.unstubAllEnvs();
    await browser.close();
    bff.stop();
  }
});

reviewing('a pinned earlier review set member keeps its recorded GitHub delivery in the browser through reload, copy link and Back while the pull request moves on', async ({ server }) => {
  // Setup: a Repository with a long name runs `ci-gate` on pull request 7. Head A is reviewed; head B supersedes it before it starts and passes once CI publishes.
  const github = server.githubApp;
  const FULL_NAME = 'acme/settlement-reconciliation-and-refund-eligibility';
  github.addInstallation(101, [{ id: 1, fullName: FULL_NAME }]);
  github.addUser('octo', [101]);
  github.signIn('octo');
  github.installTarget(101);
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'pinned_delivery_admin');
  const admin = WyrdClient.connect({ credential: adminKey });
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  // A loopback hop to the server whose read of one execution can answer as an unavailable or failing server would.
  let fault: { path: string; status: number; code: string; title: string } | undefined;
  const hop = createHttpServer((req, res) => {
    if (fault && req.method === 'GET' && req.url?.split('?')[0] === fault.path)
      return void res.writeHead(fault.status, { 'content-type': 'application/problem+json' }).end(JSON.stringify({ type: 'about:blank', title: fault.title, status: fault.status, code: fault.code, detail: fault.title }));
    const upstream = httpRequest(new URL(req.url ?? '/', server.baseUrl), { method: req.method, headers: req.headers }, (answer) => {
      res.writeHead(answer.statusCode ?? 502, answer.headers);
      answer.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    const chunks: Buffer[] = [];
    req.on('data', (chunk: Buffer) => chunks.push(chunk));
    req.on('end', () => upstream.end(Buffer.concat(chunks)));
  });
  await new Promise<void>((resolve) => hop.listen(0, '127.0.0.1', resolve));
  buildUi();
  const bff = await startBff(`http://127.0.0.1:${(hop.address() as { port: number }).port}`);
  const browser = await chromium.launch();
  try {
    const base = `${bff.url}/t/${tenant}`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    await connectGithub(page, base);
    await cards.declareFromPath(fixture('cards/deferred_evidence/ci-gate.yaml'));
    const repository = (await declarePolicy(cards, github.host, FULL_NAME, 'gated')).name;
    const connection = await GithubConnection.connect({ client: admin });
    const review = (key: string) => connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, key);
    github.setPullRequest(1, 7, 'b1'.repeat(20), 'a1'.repeat(20));
    const earlier = await review('pinned-earlier');
    github.setPullRequest(1, 7, 'b1'.repeat(20), 'b3'.repeat(20));
    const later = await review('pinned-later');
    const [member] = earlier.executions;
    const newer = await verify.Execution.connect(later.executions[0], { client: admin });
    await vi.waitFor(async () => expect((await newer.status()).waiting).toContain('ci'), { timeout: 30_000, interval: 200 });
    await (await verify.Evidence.connect({ client: admin })).publish('ci', { status: 'green' }, { repository: FULL_NAME, commit: 'b3'.repeat(20) });
    expect((await newer.wait({ timeoutMs: 30_000 })).outcome.verdict).toBe('passed');
    await vi.waitFor(async () => expect((await newer.status()).github_delivery).toEqual({ status: 'delivered' }), { timeout: 30_000, interval: 200 });
    const before = await (await verify.Execution.connect(member, { client: admin })).status();
    expect([before.status, before.github_delivery]).toEqual(['cancelled', { status: 'pending' }]);

    // The member's scheduling row is removed. A reader holds viewer on this Repository's family only: no Verifier or GitHub configuration grant.
    server.removeSettledExecutionRow(member);
    server.flushBifrost();
    const viewerKey = async (name: string, family: string) =>
      (await principals.createServicePrincipal({ name, assignments: [{ role: 'viewer', scope: { card: { family: { kind: 'Repository', name: family } } } }] })).credential;
    const her = await signIn(browser, bff.url, tenant, await viewerKey('pinned-reader', repository));
    await her.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    const pull = `${base}/repositories/${repository}/pulls/7`;
    const plain = `${pull}?${new URLSearchParams({ host: github.host, repository_id: '1' })}`;
    const pinned = `${plain}&set=${earlier.generation}`;
    const memberPage = `${base}/verify/executions/${member}`;
    const setRows = her.getByRole('navigation', { name: 'Reviews of #7' }).getByRole('link');
    const members = her.getByRole('region', { name: /^Members of review / }).locator('tbody tr');
    const delivery = her.locator('[data-github-delivery]');
    /** The member page shows the execution's own recorded status and delivery: cancelled, pending, never queued. */
    const showsRecorded = async (on: Page = her) => {
      await expect.poll(() => on.locator('[data-execution-status]').getAttribute('data-execution-status'), { timeout: 30_000 }).toBe('cancelled');
      expect(await on.locator('[data-github-delivery]').getAttribute('data-github-delivery')).toBe('pending');
      expect(await on.locator('[data-github-delivery]').textContent()).not.toContain('queued');
      expect(await on.getByRole('note', { name: 'Execution error' }).textContent()).toContain('Execution error');
      expect(await on.locator('main').textContent()).toContain(`${repository}#7`);
    };

    // She opens the pull request by its Repository name: it resolves to the provider identity once, and the latest review is current.
    await expect
      .poll(
        async () => {
          server.flushBifrost();
          await her.goto(pull);
          return setRows.count();
        },
        { timeout: 30_000, interval: 500 }
      )
      .toBe(2);
    expect(her.url()).toBe(plain);
    expect(await setRows.first().getAttribute('aria-current')).toBe('true');
    // She selects the earlier review, then its member.
    await setRows.nth(1).click();
    await her.waitForURL(pinned);
    await expect.poll(() => her.getByRole('status').textContent()).toContain('You are viewing earlier review');
    await expect.poll(() => members.count()).toBe(1);
    await captureRepositories(her, 'pull-pinned-delivery');
    await members.first().getByRole('link').first().click();
    await her.waitForURL(memberPage);
    await showsRecorded();
    await captureRepositories(her, 'execution-pinned-delivery');

    // While her page is open the pull request receives a new head. Refresh, reload and a copied link all keep the same execution and delivery.
    github.setPullRequest(1, 7, 'b1'.repeat(20), 'c4'.repeat(20));
    expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'synchronize')).toBe(202);
    await her.getByRole('button', { name: 'Refresh' }).click();
    await showsRecorded();
    await her.reload();
    await showsRecorded();
    await her.getByRole('button', { name: 'Copy link' }).click();
    const copied = await her.evaluate(() => navigator.clipboard.readText());
    expect(copied).toBe(memberPage);
    const another = await her.context().newPage();
    await another.goto(copied);
    await showsRecorded(another);
    await another.close();
    // Back returns to the earlier set, still pinned, though the plain link now follows the newest head.
    await her.goBack();
    await her.waitForURL(pinned);
    await expect.poll(() => setRows.count(), { timeout: 30_000 }).toBe(3);
    await expect.poll(() => setRows.nth(2).getAttribute('aria-current')).toBe('true');
    await expect.poll(() => members.count()).toBe(1);

    // From the keyboard alone: the member link opens on Enter, the pull request link on the page returns to its own pinned set.
    expect(await tabsTo(her, members.first().getByRole('link').first())).toBe(true);
    await her.keyboard.press('Enter');
    await her.waitForURL(memberPage);
    await showsRecorded();
    await her.getByRole('button', { name: `${repository}#7` }).focus();
    await her.keyboard.press('Enter');
    await her.waitForURL(pinned);

    // On a phone by touch: the same pinned set and member, with nothing pushed off the side of the screen.
    const phone = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
    await phone.addCookies(await her.context().cookies());
    const touch = await phone.newPage();
    await touch.goto(pinned);
    const touchRegion = touch.getByRole('region', { name: /^Members of review / });
    const touchMembers = touchRegion.locator('tbody tr');
    await expect.poll(() => touchMembers.count(), { timeout: 30_000 }).toBe(1);
    // The members table scrolls inside its labeled region, which ends inside the screen; the keyboard reaches it, and its last column scrolls into view.
    expect(await touch.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
    const edge = (await touchRegion.boundingBox())!;
    expect(edge.x + edge.width).toBeLessThanOrEqual(390);
    expect(await touchRegion.evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(true);
    expect(await tabsTo(touch, touchRegion)).toBe(true);
    await touch.keyboard.press('ArrowRight');
    await expect.poll(() => touchRegion.evaluate((el) => el.scrollLeft)).toBeGreaterThan(0);
    await touchRegion.getByRole('columnheader', { name: 'Verdict' }).scrollIntoViewIfNeeded();
    const verdict = (await touchRegion.getByRole('columnheader', { name: 'Verdict' }).boundingBox())!;
    expect([verdict.x >= edge.x, verdict.x + verdict.width <= edge.x + edge.width + 1]).toEqual([true, true]);
    await touchMembers.first().getByRole('link').first().tap();
    await touch.waitForURL(memberPage);
    await showsRecorded(touch);
    expect(await touch.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
    await phone.close();

    // While the server cannot show the execution's retained records, the page says so with its problem and shows no delivery; a failing server likewise. Neither is a provider outcome.
    for (const [state, status, code, title] of [
      ['unavailable', 503, 'WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE', 'Query visibility unavailable'],
      ['error', 500, 'WYRD_SPEC_500_INTERNAL', 'Internal error']
    ] as const) {
      fault = { path: `/v1/verification/executions/${member}`, status, code, title };
      await her.goto(memberPage);
      await expect.poll(() => her.locator('main').textContent(), { timeout: 30_000 }).toContain(code);
      expect(await delivery.count(), state).toBe(0);
      expect(await her.locator('main').textContent(), state).not.toMatch(/GitHub delivery|failed|queued/);
      await captureRepositories(her, `execution-pinned-${state}`);
    }
    fault = undefined;
    await her.reload();
    await showsRecorded();

    // The newer, delivered execution, for comparison with the approved mock.
    await her.goto(`${base}/verify/executions/${later.executions[0]}`);
    await expect.poll(() => delivery.getAttribute('data-github-delivery'), { timeout: 30_000 }).toBe('delivered');
    await captureRepositories(her, 'execution-delivered');

    // A reader of another Repository family reads the member and the pinned set exactly as ones that never existed, with no provider detail.
    const outsider = await signIn(browser, bff.url, tenant, await viewerKey('pinned-outsider', 'web'));
    const opened = async (id: string) => {
      await outsider.goto(`${base}/verify/executions/${id}`);
      await expect.poll(() => outsider.locator('main').textContent(), { timeout: 30_000 }).toContain('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND');
      return ((await outsider.locator('main').textContent()) ?? '').replaceAll(id, '');
    };
    expect(await opened(member)).toBe(await opened(`${member.slice(0, -4)}0000`));
    expect(await outsider.locator('[data-github-delivery]').count()).toBe(0);
    await outsider.goto(pinned);
    await expect.poll(() => outsider.locator('main').textContent(), { timeout: 30_000 }).toContain('No review is retained for this pull request.');
    expect(await outsider.locator('main').textContent()).not.toMatch(/GitHub delivery|b1b1b1|a1a1a1/);
  } finally {
    await browser.close();
    bff.stop();
    hop.close();
  }
});

test('an administrator manages direct and custom-role grants in People and Roles, sees group grants, and a refused grant saves nothing', async ({ server, ui }) => {
  const tenantKey = 'ui-access';
  const tenant = server.seedTenant(tenantKey);
  const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-access-admin');
  const admin = WyrdClient.connect({ serverUrl: ui.serverUrl, credential: adminKey });
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  const prompt = (await cards.declareFromPath(fixture('cards/gateway_inference/ask-prompt.yaml'))).root;
  const uid = (await cards.get(prompt)).metadata.uid as string;
  const base = `${ui.base}/t/${tenantKey}`;
  const page = await signIn(ui.browser, ui.base, tenantKey, adminKey);
  const context = await ui.browser.newContext();
  try {
    /** Post one access form action directly, as a request that skipped the page's own controls. */
    const post = async (action: string, form: Record<string, string>) =>
      ((await (await page.request.post(`${base}/settings/people?/${action}`, { form, headers: { origin: ui.base } })).json()) as { type: string; status: number });
    await page.goto(`${base}/settings/people`);

    // An invitation that names no scope is refused: nobody is enrolled with a tenant-wide default.
    expect(await post('invite', { recipients: 'bob@example.test', role: 'viewer' })).toMatchObject({ type: 'failure', status: 400 });

    // Bob is invited as viewer of the ask-prompt family and sets his own password.
    const invite = await openInvite(page);
    await invite.getByLabel('Email addresses').fill('bob@example.test');
    await chooseFamilyGrant(invite, 'viewer', 'Prompt', 'ask-prompt');
    await page.getByRole('button', { name: 'Send invitations' }).click();
    const link = page.locator('[data-secret]');
    await expect.poll(() => link.count()).toBe(1);
    const signup = await context.newPage();
    await signup.goto((await link.textContent()) ?? '');
    await signup.getByLabel('Username').fill('bob');
    await signup.getByLabel('Password').fill(strongPassword());
    await signup.getByRole('button', { name: 'Create account' }).click();
    await signup.waitForURL(base);
    const bob = (await principals.list({ kind: 'user', name: 'bob' })).principals[0].principal_id;
    const saved = async () => (await principals.bindings({ principal_id: bob })).bindings.map((binding) => `${binding.role} ${JSON.stringify(binding.scope)}`);
    const family = `viewer ${JSON.stringify({ card: { family: { kind: 'Prompt', name: 'ask-prompt' } } })}`;
    const exact = `viewer ${JSON.stringify({ card: { version: { kind: 'Prompt', name: 'ask-prompt', uid } } })}`;
    expect(await saved()).toEqual([family]);

    // In Bob's drawer the administrator adds one exact version; the drawer tells it apart from the family grant.
    await page.goto(`${base}/settings/people`);
    const drawer = await openAccount(page, 'bob');
    await drawer.getByRole('button', { name: 'Add role' }).click();
    const grant = page.getByRole('form', { name: 'Grant access to bob' });
    const rows = drawer.locator('[data-binding]');
    const refuse = async (role: string, scopeType: string, fill: () => Promise<void>) => {
      await grant.getByLabel('Role', { exact: true }).selectOption(role);
      await grant.getByLabel('Applies to').selectOption(scopeType);
      await fill();
      await grant.getByRole('button', { name: 'Save role' }).click();
      await expect.poll(() => page.getByRole('alert').textContent()).toContain('Nothing was changed');
    };
    await grant.getByLabel('Role', { exact: true }).selectOption('viewer');
    await grant.getByLabel('Applies to').selectOption('card_version');
    await grant.getByLabel('Card kind').selectOption('Prompt');
    await grant.getByLabel('Card name').fill('ask-prompt');
    await grant.getByLabel('Card UID').fill(uid);
    await grant.getByRole('button', { name: 'Save role' }).click();
    await expect.poll(() => rows.count()).toBe(2);
    expect(await rows.allTextContents()).toEqual([expect.stringContaining('every version, including future ones'), expect.stringContaining(`exact version ${uid}`)]);
    expect((await saved()).sort()).toEqual([family, exact].sort());

    // A role that does not apply at the scope, a Card of no such identity, and a malformed name each save nothing.
    await refuse('admin', 'card_family', async () => {
      await grant.getByLabel('Card kind').selectOption('Prompt');
      await grant.getByLabel('Card name').fill('ask-prompt');
    });
    await refuse('viewer', 'card_version', async () => {
      await grant.getByLabel('Card kind').selectOption('Prompt');
      await grant.getByLabel('Card name').fill('ask-prompt');
      await grant.getByLabel('Card UID').fill(crypto.randomUUID());
    });
    await refuse('viewer', 'card_family', async () => {
      await grant.getByLabel('Card kind').selectOption('Prompt');
      await grant.getByLabel('Card name').fill('Not A Name!');
    });
    expect((await saved()).sort()).toEqual([family, exact].sort());

    // Built-in roles offer no edit, and a direct request to change one is refused. A custom role is created from operations.
    await page.goto(`${base}/settings/roles`);
    await expect.poll(() => page.locator('[data-role="viewer"]').textContent()).toContain('built-in');
    expect(await page.getByRole('link', { name: 'Edit viewer' }).count()).toBe(0);
    expect(await post('putRole', { role: 'viewer', operation: 'cards:write' })).toMatchObject({ type: 'failure', status: 400 });
    await page.getByRole('link', { name: 'New role' }).click();
    const create = page.getByRole('form', { name: 'Create a custom role' });
    await create.getByLabel('Name', { exact: true }).fill('prompt_reader');
    await create.getByRole('group', { name: 'cards' }).getByLabel('read').check();
    await page.getByRole('button', { name: 'Create role' }).click();
    await expect.poll(() => page.locator('[data-role="prompt_reader"]').count()).toBe(1);
    expect((await principals.roles()).roles.find((role) => role.name === 'prompt_reader')).toMatchObject({ builtin: false, operations: [{ resource: 'cards', action: 'read' }] });

    // Groups are administered through the SDK. A group holds Bob and the custom role at the family; Bob's drawer names the group as that grant's source and offers no Remove for it.
    const reviewers = await principals.createGroup({ name: 'reviewers' });
    await principals.addGroupMember(reviewers.id, bob);
    await principals.bind({ subject: { group: { id: reviewers.id } }, role: 'prompt_reader', scope: { card: { family: { kind: 'Prompt', name: 'ask-prompt' } } } });
    await page.goto(`${base}/settings/people`);
    await openAccount(page, 'bob');
    await expect.poll(() => rows.count()).toBe(3);
    expect((await rows.allTextContents()).filter((row) => row.includes('Through group reviewers'))).toEqual([expect.stringContaining('prompt_reader')]);
    expect(await drawer.getByRole('button', { name: /^Remove prompt_reader/ }).count()).toBe(0);

    // Removing Bob's direct family grant leaves the group's: the page still shows it, and the server still grants the family read.
    await page.getByRole('button', { name: 'Remove viewer at Prompt/ask-prompt · every version, including future ones from bob' }).click();
    await expect.poll(() => rows.count()).toBe(2);
    expect((await rows.allTextContents()).filter((row) => row.includes('Prompt/ask-prompt · every version, including future ones'))).toEqual([expect.stringContaining('Through group reviewers')]);
    expect((await principals.access(bob)).grants.map((held) => `${held.role} ${held.source.kind}`).sort()).toEqual(['prompt_reader group', 'viewer direct']);
  } finally {
    await context.close();
    await page.context().close();
  }
});

test('Roles and every Role picker reach Roles beyond the first page, and an account drawer pages its grants beside its first page after a change', async ({ server, ui }) => {
  const tenantKey = 'ui-role-pages';
  const tenant = server.seedTenant(tenantKey);
  const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-role-pages-admin');
  const principals = await Principals.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: adminKey }) });
  const READS = [{ resource: 'cards', action: 'read' }] as CardTypes.Operation[];
  // Fifty-five custom Roles sort before every built-in, so `viewer` and the last of them are beyond the first page.
  const names = Array.from({ length: 55 }, (_, index) => `aa_page_${String(index).padStart(2, '0')}`);
  for (const name of names) await principals.putRole(name, { operations: READS });
  let total = 0;
  for (let after: string | undefined, more = true; more; ) {
    const listed = await principals.roles({ after });
    total += listed.roles.length;
    after = listed.next_cursor ?? undefined;
    more = after !== undefined;
  }
  const runner = await principals.createServicePrincipal({ name: 'paged-runner', assignments: [{ role: 'workload', scope: 'all' }] });
  for (let family = 0; family < 50; family += 1) {
    await principals.bind({ subject: { principal: { id: runner.principal_id, kind: 'service' } }, role: 'aa_page_00', scope: { card: { family: { kind: 'Prompt', name: `paged-${String(family).padStart(2, '0')}` } } } as CardTypes.PermissionScope });
  }
  const base = `${ui.base}/t/${tenantKey}`;
  const page = await signIn(ui.browser, ui.base, tenantKey, adminKey);
  try {
    // The section list counts every Role from one compact read, not from a loaded page.
    await page.goto(`${base}/settings/roles`);
    const nav = page.getByRole('navigation', { name: 'Settings' });
    await expect.poll(() => nav.getByRole('link', { name: /^Roles\b/ }).textContent()).toContain(String(total));

    // Roles shows 50 at a time; the next page and a case-insensitive name-prefix search reach the rest.
    const rows = page.getByRole('region', { name: 'Roles' }).locator('tbody tr[data-role]');
    await expect.poll(() => rows.count()).toBe(50);
    await page.getByRole('link', { name: 'Next 50 roles' }).click();
    await expect.poll(() => page.locator('[data-role="aa_page_54"]').count()).toBe(1);
    await page.getByRole('search').getByLabel('Find roles by name').fill('AA_PAGE_5');
    await page.getByRole('search').getByLabel('Find roles by name').press('Enter');
    await page.waitForURL(/[?&]q=AA_PAGE_5/);
    expect(await rows.evaluateAll((found) => found.map((row) => row.getAttribute('data-role')))).toEqual(names.slice(50));

    // An edit link opens a Role the first page does not list, and its save is the server's.
    await page.goto(`${base}/settings/roles?edit=aa_page_54`);
    const edit = page.getByRole('form', { name: 'Edit role aa_page_54' });
    await edit.getByLabel('Description').fill('Beyond the first page');
    await page.getByRole('button', { name: 'Save aa_page_54' }).click();
    await expect.poll(async () => (await principals.roles({ name: 'aa_page_54' })).roles[0]?.description).toBe('Beyond the first page');

    // The invitation still starts at viewer, loaded by its exact name.
    await page.goto(`${base}/settings/people`);
    const invite = await openInvite(page);
    await expect.poll(() => invite.getByRole('radio', { name: /^viewer\b/ }).isChecked()).toBe(true);
    expect(await invite.getByRole('radio', { name: /^workload\b/ }).count()).toBe(0);

    // The runner's drawer pages its 51 grants; a Role found by search is granted, and the drawer shows its first page again.
    await page.goto(`${base}/settings/service-accounts?person=${runner.principal_id}`);
    const drawer = page.getByRole('dialog', { name: 'paged-runner' });
    const grants = drawer.locator('[data-binding]');
    await expect.poll(() => grants.count()).toBe(50);
    await drawer.getByRole('link', { name: 'Next 50 roles' }).click();
    await page.waitForURL(/[?&]grants=/);
    await expect.poll(() => grants.count()).toBe(1);
    await drawer.getByRole('button', { name: 'Add role' }).click();
    const grant = page.getByRole('form', { name: 'Grant access to paged-runner' });
    await grant.getByLabel('Find roles by name').fill('aa_page_54');
    await grant.getByLabel('Role', { exact: true }).selectOption('aa_page_54');
    await grant.getByRole('button', { name: 'Save role' }).click();
    await page.waitForURL((url) => !url.searchParams.has('grants'));
    await expect.poll(() => grants.count()).toBe(50);
    expect((await principals.bindings({ principal_id: runner.principal_id, role: 'aa_page_54' })).bindings).toHaveLength(1);

    // A Gateway budget may name a Role found by search beyond the first page.
    await page.goto(`${base}/settings/gateway?tab=controls`);
    await page.getByRole('button', { name: 'Add budget' }).click();
    await page.getByTestId('role-pages').getByLabel('Find roles by name').fill('aa_page_54');
    await expect.poll(() => page.getByTestId('budgets').getByLabel('Who').first().locator('option[value="role:aa_page_54"]').count()).toBe(1);
  } finally {
    await page.context().close();
  }
});

test('an administrator suspends a User and a Service account in Settings, and their sessions and keys stop working', async ({ server, ui }) => {
  const tenantKey = 'ui-suspend';
  const tenant = server.seedTenant(tenantKey);
  const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-suspend-admin');
  const principals = await Principals.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: adminKey }) });
  const base = `${ui.base}/t/${tenantKey}`;
  // A User signed in with her own password, and a Service account holding one key: both read Cards as viewers.
  const person = await humanSignIn(ui.browser, ui.base, tenantKey, await invitation(ui.serverUrl, adminKey, 'viewer'));
  const serviceKey = server.bootstrapServiceInTenant(tenant, ['viewer'], 'ui-suspend-runner');
  const asService = () => Cards.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: serviceKey }) }).then((cards) => cards.list({ kind: 'Prompt' }));
  const bystander = await signIn(ui.browser, ui.base, tenantKey, server.bootstrapServiceInTenant(tenant, ['viewer'], 'ui-suspend-bystander'));
  const page = await signIn(ui.browser, ui.base, tenantKey, adminKey);
  try {
    const accounts = async () => (await principals.list({})).principals;
    // The tenant also holds its seeded administrator User; the person is the one who signed up with the invitation.
    const user = (await accounts()).find((account) => account.kind === 'user' && account.name?.startsWith('person-'))!;
    const service = (await accounts()).find((account) => account.name === 'ui-suspend-runner')!;
    const state = async (id: string) => ({
      status: (await accounts()).find((account) => account.principal_id === id)?.status,
      bindings: (await principals.bindings({ principal_id: id })).bindings.map((binding) => binding.id)
    });
    const before = { user: await state(user.principal_id), service: await state(service.principal_id) };
    expect([before.user.status, before.service.status]).toEqual(['active', 'active']);
    await person.goto(`${base}/cards`);
    expect(new URL(person.url()).pathname).toBe(`/t/${tenantKey}/cards`);
    await asService();

    // A signed-in viewer posts the action directly: the server refuses it and the account stays active.
    const direct = await bystander.request.post(`${base}/settings/service-accounts?/suspend`, {
      form: { principalId: service.principal_id, principalKind: 'service', reason: 'not mine to stop' },
      headers: { origin: ui.base }
    });
    const refusal = (await direct.json()) as { type: string; status: number; data: string };
    expect(refusal).toMatchObject({ type: 'failure', status: 403 });
    expect(refusal.data).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(await state(service.principal_id)).toEqual(before.service);

    // The administrator opens the Service account. A reason the server will not record is refused: the page shows the server's problem and the account stays active.
    await page.goto(`${base}/settings/service-accounts`);
    const account = await openAccount(page, 'ui-suspend-runner');
    const suspend = page.getByRole('form', { name: 'Suspend ui-suspend-runner' });
    await suspend.getByLabel('Reason').fill('password=hunter2 was pasted in chat');
    await suspend.getByRole('button', { name: 'Suspend', exact: true }).click();
    await expect.poll(() => page.getByRole('alert').textContent()).toContain('Nothing was changed');
    expect(await page.getByRole('alert').textContent()).toContain('WYRD_SPEC_400_VALIDATION');
    expect(await account.textContent()).toContain('✓Active');
    expect(await state(service.principal_id)).toEqual(before.service);

    // The control fits a phone in dark mode, and the keyboard alone reaches it with a visible focus ring and submits it.
    await page.setViewportSize({ width: 390, height: 900 });
    await page.evaluate(() => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = 'dark'));
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
    await suspend.getByLabel('Reason').focus();
    await page.keyboard.press('Tab');
    const ring = await page.evaluate(() => {
      const style = getComputedStyle(document.activeElement as Element);
      return { text: document.activeElement?.textContent, style: style.outlineStyle, width: parseFloat(style.outlineWidth) };
    });
    expect(ring.text).toBe('Suspend');
    expect(ring.style).not.toBe('none');
    expect(ring.width).toBeGreaterThan(0);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.evaluate(() => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = 'light'));

    // Suspended from the keyboard: the page reads the server's state back, the account and its bindings stay, and its key is refused.
    await suspend.getByLabel('Reason').fill('runner host decommissioned');
    await page.keyboard.press('Enter');
    await expect.poll(() => account.textContent()).toContain('–Suspended');
    expect(await page.getByRole('status').textContent()).toContain('Account suspended');
    expect(await suspend.count()).toBe(0);
    // A suspended Service account keeps its keys on the page, says they are refused and offers no new one.
    expect(await account.textContent()).toContain('Its keys are refused');
    expect(await account.getByRole('region', { name: `Keys of ${service.name}` }).locator('[data-key]').count()).toBe(1);
    expect(await page.getByRole('button', { name: 'Issue key' }).count()).toBe(0);
    expect(await state(service.principal_id)).toEqual({ ...before.service, status: 'suspended' });
    await expect.poll(() => asService().then(() => 'read', (error: { code?: string }) => error.code), { timeout: 30_000 }).toBe('WYRD_AUTH_401_API_KEY_INVALID');

    // The User is suspended the same way: her signed-in browser is sent back to sign in, and her account and binding stay.
    const name = user.display_name ?? user.name!;
    await page.goto(`${base}/settings/people`);
    const drawer = await openAccount(page, name);
    await page.getByRole('form', { name: `Suspend ${name}` }).getByLabel('Reason').fill('left the team');
    await page.getByRole('form', { name: `Suspend ${name}` }).getByRole('button', { name: 'Suspend', exact: true }).click();
    await expect.poll(() => drawer.textContent()).toContain('–Suspended');
    expect(await state(user.principal_id)).toEqual({ ...before.user, status: 'suspended' });
    await expect
      .poll(
        async () => {
          await person.goto(`${base}/cards`);
          return new URL(person.url()).pathname;
        },
        { timeout: 30_000 }
      )
      .toBe(`/t/${tenantKey}/login`);
  } finally {
    for (const opened of [page, bystander, person]) await opened.context().close();
  }
});

test('an administrator creates a runtime Service account in Settings, and its one key runs two releases of the family', async ({ server, ui }) => {
  const tenantKey = 'ui-runtime';
  const tenant = server.seedTenant(tenantKey);
  const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-runtime-admin');
  const admin = WyrdClient.connect({ serverUrl: ui.serverUrl, credential: adminKey });
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  const reader = await Bifrost.connect({ client: admin });
  // Two releases of the observed-service family, each with its own pulled bundle.
  await cards.declareFromPath(fixture('cards/observe_a_run/observed-model.yaml'));
  const releases = [];
  for (const file of ['observed-service.yaml', 'observed-service-2.yaml']) {
    const { root } = await cards.declareFromPath(fixture(`cards/observe_a_run/${file}`));
    const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-runtime-'));
    await cards.pull(root, bundle);
    releases.push(bundle);
  }
  // Reading a table's definition is tenant-wide, so the runtime holds it through its own narrow role.
  await principals.putRole('runtime_tables', { operations: [{ resource: 'bifrost_table', action: 'read' }] });
  const base = `${ui.base}/t/${tenantKey}`;
  const page = await signIn(ui.browser, ui.base, tenantKey, adminKey);
  try {
    // The form asks for the Service family only: no release version or UID, and no operation.
    await page.goto(`${base}/settings/service-accounts`);
    await page.getByRole('link', { name: 'New service account' }).click();
    const create = page.getByRole('form', { name: 'Create a Service account' });
    await create.waitFor();
    expect(await create.getByRole('textbox').evaluateAll((inputs) => inputs.map((input) => (input as HTMLInputElement).name))).toEqual(['name', 'description', 'family']);
    await create.getByLabel('Name').fill('checkout-runtime');
    await create.getByLabel('Runtime family').fill('observed-service');
    await page.getByRole('button', { name: 'Create service account' }).click();
    const secret = page.locator('[data-secret]');
    await expect.poll(() => secret.count()).toBe(1);
    const key = (await secret.textContent()) ?? '';
    // The drawer keeps the one-time key until the administrator closes it.
    await page.keyboard.press('Escape');
    await page.getByRole('dialog', { name: 'New service account' }).waitFor({ state: 'detached' });

    // The server holds one account restricted to the family and granting nothing yet.
    const [account] = (await principals.list({ kind: 'service', name: 'checkout-runtime' })).principals;
    expect(account.workload_restriction).toEqual({ mode: 'family', kind: 'Service', name: 'observed-service' });
    expect((await principals.access(account.principal_id)).grants).toEqual([]);

    // Its drawer shows the family apart from its roles, says it grants nothing, and never shows the key again.
    const detail = await openAccount(page, 'checkout-runtime');
    await expect.poll(() => detail.locator('[data-runtime-family]').textContent()).toBe('Service/observed-service · every release');
    expect(await detail.textContent()).toContain('No roles. This account can sign in but can do nothing.');
    expect(await serverHtml(page, page.url())).not.toContain(key);
    await page.reload();
    expect(await secret.count()).toBe(0);

    // Operations are separate roles saved through the same grant form: workload at the Service family and at the drift schema it records to, and table definitions workspace-wide.
    await detail.getByRole('button', { name: 'Add role' }).click();
    const grant = page.getByRole('form', { name: 'Grant access to checkout-runtime' });
    const held = detail.locator('[data-binding]');
    await chooseFamilyGrant(grant, 'workload', 'Service', 'observed-service');
    await grant.getByRole('button', { name: 'Save role' }).click();
    await expect.poll(() => held.count()).toBe(1);
    await grant.getByLabel('Role', { exact: true }).selectOption('workload');
    await grant.getByLabel('Applies to').selectOption('bifrost_schema');
    await grant.getByLabel('Schema').fill('drift');
    await grant.getByRole('button', { name: 'Save role' }).click();
    await expect.poll(() => held.count()).toBe(2);
    await grant.getByLabel('Role', { exact: true }).selectOption('runtime_tables');
    await grant.getByLabel('Applies to').selectOption('all');
    await grant.getByRole('button', { name: 'Save role' }).click();
    await expect.poll(() => held.count()).toBe(3);
    expect((await principals.access(account.principal_id)).grants.map((held) => [held.role, held.scope, held.source.kind])).toEqual(
      expect.arrayContaining([
        ['workload', { card: { family: { kind: 'Service', name: 'observed-service' } } }, 'direct'],
        ['workload', { bifrost: { schema: { catalog: 'bifrost', schema: 'drift' } } }, 'direct'],
        ['runtime_tables', 'all', 'direct']
      ])
    );

    // The one key runs both releases; each observation retained for the observed-drift Verifier names its own release, the observed Model, the series, and this account as subject and actor.
    const runtime = WyrdClient.connect({ serverUrl: ui.serverUrl, credential: key });
    const states = releases.map((bundle) => WyrdState.fromPath(bundle, { client: runtime }));
    const runs = [];
    for (const [index, state] of states.entries()) {
      await state.startBifrost();
      const run = state.run();
      expect(await run.forCard('model').observe.submit('observed-drift', { latency: index + 1 })).toEqual({ kind: 'recorded' });
      await state.shutdown();
      runs.push(run.runId);
    }
    server.flushBifrost();
    const rows = await reader.sql(
      'SELECT workload_card_uid, subject_card_uid, series, sub_principal_id, act_principal_id, num_value FROM bifrost.drift.observations WHERE run_id = $1 OR run_id = $2 ORDER BY num_value',
      runs,
      z.object({ workload_card_uid: z.string(), subject_card_uid: z.string(), series: z.string(), sub_principal_id: z.string(), act_principal_id: z.string(), num_value: z.number() })
    );
    expect(states[0].rootRef.uid).not.toBe(states[1].rootRef.uid);
    expect(rows).toEqual(
      states.map((state, index) => ({
        workload_card_uid: state.rootRef.uid,
        subject_card_uid: state.cardRef('model').uid,
        series: 'latency',
        sub_principal_id: account.principal_id,
        act_principal_id: account.principal_id,
        num_value: index + 1
      }))
    );

    // The key does nothing it was not granted, and cannot run as a Card outside its family.
    await expect((await Cards.connect({ client: runtime })).declareFromPath(fixture('cards/gateway_inference/ask-prompt.yaml'))).rejects.toMatchObject({ code: 'WYRD_PERMISSION_403_DENIED_RBAC' });
    await expect(runtime.forWorkload(states[0].cardRef('agent').uid ?? '').accessToken()).rejects.toMatchObject({ code: 'WYRD_AUTH_401_WORKLOAD_UID_REFUSED' });

    // Rotation: a second key is issued and shown once, the first is revoked by its prefix, and only the second still works.
    await page.getByRole('button', { name: 'Issue key' }).click();
    await expect.poll(() => secret.count()).toBe(1);
    const next = (await secret.textContent()) ?? '';
    expect(next).not.toBe(key);
    const [first] = (await principals.listCredentials(account.principal_id)).credentials.filter((credential) => key.startsWith(credential.prefix));
    await page.getByRole('button', { name: `Revoke key ${first.prefix}` }).click();
    await expect.poll(() => page.getByRole('region', { name: 'Keys of checkout-runtime' }).textContent()).toContain('revoked');
    await expect(WyrdClient.connect({ serverUrl: ui.serverUrl, credential: key }).accessToken()).rejects.toMatchObject({ code: 'WYRD_AUTH_401_API_KEY_INVALID' });
    expect(await WyrdClient.connect({ serverUrl: ui.serverUrl, credential: next }).accessToken()).toBeTruthy();

    // An account created through the SDK reads the same way in Service accounts.
    await principals.createServicePrincipal({ name: 'spare-runtime', workload_restriction: { mode: 'family', kind: 'Service', name: 'spare-service' } });
    await page.goto(`${base}/settings/service-accounts`);
    const listed = page.getByRole('region', { name: 'Service accounts', exact: true }).locator('tbody tr');
    expect((await listed.allTextContents()).find((row) => row.includes('spare-runtime'))).toContain('Service/spare-service');
  } finally {
    await reader.shutdown();
    await page.context().close();
  }
});

test('People tells an unavailable server apart from a refusal', async ({ ui }) => {
  // A loopback hop to the server whose access and directory reads fail while `down`, as an unreachable dependency does.
  let down = false;
  const hop = createHttpServer((req, res) => {
    if (down && (req.url?.startsWith('/v1/access/') || req.url?.startsWith('/v1/principals'))) return void res.writeHead(503).end();
    const upstream = httpRequest(new URL(req.url ?? '/', ui.serverUrl), { method: req.method, headers: req.headers }, (answer) => {
      res.writeHead(answer.statusCode ?? 502, answer.headers);
      answer.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    const chunks: Buffer[] = [];
    req.on('data', (chunk: Buffer) => chunks.push(chunk));
    req.on('end', () => upstream.end(Buffer.concat(chunks)));
  });
  await new Promise<void>((resolve) => hop.listen(0, '127.0.0.1', resolve));
  const bff = await startBff(`http://127.0.0.1:${(hop.address() as { port: number }).port}`);
  const contexts: Page[] = [];
  try {
    const admin = await signIn(ui.browser, bff.url, TENANT, ui.adminKey);
    contexts.push(admin);
    const reader = await signIn(ui.browser, bff.url, TENANT, ui.readerKey);
    contexts.push(reader);
    const access = `${bff.url}/t/${TENANT}/settings/people`;
    // A person without administration is refused, and offered a request to copy.
    await reader.goto(access);
    expect(await reader.locator('main').textContent()).toContain("⊘ You can't administer people in this workspace");
    expect(await reader.getByRole('button', { name: 'Copy access request' }).count()).toBe(1);

    // The administrator, while the server cannot answer, is told it is unavailable: no refusal, no request to copy, no form.
    down = true;
    await admin.goto(access);
    const unavailable = (await admin.locator('main').textContent()) ?? '';
    expect(unavailable).toContain('✕ This section is unavailable');
    expect(unavailable).toContain('WYRD_SPEC_502_UPSTREAM_FAILURE');
    expect(unavailable).not.toContain("You can't administer people");
    expect(await admin.getByRole('button', { name: 'Copy access request' }).count()).toBe(0);
    expect(await admin.getByRole('form').count()).toBe(0);
    // The section counts read as unavailable, never as zero.
    const sections = admin.getByRole('navigation', { name: 'Settings' });
    for (const name of ['People', 'Service accounts', 'Roles']) {
      expect(await sections.getByRole('link', { name: new RegExp(`^${name}\\b`) }).locator('.count').getAttribute('title')).toBe('Count unavailable');
    }

    // Once it answers again the same session administers access.
    down = false;
    await admin.reload();
    expect(await admin.getByRole('link', { name: 'Invite people' }).count()).toBe(1);
  } finally {
    for (const page of contexts) await page.context().close();
    bff.stop();
    hop.close();
  }
});

test('People and Service accounts work from the keyboard and fit a phone and a desktop in light and dark', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  try {
    await page.goto(`${ui.base}/t/${TENANT}/settings/people`);
    for (const width of [1280, 390]) {
      await page.setViewportSize({ width, height: 900 });
      for (const mode of ['light', 'dark'] as const) {
        await page.evaluate((next) => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = next), mode);
        // Nothing is pushed off the side of the screen; a wide table scrolls inside its own region.
        expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
        if (process.env.WYRD_UI_CAPTURE_DIR) await page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `access-${mode}-${width}.png`), fullPage: true });
      }
    }

    // The keyboard alone opens another section, and the control it lands on next shows a focus ring.
    await page.getByRole('link', { name: /^Service accounts\b/ }).focus();
    await page.keyboard.press('Enter');
    await page.waitForURL(/\/settings\/service-accounts/);
    await page.getByRole('link', { name: 'New service account' }).focus();
    await page.keyboard.press('Tab');
    const ring = await page.evaluate(() => {
      const style = getComputedStyle(document.activeElement as Element);
      return { inMain: Boolean(document.activeElement?.closest('main')), style: style.outlineStyle, width: parseFloat(style.outlineWidth) };
    });
    expect(ring.inMain).toBe(true);
    expect(ring.style).not.toBe('none');
    expect(ring.width).toBeGreaterThan(0);
  } finally {
    await page.context().close();
  }
});


/** The tenant API as `apiKey`: JSON calls that answer status and body. */
async function tenantApi(serverUrl: string, apiKey: string) {
  const token = await WyrdClient.connect({ serverUrl, credential: apiKey }).accessToken();
  return async (method: string, path: string, body?: unknown) => {
    const response = await fetch(`${serverUrl}/v1${path}`, {
      method,
      headers: { 'x-wyrd-access-token': `Bearer ${token}`, 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body)
    });
    const text = await response.text();
    return { status: response.status, body: (text ? JSON.parse(text) : null) as unknown };
  };
}

/** The open overlay named `name` is modal: focus starts inside it, and Shift+Tab and Tab never leave it. */
async function expectModal(page: Page, name: string) {
  await page.getByRole('dialog', { name }).waitFor();
  const inside = () => page.evaluate(() => Boolean(document.querySelector('dialog[open]')?.contains(document.activeElement)));
  expect(await inside()).toBe(true);
  for (const key of ['Shift+Tab', 'Shift+Tab', ...Array<string>(10).fill('Tab')]) {
    await page.keyboard.press(key);
    expect(await inside(), key).toBe(true);
  }
}

/**
 * At 390px in light and dark, the table region named `name` takes keyboard
 * focus and scrolls its overflowing columns inside itself, never the page.
 */
async function expectScrollRegion(page: Page, name: string) {
  await page.setViewportSize({ width: 390, height: 844 });
  for (const mode of ['light', 'dark'] as const) {
    await page.evaluate((next) => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = next), mode);
    // The scrolling table itself, not a card section headed with the same name.
    const region = page.locator(`[role="region"][aria-label="${name}"]`);
    await region.evaluate((node) => (node.scrollLeft = 0));
    await region.focus();
    expect(await region.evaluate((node) => node === document.activeElement), `${name} ${mode}`).toBe(true);
    expect(await region.evaluate((node) => node.scrollWidth > node.clientWidth), `${name} ${mode} overflows`).toBe(true);
    await page.keyboard.press('ArrowRight');
    await expect.poll(() => region.evaluate((node) => node.scrollLeft)).toBeGreaterThan(0);
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  }
  await page.setViewportSize({ width: 1280, height: 720 });
}

/**
 * The administrator manages every owner's secret from Settings → Secrets:
 * a provider key is added, replaced, renewed and revoked; each Operator
 * connection's secret shape is replaced; each owner renews. Values go in once
 * and no page ever carries one; cancelling writes nothing; a reader's direct
 * post, another workspace's session and an owner's refusal change nothing
 * and never report success.
 */
test('an administrator manages each owner\'s secrets in Settings, and cancels, refusals and failures change nothing', async ({ server, ui }) => {
  const tenantKey = 'ui-secrets';
  const tenant = server.seedTenant(tenantKey);
  const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-secrets-admin');
  const readerKey = server.bootstrapServiceInTenant(tenant, [], 'ui-secrets-reader');
  const api = await tenantApi(ui.serverUrl, adminKey);
  const values = ['xoxb-ui-seed', 'basic-ui-seed', 'header-ui-seed', 'issuer-ui-seed', 'human-ui-seed'];
  for (const [path, body] of [
    ['/operator-connections', { provider: 'slack', name: 'ops-slack', workspace_id: 'T0001', bot_token: values[0] }],
    ['/operator-connections', { provider: 'http', name: 'ops-basic', origin: 'https://hooks.example.test', auth: { scheme: 'basic', username: 'ops', password: values[1] } }],
    ['/operator-connections', { provider: 'http', name: 'ops-header', origin: 'https://hooks.example.test', auth: { scheme: 'header', name: 'X-Api-Key', value: values[2] } }],
    ['/admin/trusted-issuers', { issuer: google.issuer, expected_audience: 'wyrd', client_id: 'workload-client', client_auth: 'SecretPost', client_secret: values[3], claim_mapping: { subject: 'sub' }, principal_kind: 'workload' }]
  ] as const) {
    const created = await api('POST', path, body);
    expect(created.status, `${path} ${JSON.stringify(created.body)}`).toBeLessThan(300);
  }
  const staged = await api('PUT', '/identity/oidc/candidate', {
    issuer: google.issuer, client_id: 'human-client', client_auth: 'SecretPost', client_secret: values[4],
    claim_mapping: { subject: 'sub', email: 'email' }, group_role_map: {}
  });
  expect(staged.status, JSON.stringify(staged.body)).toBeLessThan(300);
  const connections = async () => ((await api('GET', '/operator-connections')).body as { connections: { connection_id: string; name: string; updated_at: string }[] }).connections;
  const updated = async (name: string) => (await connections()).find((view) => view.name === name)?.updated_at;
  const credentials = async () => (await api('GET', '/admin/gateway/provider-credentials')).body as { name: string; state: string; rotated_at: string | null }[];

  const page = await signIn(ui.browser, ui.base, tenantKey, adminKey);
  const secrets = `${ui.base}/t/${tenantKey}/settings/secrets`;
  /** A plain HTML form post, as a browser without script sends one. */
  const formPost = { origin: ui.base, accept: 'text/html' };
  const notice = page.getByRole('status').filter({ hasText: '✓' });
  const row = (name: string) => page.getByRole('region', { name: 'Secrets' }).getByRole('row').filter({ hasText: name });
  const renew = async (name: string) => {
    const target = row(name);
    await target.locator('summary').click();
    await target.getByRole('button', { name: /Renew encryption/ }).click();
    await expect.poll(() => notice.textContent()).toContain('Encryption renewed. The value is unchanged.');
  };
  try {
    // Every owner's secret is listed from its owner, and the stored values are nowhere in the page.
    await page.goto(secrets);
    for (const [name, kind] of [['ops-slack', 'Operator connection · Slack'], ['ops-basic', 'Operator connection · HTTP'], ['ops-header', 'Operator connection · HTTP']])
      expect(await row(name).textContent()).toContain(kind);
    const host = new URL(google.issuer).host;
    expect(await row('Trusted issuer client secret').textContent()).toContain(host);
    expect(await row('Company SSO client secret').textContent()).toContain('Not on yet');

    // Add provider key is a modal drawer; Escape and Cancel close it and store nothing.
    const add = page.getByRole('link', { name: 'Add provider key' });
    await add.click();
    await expectModal(page, 'Add provider key');
    await page.getByLabel('Name').fill('openai-main');
    await page.getByLabel('API key').fill('sk-ui-cancelled');
    await page.keyboard.press('Escape');
    await page.getByRole('dialog', { name: 'Add provider key' }).waitFor({ state: 'detached' });
    expect(page.url()).toBe(secrets);
    await expect.poll(() => page.evaluate(() => document.activeElement?.textContent?.trim() ?? '')).toContain('Add provider key');
    await add.click();
    await page.getByRole('dialog', { name: 'Add provider key' }).getByRole('link', { name: 'Cancel' }).click();
    await page.getByRole('dialog', { name: 'Add provider key' }).waitFor({ state: 'detached' });
    expect(await credentials()).toEqual([]);

    // Saved, it is Active from the owner, and no page carries its value.
    await add.click();
    await page.getByLabel('Name').fill('openai-main');
    await page.getByLabel('Provider', { exact: true }).selectOption('openai');
    await page.getByLabel('API key').fill('sk-ui-first');
    await page.getByRole('button', { name: 'Save key' }).click();
    await expect.poll(() => notice.textContent()).toContain('openai-main saved.');
    const [first] = await credentials();
    expect(first).toMatchObject({ name: 'openai-main', state: 'active' });
    await page.goto(secrets);
    expect(await row('openai-main').textContent()).toContain('Active');

    // A distinct value replaces it in place; the owner records the rotation.
    await row('openai-main').getByRole('link', { name: 'Replace' }).click();
    await page.getByLabel('API key').fill('sk-ui-second');
    await page.getByRole('dialog', { name: 'Replace openai-main' }).getByRole('button', { name: 'Replace' }).click();
    await expect.poll(() => notice.textContent()).toContain('Secret replaced. The new value is in use.');
    const [second] = await credentials();
    expect(second.rotated_at).not.toBeNull();
    expect(second.rotated_at).not.toBe(first.rotated_at);

    // Each Operator secret shape is replaced through its owner: a Slack token, HTTP basic and a named header.
    for (const [name, fill] of [
      ['ops-slack', async () => page.getByLabel('Bot token').fill('xoxb-ui-next')],
      ['ops-basic', async () => { await page.getByLabel('Username').fill('ops-next'); await page.getByLabel('Password').fill('basic-ui-next'); }],
      ['ops-header', async () => page.getByLabel('Value of X-Api-Key').fill('header-ui-next')]
    ] as const) {
      const before = await updated(name);
      await page.goto(secrets);
      await row(name).getByRole('link', { name: 'Replace' }).click();
      await fill();
      await page.getByRole('dialog', { name: `Replace ${name}` }).getByRole('button', { name: 'Replace' }).click();
      await expect.poll(() => notice.textContent()).toContain('Secret replaced. The new value is in use.');
      expect(await updated(name), name).not.toBe(before);
    }
    // The trusted issuer's client secret is replaced the same way.
    await page.goto(secrets);
    await row('Trusted issuer client secret').getByRole('link', { name: 'Replace' }).click();
    await page.getByLabel('Client secret').fill('issuer-ui-next');
    await page.getByRole('dialog', { name: /^Replace / }).getByRole('button', { name: 'Replace' }).click();
    await expect.poll(() => notice.textContent()).toContain('Secret replaced. The new value is in use.');

    // Every owner renews its encryption; the company SSO secret is replaced by staging, so it links to Sign-in.
    for (const name of ['openai-main', 'ops-slack', 'Trusted issuer client secret', 'Company SSO client secret']) {
      await page.goto(secrets);
      await renew(name);
    }
    expect(await row('Company SSO client secret').getByRole('link', { name: 'Replace' }).getAttribute('href')).toBe(`/t/${tenantKey}/settings/sign-in?setup=2`);

    // Revoke confirms first: its dialog is modal, Cancel keeps the key Active, and confirming ends it.
    await page.goto(secrets);
    await row('openai-main').locator('summary').click();
    await row('openai-main').getByRole('link', { name: 'Revoke…' }).click();
    await expectModal(page, 'Revoke openai-main?');
    await page.getByRole('dialog', { name: 'Revoke openai-main?' }).getByRole('link', { name: 'Cancel' }).click();
    await page.getByRole('dialog', { name: 'Revoke openai-main?' }).waitFor({ state: 'detached' });
    expect((await credentials())[0].state).toBe('active');
    await page.goto(secrets);
    await row('openai-main').locator('summary').click();
    await row('openai-main').getByRole('link', { name: 'Revoke…' }).click();
    await page.getByRole('button', { name: 'Revoke key' }).click();
    await expect.poll(() => notice.textContent()).toContain('openai-main revoked.');
    expect((await credentials())[0].state).toBe('revoked');
    await page.goto(secrets);
    expect(await row('openai-main').textContent()).toContain('Revoked');
    expect(await row('openai-main').getByRole('link', { name: 'Replace' }).count()).toBe(0);

    // The owner refuses replacing a revoked key: the page shows its safe problem, never success.
    const [revoked] = await credentials();
    const refused = await page.request.post(`${secrets}?/replace`, {
      headers: formPost,
      form: { owner: 'provider', key: 'openai-main', provider: 'openai', value: 'sk-ui-refused' }
    });
    expect(refused.status()).toBeGreaterThanOrEqual(400);
    expect(refused.status()).toBeLessThan(500);
    const refusal = await refused.text();
    expect(refusal).toContain('Nothing was changed.');
    expect(refusal).not.toContain('Secret replaced');
    expect((await credentials())[0]).toEqual(revoked);

    // No page this journey rendered carries a value it stored.
    const rendered = await serverHtml(page, secrets);
    for (const value of [...values, 'sk-ui-first', 'sk-ui-second', 'xoxb-ui-next', 'basic-ui-next', 'header-ui-next', 'issuer-ui-next', 'sk-ui-cancelled', 'sk-ui-refused'])
      expect(rendered).not.toContain(value);

    // The populated inventory scrolls inside its own region on a phone, in light and dark.
    await expectScrollRegion(page, 'Secrets');

    // A reader's direct post and another workspace's session change nothing.
    const slack = await updated('ops-slack');
    const slackId = (await connections()).find((view) => view.name === 'ops-slack')!.connection_id;
    const reader = await signIn(ui.browser, ui.base, tenantKey, readerKey);
    const foreign = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
    try {
      const denied = await reader.request.post(`${secrets}?/renew`, { headers: formPost, form: { owner: 'operator', key: slackId } });
      expect(denied.status()).toBe(403);
      expect(await denied.text()).not.toContain('Encryption renewed');
      const replaced = await reader.request.post(`${secrets}?/replace`, { headers: formPost, form: { owner: 'issuer', key: google.issuer, value: 'issuer-ui-reader' } });
      expect(replaced.status()).toBe(403);
      const crossed = await foreign.request.post(`${secrets}?/revoke`, { headers: formPost, form: { key: 'openai-main' }, maxRedirects: 0 });
      expect(crossed.status()).toBeGreaterThanOrEqual(300);
      expect(crossed.status()).toBeLessThan(500);
      // Its own workspace's owner does not know this one's connection id.
      const own = await foreign.request.post(`${ui.base}/t/${TENANT}/settings/secrets?/renew`, { headers: formPost, form: { owner: 'operator', key: slackId } });
      expect(own.status()).toBeGreaterThanOrEqual(400);
      expect(own.status()).toBeLessThan(500);
      expect(await own.text()).not.toContain('Encryption renewed');
      expect(await updated('ops-slack')).toBe(slack);
    } finally {
      await reader.context().close();
      await foreign.context().close();
    }
  } finally {
    await page.context().close();
  }
});


const google = process.env.WYRD_UI_INTEGRATION ? await startFakeGoogle() : { issuer: 'http://127.0.0.1:9', account: { sub: '', email: '' } };
/** A deployment whose shared Google sign-in is the fake Google. */
const withGoogle = serverTest({ googleIssuer: google.issuer, perTest: true });

/** As the platform operator, configure, test and enable Google with the deployment's root credential. */
async function enableGoogle(serverUrl: string, rootCredential: string): Promise<void> {
  const exchanged = await fetch(`${serverUrl}/auth/platform/token`, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: rootCredential,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key'
    })
  });
  expect(exchanged.status).toBe(200);
  const { access_token: token } = (await exchanged.json()) as { access_token: string };
  const call = async (method: string, path: string, body: unknown) => {
    const response = await fetch(`${serverUrl}${path}`, {
      method,
      headers: { 'x-wyrd-access-token': `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify(body)
    });
    expect(response.status, `${method} ${path}`).toBe(200);
    return (await response.json()) as Record<string, unknown>;
  };
  const { revision } = await call('PUT', '/platform/social/providers/google', { client_id: 'wyrd-google', client_secret: 'google-secret' });
  const { authorization_url: authorize } = await call('POST', '/platform/social/providers/google/test', { expected_revision: revision });
  const signedIn = await fetch(String(authorize), { redirect: 'manual' });
  const tested = await fetch(signedIn.headers.get('location') ?? '');
  expect(tested.status, 'the provider test passes').toBe(200);
  await call('PUT', '/platform/social/providers/google/enabled', { enabled: true, expected_revision: revision });
}

/**
 * An invited person opens their copied link, joins with Google (whose email
 * differs from the invited address) and lands in the tenant holding exactly
 * the invited access; after signing out they continue with Google to the
 * same account; a second link opened with the same Google account is told
 * to sign in instead; and a Google account with no invitation is told it has
 * no account. Throughout, the shell, Your account and People name her by
 * Google's name over her own email: a changed name shows after her next
 * sign-in, an omitted one keeps the stored name, a nameless account falls
 * back to its email, and another workspace's named User never shows.
 */
withGoogle('an invited person joins with Google and returns with Google', async ({ server }) => {
  await enableGoogle(server.baseUrl, server.initializePlatformRoot());
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'google_ui_admin');
  const principals = await Principals.connect({ client: WyrdClient.connect({ credential: adminKey }) });
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const base = `${bff.url}/t/${tenant}`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    const inviteOne = async (address: string) => {
      await page.goto(`${base}/settings/people`);
      const invite = await openInvite(page);
      await invite.getByLabel('Email addresses').fill(address);
      await chooseFamilyGrant(invite, 'viewer', 'Prompt', 'payments');
      await page.getByRole('button', { name: 'Send invitations' }).click();
      const links = page.locator('[data-secret]');
      await expect.poll(() => links.count()).toBe(1);
      return (await links.first().textContent()) ?? '';
    };

    /** `person`'s shell and Your account, and the administrator's People row, name them `name` over `email`. */
    const named = async (person: Page, name: string, email: string) => {
      await person.goto(base);
      expect(await person.locator('.me .who b').textContent()).toBe(name);
      expect(await person.locator('.me .who span').textContent()).toBe(email);
      await person.goto(`${base}/settings/account`);
      const profile = await person.getByTestId('profile').textContent();
      expect(profile).toContain(name);
      expect(profile).toContain(email);
      await page.goto(`${base}/settings/people`);
      const row = page.getByRole('row').filter({ hasText: email });
      expect(await row.count()).toBe(1);
      expect(await row.locator('td b').first().textContent()).toBe(name);
    };
    const signOut = async (person: Page) => {
      await person.goto(`${base}/settings/account`);
      await person.getByRole('button', { name: 'Sign out' }).click();
      await person.waitForURL(/\/login$/);
    };

    // Ana opens her link and joins with a Google account whose email is not the invited one.
    const link = await inviteOne('ana@example.test');
    google.account = { sub: 'google-ana', email: 'ana.personal@gmail.test', name: 'Ana Lima' };
    const ana = await (await browser.newContext()).newPage();
    await ana.goto(link);
    await ana.getByRole('button', { name: 'Join with Google' }).click();
    await ana.waitForURL(base);
    const account = (await principals.list({ kind: 'user' })).principals.find((principal) => principal.email === 'ana.personal@gmail.test');
    if (!account) throw new Error('the server lists no Google-enrolled User');
    const payments = { card: { family: { kind: 'Prompt', name: 'payments' } } };
    expect((await principals.bindings({ principal_id: account.principal_id })).bindings).toMatchObject([
      { role: 'viewer', scope: payments, source: 'direct' }
    ]);

    await named(ana, 'Ana Lima', 'ana.personal@gmail.test');

    // She signs out and continues with Google to the same account; Google now sends a
    // changed name, which every consumer shows.
    await ana.locator('.me .who').click();
    await ana.getByRole('button', { name: 'Sign out' }).click();
    await ana.waitForURL(/\/login$/);
    google.account = { sub: 'google-ana', email: 'ana.personal@gmail.test', name: 'Ana Souza' };
    await ana.getByRole('button', { name: 'Continue with Google' }).click();
    await ana.waitForURL(base);
    const users = (await principals.list({ kind: 'user' })).principals;
    expect(users.filter((principal) => principal.email === 'ana.personal@gmail.test')).toHaveLength(1);
    await named(ana, 'Ana Souza', 'ana.personal@gmail.test');

    // A sign-in whose token omits the name keeps the stored one.
    await signOut(ana);
    google.account = { sub: 'google-ana', email: 'ana.personal@gmail.test' };
    await ana.getByRole('button', { name: 'Continue with Google' }).click();
    await ana.waitForURL(base);
    await named(ana, 'Ana Souza', 'ana.personal@gmail.test');

    // A second link opened with the same Google account is told to sign in, and the link stays live.
    const second = await inviteOne('ana.again@example.test');
    const again = await (await browser.newContext()).newPage();
    await again.goto(second);
    await again.getByRole('button', { name: 'Join with Google' }).click();
    await again.waitForURL(`${base}/login?login=account_exists`);
    await expect.poll(() => again.getByText(`That sign-in already has an account in ${tenant}.`, { exact: false }).count()).toBe(1);

    // A Google account nobody invited is told it has no account here.
    google.account = { sub: 'google-stranger', email: 'stranger@gmail.test' };
    const stranger = await (await browser.newContext()).newPage();
    await stranger.goto(`${base}/login`);
    await stranger.getByRole('button', { name: 'Continue with Google' }).click();
    await stranger.waitForURL(`${base}/login?login=no_account`);
    await expect.poll(() => stranger.getByText(`No account in ${tenant} uses that sign-in.`, { exact: false }).count()).toBe(1);
    expect((await principals.list({ kind: 'user' })).principals).toHaveLength(users.length);

    // A Google account that sends no name is named by its email.
    const nameless = await inviteOne('bo@example.test');
    google.account = { sub: 'google-bo', email: 'bo@gmail.test' };
    const bo = await (await browser.newContext()).newPage();
    await bo.goto(nameless);
    await bo.getByRole('button', { name: 'Join with Google' }).click();
    await bo.waitForURL(base);
    await named(bo, 'bo@gmail.test', 'bo@gmail.test');

    // Another workspace's named Google User never shows in this one's People.
    const foreign = server.seedTenant('ui-google-foreign');
    const foreignKey = server.bootstrapServiceInTenant(foreign, ['admin'], 'google_ui_foreign_admin');
    const elsewhere = `${bff.url}/t/ui-google-foreign`;
    google.account = { sub: 'google-foreign', email: 'foreign@gmail.test', name: 'Faye Foreign' };
    const faye = await (await browser.newContext()).newPage();
    await faye.goto(`${elsewhere}/signup#invitation=${await invitation(server.baseUrl, foreignKey, 'viewer')}`);
    await faye.getByRole('button', { name: 'Join with Google' }).click();
    await faye.waitForURL(elsewhere);
    expect(await faye.locator('.me .who b').textContent()).toBe('Faye Foreign');
    await page.goto(`${base}/settings/people`);
    expect(await page.getByText('Faye Foreign').count()).toBe(0);
    expect(await page.getByText('foreign@gmail.test').count()).toBe(0);
  } finally {
    await browser.close();
    bff.stop();
  }
});

/** The platform operator's console password: fifteen characters, not blocklisted. */
const OPERATOR_PASSWORD = 'quartz heron 15';

/**
 * The platform API as the deployment's root credential, the CLI/API break-glass
 * channel: a token exchange, then JSON calls that answer status and body.
 */
async function platformApi(serverUrl: string, rootCredential: string) {
  const exchanged = await fetch(`${serverUrl}/auth/platform/token`, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: rootCredential,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key'
    })
  });
  expect(exchanged.status).toBe(200);
  const { access_token: token } = (await exchanged.json()) as { access_token: string };
  return async (method: string, path: string, body?: unknown) => {
    const response = await fetch(`${serverUrl}${path}`, {
      method,
      headers: { 'x-wyrd-access-token': `Bearer ${token}`, 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body)
    });
    const text = await response.text();
    return { status: response.status, body: (text ? JSON.parse(text) : null) as Record<string, unknown> };
  };
}

/** Register platform user `name` through `api`, with a console password unless `password` is null. */
async function registerOperator(api: Awaited<ReturnType<typeof platformApi>>, name: string, password: string | null, matchClaim?: string): Promise<string> {
  const registered = await api('POST', '/platform/admins', matchClaim ? { name, match_claim: matchClaim } : { name });
  expect(registered.status, JSON.stringify(registered.body)).toBe(200);
  const id = String(registered.body.principal_id);
  if (password) expect((await api('PUT', `/platform/admins/${id}/password`, { password })).status).toBe(204);
  return id;
}

/**
 * A loopback hop between the BFF and the server that records the cookie
 * names each request carried, by path, and forwards everything untouched.
 */
async function cookieHop(target: string) {
  const seen: { path: string; cookies: string[] }[] = [];
  const server = createHttpServer((req, res) => {
    const names = (req.headers.cookie ?? '').split(';').map((pair) => pair.trim().split('=')[0]).filter(Boolean);
    seen.push({ path: new URL(req.url ?? '/', target).pathname, cookies: names });
    const upstream = httpRequest(new URL(req.url ?? '/', target), { method: req.method, headers: req.headers }, (answer) => {
      res.writeHead(answer.statusCode ?? 502, answer.headers);
      answer.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    req.pipe(upstream);
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as { port: number };
  return { url: `http://127.0.0.1:${port}`, seen, stop: () => server.close() };
}

/** A deployment with a platform console: its shared Google is the fake Google, so a provider test signs in there. */
const withConsole = serverTest({ googleIssuer: google.issuer, perTest: true });

/**
 * A registered platform operator signs in to the console headed Platform
 * admin with a platform-user password: an unknown name, a wrong password and
 * the root key refuse without a session; the console renders only Rust's
 * safe session metadata and its workspaces; the Rust cookie stays on
 * `/platform`, HttpOnly and SameSite=Lax; the BFF forwards Rust only the
 * platform cookie although this browser also holds a tenant session; a
 * tenant session alone opens no console page; and signing out ends the
 * session at Rust.
 */
withConsole('a platform operator signs in to the console with a password', async ({ server }) => {
  const root = server.initializePlatformRoot();
  const api = await platformApi(server.baseUrl, root);
  await registerOperator(api, 'ops-oncall', OPERATOR_PASSWORD);
  const tenantKey = server.bootstrapService(['admin'], 'console_tenant_admin');
  buildUi();
  const hop = await cookieHop(server.baseUrl);
  const bff = await startBff(hop.url);
  const browser = await chromium.launch();
  try {
    // This browser already holds a tenant session; it opens no console page.
    const page = await signIn(browser, bff.url, server.tenantSlug, tenantKey);
    await page.goto(`${bff.url}/platform/ui`);
    await page.waitForURL(`${bff.url}/platform`);
    expect(await page.getByRole('heading', { level: 1 }).textContent()).toBe('Platform admin');
    expect(await page.getByText('For operators of this Wyrd deployment.', { exact: false }).count()).toBe(1);
    // The password field reveals and hides its value, as every other sign-in password field does.
    await page.getByRole('button', { name: 'Show password' }).click();
    expect(await page.getByLabel('Password').getAttribute('type')).toBe('text');
    await page.getByRole('button', { name: 'Hide password' }).click();
    expect(await page.getByLabel('Password').getAttribute('type')).toBe('password');

    // An unknown name, a wrong password and the root key each refuse alike and set no cookie.
    for (const [username, password] of [['nobody', OPERATOR_PASSWORD], ['ops-oncall', 'not the password'], ['ops-oncall', root]]) {
      await page.getByLabel('Username').fill(username);
      await page.getByLabel('Password').fill(password);
      await page.getByRole('button', { name: 'Sign in', exact: true }).click();
      await expect.poll(() => page.getByRole('alert').textContent()).toContain('WYRD_AUTH_401_UNAUTHENTICATED');
      expect(await page.getByRole('alert').textContent()).toContain('Sign-in not accepted');
      expect((await page.context().cookies()).some((cookie) => cookie.name === 'wyrd_platform_session')).toBe(false);
    }

    // The operator's own password opens the console overview with Rust's session metadata.
    await page.getByLabel('Username').fill('ops-oncall');
    await page.getByLabel('Password').fill(OPERATOR_PASSWORD);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await page.waitForURL(`${bff.url}/platform/ui`);
    expect(await page.getByRole('heading', { level: 1 }).textContent()).toBe('Overview');
    expect(await page.locator('.me .who').textContent()).toContain('Platform admin');
    expect(await page.locator('.me .who b').textContent()).toBe('ops-oncall');
    expect((await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link').allTextContents()).map((label) => label.trim())).toEqual(['Overview', 'Workspaces', 'Sign-in providers', 'Mail', 'Admins', 'Stored secrets', 'Performance']);
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Workspaces' }).click();
    await page.waitForURL(`${bff.url}/platform/ui/workspaces`);
    expect(await page.getByRole('table').textContent()).toContain(server.tenantSlug);
    expect(await page.getByTestId(`status-${server.tenantSlug}`).textContent()).toContain('Active');
    await expectScrollRegion(page, 'Workspaces');
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Admins' }).click();
    await page.waitForURL(`${bff.url}/platform/ui/admins`);
    await expectScrollRegion(page, 'Admins');
    const you = page.getByRole('row').filter({ hasText: '(you)' });
    expect(await you.getByTestId('operator').textContent()).toBe('ops-oncall');
    expect(await you.textContent()).toContain('Password');

    // Rust's cookie is host-only on /platform, HttpOnly and SameSite=Lax; no page carries it, a token or the root key.
    const cookie = (await page.context().cookies()).find((each) => each.name === 'wyrd_platform_session');
    expect(cookie).toMatchObject({ path: '/platform', httpOnly: true, sameSite: 'Lax', domain: '127.0.0.1' });
    const html = await serverHtml(page, `${bff.url}/platform/ui`);
    for (const secret of [cookie?.value ?? '', root, tenantKey]) expect(html).not.toContain(secret);
    expect(html).not.toMatch(/eyJ[\w-]+\.[\w-]+\./);

    // Every request the BFF made to Rust for the console carried only platform cookies.
    const platformCalls = hop.seen.filter((call) => call.path.startsWith('/platform'));
    expect(platformCalls.length).toBeGreaterThan(0);
    for (const call of platformCalls) for (const name of call.cookies) expect(['wyrd_platform_session', 'wyrd_platform_login']).toContain(name);

    // Signing out from the operator's own Admins row ends the session at Rust: the old cookie opens nothing again.
    await you.getByRole('button', { name: 'Sign out' }).click();
    await page.waitForURL(`${bff.url}/platform?ended=1`);
    expect(await page.getByRole('status').textContent()).toContain('Your console session ended. Sign in again.');
    await page.context().addCookies([{ ...cookie!, expires: -1 }]);
    await page.goto(`${bff.url}/platform/ui/providers`);
    await page.waitForURL(`${bff.url}/platform`);
  } finally {
    await browser.close();
    bff.stop();
    hop.stop();
  }
});

/** Sign `name` in to the console at `base` with `password`, landing on the overview. */
async function consoleSignIn(page: Page, base: string, name: string, password: string): Promise<void> {
  await page.goto(`${base}/platform`);
  await page.getByLabel('Username').fill(name);
  await page.getByLabel('Password').fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL(`${base}/platform/ui`);
}

/**
 * Suspend and Resume ask the signed-in operator to confirm it is them once
 * Rust's five-minute proof is stale: nothing changes while the dialog is
 * open, another operator's password and a wrong one refuse, a confirmation
 * finishing after Cancel applies nothing, the operator's own password applies
 * the change, and the now-fresh session resumes at once.
 */
withConsole('a stale console session confirms the operator before suspending a workspace', async ({ server }) => {
  const api = await platformApi(server.baseUrl, server.initializePlatformRoot());
  await registerOperator(api, 'ops-oncall', OPERATOR_PASSWORD);
  await registerOperator(api, 'ops-backup', 'garnet otter 16');
  const slug = server.tenantSlug;
  const status = async () =>
    ((await api('GET', '/platform/tenants')).body.tenants as { slug: string; status: string }[]).find((tenant) => tenant.slug === slug)?.status;
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    await consoleSignIn(page, bff.url, 'ops-oncall', OPERATOR_PASSWORD);
    server.staleConsoleProof();
    await page.goto(`${bff.url}/platform/ui/workspaces`);

    const dialog = page.getByRole('dialog', { name: 'Confirm it is you' });
    // The platform's own wyrd-system workspace is listed but offers no Suspend.
    const system = page.getByRole('row').filter({ hasText: 'wyrd-system' });
    expect(await system.count()).toBe(1);
    expect(await system.getByRole('button').count()).toBe(0);
    const row = page.getByRole('row').filter({ hasText: slug });
    await row.getByRole('button', { name: 'Suspend' }).click();
    await dialog.waitFor();
    expect(await dialog.textContent()).toContain(`Suspending ${slug} is a destructive platform change.`);
    expect(await status()).toBe('active');
    await dialog.getByRole('button', { name: 'Show password' }).click();
    expect(await dialog.getByLabel('Your password').getAttribute('type')).toBe('text');

    // Another operator's password and a wrong one refuse; the workspace stays active.
    for (const password of ['garnet otter 16', 'not the password']) {
      await dialog.getByLabel('Your password').fill(password);
      await dialog.getByRole('button', { name: 'Confirm' }).click();
      await expect.poll(() => dialog.getByRole('alert').textContent()).toContain('Password not accepted');
      expect(await dialog.getByRole('alert').textContent()).toContain('WYRD_AUTH_401_UNAUTHENTICATED');
    }
    expect(await status()).toBe('active');

    // A confirmation that finishes after Cancel applies nothing.
    let release = () => {};
    const held = new Promise<void>((resolve) => (release = resolve));
    await page.route('**/platform/ui/reauth', async (route) => {
      await held;
      await route.continue();
    });
    await dialog.getByLabel('Your password').fill(OPERATOR_PASSWORD);
    await dialog.getByRole('button', { name: 'Confirm' }).click();
    await dialog.getByRole('button', { name: 'Confirming…' }).waitFor();
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    expect(await dialog.count()).toBe(0);
    const late = page.waitForResponse('**/platform/ui/reauth');
    release();
    expect((await late).status()).toBe(204);
    // Any change the late confirmation applied would be a request; wait until none is in flight.
    await page.waitForLoadState('networkidle');
    expect(await status()).toBe('active');
    expect(await dialog.count()).toBe(0);
    expect(await page.getByTestId(`status-${slug}`).textContent()).toContain('Active');
    await page.unroute('**/platform/ui/reauth');

    // The operator's own password applies the suspension it was asked for.
    server.staleConsoleProof();
    await row.getByRole('button', { name: 'Suspend' }).click();
    await dialog.getByLabel('Your password').fill(OPERATOR_PASSWORD);
    await dialog.getByRole('button', { name: 'Confirm' }).click();
    await expect.poll(() => page.getByTestId(`status-${slug}`).textContent()).toContain('Suspended');
    expect(await status()).toBe('suspended');
    expect(await page.getByRole('status').textContent()).toContain(`${slug} is suspended.`);

    // Fresh proof applies Resume at once, without asking again.
    await row.getByRole('button', { name: 'Resume' }).click();
    await expect.poll(() => page.getByTestId(`status-${slug}`).textContent()).toContain('Active');
    expect(await dialog.count()).toBe(0);
    expect(await status()).toBe('active');
  } finally {
    await browser.close();
    bff.stop();
  }
});

/**
 * With a platform OIDC connection the entry offers platform SSO, and only
 * then: a registered operator signs in through it, and a stale session's
 * Suspend asks for a forced-fresh IdP sign-in in a pop-up. Another
 * registered operator's return refuses and changes nothing; the same
 * operator's return applies the suspension.
 */
withConsole('a platform SSO operator confirms a suspension at the identity provider', async ({ server }) => {
  const api = await platformApi(server.baseUrl, server.initializePlatformRoot());
  const slug = server.tenantSlug;
  const status = async () =>
    ((await api('GET', '/platform/tenants')).body.tenants as { slug: string; status: string }[]).find((tenant) => tenant.slug === slug)?.status;
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    const sso = page.getByRole('button', { name: 'Sign in with platform SSO' });
    await page.goto(`${bff.url}/platform`);
    // Without a platform OIDC connection the entry offers no SSO button at all.
    await page.getByRole('heading', { name: 'Platform admin' }).waitFor();
    expect(await sso.count()).toBe(0);

    const connected = await api('PUT', '/platform/oidc/connection', { issuer_url: google.issuer, client_id: 'wyrd-platform', client_auth: { method: 'public' } });
    expect(connected.status, JSON.stringify(connected.body)).toBe(200);
    await registerOperator(api, 'ops-lead', null, 'lead@ops.test');
    await registerOperator(api, 'ops-deputy', null, 'deputy@ops.test');
    google.account = { sub: 'idp-lead', email: 'lead@ops.test' };
    await page.reload();
    await sso.click();
    await page.waitForURL(`${bff.url}/platform/ui`);
    expect(await page.locator('.me .who b').textContent()).toBe('ops-lead');
    await page.goto(`${bff.url}/platform/ui/admins`);
    expect(await page.getByRole('row').filter({ hasText: '(you)' }).textContent()).toContain('Platform SSO');
    expect((await page.context().cookies()).find((cookie) => cookie.name === 'wyrd_platform_session')).toMatchObject({ path: '/platform', httpOnly: true });

    server.staleConsoleProof();
    await page.goto(`${bff.url}/platform/ui/workspaces`);
    const dialog = page.getByRole('dialog', { name: 'Confirm it is you' });
    const row = page.getByRole('row').filter({ hasText: slug });
    await row.getByRole('button', { name: 'Suspend' }).click();
    expect(await dialog.textContent()).toContain('Your identity provider asks you to sign in again');
    expect(await dialog.getByLabel('Your password').count()).toBe(0);

    // Another registered operator signing in at the IdP confirms nothing.
    google.account = { sub: 'idp-deputy', email: 'deputy@ops.test' };
    const refused = page.waitForEvent('popup');
    await dialog.getByRole('button', { name: 'Continue with platform SSO' }).click();
    await (await refused).waitForEvent('close');
    await expect.poll(() => dialog.getByRole('alert').textContent()).toContain('WYRD_AUTH_401_UNAUTHENTICATED');
    expect(await status()).toBe('active');
    expect(await page.locator('.me .who b').textContent()).toBe('ops-lead');

    // The same operator's fresh IdP sign-in applies the suspension.
    google.account = { sub: 'idp-lead', email: 'lead@ops.test' };
    const confirmed = page.waitForEvent('popup');
    await dialog.getByRole('button', { name: 'Continue with platform SSO' }).click();
    await (await confirmed).waitForEvent('close');
    await expect.poll(() => page.getByTestId(`status-${slug}`).textContent()).toContain('Suspended');
    expect(await status()).toBe('suspended');
    expect(await dialog.count()).toBe(0);
    // The proof is fresh now, so Resume applies without asking again.
    await row.getByRole('button', { name: 'Resume' }).click();
    await expect.poll(status).toBe('active');
    expect(await dialog.count()).toBe(0);
  } finally {
    await browser.close();
    bff.stop();
    google.account = { sub: 'google-user', email: 'user@gmail.test' };
  }
});

/**
 * The Social sign-in view shows each shared provider's callback URL and
 * instructions, saves a client as a new untested revision without ever
 * showing its secret, and counts a provider test only for the revision it
 * ran against: a test finishing after a newer save proves nothing, a test of
 * the current revision lets the operator enable it, and an Enable against a
 * revision replaced behind the page refuses as a changed provider.
 */
withConsole('the console tests a provider revision before enabling it', async ({ server }) => {
  const api = await platformApi(server.baseUrl, server.initializePlatformRoot());
  await registerOperator(api, 'ops-oncall', OPERATOR_PASSWORD);
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const context = await browser.newContext();
    const page = await context.newPage();
    await consoleSignIn(page, bff.url, 'ops-oncall', OPERATOR_PASSWORD);
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Sign-in providers' }).click();
    await page.waitForURL(`${bff.url}/platform/ui/providers`);
    expect(await page.getByRole('heading', { level: 1 }).textContent()).toBe('Sign-in providers');
    const googleCard = page.getByTestId('provider-google');
    const state = page.getByTestId('state-google');
    expect(await state.textContent()).toContain('Not set up');
    expect(await googleCard.textContent()).toContain('/auth/social/google/callback');
    const notice = page.getByRole('status');
    const save = async (clientId: string, secret: string) => {
      if (await googleCard.getByRole('button', { name: 'Replace' }).count()) await googleCard.getByRole('button', { name: 'Replace' }).click();
      await googleCard.getByLabel('Client ID').fill(clientId);
      await googleCard.getByLabel('Client secret').fill(secret);
      await googleCard.getByRole('button', { name: 'Save client' }).click();
    };

    await save('wyrd-google', 'google-secret-one');
    await expect.poll(() => state.textContent()).toContain('Untested');
    expect(await notice.textContent()).toContain('Google revision 1 saved. It is untested and not offered.');
    expect(await googleCard.getByRole('button', { name: 'Turn on' }).isDisabled()).toBe(true);
    expect(await googleCard.textContent()).toContain('Test revision 1 before turning it on.');
    // A saved client shows its id; Replace opens an empty form for the next one.
    await googleCard.getByRole('button', { name: 'Replace' }).click();
    expect(await googleCard.getByLabel('Client secret').inputValue()).toBe('');
    await googleCard.getByRole('button', { name: 'Cancel' }).click();
    expect(await serverHtml(page, `${bff.url}/platform/ui/providers`)).not.toContain('google-secret-one');

    // A test of revision 1 that finishes after revision 2 is saved proves nothing about revision 2.
    let release = () => {};
    const held = new Promise<void>((resolve) => (release = resolve));
    let reached = () => {};
    const atProvider = new Promise<void>((resolve) => (reached = resolve));
    await context.route(`${google.issuer}/authorize**`, async (route) => {
      reached();
      await held;
      await route.continue();
    });
    const stale = page.waitForEvent('popup');
    await googleCard.getByRole('button', { name: 'Test sign-in' }).click();
    await atProvider;
    await save('wyrd-google-2', 'google-secret-two');
    await expect.poll(() => googleCard.textContent()).toContain('Test revision 2 before turning it on.');
    release();
    await (await stale).waitForEvent('close');
    // The console has finished with that test once its button reads Test sign-in again.
    await googleCard.getByRole('button', { name: 'Test sign-in' }).waitFor();
    expect(await state.textContent()).toContain('Untested');
    expect(await notice.textContent()).not.toContain('is tested');
    await context.unroute(`${google.issuer}/authorize**`);

    // A test of the current revision lets the operator enable it.
    const current = page.waitForEvent('popup');
    await googleCard.getByRole('button', { name: 'Test sign-in' }).click();
    await (await current).waitForEvent('close');
    await expect.poll(() => state.textContent()).toContain('Tested · off');
    expect(await notice.textContent()).toContain('Signed in at Google. Revision 2 is tested; enable it to offer it.');

    // A revision saved behind the page makes Enable refuse as a changed provider.
    expect((await api('PUT', '/platform/social/providers/google', { client_id: 'wyrd-google-3', client_secret: 'google-secret-three' })).status).toBe(200);
    await googleCard.getByRole('button', { name: 'Turn on' }).click();
    await expect.poll(() => page.getByRole('alert').textContent()).toContain('This provider changed');
    expect(await page.getByRole('alert').textContent()).toContain('WYRD_SPEC_409_CONFLICT');
    await page.reload();
    expect(await state.textContent()).toContain('Untested');

    const third = page.waitForEvent('popup');
    await googleCard.getByRole('button', { name: 'Test sign-in' }).click();
    await (await third).waitForEvent('close');
    await expect.poll(() => state.textContent()).toContain('Tested · off');
    await googleCard.getByRole('button', { name: 'Turn on' }).click();
    await expect.poll(() => state.textContent()).toContain('On');
    expect(await notice.textContent()).toContain('Google is offered on sign-in and signup pages.');
    const html = await serverHtml(page, `${bff.url}/platform/ui/providers`);
    for (const secret of ['google-secret-one', 'google-secret-two', 'google-secret-three']) expect(html).not.toContain(secret);
  } finally {
    await browser.close();
    bff.stop();
  }
});

/**
 * The Mail relay view starts with no relay, saves one whose password is
 * never shown, keeps the stored password when a save leaves it blank,
 * removes username and password only when the operator asks, and reports a
 * test send as the relay's acceptance or its error, never as delivery.
 */
withConsole('the console keeps a relay password unless the operator removes it', async ({ server }) => {
  const api = await platformApi(server.baseUrl, server.initializePlatformRoot());
  await registerOperator(api, 'ops-oncall', OPERATOR_PASSWORD);
  const mailpitPort = Number((process.env.WYRD_TEST_MAILPIT_SMTP ?? '').split(':').pop());
  expect(mailpitPort).toBeGreaterThan(0);
  const stored = async () => (await api('GET', '/platform/mail')).body.relay as { username: string | null; password_set: boolean } | null;
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    await consoleSignIn(page, bff.url, 'ops-oncall', OPERATOR_PASSWORD);
    await page.getByRole('navigation', { name: 'Destinations' }).getByRole('link', { name: 'Mail' }).click();
    await page.waitForURL(`${bff.url}/platform/ui/mail`);
    expect(await page.getByRole('heading', { level: 1 }).textContent()).toBe('Mail');
    expect(await page.getByTestId('no-relay').textContent()).toContain('– No relay. Wyrd emails nothing');
    expect(await page.getByRole('button', { name: 'Send test' }).count()).toBe(0);
    const relay = page.getByTestId('relay');
    const notice = page.getByRole('status').first();

    await page.getByLabel('Host').fill('127.0.0.1');
    await page.getByLabel('Port').fill(String(mailpitPort));
    await page.getByLabel('Security').selectOption('none');
    await page.getByLabel('Username').fill('relay-user');
    await page.getByLabel('Password', { exact: true }).fill('relay-pass-one');
    await page.getByLabel('Sender address').fill('no-reply@example.test');
    await page.getByRole('button', { name: 'Save relay' }).click();
    await expect.poll(() => notice.textContent()).toContain('Mail relay saved.');
    expect(await relay.textContent()).toContain('✓ stored, never shown');
    expect(await relay.textContent()).toContain(`127.0.0.1:${mailpitPort}`);
    expect(await page.getByLabel('Password', { exact: true }).inputValue()).toBe('');
    expect(await serverHtml(page, `${bff.url}/platform/ui/mail`)).not.toContain('relay-pass-one');

    // A blank password keeps the stored one.
    await page.getByLabel('Sender address').fill('relay@example.test');
    await page.getByRole('button', { name: 'Save relay' }).click();
    await expect.poll(() => relay.textContent()).toContain('relay@example.test');
    expect(await relay.textContent()).toContain('✓ stored, never shown');
    expect(await stored()).toMatchObject({ username: 'relay-user', password_set: true });

    // Removal is explicit: it drops the username and the password it was sealed to.
    await page.getByLabel('Remove the stored username and password').check();
    await page.getByRole('button', { name: 'Save relay' }).click();
    await expect.poll(() => relay.textContent()).toContain('– none');
    expect(await stored()).toMatchObject({ username: null, password_set: false });

    // A test send reports the relay's acceptance, not delivery.
    await page.getByLabel('Recipient').fill('ops@example.test');
    await page.getByRole('button', { name: 'Send test' }).click();
    await expect.poll(() => page.getByTestId('test-result').textContent()).toContain('✓ The relay accepted the message. That does not prove it reached the inbox.');

    // A relay that refuses the connection is reported with its error.
    await page.getByLabel('Port').fill('9');
    await page.getByRole('button', { name: 'Save relay' }).click();
    await expect.poll(() => relay.textContent()).toContain('127.0.0.1:9');
    await page.getByRole('button', { name: 'Send test' }).click();
    await expect.poll(() => page.getByTestId('test-result').textContent()).toContain('✕ The relay did not accept the message.');
    expect(await page.getByTestId('test-result').locator('code').textContent()).not.toBe('');
  } finally {
    await browser.close();
    bff.stop();
  }
});

/**
 * The Signup view reads and saves Rust's login settings: public signup, the
 * per-identity workspace limit and a Turnstile challenge whose secret is
 * never shown, kept when left blank and removed with the challenge. A save
 * on a stale session asks the operator to confirm it is them first.
 */
withConsole('the console saves signup settings and keeps the challenge secret', async ({ server }) => {
  const api = await platformApi(server.baseUrl, server.initializePlatformRoot());
  await registerOperator(api, 'ops-oncall', OPERATOR_PASSWORD);
  const settings = async () => (await api('GET', '/platform/login-settings')).body;
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    await consoleSignIn(page, bff.url, 'ops-oncall', OPERATOR_PASSWORD);
    // Sign-up settings live on the overview.
    expect(await page.getByRole('heading', { level: 1 }).textContent()).toBe('Overview');
    expect(await page.getByLabel('Password sign-in').isChecked()).toBe(true);
    expect(await page.getByLabel('Allow new workspaces').isChecked()).toBe(false);
    expect(await page.getByLabel('Workspaces per person').inputValue()).toBe('3');
    const notice = page.getByRole('status');

    await page.getByLabel('Allow new workspaces').check();
    await page.getByLabel('Workspaces per person').fill('2');
    await page.getByLabel('Human challenge').check();
    await page.getByLabel('Site key').fill('turnstile-site-key');
    await page.getByLabel('Secret key').fill('turnstile-secret-value');
    await page.getByRole('button', { name: 'Save settings' }).click();
    await expect.poll(() => notice.textContent()).toContain('Login and signup settings saved.');
    expect(await settings()).toMatchObject({ password_enabled: true, signup_enabled: true, signup_workspace_cap: 2, signup_challenge: { site_key: 'turnstile-site-key' } });
    expect(await page.getByLabel('Secret key').inputValue()).toBe('');
    expect(await serverHtml(page, `${bff.url}/platform/ui`)).not.toContain('turnstile-secret-value');

    // A stale session confirms first; a blank secret keeps the stored one.
    server.staleConsoleProof();
    await page.reload();
    await page.getByLabel('Workspaces per person').fill('4');
    await page.getByRole('button', { name: 'Save settings' }).click();
    const dialog = page.getByRole('dialog', { name: 'Confirm it is you' });
    expect(await dialog.textContent()).toContain('Changing login and signup settings is a destructive platform change.');
    expect((await settings()).signup_workspace_cap).toBe(2);
    await dialog.getByLabel('Your password').fill(OPERATOR_PASSWORD);
    await dialog.getByRole('button', { name: 'Confirm' }).click();
    await expect.poll(async () => (await settings()).signup_workspace_cap).toBe(4);
    expect((await settings()).signup_challenge).toEqual({ site_key: 'turnstile-site-key' });

    // Turning the challenge off removes it.
    await page.getByLabel('Human challenge').uncheck();
    await page.getByRole('button', { name: 'Save settings' }).click();
    await expect.poll(async () => (await settings()).signup_challenge ?? null).toBeNull();
    await captureAdmin(page, `${bff.url}/platform/ui`, ['', 'workspaces', 'providers', 'mail', 'admins', 'secrets'], 'platform');
  } finally {
    await browser.close();
    bff.stop();
  }
});

/** A dashboard execution answer, each panel's populated result read positionally. */
type DashboardAnswer = {
  readonly bucket: string;
  readonly range: { readonly from: string; readonly to: string };
  readonly panels: readonly { readonly id: string; readonly outcome: { readonly state: string; readonly result?: { readonly columns: readonly { readonly name: string }[]; readonly rows: readonly unknown[][] } } }[];
  readonly family?: DashboardAnswer | null;
};

/**
 * A loopback hop recording each saved-analytics and query request the BFF
 * sends the server, as `METHOD /path?query`, and each dashboard execution's
 * answer as the server sent it.
 */
async function analyticsTap(target: string) {
  const seen: string[] = [];
  const answers: DashboardAnswer[] = [];
  let intercept: ((method: string, url: string) => Promise<{ status: number; body: unknown } | void> | undefined) | undefined;
  const server = createHttpServer((req, res) => {
    const url = req.url ?? '/';
    const method = req.method ?? 'GET';
    if (/^\/v1\/(analytics|query)/.test(url)) seen.push(`${method} ${url}`);
    const forward = () => {
      const kept = /^\/v1\/analytics\/dashboards\/(.+\/)?execute$/.test(url);
      // An answer read here is asked for uncompressed.
      const headers = kept ? { ...req.headers, 'accept-encoding': 'identity' } : req.headers;
      const upstream = httpRequest(new URL(url, target), { method, headers }, (answer) => {
        res.writeHead(answer.statusCode ?? 502, answer.headers);
        if (kept) {
          const chunks: Buffer[] = [];
          answer.on('data', (chunk: Buffer) => chunks.push(chunk));
          answer.on('end', () => {
            if ((answer.statusCode ?? 500) < 300) answers.push(JSON.parse(Buffer.concat(chunks).toString()) as DashboardAnswer);
          });
        }
        answer.pipe(res);
      });
      res.once('close', () => upstream.destroy());
      upstream.on('error', () => res.destroy());
      req.pipe(upstream);
    };
    const held = intercept?.(method, url);
    if (!held) return forward();
    void held.then((override) => {
      if (res.destroyed || res.writableEnded) return;
      if (override) {
        res.writeHead(override.status, { 'content-type': 'application/problem+json' });
        res.end(JSON.stringify(override.body));
        return;
      }
      forward();
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as { port: number };
  return {
    url: `http://127.0.0.1:${port}`,
    /** The requests recorded since the last call, which it clears. */
    take: () => seen.splice(0),
    /** The dashboard execution answers recorded since the last call, which it clears. */
    answers: () => answers.splice(0),
    /** Optionally hold or override matching requests before forwarding upstream. */
    intercept: (fn: typeof intercept) => {
      intercept = fn;
    },
    stop: () => server.close()
  };
}

test('a dashboard reads every panel in one execution per range, edits as a draft, merges a stale save and duplicates', async ({ server, ui }) => {
  const SPANS =
    'SELECT date_bin(CAST($3 AS INTERVAL), start_time_unix_nano) AS at, count(*) AS spans FROM bifrost.traces.spans ' +
    'WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMPTZ) AND start_time_unix_nano < CAST($2 AS TIMESTAMPTZ) GROUP BY 1 ORDER BY 1';
  const ranged = [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }] as const;
  const analytics = await Analytics.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey }) });
  const chart = async (title: string, visualization: ChartDefinition['visualization']) =>
    (await analytics.create({ title, definition: { kind: 'chart', spec: { visualization, query: { inline: { sql: SPANS, parameters: ranged } } } } })).summary;
  // Spare is the oldest of 101 charts, so only the picker's second page offers it.
  const spare = await chart('Spare', { type: 'bar', x: 'at', y: ['spans'] });
  const spans = await chart('Spans', { type: 'timeseries', x: 'at', y: ['spans'] });
  const table = await chart('Span table', { type: 'table' });
  await Promise.all(Array.from({ length: 98 }, (_, index) => chart(`Filler ${index}`, { type: 'stat', y: 'spans' })));
  const spec: Dashboard = {
    default_range: RANGE,
    variables: [],
    panels: [
      { id: 'spans', layout: { x: 0, y: 0, w: 6, h: 6 }, chart: { saved: { id: spans.id, revision: 1 } } },
      { id: 'table', layout: { x: 6, y: 0, w: 6, h: 6 }, chart: { saved: { id: table.id, revision: 1 } } }
    ]
  };
  const board = (await analytics.create({ title: 'Agent overview', definition: { kind: 'dashboard', spec } })).summary;
  const tap = await analyticsTap(ui.serverUrl);
  const bff = await startBff(tap.url);
  try {
    const page = await signIn(ui.browser, bff.url, TENANT, ui.adminKey);
    let runs = 0;
    page.on('request', (request) => void (request.method() === 'POST' && request.url().endsWith('/run') && (runs += 1)));
    const root = `${bff.url}/t/${TENANT}/observe/dashboards`;
    const reads = () => server.bifrostReadDecisionCount(ui.tenant);
    tap.take();

    // The library is one list read.
    await page.goto(root);
    await page.getByRole('link', { name: 'Agent overview' }).waitFor();
    expect(tap.take()).toEqual(['GET /v1/analytics/assets?kind=dashboard']);

    // Opening it is one execution of every panel that answers the definition too; the browser reads nothing more.
    // Its two panels run the same query, so the execution is one Bifrost read.
    let before = reads();
    await page.getByRole('link', { name: 'Agent overview' }).click();
    await page.waitForURL(`${root}/${board.id}`);
    await page.getByRole('region', { name: 'Span table table' }).waitFor();
    await page.getByRole('application', { name: /^Spans: / }).waitFor();
    expect(tap.take()).toEqual([`POST /v1/analytics/dashboards/${board.id}/execute`]);
    expect(runs).toBe(0);
    expect(reads() - before).toBe(1);

    // A new range is one execution and one Bifrost read for every panel, kept in the URL.
    before = reads();
    await page.getByRole('button', { name: /^Time range:/ }).click();
    await page.getByRole('button', { name: 'Last 15 minutes' }).click();
    await expect.poll(() => runs).toBe(1);
    await expect.poll(() => tap.take()).toEqual([`POST /v1/analytics/dashboards/${board.id}/execute`]);
    expect(new URL(page.url()).searchParams.get('last')).toBe('15m');
    expect(reads() - before).toBe(1);

    // Editing reads the chart picker's first page and no data: moving or resizing a panel and placing a saved chart change only the draft.
    // Spare is past the first 100 charts; More charts reads the next page in one listing and keeps the first page's charts.
    before = reads();
    await page.getByRole('link', { name: 'Edit', exact: true }).click();
    await page.getByRole('complementary', { name: 'Edit panels' }).waitFor();
    await page.getByRole('button', { name: 'Move or resize table' }).focus();
    await page.keyboard.press('ArrowDown');
    await page.keyboard.press('Shift+ArrowDown');
    await page.keyboard.press('Enter');
    const picker = page.getByLabel('Add a saved chart');
    await page.getByRole('button', { name: 'More charts' }).waitFor();
    expect(await picker.locator('option').count()).toBe(1 + 100);
    expect(await picker.locator('option', { hasText: 'Spare · r1' }).count()).toBe(0);
    const first = tap.take();
    expect(first).toEqual(['GET /v1/analytics/assets?kind=chart']);
    await page.getByRole('button', { name: 'More charts' }).click();
    await picker.locator('option', { hasText: 'Spare · r1' }).waitFor({ state: 'attached' });
    expect(await picker.locator('option').count()).toBe(1 + 101);
    expect(await page.getByRole('button', { name: 'More charts' }).count()).toBe(0);
    const more = tap.take();
    expect(more).toHaveLength(1);
    expect(more[0]).toMatch(/^GET \/v1\/analytics\/assets\?kind=chart&after=[^&]+$/);
    await picker.selectOption({ label: 'Spare · r1' });
    await page.getByRole('button', { name: 'Add', exact: true }).click();
    await page.getByText('Save the dashboard to run this panel.').waitFor();
    expect(tap.take()).toEqual([]);
    expect(runs).toBe(1);
    expect(reads() - before).toBe(0);

    // Someone else saves first: the save is refused, names their revision and keeps this draft until it is saved over it.
    await analytics.update(board.id, { base_revision: 1, title: 'Agent overview', definition: { kind: 'dashboard', spec } });
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await page.getByText('Revision 2 was saved while you edited.').waitFor();
    expect(await page.locator('[data-panel]').count()).toBe(3);
    // Saving is one mutation and the page then reads itself in one execution.
    tap.take();
    await page.getByRole('button', { name: 'Save over r2' }).click();
    await page.waitForURL((url) => !url.searchParams.has('edit'));
    await page.getByRole('region', { name: 'Spare', exact: true }).waitFor();
    expect(tap.take()).toEqual([`PUT /v1/analytics/assets/${board.id}`, `POST /v1/analytics/dashboards/${board.id}/execute`]);
    const saved = await analytics.get(board.id);
    expect(saved.revision).toBe(3);
    const panels = saved.definition.kind === 'dashboard' ? saved.definition.spec.panels : [];
    expect(panels.map((each) => [each.id, each.layout.y, each.layout.h, 'saved' in each.chart ? each.chart.saved : each.chart])).toEqual([
      ['spans', 0, 6, { id: spans.id, revision: 1 }],
      ['table', 1, 7, { id: table.id, revision: 1 }],
      ['panel-3', 8, 6, { id: spare.id, revision: 1 }]
    ]);

    const shots = process.env.WYRD_UI_CAPTURE_DIR;
    if (shots)
      for (const width of [1280, 390])
        for (const [state, search] of [['view', ''], ['edit', '?edit=1'], ['library', null]] as const)
          for (const mode of ['light', 'dark'] as const) {
            await page.setViewportSize({ width, height: 900 });
            await page.context().addCookies([{ name: 'wyrd-mode', value: mode, url: bff.url }]);
            await page.goto(search === null ? root : `${root}/${board.id}${search}`, { waitUntil: 'networkidle' });
            await page.screenshot({ path: join(shots, `dashboards-${state}-${mode}-${width}.png`), fullPage: true });
          }
    await page.setViewportSize({ width: 1440, height: 900 });

    // Opening Share is one access-list read and no data read; the definition grants no source access.
    await page.goto(`${root}/${board.id}`);
    await page.getByRole('region', { name: 'Spare', exact: true }).waitFor();
    tap.take();
    before = reads();
    await page.getByRole('link', { name: 'Share', exact: true }).click();
    await page.getByText("Sharing grants the dashboard's definition only.").waitFor();
    expect(tap.take()).toEqual([`GET /v1/analytics/assets/${board.id}/access`]);
    expect(reads() - before).toBe(0);

    // Duplicating opens a private copy pinning the same charts.
    await page.goto(`${root}/${board.id}`);
    await page.getByRole('link', { name: 'Duplicate', exact: true }).click();
    await page.getByLabel('Name').fill('Agent overview, mine');
    // Duplicating is one copy and the copy then reads itself in one execution.
    tap.take();
    await page.getByRole('button', { name: 'Duplicate', exact: true }).click();
    await page.waitForURL((url) => url.pathname.startsWith(`/t/${TENANT}/observe/dashboards/`) && !url.pathname.endsWith(board.id));
    await page.getByRole('heading', { name: 'Agent overview, mine' }).waitFor();
    const copy = new URL(page.url()).pathname.split('/').pop();
    expect(tap.take()).toEqual([`POST /v1/analytics/assets/${board.id}/copy`, `POST /v1/analytics/dashboards/${copy}/execute`]);

    // A caller who was never shared it cannot tell it exists.
    const reader = await signIn(ui.browser, bff.url, TENANT, ui.readerKey);
    await reader.goto(`${root}/${board.id}`);
    await reader.getByText('WYRD_ANALYTICS_404_ASSET_NOT_FOUND').waitFor();
    await reader.context().close();
  } finally {
    bff.stop();
    tap.stop();
  }
});

/** One Chat Completions answer from the local provider, using 100k input and 50k output tokens. */
const COMPLETION = {
  id: 'chatcmpl-ui',
  object: 'chat.completion',
  created: 1,
  model: 'gpt-4o',
  choices: [{ index: 0, message: { role: 'assistant', content: 'hi' }, finish_reason: 'stop' }],
  usage: { prompt_tokens: 100_000, completion_tokens: 50_000, total_tokens: 150_000 }
};
/** Whether the local provider fails every call, as an outage does. */
let providerDown = false;
/** A server whose Gateway upstream is a local provider answering every call with `COMPLETION`, or failing while `providerDown`. */
const routed = serverTest({ perTest: true, provider: () => (providerDown ? { status: 503, body: { error: { message: 'overloaded' } } } : { status: 200, body: COMPLETION }) });

/** Draw the Gateway page at `url` at desktop and phone width in both themes; with a capture directory set, keep each as a full-page screenshot. */
async function captureGateway(page: Page, url: string, name: string) {
  await page.goto(url);
  for (const width of [1440, 390]) {
    await page.setViewportSize({ width, height: 900 });
    // The page never scrolls sideways once charts have measured the new width; wide tables scroll inside their own region.
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth), { message: `${name} at ${width}` }).toBeLessThanOrEqual(1);
    for (const mode of ['light', 'dark'] as const) {
      await page.evaluate((next) => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = next), mode);
      if (process.env.WYRD_UI_CAPTURE_DIR) await page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `gateway-${name}-${mode}-${width}.png`), fullPage: true });
    }
  }
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.evaluate(() => ((document.querySelector('.app-root') as HTMLElement).dataset.mode = 'light'));
}

/**
 * An administrator reads real Gateway calls in Settings → LLM Gateway: the
 * Overview's totals, tokens and cost come from the recorded
 * `bifrost.gateway.calls` rows, unpriced calls stay unknown until a
 * negotiated price applies, Controls saves limits and budgets each on its
 * own, a deployment's key opens in Secrets and Secrets links back, and a
 * removed price stops applying. Overview shows this server's recording
 * health, Budgets the enforcement facts status holds for the saved budget,
 * and a failing provider's deployment this server's cooldown, each as status
 * reports it. A non-administrator sees the refusal and their direct post
 * changes nothing.
 */
/** The scan operators of an `EXPLAIN ANALYZE` plan, with the files they opened and the rows they emitted. */
function scanWork(plan: string) {
  const scans = plan.split('\n').filter((line) => /(DataSource|Scan|Memtable|Parquet)\w*Exec/.test(line));
  const sum = (name: string) => scans.reduce((total, line) => total + Number(line.match(new RegExp(`[ ,\\[]${name}=([0-9]+)`))?.[1] ?? 0), 0);
  return { scans: scans.length, files: sum('files_opened'), rows: sum('output_rows'), lines: scans };
}

/**
 * The Overview reads real `bifrost.gateway.calls` rows in seven flat
 * statements, whatever the usage each call reported: successful calls with
 * two token amounts, a failed call with none and a refused call count once
 * each, tokens sum exactly, and p50/p95 are approximate percentiles within the
 * recorded durations. Each statement scans the table as a plain read over the
 * range does, and filtering one deployment prunes the other deployment's
 * flushed file through `requested_deployment`, which the nested
 * `requested_model` field it replaces could not.
 */
routed('the Gateway Overview reads its calls in seven flat statements, and a deployment filter prunes the other deployments', async ({ server }) => {
  vi.stubEnv('WYRD_TEST_GATEWAY_PROVIDER_KEY', 'sk-ui-upstream');
  const adminKey = server.bootstrapService(['admin'], 'gateway_scan_admin');
  const api = await tenantApi(server.baseUrl, adminKey);
  const must = async (method: string, path: string, body: unknown) => {
    const answer = await api(method, path, body);
    expect(answer.status, `${path} ${JSON.stringify(answer.body)}`).toBeLessThan(300);
  };
  await must('PUT', '/admin/gateway/provider-credentials/openai-key', { name: 'openai-key', provider: 'openai', source: { environment: { binding: 'test-provider-key' } } });
  for (const name of ['openai', 'backup'])
    await must('PUT', `/admin/gateway/provider-deployments/${name}`, { name, adapter: 'openai', auth: { bearer: { credential: 'openai-key' } }, capabilities: ['chat_completions'], models: ['gpt-4o'] });
  await must('PUT', '/admin/gateway/capture-policy', { mode: 'metadata', payload_fields: [] });
  const token = await WyrdClient.connect({ serverUrl: server.baseUrl, credential: adminKey }).accessToken();
  const ask = async (deployment: string, status: number) => {
    const answer = await fetch(`${server.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ model: `${deployment}/gpt-4o`, messages: [{ role: 'user', content: 'hi' }] })
    });
    expect(answer.status, await answer.clone().text()).toBe(status);
  };
  /** A negotiated price for `deployment`'s model in `currency`, in force from today. */
  const price = (deployment: string, currency: string) =>
    must('POST', '/admin/gateway/model-prices', {
      model: { deployment, model: 'gpt-4o' },
      currency,
      effective_at: `${new Date().toISOString().slice(0, 10)}T00:00:00Z`,
      rates: [
        { dimension: 'input_tokens', unit: '1m_tokens', price: '1' },
        { dimension: 'output_tokens', unit: '1m_tokens', price: '2' }
      ]
    });
  // Each deployment's calls land in their own flushed file within the same hour. One openai call is priced in EUR;
  // retiring that price lets a later price use USD, and every call keeps the currency it was recorded in.
  await price('openai', 'EUR');
  await ask('openai', 200);
  await must('POST', '/admin/gateway/model-prices/retire', { model: { deployment: 'openai', model: 'gpt-4o' } });
  for (let n = 0; n < 3; n++) await ask('openai', 200);
  providerDown = true;
  try {
    await ask('openai', 503);
  } finally {
    providerDown = false;
  }
  await must('PATCH', '/admin/gateway/governance-policy', {
    limits: [{ subject: 'tenant', target: { deployment: { deployment: 'openai' } }, requests_per_minute: 1, tokens_per_minute: null, concurrent_calls: null }]
  });
  // The limit admits one more call in this minute and refuses the next.
  await ask('openai', 200);
  await ask('openai', 429);
  server.flushBifrost();
  for (let n = 0; n < 2; n++) await ask('backup', 200);
  await price('backup', 'USD');
  await ask('backup', 200);
  server.flushBifrost();

  const run = nodeExecutor(WyrdClient.connect({ serverUrl: server.baseUrl, credential: adminKey }));
  const window = windowOf('24h', Date.now());
  const query = async (sql: string, params: readonly unknown[] = []) => {
    const [result] = await run.run([{ op: 'bifrost.query', sql, params } as never]);
    if (!result.ok) throw new Error(`${sql}: ${JSON.stringify(result.problem)}`);
    return result.value as { columns: { name: string }[]; rows: unknown[][] };
  };
  /** A Bifrost read's SQL and parameters. */
  type Read = { sql: string; params?: readonly unknown[] };
  const explained = async (read: Read) => scanWork((await query(`EXPLAIN ANALYZE ${read.sql}`, read.params)).rows.map((row) => String(row[1])).join('\n'));

  // Independent facts from the raw rows.
  const raw = await query(
    "SELECT requested_deployment, outcome, refused, usage IS NOT NULL AS has_usage, date_part('epoch', terminal_at) - date_part('epoch', started_at) AS latency_s FROM bifrost.gateway.calls",
    []
  );
  const facts = raw.rows.map(([deployment, outcome, refused, usage, latency]) => ({ deployment, outcome, refused, usage, latency: Number(latency) }));
  expect(facts.filter((row) => row.deployment === 'openai').map((row) => [row.outcome === 'succeeded', row.refused, row.usage]).sort()).toEqual(
    [[false, false, false], [false, true, false], [true, false, true], [true, false, true], [true, false, true], [true, false, true], [true, false, true]].sort()
  );
  const percentile = (values: number[], at: number) => {
    const sorted = [...values].sort((a, b) => a - b);
    const rank = at * (sorted.length - 1);
    const below = Math.floor(rank);
    return sorted[below] + (sorted[Math.ceil(rank)] - sorted[below]) * (rank - below);
  };

  /** The Overview's reads over `deployment`, with every statement they issued. */
  const overviewOf = async (deployment: string | null) => {
    const reads: { sql: string; params?: readonly unknown[] }[] = [];
    const recording: Executor = { run: (requests, signal) => (reads.push(...(requests as unknown as typeof reads)), run.run(requests, signal)) };
    const panels = loadPanels(recording, '24h', window, deployment);
    const [tiles, costs, outcomes, latency, models] = await Promise.all([panels.tiles, panels.costs, panels.outcomes, panels.latency, loadModels(recording, window, deployment, null)]);
    return { tiles: tiles.value, costs: costs.value, outcomes: outcomes.value, latency: latency.value, models: models.value, reads };
  };
  const all = await overviewOf(null);
  expect(all.reads).toHaveLength(7);
  expect(all.tiles).toEqual({ requests: 10, failed: 1, refused: 1, unpriced: 6 });
  // Each priced call costs 100k input and 50k output tokens at 1 and 2 per million: 0.2 in its own currency, never summed across them.
  const amounts = (costs: { currency: string; amount: string }[] = []) => costs.map(({ currency, amount }) => [currency, Number(amount)]);
  expect(amounts(all.costs ?? [])).toEqual([['EUR', 0.2], ['USD', 0.2]]);
  const total = (values: (number | null)[] = []) => values.reduce<number>((sum, n) => sum + (n ?? 0), 0);
  expect([total(all.outcomes?.succeeded), total(all.outcomes?.failed), total(all.outcomes?.refused)]).toEqual([8, 1, 1]);
  const openai = all.models?.rows.find((row) => row.deployment === 'openai');
  expect(openai).toMatchObject({ requests: 7, failed: 1, refused: 1, tokens: { input_tokens: '500000', output_tokens: '250000' } });
  expect(amounts(openai?.costs ?? [])).toEqual([['EUR', 0.2]]);
  const latencies = facts.filter((row) => row.deployment === 'openai').map((row) => row.latency);
  expect(openai?.p95).toBeGreaterThanOrEqual(percentile(latencies, 0.5));
  expect(openai?.p95).toBeLessThanOrEqual(Math.max(...latencies));
  const [p50, p95] = [all.latency?.p50.find((v) => v !== null) ?? NaN, all.latency?.p95.find((v) => v !== null) ?? NaN];
  expect(p50).toBeGreaterThanOrEqual(Math.min(...facts.map((row) => row.latency)));
  expect(p95).toBeGreaterThanOrEqual(p50);
  expect(p95).toBeLessThanOrEqual(Math.max(...facts.map((row) => row.latency)));
  const backupRow = all.models?.rows.find((row) => row.deployment === 'backup');
  expect(backupRow).toMatchObject({ requests: 3, tokens: { input_tokens: '300000', output_tokens: '150000' } });
  expect(amounts(backupRow?.costs ?? [])).toEqual([['USD', 0.2]]);

  // Each statement scans the table as a plain read of the range does.
  const plain = { sql: 'SELECT count(*) FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz', params: (all.reads[0].params ?? []).slice(0, 2) };
  const reference = { ...plain, ...(await explained(plain)) };
  const whole = await Promise.all(all.reads.map(explained));
  for (const plan of whole) expect(plan.scans, plan.lines.join('\n')).toBe(reference.scans);
  expect(whole[0].files, whole[0].lines.join('\n')).toBe(2);
  expect(whole[0].rows).toBe(10);

  // One deployment's Overview reads only its own file in every statement; the other is pruned.
  const filtered = await overviewOf('backup');
  expect(filtered.reads).toHaveLength(7);
  expect(filtered.tiles?.requests).toBe(3);
  const backup = await Promise.all(filtered.reads.map(explained));
  expect(backup[0].files, backup[0].lines.join('\n')).toBe(1);
  // A read that also needs a recorded cost opens at most that file.
  for (const plan of backup) expect(plan.files, plan.lines.join('\n')).toBeLessThanOrEqual(1);
  // The same filter on the nested model field has no file statistics or Bloom filter to prune by.
  const nested = await explained({ sql: `${reference.sql} AND requested_model['deployment'] = $3`, params: [...(reference.params ?? []), 'backup'] });
  expect(nested.files, nested.lines.join('\n')).toBe(2);
  if (process.env.WYRD_QUERY_DIAGNOSTICS) writeFileSync(process.env.WYRD_QUERY_DIAGNOSTICS, JSON.stringify({ reference, whole, backup, nested }, null, 2));
});

/**
 * Verify's range read prunes retained input files by time: with two batches
 * of executions each flushed to its own files, a range ending before the
 * second batch never opens that batch's input file, and reads only the first
 * batch's rows.
 */
reviewing('the Verify range read prunes retained execution input files by time', async ({ server }) => {
  const cards = await Cards.connect();
  const { root } = await cards.declareFromPath(fixture('cards/observe_a_run/configured-service.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-pruning-'));
  await cards.pull(root, bundle);
  const { key } = await runtimeAccount({ kind: 'Service', name: 'configured-service' });
  /** One direct and one queued execution, retained in their own files. */
  const batch = async () => {
    const state = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
    const run = state.run();
    const direct = await run.observe.verify('service-check', 'yes');
    const submitted = await run.forCard('agent').observe.submit('agent-check', 'yes');
    if (submitted.kind !== 'queued') throw new Error('Run evidence queues an execution');
    await submitted.execution.wait({ timeoutMs: 60_000 });
    await state.shutdown();
    server.flushBifrost();
    return [direct.execution_id, submitted.execution.id].sort();
  };
  const from = new Date(Date.now() - 60_000).toISOString();
  const first = await batch();
  await new Promise((settle) => setTimeout(settle, 1_500));
  const between = new Date().toISOString();
  await new Promise((settle) => setTimeout(settle, 1_500));
  await batch();

  const executor = nodeExecutor(WyrdClient.connect());
  /** The list statement Verify issues over the range from `from` to `to`, its rows' IDs, and the files its execution input scan opened. */
  const listed = async (to: string) => {
    const reads: WireRequest[] = [];
    const loaded = await loadRecordTable({ signal: 'executions' }, { executor: { run: (requests, signal) => (reads.push(...requests), executor.run(requests, signal)) }, range: { from, to } });
    const [read] = reads;
    if (read.op !== 'bifrost.query' || loaded.result.state !== 'populated') throw new Error(JSON.stringify(loaded.result));
    const [plan] = await executor.run([{ ...read, sql: `EXPLAIN ANALYZE ${read.sql}` }]);
    if (!plan.ok) throw new Error(JSON.stringify(plan.problem));
    const { lines } = scanWork(plan.value.rows.map((row) => String(row[1])).join('\n'));
    // Of the three execution tables, only the input records carry `recorded_at`.
    const inputs = lines.find((line) => /projection=\[[^\]]*\brecorded_at\b/.test(line));
    const { columns, rows } = loaded.result.data.rows;
    const at = columns.findIndex((column) => column.name === 'execution_id');
    const ids = rows.map((row) => String(row[at])).sort();
    return { ids, files: scanWork(inputs ?? '').files, plan: lines.join('\n') };
  };
  const whole = await listed(new Date(Date.now() + 60_000).toISOString());
  const early = await listed(between);
  expect(whole.ids).toHaveLength(4);
  expect(whole.files, whole.plan).toBe(2);
  expect(early.ids).toEqual(first);
  expect(early.files, early.plan).toBe(1);
});

/**
 * The Overview's ten reads scan only the published files their range and
 * selection can match: with two batches of spans and logs, each flushed to
 * its own files hours apart and from different Services, a range ending
 * before the second batch and a selection of the second Service each open one
 * file per table, while the selectors, which list the whole range's choices
 * whatever the selection, open both under a Service selection. The Traces,
 * Spans and Logs boards' reads prune the same way, and the exact trace, span
 * and log inspectors open one file by identity whatever the range.
 */
test('the Overview, Traces, Spans and Logs reads prune span and log files by time and by Service, and inspectors by identity', async ({ server }) => {
  const key = server.bootstrapServiceInTenant(server.seedTenant('ui-overview-pruning'), ['admin'], 'ui-overview-pruning-admin');
  /** One root span, one child server span and one ERROR log of `service` at `at`, flushed to their own files. */
  const batch = async (service: string, environment: string, at: string, n: number) => {
    const resource = { attributes: [{ key: 'service.name', value: { stringValue: service } }, { key: 'deployment.environment', value: { stringValue: environment } }] };
    const span = (id: string, parent?: string) => ({ traceId: `c${String(n).padStart(31, '0')}`, spanId: id, ...(parent ? { parentSpanId: parent } : {}), name: 'GET /', kind: 2, startTimeUnixNano: nanos(at), endTimeUnixNano: nanos(at, 20_000_000n), status: { code: 2, message: 'failed' } });
    await exportOtlp(server, key, '/v1/traces', { resourceSpans: [{ resource, scopeSpans: [{ scope: { name: 'wyrd-ui-pruning' }, spans: [span(`a${String(n).padStart(15, '0')}`), span(`b${String(n).padStart(15, '0')}`, `a${String(n).padStart(15, '0')}`)] }] }] });
    await exportOtlp(server, key, '/v1/logs', { resourceLogs: [{ resource, scopeLogs: [{ scope: { name: 'wyrd-ui-pruning' }, logRecords: [{ timeUnixNano: nanos(at), observedTimeUnixNano: nanos(at), severityNumber: 17, severityText: 'ERROR', body: { stringValue: 'failed' } }] }] }] });
    server.flushBifrost();
  };
  await batch('alpha', 'production', '2026-10-20T01:00:00Z', 1);
  await batch('beta', 'staging', '2026-10-20T04:00:00Z', 2);

  const executor = nodeExecutor(WyrdClient.connect({ credential: key }));
  const names = ['requests', 'errorRate', 'latency', 'totals', 'logTotals', 'services', 'serviceCount', 'failures', 'serviceChoices', 'environmentChoices'] as const;
  /** Each Overview read of `input` over `range`: the files its scan opened and the rows it answered. */
  const scanned = async (input: { service?: string }, range: { from: string; to: string }) => {
    const plans = overviewQueries(input, range, overviewBucket(range));
    const reads = { ...plans.charts, ...plans };
    return Object.fromEntries(
      await Promise.all(
        names.map(async (name) => {
          const read = reads[name];
          const [answer, plan] = await executor.run([
            { op: 'bifrost.query', sql: read.sql, params: read.params },
            { op: 'bifrost.query', sql: `EXPLAIN ANALYZE ${read.sql}`, params: read.params }
          ]);
          if (!answer.ok || !plan.ok) throw new Error(`${name}: ${JSON.stringify(answer.ok ? plan : answer)}`);
          const work = scanWork(plan.value.rows.map((row) => String(row[1])).join('\n'));
          return [name, { scans: work.scans, files: work.files, rows: answer.value.rows.length, plan: work.lines.join('\n') }] as const;
        })
      )
    );
  };
  const files = (scans: Awaited<ReturnType<typeof scanned>>) => Object.fromEntries(names.map((name) => [name, scans[name].files]));
  const everywhere = (count: number) => Object.fromEntries(names.map((name) => [name, count]));
  await vi.waitFor(async () => expect((await scanned({}, OVERVIEW_RANGE)).totals.rows).toBe(1), { timeout: 30_000 });
  // The whole range opens both batches' files; each read is one scan of its table, however many rows it groups.
  const whole = await scanned({}, OVERVIEW_RANGE);
  expect(files(whole), JSON.stringify(whole)).toEqual(everywhere(2));
  expect(Object.values(whole).every((read) => read.scans === 1)).toBe(true);
  // A range ending before the second batch never opens its files.
  const early = await scanned({}, { from: OVERVIEW_RANGE.from, to: '2026-10-20T02:00:00.000Z' });
  expect(files(early), JSON.stringify(early)).toEqual(everywhere(1));
  // Selecting beta prunes alpha's files from every selected read; the selectors keep reading the whole range's choices.
  const beta = await scanned({ service: 'beta' }, OVERVIEW_RANGE);
  expect(files(beta), JSON.stringify(beta)).toEqual({ ...everywhere(1), serviceChoices: 2, environmentChoices: 2 });
  expect([beta.services.rows, beta.serviceCount.rows, beta.serviceChoices.rows]).toEqual([1, 1, 2]);
  if (process.env.WYRD_QUERY_DIAGNOSTICS) writeFileSync(process.env.WYRD_QUERY_DIAGNOSTICS, JSON.stringify({ whole, early, beta }, null, 2));

  // Traces, Spans and Logs: the files each read opens, as the board's loaders issue it.
  type Context = Parameters<typeof loadRecordTable>[1];
  const opened = async (loads: Record<string, (context: Context) => Promise<unknown>>, range: { from: string; to: string }) => {
    const files: Record<string, number[]> = {};
    for (const [name, load] of Object.entries(loads)) {
      const issued: WireRequest[] = [];
      await load({ executor: { run: (requests, signal) => (issued.push(...requests), executor.run(requests, signal)) }, range });
      files[name] = [];
      for (const read of issued) {
        if (read.op !== 'bifrost.query') continue;
        const [plan] = await executor.run([{ ...read, sql: `EXPLAIN ANALYZE ${read.sql}` }]);
        if (!plan.ok) throw new Error(`${name}: ${JSON.stringify(plan.problem)}`);
        files[name].push(scanWork(plan.value.rows.map((row) => String(row[1])).join('\n')).files);
      }
    }
    return files;
  };
  const boards = (where: Filter[], range: { from: string; to: string }) =>
    opened(
      {
        traces: (context) => loadRecordTable({ signal: 'traces', where }, context),
        overview: (context) => loadTraceOverview({ where }, context),
        traceFacet: (context) => loadFacetRail({ signal: 'traces', facets: ['service_name'], where }, context),
        spans: (context) => loadRecordTable({ signal: 'spans', where }, context),
        logs: (context) => loadRecordTable({ signal: 'logs', where }, context),
        timeline: (context) => loadLogTimeline({ where }, context),
        logFacet: (context) => loadFacetRail({ signal: 'logs', facets: ['severity_text'], where }, context)
      },
      range
    );
  const betaLog = await loadRecordTable({ signal: 'logs', where: [{ column: 'service_name', value: 'beta' }] }, { executor, range: OVERVIEW_RANGE });
  if (betaLog.result.state !== 'populated') throw new Error(JSON.stringify(betaLog.result));
  const { columns, rows } = betaLog.result.data.rows;
  const cell = (name: string) => String(rows[0][columns.findIndex((column) => column.name === name)]);
  const log = { time_unix_nano: cell('time_unix_nano'), wyrd_row_id: cell('wyrd_row_id') };
  const trace = `c${'0'.repeat(30)}2`;
  const inspectors = await opened(
    {
      waterfall: (context) => loadTraceWaterfall({ traceId: trace }, context),
      span: (context) => loadRecordDetail({ traceId: trace, spanId: `b${'0'.repeat(14)}2` }, context),
      log: (context) => loadRecordDetail({ log }, context)
    },
    OVERVIEW_RANGE
  );
  const each = (files: number, roots = files) => ({ traces: [roots, files], overview: [files, files, roots, files, roots], traceFacet: [files], spans: [files], logs: [files], timeline: [files], logFacet: [files] });
  // The whole range opens both batches' files for every read; a range ending before the second batch opens one.
  expect(await boards([], OVERVIEW_RANGE)).toEqual(each(2));
  expect(await boards([], { from: OVERVIEW_RANGE.from, to: '2026-10-20T02:00:00.000Z' })).toEqual(each(1));
  // Selecting beta prunes alpha's files from every read of matching spans or logs. A root read finds the roots of
  // traces with any beta span, so its root scan keeps both time-matching files and its membership scan opens one.
  expect(await boards([{ column: 'service_name', value: 'beta' }], OVERVIEW_RANGE)).toEqual(each(1, 3));
  // Each exact inspector reads one file by its identity over the whole range: no discovery window, no Service.
  expect(inspectors).toEqual({ waterfall: [1], span: [1], log: [1] });
});

/**
 * Each Metrics statement scans only the published point and series files its
 * range and selection can match: with two Services' counters, gauges and
 * delta histograms flushed to their own files hours apart, a range ending
 * before the second batch and a selection of the second Service each open one
 * file per scan, whichever calculation, view or grouping reads them.
 */
test('Metrics reads prune point and series files by time and by Service for every calculation and view', async ({ server }) => {
  const key = server.bootstrapServiceInTenant(server.seedTenant('ui-metrics-pruning'), ['admin'], 'ui-metrics-pruning-admin');
  /** A counter sampled every 15 seconds for two minutes, a gauge and a delta histogram of `service` from `at`, flushed to their own files. */
  const batch = async (service: string, at: string) => {
    const start = Date.parse(at);
    const instant = (step: number) => nanos(new Date(start + step * 15_000).toISOString());
    const steps = Array.from({ length: 9 }, (_, step) => step);
    const metrics = [
      { name: 'prune.requests', unit: '1', sum: { aggregationTemporality: 2, isMonotonic: true, dataPoints: steps.map((step) => ({ startTimeUnixNano: nanos(at), timeUnixNano: instant(step), asInt: String(step * 30) })) } },
      { name: 'prune.queue', unit: '1', gauge: { dataPoints: steps.map((step) => ({ timeUnixNano: instant(step), asInt: String(step) })) } },
      { name: 'prune.latency', unit: 's', histogram: { aggregationTemporality: 1, dataPoints: steps.map((step) => ({ startTimeUnixNano: instant(step - 1), timeUnixNano: instant(step), count: '3', sum: 3, bucketCounts: ['1', '1', '1'], explicitBounds: [1, 2] })) } }
    ];
    await exportOtlp(server, key, '/v1/metrics', { resourceMetrics: [{ resource: { attributes: [{ key: 'service.name', value: { stringValue: service } }] }, scopeMetrics: [{ scope: { name: 'wyrd-ui-pruning' }, metrics }] }] });
    server.flushBifrost();
  };
  await batch('alpha', '2026-10-20T01:00:00Z');
  await batch('beta', '2026-10-20T04:00:00Z');

  const executor = nodeExecutor(WyrdClient.connect({ credential: key }));
  type Context = Parameters<typeof loadRecordTable>[1];
  /** The files each statement a load issues opens, in issue order. */
  const opened = async (loads: Record<string, (context: Context) => Promise<unknown>>, range: { from: string; to: string }) => {
    const files: Record<string, number[]> = {};
    for (const [name, load] of Object.entries(loads)) {
      const issued: WireRequest[] = [];
      await load({ executor: { run: (requests, signal) => (issued.push(...requests), executor.run(requests, signal)) }, range });
      files[name] = [];
      for (const read of issued) {
        if (read.op !== 'bifrost.query') continue;
        const [plan] = await executor.run([{ ...read, sql: `EXPLAIN ANALYZE ${read.sql}` }]);
        if (!plan.ok) throw new Error(`${name}: ${JSON.stringify(plan.problem)}`);
        files[name].push(scanWork(plan.value.rows.map((row) => String(row[1])).join('\n')).files);
      }
    }
    return files;
  };
  const COUNTER = { metric: 'prune.requests', type: 'sum', unit: '1', temporality: 2, monotonic: true } as const;
  const HISTOGRAM = { metric: 'prune.latency', type: 'histogram', unit: 's', temporality: 1 } as const;
  const reads = (where: Filter[], range: { from: string; to: string }) =>
    opened(
      {
        counter: (context) => loadMetric({ ...COUNTER, where }, context),
        grouped: (context) => loadMetric({ ...COUNTER, where, by: ['service_name'] }, context),
        apart: (context) => loadMetric({ ...COUNTER, where, apart: true }, context),
        gauge: (context) => loadMetric({ metric: 'prune.queue', type: 'gauge', unit: '1', where }, context),
        percentiles: (context) => loadMetric({ ...HISTOGRAM, where }, context),
        rate: (context) => loadMetric({ ...HISTOGRAM, where, view: 'rate' }, context),
        distribution: (context) => loadMetric({ ...HISTOGRAM, where, view: 'distribution' }, context),
        points: (context) => loadRecordTable({ signal: 'metrics', where }, context)
      },
      range
    );
  await vi.waitFor(async () => expect((await loadRecordTable({ signal: 'metrics' }, { executor, range: OVERVIEW_RANGE })).result).toMatchObject({ data: { rows: { rows: expect.arrayContaining([expect.anything()]) } } }), { timeout: 30_000 });
  // Each statement's scans open both batches' files over the whole range, one batch's before the second, and one Service's under its selection.
  const whole = await reads([], OVERVIEW_RANGE);
  const early = await reads([], { from: OVERVIEW_RANGE.from, to: '2026-10-20T02:00:00.000Z' });
  const beta = await reads([{ column: 'service_name', value: 'beta' }], OVERVIEW_RANGE);
  if (process.env.WYRD_QUERY_DIAGNOSTICS) writeFileSync(process.env.WYRD_QUERY_DIAGNOSTICS, JSON.stringify({ whole, early, beta }, null, 2));
  // Every statement of every load, whatever it reads, opens exactly the files its range and selection can match.
  const opens = (scans: Record<string, number[]>) => [...new Set(Object.values(scans).flat())];
  expect(opens(whole), JSON.stringify(whole)).toEqual([2]);
  expect(opens(early), JSON.stringify(early)).toEqual([1]);
  expect(opens(beta), JSON.stringify(beta)).toEqual([1]);
});

routed('an administrator reads Gateway calls, prices a model, saves limits and budgets, and follows its key to Secrets and back', async ({ server }) => {
  vi.stubEnv('WYRD_TEST_GATEWAY_PROVIDER_KEY', 'sk-ui-upstream');
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'gateway_ui_admin');
  const readerKey = server.bootstrapService([], 'gateway_ui_reader');
  const api = await tenantApi(server.baseUrl, adminKey);
  for (const [path, body] of [
    ['/admin/gateway/provider-credentials/openai-key', { name: 'openai-key', provider: 'openai', source: { environment: { binding: 'test-provider-key' } } }],
    ['/admin/gateway/provider-deployments/openai', { name: 'openai', adapter: 'openai', auth: { bearer: { credential: 'openai-key' } }, capabilities: ['chat_completions'], models: ['gpt-4o'] }],
    ['/admin/gateway/capture-policy', { mode: 'metadata', payload_fields: [] }]
  ] as const) {
    const put = await api('PUT', path, body);
    expect(put.status, `${path} ${JSON.stringify(put.body)}`).toBeLessThan(300);
  }
  const token = await WyrdClient.connect({ serverUrl: server.baseUrl, credential: adminKey }).accessToken();
  /** One Chat Completions call to `openai/gpt-4o` through the Gateway, as an OpenAI client sends it. */
  const ask = async (status = 200, bound: Record<string, number> = {}) => {
    const answer = await fetch(`${server.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'openai/gpt-4o', messages: [{ role: 'user', content: 'hi' }], ...bound })
    });
    expect(answer.status, await answer.clone().text()).toBe(status);
  };
  const status = async () => (await api('GET', '/admin/gateway/status')).body as CardTypes.GatewayStatusView;
  const at = (iso: string | null | undefined) => (iso ? fmtWhen(Date.parse(iso)) : 'never on this server');
  const governance = async () => (await api('GET', '/admin/gateway/governance-policy')).body as CardTypes.GatewayGovernancePolicy;
  await ask();
  await ask();
  server.flushBifrost();

  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const gateway = `${bff.url}/t/${tenant}/settings/gateway`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    const stats = page.getByTestId('gateway-stats');
    const usage = page.getByRole('region', { name: 'Usage by deployment and model' }).locator('tr[data-model="gpt-4o"]');

    // No catalog answers, so the two calls are counted and their tokens summed, and their cost stays unknown.
    await page.goto(`${gateway}?range=24h`);
    await expect.poll(() => stats.textContent()).toContain('2Requests');
    expect(await page.getByTestId('unpriced').textContent()).toContain('2Unpriced calls');
    expect(await stats.textContent()).not.toContain('Known cost');
    await expect.poll(() => usage.textContent()).toContain('200k100k');
    // Duration is every terminal call's, start to completion.
    expect(await page.getByRole('region', { name: 'Latency' }).textContent()).toContain('call start to completion');
    expect(await usage.getByTestId('cost').textContent()).toContain('Unknown');
    await captureGateway(page, `${gateway}?range=24h`, 'overview-unpriced');

    // The deployment's key opens in Secrets, which links back to the deployment.
    await page.goto(`${gateway}?tab=deployments`);
    const deployment = page.getByRole('region', { name: 'Deployments' }).getByRole('row').filter({ hasText: 'openai-key' });
    expect(await deployment.textContent()).toContain('Admitting calls');
    await deployment.getByRole('link', { name: 'openai-key' }).click();
    await page.waitForURL(`${bff.url}/t/${tenant}/settings/secrets?key=openai-key`);
    const key = page.locator('tr[data-secret="openai-key"]');
    expect(await key.getAttribute('class')).toContain('selected');
    await key.getByRole('link', { name: 'Gateway: openai' }).click();
    await page.waitForURL(`${gateway}?tab=deployments&d=openai`);
    expect(await page.getByTestId('deployment-detail').textContent()).toContain('openai-key');
    await captureGateway(page, `${gateway}?tab=deployments&d=openai`, 'deployments');

    // A negotiated price makes new calls known cost; the two earlier calls stay unpriced.
    await page.goto(`${gateway}?tab=pricing&model=${encodeURIComponent('openai/gpt-4o')}`);
    const priced = page.getByRole('region', { name: 'Prices in force' }).locator('tr[data-model="openai/gpt-4o"]');
    expect(await priced.textContent()).toContain('No price: calls unpriced');
    // A save applies its own answer in place: no page or layout data is reloaded after it.
    const reloads: string[] = [];
    page.on('request', (request) => {
      if (request.url().includes('__data.json')) reloads.push(request.url());
    });
    await page.getByTestId('override-start').click();
    await page.getByLabel('Input, per million tokens', { exact: true }).fill('2.50');
    await page.getByLabel('Output, per million tokens', { exact: true }).fill('10');
    await page.getByTestId('override-form').getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => priced.textContent()).toContain('Tenant override');
    expect(await priced.getByTestId('price-input').textContent()).toBe('$2.50');
    expect(reloads).toEqual([]);
    expect((await governance()).pricing).toMatchObject([{ model: { deployment: 'openai', model: 'gpt-4o' }, currency: 'USD', active: true }]);
    await captureGateway(page, `${gateway}?tab=pricing&model=${encodeURIComponent('openai/gpt-4o')}`, 'pricing');
    await ask();
    server.flushBifrost();
    await page.goto(`${gateway}?range=24h`);
    await expect.poll(() => stats.textContent()).toContain('3Requests');
    await expect.poll(() => stats.textContent()).toContain('$0.75Known cost, USD');
    expect(await page.getByTestId('unpriced').textContent()).toContain('2Unpriced calls');
    await expect.poll(() => usage.getByTestId('cost').textContent()).toContain('+ unknown');
    // p95 is approximate, so it lies within the three calls' recorded durations, shown in seconds.
    const Latency = z.object({ latency_s: z.coerce.number() });
    const rows = await Bifrost.connect({ client: WyrdClient.connect({ serverUrl: server.baseUrl, credential: adminKey }) });
    const latencies = (await rows.sql("SELECT date_part('epoch', terminal_at) - date_part('epoch', started_at) AS latency_s FROM bifrost.gateway.calls", [], Latency)).map((row) => row.latency_s).sort((a, b) => a - b);
    expect(latencies).toHaveLength(3);
    const p95 = (await usage.getByTestId('p95').textContent())!;
    const seconds = p95.endsWith(' ms') ? Number(p95.slice(0, -3).replace(/,/g, '')) / 1000 : Number(p95.slice(0, -2));
    // Display rounding is at most 0.05 s.
    expect(seconds).toBeGreaterThanOrEqual(latencies[0] - 0.05);
    expect(seconds).toBeLessThanOrEqual(latencies[2] + 0.05);
    // Recording health is this server's own, as status reports it: three rows staged, none lost.
    const recording = (await status()).recording;
    expect(recording).toMatchObject({ staged: 3, dropped: 0 });
    expect(await page.getByTestId('recording').textContent()).toContain('This server only');
    expect(await page.getByTestId('recording-staged').textContent()).toBe(`3 · last ${at(recording.last_staged_at)}`);
    expect(await page.getByTestId('recording-dropped').textContent()).toBe('0 · last never on this server');
    await captureGateway(page, `${gateway}?range=24h`, 'overview');

    // Limits and budgets each save on their own and keep the other sections as stored.
    await page.goto(`${gateway}?tab=controls`);
    const limits = page.getByTestId('limits');
    await limits.getByRole('button', { name: 'Add limit' }).click();
    await limits.getByLabel('Requests per minute').fill('100');
    await page.getByTestId('save-limits').click();
    await expect.poll(() => page.getByTestId('status-limits').textContent()).toContain('Saved at');
    expect((await governance()).limits).toEqual([{ subject: 'tenant', target: 'all', requests_per_minute: 100, tokens_per_minute: null, concurrent_calls: null }]);
    const budgets = page.getByTestId('budgets');
    await budgets.getByRole('button', { name: 'Add budget' }).click();
    await budgets.getByLabel('Amount in USD').fill('50');
    await page.getByTestId('save-budgets').click();
    await expect.poll(() => page.getByTestId('status-budgets').textContent()).toContain('Saved at');
    expect(await page.getByTestId('status-limits').textContent()).toContain('No changes.');
    expect(reloads).toEqual([]);
    const stored = await governance();
    expect(stored.budgets).toEqual([{ subject: 'tenant', target: 'all', period: 'calendar_month_utc', amount: '50', currency: 'USD', on_exhaustion: 'allow_and_report' }]);
    expect(stored.limits).toHaveLength(1);
    expect(stored.pricing).toHaveLength(1);
    // A bounded, priced call is charged to the budget; the row shows enforcement's facts, which an unsaved edit leaves alone.
    await ask(200, { max_completion_tokens: 16 });
    await page.reload();
    expect(await page.getByTestId('unpriced-month').textContent()).toContain('2 calls this month had no usable price.');
    const quota = (await status()).quotas.find((q) => typeof q.scope !== 'string' && 'budget' in q.scope)!;
    expect(quota).toMatchObject({ limit: '50', currency: 'USD', refusal_code: null, approximate: true });
    expect(Number(quota.consumed)).toBeGreaterThan(0);
    const facts = `Limit ${fmtMoney('50', 'USD')}, ${fmtMoney(quota.remaining!, 'USD')} left · resets ${fmtWhen(Date.parse(quota.resets_at!))}, then reported, not refused · approximate across servers, refreshed ${fmtClock(Date.parse(quota.refreshed_at!))} UTC`;
    const shown = async () => [(await budgets.getByTestId('spent').textContent())!.trim(), (await budgets.getByTestId('budget-enforcement').textContent())!.replace(/\s+/g, ' ').trim()];
    expect(await shown()).toEqual([fmtMoney(quota.consumed!, 'USD'), facts]);
    await budgets.getByLabel('Amount in USD').fill('75');
    expect(await page.getByTestId('status-budgets').textContent()).toContain('Unsaved changes.');
    expect(await shown()).toEqual([fmtMoney(quota.consumed!, 'USD'), facts]);
    // Saving the new amount shows enforcement's facts for it, from the save's answer, never the replaced limit's.
    reloads.length = 0;
    await page.getByTestId('save-budgets').click();
    await expect.poll(() => page.getByTestId('status-budgets').textContent()).toContain('Saved at');
    const raised = (await status()).quotas.find((q) => typeof q.scope !== 'string' && 'budget' in q.scope)!;
    expect(raised).toMatchObject({ limit: '75', consumed: quota.consumed });
    const [spent, current] = await shown();
    expect(spent).toBe(fmtMoney(quota.consumed!, 'USD'));
    expect(current).toContain(`Limit ${fmtMoney('75', 'USD')}, ${fmtMoney(raised.remaining!, 'USD')} left`);
    expect(current).not.toContain(fmtMoney('50', 'USD'));
    expect(reloads).toEqual([]);
    await page.reload();
    await captureGateway(page, `${gateway}?tab=controls`, 'controls');

    // Five failed calls cool the deployment on this server; its active key is not blamed.
    providerDown = true;
    try {
      for (let i = 0; i < 5; i++) await ask(503, { max_completion_tokens: 16 });
    } finally {
      providerDown = false;
    }
    expect((await status()).deployments).toEqual([expect.objectContaining({ deployment: 'openai', cooling_down: true })]);
    await page.goto(`${gateway}?tab=deployments&d=openai`);
    expect(await deployment.textContent()).toContain('Cooling down');
    const cooling = await page.getByTestId('deployment-state').textContent();
    expect(cooling).toContain('Until the cooldown ends this server tries its other candidates first and calls it only when none answers');
    expect(cooling).not.toContain('active key');

    // Removing the price keeps its version, inactive, so the recorded call keeps its provenance.
    await page.goto(`${gateway}?tab=pricing&model=${encodeURIComponent('openai/gpt-4o')}`);
    reloads.length = 0;
    await page.getByRole('button', { name: 'Remove override' }).click();
    await expect.poll(() => priced.textContent()).toContain('No price: calls unpriced');
    expect(reloads).toEqual([]);
    expect((await governance()).pricing).toMatchObject([{ active: false }]);

    // Someone without Gateway access sees the refusal, and their direct post changes nothing.
    const reader = await signIn(browser, bff.url, tenant, readerKey);
    await reader.goto(`${gateway}?tab=controls`);
    expect(await reader.locator('main').textContent()).toContain("You can't manage the llm gateway in this workspace");
    const before = await governance();
    const refused = await reader.request.post(`${gateway}?/limits`, {
      headers: { origin: bff.url, accept: 'text/html' },
      form: { limits: JSON.stringify([]) }
    });
    expect(refused.status()).toBeGreaterThanOrEqual(400);
    expect(refused.status()).toBeLessThan(500);
    expect(await governance()).toEqual(before);
  } finally {
    await browser.close();
    bff.stop();
  }
});

/**
 * With more than one page of deployments, called models and principals, an
 * administrator pages the Overview's model table, which reloads that table
 * alone, pages each select once, filters the Overview to the last deployment,
 * which starts the table over, and saves a limit for the last principal on
 * it; each More is one bounded read and nothing reloads the page.
 */
routed('an administrator picks a deployment and a principal beyond the first page of choices', async ({ server }) => {
  vi.stubEnv('WYRD_TEST_GATEWAY_PROVIDER_KEY', 'sk-ui-upstream');
  const tenant = server.tenantSlug;
  const adminKey = server.bootstrapService(['admin'], 'gateway_pages_admin');
  const api = await tenantApi(server.baseUrl, adminKey);
  const must = async (method: string, path: string, body?: unknown) => {
    const answer = await api(method, path, body);
    expect(answer.status, `${path} ${JSON.stringify(answer.body)}`).toBeLessThan(300);
    return answer.body;
  };
  await must('PUT', '/admin/gateway/provider-credentials/openai-key', { name: 'openai-key', provider: 'openai', source: { environment: { binding: 'test-provider-key' } } });
  const names = Array.from({ length: 201 }, (_, i) => `d-${String(i).padStart(3, '0')}`);
  for (const name of names)
    await must('PUT', `/admin/gateway/provider-deployments/${name}`, { name, adapter: 'openai', auth: { bearer: { credential: 'openai-key' } }, capabilities: ['chat_completions'], models: ['m'] });
  for (let i = 0; i < 201; i++) server.bootstrapService([], `gw-choice-${String(i).padStart(3, '0')}`);
  await must('PUT', '/admin/gateway/capture-policy', { mode: 'metadata', payload_fields: [] });
  const token = await WyrdClient.connect({ serverUrl: server.baseUrl, credential: adminKey }).accessToken();
  const ask = async (deployment: string) => {
    const answer = await fetch(`${server.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ model: `${deployment}/m`, messages: [{ role: 'user', content: 'hi' }] })
    });
    expect(answer.status, await answer.clone().text()).toBe(200);
  };
  // 52 called deployment models: one more than a table page of 50 plus one.
  for (const deployment of [...names.slice(0, 51), 'd-200', 'd-200']) await ask(deployment);
  server.flushBifrost();

  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const gateway = `${bff.url}/t/${tenant}/settings/gateway`;
    const page = await signIn(browser, bff.url, tenant, adminKey);
    const reloads: string[] = [];
    const more: string[] = [];
    page.on('request', (request) => {
      if (request.url().includes('__data.json')) reloads.push(request.url());
      if (request.method() === 'POST' && request.url().includes('?/more')) more.push(request.url());
    });

    // Overview offers the first 200 names; one More appends the rest, and choosing the last filters its calls.
    await page.goto(`${gateway}?range=24h`);
    const select = page.locator('#gw-deployment');
    expect(await select.locator('option').count()).toBe(201);
    const stats = page.getByTestId('gateway-stats');
    await expect.poll(() => stats.textContent()).toContain('53Requests');

    // The model table shows 50 of 52 models; its next page reloads only the page's own data, never the range panels.
    const models = page.getByRole('region', { name: 'Usage by deployment and model' }).locator('tbody tr');
    await expect.poll(() => models.count()).toBe(50);
    expect(await models.first().textContent()).toContain('d-000');
    expect(await page.getByTestId('models-previous').count()).toBe(0);
    await page.getByTestId('models-next').click();
    await page.waitForURL(/after=/);
    await expect.poll(() => models.count()).toBe(2);
    expect(await models.allTextContents()).toEqual([expect.stringContaining('d-050'), expect.stringContaining('d-200')]);
    // Only the last loader, the page's, was invalidated: layouts and their range panels were not rerun.
    expect(reloads.map((url) => new URL(url).searchParams.get('x-sveltekit-invalidated'))).toEqual([expect.stringMatching(/^0+1$/)]);
    expect(await stats.textContent()).toContain('53Requests');
    expect(await page.getByTestId('models-next').count()).toBe(0);
    await page.getByTestId('models-previous').click();
    await page.waitForURL(/before=/);
    await expect.poll(() => models.count()).toBe(50);
    expect(await models.first().textContent()).toContain('d-000');
    expect(await page.getByTestId('models-previous').count()).toBe(0);
    await page.getByTestId('models-next').click();
    await page.waitForURL(/after=/);
    // Every page of the table keeps the window the panels read, frozen in the URL.
    const frozen = Number(new URL(page.url()).searchParams.get('at'));
    expect(frozen).toBeGreaterThan(0);
    // Choosing the shown range again from a later page resolves the window anew: the panels count a call made since,
    // and the table starts over on its first page.
    await ask('d-000');
    server.flushBifrost();
    await page.getByRole('navigation', { name: 'Range' }).getByRole('link', { name: '24 hours' }).click();
    await page.waitForURL((url) => Number(url.searchParams.get('at')) > frozen && !url.searchParams.has('after'));
    await expect.poll(() => stats.textContent()).toContain('54Requests');
    await expect.poll(() => models.count()).toBe(50);
    expect(await page.getByTestId('models-previous').count()).toBe(0);
    await page.getByTestId('models-next').click();
    await page.waitForURL(/after=/);
    reloads.length = 0;

    await page.getByTestId('more-overview').click();
    await expect.poll(() => select.locator('option').count()).toBe(202);
    expect(more).toHaveLength(1);
    expect(reloads).toEqual([]);
    await select.selectOption('d-200');
    await page.waitForURL(/deployment=d-200/);
    await expect.poll(() => stats.textContent()).toContain('2Requests');
    expect(await select.inputValue()).toBe('d-200');
    // A new deployment is a new population, so the model table starts over.
    expect(new URL(page.url()).searchParams.has('after')).toBe(false);
    await expect.poll(() => models.allTextContents()).toEqual([expect.stringContaining('d-200')]);

    // Controls pages its callers and targets the same way, and saves a limit for the last of each.
    await page.goto(`${gateway}?tab=controls`);
    reloads.length = 0;
    more.length = 0;
    const limits = page.getByTestId('limits');
    // Each More reads one page after the last choice shown, until the owner reports no next page.
    const caller = limits.getByLabel('Caller');
    await limits.getByRole('button', { name: 'Add limit' }).click();
    let clicks = 0;
    while (await page.getByTestId('more-principals').count()) {
      const shown = await caller.locator('option').count();
      await page.getByTestId('more-principals').click();
      clicks++;
      await expect.poll(async () => (await page.getByTestId('more-principals').count()) === 0 || (await caller.locator('option').count()) > shown).toBe(true);
      expect(more).toHaveLength(clicks);
    }
    expect(clicks).toBeGreaterThan(0);
    await page.getByTestId('more-controls').click();
    await expect.poll(() => page.getByTestId('more-controls').count()).toBe(0);
    expect(more).toHaveLength(clicks + 1);
    await caller.selectOption({ label: 'gw-choice-200' });
    await limits.getByLabel('Applies to').selectOption({ label: 'd-200, every model' });
    await limits.getByLabel('Requests per minute').fill('5');
    await page.getByTestId('save-limits').click();
    await expect.poll(() => page.getByTestId('status-limits').textContent()).toContain('Saved at');
    expect(reloads).toEqual([]);
    const [limit] = ((await must('GET', '/admin/gateway/governance-policy')) as CardTypes.GatewayGovernancePolicy).limits;
    expect(limit).toMatchObject({ target: { deployment: { deployment: 'd-200' } }, requests_per_minute: 5 });
    const subject = (limit.subject as { principal: { principal_id: string } }).principal.principal_id;
    expect(((await must('GET', `/principals/choices?ids=${subject}`)) as CardTypes.PrincipalChoicePage).choices).toEqual([{ principal_id: subject, label: 'gw-choice-200' }]);
  } finally {
    await browser.close();
    bff.stop();
  }
});

test('the Query workbench browses the schema, runs one profiled query per Run, and reopens its profile', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const opened = `${ui.base}/t/${TENANT}/query?from=${RANGE.from}&to=${RANGE.to}`;
  const runs: string[] = [];
  page.on('request', (request) => request.method() === 'POST' && request.url().includes('/query?/run') && runs.push(request.url()));

  // The schema lists every visible namespace; the table the example reads is open and marked, its own fields apart from the envelope.
  await page.goto(opened);
  const tree = page.getByRole('tree', { name: 'bifrost tables' });
  await expect.poll(() => tree.getByRole('treeitem', { name: /spans/ }).getAttribute('aria-selected')).toBe('true');
  await expect.poll(() => tree.textContent()).toMatch(/Fields · \d+/);
  // The envelope is the server's grouping: all eight managed columns, never among the table's own fields.
  const envelope = await tree.textContent();
  expect(envelope).toMatch(/Wyrd envelope · 8\s*workload_card_uidUtf8subject_card_uidUtf8run_idUtf8sub_principal_idUtf8act_principal_idUtf8wyrd_request_idUtf8wyrd_ingested_atTimestamp.*wyrd_row_idBinary\(16\)/);
  expect(envelope!.split('Wyrd envelope')[0]).not.toMatch(/wyrd_request_id|sub_principal_id/);
  expect(await tree.textContent()).toContain('logs');
  // The filter narrows tables and described columns; opening another table describes it once.
  await page.getByLabel('Filter tables and columns').fill('duration_nano');
  await expect.poll(() => tree.getByRole('treeitem', { name: 'duration_nano' }).count()).toBe(1);
  expect(await tree.textContent()).not.toContain('logs');
  await page.getByLabel('Filter tables and columns').fill('');
  // Submitting the filter reads one page of the tables under that name from the server; an empty submit reads the first page again.
  const listings: string[] = [];
  page.on('request', (request) => request.method() === 'POST' && request.url().includes('/query?/tables') && listings.push(request.url()));
  await page.getByLabel('Filter tables and columns').fill('traces.');
  await page.getByLabel('Filter tables and columns').press('Enter');
  await expect.poll(() => listings.length).toBe(1);
  await expect.poll(() => tree.textContent()).not.toContain('logs');
  expect(await tree.getByRole('treeitem', { name: /spans/ }).count()).toBe(1);
  await page.getByLabel('Filter tables and columns').fill('');
  await page.getByLabel('Filter tables and columns').press('Enter');
  await expect.poll(() => tree.textContent()).toContain('logs');
  expect(listings).toHaveLength(2);
  await tree.getByRole('treeitem', { name: 'logs' }).click();
  await tree.getByRole('treeitem', { name: /records/ }).click();
  await expect.poll(() => tree.textContent()).toMatch(/records\s*\d+\s*Fields · \d+/);

  // The example binds the range; Run sends it once, bounded by Limit, and Results show this tenant's rows only.
  expect(await page.getByLabel('Bind $1', { exact: true }).inputValue()).toBe(RANGE.from);
  expect(await page.getByLabel('Bind $2', { exact: true }).inputValue()).toBe(RANGE.to);
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => page.getByRole('status').textContent(), { timeout: 30_000 }).toMatch(/✓ success · 1 rows · \w+ · max_rows 1,000/);
  expect(runs).toHaveLength(1);
  const grid = page.getByRole('region', { name: 'Query rows' });
  expect(await grid.textContent()).toContain('ui-agent');
  expect(await grid.textContent()).not.toContain('foreign-agent');
  expect(await grid.getByRole('columnheader').allTextContents()).toEqual(['Row', expect.stringMatching(/^service_nameUtf8/), expect.stringMatching(/^spansInt64/), expect.stringMatching(/^errorsInt64/), expect.stringMatching(/^p95_msFloat64/)]);
  expect(decodeURIComponent((await page.getByRole('link', { name: '↧ CSV' }).getAttribute('href')) ?? '')).toContain('service_name,spans,errors,p95_ms\r\nui-agent,3,');
  const request = new URL(page.url()).searchParams.get('request');
  expect(request).toMatch(/^[0-9a-f-]{36}$/);

  // Chart, Details and Profile read nothing more: they present the same run.
  await page.getByRole('navigation', { name: 'Result views' }).getByRole('link', { name: 'Chart' }).click();
  expect(await page.getByRole('form', { name: 'Chart settings' }).count()).toBe(1);
  await page.getByRole('navigation', { name: 'Result views' }).getByRole('link', { name: 'Details' }).click();
  expect(await page.getByRole('region', { name: 'Request' }).textContent()).toMatch(/max_rows\s*1,000/);
  expect(await page.getByRole('region', { name: 'Request' }).textContent()).toContain('wyrd query --file query.sql --format jsonl');
  await page.getByRole('navigation', { name: 'Result views' }).getByRole('link', { name: 'Profile' }).click();
  const summary = page.getByRole('region', { name: 'Profile summary' });
  expect(await summary.textContent()).toContain(request);
  expect(await summary.textContent()).toMatch(/outcome\s*success/);
  expect(runs).toHaveLength(1);

  // An operator is selectable from the graph; Zoom, Fit and dragging move only the view.
  const graph = page.getByRole('region', { name: 'Operator graph' });
  const nodes = graph.locator('[data-node]');
  expect(await nodes.count()).toBeGreaterThan(1);
  const second = nodes.nth(1);
  await second.click();
  expect(await second.getAttribute('aria-pressed')).toBe('true');
  expect(await page.getByRole('region', { name: 'Selected operator' }).textContent()).toContain((await second.getAttribute('aria-label'))!.split(',')[0]);
  const placed = graph.locator('svg > g');
  const fitted = await placed.getAttribute('transform');
  await graph.getByRole('button', { name: 'Zoom in' }).click();
  expect(await placed.getAttribute('transform')).not.toBe(fitted);
  await graph.getByRole('button', { name: 'Fit' }).click();
  expect(await placed.getAttribute('transform')).toBe(fitted);
  const canvas = graph.getByRole('application');
  const box = (await canvas.boundingBox())!;
  await page.mouse.move(box.x + 8, box.y + 8);
  await page.mouse.down();
  await page.mouse.move(box.x + 68, box.y + 38);
  await page.mouse.up();
  expect(await placed.getAttribute('transform')).not.toBe(fitted);
  await canvas.press('0');
  expect(await placed.getAttribute('transform')).toBe(fitted);

  // Reload reopens the recorded profile by its request id, without running the query again.
  await page.reload();
  await expect.poll(() => page.getByRole('region', { name: 'Profile summary' }).textContent()).toMatch(/recorded \d{4}-\d{2}-\d{2}/);
  expect(runs).toHaveLength(1);
  // A request with no recording says so on its own.
  await page.goto(`${opened}&view=profile&request=0194c5a2-7e1f-7c3a-9b2d-4f6e8a1b2c3d`);
  await expect.poll(() => page.getByRole('region', { name: 'Results' }).textContent()).toContain('No profile is retained for this request');

  // Limit and another example change only local state and the URL until Run.
  await page.goto(opened);
  await page.getByLabel('Row limit (max_rows)').selectOption('100');
  await expect.poll(() => new URL(page.url()).searchParams.get('limit')).toBe('100');
  await page.getByRole('navigation', { name: 'Example queries' }).getByRole('link', { name: /p95 latency over time/ }).click();
  await expect.poll(() => page.getByRole('textbox', { name: 'SQL' }).inputValue()).toContain('date_bin');
  expect(await page.getByLabel('Bind $3', { exact: true }).inputValue()).toBe(bucketFor(RANGE));
  expect(runs).toHaveLength(1);
  // An edited query runs as typed.
  await page.getByRole('textbox', { name: 'SQL' }).fill('SELECT count(*) AS spans FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1 AND start_time_unix_nano < $2');
  await page.getByRole('textbox', { name: 'SQL' }).press('Control+Enter');
  await expect.poll(() => page.getByRole('status').textContent(), { timeout: 30_000 }).toMatch(/✓ success · 1 rows · \w+ · max_rows 100/);
  expect(await page.getByRole('region', { name: 'Query rows' }).textContent()).toMatch(/^RowspansInt64↕\s*13$/);
  expect(await page.getByRole('region', { name: 'Results' }).textContent()).toContain('1 row · 1 column');
  // The server itself stops at Limit: each span repeated 200 times answers its first 100 rows in one run, not a too-large failure.
  await page.getByRole('textbox', { name: 'SQL' }).fill('SELECT span_id, unnest(range(200)) AS k FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1 AND start_time_unix_nano < $2');
  await page.getByRole('textbox', { name: 'SQL' }).press('Control+Enter');
  await expect.poll(() => page.getByRole('status').textContent(), { timeout: 30_000 }).toMatch(/✓ success · 100 rows · \w+ · max_rows 100/);
  expect(runs).toHaveLength(3);

  // Cancel stops a run in flight and keeps no result.
  await page.route(/\/query\?\/run/, async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 3_000));
    await route.continue().catch(() => {});
  });
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => page.getByRole('status').first().textContent()).toContain('Running · max_rows 100');
  await page.getByRole('button', { name: '■ Cancel' }).click();
  await expect.poll(() => page.getByRole('status').first().textContent()).toBe('Cancelled; no result was kept.');
  expect(await page.getByRole('region', { name: 'Query rows' }).count()).toBe(0);
  await page.unrouteAll({ behavior: 'ignoreErrors' });

  // On a wide screen the schema sidebar collapses so SQL and results take the full width, and opens again.
  const sidebar = page.getByRole('button', { name: 'Schema and examples' });
  await sidebar.click();
  expect(await sidebar.getAttribute('aria-expanded')).toBe('false');
  expect(await page.getByRole('tree', { name: 'bifrost tables' }).isVisible()).toBe(false);
  await sidebar.click();
  expect(await page.getByRole('tree', { name: 'bifrost tables' }).isVisible()).toBe(true);

  // At phone width the schema folds behind a keyboard disclosure, the editor resizes from the keyboard, and nothing overflows.
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(opened);
  const fold = page.getByRole('button', { name: /Schema and examples/ });
  expect(await fold.getAttribute('aria-expanded')).toBe('false');
  await fold.focus();
  await page.keyboard.press('Enter');
  expect(await fold.getAttribute('aria-expanded')).toBe('true');
  expect(await page.getByRole('tree', { name: 'bifrost tables' }).isVisible()).toBe(true);
  const grip = page.getByRole('separator', { name: 'Resize the SQL editor' });
  const tall = Number(await grip.getAttribute('aria-valuenow'));
  await grip.focus();
  await page.keyboard.press('ArrowDown');
  expect(Number(await grip.getAttribute('aria-valuenow'))).toBe(tall + 24);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  await page.setViewportSize({ width: 1280, height: 720 });

  // A principal holding no role sees the schema and the run denied with their stable code.
  const viewer = await signIn(ui.browser, ui.base, TENANT, ui.readerKey);
  await viewer.goto(opened);
  await expect.poll(() => viewer.getByRole('tree', { name: 'bifrost tables' }).textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
  await viewer.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => viewer.getByRole('status').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
  expect(await viewer.getByRole('region', { name: 'Results' }).textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
});

test('the Query workbench keeps authored SQL, typed binds and chart settings across reload and views, reading nothing for them', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const runs: string[] = [];
  page.on('request', (request) => request.method() === 'POST' && request.url().includes('/query?/run') && runs.push(request.url()));
  await page.goto(`${ui.base}/t/${TENANT}/query?from=${RANGE.from}&to=${RANGE.to}`);

  // Authoring only: a new query with four placeholders, each given its own type through the editor.
  const sql = 'SELECT $1 AS n, $2 AS b, $3 AS z, $4 AS s FROM bifrost.traces.spans LIMIT 1';
  await page.getByRole('textbox', { name: 'SQL' }).fill(sql);
  await page.getByLabel('Bind $1 type').selectOption('number');
  await page.getByLabel('Bind $1', { exact: true }).fill('42');
  await page.getByLabel('Bind $2 type').selectOption('boolean');
  await page.getByLabel('Bind $2', { exact: true }).selectOption('true');
  expect(await page.getByLabel('Bind $3 type').inputValue()).toBe('null');
  await page.getByLabel('Bind $4 type').selectOption('string');
  await page.getByLabel('Bind $4', { exact: true }).fill('42');
  // The address already holds the edits, typed; nothing ran.
  await expect.poll(() => new URL(page.url()).searchParams.get('sql')).toBe(sql);
  await expect.poll(() => JSON.parse(new URL(page.url()).searchParams.get('params') ?? 'null')).toEqual([42, true, null, '42']);
  expect(runs).toHaveLength(0);

  // Reload restores exactly what was authored, still without running it.
  await page.reload();
  expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toBe(sql);
  expect([await page.getByLabel('Bind $1 type').inputValue(), await page.getByLabel('Bind $1', { exact: true }).inputValue()]).toEqual(['number', '42']);
  expect([await page.getByLabel('Bind $2 type').inputValue(), await page.getByLabel('Bind $2', { exact: true }).inputValue()]).toEqual(['boolean', 'true']);
  expect(await page.getByLabel('Bind $3 type').inputValue()).toBe('null');
  expect([await page.getByLabel('Bind $4 type').inputValue(), await page.getByLabel('Bind $4', { exact: true }).inputValue()]).toEqual(['string', '42']);
  expect(runs).toHaveLength(0);

  // The server receives and answers the typed values: a number, a boolean, a null, and a string that looks numeric.
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => page.getByRole('status').textContent(), { timeout: 30_000 }).toMatch(/✓ success · 1 rows/);
  expect(runs).toHaveLength(1);
  const grid = page.getByRole('region', { name: 'Query rows' });
  expect(await grid.getByRole('columnheader').allTextContents()).toEqual(['Row', expect.stringMatching(/^nInt64/), expect.stringMatching(/^bBoolean/), expect.stringMatching(/^zNull/), expect.stringMatching(/^sUtf8/)]);
  expect(await grid.getByRole('row').nth(1).textContent()).toMatch(/^1\s*42\s*true\s*NULL\s*42$/);

  // Chart settings chosen for this result survive Results and Details.
  const views = page.getByRole('navigation', { name: 'Result views' });
  await views.getByRole('link', { name: 'Chart' }).click();
  const settings = page.getByRole('form', { name: 'Chart settings' });
  await settings.getByRole('button', { name: 'Stat' }).click();
  await settings.getByLabel('Unit').fill('spans');
  await settings.getByLabel('Title').fill('Typed binds');
  await views.getByRole('link', { name: 'Results' }).click();
  await views.getByRole('link', { name: 'Details' }).click();
  expect(await page.getByRole('region', { name: 'Request' }).textContent()).toMatch(/\$142\$2true\$3null\$4"42"/);
  await views.getByRole('link', { name: 'Chart' }).click();
  expect(await settings.getByRole('button', { name: 'Stat' }).getAttribute('aria-pressed')).toBe('true');
  expect(await settings.getByLabel('Unit').inputValue()).toBe('spans');
  expect(await settings.getByLabel('Title').inputValue()).toBe('Typed binds');
  expect(runs).toHaveLength(1);
});

test('the Query workbench saves its work as shared queries and charts, reopens them exactly, and keeps a stale draft', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const analytics = await Analytics.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey }) });
  const runs: string[] = [];
  page.on('request', (request) => request.method() === 'POST' && request.url().includes('/query?/run') && runs.push(request.url()));
  const at = (search: Record<string, string>) => `${ui.base}/t/${TENANT}/query?${new URLSearchParams({ from: RANGE.from, to: RANGE.to, ...search })}`;
  const save = page.getByRole('form', { name: 'Save' });
  const ran = page.getByRole('status').filter({ hasText: /✓ success · 1 rows/ });
  const views = page.getByRole('navigation', { name: 'Result views' });
  const settings = page.getByRole('form', { name: 'Chart settings' });

  // Authored SQL with one typed bind, run once.
  await page.goto(at({}));
  const sql = 'SELECT count(*) + $1 AS spans FROM bifrost.traces.spans';
  await page.getByRole('textbox', { name: 'SQL' }).fill(sql);
  await page.getByLabel('Bind $1 type').selectOption('number');
  await page.getByLabel('Bind $1', { exact: true }).fill('2');
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => ran.count(), { timeout: 30_000 }).toBe(1);

  // Save query: a shared saved query whose definition is the exact SQL and its typed variable; the address names it.
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await save.getByLabel('Title').fill('Span count');
  await save.getByRole('button', { name: 'Save query' }).click();
  await expect.poll(() => save.getByRole('status').textContent()).toBe('Saved Span count · query revision 1');
  await expect.poll(() => new URL(page.url()).searchParams.get('asset')).toBeTruthy();
  const queryId = new URL(page.url()).searchParams.get('asset') as string;
  const stored = await analytics.get(queryId);
  expect([stored.title, stored.revision]).toEqual(['Span count', 1]);
  expect(stored.definition).toEqual({ kind: 'query', spec: { sql, parameters: [{ binding: 'variable', name: 'p1', value_type: 'integer', default: 2 }] } });

  // Reopening it by address alone restores the SQL and its typed bind from the server, running nothing.
  const before = runs.length;
  await page.goto(at({ asset: queryId }));
  expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toBe(sql);
  expect([await page.getByLabel('Bind $1 type').inputValue(), await page.getByLabel('Bind $1', { exact: true }).inputValue()]).toEqual(['number', '2']);
  expect(runs.length).toBe(before);

  // An edit saves as the next revision of the same query.
  const edited = 'SELECT count(*) + $1 AS spans, 1 AS one FROM bifrost.traces.spans';
  await page.getByRole('textbox', { name: 'SQL' }).fill(edited);
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await save.getByRole('button', { name: 'Save query revision' }).click();
  await expect.poll(() => save.getByRole('status').textContent()).toBe('Saved Span count · query revision 2');
  expect((await analytics.get(queryId)).definition).toMatchObject({ kind: 'query', spec: { sql: edited } });

  // Someone else saves it meanwhile: this save is refused and the draft stays on the page and in the address.
  await analytics.update(queryId, { base_revision: 2, title: 'Span count', definition: stored.definition });
  const draft = 'SELECT count(*) + $1 AS spans, 2 AS two FROM bifrost.traces.spans';
  await page.getByRole('textbox', { name: 'SQL' }).fill(draft);
  await save.getByRole('button', { name: 'Save query revision' }).click();
  await expect.poll(() => save.getByRole('alert').textContent()).toContain('saved by someone else since you opened it; your draft is kept');
  expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toBe(draft);
  await expect.poll(() => new URL(page.url()).searchParams.get('sql')).toBe(draft);
  const kept = await analytics.get(queryId);
  expect([kept.revision, kept.definition]).toEqual([3, stored.definition]);

  // Save chart: the result's chart settings and its query become a shared chart, separate from the saved query.
  await page.goto(at({ sql, params: '[2]' }));
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => ran.count(), { timeout: 30_000 }).toBe(1);
  await views.getByRole('link', { name: 'Chart' }).click();
  await settings.getByRole('button', { name: 'Stat' }).click();
  await settings.getByLabel('Unit').fill('spans');
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await save.getByLabel('Title').fill('Span count chart');
  await save.getByRole('button', { name: 'Save chart' }).click();
  await expect.poll(() => save.getByRole('status').textContent()).toBe('Saved Span count chart · chart revision 1');
  const chartId = new URL(page.url()).searchParams.get('asset') as string;
  expect(chartId).not.toBe(queryId);
  const shared = (await analytics.list({ kind: 'chart' })).assets.find((asset) => asset.title === 'Span count chart');
  expect(shared?.id).toBe(chartId);
  expect((await analytics.get(chartId)).definition).toEqual({
    kind: 'chart',
    spec: { visualization: { type: 'stat', y: 'spans' }, unit: 'spans', query: { inline: stored.definition.spec } }
  });

  // Reopening the chart restores its query; its first Run shows the saved chart settings.
  await page.goto(at({ asset: chartId }));
  expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toBe(sql);
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => ran.count(), { timeout: 30_000 }).toBe(1);
  await views.getByRole('link', { name: 'Chart' }).click();
  expect(await settings.getByRole('button', { name: 'Stat' }).getAttribute('aria-pressed')).toBe('true');
  expect(await settings.getByLabel('Unit').inputValue()).toBe('spans');
  expect(await settings.getByLabel('Title').inputValue()).toBe('Span count chart');

  // Range-following SQL saves its binds as range roles, and they stay roles through a run, a reload of the
  // address it writes, and the next revision.
  await page.goto(at({}));
  const roles = (await page.getByRole('textbox', { name: 'SQL' }).inputValue()) + '\n';
  await page.getByRole('textbox', { name: 'SQL' }).fill(roles);
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await save.getByLabel('Title').fill('Spans in range');
  await save.getByRole('button', { name: 'Save query' }).click();
  await expect.poll(() => save.getByRole('status').textContent()).toBe('Saved Spans in range · query revision 1');
  const rangedId = new URL(page.url()).searchParams.get('asset') as string;
  const declared = async () => {
    const { definition } = await analytics.get(rangedId);
    return definition.kind === 'query' ? definition.spec.parameters?.map((each) => each.binding) : definition.kind;
  };
  expect(await declared()).toEqual(['range_start', 'range_end']);
  await page.goto(at({ asset: rangedId }));
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => page.getByRole('status').filter({ hasText: /✓ success/ }).count(), { timeout: 30_000 }).toBe(1);
  await expect.poll(() => new URL(page.url()).searchParams.get('sql')).toBe(roles);
  await page.reload();
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await save.getByRole('button', { name: 'Save query revision' }).click();
  await expect.poll(() => save.getByRole('status').textContent()).toBe('Saved Spans in range · query revision 2');
  expect(await declared()).toEqual(['range_start', 'range_end']);
});

test('the Query workbench cancels an executing query: the server settles it, no late result lands, and the next Run answers', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const bifrost = await Bifrost.connect({ client: WyrdClient.connect({ serverUrl: ui.serverUrl, credential: ui.adminKey }) });
  await page.goto(`${ui.base}/t/${TENANT}/query?from=${RANGE.from}&to=${RANGE.to}`);
  // A recursion of a billion one-row steps, seeded from one span: statistics cannot answer it and it never materializes much, so it executes far longer than this test runs.
  const slow = 'WITH RECURSIVE steps(i) AS (SELECT 1 FROM (SELECT 1 FROM bifrost.traces.spans LIMIT 1) UNION ALL SELECT i + 1 FROM steps WHERE i < 1000000000) SELECT count(*) AS steps FROM steps';
  await page.getByRole('textbox', { name: 'SQL' }).fill(slow);
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();

  // The server admitted it and is executing it for this tenant.
  let executing: string | undefined;
  await expect
    .poll(async () => {
      executing = (await bifrost.running()).find((query) => query.state === 'admitted' || query.state === 'running')?.requestId;
      return executing;
    }, { timeout: 30_000 })
    .toBeDefined();
  expect(await page.getByRole('status').first().textContent()).toContain('Running · max_rows 1,000');

  // Cancel closes the stream through the BFF and SDK; the server stops the query and records its unfinished profile.
  await page.getByRole('button', { name: '■ Cancel' }).click();
  await expect.poll(() => page.getByRole('status').first().textContent()).toBe('Cancelled; no result was kept.');
  await expect.poll(async () => (await bifrost.running()).some((query) => query.requestId === executing), { timeout: 30_000 }).toBe(false);
  // Nothing from the cancelled run lands afterwards.
  expect(await page.getByRole('region', { name: 'Query rows' }).count()).toBe(0);
  expect(await page.getByRole('status').first().textContent()).toBe('Cancelled; no result was kept.');

  // The workbench stays usable: the next Run answers.
  await page.getByRole('textbox', { name: 'SQL' }).fill('SELECT count(*) AS spans FROM bifrost.traces.spans');
  await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
  await expect.poll(() => page.getByRole('status').textContent(), { timeout: 30_000 }).toMatch(/✓ success · 1 rows/);
});

test('Query matches the approved board at every width in light and dark', async ({ ui }) => {
  const page = await signIn(ui.browser, ui.base, TENANT, ui.adminKey);
  const opened = `${ui.base}/t/${TENANT}/query?from=${RANGE.from}&to=${RANGE.to}`;
  for (const mode of ['light', 'dark'] as const) {
    await page.context().addCookies([{ name: 'wyrd-mode', value: mode, url: ui.base }]);
    for (const width of [320, 390, 768, 1000, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      await page.goto(opened);
      expect(await page.locator('.app-root').getAttribute('data-mode')).toBe(mode);
      await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
      await expect.poll(() => page.getByRole('status').textContent(), { timeout: 30_000 }).toMatch(/✓ success/);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
      if (process.env.WYRD_UI_CAPTURE_DIR) await page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `query-${mode}-${width}.png`), fullPage: true });
      await page.getByRole('navigation', { name: 'Result views' }).getByRole('link', { name: 'Profile' }).click();
      await expect.poll(() => page.getByRole('region', { name: 'Profile summary' }).count()).toBe(1);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
      if (process.env.WYRD_UI_CAPTURE_DIR) await page.screenshot({ path: join(process.env.WYRD_UI_CAPTURE_DIR, `query-profile-${mode}-${width}.png`), fullPage: true });
    }
  }
});

/** One exported span's OTLP kind, status code and duration in milliseconds. */
type SpanShape = { readonly kind: number; readonly code: number; readonly ms: number };

/**
 * One trace started a minute ago and exported over OTLP as the exact Service
 * release `root` that `key`'s runtime account selects, so the server stamps
 * `root` as its workload: the first of `shapes` is its root and each other a
 * child of it, the first child about `subject`. By default an ok internal
 * root and a failing internal child.
 */
async function exportServiceTrace(
  server: { baseUrl: string; flushBifrost(): void },
  key: string,
  root: string,
  subject: string,
  shapes: readonly SpanShape[] = [
    { kind: 1, code: 0, ms: 250 },
    { kind: 1, code: 2, ms: 250 }
  ]
) {
  const token = await WyrdClient.connect({ serverUrl: server.baseUrl, credential: key }).forWorkload(root).accessToken();
  const trace = crypto.randomUUID().replaceAll('-', '');
  const start = BigInt(Date.now() - 60_000) * 1_000_000n;
  const rootId = '00f067aa0ba902b7';
  const spans = shapes.map(({ kind, code, ms }, at) => ({
    traceId: trace,
    spanId: at ? `53995c3f42cd8a${String(at).padStart(2, '0')}` : rootId,
    ...(at ? { parentSpanId: rootId } : {}),
    name: at ? `chat assistant-agent ${at}` : 'invoke_agent assistant',
    kind,
    startTimeUnixNano: String(start),
    endTimeUnixNano: String(start + BigInt(ms) * 1_000_000n),
    status: { code },
    attributes: at === 1 ? [{ key: 'wyrd.card_uid', value: { stringValue: subject } }] : []
  }));
  const body = {
    resourceSpans: [
      {
        resource: { attributes: [{ key: 'service.name', value: { stringValue: 'assistant' } }] },
        scopeSpans: [
          {
            scope: { name: 'wyrd-ui-journey' },
            spans
          }
        ]
      }
    ]
  };
  const response = await fetch(new URL('/v1/traces', server.baseUrl), {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-wyrd-access-token': `Bearer ${token}` },
    body: JSON.stringify(body)
  });
  if (response.status !== 200) throw new Error(`/v1/traces answered ${response.status}: ${await response.text()}`);
  server.flushBifrost();
}

/** One Run verification of the assistant's Agent that fails its assertion, settled. */
async function failedAnswer(state: WyrdState): Promise<string> {
  const submitted = await state.run('agent').observe.submit('answer-check', { answer: 'no' });
  if (submitted.kind !== 'queued') throw new Error('answer-check queues an execution');
  await submitted.execution.wait({ timeoutMs: 60_000 });
  return submitted.execution.id;
}

/** Recorded verdict counts in `bifrost.verification.results` where every column of `where` has its value, as the administrator reads them. */
async function recordedVerdicts(where: Partial<Record<'workload_card_uid' | 'subject_card_uid' | 'verifier_card_uid', string>>) {
  const columns = Object.entries(where);
  const [read] = await nodeExecutor(WyrdClient.connect()).run([
    {
      op: 'bifrost.query',
      sql: `SELECT count(*) FILTER (WHERE verdict = 'failed') AS failed, count(*) FILTER (WHERE verdict = 'passed') AS passed, count(*) AS results FROM bifrost.verification.results WHERE ${columns.map(([column], index) => `${column} = $${index + 1}`).join(' AND ')}`,
      params: columns.map(([, uid]) => uid as string),
      max_rows: 1
    }
  ]);
  if (!read.ok) throw new Error(`the results read was refused: ${read.problem.code}`);
  const [failed, passed, results] = read.value.rows[0] as [number, number, number];
  return { failed: Number(failed), passed: Number(passed), results: Number(results), rate: `${Math.floor((Number(passed) / Number(results)) * 100)}%` };
}

judged('Home lists failed executions and observed Services over its range, runs two starter charts, and each viewer saves, empties and resets their own Home', async ({ server, assistant, state }) => {
  const cards = await Cards.connect();
  const execution = await failedAnswer(state);
  const agent = (await cards.get(assistant.agent)).metadata.uid as string;
  await exportServiceTrace(server, assistant.key, assistant.service.uid, agent);
  // A second observed Service with one failing server operation and an ok internal child: errors rank it first.
  const dir = mkdtempSync(join(tmpdir(), 'wyrd-home-'));
  const ledgerFile = join(dir, 'ledger.yaml');
  writeFileSync(
    ledgerFile,
    ['apiVersion: wyrd/v1', 'kind: Service', 'metadata: {name: ledger, version: 1.0.0}', 'spec:', '  service_type: agent', '  components:', '    - alias: agent', `      ref: {kind: Agent, name: ${assistant.agent.name}, version: ${assistant.agent.version}}`, ''].join('\n')
  );
  const ledger = declared(await cards.declareFromPath(ledgerFile)).uid;
  const { key: ledgerKey } = await runtimeAccount({ kind: 'Service', name: 'ledger' });
  await exportServiceTrace(server, ledgerKey, ledger, agent, [
    { kind: 2, code: 2, ms: 40 },
    { kind: 1, code: 0, ms: 10 }
  ]);
  server.flushBifrost();

  // The sources: every version the administrator may read, by kind, and the newest five registrations.
  const listed = (await cards.list({ include_prerelease: true, limit: 200 })).items;
  const byKind = new Map<string, number>();
  for (const card of listed) byKind.set(card.kind, (byKind.get(card.kind) ?? 0) + 1);
  const newest = [...listed].sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at) || (a.card_uid < b.card_uid ? 1 : -1)).slice(0, 5);
  // The oracle: operations of each recorded Service name, counted by the administrator over the whole table.
  const [counted] = await nodeExecutor(WyrdClient.connect()).run([
    {
      op: 'bifrost.query',
      sql: "SELECT service_name, count(*) AS operations, count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE service_name IN ('assistant', 'ledger') AND (kind IN (2, 5) OR parent_span_id IS NULL) GROUP BY 1 ORDER BY 1",
      max_rows: 2
    }
  ]);
  if (!counted.ok) throw new Error(`the operations read was refused: ${counted.problem.code}`);
  const operations = Object.fromEntries(counted.value.rows.map(([name, ops, errors]) => [String(name), { ops: Number(ops), errors: Number(errors) }]));
  expect(operations.ledger).toEqual({ ops: 1, errors: 1 });

  const tenant = 'test-tenant-1';
  buildUi();
  const tap = await analyticsTap(server.baseUrl);
  const bff = await startBff(tap.url);
  const browser = await chromium.launch();
  const analytics = await Analytics.connect();
  const reads = () => server.bifrostReadDecisionCount();
  const homeCharts = (on: Page) => on.getByRole('region', { name: 'Home charts' }).locator('section.chart');
  try {
    const page = await signIn(browser, bff.url, tenant, server.apiKey);
    const home = `${bff.url}/t/${tenant}`;
    tap.take();
    tap.answers();
    let before = reads();
    // Hold the starter charts execution while every other Home section settles: Failures, Cards and Services must be visible before release.
    let releaseCharts!: () => void;
    let chartsHeld!: () => void;
    const chartsArrived = new Promise<void>((resolve) => (chartsHeld = resolve));
    const chartsGate = new Promise<void>((resolve) => (releaseCharts = resolve));
    tap.intercept((method, url) => {
      if (method === 'POST' && url === '/v1/analytics/dashboards/execute') {
        chartsHeld();
        return chartsGate;
      }
      return undefined;
    });
    await page.goto(home, { waitUntil: 'commit' });
    await chartsArrived;
    await expect.poll(() => page.getByRole('heading', { level: 1 }).textContent()).toMatch(/^(Good (morning|afternoon|evening)|Hello), /);
    await expect.poll(() => page.getByRole('list', { name: 'Failed executions' }).getByRole('link').count()).toBe(1);
    await expect.poll(() => page.locator('tr[data-service="ledger"]').count()).toBe(1);
    await expect.poll(() => page.getByRole('list', { name: 'Registered versions by kind' }).getByRole('listitem').count()).toBe(byKind.size);
    expect(await homeCharts(page).count()).toBe(0);
    expect(await page.getByText('Loading charts').isVisible()).toBe(true);
    tap.intercept(undefined);
    releaseCharts();
    await expect.poll(() => homeCharts(page).count()).toBe(2);
    // Five Bifrost statements: the failed executions, the Service summary, its one batched trend read and the two starters.
    // Of the analytics routes, the selection read and one unsaved execution; reading Home saved nothing.
    expect(reads() - before).toBe(5);
    expect(tap.take().filter((request) => request.includes('/analytics/'))).toEqual(['GET /v1/analytics/home', 'POST /v1/analytics/dashboards/execute']);
    expect((await analytics.list({ kind: 'dashboard' })).assets).toEqual([]);
    expect(await homeCharts(page).evaluateAll((charts) => charts.map((chart) => chart.getAttribute('aria-label')))).toEqual(['Service operations · per bucket', 'Completed verifications · by verdict']);
    // The starters count what the oracle counts: every named Service's operations, and the failed execution's completed verdict.
    const [starters] = tap.answers();

    // A later charts refusal stays local while Failures, Services and Cards remain visible; changing range discards an obsolete pending charts read.
    let releaseRefusal!: () => void;
    let refusalHeld!: () => void;
    const refusalArrived = new Promise<void>((resolve) => (refusalHeld = resolve));
    const refusalGate = new Promise<{ status: number; body: unknown }>((resolve) =>
      (releaseRefusal = () => resolve({ status: 403, body: { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Forbidden', status: 403 } }))
    );
    tap.intercept((method, url) => {
      if (method === 'POST' && url === '/v1/analytics/dashboards/execute') {
        refusalHeld();
        return refusalGate;
      }
      return undefined;
    });
    await page.goto(`${home}?last=1h`, { waitUntil: 'commit' });
    await refusalArrived;
    await expect.poll(() => page.locator('tr[data-service="ledger"]').count()).toBe(1);
    releaseRefusal();
    await expect.poll(() => page.getByText('WYRD_PERMISSION_403_DENIED_RBAC').isVisible()).toBe(true);
    expect(await page.locator('tr[data-service="ledger"]').count()).toBe(1);
    expect(await page.getByRole('list', { name: 'Failed executions' }).getByRole('link').count()).toBe(1);
    // Hold a 1h reload, switch range to 6h before release, then release the stale refusal: the 6h charts stand.
    let releaseStale!: () => void;
    let staleHeld!: () => void;
    let heldOnce = false;
    const staleArrived = new Promise<void>((resolve) => (staleHeld = resolve));
    const staleGate = new Promise<{ status: number; body: unknown }>((resolve) =>
      (releaseStale = () => resolve({ status: 403, body: { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Forbidden', status: 403 } }))
    );
    tap.intercept((method, url) => {
      if (!heldOnce && method === 'POST' && url === '/v1/analytics/dashboards/execute') {
        heldOnce = true;
        staleHeld();
        return staleGate;
      }
      return undefined;
    });
    await page.goto(`${home}?last=1h`, { waitUntil: 'commit' });
    await staleArrived;
    await page.getByLabel('Range').selectOption('6h');
    await page.waitForURL(/\?last=6h/);
    await expect.poll(() => homeCharts(page).count()).toBe(2);
    releaseStale();
    await expect.poll(() => homeCharts(page).count()).toBe(2);
    expect(await page.getByText('WYRD_PERMISSION_403_DENIED_RBAC').count()).toBe(0);
    tap.intercept(undefined);
    tap.take();
    tap.answers();
    const column = (panel: string, name: string) => {
      const result = starters.panels.find((each) => each.id === panel)?.outcome.result;
      const at = result?.columns.findIndex((each) => each.name === name) ?? -1;
      return (result?.rows ?? []).map((row) => row[at]);
    };
    expect(column('operations', 'operations').reduce((sum: number, each) => sum + Number(each), 0)).toBe(operations.ledger.ops + operations.assistant.ops);
    expect(column('outcomes', 'verdict')).toContain('failed');

    // Ten failed executions at most, newest first; each opens its own execution.
    const failures = page.getByRole('list', { name: 'Failed executions' }).getByRole('link');
    await expect.poll(() => failures.count()).toBe(1);
    expect(await failures.first().textContent()).toContain('answer-check');
    expect(new URL((await failures.first().getAttribute('href')) ?? '', bff.url).pathname).toBe(`/t/${tenant}/verify/executions/${encodeURIComponent(execution)}`);
    // View all opens Verify on every failed execution over Home's range.
    const all = new URL((await page.getByRole('link', { name: 'View all ↗' }).getAttribute('href')) ?? '', bff.url);
    expect(all.pathname).toBe(`/t/${tenant}/verify`);
    expect(JSON.parse(all.searchParams.get('where') ?? '[]')).toEqual([{ column: 'verdict', value: 'failed' }]);
    expect(Date.parse(all.searchParams.get('to') ?? '') - Date.parse(all.searchParams.get('from') ?? '')).toBe(6 * 3_600_000);

    // Services rank by errors, then operations; each row is the server's aggregate and links to its name's spans and executions.
    const services = page.locator('tr[data-service]');
    expect((await services.evaluateAll((rows) => rows.map((row) => row.getAttribute('data-service')))).slice(0, 2)).toEqual(['ledger', 'assistant']);
    const ledgerRow = page.locator('tr[data-service="ledger"]');
    expect((await ledgerRow.textContent())?.replace(/\s+/g, ' ')).toContain('1 · 100.0%');
    expect(await page.locator('tr[data-service="assistant"] td.trend').getAttribute('title')).toBe(`${operations.assistant.ops} operations`);
    expect(await ledgerRow.getByRole('img', { name: 'ledger: 1 operations, per bucket' }).count()).toBe(1);
    const observe = new URL((await ledgerRow.getByRole('link', { name: 'ledger' }).getAttribute('href')) ?? '', bff.url);
    expect([observe.pathname, observe.searchParams.get('signal'), observe.searchParams.get('where')]).toEqual([`/t/${tenant}/observe`, 'spans', JSON.stringify([{ column: 'service_name', value: 'ledger' }])]);
    const verify = new URL((await ledgerRow.getByRole('link', { name: 'Verify ↗' }).getAttribute('href')) ?? '', bff.url);
    expect(JSON.parse(verify.searchParams.get('where') ?? '[]')).toEqual([{ column: 'service_name', value: 'ledger' }]);

    // Open in Query hands over the Services summary's own SQL and binds over Home's range; one Run answers its rows.
    const shown = await services.count();
    await page.getByRole('region', { name: 'Services' }).getByRole('link', { name: 'Open in Query ↗' }).click();
    await page.waitForURL(/\/query\?/);
    expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toContain('service_name');
    expect(await page.getByLabel('Bind $1', { exact: true }).inputValue()).toBe(all.searchParams.get('from'));
    expect(await page.getByLabel('Bind $2', { exact: true }).inputValue()).toBe(all.searchParams.get('to'));
    await page.getByRole('button', { name: '▶ Run ⌘↵' }).click();
    await expect.poll(() => page.getByRole('status').textContent()).toMatch(new RegExp(`success · ${shown} rows?`));
    await page.getByRole('link', { name: '← Back' }).click();
    await page.waitForURL(home);
    // Back resolves a new window; a starter chart opens the SQL and binds it ran over that window.
    await expect.poll(() => homeCharts(page).count()).toBe(2);
    const window = new URL((await page.getByRole('link', { name: 'View all ↗' }).getAttribute('href')) ?? '', bff.url).searchParams;
    await homeCharts(page).first().getByRole('button', { name: /Open in Query/ }).click();
    await page.waitForURL(/\/query\?/);
    expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toContain('bifrost.traces.spans');
    expect(Date.parse(await page.getByLabel('Bind $1', { exact: true }).inputValue())).toBe(Date.parse(window.get('from') ?? ''));
    expect(Date.parse(await page.getByLabel('Bind $2', { exact: true }).inputValue())).toBe(Date.parse(window.get('to') ?? ''));
    await page.getByRole('link', { name: '← Back' }).click();
    await page.waitForURL(home);
    await expect.poll(() => homeCharts(page).count()).toBe(2);
    tap.take();

    // Counts and recent registrations are the server's, in its order.
    const inventory = page.getByRole('list', { name: 'Registered versions by kind' });
    const served = await cards.inventory();
    expect((await inventory.getByRole('listitem').allTextContents()).map((text) => text.replace(/\s+/g, ' ').trim())).toEqual(served.counts.map((each) => `${each.kind} ${each.count}`));
    expect(served.counts.length).toBe(byKind.size);
    const recent = page.getByRole('list', { name: 'Recently registered' }).getByRole('link');
    expect((await recent.allTextContents()).map((text) => text.trim())).toEqual(newest.map((card) => card.name));

    // Removing a starter saves the other one as this viewer's own private dashboard and selects it as Home.
    await page.getByRole('button', { name: 'Remove Completed verifications · by verdict' }).click();
    await expect.poll(() => page.getByRole('status').filter({ hasText: 'Saved your Home charts.' }).count()).toBe(1);
    await expect.poll(() => homeCharts(page).count()).toBe(1);
    const [saved] = (await analytics.list({ kind: 'dashboard' })).assets;
    expect(saved.title).toBe('Home');
    expect((await analytics.home()).dashboard?.summary.id).toBe(saved.id);
    expect(tap.take().filter((request) => request.includes('/analytics/'))).toEqual(['POST /v1/analytics/assets', 'PUT /v1/analytics/home', 'GET /v1/analytics/home', `POST /v1/analytics/dashboards/${saved.id}/execute`]);
    expect(new URL((await page.getByRole('link', { name: 'Edit or copy ↗' }).getAttribute('href')) ?? '', bff.url).pathname).toBe(`/t/${tenant}/observe/dashboards/${saved.id}`);
    // Reopened, it runs the saved dashboard's one chart: four Bifrost statements.
    tap.answers();
    before = reads();
    await page.goto(home);
    await expect.poll(() => homeCharts(page).evaluateAll((charts) => charts.map((chart) => chart.getAttribute('aria-label')))).toEqual(['Service operations · per bucket']);
    expect(reads() - before).toBe(4);
    expect(tap.take().filter((request) => request.includes('/analytics/'))).toEqual(['GET /v1/analytics/home', `POST /v1/analytics/dashboards/${saved.id}/execute`]);

    // Removing the last chart saves an empty layout as a new revision; reopened, it stays empty and runs nothing.
    await page.getByRole('button', { name: 'Remove Service operations · per bucket' }).click();
    await expect.poll(() => page.getByRole('status').filter({ hasText: 'Saved your Home charts as a new revision.' }).count()).toBe(1);
    await page.waitForLoadState('networkidle');
    before = reads();
    tap.take();
    await page.goto(home);
    await expect.poll(() => page.locator('main').textContent()).toContain('Your Home layout is empty.');
    expect(await homeCharts(page).count()).toBe(0);
    expect(reads() - before).toBe(3);
    expect(tap.take().filter((request) => request.includes('/analytics/'))).toEqual(['GET /v1/analytics/home']);

    // A teammate's Home is their own: the starters, whatever the administrator saved.
    const teammate = await signIn(browser, bff.url, tenant, server.bootstrapService(['editor'], 'ui-home-teammate'));
    await teammate.goto(home);
    await expect.poll(() => homeCharts(teammate).count()).toBe(2);
    await teammate.close();

    // Reset clears only the selection: the starters return and the saved dashboard is kept.
    await page.getByRole('button', { name: 'Reset to starters' }).click();
    await expect.poll(() => homeCharts(page).count()).toBe(2);
    expect(await analytics.home()).toEqual({ dashboard: null });
    expect((await analytics.get(saved.id)).summary.id).toBe(saved.id);
    // Show on Home selects an existing dashboard again, here the saved empty layout.
    await page.goto(`${bff.url}/t/${tenant}/observe/dashboards/${saved.id}`);
    await page.getByRole('button', { name: 'Show on Home' }).click();
    await expect.poll(async () => (await analytics.home()).dashboard?.summary.id).toBe(saved.id);
    await page.goto(home);
    await expect.poll(() => page.locator('main').textContent()).toContain('Your Home layout is empty.');

    // S04a: a reader of Cards only keeps the inventory; every read it may not make is refused in place, never zero.
    const reader = await signIn(browser, bff.url, tenant, server.scopedApiKey('ui_home_cards_only', ['cards:read']));
    await reader.goto(home);
    await expect.poll(() => reader.getByRole('list', { name: 'Registered versions by kind' }).getByRole('listitem').count()).toBe(byKind.size);
    const refused = (await reader.getByRole('region', { name: 'Services' }).innerText()).replace(/\s+/g, ' ');
    expect(refused).toContain('WYRD_VALA_403_QUERY_FORBIDDEN');
    expect(await reader.locator('tr[data-service]').count()).toBe(0);
    await reader.close();

    // S04b: on a phone the failed executions come before every other section.
    await page.setViewportSize({ width: 390, height: 900 });
    await page.goto(home);
    const top = async (name: RegExp) => (await page.getByRole('region', { name }).first().boundingBox())?.y ?? Number.NaN;
    const first = await top(/^Recent failed verifications/);
    for (const name of [/^Services$/, /^Your charts/, /^Cards/, /^Recently registered$/]) expect(first).toBeLessThan(await top(name));
    await checkLayout(page, home, 'home');
  } finally {
    await browser.close();
    bff.stop();
    tap.stop();
  }
});

/**
 * `url` at each mock breakpoint in light and dark: the page never scrolls
 * sideways (a wide table or diagram scrolls inside its own region), and, when
 * `WYRD_UI_CAPTURE_DIR` is set, a full-page capture as `core-<name>-<mode>-<width>.png`.
 * `open`, when given, brings the loaded page to the state being checked.
 */
async function checkLayout(page: Page, url: string, name: string, open?: (page: Page) => Promise<void>) {
  const shots = process.env.WYRD_UI_CAPTURE_DIR;
  for (const width of [320, 390, 768, 1000, 1440]) {
    await page.setViewportSize({ width, height: 900 });
    for (const mode of ['light', 'dark'] as const) {
      await page.context().addCookies([{ name: 'wyrd-mode', value: mode, url }]);
      await page.goto(url, { waitUntil: 'networkidle' });
      await open?.(page);
      const { overflow, widest } = await page.evaluate(() => ({
        overflow: document.documentElement.scrollWidth - window.innerWidth,
        widest: [...document.querySelectorAll('body *')]
          .filter((element) => element.getBoundingClientRect().right > window.innerWidth + 1)
          .slice(-3)
          .map((element) => `${element.tagName.toLowerCase()}.${element.className} "${element.textContent?.trim().slice(0, 40)}"`)
      }));
      expect(overflow, `${name} at ${width}px ${mode} scrolls sideways past ${widest.join(', ')}`).toBeLessThanOrEqual(0);
      if (shots) await page.screenshot({ path: join(shots, `core-${name}-${mode}-${width}.png`), fullPage: true });
    }
  }
  await page.setViewportSize({ width: 1440, height: 900 });
}

judged('a Service page binds one exact release and its own components, and each component shows only its own evidence', async ({ server, assistant, state }) => {
  const cards = await Cards.connect();
  await failedAnswer(state);
  const agent = await cards.get(assistant.agent);
  const agentUid = agent.metadata.uid as string;
  await exportServiceTrace(server, assistant.key, assistant.service.uid, agentUid);
  // A second release declaring only the Model component, with its own description and entry point.
  const dir = mkdtempSync(join(tmpdir(), 'wyrd-service-release-'));
  const release = join(dir, 'assistant.yaml');
  writeFileSync(
    release,
    [
      'apiVersion: wyrd/v1',
      'kind: Service',
      'metadata: {name: assistant, version: 2.0.0}',
      'spec:',
      '  service_type: agent',
      '  description: Answers with the latency model only.',
      '  entry_point: POST /answer',
      '  components:',
      '    - alias: model',
      '      ref: {kind: Model, name: latency-model, version: 1.0.0}',
      ''
    ].join('\n')
  );
  const second = await cards.declareFromPath(release);
  const secondUid = declared(second).uid;
  const model = await cards.get({ kind: 'Model', name: 'latency-model', version: '1.0.0' });
  // A twin Service reusing the exact agent, with answer-check bound on both its agent and its model.
  const twinFile = join(dir, 'assistant-twin.yaml');
  writeFileSync(
    twinFile,
    [
      'apiVersion: wyrd/v1',
      'kind: Service',
      'metadata: {name: assistant-twin, version: 1.0.0}',
      'spec:',
      '  service_type: agent',
      '  components:',
      '    - alias: agent',
      `      ref: {kind: Agent, name: ${assistant.agent.name}, version: ${assistant.agent.version}}`,
      '      verified_by:',
      `        - verifier: {kind: Verifier, name: answer-check, version: ${assistant.answerCheck.version}}`,
      '    - alias: model',
      '      ref: {kind: Model, name: latency-model, version: 1.0.0}',
      '      verified_by:',
      `        - verifier: {kind: Verifier, name: answer-check, version: ${assistant.answerCheck.version}}`,
      ''
    ].join('\n')
  );
  await cards.declareFromPath(twinFile);
  server.flushBifrost();
  // The oracle: the results recorded under this Service.
  const recorded = await recordedVerdicts({ workload_card_uid: assistant.service.uid });
  expect(recorded.results).toBeGreaterThan(0);

  const tenant = 'test-tenant-1';
  buildUi();
  const gate = await supportGate(server.baseUrl);
  const bff = await startBff(gate.url);
  const browser = await chromium.launch();
  try {
    const page = await signIn(browser, bff.url, tenant, server.apiKey);
    const detail = (version: string) => `${bff.url}/t/${tenant}/cards/detail?${new URLSearchParams({ kind: 'Service', name: 'assistant', version })}`;

    // S02a: release 1.0.0 declares the agent and the model, each linked to its exact version. The Overview is its Card and one inbound page: no telemetry or result read.
    gate.cardReads.length = 0;
    gate.queries.length = 0;
    await page.goto(detail('1.0.0'));
    const graph = page.getByRole('region', { name: 'Component graph' });
    await expect.poll(() => graph.locator('[data-component]').count()).toBe(2);
    expect(gate.cardReads.map((read) => read.url.split('?')[0]).sort()).toEqual(['/v1/cards/by-ref', '/v1/cards/related']);
    expect(gate.queries).toEqual([]);
    expect(new URL((await graph.locator('[data-component="agent"]').getAttribute('href')) ?? '', bff.url).searchParams.toString()).toBe(
      new URLSearchParams({ kind: 'Agent', name: assistant.agent.name, version: assistant.agent.version, uid: agentUid }).toString()
    );
    expect(await graph.locator('[data-component="model"]').getAttribute('href')).toContain('version=1.0.0');
    // The entry point is a declaration, not a verified subject; nothing on the page is a health verdict.
    expect(await graph.textContent()).not.toMatch(/%|no results/);
    for (const section of [/^Signals/, /^By component/, /^Needs attention/]) expect(await page.getByRole('region', { name: section }).count()).toBe(0);
    const check = page.getByRole('region', { name: 'Verification bindings' }).locator('tr[data-verifier="answer-check"]');
    expect(await check.textContent()).toContain('Agent component · agent');
    expect(await check.textContent()).not.toContain('%');
    expect(await page.getByLabel('Subject attribute').textContent()).toContain(`wyrd.card_uid=${agentUid}`);

    // View verification opens Verify on every execution recorded under this Service's name, over the range the page resolved.
    await page.getByRole('link', { name: 'View verification' }).click();
    await page.waitForURL((url) => url.pathname.endsWith('/verify'));
    const verify = new URL(page.url());
    expect(JSON.parse(verify.searchParams.get('where') ?? '[]')).toEqual([{ column: 'service_name', value: 'assistant' }]);
    expect(Date.parse(verify.searchParams.get('to') ?? '') - Date.parse(verify.searchParams.get('from') ?? '')).toBe(6 * 3_600_000);
    await expect.poll(() => page.getByRole('region', { name: 'executions rows' }).locator('tbody tr').count()).toBeGreaterThan(0);

    // Versions and YAML stay on this exact Service; the Versions tab is the family, highest version first.
    await page.goto(detail('1.0.0'));
    await page.getByRole('navigation', { name: 'assistant sections' }).getByRole('link', { name: /^Versions/ }).click();
    await expect.poll(() => page.getByRole('region', { name: 'Versions', exact: true }).locator('tbody tr td:first-child').allTextContents()).toEqual(['2.0.0', '1.0.0']);
    await page.goto(detail('1.0.0'));
    await page.getByRole('navigation', { name: 'assistant sections' }).getByRole('link', { name: 'YAML', exact: true }).click();
    await expect.poll(() => page.locator('main').textContent()).toContain('version: "1.0.0"');

    // The twin reuses the exact agent: one Verifier bound on two components is two declared rows, each naming where it is bound.
    await page.goto(`${bff.url}/t/${tenant}/cards/detail?${new URLSearchParams({ kind: 'Service', name: 'assistant-twin', version: '1.0.0' })}`);
    const bindings = page.getByRole('region', { name: 'Verification bindings' });
    await expect.poll(() => bindings.locator('tr[data-verifier="answer-check"]').count()).toBe(2);
    expect(await bindings.locator('tr[data-verifier="answer-check"]').evaluateAll((rows) => rows.map((row) => row.getAttribute('data-alias')))).toEqual(['agent', 'model']);

    // S02a: release 2.0.0 binds its own UID and declares only the model, so nothing of 1.0.0 shows.
    await page.goto(detail('2.0.0'));
    await expect.poll(() => graph.locator('[data-component]').count()).toBe(1);
    expect(await graph.locator('[data-component="model"]').count()).toBe(1);
    expect(await page.locator('header, section').filter({ hasText: 'Answers with the latency model only.' }).count()).toBeGreaterThan(0);
    expect(await graph.textContent()).toContain('POST /answer');
    expect(await page.getByLabel('Subject attribute').textContent()).toContain(`wyrd.card_uid=${secondUid}`);
    expect(await page.getByLabel('Subject attribute').textContent()).toContain(`wyrd.card_uid=${model.metadata.uid}`);

    // A reader of Cards alone sees the whole declaration: the Overview needs no telemetry or results permission.
    const reader = await signIn(browser, bff.url, tenant, server.scopedApiKey('ui_service_cards_only', ['cards:read']));
    await reader.goto(detail('1.0.0'));
    await expect.poll(() => reader.getByRole('region', { name: 'Component graph' }).locator('[data-component]').count()).toBe(2);
    expect(await reader.getByRole('region', { name: 'Verification bindings' }).locator('tr[data-verifier="answer-check"]').textContent()).toContain('Agent component · agent');
    expect(await reader.locator('main').textContent()).not.toMatch(/denied|forbidden|WYRD_/i);
    await reader.close();

    await checkLayout(page, detail('1.0.0'), 'service');
  } finally {
    await browser.close();
    bff.stop();
    gate.stop();
  }
});

judged('a Service Charts tab reads its Service name across versions, runs its starters until the family saves a layout, and registers a new version for a declared edit', async ({ server, assistant, state }) => {
  const cards = await Cards.connect();
  const agentUid = (await cards.get(assistant.agent)).metadata.uid as string;
  const dir = mkdtempSync(join(tmpdir(), 'wyrd-service-charts-'));
  // Two releases of one Service declaring the same agent and one stat chart counting its spans, offset by a typed variable.
  const release = async (version: string) => {
    const file = join(dir, `chart-desk-${version}.yaml`);
    writeFileSync(
      file,
      [
        'apiVersion: wyrd/v1',
        'kind: Service',
        `metadata: {name: chart-desk, version: ${version}}`,
        'spec:',
        '  service_type: agent',
        '  components:',
        '    - alias: agent',
        `      ref: {kind: Agent, name: ${assistant.agent.name}, version: ${assistant.agent.version}}`,
        '  charts:',
        '    - name: span-count',
        '      title: Spans recorded',
        '      chart:',
        '        visualization: {type: stat, y: spans}',
        '        query: {inline: {sql: "WITH s AS (SELECT span_id FROM bifrost.traces.spans) SELECT count(*) + $1 AS spans FROM s", parameters: [{binding: variable, name: offset, value_type: integer, default: 0}]}}',
        ''
      ].join('\n')
    );
    return declared(await cards.declareFromPath(file)).uid;
  };
  const first = await release('1.0.0');
  const second = await release('2.0.0');
  // Each release exports one trace: an ok 100 ms server root, a failing 300 ms consumer child and a failing internal
  // child. The family's operations are the two roots and two consumers, half of them errors; its spans are all six.
  // The assistant's own trace carries another Service name, so no chart-desk chart counts it.
  const { key } = await runtimeAccount({ kind: 'Service', name: 'chart-desk' });
  for (const uid of [first, second])
    await exportServiceTrace(server, key, uid, agentUid, [
      { kind: 2, code: 0, ms: 100 },
      { kind: 5, code: 2, ms: 300 },
      { kind: 1, code: 2, ms: 50 }
    ]);
  await exportServiceTrace(server, assistant.key, assistant.service.uid, agentUid);
  await failedAnswer(state);
  server.flushBifrost();

  const tenant = 'test-tenant-1';
  buildUi();
  const tap = await analyticsTap(server.baseUrl);
  const bff = await startBff(tap.url);
  const browser = await chromium.launch();
  const analytics = await Analytics.connect();
  try {
    const page = await signIn(browser, bff.url, tenant, server.apiKey);
    const charts = (version: string, name = 'chart-desk') => `${bff.url}/t/${tenant}/cards/detail?${new URLSearchParams({ kind: 'Service', name, version, tab: 'charts' })}`;
    const declaredStat = (on: Page) => on.getByRole('region', { name: 'Declared charts' }).locator('[data-chart="span-count"] .stat');
    const familyCharts = (on: Page) => on.getByRole('region', { name: 'Family charts' }).locator('section.chart');
    const titles = (on: Page) => familyCharts(on).evaluateAll((each) => each.map((chart) => chart.getAttribute('aria-label')));
    const reads = () => server.bifrostReadDecisionCount();
    /** A panel's result column by name, as the server answered it. */
    const column = (answer: DashboardAnswer, panel: string, name: string) => {
      const result = answer.panels.find((each) => each.id === panel)?.outcome.result;
      const at = result?.columns.findIndex((each) => each.name === name) ?? -1;
      return (result?.rows ?? []).map((row) => row[at]);
    };

    // S03a: an unsaved family runs its declared chart and then its four starters, each over the Service name in every
    // version: five Bifrost statements in two executions.
    tap.take();
    tap.answers();
    let before = reads();
    await page.goto(charts('1.0.0'));
    await expect.poll(() => declaredStat(page).textContent()).toBe('6');
    await expect.poll(() => familyCharts(page).count()).toBe(4);
    expect(reads() - before).toBe(5);
    expect(tap.take()).toEqual(['POST /v1/analytics/dashboards/execute', 'POST /v1/analytics/dashboards/execute']);
    expect(await page.getByLabel('Population').textContent()).toBe('every chart: service_name = chart-desk · every version');
    expect(await page.getByRole('heading', { name: 'Starter charts' }).count()).toBe(1);
    expect(await titles(page)).toEqual(['Operations · per second', 'Errors · % of operations', 'Duration · p50, p95, p99', 'Verification outcomes · by completion']);
    const startersOf = (answers: DashboardAnswer[]) => answers.find((answer) => answer.panels.some((panel) => panel.id === 'duration')) as DashboardAnswer;
    const starters = startersOf(tap.answers());
    // Every point is binned from the range start, at most 200 per series.
    const width = Date.parse(starters.range.to) - Date.parse(starters.range.from);
    const bucket = (() => {
      const [, amount, unit] = /^(\d+)\s*([a-z]+)$/.exec(starters.bucket.trim()) ?? [];
      const unitMs: Record<string, number> = { s: 1_000, second: 1_000, seconds: 1_000, m: 60_000, min: 60_000, minute: 60_000, minutes: 60_000, h: 3_600_000, hour: 3_600_000, hours: 3_600_000, d: 86_400_000, day: 86_400_000, days: 86_400_000 };
      return Number(amount) * unitMs[unit];
    })();
    expect(bucket, `bucket ${starters.bucket}`).toBeGreaterThan(0);
    expect(width / bucket).toBeLessThanOrEqual(200);
    for (const panel of ['operations', 'errors', 'duration'])
      for (const at of column(starters, panel, 'at')) expect((Date.parse(String(at)) - Date.parse(starters.range.from)) % bucket).toBe(0);
    // Operations per second times the bucket's seconds is the four operations; half of them recorded ERROR.
    expect(column(starters, 'operations', 'operations_per_second').reduce((sum: number, each) => sum + Number(each) * (bucket / 1_000), 0)).toBeCloseTo(4, 6);
    expect(column(starters, 'errors', 'error_rate_percent').map(Number)).toEqual([50]);
    // Durations are approximate percentiles of the operations, in milliseconds: 100 ms and 300 ms ones, never the 50 ms child.
    const [p50, p95, p99] = ['p50_ms', 'p95_ms', 'p99_ms'].map((name) => Number(column(starters, 'duration', name)[0]));
    expect(p50).toBeGreaterThanOrEqual(100);
    expect(p50).toBeLessThanOrEqual(p95);
    expect(p95).toBeLessThanOrEqual(p99);
    expect(p99).toBeLessThanOrEqual(300);
    // No execution has completed for this Service: the outcome chart is honestly empty, not zero.
    expect(column(starters, 'verification', 'executions')).toEqual([]);
    expect(await page.getByRole('region', { name: 'Verification outcomes · by completion' }).textContent()).not.toMatch(/\b0\b executions/);

    // The same family reads the same, from any version.
    await page.goto(charts('2.0.0'));
    await expect.poll(() => declaredStat(page).textContent()).toBe('6');
    tap.take();
    tap.answers();

    // S03b: + New chart keeps the starters: the family's first change saves them as its layout and adds the chart.
    await page.getByRole('button', { name: '+ New chart' }).click();
    const editor = page.getByRole('complementary', { name: 'Edit chart' });
    await editor.getByLabel('Title').fill('Family spans');
    // Opening and filling the editor reads nothing; its one Preview runs the edited chart once over the family.
    expect(tap.take()).toEqual([]);
    before = reads();
    await editor.getByRole('button', { name: 'Preview' }).click();
    await expect.poll(() => editor.getByRole('region', { name: 'Family spans' }).locator('svg').count()).toBeGreaterThan(0);
    expect(reads() - before).toBe(1);
    expect(tap.take().map((request) => request.split('?')[0])).toEqual(['POST /v1/analytics/execute']);
    await editor.getByRole('button', { name: 'Save to the chart-desk family' }).click();
    await expect.poll(() => page.getByRole('status').filter({ hasText: 'Saved “Family spans” to the chart-desk family.' }).count()).toBe(1);
    await expect.poll(() => familyCharts(page).count()).toBe(5);
    expect(tap.take()).toEqual(['POST /v1/analytics/assets', 'POST /v1/analytics/assets', 'POST /v1/analytics/dashboards/execute']);

    // Removing a chart saves the family layout as a new revision without it; every version shows the result.
    await page.getByRole('button', { name: 'Remove Errors · % of operations' }).click();
    await expect.poll(() => page.getByRole('status').filter({ hasText: 'Removed “Errors · % of operations” from the chart-desk family\'s charts.' }).count()).toBe(1);
    await expect.poll(() => familyCharts(page).count()).toBe(4);
    tap.take();
    before = reads();
    await page.goto(charts('1.0.0'));
    await expect.poll(() => titles(page)).toEqual(['Operations · per second', 'Duration · p50, p95, p99', 'Verification outcomes · by completion', 'Family spans']);
    expect(await page.getByRole('heading', { name: 'Saved to the chart-desk family · 4' }).count()).toBe(1);
    // A saved layout runs in the one execution beside the declared chart: no starters behind it.
    expect(reads() - before).toBe(5);
    expect(tap.take()).toEqual(['POST /v1/analytics/dashboards/execute']);
    const family = (await analytics.list({ kind: 'dashboard' })).assets;
    expect(family.map((asset) => asset.title)).toEqual(['chart-desk charts']);

    // S03d: Open in Query carries the chart's exact SQL and binds and the family population, and reports it when run.
    await page.getByRole('region', { name: 'Operations · per second' }).getByRole('button', { name: /Open in Query/ }).click();
    await page.waitForURL((url) => url.pathname.endsWith('/query'));
    const opened = new URL(page.url()).searchParams;
    expect(opened.get('service_name')).toBe('chart-desk');
    expect(opened.get('sql')).toContain('bifrost.traces.spans');
    expect(JSON.parse(opened.get('params') ?? '[]')).toHaveLength(4);
    await page.getByRole('button', { name: /^▶ Run/ }).click();
    await expect.poll(() => page.getByLabel('Population').getByRole('status').textContent()).toBe('service_name = chart-desk · every version');
    // Saving it keeps its exact SQL and binds; reopened over the family, it restores both and runs over the same population.
    const openedSql = opened.get('sql') as string;
    const openedParams = JSON.parse(opened.get('params') ?? '[]') as unknown[];
    const save = page.getByRole('form', { name: 'Save' });
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await save.getByLabel('Title').fill('Family operations');
    await save.getByRole('button', { name: 'Save query' }).click();
    await expect.poll(() => save.getByRole('status').textContent()).toBe('Saved Family operations · query revision 1');
    const savedId = new URL(page.url()).searchParams.get('asset') as string;
    expect((await analytics.get(savedId)).definition).toEqual({
      kind: 'query',
      spec: { sql: openedSql, parameters: openedParams.map((value, at) => ({ binding: 'variable', name: `p${at + 1}`, value_type: expect.any(String), default: value })) }
    });
    await page.goto(`${bff.url}/t/${tenant}/query?${new URLSearchParams({ asset: savedId, service_name: 'chart-desk' })}`);
    expect(await page.getByRole('textbox', { name: 'SQL' }).inputValue()).toBe(openedSql);
    for (const [at, value] of openedParams.entries()) expect(await page.getByLabel(`Bind $${at + 1}`, { exact: true }).inputValue()).toBe(String(value));
    // SQL naming another Service still reads only this family: the assistant's spans stay outside it.
    await page.getByRole('textbox', { name: 'SQL' }).fill("SELECT count(*) AS spans FROM bifrost.traces.spans WHERE service_name = 'assistant'");
    await page.getByRole('button', { name: /^▶ Run/ }).click();
    await expect.poll(() => page.getByRole('region', { name: 'Query rows' }).getByRole('row').nth(1).textContent(), { timeout: 30_000 }).toMatch(/^1\s*0$/);

    // S03c: a principal who may read and edit only release 1.0.0 gains no family data or edit: the tab is refused.
    const version = { card: { version: { kind: 'Service', name: 'chart-desk', uid: first } } };
    const narrow = server.scopedApiKey('ui_charts_version_editor', [
      { resource: 'cards', action: 'read', scope: version },
      { resource: 'cards', action: 'write', scope: version },
      'bifrost_query:read'
    ]);
    const versionOnly = await signIn(browser, bff.url, tenant, narrow);
    await versionOnly.goto(charts('1.0.0'));
    // The server's family refusal reaches the browser as the safe not-found problem, in place of every family chart.
    await expect.poll(() => versionOnly.locator('main').textContent()).toContain('WYRD_SPEC_404_NOT_FOUND');
    expect(await familyCharts(versionOnly).count()).toBe(0);
    expect(await declaredStat(versionOnly).count()).toBe(0);
    await versionOnly.close();

    // The verification starter counts each execution of the Service name by its completion, queued ones included.
    tap.answers();
    await page.goto(charts(assistant.service.version, 'assistant'));
    await expect.poll(() => familyCharts(page).count()).toBe(4);
    const assistantStarters = startersOf(tap.answers());
    expect(column(assistantStarters, 'verification', 'verdict')).toContain('failed');

    // S05a: editing a declared chart registers the next minor version with it changed; the edited release is untouched.
    // A preview of a mismatched mapping reports the drift and changes nothing.
    await page.goto(charts('2.0.0'));
    await page.getByRole('button', { name: 'Edit Spans recorded' }).click();
    await editor.getByLabel('y', { exact: true }).fill('missing');
    await editor.getByRole('button', { name: 'Preview' }).click();
    await expect.poll(() => editor.getByRole('region', { name: 'Spans recorded' }).textContent()).toContain('y column "missing" is not in the result');
    // New SQL would drop the typed `offset` binding, which this editor cannot declare: the save is refused.
    await editor.getByLabel('y', { exact: true }).fill('spans');
    await editor.getByLabel('SQL').fill('SELECT count(*) + $1 AS spans FROM bifrost.traces.spans');
    expect(await editor.getByRole('note').filter({ hasText: 'which this editor cannot declare' }).count()).toBe(1);
    await editor.getByRole('button', { name: 'Save chart → registers chart-desk v2.1.0' }).click();
    await expect.poll(() => page.getByRole('alert').textContent()).toContain('This chart binds typed variables');
    // A title-only edit keeps the typed binding.
    await page.goto(charts('2.0.0'));
    await page.getByRole('button', { name: 'Edit Spans recorded' }).click();
    expect(await editor.locator('dl.binds').textContent()).toContain('offset: integer = 0 · declared');
    await editor.getByLabel('Title').fill('Spans in this release');
    await editor.getByRole('button', { name: 'Save chart → registers chart-desk v2.1.0' }).click();
    await page.waitForURL((url) => url.searchParams.get('version') === '2.1.0' && url.searchParams.get('tab') === 'charts');
    await expect.poll(() => page.getByRole('region', { name: 'Declared charts' }).getByRole('button', { name: 'Edit Spans in this release' }).count()).toBe(1);
    // The new version reads the same family: every chart-desk span.
    await expect.poll(() => declaredStat(page).textContent()).toBe('6');
    const declaredIn = async (v: string) => ((await cards.get({ kind: 'Service', name: 'chart-desk', version: v })).spec as CardTypes.ServiceSpec).charts ?? [];
    const [older, newer] = [await declaredIn('2.0.0'), await declaredIn('2.1.0')];
    expect([older.map((chart) => chart.title), newer.map((chart) => chart.title)]).toEqual([['Spans recorded'], ['Spans in this release']]);
    expect(newer[0].chart.query).toEqual(older[0].chart.query);

    await checkLayout(page, charts('1.0.0'), 'service-charts');
    await checkLayout(page, charts('2.0.0'), 'service-charts-editor', async (on) => {
      await on.getByRole('button', { name: 'Edit Spans recorded' }).click();
      await on.getByRole('complementary', { name: 'Edit chart' }).getByRole('button', { name: 'Preview' }).click();
      await on.getByRole('complementary', { name: 'Edit chart' }).getByRole('region', { name: 'Spans recorded' }).waitFor();
    });

    // Removing every remaining chart saves an empty layout, which stays empty: the starters never return behind it.
    await page.goto(charts('1.0.0'));
    for (const title of ['Operations · per second', 'Duration · p50, p95, p99', 'Verification outcomes · by completion', 'Family spans']) {
      await page.getByRole('button', { name: `Remove ${title}` }).click();
      await expect.poll(() => page.getByRole('status').filter({ hasText: `Removed “${title}”` }).count()).toBe(1);
    }
    tap.take();
    before = reads();
    await page.goto(charts('1.0.0'));
    await expect.poll(() => page.locator('main').textContent()).toContain("The chart-desk family's saved layout has no charts.");
    expect(await familyCharts(page).count()).toBe(0);
    expect(reads() - before).toBe(1);
    expect(tap.take()).toEqual(['POST /v1/analytics/dashboards/execute']);

    // Cancel on the family path: the server stops the execution and the next Run answers.
    await page.goto(`${bff.url}/t/${tenant}/query?${new URLSearchParams({ service_name: 'chart-desk' })}`);
    const bifrost = await Bifrost.connect();
    // A family query may read only tables carrying service_name, so no recursive CTE here: the family's six spans
    // joined with themselves fourteen times are 6^14 rows, far longer than this test runs.
    const slow = `SELECT count(*) AS steps FROM ${Array.from({ length: 14 }, (_, at) => `bifrost.traces.spans s${at}`).join(', ')}`;
    await page.getByRole('textbox', { name: 'SQL' }).fill(slow);
    await page.getByRole('button', { name: /^▶ Run/ }).click();
    let executing: string | undefined;
    await expect
      .poll(async () => {
        executing = (await bifrost.running()).find((query) => query.state === 'admitted' || query.state === 'running')?.requestId;
        return executing;
      }, { timeout: 30_000 })
      .toBeDefined();
    await page.getByRole('button', { name: '■ Cancel' }).click();
    await expect.poll(() => page.getByRole('status').filter({ hasText: 'Cancelled; no result was kept.' }).count()).toBe(1);
    await expect.poll(async () => (await bifrost.running()).some((query) => query.requestId === executing), { timeout: 30_000 }).toBe(false);
    await page.getByRole('textbox', { name: 'SQL' }).fill('SELECT count(*) AS spans FROM bifrost.traces.spans');
    await page.getByRole('button', { name: /^▶ Run/ }).click();
    await expect.poll(() => page.getByRole('region', { name: 'Query rows' }).getByRole('row').nth(1).textContent(), { timeout: 30_000 }).toMatch(/^1\s*6$/);
  } finally {
    await browser.close();
    bff.stop();
    tap.stop();
  }
});

judged('Model and Data pages show their declaration and link to the records naming that exact version, reading no telemetry or results', async ({ server, assistant }) => {
  // Naming `assistant` declares the Service whose Model and Data these pages read.
  const cards = await Cards.connect();
  const model = await cards.get({ kind: 'Model', name: 'latency-model', version: '1.0.0' });
  const data = await cards.get({ kind: 'Data', name: 'latency-baseline', version: '1.0.0' });
  const modelUid = model.metadata.uid as string;

  const tenant = 'test-tenant-1';
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await signIn(browser, bff.url, tenant, server.apiKey);
    const queries: string[] = [];
    page.on('request', (request) => {
      if (new URL(request.url()).pathname === '/v1/query') queries.push(request.url());
    });
    const detail = (kind: 'Model' | 'Data', name: string) => `${bff.url}/t/${tenant}/cards/detail?${new URLSearchParams({ kind, name, version: '1.0.0' })}`;
    const text = async (name: string | RegExp) => (await page.getByRole('region', { name }).innerText()).replace(/\s+/g, ' ');
    const range = (href: string | null) => {
      const url = new URL(href ?? '', bff.url);
      return { path: url.pathname, where: JSON.parse(url.searchParams.get('where') ?? '[]'), span: Date.parse(url.searchParams.get('to') ?? '') - Date.parse(url.searchParams.get('from') ?? '') };
    };

    // The Model's declared interface and artifacts, and links to the records naming this exact version.
    await page.goto(detail('Model', 'latency-model'));
    await expect.poll(() => page.getByRole('region', { name: 'Signature' }).count()).toBe(1);
    const signature = (await page.getByRole('region', { name: 'Signature' }).innerText()).replace(/\s+/g, ' ');
    expect(signature).toMatch(/INPUTS · 1 latency float64 assistant\.LatencyModel loader_module · loader_class OUTPUTS · 1 score float64/i);
    expect(await text(/^Interface/)).toContain('Custom 0.1.0 · task Other');
    expect(await page.getByRole('region', { name: /^Drift|^Telemetry/ }).count()).toBe(0);
    const verify = range(await page.getByRole('region', { name: /^Verification/ }).getByRole('link', { name: 'Results in Verify' }).getAttribute('href'));
    expect(verify).toEqual({ path: `/t/${tenant}/verify`, where: [{ column: 'subject_card_uid', value: modelUid }], span: 30 * 86_400_000 });
    const observe = range(await page.getByRole('link', { name: 'Open in Observe ↗' }).getAttribute('href'));
    expect(observe).toEqual({ path: `/t/${tenant}/observe`, where: [{ column: 'subject_card_uid', value: modelUid }], span: 6 * 3_600_000 });
    const artifacts = page.getByRole('region', { name: /^Artifacts/ });
    expect((await artifacts.locator('tbody tr').innerText()).replace(/\s+/g, ' ')).toMatch(/^latency-model\.bin application\/octet-stream sha256 \S+ ⧉ /);
    expect(await artifacts.getByRole('button', { name: 'Copy sha256 of latency-model.bin' }).count()).toBe(1);
    // Download returns the exact version's bytes through the session.
    const download = artifacts.getByRole('link', { name: 'Download' });
    const href = new URL((await download.getAttribute('href')) ?? '', bff.url);
    expect(Object.fromEntries(href.searchParams)).toEqual({ uid: modelUid, path: 'latency-model.bin' });
    const bytes = await page.request.get(href.toString());
    expect(bytes.status()).toBe(200);
    expect(Buffer.from(await bytes.body()).equals(readFileSync(fixture('cards/verify_in_real_time/latency-model.bin')))).toBe(true);
    expect(bytes.headers()['content-disposition']).toContain('latency-model.bin');
    // A file the version does not hold is the server's not-found, never another file.
    const missing = await page.request.get(`${bff.url}/t/${tenant}/cards/artifact?${new URLSearchParams({ uid: modelUid, path: 'missing.bin' })}`);
    expect(missing.status()).toBe(404);
    expect(((await missing.json()) as { code: string }).code).toMatch(/^WYRD_/);
    // Metadata shows the Model's declared facts and only the server rows its design names.
    const terms = async (where: Page) => (await where.getByRole('region', { name: 'Metadata' }).locator('dt').allTextContents()).map((term) => term.trim());
    expect(await terms(page)).toEqual(['interface', 'task', 'spec hash', 'updated']);
    const aside = page.locator('aside').last();
    expect(await aside.getByRole('link', { name: /^component of Service\/assistant@1\.0\.0/ }).count()).toBe(1);
    expect((await aside.innerText()).replace(/\s+/g, ' ')).toContain('interface Custom 0.1.0 task Other');

    // The Data page shows its schema and declaration; its Verifiers are in Relationships.
    await page.goto(detail('Data', 'latency-baseline'));
    await expect.poll(async () => (await page.locator('tr[data-column="latency"]').innerText()).replace(/\s+/g, ' ')).toBe('latency float64');
    expect(await page.locator('[data-feature], .chart').count()).toBe(0);
    expect(await text('Declared')).toContain('none declared · file-backed Parquet');
    expect(await page.locator('aside').last().getByRole('link', { name: /^used by Verifier\/latency-drift@1\.0\.0/ }).count()).toBe(1);
    expect((await page.locator('aside').last().innerText()).replace(/\s+/g, ' ')).toMatch(/interface Parquet · Snappy rows 100 · spec\.stats columns 2 · spec\.stats bytes 1,213 · spec\.stats sha256 \S+…\S+ ⧉ artifact data\/data\.parquet$/);
    expect(await page.locator('aside').last().locator(`[title="${(data.spec as { stats: { sha256: string } }).stats.sha256}"]`).count()).toBe(1);
    // Data's Metadata is its declared facts only, and it has no Observe or Query action.
    expect((await terms(page)).filter((term) => ['labels', 'spec hash', 'artifact hash', 'updated', 'message', 'origin'].includes(term))).toEqual([]);
    expect(await page.getByRole('link', { name: /Open in (Observe|Query)/ }).count()).toBe(0);
    // Neither Overview read telemetry or results.
    expect(queries).toEqual([]);

    // Versions and YAML stay on this exact Data version.
    await page.getByRole('navigation', { name: 'latency-baseline sections' }).getByRole('link', { name: /^Versions/ }).click();
    await expect.poll(() => page.locator('main').textContent()).toContain('1.0.0');
    await page.goto(detail('Data', 'latency-baseline'));
    await page.getByRole('navigation', { name: 'latency-baseline sections' }).getByRole('link', { name: 'YAML', exact: true }).click();
    await expect.poll(() => page.locator('main').textContent()).toContain('name: latency-baseline');

    await checkLayout(page, detail('Model', 'latency-model'), 'model');
    await checkLayout(page, detail('Data', 'latency-baseline'), 'data');

    // A reader of Cards only sees the whole Overview; a reader of Bifrost only sees the refusal.
    const cardsOnly = await signIn(browser, bff.url, tenant, server.scopedApiKey('ui_model_cards_only', ['cards:read']));
    await cardsOnly.goto(detail('Model', 'latency-model'));
    await expect.poll(() => cardsOnly.getByRole('region', { name: /^Artifacts/ }).textContent()).toContain('latency-model.bin');
    expect(await cardsOnly.getByRole('region', { name: 'Signature' }).textContent()).toContain('assistant.LatencyModel');
    expect(await cardsOnly.locator('main').textContent()).not.toMatch(/WYRD_\w+_403/);
    await cardsOnly.close();
    const queryOnly = await signIn(browser, bff.url, tenant, server.scopedApiKey('ui_model_query_only', ['bifrost_query:read']));
    await queryOnly.goto(detail('Model', 'latency-model'));
    // Without Cards read the page names the refusal and draws nothing of the Card.
    await expect.poll(() => queryOnly.locator('main').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    // Its download of the same file is refused by the server's Card read, with no bytes.
    const denied = await queryOnly.request.get(href.toString());
    expect(denied.status()).toBe(403);
    expect(((await denied.json()) as { code: string }).code).toBe('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(await queryOnly.getByRole('region', { name: /^Artifacts/ }).count()).toBe(0);
    await queryOnly.close();
  } finally {
    await browser.close();
    bff.stop();
  }
});

/**
 * A Prometheus-compatible backend for two replicas, `wyrd-a` and `wyrd-b`,
 * answering `api/v1/query_range` by the registered query it is sent. Each
 * answer's labels are the panel's closed dimensions; process metrics are not
 * scraped, so those charts show their absent state. `fail` makes every call
 * fail, as a backend outage does. `queries` records each query text.
 */
async function startFakePrometheus() {
  const queries: string[] = [];
  let fail = false;
  const REPLICAS = ['wyrd-a', 'wyrd-b'];
  const GIB = 2 ** 30;
  const server = createHttpServer((req, res) => {
    let body = '';
    req.on('data', (chunk) => (body += chunk));
    req.on('end', () => {
      const form = new URLSearchParams(body);
      const query = form.get('query') ?? '';
      queries.push(query);
      if (fail || req.url !== '/api/v1/query_range') {
        res.writeHead(fail ? 503 : 404).end();
        return;
      }
      const [start, end, step] = ['start', 'end', 'step'].map((key) => Number(form.get(key)));
      const only = /replica="([^"]+)"/.exec(query)?.[1];
      const replicas = only ? REPLICAS.filter((replica) => replica === only) : REPLICAS;
      const values = (base: number) => {
        const out: [number, string][] = [];
        for (let t = start, i = 0; t <= end; t += step, i += 1) out.push([t, String(base * (1 + (i % 3) / 10))]);
        return out;
      };
      const series = (metric: Record<string, string>, base: number) => ({ metric, values: values(base) });
      const perReplica = (base: number, extra: Record<string, string> = {}) => replicas.map((replica) => series({ replica, ...extra }, base * (REPLICAS.indexOf(replica) + 1)));
      let result: { metric: Record<string, string>; values: [number, string][] }[];
      if (query.includes('process_')) result = [];
      else if (query.startsWith('histogram_quantile') || query.includes('histogram_quantile'))
        result = ['0.5', '0.95', '0.99'].filter((quantile) => query.includes(`"quantile", "${quantile}"`)).flatMap((quantile) => perReplica(quantile === '0.5' ? 0.04 : 0.3, { quantile }));
      else if (query.includes('governed_used')) result = perReplica(3 * GIB);
      else if (query.includes('kind="managed"')) result = replicas.map((replica) => series({ replica }, 12 * GIB));
      else if (query.includes('acquisitions_total')) result = [series({ result: 'refused' }, 0.2)];
      else if (query.includes('"pool"'))
        result = ['memtable', 'immutable_memtable', 'staging', 'resources'].map((pool, i) => series({ pool }, (i + 1) * 0.5 * GIB));
      else if (query.includes('wyrd_verification_queue_depth')) result = [series({ status: 'queued' }, 6), ...perReplica(2)];
      else if (query.includes('run_failures_total')) result = [series({ outcome: 'timeout' }, 3)];
      else if (query.includes('bifrost_gate_rejections_total')) result = [series({ reason: 'memory' }, 2), series({ reason: 'maintenance_failure' }, 1)];
      else if (query.includes('wyrd_gateway_provider_failures_total')) result = [series({ class: 'upstream' }, 4), series({ class: 'credential' }, 1)];
      else if (query.startsWith('sum by (replica, operation)')) result = replicas.flatMap((replica) => [series({ replica, operation: 'write' }, 20), series({ replica, operation: 'query' }, 6)]);
      else if (query.startsWith('sum by (replica, outcome)')) result = replicas.flatMap((replica) => [series({ replica, outcome: 'ok' }, 4.5), series({ replica, outcome: 'error' }, 0.25)]);
      else if (query.startsWith('sum by (operation)')) result = [series({ operation: 'write' }, 40), series({ operation: 'query' }, 12)];
      else if (query.startsWith('sum by (outcome)')) result = [series({ outcome: 'ok' }, 9), series({ outcome: 'error' }, 0.5)];
      else if (query.startsWith('sum(')) result = [series({}, 3)];
      else if (query.startsWith('max by (replica, role) (up')) result = replicas.map((replica) => series({ replica, role: 'server' }, 1));
      else result = perReplica(25);
      res.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify({ status: 'success', data: { resultType: 'matrix', result } }));
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as { port: number };
  return {
    url: `http://127.0.0.1:${port}/`,
    queries,
    fail: (next: boolean) => (fail = next),
    stop: () => server.close()
  };
}

const prometheus = process.env.WYRD_UI_INTEGRATION ? await startFakePrometheus() : { url: 'http://127.0.0.1:9/', queries: [] as string[], fail: (_: boolean) => {}, stop: () => {} };
/** A deployment that keeps its own server traces and reads fleet history from the fake Prometheus. */
const withTelemetry = serverTest({ googleIssuer: google.issuer, perTest: true, selfCollectServerTraces: true, platformMetricsUrl: prometheus.url });

/**
 * A platform administrator reads how the servers are running on
 * Performance: every section draws served series per replica or summed, the
 * range and replica live in the URL and apply to every chart, a visible page
 * rereads every 15 seconds and a hidden one waits, the slowest recent traces
 * open the platform trace view with platform spans only, a failing backend
 * shows its problem in each panel while traces stay readable, and a
 * withdrawn permission shows the refusal and reads nothing.
 */
withTelemetry('a platform administrator reads Performance and opens a platform trace', async ({ server }) => {
  const api = await platformApi(server.baseUrl, server.initializePlatformRoot());
  await registerOperator(api, 'ops-oncall', OPERATOR_PASSWORD);
  buildUi();
  const bff = await startBff(server.baseUrl);
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    await consoleSignIn(page, bff.url, 'ops-oncall', OPERATOR_PASSWORD);
    const nav = page.getByRole('navigation', { name: 'Destinations' });
    expect((await nav.getByRole('link').allTextContents()).map((label) => label.trim())).toEqual(['Overview', 'Workspaces', 'Sign-in providers', 'Mail', 'Admins', 'Stored secrets', 'Performance']);
    await nav.getByRole('link', { name: 'Workspaces' }).click();
    await page.waitForURL(`${bff.url}/platform/ui/workspaces`);
    await nav.getByRole('link', { name: 'Performance' }).click();
    await page.waitForURL(`${bff.url}/platform/ui/performance`);
    expect(await page.getByRole('heading', { level: 1 }).textContent()).toBe('Performance');

    // Overview: both replicas at their latest sample, the fleet live, and in-use memory against the shared plan.
    expect(await page.getByTestId('perf-freshness').textContent()).toContain('Live');
    const replicas = page.locator('[role="region"][aria-label="Replicas"]');
    expect(await replicas.locator('tbody tr td:first-child').allTextContents()).toEqual(['wyrd-a', 'wyrd-b']);
    expect(await replicas.locator('[data-metric="memory"]').allTextContents()).toEqual(['3.0 GiB of 12 GiB', '6.0 GiB of 12 GiB']);
    const memory = page.getByRole('img', { name: /^Managed memory in use, GiB/ });
    expect(await memory.getAttribute('aria-label')).toBe('Managed memory in use, GiB. wyrd-a: latest 3.0; wyrd-b: latest 6.0');
    expect(await page.getByText('Plan, 12 GiB').count()).toBeGreaterThan(0);
    await expectScrollRegion(page, 'Replicas');
    expect(prometheus.queries.some((query) => query.includes('"0.99"')), 'no chart draws p99').toBe(false);

    // One replica applies to every chart: percentiles become that replica's p50 and p95.
    prometheus.queries.length = 0;
    await page.getByRole('combobox', { name: 'Replica' }).selectOption('wyrd-b');
    await page.waitForURL(`${bff.url}/platform/ui/performance?replica=wyrd-b`);
    await expect.poll(() => memory.getAttribute('aria-label')).toBe('Managed memory in use, GiB. wyrd-b: latest 6.0');
    expect(await replicas.locator('tr.selected td:first-child').textContent()).toBe('wyrd-b');
    await page.getByRole('navigation', { name: 'Performance sections' }).getByRole('link', { name: 'Bifrost' }).click();
    await page.waitForURL(/section=bifrost/);
    expect(new URL(page.url()).searchParams.get('replica')).toBe('wyrd-b');
    const gate = page.getByRole('img', { name: /^Gate request duration/ });
    expect(await gate.getAttribute('aria-label')).toMatch(/^Gate request duration, seconds\. p50: latest \d+ ms; p95: latest \d+ ms$/);
    expect(await page.locator('[role="region"][aria-label="Bifrost refusals and failures"] tbody').textContent()).toContain('Maintenance task failures');
    // The range sets every panel's window; the 7-day range asks for four-hour steps.
    await page.getByRole('navigation', { name: 'Range' }).getByRole('link', { name: '7 days' }).click();
    await page.waitForURL(/range=7d/);
    expect(await page.getByRole('navigation', { name: 'Range' }).getByRole('link', { name: '7 days' }).getAttribute('aria-current')).toBe('true');

    // Memory names its pools; process metrics this scrape lacks say so instead of drawing zero.
    await page.getByRole('navigation', { name: 'Performance sections' }).getByRole('link', { name: 'Memory' }).click();
    await page.waitForURL(/section=memory/);
    expect(await page.locator('[role="region"][aria-label="Memory by pool"] tbody tr td:first-child').allTextContents()).toEqual(['Active memtable', 'Immutable memtable', 'Staging, live', 'Bifrost resources']);
    // Each pool's peak is the server's one range peak read, not a figure of the drawn samples.
    expect(prometheus.queries.some((query) => query.startsWith('max_over_time(('))).toBe(true);
    expect(await page.locator('[role="region"][aria-label="Memory by pool"] tbody tr td:nth-child(3)').allTextContents()).not.toContain('—');
    expect(await page.getByText('Process metrics not collected').count()).toBe(2);
    for (const section of ['Verification', 'Gateway']) {
      await page.getByRole('navigation', { name: 'Performance sections' }).getByRole('link', { name: section }).click();
      await page.waitForURL(new RegExp(`section=${section.toLowerCase()}`));
      expect(await page.locator('.grid2 .card').count()).toBeGreaterThanOrEqual(2);
      expect(await page.getByRole('alert').count()).toBe(0);
    }
    expect(await page.locator('[role="region"][aria-label="Gateway failures by adapter"] tbody').textContent()).toContain('Credential resolution');

    // A visible page rereads every 15 seconds; a hidden one waits.
    await page.goto(`${bff.url}/platform/ui/performance?section=memory`);
    const reads = () => prometheus.queries.length;
    let before = reads();
    // The reread's data answers only once every panel read has finished.
    await page.waitForResponse((response) => response.url().includes('/platform/ui/performance/__data.json'), { timeout: 25_000 });
    expect(reads()).toBeGreaterThan(before);
    await page.evaluate(() => {
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
      document.dispatchEvent(new Event('visibilitychange'));
    });
    before = reads();
    await page.waitForTimeout(20_000);
    expect(reads(), 'a hidden page reads nothing').toBe(before);

    // The slowest recent traces open in the platform console with platform spans only.
    await page.goto(`${bff.url}/platform/ui/performance?section=memory`);
    await expect
      .poll(
        async () => {
          server.flushBifrost();
          await page.reload();
          return page.getByTestId('platform-trace').count();
        },
        { timeout: 60_000 }
      )
      .toBeGreaterThan(0);
    const durations = await page.locator('[role="region"][aria-label="Slowest recent traces"] tbody td.num').allTextContents();
    expect(durations.length).toBeLessThanOrEqual(5);
    const trace = page.getByTestId('platform-trace').first();
    const traceId = (await trace.textContent())!.trim();
    await trace.click();
    await page.waitForURL(`${bff.url}/platform/ui/traces/${traceId}`);
    expect(await page.getByRole('heading', { level: 1 }).textContent()).toBe(`Trace ${traceId}`);
    expect(await page.getByRole('note').first().textContent()).toContain('platform spans only');
    expect(await page.getByRole('alert').count()).toBe(0);
    expect(await page.getByRole('treeitem').count()).toBeGreaterThan(0);
    await captureAdmin(page, `${bff.url}/platform/ui`, [`traces/${traceId}`], 'perf', [1440, 390]);
    await page.getByRole('link', { name: 'Back to Performance' }).click();
    await page.waitForURL(`${bff.url}/platform/ui/performance`);
    await page.goto(`${bff.url}/platform/ui/traces/00000000000000000000000000000001`);
    expect(await page.getByRole('alert').textContent()).toContain('WYRD_SPEC_404_NOT_FOUND');

    await captureAdmin(page, `${bff.url}/platform/ui`, ['performance', 'performance?section=memory', 'performance?section=verification', 'performance?section=bifrost', 'performance?section=gateway', 'performance?replica=wyrd-a'], 'perf', [1440, 390]);

    // A failing backend shows its problem in each panel; the traces source stays readable.
    prometheus.fail(true);
    await page.goto(`${bff.url}/platform/ui/performance?section=memory&range=1h`);
    expect(await page.getByRole('alert').count()).toBeGreaterThan(1);
    expect(await page.getByRole('alert').first().textContent()).toContain('WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE');
    expect(await page.getByTestId('platform-trace').count()).toBeGreaterThan(0);
    prometheus.fail(false);

    // Withdrawing the permission refuses the very next read; nothing else is read.
    server.withdrawPlatformPermission('platform_telemetry');
    prometheus.queries.length = 0;
    await page.goto(`${bff.url}/platform/ui/performance`);
    expect(await page.getByTestId('perf-denied').textContent()).toContain("You can't view platform performance");
    expect(await page.getByTestId('perf-denied').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(prometheus.queries).toEqual([]);
    await captureAdmin(page, `${bff.url}/platform/ui`, ['performance'], 'perf-denied', [1440, 390]);
  } finally {
    await browser.close();
    bff.stop();
  }
});

/** A loopback hop between a BFF and the server that records each request as `METHOD /path?query` and passes it through untouched. */
async function recordingHop(target: string) {
  const seen: string[] = [];
  const hop = createHttpServer((req, res) => {
    seen.push(`${req.method} ${req.url}`);
    const upstream = httpRequest(new URL(req.url ?? '/', target), { method: req.method, headers: req.headers }, (answer) => {
      res.writeHead(answer.statusCode ?? 502, answer.headers);
      answer.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    req.pipe(upstream);
  });
  await new Promise<void>((resolve) => hop.listen(0, '127.0.0.1', resolve));
  const { port } = hop.address() as { port: number };
  return { url: `http://127.0.0.1:${port}`, seen, stop: () => hop.close() };
}

/**
 * Settings → Data expiration (maintainer-approved layout, no mock): the
 * administrator sets and clears a dataset's horizon inline, each load reads
 * one page of the tenant's tables once and runs no Bifrost query, a set or
 * clear is its one mutation call with the row replaced from its answer and
 * no listing or layout reload, refusals change nothing, and a principal
 * without tenant-admin authority is refused.
 */
test('an administrator sets and clears a table horizon in Settings, and refusals change nothing', async ({ server, ui }) => {
  const tenantKey = 'ui-expiration';
  const tenant = server.seedTenant(tenantKey);
  const adminKey = server.bootstrapServiceInTenant(tenant, ['admin'], 'ui-expiration-admin');
  const readerKey = server.bootstrapServiceInTenant(tenant, [], 'ui-expiration-reader');
  const api = await tenantApi(ui.serverUrl, adminKey);
  const name = 'ui_events';
  const registered = await api('POST', '/bifrost/tables', { namespace: 'bifrost.datasets', name, fields: [{ name: 'value', data_type: 'Int64' }] });
  expect(registered.status, JSON.stringify(registered.body)).toBe(200);
  const policy = async () => ((await api('GET', `/bifrost/tables/bifrost.datasets/${name}/expiration`)).body as { policy: { horizon: unknown } | null }).policy;

  const hop = await recordingHop(ui.serverUrl);
  const bff = await startBff(hop.url);
  const page = await signIn(ui.browser, bff.url, tenantKey, adminKey);
  const settings = `${bff.url}/t/${tenantKey}/settings`;
  const expiration = `${settings}/expiration`;
  const formPost = { origin: bff.url, accept: 'text/html' };
  const notice = page.getByRole('status').filter({ hasText: '✓' });
  const row = () => page.getByRole('region', { name: 'Data expiration' }).getByRole('row').filter({ hasText: `bifrost.datasets.${name}` });
  /** The Bifrost requests the BFF sent while `run` ran. */
  const bifrost = async (run: () => Promise<unknown>) => {
    const from = hop.seen.length;
    await run();
    return hop.seen.slice(from).filter((request) => /\/v1\/(bifrost|query)/.test(request));
  };
  /** Every backend request the BFF sent while `run` ran, except the hook's per-request session check. */
  const backend = async (run: () => Promise<unknown>) => {
    const from = hop.seen.length;
    await run();
    return hop.seen.slice(from).filter((request) => !request.startsWith('GET /auth/browser/session?'));
  };
  const put = `PUT /v1/bifrost/tables/bifrost.datasets/${name}/expiration`;
  try {
    // The section is in the Settings list, and one load is one read of the tenant's tables and no query.
    await page.goto(`${settings}/integrations`);
    expect(
      await bifrost(async () => {
        await page.getByRole('navigation', { name: 'Settings' }).getByRole('link', { name: 'Data expiration' }).click();
        await page.waitForURL(expiration);
        await row().waitFor();
      })
    ).toEqual(['GET /v1/bifrost/expiration']);
    expect(await bifrost(() => page.goto(expiration))).toEqual(['GET /v1/bifrost/expiration']);
    expect(await row().textContent()).toContain('Kept');

    // A cursor is forwarded to the one listing read, which resumes after it.
    expect(await bifrost(() => page.goto(`${expiration}?cursor=bifrost.datasets.${name}`))).toEqual([`GET /v1/bifrost/expiration?cursor=bifrost.datasets.${name}`]);
    expect(await row().count()).toBe(0);
    await page.getByRole('navigation', { name: 'Table pages' }).getByRole('link', { name: 'First tables' }).click();
    await row().waitFor();

    // An empty or zero horizon stops at the browser's own validation: no backend request, and nothing changes.
    for (const amount of ['', '0']) {
      await row().getByLabel(`Horizon for bifrost.datasets.${name}`).fill(amount);
      const sent = await backend(async () => {
        await row().getByRole('button', { name: 'Set', exact: true }).click();
        // A submission would start at once; give a stray one time to reach the recording hop.
        await page.waitForTimeout(250);
      });
      expect(sent, `amount ${JSON.stringify(amount)}`).toEqual([]);
      expect(await row().textContent()).toContain('Kept');
    }
    expect(await policy()).toBeNull();

    // Set inline: the one PUT's answer replaces the row in place, with no listing or layout reload.
    await row().getByLabel(`Horizon for bifrost.datasets.${name}`).fill('30');
    await row().getByLabel(`Unit for bifrost.datasets.${name}`).selectOption('days');
    expect(
      await backend(async () => {
        await row().getByRole('button', { name: 'Set', exact: true }).click();
        await expect.poll(() => notice.textContent()).toContain(`${name} now keeps 30 days.`);
      })
    ).toEqual([put]);
    expect(await row().textContent()).toContain('30 days');
    expect(await policy()).toEqual({ horizon: { amount: 30, unit: 'days' }, updated_at: expect.any(String) });

    // A server refusal of an enhanced set is that one call, shown with the rows left as they were.
    await row().getByLabel(`Horizon for bifrost.datasets.${name}`).fill('1300');
    await row().getByLabel(`Unit for bifrost.datasets.${name}`).selectOption('months');
    expect(
      await backend(async () => {
        await row().getByRole('button', { name: 'Set', exact: true }).click();
        await expect.poll(() => page.locator('.app-problem').textContent()).toContain('WYRD_VALA_400_EXPIRATION_HORIZON_INVALID');
      })
    ).toEqual([put]);
    expect(await row().textContent()).toContain('30 days');
    await page.goto(expiration);
    expect(await row().textContent()).toContain('30 days');

    // Refusals render the server's stable problem and change nothing.
    for (const [form, code] of [
      [{ namespace: 'bifrost.datasets', name, amount: '0', unit: 'days' }, 'WYRD_VALA_400_EXPIRATION_HORIZON_INVALID'],
      [{ namespace: 'bifrost.traces', name: 'spans', amount: '7', unit: 'days' }, 'WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED'],
      [{ namespace: 'bifrost.datasets', name: 'not_registered', amount: '7', unit: 'days' }, 'WYRD_SPEC_404_NOT_FOUND']
    ] as const) {
      const refused = await page.request.post(`${expiration}?/set`, { headers: formPost, form });
      expect(refused.status(), code).toBeGreaterThanOrEqual(400);
      const text = await refused.text();
      expect(text, code).toContain(code);
      expect(text, code).toContain('Nothing was changed.');
    }
    expect((await policy())?.horizon).toEqual({ amount: 30, unit: 'days' });

    // Light and dark at the Settings widths, and the populated table scrolls inside its region on a phone.
    await captureAdmin(page, settings, ['expiration'], 'expiration');
    await page.goto(expiration);
    await expectScrollRegion(page, 'Data expiration');

    // A principal without tenant-admin authority is refused the page and a direct post.
    const reader = await signIn(ui.browser, bff.url, tenantKey, readerKey);
    try {
      await reader.goto(expiration);
      expect(await reader.locator('.app-problem').textContent()).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
      expect(await reader.getByRole('region', { name: 'Data expiration' }).count()).toBe(0);
      const denied = await reader.request.post(`${expiration}?/clear`, { headers: formPost, form: { namespace: 'bifrost.datasets', name } });
      expect(denied.status()).toBe(403);
      expect(await denied.text()).not.toContain('has no policy now');
    } finally {
      await reader.context().close();
    }
    expect((await policy())?.horizon).toEqual({ amount: 30, unit: 'days' });

    // Clear is its one DELETE; the row shows the table keeps everything again, without a reload.
    await page.goto(expiration);
    expect(
      await backend(async () => {
        await row().getByRole('button', { name: `Clear the policy for bifrost.datasets.${name}` }).click();
        await expect.poll(() => notice.textContent()).toContain(`${name} has no policy now.`);
      })
    ).toEqual([`DELETE /v1/bifrost/tables/bifrost.datasets/${name}/expiration`]);
    expect(await row().textContent()).toContain('Kept');
    expect(await policy()).toBeNull();
  } finally {
    await page.context().close();
    bff.stop();
    hop.stop();
  }
});
