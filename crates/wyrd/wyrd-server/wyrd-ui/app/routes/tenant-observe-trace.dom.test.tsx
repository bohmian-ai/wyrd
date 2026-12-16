// @vitest-environment jsdom
/**
 * The trace page as a reader moves through one trace: a same-trace Thread
 * link and a span-only URL change each select in place and read only the new
 * span's record, Thread destinations carry the fixed window the trace was
 * read in, and the status line names the keyboard shortcuts.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import type { RecordDetailProps, TraceWaterfallProps } from 'wyrd-ai-ui/loaders';
import TenantObserveTrace, { shouldRevalidate } from './tenant-observe-trace';

// The route's own loaders are server code; this test replaces them, so their server modules are never called.
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: vi.fn() }));
vi.mock('~/server/session', () => ({ requireTenantSession: vi.fn() }));

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  globalThis.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
});

beforeEach(() => {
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
  vi.unstubAllGlobals();
  document.body.innerHTML = '';
});

const TRACE = '7f3a9c21e4b0d18e7f3a9c21e4b0d18e';
const ROOT = 'a000000000000001';
const LOAD = 'a000000000000002';
const TOOL = 'a000000000000003';
const BOUNDS = { from: '2026-12-16T14:00:00.000Z', to: '2026-12-16T15:00:00.000Z' };
/** id, parent, name. */
const SPANS = [
  [ROOT, null, 'desk.request'],
  [LOAD, ROOT, 'load_context'],
  [TOOL, ROOT, 'tool.call'],
] as const;

const at = (i: number) => `2026-12-16T14:58:58.${String(i * 10).padStart(3, '0')}000000Z`;
const WATERFALL = {
  input: { traceId: TRACE },
  result: {
    state: 'populated',
    data: {
      columns: ['span_id', 'parent_span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code'].map((name) => ({ name })),
      rows: SPANS.map(([id, parent, name], i) => [id, parent, name, 'desk', at(i), 10e6, 0]),
    },
  },
} as unknown as TraceWaterfallProps;

/** A span's record; the root's links name the load span in this same trace. */
function record(spanId: string): RecordDetailProps {
  const [, , name] = SPANS.find((s) => s[0] === spanId)!;
  const links = spanId === ROOT ? [{ trace_id: TRACE, span_id: LOAD }] : [];
  return {
    input: { traceId: TRACE, spanId },
    result: {
      state: 'populated',
      data: {
        columns: ['trace_id', 'span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code', 'kind', 'attributes', 'links'].map((each) => ({ name: each })),
        rows: [[TRACE, spanId, name, 'desk', at(0), 10e6, 1, 3, JSON.stringify({ 'wyrd.run_id': 'run-1' }), links]],
      },
    },
  } as unknown as RecordDetailProps;
}

/** The trace read as the real loader shapes it: a relative range resolved once to fixed bounds. */
function traceLoader({ params, request }: LoaderFunctionArgs) {
  const spanId = new URL(request.url).searchParams.get('span');
  return { tenantKey: 'acme', viewer: 'principal-1', traceId: params.traceId!, spanId, problem: undefined, waterfall: WATERFALL, record: spanId ? record(spanId) : undefined, bounds: BOUNDS };
}

async function mount(search: string) {
  const traceRead = vi.fn(traceLoader);
  const spanRead = vi.fn(({ request }: LoaderFunctionArgs) => {
    const asked = new URL(request.url).searchParams;
    return { traceId: asked.get('trace')!, spanId: asked.get('span')!, record: record(asked.get('span')!) };
  });
  const router = createMemoryRouter(
    [
      { path: '/t/:tenantKey/observe/traces/:traceId', loader: traceRead, shouldRevalidate, Component: TenantObserveTrace, HydrateFallback: () => null },
      { path: '/t/:tenantKey/observe/span', loader: spanRead },
    ],
    { initialEntries: [`/t/acme/observe/traces/${TRACE}?${search}`] },
  );
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  return { router, traceRead, spanRead };
}

const inspector = () => document.querySelector<HTMLElement>('[aria-label="Inspector"]')!;
const observed = () => document.querySelector<HTMLAnchorElement>('[aria-label="Thread"] li[data-role="Observed"] a');

test('a same-trace Thread link and a span-only URL change each read only the new span', async () => {
  const page = await mount(`last=15m&span=${ROOT}`);
  expect(page.traceRead).toHaveBeenCalledTimes(1);
  expect(inspector().textContent).toContain(`span ${ROOT}`);

  await act(async () => observed()!.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 })));
  expect(page.router.state.location.pathname).toBe(`/t/acme/observe/traces/${TRACE}`);
  expect(new URLSearchParams(page.router.state.location.search).get('span')).toBe(LOAD);
  expect(page.spanRead).toHaveBeenCalledTimes(1);
  expect(inspector().textContent).toContain(`span ${LOAD}`);
  expect(inspector().textContent).not.toContain(`span ${ROOT}`);

  await act(async () => page.router.navigate(`/t/acme/observe/traces/${TRACE}?last=15m&span=${TOOL}`));
  expect(page.spanRead).toHaveBeenCalledTimes(2);
  const read = new URL(page.spanRead.mock.calls[1][0].request.url).searchParams;
  expect([read.get('trace'), read.get('span'), read.get('from'), read.get('to')]).toEqual([TRACE, TOOL, BOUNDS.from, BOUNDS.to]);
  expect(inspector().textContent).toContain(`span ${TOOL}`);
  expect(page.traceRead).toHaveBeenCalledTimes(1);
});

test('Thread follows Attributes and links over the fixed window the trace was read in', async () => {
  await mount(`last=15m&span=${ROOT}`);
  const href = new URL(observed()!.getAttribute('href')!, 'http://wyrd.test');
  expect([href.searchParams.get('from'), href.searchParams.get('to'), href.searchParams.get('span')]).toEqual([BOUNDS.from, BOUNDS.to, LOAD]);
  const attributes = [...inspector().querySelectorAll('h4')].find((h) => h.textContent === 'Attributes')!;
  const thread = inspector().querySelector('[aria-label="Thread"]')!;
  expect(attributes.compareDocumentPosition(thread) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
});

test('the status line names the trace keyboard shortcuts', async () => {
  await mount('last=15m');
  expect(document.body.textContent).toContain('3 spans · ↑↓ move · ←→ fold · Enter select');
});
