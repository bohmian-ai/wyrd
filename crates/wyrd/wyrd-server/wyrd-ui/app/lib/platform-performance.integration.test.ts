/**
 * Console → Performance on a real wyrd-server, through the recording proxy,
 * the production BFF and Chromium. A local Prometheus-compatible backend
 * answers `api/v1/query_range` with two replicas, `replica-a` and
 * `replica-b`, and a query carrying `replica="…"` gets that replica's series
 * alone. Each replica's unsuccessful-run outcome is named after it, so the
 * page's table shows whose series it holds.
 *
 * The file runs `wyrd-server migrate`, serves the built binary against the
 * wrapper's database, and creates the platform admin with `wyrd-server setup`.
 * The configured journey serves with `WYRD_PLATFORM_METRICS_URL` and
 * self-collected traces; the unconfigured one restarts the same server
 * without either. Skipped unless `WYRD_UI_INTEGRATION=1`; build the server
 * and the UI first:
 *
 *     mise run build:server && pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build
 *     scripts/postgres/with-test-postgres.sh -- bash -lc 'WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/platform-performance.integration.test.ts'
 */
import { spawn, type ChildProcess } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { Browser, BrowserContext, Page } from 'playwright';
import { afterAll, afterEach, beforeAll, expect, test } from 'vitest';
import { browserContext, launch, type Bff, type RecordingProxy } from './board-test-support';

const live = process.env.WYRD_UI_INTEGRATION === '1';
const ROOT = fileURLToPath(new URL('../../../../../../', import.meta.url));
const BIN = resolve(ROOT, process.env.CARGO_TARGET_DIR ?? 'target', 'debug', 'wyrd-server');
const ORIGIN = 'http://localhost:3917';
const USERNAME = 'perf-admin';
const PASSWORD = 'performance journey password';
const REPLICAS = ['replica-a', 'replica-b'];
/** The page's metrics refresh interval, from `platform-performance.tsx`. */
const REFRESH_MS = 15_000;
const PAGE = '/platform/ui/performance?section=verification';

const eventually = <T>(read: () => T | Promise<T>) => expect.poll(read, { timeout: 30_000, interval: 200 });

/** A free loopback port. */
const freePort = () =>
  new Promise<number>((done) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as AddressInfo;
      probe.close(() => done(port));
    });
  });

/** Run the server binary's `args` to completion, feeding `input`; resolves with its stdout. */
function run(args: string[], input = '', env: NodeJS.ProcessEnv = process.env): Promise<string> {
  return new Promise((done, fail) => {
    const child = spawn(BIN, args, { cwd: ROOT, env, stdio: ['pipe', 'pipe', 'inherit'] });
    const out: Buffer[] = [];
    child.stdout.on('data', (chunk: Buffer) => out.push(chunk));
    child.once('error', fail);
    child.once('exit', (code) => (code === 0 ? done(Buffer.concat(out).toString()) : fail(new Error(`wyrd-server ${args[0]} exited with ${code}`))));
    child.stdin.end(input);
  });
}

/**
 * A Prometheus `api/v1/query_range` stand-in. Every query it answers is
 * recorded; each series carries its replica and an outcome named after it,
 * with one point per step from start to end.
 */
function prometheus() {
  const queries: string[] = [];
  const server = createServer((incoming, outgoing) => {
    const chunks: Buffer[] = [];
    incoming.on('data', (chunk: Buffer) => chunks.push(chunk));
    incoming.on('end', () => {
      const form = new URLSearchParams(Buffer.concat(chunks).toString());
      const query = form.get('query') ?? '';
      queries.push(query);
      const [start, end, step] = ['start', 'end', 'step'].map((key) => Number(form.get(key)));
      const only = /replica="([^"]+)"/.exec(query)?.[1];
      const result = (only ? [only] : REPLICAS).map((replica, index) => {
        const value = String((index + 1) * (query.includes('_bytes') ? 2 ** 30 : 1));
        const values: [number, string][] = [];
        for (let t = start; t <= end; t += step) values.push([t, value]);
        return { metric: { replica, role: 'server', operation: 'write', outcome: `${replica}-errored` }, values };
      });
      outgoing.writeHead(incoming.url?.endsWith('/api/v1/query_range') ? 200 : 404, { 'content-type': 'application/json' });
      outgoing.end(JSON.stringify({ status: 'success', data: { resultType: 'matrix', result } }));
    });
  });
  return { queries, server };
}

let bind: number;
let dataDir: string;
let wyrd: ChildProcess | undefined;
let backend: ReturnType<typeof prometheus>;
let proxy: RecordingProxy;
let bff: Bff;
let chrome: Browser;

/** Serve the binary on the suite's port and data directory with `env` added, once it is ready. */
async function serve(env: NodeJS.ProcessEnv) {
  const [grpc, peer] = [await freePort(), await freePort()];
  wyrd = spawn(BIN, [], {
    cwd: dataDir,
    env: {
      ...process.env,
      WYRD_LOG: process.env.WYRD_LOG ?? 'warn',
      WYRD_SERVER_BIND: `127.0.0.1:${bind}`,
      WYRD_GRPC_BIND: `127.0.0.1:${grpc}`,
      WYRD_BIFROST_PEER_BIND_ADDR: `127.0.0.1:${peer}`,
      WYRD_BIFROST_DATA_DIR: join(dataDir, 'bifrost'),
      WYRD_METRICS_ENABLED: '0',
      // Sign-in admission derives its source pseudonyms under a KMS key; a file key outlives the restart.
      WYRD_KMS_BACKEND: 'file',
      WYRD_KMS_ACTIVE_KEY: 'v1',
      WYRD_KMS_KEY_DIR: join(dataDir, 'kms'),
      ...env,
    },
    stdio: ['ignore', 'inherit', 'inherit'],
  });
  const exited = new Promise<never>((_, fail) => wyrd!.once('exit', (code) => fail(new Error(`wyrd-server exited with ${code} before it was ready`))));
  const ready = (async () => {
    for (;;) {
      const answer = await fetch(`http://127.0.0.1:${bind}/readyz`).catch(() => null);
      if (answer?.ok) return;
      await new Promise((wait) => setTimeout(wait, 500));
    }
  })();
  await Promise.race([ready, exited]);
}

/** Stop the served binary and wait for it to exit. */
async function stop() {
  const child = wyrd;
  wyrd = undefined;
  if (!child || child.exitCode !== null) return;
  const gone = new Promise((done) => child.once('exit', done));
  child.kill('SIGINT');
  await gone;
}

beforeAll(async () => {
  if (!live) return;
  bind = await freePort();
  dataDir = await mkdtemp(join(tmpdir(), 'wyrd-performance-'));
  await mkdir(join(dataDir, 'kms'), { mode: 0o700 });
  await writeFile(join(dataDir, 'kms', 'v1'), randomBytes(32).toString('base64'), { mode: 0o600 });
  backend = prometheus();
  await new Promise<void>((done) => backend.server.listen(0, '127.0.0.1', done));
  await run(['migrate']);
  await serve({ WYRD_PLATFORM_METRICS_URL: `http://127.0.0.1:${(backend.server.address() as AddressInfo).port}/`, WYRD_SELF_COLLECT_SERVER_TRACES: '1' });
  await run(['setup', '--tenant', 'perf', '--admin-username', USERNAME, '--admin-password-stdin', '--server', `http://127.0.0.1:${bind}`], `${PASSWORD}\n`);
  ({ proxy, bff, chrome } = await launch({ server: `http://127.0.0.1:${bind}`, origin: ORIGIN }));
}, 180_000);

afterAll(async () => {
  await chrome?.close();
  bff?.stop();
  proxy?.server.close();
  await stop();
  backend?.server.close();
  if (dataDir) await rm(dataDir, { recursive: true, force: true });
});

/** Contexts a journey opened; each is closed after its journey, so no page keeps polling into the next. */
const contexts: BrowserContext[] = [];
afterEach(async () => {
  for (const context of contexts.splice(0)) await context.close();
});

/** A page signed in to the platform console as the setup administrator. */
async function signedIn(): Promise<Page> {
  const context = await chrome.newContext(browserContext);
  contexts.push(context);
  const page = await context.newPage();
  page.setDefaultTimeout(30_000);
  await page.goto(`${ORIGIN}/platform`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(USERNAME);
  await page.getByLabel('Password').fill(PASSWORD);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL((url) => url.pathname.startsWith('/platform/ui'));
  return page;
}

/** The telemetry reads the BFF sent upstream since `from`, by endpoint. */
function telemetry(from: number) {
  const since = proxy.seen.slice(from).map((entry) => entry.path.split('?')[0]);
  const count = (path: string) => since.filter((each) => each === `/platform/telemetry/${path}`).length;
  return { status: count('status'), metrics: count('metrics/query'), traces: count('traces/search') };
}

/** Whether every upstream request since `from` has been answered. */
const settled = (from: number) => proxy.seen.slice(from).every((entry) => entry.done !== undefined);

test.skipIf(!live)(
  'configured telemetry: a replica change and Back reload metrics alone; a range change reloads the view',
  async () => {
    const page = await signedIn();
    const failures = page.getByRole('region', { name: 'Unsuccessful runs' });
    const traces = page.getByRole('region', { name: 'Slowest recent traces' });
    const replica = page.getByLabel('Replica');

    let mark = proxy.seen.length;
    await page.goto(`${ORIGIN}${PAGE}`, { waitUntil: 'networkidle' });
    for (const name of REPLICAS) {
      await failures.getByText(`${name}-errored`, { exact: true }).waitFor();
      await eventually(() => replica.locator(`option[value="${name}"]`).count()).toBe(1);
    }
    await page.getByRole('navigation', { name: 'Performance sections' }).waitFor();
    await eventually(() => settled(mark)).toBe(true);
    expect(telemetry(mark)).toEqual({ status: 1, metrics: 1, traces: 1 });
    await eventually(() => traces.getByText('Reading traces…').count()).toBe(0);
    const traceRows = await traces.locator('tbody').innerText();

    mark = proxy.seen.length;
    const asked = backend.queries.length;
    await replica.selectOption('replica-b');
    await page.waitForURL((url) => url.searchParams.get('replica') === 'replica-b');
    await failures.getByText('replica-b-errored', { exact: true }).waitFor();
    await eventually(() => failures.getByText('replica-a-errored', { exact: true }).count()).toBe(0);
    await page.getByText('queued in total; active replica-b only').waitFor();
    await eventually(() => settled(mark)).toBe(true);
    expect(telemetry(mark)).toEqual({ status: 0, metrics: 1, traces: 0 });
    const scoped = backend.queries.slice(asked).filter((query) => query.includes('replica="'));
    expect(scoped.length).toBeGreaterThan(0);
    expect(scoped.every((query) => query.includes('replica="replica-b"'))).toBe(true);
    expect(await traces.locator('tbody').innerText()).toBe(traceRows);

    mark = proxy.seen.length;
    await page.goBack();
    await page.waitForURL((url) => !url.searchParams.has('replica'));
    await eventually(() => replica.inputValue()).toBe('all');
    for (const name of REPLICAS) await failures.getByText(`${name}-errored`, { exact: true }).waitFor();
    await eventually(() => telemetry(mark).metrics).toBe(1);
    await eventually(() => settled(mark)).toBe(true);
    expect(telemetry(mark)).toEqual({ status: 0, metrics: 1, traces: 0 });
    expect(await traces.locator('tbody').innerText()).toBe(traceRows);

    mark = proxy.seen.length;
    await page.getByRole('group', { name: 'Range' }).getByRole('link', { name: '1 hour' }).click();
    await page.waitForURL((url) => url.searchParams.get('range') === '1h');
    await eventually(() => settled(mark) && telemetry(mark).traces === 1).toBe(true);
    expect(telemetry(mark)).toEqual({ status: 1, metrics: 1, traces: 1 });
    for (const name of REPLICAS) await failures.getByText(`${name}-errored`, { exact: true }).waitFor();
  },
  120_000
);

test.skipIf(!live)(
  'unconfigured telemetry: the page says so and reads nothing more',
  async () => {
    await stop();
    await serve({ WYRD_SELF_COLLECT_SERVER_TRACES: '0' });
    const page = await signedIn();
    const asked = backend.queries.length;

    const mark = proxy.seen.length;
    await page.goto(`${ORIGIN}${PAGE}`, { waitUntil: 'networkidle' });
    await page.getByTestId('perf-unconfigured').waitFor();
    await page.getByText('No telemetry history is configured').waitFor();
    await eventually(() => page.getByLabel('Replica').count()).toBe(0);
    await eventually(() => page.getByRole('group', { name: 'Range' }).count()).toBe(0);
    await eventually(() => page.getByRole('navigation', { name: 'Performance sections' }).count()).toBe(0);
    await eventually(() => settled(mark)).toBe(true);
    expect(telemetry(mark)).toEqual({ status: 1, metrics: 0, traces: 0 });

    // Past one refresh interval, an unconfigured page has polled nothing.
    const idle = proxy.seen.length;
    await page.waitForTimeout(REFRESH_MS + 2_000);
    expect(proxy.seen.slice(idle).map((entry) => entry.path)).toEqual([]);
    expect(backend.queries.length).toBe(asked);

    // Another replica in the same document, then Back: still no telemetry read.
    const moved = proxy.seen.length;
    await page.waitForFunction(() => '__reactRouterDataRouter' in globalThis);
    await page.evaluate((to) => (globalThis as unknown as { __reactRouterDataRouter: { navigate: (to: string) => Promise<void> } }).__reactRouterDataRouter.navigate(to), `${PAGE}&replica=replica-b`);
    await page.waitForURL((url) => url.searchParams.get('replica') === 'replica-b');
    await page.getByTestId('perf-unconfigured').waitFor();
    await page.goBack();
    await page.waitForURL((url) => !url.searchParams.has('replica'));
    await page.getByTestId('perf-unconfigured').waitFor();
    await eventually(() => settled(moved)).toBe(true);
    expect(telemetry(moved)).toEqual({ status: 0, metrics: 0, traces: 0 });
    expect(backend.queries.length).toBe(asked);
  },
  120_000
);
