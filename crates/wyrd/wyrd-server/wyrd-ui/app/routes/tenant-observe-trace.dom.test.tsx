// @vitest-environment jsdom
/**
 * The trace page in a memory router: the URL's span is the one selection,
 * a span change reads only that span's record and never the trace again,
 * stale answers never land, and Back returns to the exact list. As a reader
 * moves through one trace inside the tenant shell, as in the app: a span-only
 * URL change selects in place and reads only the new span's record, a
 * same-trace Thread link opens its full URL with its Service and fixed window,
 * a record read as a previous viewer never returns once another viewer's read
 * is refused, a span read as a new viewer hides the previous viewer's trace and
 * Recent until the trace is read as them, and the status line names the
 * shown view's keyboard shortcuts.
 */
import { Profiler, act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import type { RecordDetailProps, TraceWaterfallProps } from 'wyrd-ai-ui/loaders';
import { readState, traceHref } from '$lib/observe-host';
import TenantLayout, { shouldRevalidate as shellRevalidates } from './tenant-layout';
import TenantObserveTrace, { shouldRevalidate } from './tenant-observe-trace';

// The route's own loaders are server code; these tests replace them, so their server modules are never called.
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

let traces: string[] = [];
let spans: { url: URL; release: () => void }[] = [];
let holdSpans = false;

beforeEach(() => {
  traces = [];
  spans = [];
  holdSpans = false;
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
  sessionStorage.clear();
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
          return { tenantKey: params.tenantKey!, viewer: 'principal-1', traceId: params.traceId!, spanId, range: { from: state.from!, to: state.to! }, problem: undefined, waterfall: waterfall(params.traceId!, spanId), record: spanId ? spanRecord(params.traceId!, spanId) : undefined };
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
          // As the real loader answers: the viewer it read as, what it read and the read's `seq`.
          const [trace, span] = [url.searchParams.get('trace')!, url.searchParams.get('span')!];
          return { viewer: 'principal-1', traceId: trace, spanId: span, seq: Number(url.searchParams.get('seq')), record: spanRecord(trace, span) };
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
  expect(spans.map((each) => Object.fromEntries(each.url.searchParams))).toEqual([{ trace: 't1', span: 'child', ...RANGE, seq: expect.any(String) }]);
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

/** A span's record; the root's links name the load span in this same trace, in the `billing` Service. */
function record(spanId: string): RecordDetailProps {
  const [, , name] = SPANS.find((s) => s[0] === spanId)!;
  const links = spanId === ROOT ? [{ trace_id: TRACE, span_id: LOAD, attributes: { 'service.name': 'billing' } }] : [];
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

const REFUSED = { code: 'WYRD_AUTH_403_FORBIDDEN', status: 403, title: 'Not allowed to read this span' };

/**
 * Mount the trace page at `search`. Both loaders read as the session's
 * viewer, as the real ones do; `refused` viewers are refused every span.
 */
async function mount(search: string, refused: string[] = []) {
  const session = { viewer: 'principal-1' };
  const spanOf = (spanId: string) => (refused.includes(session.viewer) ? REFUSED : record(spanId));
  /** While set, a trace read waits for it, as a slow server read would. */
  let held: Promise<void> | undefined;
  /** While set, a span read waits for it, answering what it read when asked. */
  let heldSpan: Promise<void> | undefined;
  // The trace read as the real loader shapes it: a relative range resolved once to fixed bounds.
  const traceRead = vi.fn(async ({ params, request }: LoaderFunctionArgs) => {
    const spanId = new URL(request.url).searchParams.get('span');
    const read = { tenantKey: 'acme', viewer: session.viewer, traceId: params.traceId!, spanId, problem: undefined, waterfall: WATERFALL, record: spanId ? spanOf(spanId) : undefined, range: BOUNDS };
    await held;
    return read;
  });
  const spanRead = vi.fn(async ({ request }: LoaderFunctionArgs) => {
    const asked = new URL(request.url).searchParams;
    const read = { viewer: session.viewer, traceId: asked.get('trace')!, spanId: asked.get('span')!, seq: Number(asked.get('seq')), record: spanOf(asked.get('span')!) };
    await heldSpan;
    return read;
  });
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey',
        // The shell's own read, which stays settled while another tab signs in as someone else.
        loader: () => ({ tenant: { key: 'acme', name: 'Acme' }, me: { name: 'Ada Lovelace', detail: null }, principalId: 'principal-1' }),
        shouldRevalidate: shellRevalidates,
        Component: TenantLayout,
        HydrateFallback: () => null,
        children: [
          { path: 'observe/traces/:traceId', loader: traceRead, shouldRevalidate, Component: TenantObserveTrace },
          { path: 'observe/span', loader: spanRead },
          { path: 'observe', Component: () => null },
        ],
      },
    ],
    { initialEntries: [`/t/acme/observe/traces/${TRACE}?${search}`] },
  );
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  /** What every committed render showed: the trace's inspector and its text, and what Recent listed. */
  const renders: { inspector: boolean; detail: string; recent: (string | null)[] }[] = [];
  const commit = () => {
    const shown = document.querySelector('[aria-label="Inspector"]');
    renders.push({ inspector: Boolean(shown), detail: shown?.textContent ?? '', recent: recent() });
  };
  await act(async () =>
    root.render(
      <Profiler id="shell" onRender={commit}>
        <RouterProvider router={router} />
      </Profiler>,
    ),
  );
  /** Another tab signs out and back in as `principal`; this page is not read again. */
  const signInElsewhere = (principal: string) => void (session.viewer = principal);
  /** Hold trace reads until the returned release is called. */
  const holdTraceReads = () => {
    let release = () => {};
    held = new Promise<void>((resolve) => (release = resolve));
    return () => act(async () => release());
  };
  /** Hold span reads until the returned release is called. */
  const holdSpanReads = () => {
    let release = () => {};
    heldSpan = new Promise<void>((resolve) => (release = resolve));
    return () => act(async () => release());
  };
  /** The session's viewer is refused every span from now on. */
  const refuse = () => void refused.push(session.viewer);
  return { router, traceRead, spanRead, signInElsewhere, holdTraceReads, holdSpanReads, refuse, renders };
}

/** The labels the shell's Recent lists. */
const recent = () => [...document.querySelectorAll('nav[aria-label="Recent"] a')].map((link) => link.textContent);
/** The labels kept in one viewer's Recent in Acme. */
const kept = (viewer: string) => (JSON.parse(sessionStorage.getItem(`wyrd-recent:${viewer}:acme`) ?? '[]') as { label: string }[]).map((each) => each.label);

const inspector = () => document.querySelector<HTMLElement>('[aria-label="Inspector"]')!;
const observed = () => document.querySelector<HTMLAnchorElement>('[aria-label="Thread"] li[data-role="Observed"] a');

const click = (link: HTMLAnchorElement) => act(async () => link.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 })));

test('a span-only URL change reads only the new span', async () => {
  const page = await mount(`last=15m&span=${ROOT}`);
  expect(page.traceRead).toHaveBeenCalledTimes(1);
  expect(inspector().textContent).toContain(`span ${ROOT}`);

  await act(async () => page.router.navigate(`/t/acme/observe/traces/${TRACE}?last=15m&span=${TOOL}`));
  expect(page.spanRead).toHaveBeenCalledTimes(1);
  const read = new URL(page.spanRead.mock.calls[0][0].request.url).searchParams;
  expect([read.get('trace'), read.get('span'), read.get('from'), read.get('to')]).toEqual([TRACE, TOOL, BOUNDS.from, BOUNDS.to]);
  expect(inspector().textContent).toContain(`span ${TOOL}`);
  expect(inspector().textContent).not.toContain(`span ${ROOT}`);
  expect(page.traceRead).toHaveBeenCalledTimes(1);
});

test('a plain click on a same-trace Thread link opens its full URL with its Service and fixed window', async () => {
  const page = await mount(`last=15m&where=${encodeURIComponent(JSON.stringify([{ column: 'name', value: 'desk.request' }]))}&span=${ROOT}`);
  const target = observed()!.getAttribute('href')!;
  await click(observed()!);

  // The page is at the link's own URL, not the originating filters with only the span changed.
  expect(page.router.state.location.pathname + page.router.state.location.search).toBe(target);
  const at = new URLSearchParams(page.router.state.location.search);
  expect([at.get('span'), at.get('from'), at.get('to')]).toEqual([LOAD, BOUNDS.from, BOUNDS.to]);
  // Its Observe list is scoped to the Service the link names, without the originating filters.
  const listed = readState(new URLSearchParams(at.get('back')!.split('?')[1]));
  expect(listed.where).toEqual([{ column: 'service_name', value: 'billing' }]);
  expect(JSON.stringify(listed.where)).not.toContain('desk.request');
  // The selection and inspector follow: the linked span is selected and shown, the previous one is not.
  expect(document.querySelector('[aria-selected="true"]')?.textContent).toContain('load_context');
  expect(inspector().textContent).toContain(`span ${LOAD}`);
  expect(inspector().textContent).not.toContain(`span ${ROOT}`);
});

test('a previous viewer\'s span record never returns after the new viewer is refused', async () => {
  const page = await mount(`last=15m&span=${ROOT}`, ['principal-2']);
  expect(inspector().textContent).toContain(`span ${ROOT}`);

  page.signInElsewhere('principal-2');
  await act(async () => page.router.navigate(`/t/acme/observe/traces/${TRACE}?last=15m&span=${TOOL}`));
  expect(inspector().textContent).toContain(REFUSED.title);

  // Reselecting the span the first viewer read reads it again as the new viewer instead of showing the first viewer's record.
  await act(async () => page.router.navigate(`/t/acme/observe/traces/${TRACE}?last=15m&span=${ROOT}`));
  // The selected span, read again with the trace as the new viewer, then the reselected one.
  expect(page.spanRead.mock.calls.map(([args]) => new URL(args.request.url).searchParams.get('span'))).toEqual([TOOL, TOOL, ROOT]);
  expect(inspector().textContent).toContain(REFUSED.title);
  expect(inspector().textContent).not.toContain(`span ${ROOT}`);
  // The trace itself was read once more, as the new viewer.
  expect(page.traceRead).toHaveBeenCalledTimes(2);
});

test("a span read as a new viewer hides the previous viewer's trace and Recent until the trace is read as them", async () => {
  const page = await mount(`last=15m&span=${ROOT}`);
  expect(recent()).toEqual(['desk.request']);

  // Another tab signs in as someone else; selecting a span reads it as them, and the trace is read again as them.
  page.signInElsewhere('principal-2');
  const release = page.holdTraceReads();
  await act(async () => page.router.navigate(`/t/acme/observe/traces/${TRACE}?last=15m&span=${TOOL}`));
  expect(page.traceRead).toHaveBeenCalledTimes(2);
  expect(document.querySelector('[aria-label="Inspector"]')).toBeNull();
  expect(document.body.textContent).not.toContain('desk.request');
  expect(recent()).toEqual([]);

  // Once that read answers, the new viewer sees their own read of the trace, kept in their own Recent.
  await release();
  expect(inspector().textContent).toContain(`span ${TOOL}`);
  expect(recent()).toEqual(['desk.request']);
  expect([kept('principal-1'), kept('principal-2')]).toEqual([['desk.request'], ['desk.request']]);
});

test("no render shows the previous viewer's Recent once a span read names the new viewer", async () => {
  const page = await mount(`last=15m&span=${ROOT}`);
  expect(recent()).toEqual(['desk.request']);
  const before = page.renders.length;

  // The span read answers as the new viewer; the page hides the first viewer's trace in the render that delivers it.
  page.signInElsewhere('principal-2');
  page.holdTraceReads();
  await act(async () => page.router.navigate(`/t/acme/observe/traces/${TRACE}?last=15m&span=${TOOL}`));
  const after = page.renders.slice(before);
  const answered = after.findIndex((each) => !each.inspector);
  expect(answered).toBeGreaterThanOrEqual(0);
  // That render, and every one after it, lists nothing of the first viewer's.
  expect(after.slice(answered).flatMap((each) => each.recent)).toEqual([]);
});

test("a span record kept from an earlier visit never covers the trace's fresh refusal when the trace is reopened", async () => {
  const trace = `/t/acme/observe/traces/${TRACE}?last=15m`;
  const page = await mount(`last=15m&span=${ROOT}`);
  // Selecting another span reads it through the shared span fetcher.
  await act(async () => page.router.navigate(`${trace}&span=${TOOL}`));
  expect(inspector().textContent).toContain(`span ${TOOL}`);

  // Leave the trace, lose access, and reopen the same span: the trace's own read refuses it.
  await act(async () => page.router.navigate('/t/acme/observe?last=15m'));
  page.refuse();
  const before = page.renders.length;
  await act(async () => page.router.navigate(`${trace}&span=${TOOL}`));
  expect(inspector().textContent).toContain(REFUSED.title);
  expect(page.renders.slice(before).filter((each) => each.detail.includes(`span ${TOOL}`))).toEqual([]);
});

test("a span record read earlier in this visit never covers the trace's fresh refusal from a same-trace Thread link", async () => {
  const trace = `/t/acme/observe/traces/${TRACE}?last=15m`;
  const page = await mount(`last=15m&span=${ROOT}`);
  // Selecting the load span reads it through the shared span fetcher; returning to the root shows the trace's own record.
  await act(async () => page.router.navigate(`${trace}&span=${LOAD}`));
  expect(inspector().textContent).toContain(`span ${LOAD}`);
  await act(async () => page.router.navigate(`${trace}&span=${ROOT}`));
  expect(inspector().textContent).toContain(`span ${ROOT}`);

  // Lose access and follow the root's Thread link to the load span: the trace is read again and refuses it.
  page.refuse();
  const before = page.renders.length;
  await click(observed()!);
  expect(page.traceRead).toHaveBeenCalledTimes(2);
  expect(inspector().textContent).toContain(REFUSED.title);
  // The root's record names the load span in its Thread; every render after it shows the refusal, never the load span's record.
  const left = page.renders.slice(before).filter((each) => !each.detail.includes(`span ${ROOT}`));
  expect(left.length).toBeGreaterThan(0);
  expect(left.filter((each) => !each.detail.includes(REFUSED.title))).toEqual([]);
});

test("a span read still in flight never covers the trace's fresh refusal from a same-trace Thread link", async () => {
  const trace = `/t/acme/observe/traces/${TRACE}?last=15m`;
  const page = await mount(`last=15m&span=${ROOT}`);
  // Select the load span while its read is held, then return to the root before it answers.
  const release = page.holdSpanReads();
  await act(async () => page.router.navigate(`${trace}&span=${LOAD}`));
  expect(page.spanRead).toHaveBeenCalledTimes(1);
  await act(async () => page.router.navigate(`${trace}&span=${ROOT}`));
  expect(inspector().textContent).toContain(`span ${ROOT}`);

  // Lose access and follow the root's Thread link to the load span: the trace is read again and refuses it.
  page.refuse();
  await click(observed()!);
  expect(page.traceRead).toHaveBeenCalledTimes(2);
  expect(inspector().textContent).toContain(REFUSED.title);

  // The held read, asked before the refusal, answers with the load span's record; the refusal stays.
  const before = page.renders.length;
  await release();
  expect(inspector().textContent).toContain(REFUSED.title);
  expect(page.renders.slice(before).filter((each) => each.detail.includes(`span ${LOAD}`))).toEqual([]);
});

test("a span read still in flight never covers the trace's fresh refusal after another span is selected and the reader returns", async () => {
  const trace = `/t/acme/observe/traces/${TRACE}?last=15m`;
  const page = await mount(`last=15m&span=${ROOT}`);
  const release = page.holdSpanReads();
  await act(async () => page.router.navigate(`${trace}&span=${LOAD}`));
  await act(async () => page.router.navigate(`${trace}&span=${ROOT}`));
  page.refuse();
  await click(observed()!);
  await release();
  expect(inspector().textContent).toContain(REFUSED.title);

  // Select the tool span while its read is held, then return to the load span before it answers.
  const before = page.renders.length;
  page.holdSpanReads();
  const select = (span: string) => {
    const next = new URLSearchParams(page.router.state.location.search);
    next.set('span', span);
    return act(async () => page.router.navigate(`${page.router.state.location.pathname}?${next}`));
  };
  await select(TOOL);
  await select(LOAD);
  expect(inspector().textContent).toContain(REFUSED.title);
  expect(page.renders.slice(before).filter((each) => each.detail.includes(`span ${LOAD}`))).toEqual([]);
});

test("a span read still in flight as the previous viewer never restores their Recent after a same-trace Thread link", async () => {
  sessionStorage.setItem('wyrd-recent:principal-1:acme', JSON.stringify([{ key: 'verify/executions/E1', href: '/t/acme/verify/executions/E1', label: 'private run' }]));
  const trace = `/t/acme/observe/traces/${TRACE}?last=15m`;
  const page = await mount(`last=15m&span=${ROOT}`);
  expect(recent()).toEqual(['desk.request', 'private run']);

  // Select the load span as the first viewer while its read is held, and return to the root.
  const release = page.holdSpanReads();
  await act(async () => page.router.navigate(`${trace}&span=${LOAD}`));
  await act(async () => page.router.navigate(`${trace}&span=${ROOT}`));

  // Another tab signs in as someone else; the Thread link reads the trace again as them.
  page.signInElsewhere('principal-2');
  await click(observed()!);
  expect(inspector().textContent).toContain(`span ${LOAD}`);
  expect(recent()).toEqual(['desk.request']);

  // The held read answers as the first viewer; no render lists their Recent.
  const before = page.renders.length;
  await release();
  expect(page.renders.slice(before).flatMap((each) => each.recent)).not.toContain('private run');
  expect(recent()).toEqual(['desk.request']);
});

test('a span read before a same-trace Thread link is read again when reselected after it', async () => {
  const trace = `/t/acme/observe/traces/${TRACE}?last=15m`;
  const page = await mount(`last=15m&span=${ROOT}`);
  await act(async () => page.router.navigate(`${trace}&span=${TOOL}`));
  expect(inspector().textContent).toContain(`span ${TOOL}`);
  await act(async () => page.router.navigate(`${trace}&span=${ROOT}`));

  // Following the root's Thread link reads the trace again; reselecting the tool span then reads its record again.
  await click(observed()!);
  expect(page.traceRead).toHaveBeenCalledTimes(2);
  const again = new URLSearchParams(page.router.state.location.search);
  again.set('span', TOOL);
  await act(async () => page.router.navigate(`${page.router.state.location.pathname}?${again}`));
  expect(page.spanRead.mock.calls.map(([args]) => new URL(args.request.url).searchParams.get('span'))).toEqual([TOOL, TOOL]);
  expect(inspector().textContent).toContain(`span ${TOOL}`);
  expect(inspector().textContent).not.toContain(`span ${LOAD}`);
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

test("the status line names only the shown view's shortcuts", async () => {
  await mount('last=15m');
  const view = (name: string) => act(async () => [...document.querySelectorAll<HTMLButtonElement>('[aria-label="View"] button')].find((b) => b.textContent === name)!.click());
  const status = () => document.body.textContent!;
  await view('tree');
  expect(status()).toContain('3 spans · ↑↓ move · ←→ fold · Enter select');
  // Graph nodes are buttons: no arrow or fold keys are bound there.
  await view('graph');
  expect(status()).toContain('3 spans · Tab move · Enter or click select');
  expect(status()).not.toContain('←→ fold');
  expect(status()).not.toContain('↑↓ move');
  await view('waterfall');
  expect(status()).toContain('3 spans · ↑↓ move · ←→ fold · Enter select');
});

test("a span read as the previous viewer that settles with the trace's fresh read never lists their Recent", async () => {
  sessionStorage.setItem('wyrd-recent:principal-1:acme', JSON.stringify([{ key: 'verify/executions/E1', href: '/t/acme/verify/executions/E1', label: 'private run' }]));
  const trace = `/t/acme/observe/traces/${TRACE}?last=15m`;
  const page = await mount(`last=15m&span=${ROOT}`);
  expect(recent()).toEqual(['desk.request', 'private run']);

  // Select the load span as the first viewer while its read is held.
  const release = page.holdSpanReads();
  await act(async () => page.router.navigate(`${trace}&span=${LOAD}`));
  await act(async () => page.router.navigate(`${trace}&span=${ROOT}`));

  // Another tab signs in as someone else; the Thread link reads the trace again as them, and the held read answers in the same batch.
  page.signInElsewhere('principal-2');
  const before = page.renders.length;
  await act(async () => {
    observed()!.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 }));
    await release();
  });
  expect(page.traceRead).toHaveBeenCalledTimes(2);
  // Every render that shows the load span, read with the trace as the new viewer, lists only their Recent.
  const fresh = page.renders.slice(before).filter((each) => each.detail.includes('›load_context'));
  expect(fresh.length).toBeGreaterThan(0);
  expect(fresh.flatMap((each) => each.recent)).not.toContain('private run');
  expect(recent()).toEqual(['desk.request']);
});
