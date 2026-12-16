// @vitest-environment jsdom
/**
 * The board owner with held replies: support and facets show only for the
 * displayed list's tenant and window, superseded replies never land, the
 * URL's facets drive facet reads, Live serializes list then support, and a
 * Live list holds its rows while its reader works with them.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, useLoaderData, useSearchParams, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import { LIVE_MS, useBoard, useLiveHold } from './board';
import { boardRevalidation } from './revalidate';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

/** Every browser read the board made, in order, and the reply each awaits. */
let reads: { url: string; reply: (status: number, body: unknown) => void; signal: AbortSignal }[] = [];
/** Every list (loader) read, in order. */
let lists: string[] = [];
let clock = 0;

beforeEach(() => {
  reads = [];
  lists = [];
  clock = 0;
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
  vi.stubGlobal('fetch', (url: string, init: { signal: AbortSignal }) => {
    return new Promise<Response>((resolve, reject) => {
      init.signal.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
      reads.push({ url, signal: init.signal, reply: (status, body) => resolve(Response.json(body, { status })) });
    });
  });
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

/** The list loader: the tenant and window a list was read in; a relative window ends at `at`, else at the next instant. */
function loader({ params, request }: LoaderFunctionArgs) {
  const url = new URL(request.url);
  lists.push(`${params.tenant}${url.search}`);
  const fixed = url.searchParams.get('w');
  const at = fixed ? undefined : (url.searchParams.get('at') ?? String(++clock));
  return { tenant: params.tenant!, window: fixed ?? `last@${at}`, at, page: url.searchParams.get('page') };
}

function Board() {
  const data = useLoaderData<typeof loader>();
  const [search] = useSearchParams();
  const facets = (search.get('facets') ?? '').split(',').filter(Boolean);
  const board = useBoard<string, string>({
    scope: `${data.tenant}\n${data.window}`,
    support: () => `/support/${data.tenant}/${data.window}`,
    facet: (column) => `/facet/${data.tenant}/${data.window}/${column}`,
    facets,
    live: search.get('live') === '1',
    data,
    at: data.at,
  });
  const shown = { support: board.support?.value ?? board.support?.problem?.code ?? null, facets: Object.fromEntries(Object.entries(board.facets).map(([c, f]) => [c, f.value ?? f.problem?.code])), pending: board.pending, page: data.page };
  return <output>{JSON.stringify(shown)}</output>;
}

/** Mount the board at `entry`; navigate within it as the browser would. */
async function mount(entry: string) {
  const router = createMemoryRouter([{ path: '/t/:tenant/board', loader, Component: Board, shouldRevalidate: boardRevalidation('facets') }], { initialEntries: [entry] });
  const host = document.body.appendChild(document.createElement('div'));
  const root = createRoot(host);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();
  return {
    router,
    shown: () => JSON.parse(host.querySelector('output')?.textContent ?? 'null') as { support: string | null; facets: Record<string, string>; pending: boolean; page: string | null },
    go: async (to: string | number) => {
      await act(async () => {
        await (typeof to === 'number' ? router.navigate(to) : router.navigate(to));
      });
      await settle();
    },
  };
}

/** Let settled promises and navigations reach React. */
const settle = () => act(async () => new Promise((resolve) => setTimeout(resolve, 0)));
/** Answer the open read for `url` with `body`. */
async function answer(url: string, body: unknown = url, status = 200) {
  const read = reads.findLast((each) => each.url === url && !each.signal.aborted);
  expect(read, `a read of ${url} is open`).toBeDefined();
  read!.reply(status, body);
  await settle();
}
const urls = () => reads.map((read) => read.url);

test('another workspace with equal filters shows only its own support, and the last one’s late replies never land', async () => {
  const board = await mount('/t/acme/board?w=h1&facets=service');
  await answer('/support/acme/h1', 'acme-support');
  await answer('/facet/acme/h1/service', 'acme-service');
  expect(board.shown()).toMatchObject({ support: 'acme-support', facets: { service: 'acme-service' }, pending: false });

  // An acme refresh is still in flight when the browser moves to the other workspace's same board.
  await board.go('/t/acme/board?w=h1&facets=service&page=2');
  await board.go('/t/globex/board?w=h1&facets=service');
  expect(board.shown()).toEqual({ support: null, facets: {}, pending: true, page: null });
  expect(urls().slice(-2)).toEqual(['/support/globex/h1', '/facet/globex/h1/service']);

  // The destination's support is held while an older acme reply, success or failure, arrives: it never shows.
  reads.filter((read) => read.url.includes('/acme/')).forEach((read) => read.reply(200, 'late-acme'));
  await settle();
  expect(board.shown()).toEqual({ support: null, facets: {}, pending: true, page: null });
  await answer('/support/globex/h1', 'globex-support');
  await answer('/facet/globex/h1/service', 'globex-service');
  expect(board.shown()).toMatchObject({ support: 'globex-support', facets: { service: 'globex-service' }, pending: false });
});

test('a new window shows its list with pending support; a superseded reply never replaces the newer one', async () => {
  const board = await mount('/t/acme/board?w=h1');
  await answer('/support/acme/h1', 'hour');
  await board.go('/t/acme/board?w=m5');
  expect(board.shown()).toMatchObject({ support: null, pending: true });
  await board.go('/t/acme/board?w=m1');
  expect(board.shown()).toMatchObject({ support: null, pending: true });
  // The five-minute reply arrives after the one-minute window replaced it: it never shows.
  reads.find((read) => read.url === '/support/acme/m5')!.reply(200, 'five-minutes');
  await settle();
  expect(board.shown()).toMatchObject({ support: null, pending: true });
  await answer('/support/acme/m1', 'one-minute');
  expect(board.shown()).toMatchObject({ support: 'one-minute', pending: false });
  // Back to the hour reads its support again; a refused read shows its problem for its own window only.
  await board.go(-2);
  expect(board.shown()).toMatchObject({ support: null, pending: true });
  await answer('/support/acme/h1', { code: 'WYRD_X', title: 'refused' }, 503);
  expect(board.shown()).toMatchObject({ support: 'WYRD_X', pending: false });
});

test('a relative window is pinned in the URL, so paging and Back reread the list alone', async () => {
  const board = await mount('/t/acme/board');
  expect(board.router.state.location.search).toBe('?at=1');
  await answer('/support/acme/last@1');
  const before = reads.length;
  await board.go('/t/acme/board?at=1&page=2');
  await board.go(-1);
  expect(board.shown()).toMatchObject({ support: '/support/acme/last@1', page: null });
  expect(lists).toEqual(['acme', 'acme?at=1&page=2', 'acme?at=1']);
  expect(reads.length).toBe(before);
});

test('facets follow the URL: one read to open, none to close, and Back and Forward restore their counts', async () => {
  const board = await mount('/t/acme/board?w=h1&facets=level');
  await answer('/support/acme/h1');
  await answer('/facet/acme/h1/level', 'level-1');
  await board.go('/t/acme/board?w=h1&facets=level,service');
  expect(urls().slice(-1)).toEqual(['/facet/acme/h1/service']);
  await board.go('/t/acme/board?w=h1&facets=level,service&page=2');
  // Closing service before its reply arrives drops it, and its late reply never lands; level keeps its answer.
  await board.go('/t/acme/board?w=h1&facets=level&page=2');
  reads.at(-1)!.reply(200, 'late-service');
  await settle();
  expect(board.shown()).toMatchObject({ facets: { level: 'level-1' }, page: '2' });
  const before = reads.length;
  await board.go(-1);
  expect(urls().slice(before)).toEqual(['/facet/acme/h1/service']);
  await answer('/facet/acme/h1/service', 'service-1');
  expect(board.shown()).toMatchObject({ facets: { level: 'level-1', service: 'service-1' }, page: '2' });
  await board.go(1);
  expect(board.shown()).toMatchObject({ facets: { level: 'level-1' }, page: '2' });
  // A new population rereads every open facet once.
  await board.go('/t/acme/board?w=m5&facets=level');
  expect(urls().slice(-2)).toEqual(['/support/acme/m5', '/facet/acme/h1/level'.replace('h1', 'm5')]);
});

test('Live reads the list, then its support, one refresh at a time, and Pause stops it', async () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'], shouldAdvanceTime: true });
  const board = await mount('/t/acme/board?w=h1&live=1&facets=level');
  await answer('/support/acme/h1', 's0');
  await answer('/facet/acme/h1/level', 'f0');
  const tick = async () => {
    await act(async () => void vi.advanceTimersByTime(LIVE_MS));
    await settle();
  };
  await tick();
  // One list read, then its support and open facet; the earlier answers stay shown for the unchanged window.
  expect(lists.slice(-1)).toEqual(['acme?w=h1&live=1&facets=level']);
  expect(urls().slice(-2)).toEqual(['/support/acme/h1', '/facet/acme/h1/level']);
  expect(board.shown()).toMatchObject({ support: 's0', pending: true });
  // Held past the next tick, the refresh is not repeated until its support settles.
  await tick();
  expect(lists).toHaveLength(2);
  await answer('/support/acme/h1', 's1');
  await answer('/facet/acme/h1/level', 'f1');
  expect(board.shown()).toMatchObject({ support: 's1', facets: { level: 'f1' }, pending: false });
  await tick();
  expect(lists).toHaveLength(3);
  // Pause: the pending cycle retires and no further list or support read follows.
  await board.go('/t/acme/board?w=h1&facets=level');
  const [listed, read] = [lists.length, reads.length];
  await tick();
  await tick();
  expect([lists.length, reads.length]).toEqual([listed, read]);
});

test('Live over a relative window moves the window, reading its support once per refresh', async () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'], shouldAdvanceTime: true });
  const board = await mount('/t/acme/board?live=1');
  await answer('/support/acme/last@1');
  await act(async () => void vi.advanceTimersByTime(LIVE_MS));
  await settle();
  expect(lists).toEqual(['acme?live=1', 'acme?live=1']);
  expect(board.router.state.location.search).toBe('?live=1&at=2');
  expect(urls()).toEqual(['/support/acme/last@1', '/support/acme/last@2']);
  expect(board.shown()).toMatchObject({ support: null, pending: true });
});

function Held({ rows, live, scope, opened }: { rows: string[]; live: boolean; scope: string; opened: boolean }) {
  const hold = useLiveHold(rows, { live, scope, opened, keys: (each) => each });
  return (
    <div data-region {...hold.region}>
      <output>{JSON.stringify({ shown: hold.shown, holding: hold.holding, fresh: hold.fresh })}</output>
      <button onClick={hold.resume}>Resume</button>
    </div>
  );
}

test('a Live list holds its rows while read, counts distinct arrivals once, and Resume shows the latest', async () => {
  const host = document.body.appendChild(document.createElement('div'));
  const root = createRoot(host);
  mounted.push(root);
  const render = (rows: string[], extra: { scope?: string; opened?: boolean; live?: boolean } = {}) =>
    act(() => root.render(<Held rows={rows} live={extra.live ?? true} scope={extra.scope ?? 'acme'} opened={extra.opened ?? false} />));
  const shown = () => JSON.parse(host.querySelector('output')!.textContent!);
  render(['a', 'b']);
  // Pointer over the list holds it; two polls bring c, then c and d: three distinct arrivals are never counted twice.
  act(() => host.querySelector('[data-region]')!.dispatchEvent(new PointerEvent('pointerover', { bubbles: true })));
  render(['c', 'a', 'b']);
  expect(shown()).toEqual({ shown: ['a', 'b'], holding: true, fresh: 1 });
  render(['d', 'c', 'a']);
  expect(shown()).toEqual({ shown: ['a', 'b'], holding: true, fresh: 2 });
  act(() => host.querySelector('button')!.click());
  expect(shown()).toEqual({ shown: ['d', 'c', 'a'], holding: false, fresh: 0 });
  // An opened record holds until Resume, even after it closes; another population shows its own rows and ends that hold.
  render(['d', 'c', 'a'], { opened: true });
  render(['e', 'd', 'c'], { opened: false });
  expect(shown()).toEqual({ shown: ['d', 'c', 'a'], holding: true, fresh: 1 });
  render(['x'], { scope: 'acme-errors' });
  expect(shown()).toEqual({ shown: ['x'], holding: false, fresh: 0 });
  // Paused, nothing holds.
  render(['y'], { live: false, opened: true });
  expect(shown()).toMatchObject({ shown: ['y'], holding: false });
});
