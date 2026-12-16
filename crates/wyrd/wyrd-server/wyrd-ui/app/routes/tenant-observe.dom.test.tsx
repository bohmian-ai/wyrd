// @vitest-environment jsdom
/**
 * The Observe route in a memory router: Metrics belongs to one workspace,
 * Logs facets start closed and a failed facet is named, a log record is read
 * alone without the list, and trace and Query handoffs keep the exact list.
 * Scoped to one Service, it names a removable scope chip the WHERE toolbar and
 * Clear leave alone, and a status line reports the rows actually loaded, zero
 * included, apart from any range total. Inside the tenant shell, a log read
 * that names a new viewer hides the previous viewer's list, record and Recent
 * until the list is read as them, and Back never redisplays their record; a
 * log answer the previous viewer asked for that lands after the list is read
 * as the new viewer never shows. The
 * Traces list's tools wrap rather than sit in a fixed-height bar.
 */
import { Profiler, act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, useLocation, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import type { RecordTableProps } from 'wyrd-ai-ui/loaders';
import { listInputs, readState } from '$lib/observe-host';

// The route's own loader is server code; these tests replace it, so its server modules are never called.
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: vi.fn() }));
vi.mock('~/server/session', () => ({ requireTenantSession: vi.fn() }));
vi.mock('~/components/CompactChart', () => ({ WyrdChart: () => null }));
const { default: TenantObserve, shouldRevalidate } = await import('./tenant-observe');
const { default: TenantLayout, shouldRevalidate: shellRevalidates } = await import('./tenant-layout');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

/** Every browser read, in order, and the reply it awaits. */
let reads: { url: URL; signal?: AbortSignal; reply: (status: number, body: unknown) => void }[] = [];
/** Every page loader run and every `observe/span` read, by URL. */
let lists: string[] = [];
let records: string[] = [];
/** Held page loads by tenant, released by the test. */
let held: Record<string, Promise<void>> = {};
/** A held `observe/span` read inside the shell, released by the test. */
let heldRecord: Promise<void> | undefined;
/** The principal every read answers as; another tab signing in changes it. */
let session = { viewer: 'principal-1' };

beforeEach(() => {
  reads = [];
  lists = [];
  records = [];
  held = {};
  heldRecord = undefined;
  session = { viewer: 'principal-1' };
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
  vi.stubGlobal('fetch', (url: string, init: { signal?: AbortSignal } = {}) => {
    return new Promise<Response>((resolve, reject) => {
      init.signal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
      reads.push({ url: new URL(url, 'http://ui'), signal: init.signal, reply: (status, body) => resolve(Response.json(body, { status })) });
    });
  });
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
  sessionStorage.clear();
});

const RANGE = { from: '2026-12-16T08:00:00.000Z', to: '2026-12-16T09:01:00.000Z' };
const COLUMNS = ['time_unix_nano', 'severity_text', 'service_name', 'body_text', 'exception_type', 'trace_id', 'span_id', 'wyrd_row_id', 'severity_number'];
const LOGS = {
  input: { signal: 'logs', where: [] },
  executed: { sql: 'SELECT * FROM bifrost.logs.records WHERE time_unix_nano >= $1 AND time_unix_nano < $2', params: [RANGE.from, RANGE.to] },
  result: {
    state: 'populated',
    data: {
      rows: {
        columns: COLUMNS.map((name) => ({ name })),
        rows: [
          ['1765872000000000000', 'INFO', 'api', 'first', null, 't1', 's1', 'r1', 9],
          ['1765872001000000000', 'WARN', 'api', 'second', null, 't2', 's2', 'r2', 13],
        ],
      },
    },
  },
};
const SPANS = {
  input: { signal: 'spans', where: [] },
  executed: { sql: 'SELECT * FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1 AND start_time_unix_nano < $2', params: [RANGE.from, RANGE.to] },
  result: {
    state: 'populated',
    data: {
      rows: {
        columns: ['start_time_unix_nano', 'name', 'service_name', 'duration_nano', 'status_code', 'trace_id', 'span_id', 'parent_span_id'].map((name) => ({ name })),
        rows: [['1765872000000000000', 'GET /', 'api', 5_000_000, 1, 't/1', 's1', null]],
      },
    },
  },
};
const record = (key: string, viewer?: string) => ({ input: { log: JSON.parse(key) }, result: { state: 'populated', data: { columns: [{ name: 'body' }], rows: [[`record ${key}${viewer ? ` as ${viewer}` : ''}`]] } } });

/** The page loader's answer: the list for Logs, nothing for Metrics, and a deep-linked log's record. */
async function pageLoader({ params, request }: LoaderFunctionArgs) {
  const url = new URL(request.url);
  lists.push(`${url.pathname}${url.search}`);
  await held[params.tenantKey!];
  const state = { ...readState(url.searchParams), at: undefined };
  const log = url.searchParams.get('log');
  return { tenantKey: params.tenantKey!, viewer: session.viewer, state, range: RANGE, problem: undefined, list: state.signal === 'logs' ? LOGS : state.signal === 'traces' ? SPANS : undefined, series: undefined, record: log ? record(log) : undefined, openLogKey: log };
}

function Where() {
  const location = useLocation();
  return <output data-testid="at">{`${location.pathname}${location.search}`}</output>;
}

async function render(path: string) {
  const router = createMemoryRouter(
    [
      { path: '/t/:tenantKey/observe', Component: TenantObserve, loader: pageLoader, shouldRevalidate },
      {
        path: '/t/:tenantKey/observe/span',
        loader: ({ request }: LoaderFunctionArgs) => {
          const url = new URL(request.url);
          records.push(`${url.pathname}${url.search}`);
          // As the real loader answers: the viewer it read as and the read's `seq`.
          return { viewer: session.viewer, traceId: null, spanId: null, seq: Number(url.searchParams.get('seq')), record: record(url.searchParams.get('log')!) };
        },
      },
      { path: '*', Component: Where },
    ],
    { initialEntries: [path] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();
  return { container, router };
}

async function settle() {
  await act(async () => {
    for (let i = 0; i < 5; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

const metricNames = (tenant: string) => reads.filter((read) => read.url.pathname === `/t/${tenant}/observe/metrics` && !read.url.searchParams.has('facet'));

test('metrics isolates workspace and late replies', async () => {
  const { container, router } = await render('/t/a/observe?signal=metrics');
  expect(metricNames('a')).toHaveLength(1);
  await act(async () => metricNames('a')[0].reply(200, { state: 'populated', data: { columns: [], rows: [['alpha.audit', 'gauge', '1', null, null]] } }));
  expect(container.querySelector('ul[aria-label="Metric names"]')?.textContent).toContain('alpha.audit');

  // B's page is held: the outgoing explorer hides at once and shows none of A's names meanwhile.
  let release!: () => void;
  held.b = new Promise((resolve) => (release = resolve));
  await act(async () => void router.navigate('/t/b/observe?signal=metrics'));
  expect(container.querySelector('[data-panel="metrics"]')).toBeNull();
  await act(async () => release());
  await settle();

  // B reads its own names, and A's never appears in B.
  expect(metricNames('b')).toHaveLength(1);
  expect(container.textContent).not.toContain('alpha.audit');
  await act(async () => metricNames('b')[0].reply(200, { state: 'populated', data: { columns: [], rows: [['beta.audit', 'gauge', '1', null, null]] } }));
  expect(container.querySelector('ul[aria-label="Metric names"]')?.textContent).toContain('beta.audit');
});

test('another workspace shows neither the outgoing filters nor its WHERE draft', async () => {
  const where = encodeURIComponent(JSON.stringify([{ column: 'metric_name', value: 'alpha.audit' }]));
  const { container, router } = await render(`/t/a/observe?signal=metrics&where=${where}`);
  expect(container.textContent).toContain('metric_name = "alpha.audit"');
  const draft = container.querySelector<HTMLInputElement>('#where_sql')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(draft, "service_name = 'alpha'");
    draft.dispatchEvent(new Event('input', { bubbles: true }));
  });

  let release!: () => void;
  held.b = new Promise((resolve) => (release = resolve));
  await act(async () => void router.navigate('/t/b/observe?signal=metrics'));
  expect(container.textContent).not.toContain('alpha.audit');
  await act(async () => release());
  await settle();
  expect(container.textContent).not.toContain('alpha.audit');
  expect(container.querySelector<HTMLInputElement>('#where_sql')!.value).toBe('');
});

test('a late names answer from the previous workspace never lands', async () => {
  const { container, router } = await render('/t/a/observe?signal=metrics');
  const late = metricNames('a')[0];
  await act(async () => void router.navigate('/t/b/observe?signal=metrics'));
  await settle();
  expect(late.signal?.aborted).toBe(true);
  await act(async () => late.reply(200, { state: 'populated', data: { columns: [], rows: [['alpha.audit', 'gauge', '1', null, null]] } }));
  expect(container.textContent).not.toContain('alpha.audit');
  // Back to A reads A's names again in its own explorer.
  await act(async () => void router.navigate(-1));
  await settle();
  expect(metricNames('a')).toHaveLength(2);
});

test('Logs facets start closed and an explicit choice reads each facet alone', async () => {
  const { container } = await render('/t/a/observe?signal=logs');
  expect([...container.querySelectorAll('ul[aria-label="Facets"] button')].map((b) => b.getAttribute('aria-expanded'))).toEqual(['false', 'false', 'false', 'false']);
  expect(reads.filter((read) => read.url.searchParams.has('facet'))).toEqual([]);

  document.body.innerHTML = '';
  reads = [];
  await render('/t/a/observe?signal=logs&facets=severity_text,service_name');
  expect(reads.filter((read) => read.url.searchParams.has('facet')).map((read) => read.url.searchParams.get('facet'))).toEqual(['severity_text', 'service_name']);
});

test('a failed facet is named while its successful sibling stays in the rail', async () => {
  const { container } = await render('/t/a/observe?signal=logs&facets=severity_text,service_name');
  const facet = (column: string) => reads.find((read) => read.url.searchParams.get('facet') === column)!;
  await act(async () => {
    facet('severity_text').reply(200, { input: { signal: 'logs', facets: ['severity_text'], where: [] }, result: { state: 'error', problem: { code: 'WYRD_BIFROST_500', title: 'Facet failed', detail: 'boom' } } });
    facet('service_name').reply(200, {
      input: { signal: 'logs', facets: ['service_name'], where: [] },
      result: { state: 'populated', data: { facets: [{ column: 'service_name', values: { columns: [{ name: 'value' }, { name: 'count' }], rows: [['api', 2]] } }] } },
    });
  });
  await settle();
  const alerts = [...container.querySelectorAll('[role="alert"]')].map((alert) => alert.textContent);
  expect(alerts.some((text) => text?.includes('Facet failed') && text.includes('boom'))).toBe(true);
  expect(container.textContent).toContain('api');
});

test('selecting a log record reads only it, and closing reads nothing', async () => {
  const { container } = await render('/t/a/observe?signal=logs');
  expect(lists).toHaveLength(1);
  await act(async () => container.querySelectorAll<HTMLTableRowElement>('tbody tr')[1].click());
  await settle();
  const key = JSON.stringify({ time_unix_nano: '1765872001000000000', wyrd_row_id: 'r2' });
  expect(lists).toHaveLength(1);
  expect(records.map((each) => Object.fromEntries(new URL(each, 'http://ui').searchParams))).toEqual([{ log: key, ...RANGE, seq: expect.any(String) }]);
  expect(container.querySelector('aside[aria-label="Log record"]')?.textContent).toContain(`record ${key}`);

  await act(async () => container.querySelector<HTMLButtonElement>('button[aria-label="Close log record"]')!.click());
  await settle();
  expect(container.querySelector('aside[aria-label="Log record"]')).toBeNull();
  expect([lists.length, records.length]).toEqual([1, 1]);
});

test('a deep-linked log record comes with the list and reads nothing more', async () => {
  const key = JSON.stringify({ time_unix_nano: '1765872000000000000', wyrd_row_id: 'r1' });
  const { container } = await render(`/t/a/observe?signal=logs&log=${encodeURIComponent(key)}`);
  expect(container.querySelector('aside[aria-label="Log record"]')?.textContent).toContain(`record ${key}`);
  expect(records).toEqual([]);
});

test('Open in Query carries the list read and the exact list URL', async () => {
  const { container } = await render('/t/a/observe?signal=logs&facets=service_name');
  const link = [...container.querySelectorAll('a')].find((a) => a.textContent?.startsWith('Open in Query'))!;
  const url = new URL(link.getAttribute('href')!, 'http://ui');
  expect(url.pathname).toBe('/t/a/query');
  expect(url.searchParams.get('sql')).toBe(LOGS.executed.sql);
  expect(JSON.parse(url.searchParams.get('params')!)).toEqual(LOGS.executed.params);
  expect(url.searchParams.get('back')).toBe('/t/a/observe?signal=logs&facets=service_name');
});

test('a Traces row opens the tenant trace path over fixed bounds, returning to the exact list', async () => {
  const list = '/t/a/observe?mode=spans&last=6h&facets=name';
  const { container } = await render(list);
  await act(async () => container.querySelector<HTMLTableRowElement>('tbody tr')!.click());
  await settle();
  const url = new URL(container.querySelector('[data-testid="at"]')!.textContent!, 'http://ui');
  expect(url.pathname).toBe('/t/a/observe/traces/t%2F1');
  expect(Object.fromEntries(url.searchParams)).toEqual({ ...RANGE, back: list, span: 's1' });
  // The list page no longer reads or shows a trace itself.
  expect(lists).toHaveLength(1);
});

const range = { from: '2026-12-16T14:00:00.000Z', to: '2026-12-16T15:00:00.000Z' };

/** An empty first page of traces under the URL's filters, as the real loader shapes it. */
function scopedLoader({ request }: LoaderFunctionArgs) {
  const state = readState(new URL(request.url).searchParams);
  const list = { input: listInputs(state).list, result: { state: 'empty', data: { rows: { columns: [{ name: 'trace_id' }], rows: [] } } } } as unknown as RecordTableProps;
  return { tenantKey: 'acme', state, range, problem: undefined, list, series: undefined, waterfall: undefined, record: undefined, openTraceId: null, openSpanId: null, openLogKey: null };
}

test('observe names its Service scope apart from the filters and reports zero loaded', async () => {
  const where = JSON.stringify([
    { column: 'service_name', value: 'support-desk' },
    { column: 'name', value: 'tool.call' },
  ]);
  const router = createMemoryRouter([{ path: '/t/:tenantKey/observe', loader: scopedLoader, Component: TenantObserve, HydrateFallback: () => null }], {
    initialEntries: [`/t/acme/observe?${new URLSearchParams({ ...range, where })}`],
  });
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));

  const chip = document.querySelector<HTMLElement>('[data-scope="service"]')!;
  expect(chip.title).toBe('Service support-desk');
  const remove = chip.querySelector<HTMLAnchorElement>('a[aria-label="Remove Service scope support-desk"]')!;
  expect(JSON.parse(new URLSearchParams(remove.getAttribute('href')!.split('?')[1]).get('where')!)).toEqual([{ column: 'name', value: 'tool.call' }]);

  const clear = [...document.querySelectorAll('a')].find((a) => a.textContent === 'Clear')!;
  expect(JSON.parse(new URLSearchParams(clear.getAttribute('href')!.split('?')[1]).get('where')!)).toEqual([{ column: 'service_name', value: 'support-desk' }]);
  expect([...document.querySelectorAll('a, button')].some((each) => each.textContent?.includes('support-desk') && !chip.contains(each))).toBe(false);

  expect(document.body.textContent).toContain('0 traces loaded');
});

/** The Observe Logs list inside the tenant shell, as in the app; every read answers as `session.viewer`. */
async function renderInShell(path: string) {
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey',
        // The shell's own read, which stays settled while another tab signs in as someone else.
        loader: () => ({ tenant: { key: 'a', name: 'Alpha' }, me: { name: 'Ada Lovelace', detail: null }, principalId: 'principal-1' }),
        shouldRevalidate: shellRevalidates,
        Component: TenantLayout,
        HydrateFallback: () => null,
        children: [
          { path: 'observe', Component: TenantObserve, loader: pageLoader, shouldRevalidate },
          {
            path: 'observe/span',
            loader: async ({ request }: LoaderFunctionArgs) => {
              const url = new URL(request.url);
              records.push(`${url.pathname}${url.search}`);
              const key = url.searchParams.get('log')!;
              const viewer = session.viewer;
              await heldRecord;
              return { viewer, traceId: null, spanId: null, seq: Number(url.searchParams.get('seq')), record: record(key, viewer) };
            },
          },
        ],
      },
    ],
    { initialEntries: [path] },
  );
  /** What Recent listed and the open record showed in every committed render. */
  const renders: { recent: (string | null)[]; record: string }[] = [];
  const commit = () =>
    renders.push({
      recent: [...document.querySelectorAll('nav[aria-label="Recent"] a')].map((link) => link.textContent),
      record: document.querySelector('aside[aria-label="Log record"]')?.textContent ?? '',
    });
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  await act(async () =>
    root.render(
      <Profiler id="shell" onRender={commit}>
        <RouterProvider router={router} />
      </Profiler>,
    ),
  );
  await settle();
  return { router, renders };
}

const recent = () => [...document.querySelectorAll('nav[aria-label="Recent"] a')].map((link) => link.textContent);
const logRows = () => document.querySelectorAll<HTMLTableRowElement>('tbody tr');
const shownRecord = () => document.querySelector('aside[aria-label="Log record"]')?.textContent ?? '';

test("a log read as a new viewer hides the previous viewer's list and Recent, and Back never redisplays their record", async () => {
  sessionStorage.setItem('wyrd-recent:principal-1:a', JSON.stringify([{ key: 'verify/executions/E1', href: '/t/a/verify/executions/E1', label: 'private run' }]));
  const first = JSON.stringify({ time_unix_nano: '1765872000000000000', wyrd_row_id: 'r1' });
  const second = JSON.stringify({ time_unix_nano: '1765872001000000000', wyrd_row_id: 'r2' });
  const page = await renderInShell(`/t/a/observe?signal=logs&log=${encodeURIComponent(first)}`);
  expect(recent()).toEqual(['private run']);
  expect(shownRecord()).toContain(`record ${first}`);
  expect(lists).toHaveLength(1);

  // Another tab signs in as someone else; selecting the second log reads it as them while the list's own read is held.
  session.viewer = 'principal-2';
  let release!: () => void;
  held.a = new Promise((resolve) => (release = resolve));
  const before = page.renders.length;
  await act(async () => logRows()[1].click());
  await settle();
  expect(shownRecord()).toContain(`record ${second} as principal-2`);
  // From the render that delivered the answer on, nothing of the first viewer's shows: their Recent and list are hidden and the list is read again.
  const after = page.renders.slice(before);
  const answered = after.findIndex((each) => each.record.includes('as principal-2'));
  expect(answered).toBeGreaterThanOrEqual(0);
  expect(after.slice(answered).flatMap((each) => each.recent)).not.toContain('private run');
  expect(recent()).toEqual([]);
  expect(logRows()).toHaveLength(0);
  expect(lists).toHaveLength(2);

  // Back to the first log, while the list is still read as the first viewer: their record never returns; it is read again as the new viewer.
  const back = page.renders.length;
  await act(async () => void page.router.navigate(-1));
  await settle();
  expect(page.renders.slice(back).filter((each) => each.record.includes(`record ${first}`) && !each.record.includes('as principal-2'))).toEqual([]);
  expect(shownRecord()).toContain(`record ${first} as principal-2`);

  // Once the list is read as the new viewer, it shows again, under their own Recent.
  await act(async () => release());
  await settle();
  expect(logRows()).toHaveLength(2);
  expect(page.renders.slice(before + answered).flatMap((each) => each.recent)).not.toContain('private run');
});

test("a previous viewer's late log answer never replaces the record the list read as the new viewer brought", async () => {
  const second = JSON.stringify({ time_unix_nano: '1765872001000000000', wyrd_row_id: 'r2' });
  const page = await renderInShell('/t/a/observe?signal=logs');

  // The first viewer selects a log whose read is held.
  let release!: () => void;
  heldRecord = new Promise((resolve) => (release = resolve));
  await act(async () => logRows()[1].click());
  await settle();
  expect(records).toHaveLength(1);

  // Another tab signs in as someone else; selecting the same row again reads the list, and its record, as them.
  session.viewer = 'principal-2';
  heldRecord = undefined;
  await act(async () => logRows()[1].click());
  await settle();
  expect(lists).toHaveLength(2);
  expect(shownRecord()).toContain(`record ${second}`);
  const reread = page.renders.length;

  // The first viewer's held answer lands late: no committed render shows it, and the newer list and record stay.
  await act(async () => release());
  await settle();
  const after = page.renders.slice(reread);
  expect(after.length).toBeGreaterThan(0);
  expect(after.filter((each) => each.record.includes('as principal-1') || !each.record.includes(`record ${second}`))).toEqual([]);
  expect(logRows()).toHaveLength(2);
  expect(lists).toHaveLength(2);
});

test('the Traces list tools wrap onto further lines instead of overflowing a fixed-height bar', async () => {
  const { container } = await render('/t/a/observe?mode=spans&last=6h');
  const bar = container.querySelector<HTMLElement>('[data-list-tools]')!;
  // The bar grows with its wrapped tools: no fixed height, and every tool, Open in Query included, sits inside it.
  expect(bar.className).not.toMatch(/(^|\s)h-\d/);
  expect(bar.className).toMatch(/\bflex-wrap\b/);
  const open = [...bar.querySelectorAll('a')].find((a) => a.textContent?.startsWith('Open in Query'));
  expect(open).toBeDefined();
  // The tools' own host can shrink to the bar's width, so its tools wrap within it rather than overflowing sideways.
  const host = open!.parentElement!.parentElement!;
  expect(bar.contains(host) && host !== bar).toBe(true);
  expect(host.className).toMatch(/\bmin-w-0\b/);
  expect(host.className).toMatch(/\bmax-w-full\b/);
});
