// @vitest-environment jsdom
/**
 * The trace page in a memory router: the URL's span is the one selection,
 * a span change reads only that span's record and never the trace again,
 * stale answers never land, and Back returns to the exact list.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import { readState, traceHref } from '$lib/observe-host';

vi.mock('~/server/session', () => ({ requireTenantSession: vi.fn() }));
const { default: TenantObserveTrace, shouldRevalidate } = await import('./tenant-observe-trace');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

let traces: string[] = [];
let spans: { url: URL; release: () => void }[] = [];
let holdSpans = false;

beforeEach(() => {
  traces = [];
  spans = [];
  holdSpans = false;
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

const RANGE = { from: '2026-12-16T08:00:00.000Z', to: '2026-12-16T09:01:00.000Z' };
const SPAN_COLUMNS = ['span_id', 'parent_span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code'];
const waterfall = (traceId: string, spanId?: string | null) => ({
  input: { traceId, ...(spanId ? { spanId } : {}) },
  result: {
    state: 'populated',
    data: {
      columns: SPAN_COLUMNS.map((name) => ({ name })),
      rows: [
        ['root', null, 'GET /', 'api', '1765872000000000000', 9_000_000, 1],
        ['child', 'root', 'SELECT', 'db', '1765872000001000000', 2_000_000, 1],
      ],
    },
  },
});
const spanRecord = (traceId: string, spanId: string) => ({
  input: { traceId, spanId },
  result: { state: 'populated', data: { columns: [{ name: 'trace_id' }, { name: 'span_id' }, { name: 'name' }], rows: [[traceId, spanId, `record of ${traceId}/${spanId}`]] } },
});

async function render(path: string) {
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey/observe/traces/:traceId',
        Component: TenantObserveTrace,
        shouldRevalidate,
        loader: ({ params, request }: LoaderFunctionArgs) => {
          const url = new URL(request.url);
          traces.push(`${url.pathname}${url.search}`);
          const spanId = url.searchParams.get('span');
          const state = readState(url.searchParams);
          return { tenantKey: params.tenantKey!, traceId: params.traceId!, spanId, range: { from: state.from!, to: state.to! }, problem: undefined, waterfall: waterfall(params.traceId!, spanId), record: spanId ? spanRecord(params.traceId!, spanId) : undefined };
        },
      },
      {
        path: '/t/:tenantKey/observe/span',
        loader: async ({ request }: LoaderFunctionArgs) => {
          const url = new URL(request.url);
          let release!: () => void;
          const gate = new Promise<void>((resolve) => (release = resolve));
          spans.push({ url, release });
          if (holdSpans) await gate;
          return { record: spanRecord(url.searchParams.get('trace')!, url.searchParams.get('span')!) };
        },
      },
      { path: '/t/:tenantKey/observe', Component: () => <p>the list</p> },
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

const LIST = '/t/a/observe?mode=spans&last=6h';
const row = (container: HTMLElement, name: string) => [...container.querySelectorAll<HTMLElement>('[role="treeitem"]')].find((item) => item.textContent?.includes(name))!;
const selected = (container: HTMLElement) => [...container.querySelectorAll('[role="treeitem"][aria-selected="true"]')].map((item) => item.textContent);

test('the first span comes with the waterfall and a selection reads only its record', async () => {
  const { container, router } = await render(traceHref('/t/a', 't1', RANGE, LIST, 'root'));
  expect([traces.length, spans.length]).toEqual([1, 0]);
  expect(container.textContent).toContain('record of t1/root');

  await act(async () => row(container, 'SELECT').click());
  await settle();
  expect(router.state.location.search).toContain('span=child');
  expect(traces).toHaveLength(1);
  expect(spans.map((each) => Object.fromEntries(each.url.searchParams))).toEqual([{ trace: 't1', span: 'child', ...RANGE }]);
  expect(container.textContent).toContain('record of t1/child');
  expect(container.textContent).not.toContain('record of t1/root');

  // Back to the first span shows the loader's record without another read; selecting the shown span reads nothing.
  await act(async () => void router.navigate(-1));
  await settle();
  expect(container.textContent).toContain('record of t1/root');
  await act(async () => row(container, 'GET /').click());
  await settle();
  expect([traces.length, spans.length]).toEqual([1, 1]);
});

test('no selection reads no record and shows the trace facts', async () => {
  const { container } = await render(traceHref('/t/a', 't1', RANGE, LIST));
  expect([traces.length, spans.length]).toEqual([1, 0]);
  expect(selected(container)).toEqual([]);
  expect(container.textContent).toContain('Select a span to read its record.');
});

test('a superseded span answer never lands', async () => {
  const { container } = await render(traceHref('/t/a', 't1', RANGE, LIST));
  holdSpans = true;
  await act(async () => row(container, 'SELECT').click());
  await act(async () => row(container, 'GET /').click());
  await settle();
  expect(spans.map((each) => each.url.searchParams.get('span'))).toEqual(['child', 'root']);
  await act(async () => spans[0].release());
  await settle();
  expect(container.textContent).not.toContain('record of t1/child');
  await act(async () => spans[1].release());
  await settle();
  expect(container.textContent).toContain('record of t1/root');
  expect(traces).toHaveLength(1);
});

test('the breadcrumb returns to the exact list, and a foreign back falls to the tenant list', async () => {
  const { container } = await render(traceHref('/t/a', 't1', RANGE, LIST, 'root'));
  expect([...container.querySelectorAll('a')].find((a) => a.textContent === 'Traces')?.getAttribute('href')).toBe(LIST);
  document.body.innerHTML = '';
  const foreign = await render(traceHref('/t/a', 't1', RANGE, '/t/b/observe?last=6h'));
  expect([...foreign.container.querySelectorAll('a')].find((a) => a.textContent === 'Traces')?.getAttribute('href')).toBe('/t/a/observe');
});

test('Logs for this span keeps time and unrelated filters and replaces the ids', async () => {
  const list = `/t/a/observe?last=6h&where=${encodeURIComponent(JSON.stringify([{ column: 'service_name', value: 'api' }, { column: 'name', value: 'GET /' }]))}`;
  const { container, router } = await render(traceHref('/t/a', 't1', RANGE, list, 'root'));
  await act(async () => [...container.querySelectorAll('button')].find((b) => b.textContent === 'Logs for this span')!.click());
  await settle();
  const state = readState(new URLSearchParams(router.state.location.search));
  expect(router.state.location.pathname).toBe('/t/a/observe');
  expect(state).toMatchObject({ signal: 'logs', ...RANGE });
  expect(state.where).toEqual([
    { column: 'service_name', value: 'api' },
    { column: 'trace_id', value: 't1' },
    { column: 'span_id', value: 'root' },
  ]);
});

test('history to a span the page is not showing reads that span', async () => {
  const { container, router } = await render(traceHref('/t/a', 't1', RANGE, LIST));
  await act(async () => row(container, 'SELECT').click());
  await settle();
  await act(async () => row(container, 'GET /').click());
  await settle();
  await act(async () => void router.navigate(-1));
  await settle();
  expect(selected(container).some((text) => text?.includes('SELECT'))).toBe(true);
  expect(spans.map((each) => each.url.searchParams.get('span'))).toEqual(['child', 'root', 'child']);
  expect(container.textContent).toContain('record of t1/child');
  expect(traces).toHaveLength(1);
});

test('clearing a deep-linked span shows the trace facts, and nothing brings the first span back', async () => {
  const { container, router } = await render(traceHref('/t/a', 't1', RANGE, LIST, 'root'));
  expect(selected(container).some((text) => text?.includes('GET /'))).toBe(true);
  await act(async () => [...container.querySelectorAll('button')].find((b) => b.textContent === 'Clear selection')!.click());
  await settle();
  expect(router.state.location.search).not.toContain('span=');
  expect(selected(container)).toEqual([]);
  expect(container.textContent).toContain('Select a span to read its record.');
  expect([...container.querySelectorAll('button')].some((b) => b.textContent === 'Clear selection')).toBe(false);
  expect([traces.length, spans.length]).toEqual([1, 0]);
});
