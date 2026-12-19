/**
 * End-to-end Experiment workspace journey in real Chromium, through a
 * production BFF (`node build/index.js`) behind a recording proxy to a real
 * bound Wyrd server (`pg_experiment_ui_e2e.rs::experiment_ui_journey`).
 *
 * Covers four scenarios:
 * 1. Browse and compare recorded Runs (the Run table opening a Run's own page
 *    by pointer/keyboard, selection for comparison independent of opening, the
 *    shareable comparison, all 7 Run tabs, live active Run refresh).
 * 2. Inspect actual files and native Bifrost tables (all viewers, HTML sandbox
 *    isolation + Source toggle, byte-exact downloads, populated + empty tables).
 * 3. Bounded loading and navigation (no per-row reads, page-local search,
 *    bounded comparison reads, lazy tabs, Run metadata reuse, unselected file
 *    laziness, multipage Runs/files with tied sorts and beyond-page-1 search,
 *    direct links/reload/Back/Forward, delayed obsolete responses).
 * 4. Denied access and cross-tenant separation (scoped bare principal and
 *    second tenant isolation across BFF and API).
 */
import { spawn } from 'node:child_process';
import { createServer, request as forward, type IncomingMessage, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { chromium, type Browser, type BrowserContext, type Page, type Request, type Route } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';

type CardFixture = { kind: string; name: string; version: string; uid: string };

type TenantAFixture = {
  key: string;
  adminKey: string;
  deniedKey: string;
  experiment: CardFixture;
  repository?: CardFixture;
  data: CardFixture;
  modelV1: CardFixture;
  modelV2: CardFixture;
  verifier: CardFixture;
  trialAlpha: {
    runId: string;
    runName: string;
    uri: string;
    populatedTable: string;
    emptyTable: string;
    files: {
      plotPng: string;
      plotSecondPng: string;
      pdf: string;
      csv: string;
      json: string;
      text: string;
      html: string;
      binary: string;
      textContent: string;
      binaryHex: string;
      batchCount: number;
    };
  };
  trialBeta: { runId: string; runName: string; commit: string };
  trialLive: { runId: string; runName: string };
  tiedRuns: Array<{ runId: string; runName: string; valAuc: number }>;
  needleRun: { runId: string; runName: string };
  totalRuns: number;
};

type TenantBFixture = {
  key: string;
  adminKey: string;
  experiment: CardFixture;
  runId: string;
  runName: string;
  filePath: string;
  tableName: string;
};

type Fixture = {
  origin: string;
  server: string;
  tenantA: TenantAFixture;
  tenantB: TenantBFixture;
};

type BffExperimentCall = {
  url: string;
  reads: Array<{ read: string; [key: string]: unknown }>;
};

type UpstreamCall = {
  method: string;
  path: string;
  body?: string;
};

type Session = {
  context: BrowserContext;
  page: Page;
  bffCalls: BffExperimentCall[];
  artifactCalls: string[];
  held: Set<Request>;
  idle: () => Promise<void>;
  resetFlying: () => void;
  forget: (request: Request) => void;
};

const fixture = JSON.parse(process.env.WYRD_UI_EXPERIMENT ?? 'null') as Fixture;
const A = fixture?.tenantA;
const B = fixture?.tenantB;

/** `tenant`'s product route `path`, under the server's tenant mount. */
const v1 = (tenant: { key: string }, path: string) => `/v1/tenants/${tenant.key}${path}`;
const timeout = 120_000;

/** Poll `read` until its assertion passes. */
const eventually = <T>(read: () => T | Promise<T>, options?: { timeout?: number }) =>
  expect.poll(read, { timeout: 20_000, interval: 100, ...options });

/** Reverse proxy in front of the Wyrd server recording every upstream request. */
function recordingProxy() {
  const seen: UpstreamCall[] = [];
  const target = new URL(fixture.server);
  const server = createServer((incoming: IncomingMessage, outgoing: ServerResponse) => {
    const path = incoming.url ?? '/';
    const entry: UpstreamCall = { method: incoming.method ?? 'GET', path };
    seen.push(entry);
    const chunks: Buffer[] = [];
    const out = forward(
      {
        host: target.hostname,
        port: target.port,
        method: incoming.method,
        path,
        headers: { ...incoming.headers, host: target.host },
      },
      (reply) => {
        outgoing.writeHead(reply.statusCode ?? 502, reply.headers);
        reply.pipe(outgoing);
      },
    );
    out.on('error', () => outgoing.destroy());
    incoming.on('data', (chunk: Buffer) => {
      chunks.push(chunk);
      out.write(chunk);
    });
    incoming.on('end', () => {
      if (chunks.length > 0) entry.body = Buffer.concat(chunks).toString('utf8');
      out.end();
    });
    incoming.on('error', () => out.destroy());
  });
  return { seen, server };
}

let proxy: ReturnType<typeof recordingProxy>;
let bff: { url: string; stop: () => void };
let chrome: Browser;

beforeAll(async () => {
  if (!fixture) throw new Error('WYRD_UI_EXPERIMENT fixture env is required');
  proxy = recordingProxy();
  await new Promise<void>((resolve) => proxy.server.listen(0, '127.0.0.1', resolve));
  const upstream = `http://127.0.0.1:${(proxy.server.address() as AddressInfo).port}`;
  const port = await new Promise<number>((resolve) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const { port: bound } = probe.address() as AddressInfo;
      probe.close(() => resolve(bound));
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
  chrome = await chromium.launch({
    args: [`--host-rules=MAP ${new URL(fixture.origin).host} ${new URL(bff.url).host}`],
  });
}, timeout);

afterAll(async () => {
  await chrome?.close();
  bff?.stop();
  proxy?.server.close();
});

/** Build the canonical Experiment workspace URL with optional query parameters. */
function experimentUrl(tenantKey: string, exp: CardFixture, params: Record<string, string | string[]> = {}): string {
  const search = new URLSearchParams({ kind: 'Experiment', name: exp.name, version: exp.version });
  for (const [key, value] of Object.entries(params)) {
    if (Array.isArray(value)) {
      for (const item of value) search.append(key, item);
    } else {
      search.set(key, value);
    }
  }
  return `/t/${tenantKey}/cards/detail?${search.toString()}`;
}

const UI_PASSWORD = 'experiment-ui-password-1';
const uiUsers = new Map<string, Promise<string>>();

/** Create and cache a local human User in `tenant` via its headless admin API key, for browser password sign-in. */
function uiHuman(
  tenant: { key: string; adminKey: string },
  label: string,
  assignments: Array<{ role: string; scope: unknown }>,
): Promise<string> {
  const cacheKey = `${tenant.key}:${label}`;
  let existing = uiUsers.get(cacheKey);
  if (!existing) {
    const username = `${tenant.key}-${label}-${crypto.randomUUID().slice(0, 8)}`;
    existing = (async () => {
      const exchanged = await fetch(`${fixture.server}/auth/token`, {
        method: 'POST',
        body: new URLSearchParams({
          grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
          subject_token: tenant.adminKey,
          subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
        }),
      });
      expect(exchanged.status).toBe(200);
      const { access_token } = (await exchanged.json()) as { access_token: string };
      const created = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/users`, {
        method: 'POST',
        headers: {
          'x-wyrd-access-token': `Bearer ${access_token}`,
          'content-type': 'application/json',
          'idempotency-key': crypto.randomUUID(),
        },
        body: JSON.stringify({
          username,
          password: UI_PASSWORD,
          assignments: assignments.length ? assignments : [{ role: 'viewer', scope: 'all' }],
        }),
      });
      expect(created.status, await created.clone().text()).toBeLessThan(300);
      if (!assignments.length) {
        const { principal_id } = (await created.json()) as { principal_id: string };
        const access = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/principals/${principal_id}/access`, {
          headers: { 'x-wyrd-access-token': `Bearer ${access_token}` },
        });
        expect(access.status).toBe(200);
        const { grants } = (await access.json()) as { grants: Array<{ binding_id: string }> };
        for (const grant of grants) {
          const removed = await fetch(`${fixture.server}/v1/tenants/${tenant.key}/access/bindings/${grant.binding_id}`, {
            method: 'DELETE',
            headers: { 'x-wyrd-access-token': `Bearer ${access_token}`, 'idempotency-key': crypto.randomUUID() },
          });
          expect(removed.status, await removed.clone().text()).toBe(200);
        }
      }
      return username;
    })();
    uiUsers.set(cacheKey, existing);
  }
  return existing;
}

/** Sign into one or more workspaces by local human password and track BFF Experiment/Artifact requests. */
async function signIn(
  credentials: Array<{ key: string; apiKey: string; label?: string; assignments?: Array<{ role: string; scope: unknown }> }>,
): Promise<Session> {
  const context = await chrome.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await context.newPage();
  page.setDefaultTimeout(15_000);
  for (const cred of credentials) {
    const username = await uiHuman(
      { key: cred.key, adminKey: cred.apiKey },
      cred.label ?? 'admin',
      cred.assignments ?? [{ role: 'admin', scope: 'all' }],
    );
    await page.goto(`${fixture.origin}/t/${cred.key}/login`, { waitUntil: 'networkidle' });
    await page.getByLabel('Username').fill(username);
    await page.getByLabel('Password').fill(UI_PASSWORD);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await page.waitForURL(`${fixture.origin}/t/${cred.key}`);
  }
  const bffCalls: BffExperimentCall[] = [];
  const artifactCalls: string[] = [];
  const held = new Set<Request>();
  const flying = new Map<Request, number>();
  let navGen = 0;
  let last = Date.now();

  page.on('framenavigated', (frame) => {
    if (frame === page.mainFrame()) {
      navGen += 1;
      for (const [req, gen] of flying) {
        if (gen < navGen) flying.delete(req);
      }
      last = Date.now();
    }
  });

  context.on('request', (request) => {
    const url = new URL(request.url());
    if (!url.pathname.startsWith('/__manifest')) flying.set(request, navGen);
    last = Date.now();
    if (url.origin !== fixture.origin) return;
    if (url.pathname.endsWith('/cards/experiment') && request.method() === 'POST') {
      let reads: Array<{ read: string; [key: string]: unknown }> = [];
      try {
        const parsed = JSON.parse(request.postData() ?? '{}') as { reads?: Array<{ read: string }> };
        if (Array.isArray(parsed.reads)) reads = parsed.reads;
      } catch {
        // Ignore unparseable request bodies in observer.
      }
      bffCalls.push({ url: url.pathname + url.search, reads });
    } else if (url.pathname.endsWith('/cards/artifact')) {
      artifactCalls.push(url.pathname + url.search);
    }
  });
  const done = (request: Request) => {
    flying.delete(request);
    last = Date.now();
  };
  context.on('requestfinished', done);
  context.on('requestfailed', done);

  const idle = () =>
    expect
      .poll(
        () =>
          Date.now() - last >= 400
            ? [...flying.entries()]
                .filter(([req, gen]) => gen === navGen && !held.has(req))
                .map(([req]) => `${req.method()} ${req.url()}`)
            : ['busy'],
        { timeout: 15_000, interval: 100 },
      )
      .toEqual([])
      .then(() => undefined);

  return { context, page, bffCalls, artifactCalls, held, idle, resetFlying: () => flying.clear(), forget: (req) => void flying.delete(req) };
}

/** Navigate to `path` and wait until initial reads settle. */
async function open(session: Session, path: string): Promise<void> {
  session.resetFlying();
  await session.page.goto(`${fixture.origin}${path}`, { waitUntil: 'load' });
  await session.idle();
}

/** Issue a real browser `GET` from the signed-in page and return status + hex bytes + text. */
async function browserGet(page: Page, path: string): Promise<{ ok: boolean; status: number; hex: string; text: string }> {
  return page.evaluate(async (target) => {
    const response = await fetch(target);
    const buf = new Uint8Array(await response.arrayBuffer());
    const hex = Array.from(buf, (b) => b.toString(16).padStart(2, '0')).join('');
    const text = new TextDecoder('utf-8', { fatal: false }).decode(buf);
    return { ok: response.ok, status: response.status, hex, text };
  }, path);
}

/** Issue a real browser `POST` from the signed-in page (honoring Chromium `--host-rules` and session cookies). */
async function browserPost(page: Page, path: string, payload: unknown): Promise<{ ok: boolean; status: number; text: string }> {
  return page.evaluate(
    async ({ target, body }) => {
      const response = await fetch(target, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body),
      });
      return { ok: response.ok, status: response.status, text: await response.text() };
    },
    { target: path, body: payload },
  );
}

/** Hold browser requests matching `pattern` so tests can release them out of order. */
async function holding(session: Session, pattern: RegExp) {
  const held: Route[] = [];
  const matches = (url: URL) => pattern.test(url.pathname + url.search);
  await session.page.route(matches, (route) => {
    session.held.add(route.request());
    held.push(route);
  });
  return {
    held,
    release: (index: number) => {
      const request = held[index].request();
      session.held.delete(request);
      return held[index].continue().catch(() => session.forget(request));
    },
    stop: () => session.page.unroute(matches),
  };
}

/** Append a live metric sample directly to `tenant`'s active Run on the real Wyrd server, as its admin. */
async function appendLiveMetric(tenant: TenantAFixture, runId: string, step: number, value: number): Promise<void> {
  const tokenRes = await fetch(`${fixture.server}/auth/token`, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: tenant.adminKey,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
    }),
  });
  expect(tokenRes.ok).toBe(true);
  const { access_token: token } = (await tokenRes.json()) as { access_token: string };
  const recordRes = await fetch(`${fixture.server}${v1(tenant, `/experiments/runs/${runId}/records`)}`, {
    method: 'POST',
    headers: {
      'x-wyrd-access-token': `Bearer ${token}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({
      idempotency_key: crypto.randomUUID(),
      metrics: [{ name: 'val_auc', value, step, timestamp: new Date().toISOString() }],
    }),
  });
  expect(recordRes.ok).toBe(true);
}

/** Count upstream requests matching `predicate` since `mark`. */
function upstreamSince(mark: number, predicate: (call: UpstreamCall) => boolean): UpstreamCall[] {
  return proxy.seen.slice(mark).filter(predicate);
}

/** Whether an upstream path is a single-Run metadata fetch in A (`GET /v1/tenants/:tenant/experiments/runs/:id`). */
function isGetRunPath(call: UpstreamCall): boolean {
  return call.method === 'GET' && new RegExp(`^${v1(A, '/experiments/runs')}/[^/?]+(?:\\?.*)?$`).test(call.path);
}

/** Whether an upstream path is a Run search/list request in A. */
function isSearchRunsPath(call: UpstreamCall): boolean {
  return new RegExp(`^${v1(A, '/experiments/runs')}(?:/search)?(?:\\?.*)?$`).test(call.path);
}

/** Whether an upstream path is a Run files listing request in A. */
function isRunFilesPath(call: UpstreamCall): boolean {
  return call.method === 'GET' && new RegExp(`^${v1(A, '/experiments/runs')}/[^/?]+/files(?:\\?.*)?$`).test(call.path);
}

/** Whether an upstream path is a Run metric history request in A (optionally for a specific metric name). */
function isMetricHistoryPath(call: UpstreamCall, name?: string): boolean {
  if (call.method !== 'GET') return false;
  if (name === undefined) return new RegExp(`^${v1(A, '/experiments/runs')}/[^/?]+/metrics/[^/?]+(?:\\?.*)?$`).test(call.path);
  return call.path.startsWith(v1(A, '/experiments/runs/')) && call.path.includes(`/metrics/${encodeURIComponent(name)}`);
}

/** Expand an artifact directory branch if it is currently collapsed. */
async function ensureDirOpen(page: Page, dir: string): Promise<void> {
  const details = page.locator(`details[data-dir="${dir}"]`);
  await eventually(() => details.count()).toBe(1);
  const isOpen = await details.evaluate((el) => (el as HTMLDetailsElement).open);
  if (!isOpen) {
    await page.locator(`details[data-dir="${dir}"] > summary`).click();
    await eventually(() => details.evaluate((el) => (el as HTMLDetailsElement).open)).toBe(true);
  }
}

/** Collect all BFF read names issued since `mark`. */
function readKindsSince(session: Session, mark: number): string[] {
  return session.bffCalls.slice(mark).flatMap((call) => call.reads.map((read) => read.read));
}

/** Click one of a Run page's section tabs by its visible name. */
async function openTab(session: Session, label: string): Promise<void> {
  await session.page
    .getByRole('navigation', { name: 'Run sections' })
    .getByRole('link', { name: new RegExp(`^${label}$`, 'i') })
    .click();
  await session.idle();
}

/** The page the Experiment workspace shows: the Run table, one Run, or a comparison. */
const workspacePage = (page: Page) => page.getByTestId('experiment-workspace').getAttribute('data-page');

/** Return from a Run or comparison page to the Run table. */
async function backToRuns(session: Session): Promise<void> {
  await session.page.getByTestId('back-to-runs').click();
  await session.idle();
  await eventually(() => workspacePage(session.page)).toBe('table');
}

test('Scenario 1: browse Runs, open one Run, compare selected Runs, every Run tab, and refresh live updates', async () => {
  const session = await signIn([{ key: A.key, apiKey: A.adminKey }]);
  const { page } = session;
  try {
    await open(session, experimentUrl(A.key, A.experiment));
    await eventually(() => page.locator('main').innerText()).toContain(A.experiment.name);
    await eventually(() => page.locator('main').innerText()).toContain(A.trialAlpha.runName);
    await eventually(() => page.locator('main').innerText()).toContain(A.trialBeta.runName);
    // The full-width table opens with no Run preselected; Card versions and YAML stay reachable, Experiment Files do not show.
    expect(await workspacePage(page)).toBe('table');
    expect(await page.locator('tr[aria-selected="true"]').count()).toBe(0);
    const cardTabs = page.getByRole('navigation', { name: `${A.experiment.name} sections` });
    expect((await cardTabs.getByRole('button').allInnerTexts()).map((text) => text.trim())).toEqual(['Runs', 'Versions', 'YAML']);

    const betaRow = page.locator(`tr[data-run="${A.trialBeta.runId}"]`);
    const alphaRow = page.locator(`tr[data-run="${A.trialAlpha.runId}"]`);

    // A pointer click on the row outside its controls opens trial-beta's own page.
    await betaRow.locator('td').nth(2).click();
    await session.idle();
    await eventually(() => new URL(page.url()).searchParams.get('run')).toBe(A.trialBeta.runId);
    await eventually(() => page.getByTestId('run-page').getAttribute('data-run')).toBe(A.trialBeta.runId);
    expect(await page.locator('main h1').first().innerText()).toContain(A.trialBeta.runName);
    await backToRuns(session);
    expect(new URL(page.url()).searchParams.get('run')).toBeNull();

    // Keyboard Enter opens trial-alpha; Space opens trial-beta.
    await alphaRow.focus();
    await page.keyboard.press('Enter');
    await eventually(() => new URL(page.url()).searchParams.get('run')).toBe(A.trialAlpha.runId);
    await backToRuns(session);
    await betaRow.focus();
    await page.keyboard.press('Space');
    await eventually(() => new URL(page.url()).searchParams.get('run')).toBe(A.trialBeta.runId);
    await backToRuns(session);

    // The Run name is a real link to its Run's address.
    expect(await alphaRow.locator('a.row-title').getAttribute('href')).toContain(`run=${A.trialAlpha.runId}`);

    // Selecting for comparison starts empty, stays off the URL, and never opens a Run.
    const compare = page.getByTestId('compare');
    expect(await compare.isDisabled()).toBe(true);
    await alphaRow.getByRole('checkbox').check();
    await betaRow.getByRole('checkbox').check();
    await eventually(() => betaRow.getAttribute('aria-selected')).toBe('true');
    expect(await workspacePage(page)).toBe('table');
    expect(new URL(page.url()).searchParams.get('run')).toBeNull();
    expect(new URL(page.url()).searchParams.getAll('cmp')).toEqual([]);
    expect(await page.getByTestId('selected-count').innerText()).toBe('2 of 3 selected');

    // Compare opens one shareable comparison of exactly the selected Runs.
    await compare.click();
    await session.idle();
    await eventually(() => workspacePage(page)).toBe('compare');
    expect(new URL(page.url()).searchParams.getAll('cmp')).toEqual([A.trialAlpha.runId, A.trialBeta.runId]);
    await eventually(() => page.getByTestId('compared').innerText()).toContain(A.trialBeta.runName);
    expect(await page.getByTestId('compared').innerText()).toContain(A.trialAlpha.runName);
    await eventually(() => page.locator('[data-testid="compare-curves"] [data-metric="val_auc"] [data-testid="chart-plot"]').count()).toBe(1);
    // The two trials recorded different Model versions and parameter values.
    expect(await page.getByTestId('cmp-identity').innerText()).toContain('≠ differs');
    await page.getByTestId('params-all').click();
    const paramText = await page.getByTestId('cmp-params').innerText();
    for (const value of ['learning_rate', '0.025', 'adamw', '0.05', 'sgd', 'cosine']) expect(paramText).toContain(value);
    expect(await page.getByTestId('cmp-metrics').innerText()).toContain('val_auc');

    // A compared Run's chip opens that Run's page.
    await page.locator(`[data-cmp="${A.trialAlpha.runId}"] a`).click();
    await session.idle();
    await eventually(() => page.getByTestId('run-page').getAttribute('data-run')).toBe(A.trialAlpha.runId);
    expect(new URL(page.url()).searchParams.getAll('cmp')).toEqual([]);

    // Tab 1: Overview — training curves, parameters, exact linked Cards.
    await eventually(() => page.locator('[data-testid="overview-curves"] [data-metric="val_auc"] [data-testid="chart-plot"]').count()).toBe(1);
    expect(await page.getByTestId('overview-params').innerText()).toContain('adamw');
    expect(await page.getByTestId('overview-cards').innerText()).toContain(`${A.data.name}@${A.data.version}`);

    // Tab 2: Metrics — recorded histories.
    await openTab(session, 'Metrics');
    await eventually(() => page.locator('main').innerText()).toContain('val_auc');
    await eventually(() => page.locator('main').innerText()).toContain('val_loss');
    await eventually(() => page.locator('[data-testid="chart-plot"], main svg').count()).toBeGreaterThan(0);

    // Tab 3: Parameters — read-only typed values for trial-alpha.
    await openTab(session, 'Parameters');
    await eventually(() => page.locator('main').innerText()).toContain('learning_rate');
    const alphaParams = await page.locator('main').innerText();
    expect(alphaParams).toContain('0.025');
    expect(alphaParams).toContain('adamw');
    expect(alphaParams).not.toContain('sgd');
    // Parameters are read-only (no value editing inputs inside parameter table).
    expect(await page.locator('main table input[type="text"], main table input[type="number"]').count()).toBe(0);

    // Tab 4: Artifacts — lists uploaded files (inside collapsible directories) and native tables.
    await openTab(session, 'Artifacts');
    await eventually(() => page.locator('details[data-dir="plots"] > summary').count()).toBe(1);
    await page.locator('details[data-dir="plots"] > summary').click();
    await eventually(() => page.locator('main').innerText()).toContain('roc-curve.png');

    // Tab 5: Plots — lists uploaded plot images.
    await openTab(session, 'Plots');
    await eventually(() => page.locator('main').innerText()).toContain('roc-curve.png');
    await eventually(() => page.locator('main').innerText()).toContain('loss-curve.png');

    // Tab 6: Hardware — recorded samples rendered as charts for trial-alpha, not-enabled state for trial-beta.
    await openTab(session, 'Hardware');
    await eventually(() => page.getByTestId('hw-charts').count()).toBe(1);
    await eventually(() => page.locator('[data-testid="hw-charts"] [data-testid="chart-plot"]').count()).toBeGreaterThan(0);
    await eventually(() =>
      page
        .locator('[data-testid="hw-charts"] [data-testid="chart-plot"] polyline, [data-testid="hw-charts"] [data-testid="chart-plot"] path.marker')
        .count(),
    ).toBeGreaterThan(0);
    expect(Number(await page.getByTestId('hw-samples').innerText())).toBeGreaterThan(0);
    expect(await page.getByTestId('hw-empty').count()).toBe(0);

    await open(session, experimentUrl(A.key, A.experiment, { tab: 'hardware', run: A.trialBeta.runId }));
    await eventually(() => page.getByTestId('hw-empty').count()).toBe(1);
    expect(await page.getByTestId('hw-empty').innerText()).toMatch(/not enabled|no hardware|disabled/i);
    expect(await page.getByTestId('hw-charts').count()).toBe(0);

    // Tab 7: Lineage — exact registered Cards, provenance, and exact Model-version judgment.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'lineage', run: A.trialAlpha.runId }));
    await eventually(() => page.locator('main').innerText()).toContain(`${A.data.name}@${A.data.version}`);
    const lineageText = await page.locator('main').innerText();
    expect(lineageText).toContain(`${A.modelV1.name}@${A.modelV1.version}`);
    expect(lineageText).toContain(A.trialAlpha.uri);
    await eventually(() => page.locator('main').innerText()).toContain(A.verifier.uid);
    // Model v2.0.0 belongs to trial-beta, not trial-alpha.
    expect(lineageText).not.toContain(`${A.modelV2.name}@${A.modelV2.version}`);

    // Active Run updates appear via ordinary refresh after new metric is recorded.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'metrics', run: A.trialLive.runId }));
    await eventually(() => page.locator('main').innerText()).toContain('val_auc');
    await appendLiveMetric(A, A.trialLive.runId, 3, 0.945);
    // The running Run's page offers Refresh; it reads the history fresh with no reload.
    await page.getByTestId('refresh-run').click();
    await session.idle();
    // The table view shows the exact recorded value 0.945.
    await page.locator('.segs a[href*="mv=table"]').click();
    await session.idle();
    await eventually(() => page.getByTestId('metric-table').innerText()).toContain('0.945');
  } finally {
    await session.context.close();
  }
}, timeout);

test('Scenario 2: inspect actual files, HTML sandbox isolation, byte-exact downloads, and native Bifrost tables', async () => {
  const session = await signIn([{ key: A.key, apiKey: A.adminKey }]);
  const { page } = session;
  try {
    // Open Plots and click a plot to jump to Artifacts with that file selected.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'plots', run: A.trialAlpha.runId }));
    await eventually(() => page.locator('main').innerText()).toContain('roc-curve.png');
    await page.locator('figure[data-plot="plots/roc-curve.png"] a').first().click();
    await session.idle();
    await eventually(() => new URL(page.url()).searchParams.get('tab')).toBe('artifacts');
    await eventually(() => page.locator('main img').count()).toBeGreaterThan(0);

    // PDF preview.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId, path: A.trialAlpha.files.pdf }));
    await eventually(() => page.locator('main').innerText()).toContain('summary.pdf');

    // CSV table preview.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId, path: A.trialAlpha.files.csv }));
    await eventually(() => page.locator('main').innerText()).toContain('val_auc');
    expect(await page.locator('main').innerText()).toContain('0.715');

    // Text preview.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId, path: A.trialAlpha.files.text }));
    await eventually(() => page.locator('main').innerText()).toContain('Experiment trial-alpha notes');

    // JSON preview.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId, path: A.trialAlpha.files.json }));
    await eventually(() => page.locator('main').innerText()).toContain('churn-model');

    // HTML sandbox isolation + Source toggle.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId, path: A.trialAlpha.files.html }));
    const iframe = page.locator('iframe[sandbox]').first();
    await eventually(() => iframe.count()).toBe(1);
    const sandboxAttr = (await iframe.getAttribute('sandbox')) ?? '';
    expect(sandboxAttr).not.toContain('allow-scripts');
    expect(sandboxAttr).not.toContain('allow-same-origin');
    const hostUntouched = await page.evaluate(() => ({
      xss: (window as unknown as Record<string, unknown>).__wyrdXssExecuted,
      title: document.title,
    }));
    expect(hostUntouched.xss).toBeUndefined();
    expect(hostUntouched.title).not.toBe('PWNED');

    const sourceToggle = page.getByRole('button', { name: /source/i }).first();
    await sourceToggle.click();
    await eventually(() => page.locator('main').innerText()).toContain('<h1>Sandbox Probe</h1>');

    // Unsupported binary file shows limitation and downloads exact original bytes.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId, path: A.trialAlpha.files.binary }));
    await eventually(() => page.locator('main').innerText()).toMatch(/unsupported|cannot preview|download/i);
    const downloadLink = page.locator('a[href*="/cards/artifact"]').first();
    await eventually(() => downloadLink.count()).toBe(1);
    const binHref = await downloadLink.getAttribute('href');
    expect(binHref).toBeTruthy();
    const binResponse = await browserGet(page, binHref!);
    expect(binResponse.ok).toBe(true);
    expect(binResponse.hex).toBe(A.trialAlpha.files.binaryHex);

    // Text file download matches exact original bytes.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId, path: A.trialAlpha.files.text }));
    const txtHref = await page.locator('a[href*="/cards/artifact"]').first().getAttribute('href');
    expect(txtHref).toBeTruthy();
    const txtResponse = await browserGet(page, txtHref!);
    expect(txtResponse.ok).toBe(true);
    expect(txtResponse.text).toBe(A.trialAlpha.files.textContent);

    // Populated native Bifrost table output.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'artifacts', run: A.trialAlpha.runId }));
    const populatedEntry = page.getByText(A.trialAlpha.populatedTable).or(page.getByText(/\bpredictions\b/i)).first();
    await populatedEntry.click();
    await session.idle();
    await eventually(() => page.locator('main').innerText()).toContain('alpha-0000');
    expect(await page.locator('main').innerText()).toContain('alpha-0005');

    // Empty native Bifrost table output renders empty state cleanly.
    const emptyEntry = page.getByText(A.trialAlpha.emptyTable).or(page.getByText(/empty_audit/i)).first();
    await emptyEntry.click();
    await session.idle();
    await eventually(() => page.locator('main').innerText()).toMatch(/0 rows|empty|no rows/i);
  } finally {
    await session.context.close();
  }
}, timeout);

test('Scenario 3: bounded loading, lazy tabs, metadata reuse, multipage continuation, navigation, and stale response protection', async () => {
  const session = await signIn([{ key: A.key, apiKey: A.adminKey }]);
  const { page } = session;
  try {
    // Hidden tabs and unselected files do not eagerly fetch on initial Runs load,
    // and O(1) upstream requests prevent any N+1 per-row get_run fan-out.
    const initialMark = session.bffCalls.length;
    const initialUpstreamMark = proxy.seen.length;
    await open(session, experimentUrl(A.key, A.experiment));
    await eventually(() => page.locator('main').innerText()).toContain(A.trialAlpha.runName);
    const initialReads = readKindsSince(session, initialMark);
    expect(initialReads).not.toContain('files');
    expect(initialReads).not.toContain('preview');
    expect(initialReads).not.toContain('hardware');
    expect(initialReads).not.toContain('judgments');
    expect(initialReads).not.toContain('output');
    // No Run is preselected, so the table issues no get_run at all (never N+1 across 50 table rows).
    expect(upstreamSince(initialUpstreamMark, isGetRunPath).length).toBe(0);
    expect(initialReads).not.toContain('run');
    expect(initialReads).not.toContain('metric');
    expect(upstreamSince(initialUpstreamMark, isSearchRunsPath).length).toBeLessThanOrEqual(2);

    // Runs page 1 is bounded (<= 50 rows, fewer than total seeded runs).
    const page1Rows = await page.locator('tbody tr').count();
    expect(page1Rows).toBeGreaterThan(0);
    expect(page1Rows).toBeLessThanOrEqual(50);
    expect(page1Rows).toBeLessThan(A.totalRuns);
    const page1Ids = await page.locator('tbody tr[data-run]').evaluateAll((rows) => rows.map((r) => r.getAttribute('data-run') ?? ''));

    // Next page continues with O(1) search request (no cursor loop) and reaches needle-beyond-page-one.
    const page2UpstreamMark = proxy.seen.length;
    const nextBtn = page.getByRole('button', { name: /next/i }).or(page.getByRole('link', { name: /next/i })).first();
    await nextBtn.click();
    await session.idle();
    await eventually(() => page.locator('main').innerText()).toContain(A.needleRun.runName);
    expect(upstreamSince(page2UpstreamMark, isSearchRunsPath).length).toBe(1);
    expect(upstreamSince(page2UpstreamMark, isGetRunPath).length).toBe(0);
    const page2Ids = await page.locator('tbody tr[data-run]').evaluateAll((rows) => rows.map((r) => r.getAttribute('data-run') ?? ''));
    for (const id of page2Ids) {
      if (id) expect(page1Ids).not.toContain(id);
    }

    // Server-side sort and status filter operate at the owner (bringing tied val_auc runs and active trial-live onto page 1),
    // and sorted continuation from page 1 -> page 2 returns disjoint Run IDs with an O(1) upstream search request.
    // The metric column header asks the server for that order, highest first.
    await open(session, experimentUrl(A.key, A.experiment));
    await page.locator('[data-testid="runs"] a[data-sort="desc:metric:val_auc"]').click();
    await session.idle();
    await eventually(() => new URL(page.url()).searchParams.get('sort')).toBe('desc:metric:val_auc');
    expect(await page.locator('[data-testid="runs"] th[aria-sort="descending"]').innerText()).toContain('val_auc');
    await eventually(() => page.locator('main').innerText()).toContain(A.tiedRuns[0].runName);
    expect(await page.locator('main').innerText()).toContain(A.tiedRuns[1].runName);
    const sortedPage1Ids = await page.locator('tbody tr[data-run]').evaluateAll((rows) => rows.map((r) => r.getAttribute('data-run') ?? ''));
    expect(sortedPage1Ids.length).toBeGreaterThan(0);
    expect(sortedPage1Ids.length).toBeLessThanOrEqual(50);

    const sortedNextBtn = page.getByTestId('runs-next');
    await eventually(() => sortedNextBtn.count()).toBe(1);
    const sortedPage2UpstreamMark = proxy.seen.length;
    await sortedNextBtn.click();
    await session.idle();
    expect(new URL(page.url()).searchParams.get('sort')).toBe('desc:metric:val_auc');
    expect(upstreamSince(sortedPage2UpstreamMark, isSearchRunsPath).length).toBe(1);
    expect(upstreamSince(sortedPage2UpstreamMark, isGetRunPath).length).toBe(0);
    const sortedPage2Ids = await page.locator('tbody tr[data-run]').evaluateAll((rows) => rows.map((r) => r.getAttribute('data-run') ?? ''));
    expect(sortedPage2Ids.length).toBeGreaterThan(0);
    for (const id of sortedPage2Ids) {
      if (id) expect(sortedPage1Ids).not.toContain(id);
    }

    const statusSelect = page.getByTestId('status-filter');
    await statusSelect.selectOption('running');
    await session.idle();
    await eventually(() => page.locator('main').innerText()).toContain(A.trialLive.runName);
    expect(await page.locator('main').innerText()).not.toContain(A.trialAlpha.runName);

    // The search box narrows only the Runs on this page, with no server read.
    await open(session, experimentUrl(A.key, A.experiment));
    const searchMark = session.bffCalls.length;
    await page.getByTestId('run-search').fill(A.trialBeta.runName);
    await eventually(() => page.locator('[data-testid="runs"] tbody tr[data-run]').count()).toBe(1);
    expect(await page.locator(`tr[data-run="${A.trialBeta.runId}"]`).count()).toBe(1);
    await session.idle();
    expect(session.bffCalls.length).toBe(searchMark);

    // A shared comparison link reads exactly its Runs and one bounded metric batch, never the table page.
    const compareMark = session.bffCalls.length;
    const compareUpstreamMark = proxy.seen.length;
    await open(session, experimentUrl(A.key, A.experiment, { cmp: [A.trialAlpha.runId, A.trialBeta.runId] }));
    await eventually(() => page.locator('[data-testid="compare-curves"] [data-testid="chart-plot"]').count()).toBeGreaterThan(0);
    const compareReads = readKindsSince(session, compareMark);
    expect(compareReads).not.toContain('runs');
    expect(compareReads.filter((kind) => kind === 'run').length).toBe(2);
    expect(compareReads.filter((kind) => kind === 'metric').length).toBeLessThanOrEqual(12);
    expect(upstreamSince(compareUpstreamMark, isGetRunPath).length).toBe(2);
    expect(upstreamSince(compareUpstreamMark, isSearchRunsPath).length).toBe(0);

    // Cross-tab metric sample & Run metadata reuse: switching from a Run's overview (val_auc plotted)
    // to Metrics issues 0 duplicate /metrics/val_auc requests and 0 get_run requests.
    await open(session, experimentUrl(A.key, A.experiment, { run: A.trialAlpha.runId }));
    await eventually(() => page.locator('[data-testid="overview-curves"] [data-metric="val_auc"] [data-testid="chart-plot"]').count()).toBe(1);
    await session.idle();
    const metricsSwitchMark = session.bffCalls.length;
    const metricsSwitchUpstreamMark = proxy.seen.length;
    await openTab(session, 'Metrics');
    await eventually(() => page.locator('[data-testid="metric-chart"] [data-testid="chart-plot"]').count()).toBe(1);
    expect(readKindsSince(session, metricsSwitchMark).filter((kind) => kind === 'metric').length).toBe(0);
    expect(upstreamSince(metricsSwitchUpstreamMark, (call) => isMetricHistoryPath(call, 'val_auc')).length).toBe(0);
    expect(upstreamSince(metricsSwitchUpstreamMark, isGetRunPath).length).toBe(0);

    // Cross-tab Run metadata reuse: switching to Parameters issues 0 get_run requests.
    const switchMark = session.bffCalls.length;
    const switchUpstreamMark = proxy.seen.length;
    await openTab(session, 'Parameters');
    await eventually(() => page.locator('main').innerText()).toContain('adamw');
    const switchReads = readKindsSince(session, switchMark);
    expect(switchReads.filter((kind) => kind === 'run').length).toBe(0);
    expect(upstreamSince(switchUpstreamMark, isGetRunPath).length).toBe(0);

    // Opening Artifacts without a selected file issues O(1) files/tables reads and 0 preview/output reads.
    const artifactsMark = session.bffCalls.length;
    const artifactsUpstreamMark = proxy.seen.length;
    await openTab(session, 'Artifacts');
    await eventually(() => page.locator('main').innerText()).toContain('z-batch');
    const artifactsReads = readKindsSince(session, artifactsMark);
    expect(artifactsReads).toContain('files');
    expect(artifactsReads).not.toContain('preview');
    expect(artifactsReads).not.toContain('output');
    expect(upstreamSince(artifactsUpstreamMark, (call) => call.path.includes('/preview')).length).toBe(0);
    expect(upstreamSince(artifactsUpstreamMark, isGetRunPath).length).toBe(0);

    // Beyond-page-1 file pagination: page 1 is bounded (<= 50 files), Next page returns disjoint paths with O(1) /files request.
    await eventually(() => page.locator('#tree-pane').innerText()).toMatch(/\b50 on this page\b/);
    const filesNext = page.getByTestId('files-next');
    await eventually(() => filesNext.count()).toBe(1);
    await ensureDirOpen(page, 'z-batch');
    await eventually(() => page.locator('details[data-dir="z-batch"] a[data-path]').count()).toBeGreaterThan(0);
    const filePage1Paths = await page.locator('[data-testid="tree"] a[data-path]').evaluateAll((links) => links.map((a) => a.getAttribute('data-path') ?? ''));
    expect(filePage1Paths.length).toBeGreaterThan(0);
    expect(filePage1Paths.length).toBeLessThanOrEqual(50);
    expect(filePage1Paths).not.toContain('z-batch/item-055.txt');

    const filesPage2UpstreamMark = proxy.seen.length;
    await filesNext.click();
    await session.idle();
    expect(upstreamSince(filesPage2UpstreamMark, isRunFilesPath).length).toBe(1);
    await ensureDirOpen(page, 'z-batch');
    await eventually(() => page.locator('[data-testid="tree"] a[data-path="z-batch/item-055.txt"]').count()).toBe(1);
    const filePage2Paths = await page.locator('[data-testid="tree"] a[data-path]').evaluateAll((links) => links.map((a) => a.getAttribute('data-path') ?? ''));
    expect(filePage2Paths.length).toBeGreaterThan(0);
    expect(filePage2Paths).toContain('z-batch/item-055.txt');
    for (const filePath of filePage2Paths) {
      if (filePath) expect(filePage1Paths).not.toContain(filePath);
    }

    // Beyond-page-1 file search: searching item-055.txt finds and selects the file beyond page 1, then clearing restores listing.
    const fileSearchUpstreamMark = proxy.seen.length;
    await page.getByTestId('tree-search').fill('item-055.txt');
    await page.getByTestId('tree-search').press('Enter');
    await session.idle();
    expect(upstreamSince(fileSearchUpstreamMark, isRunFilesPath).length).toBe(1);
    await ensureDirOpen(page, 'z-batch');
    const matchedFile = page.locator('[data-testid="tree"] a[data-path="z-batch/item-055.txt"]');
    await eventually(() => matchedFile.count()).toBe(1);
    await matchedFile.click();
    await session.idle();
    expect(new URL(page.url()).searchParams.get('path')).toBe('z-batch/item-055.txt');
    await eventually(() => page.getByTestId('preview').innerText()).toContain('batch item 055');

    await page.getByTestId('tree-search').fill('');
    await page.getByTestId('tree-search').press('Enter');
    await session.idle();
    expect(new URL(page.url()).searchParams.get('q')).toBeNull();

    // Opening Hardware issues at most 1 bounded Bifrost hardware query, 0 get_run calls, and renders recorded charts.
    const hwMark = session.bffCalls.length;
    const hwUpstreamMark = proxy.seen.length;
    await openTab(session, 'Hardware');
    await session.idle();
    await eventually(() => page.getByTestId('hw-charts').count()).toBe(1);
    await eventually(() => page.locator('[data-testid="hw-charts"] [data-testid="chart-plot"]').count()).toBeGreaterThan(0);
    expect(readKindsSince(session, hwMark).filter((kind) => kind === 'hardware').length).toBeLessThanOrEqual(1);
    expect(upstreamSince(hwUpstreamMark, isGetRunPath).length).toBe(0);

    // Opening Lineage issues at most 1 bounded judgments query and 0 get_run calls.
    const lineageMark = session.bffCalls.length;
    const lineageUpstreamMark = proxy.seen.length;
    await openTab(session, 'Lineage');
    await session.idle();
    expect(readKindsSince(session, lineageMark).filter((kind) => kind === 'judgments').length).toBeLessThanOrEqual(1);
    expect(upstreamSince(lineageUpstreamMark, isGetRunPath).length).toBe(0);

    // Direct link, reload, Back, and Forward preserve exact URL state and rendered Run.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'parameters', run: A.trialBeta.runId }));
    await eventually(() => page.locator('main').innerText()).toContain('sgd');
    await page.reload({ waitUntil: 'load' });
    await session.idle();
    await eventually(() => page.locator('main').innerText()).toContain('sgd');

    await openTab(session, 'Lineage');
    await eventually(() => new URL(page.url()).searchParams.get('tab')).toBe('lineage');
    await page.goBack();
    await session.idle();
    await eventually(() => new URL(page.url()).searchParams.get('tab')).toBe('parameters');
    await page.goForward();
    await session.idle();
    await eventually(() => new URL(page.url()).searchParams.get('tab')).toBe('lineage');

    // Delayed obsolete response held via page.route cannot overwrite the current selection.
    await open(session, experimentUrl(A.key, A.experiment, { tab: 'metrics', run: A.trialAlpha.runId }));
    const runPicker = page.locator('[data-testid="run-pick"], select#run-pick').first();
    await eventually(() => runPicker.locator(`option[value="${A.trialBeta.runId}"]`).count()).toBe(1);
    const pickerIds = await runPicker.locator('option').evaluateAll((opts) => opts.map((o) => (o as HTMLOptionElement).value));
    const thirdRunId = pickerIds.find((id) => id && id !== A.trialAlpha.runId && id !== A.trialBeta.runId);
    expect(thirdRunId).toBeTruthy();
    const gate = await holding(session, /\/cards\/experiment/);
    await runPicker.selectOption(A.trialBeta.runId);
    await eventually(() => gate.held.length).toBeGreaterThanOrEqual(1);
    const betaHeldCount = gate.held.length;

    await runPicker.selectOption(thirdRunId!);
    await eventually(() => gate.held.length).toBeGreaterThan(betaHeldCount);

    // Release thirdRunId (newer) first, then trial-beta (obsolete) late.
    for (let index = betaHeldCount; index < gate.held.length; index += 1) {
      await gate.release(index);
    }
    await eventually(() => new URL(page.url()).searchParams.get('run')).toBe(thirdRunId);

    for (let index = 0; index < betaHeldCount; index += 1) {
      await gate.release(index);
    }
    await gate.stop();
    await session.idle();
    expect(new URL(page.url()).searchParams.get('run')).toBe(thirdRunId);
    expect(await runPicker.inputValue()).toBe(thirdRunId);
  } finally {
    await session.context.close();
  }
}, timeout);

test('Scenario 4: unauthorized scoped principal and second tenant cannot read another tenant listings, bytes, or tables', async () => {
  // 1. Unauthorized scoped principal in Tenant A (zero roles).
  const denied = await signIn([{ key: A.key, apiKey: A.adminKey, label: 'denied', assignments: [] }]);
  try {
    const bffDenied = await browserPost(denied.page, `/t/${A.key}/cards/experiment`, {
      reads: [
        { read: 'runs', query: { experiment: { exact: A.experiment } } },
        { read: 'run', run_id: A.trialAlpha.runId },
        { read: 'files', run_id: A.trialAlpha.runId, query: {} },
        { read: 'output', table_name: A.trialAlpha.populatedTable, run_id: A.trialAlpha.runId },
      ],
    });
    const deniedBody = bffDenied.text;
    expect(deniedBody).not.toContain(A.trialAlpha.runName);
    expect(deniedBody).not.toContain('alpha-0000');
    expect(deniedBody).not.toContain('adamw');
    if (bffDenied.ok) {
      const parsed = JSON.parse(deniedBody) as { results?: Array<{ ok: boolean }> } | Array<{ ok: boolean }>;
      const outcomes = Array.isArray(parsed) ? parsed : (parsed.results ?? []);
      expect(outcomes.length).toBeGreaterThan(0);
      expect(outcomes.every((outcome) => outcome.ok === false)).toBe(true);
    } else {
      expect([401, 403]).toContain(bffDenied.status);
    }

    // Browser UI visit as bare principal refuses without leaking Run data.
    await open(denied, experimentUrl(A.key, A.experiment));
    const deniedPageText = await denied.page.locator('main').innerText();
    expect(deniedPageText).not.toContain(A.trialAlpha.runName);
    expect(deniedPageText).not.toContain('adamw');
  } finally {
    await denied.context.close();
  }

  // 2. Tenant B admin cannot read Tenant A's Runs, files, or native tables.
  const tenantB = await signIn([{ key: B.key, apiKey: B.adminKey }]);
  try {
    const crossFromB = await browserPost(tenantB.page, `/t/${B.key}/cards/experiment`, {
      reads: [
        { read: 'run', run_id: A.trialAlpha.runId },
        { read: 'files', run_id: A.trialAlpha.runId, query: {} },
        { read: 'output', table_name: A.trialAlpha.populatedTable, run_id: A.trialAlpha.runId },
      ],
    });
    const crossFromBBody = crossFromB.text;
    expect(crossFromBBody).not.toContain(A.trialAlpha.runName);
    expect(crossFromBBody).not.toContain('alpha-0000');
    expect(crossFromBBody).not.toContain('adamw');
    if (crossFromB.ok) {
      const parsed = JSON.parse(crossFromBBody) as { results?: Array<{ ok: boolean }> } | Array<{ ok: boolean }>;
      const outcomes = Array.isArray(parsed) ? parsed : (parsed.results ?? []);
      expect(outcomes.length).toBeGreaterThan(0);
      expect(outcomes.every((outcome) => outcome.ok === false)).toBe(true);
    } else {
      expect([401, 403, 404]).toContain(crossFromB.status);
    }

    // Visiting Tenant A's route without a Tenant A session redirects to login / refuses.
    await tenantB.page.goto(`${fixture.origin}${experimentUrl(A.key, A.experiment)}`, { waitUntil: 'load' });
    expect(await tenantB.page.locator('body').innerText()).not.toContain(A.trialAlpha.runName);
  } finally {
    await tenantB.context.close();
  }

  // 3. Tenant A admin cannot read Tenant B's Runs, files, or native tables.
  const tenantA = await signIn([{ key: A.key, apiKey: A.adminKey }]);
  try {
    const crossFromA = await browserPost(tenantA.page, `/t/${A.key}/cards/experiment`, {
      reads: [
        { read: 'run', run_id: B.runId },
        { read: 'files', run_id: B.runId, query: {} },
        { read: 'output', table_name: B.tableName, run_id: B.runId },
      ],
    });
    const crossFromABody = crossFromA.text;
    expect(crossFromABody).not.toContain(B.runName);
    expect(crossFromABody).not.toContain('TENANT_B_CONFIDENTIAL_BYTES');
    expect(crossFromABody).not.toContain('beta-secret-0000');
    if (crossFromA.ok) {
      const parsed = JSON.parse(crossFromABody) as { results?: Array<{ ok: boolean }> } | Array<{ ok: boolean }>;
      const outcomes = Array.isArray(parsed) ? parsed : (parsed.results ?? []);
      expect(outcomes.length).toBeGreaterThan(0);
      expect(outcomes.every((outcome) => outcome.ok === false)).toBe(true);
    } else {
      expect([401, 403, 404]).toContain(crossFromA.status);
    }
  } finally {
    await tenantA.context.close();
  }
}, timeout);
