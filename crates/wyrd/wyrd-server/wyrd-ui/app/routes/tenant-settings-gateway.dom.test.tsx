// @vitest-environment jsdom
/**
 * Settings → LLM Gateway Overview in a memory router: each panel and the
 * model page stream on their own, a refused or failed panel leaves its
 * siblings, and model paging reads only the model page over the frozen window.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import type { Problem } from 'wyrd-ai-ui/loaders';
import { frozenWindow, loadModels, loadPanels, rangeOf, type ModelKey, type ModelPage, type Read, type Window } from '$lib/gateway';

vi.mock('$lib/gateway', async (original) => ({ ...(await original<typeof import('$lib/gateway')>()), loadPanels: vi.fn(), loadModels: vi.fn() }));
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => ({}) }));
/** The administration view the next Overview load reads; a test holds or refuses it. */
let overviewView: () => Promise<unknown>;
const VIEW = { recording: { staged: 0, dropped: 0, last_staged_at: null, last_dropped_at: null, last_drop_reason: null }, deployments: [], next: null };
vi.mock('$lib/server/admin', async (original) => ({
  ...(await original<typeof import('$lib/server/admin')>()),
  read: () => overviewView(),
}));
vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ session: { tenantKey: 'a', tenantName: 'A', client: () => ({}), api: () => undefined }, url: new URL(request.url) }),
}));
vi.mock('~/components/settings/SeriesChart', () => ({ SeriesChart: ({ label }: { label: string }) => <ul aria-label={label} /> }));

const { default: TenantSettingsGateway, loader, shouldRevalidate } = await import('./tenant-settings-gateway');
const { loader: modelsLoader } = await import('./tenant-settings-gateway-models');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const ok = <T,>(value: T): Promise<Read<T>> => Promise.resolve({ value, problem: null });
const held = <T,>() => {
  let release!: (value: T) => void;
  return { promise: new Promise<T>((resolve) => (release = resolve)), release };
};
const timeline = { x: [0], succeeded: [1], failed: [0], refused: [0], p50: [0.1], p95: [0.2] };
const row = (i: number) => ({ deployment: 'd', model: `m${String(i).padStart(2, '0')}`, requests: 1, failed: 0, refused: 0, unpriced: 0, p95: 0.2, tokens: {}, costs: [] });
/** 51 recorded models: the first page holds 50 and names the next. */
const pageOf = (cursor: { after: ModelKey } | { before: ModelKey } | null): ModelPage =>
  cursor && 'after' in cursor
    ? { rows: [row(50)], next: null, previous: ['d', 'm50'], tokens: null, costs: null }
    : { rows: Array.from({ length: 50 }, (_, i) => row(i)), next: ['d', 'm49'], previous: null, tokens: null, costs: null };

/** What each Overview load and each model-page read was asked for. */
let panelReads: { window: Window; deployment: string | null; signal?: AbortSignal }[] = [];
let modelReads: { window: Window; deployment: string | null; cursor: unknown }[] = [];
/** The panels and model page the next loads answer; each test holds or refuses some. */
let panels: () => ReturnType<typeof loadPanels>;
let models: (cursor: { after: ModelKey } | { before: ModelKey } | null) => Promise<Read<ModelPage>>;

beforeEach(() => {
  panelReads = [];
  modelReads = [];
  overviewView = async () => VIEW;
  vi.mocked(loadPanels).mockImplementation((_executor, _range, window, deployment, signal) => {
    panelReads.push({ window, deployment, signal });
    return panels();
  });
  vi.mocked(loadModels).mockImplementation((_executor, window, deployment, cursor) => {
    modelReads.push({ window, deployment, cursor });
    return models(cursor);
  });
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
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

/** Let pending loads, streamed answers and renders settle. */
const settle = () =>
  act(async () => {
    for (let i = 0; i < 20; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });

async function open(entry: string) {
  const router = createMemoryRouter(
    [
      { path: '/t/:tenantKey/settings/gateway', Component: TenantSettingsGateway, loader, shouldRevalidate },
      { path: '/t/:tenantKey/settings/gateway/models', loader: modelsLoader },
    ],
    { initialEntries: [entry] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();
  const has = (testid: string) => container.querySelector(`[data-testid="${testid}"]`) !== null;
  const text = (testid: string) => container.querySelector(`[data-testid="${testid}"]`)?.textContent ?? '';
  const shown = () => [...container.querySelectorAll('tr[data-model]')].map((tr) => tr.getAttribute('data-model'));
  return { router, container, has, text, shown };
}

test('gateway streams siblings and pages a frozen window', async () => {
  const costs = held<Read<{ currency: string; amount: string }[]>>();
  panels = () => ({ tiles: ok({ requests: 51, failed: 0, refused: 51, unpriced: 0 }), costs: costs.promise, outcomes: ok(timeline), latency: ok(timeline) });
  models = (cursor) => ok(pageOf(cursor));
  const { router, container, has, shown } = await open('/t/a/settings/gateway');

  // Entering without `at` redirects to one frozen window; the redirect itself read no panel.
  const at = router.state.location.search.match(/at=(\d+)/)?.[1];
  expect(at).toBeDefined();
  const window = frozenWindow(rangeOf(null), at!);
  expect(panelReads).toEqual([{ window, deployment: null, signal: expect.any(AbortSignal) }]);
  expect(modelReads).toEqual([{ window, deployment: null, cursor: null }]);

  // Costs are held: tiles, outcomes, latency and models are already drawn, and costs alone are pending.
  expect(container.textContent).toContain('Requests');
  expect(container.querySelector('ul[aria-label="Requests by outcome"]')).not.toBeNull();
  expect(container.querySelector('ul[aria-label="Call latency"]')).not.toBeNull();
  expect(shown()).toHaveLength(50);
  expect(has('costs-pending')).toBe(true);
  expect(container.textContent).not.toContain('Known cost, USD');
  await act(async () => costs.release({ value: [{ currency: 'USD', amount: '1.50' }], problem: null }));
  await settle();
  expect(has('costs-pending')).toBe(false);
  expect(container.textContent).toContain('Known cost, USD');

  // Next reads only the model page, over the same window, and keeps `at` in the URL.
  await act(async () => (container.querySelector('[data-testid="models-next"]') as HTMLAnchorElement).click());
  await settle();
  expect(new URLSearchParams(router.state.location.search).get('at')).toBe(at);
  expect(new URLSearchParams(router.state.location.search).get('after')).toBe(JSON.stringify(['d', 'm49']));
  expect(shown()).toEqual(['m50']);
  expect(container.querySelector('[data-testid="models"]')?.getAttribute('aria-busy')).toBeNull();
  expect(panelReads).toHaveLength(1);
  expect(modelReads.slice(1)).toEqual([{ window, deployment: null, cursor: { after: ['d', 'm49'] } }]);

  // Back shows the page the page loader read, reading nothing.
  await act(async () => void router.navigate(-1));
  await settle();
  expect(shown()).toHaveLength(50);
  expect(panelReads).toHaveLength(1);
  expect(modelReads).toHaveLength(2);
});

test('one refused or failed panel leaves its siblings', async () => {
  const page = held<Read<ModelPage>>();
  const denied = { code: 'WYRD_AUTHZ_403_FORBIDDEN', status: 403, title: 'Forbidden' } as Problem;
  panels = () => ({
    tiles: ok({ requests: 51, failed: 0, refused: 51, unpriced: 0 }),
    costs: ok([{ currency: 'USD', amount: '1.50' }]),
    outcomes: Promise.resolve({ value: null, problem: denied }),
    latency: Promise.reject(new Error('Bifrost unreachable')),
  });
  models = () => page.promise;
  const { container, has, text, shown } = await open(`/t/a/settings/gateway?at=${Date.now()}&deployment=prod`);

  // Outcomes are refused and latency failed, each in its own state; the model page is still pending.
  expect(text('outcomes-problem')).toContain("You can't read Gateway calls");
  expect(text('latency-problem')).toContain('Latency is unavailable');
  expect(has('models-pending')).toBe(true);
  expect(container.textContent).toContain('Requests');
  expect(container.textContent).toContain('Known cost, USD');
  expect(panelReads.map((read) => read.deployment)).toEqual(['prod']);

  await act(async () => page.release({ value: pageOf(null), problem: null }));
  await settle();
  expect(has('models-pending')).toBe(false);
  expect(shown()).toHaveLength(50);
  expect(text('outcomes-problem')).toContain("You can't read Gateway calls");
});

test('panels cancelled while the administration view is read never reject unobserved, and a refused view stops them', async () => {
  const { HttpError } = await import('$lib/server/http');
  const unobserved: unknown[] = [];
  const listen = (reason: unknown) => unobserved.push(reason);
  process.on('unhandledRejection', listen);
  try {
    const view = held<unknown>();
    overviewView = () => view.promise;
    const aborted = () => Promise.reject(new DOMException('aborted', 'AbortError'));
    panels = () => ({ tiles: aborted(), costs: aborted(), outcomes: aborted(), latency: aborted() });
    models = () => ok(pageOf(null));
    const args = { params: { tenantKey: 'a' }, request: new Request(`http://ui/t/a/settings/gateway?at=${Date.now()}`, { signal: new AbortController().signal }), context: {} } as never;
    const loading = loader(args);
    await new Promise((resolve) => setTimeout(resolve, 0));
    view.release(VIEW);
    const data = (await loading) as { tiles: Promise<Read<unknown>> };
    expect((await data.tiles).problem).not.toBeNull();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(unobserved).toEqual([]);

    overviewView = () => Promise.reject(new HttpError(403, { code: 'WYRD_AUTHZ_403_FORBIDDEN' }));
    panels = () => ({ tiles: ok({ requests: 0, failed: 0, refused: 0, unpriced: 0 }), costs: ok([]), outcomes: ok(timeline), latency: ok(timeline) });
    await loader(args);
    expect(panelReads.at(-1)?.signal?.aborted).toBe(true);
  } finally {
    process.off('unhandledRejection', listen);
  }
});

test('paging another window never shows the last window’s model page', async () => {
  panels = () => ({ tiles: ok({ requests: 51, failed: 0, refused: 0, unpriced: 0 }), costs: ok([]), outcomes: ok(timeline), latency: ok(timeline) });
  const next = held<Read<ModelPage>>();
  models = (cursor) => ok(pageOf(cursor));
  const at = Date.now();
  const { router, container, shown } = await open(`/t/a/settings/gateway?at=${at}`);
  await act(async () => (container.querySelector('[data-testid="models-next"]') as HTMLAnchorElement).click());
  await settle();
  expect(shown()).toEqual(['m50']);

  await act(async () => void router.navigate(`/t/a/settings/gateway?at=${at - 60_000}`));
  await settle();
  expect(shown()).toHaveLength(50);
  models = (cursor) => (cursor ? next.promise : ok(pageOf(cursor)));
  await act(async () => (container.querySelector('[data-testid="models-next"]') as HTMLAnchorElement).click());
  await settle();
  // This window's next page is read: its first page stays, dimmed, and the last window's page never stands in.
  expect(shown()).toHaveLength(50);
  expect(container.querySelector('[data-testid="models"]')?.getAttribute('aria-busy')).toBe('true');
  await act(async () => next.release({ value: { ...pageOf({ after: ['d', 'm49'] }), rows: [row(77)] }, problem: null }));
  await settle();
  expect(shown()).toEqual(['m77']);
});
