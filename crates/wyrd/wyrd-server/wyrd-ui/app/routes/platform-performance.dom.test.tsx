// @vitest-environment jsdom
/**
 * Console → Performance: changing the replica rereads the section's metrics
 * alone, a late reply for another replica never replaces the shown one, and
 * the refresh tick rereads the replica the URL names.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';

/** Every `/platform` call the page made: path and, for metrics, the replica it read. */
let calls: { path: string; replica: string | null }[] = [];
/** Replies the test holds, by the replica they read; released on demand. */
const held = new Map<string, () => void>();
let holding: string | null = null;

const status = { metrics: 'available', traces: { state: 'available', sample_ratio: 1, retention_days: 7, staged: 0, dropped: 0 }, scrape_interval_seconds: 15 };

/** A metrics batch whose every panel draws one line per replica read, valued by replica so lines tell them apart. */
function batch(panels: { panel: string; replica?: string }[]) {
  const from = '2026-12-16T11:00:00Z';
  const to = '2026-12-16T12:00:00Z';
  const lines = (replica?: string) => (replica ? [replica] : ['r1', 'r2']).map((name) => ({ labels: { replica: name }, points: [{ t: Date.parse(to) / 1000, v: name === 'r1' ? 1 : 2 }] }));
  return { from, to, step_seconds: 3600, panels: panels.map((read) => ({ ...read, outcome: { series: { unit: 'bytes', freshness: 'live', latest_sample: to, series: lines(read.replica), truncated: false } } })) };
}

const session = {
  async api(method: string, path: string, body?: { panels?: { panel: string; replica?: string }[] }) {
    if (path === '/telemetry/status') {
      calls.push({ path, replica: null });
      return Response.json(status);
    }
    if (path === '/telemetry/traces/search') {
      calls.push({ path, replica: null });
      return Response.json({ traces: [{ trace_id: 'slow-1', operation: 'bifrost.query', subsystem: 'bifrost', replica: 'r1', start_time: '2026-12-16T11:30:00Z', duration_ns: 2e9, outcome: 'ok' }] });
    }
    const replica = body?.panels?.find((read) => read.replica)?.replica ?? null;
    calls.push({ path, replica });
    if (holding !== null && replica === holding) await new Promise<void>((release) => held.set(holding!, release));
    return Response.json(batch(body?.panels ?? []));
  },
};

vi.mock('~/server/platform', () => ({
  consoleRead: (_args: unknown, read: (session: unknown, url: URL) => Promise<unknown>) => read(session, new URL((_args as { request: Request }).request.url)),
}));
vi.mock('~/components/settings/SeriesChart', () => ({
  SeriesChart: ({ label, series }: { label: string; series: { label: string; values: (number | null)[] }[] }) => (
    <ul aria-label={label}>
      {series.map((line) => (
        <li key={line.label}>{`${line.label}=${line.values.filter((value) => value !== null).join(',')}`}</li>
      ))}
    </ul>
  ),
}));

const { default: PlatformPerformance, loader, shouldRevalidate } = await import('./platform-performance');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

/** The page's refresh tick, captured from its interval. */
let tick: (() => void) | undefined;

beforeEach(() => {
  calls = [];
  held.clear();
  holding = null;
  tick = undefined;
  // The memory router builds its loader requests with jsdom's AbortSignal, which Node's Request refuses.
  vi.stubGlobal(
    'Request',
    class {
      readonly url: string;
      readonly method: string;
      readonly signal?: AbortSignal;
      constructor(url: string | URL, init: { method?: string; signal?: AbortSignal } = {}) {
        this.url = String(url);
        this.method = init.method ?? 'GET';
        this.signal = init.signal;
      }
    },
  );
  const interval = globalThis.setInterval;
  vi.spyOn(globalThis, 'setInterval').mockImplementation(((handler: () => void, ms?: number) => {
    if (ms === 15_000) tick = handler;
    return interval(() => undefined, 1 << 30);
  }) as typeof setInterval);
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

/** Let pending loads, streamed answers and renders settle. */
const settle = () =>
  act(async () => {
    for (let i = 0; i < 20; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });

test('replica changes reload metrics alone', async () => {
  const router = createMemoryRouter([{ path: '/platform/ui/performance', Component: PlatformPerformance, loader, shouldRevalidate }], { initialEntries: ['/platform/ui/performance?section=memory'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();

  const lines = () => [...container.querySelectorAll('ul[aria-label="Managed memory in use"] li')].map((line) => line.textContent);
  const trace = () => container.querySelector('[data-testid="platform-trace"]')?.textContent;
  expect(calls.map((call) => call.path)).toEqual(['/telemetry/status', '/telemetry/traces/search', '/telemetry/metrics/query']);
  expect(lines()).toEqual(['r1=1', 'r2=2']);
  expect(trace()).toBe('slow-1');

  // r1's reply is held while r2 is chosen; the late r1 answer never replaces r2's lines.
  calls = [];
  holding = 'r1';
  await act(async () => void router.navigate('/platform/ui/performance?section=memory&replica=r1'));
  await settle();
  holding = null;
  await act(async () => void router.navigate('/platform/ui/performance?section=memory&replica=r2'));
  await settle();
  expect(lines()).toEqual(['r2=2']);
  expect(calls.filter((call) => call.path !== '/telemetry/metrics/query')).toEqual([]);
  await act(async () => held.get('r1')?.());
  await settle();
  expect(lines()).toEqual(['r2=2']);
  expect(trace()).toBe('slow-1');

  // Back to r1 rereads r1, and the refresh tick rereads what the URL names now.
  await act(async () => void router.navigate(-1));
  await settle();
  expect(lines()).toEqual(['r1=1']);
  const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible');
  await act(async () => tick?.());
  await settle();
  visibility.mockRestore();
  expect(lines()).toEqual(['r1=1']);
  expect(trace()).toBe('slow-1');
  expect(calls).toEqual([
    { path: '/telemetry/metrics/query', replica: 'r1' },
    { path: '/telemetry/metrics/query', replica: 'r2' },
    { path: '/telemetry/metrics/query', replica: 'r1' },
    { path: '/telemetry/metrics/query', replica: 'r1' },
  ]);
});

test('back to the page’s own replica selection rereads its metrics at once', async () => {
  const router = createMemoryRouter([{ path: '/platform/ui/performance', Component: PlatformPerformance, loader, shouldRevalidate }], { initialEntries: ['/platform/ui/performance?section=memory'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();
  await act(async () => void router.navigate('/platform/ui/performance?section=memory&replica=r1'));
  await settle();

  calls = [];
  await act(async () => void router.navigate(-1));
  await settle();
  expect(calls).toEqual([{ path: '/telemetry/metrics/query', replica: null }]);
  expect([...container.querySelectorAll('ul[aria-label="Managed memory in use"] li')].map((line) => line.textContent)).toEqual(['r1=1', 'r2=2']);
});
