// @vitest-environment node
import { expect, test, vi } from 'vitest';
import type { Executor, QueryResult, WireRequest } from 'wyrd-ai-ui/loaders';
import { loader, shouldRevalidate } from '~/routes/tenant-verify';
import { pinWindow } from '~/lib/revalidate';
import { loader as supportLoader } from '~/routes/tenant-verify-support';
import { loader as observeLoader, shouldRevalidate as observeRevalidates } from '~/routes/tenant-observe';
import { loader as observeSupportLoader } from '~/routes/tenant-observe-support';

/** Every read the Verify and Observe boards issue, per executor batch (one sequential wave each). */
const batches: WireRequest[][] = [];
/** How many rows each read answers. */
const size = { rows: 1 };
const executor: Executor = {
  run: async (requests) => {
    batches.push([...requests]);
    return requests.map(() => ({ ok: true, value: answer(size.rows) })) as never;
  }
};
const answer = (rows: number): QueryResult =>
  ({
    columns: ['value', 'executions', 'start_time_unix_nano', 'duration_nano'].map((name) => ({ name })),
    rows: Array.from({ length: rows }, (_, i) => [`v-${i}`, 1, '2026-11-24T13:00:00Z', 1_000_000]),
    terminal: { outcome: 'success', row_count: rows, warnings: [] }
  }) as never;
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => executor }));
vi.mock('$lib/server/auth/browser-sessions', () => ({
  browserSessions: { read: async () => ({ tenantKey: 'acme', tenantName: 'Acme', principalId: reader.id, client: () => ({}), api: async () => Response.json({ items: [] }) }) }
}));

/** The signed-in principal the mocked session answers as. */
const reader = { id: 'principal-a' };

const PAGE = 'http://ui.test/t/acme/verify';
const args = (url: string) => ({ params: { tenantKey: 'acme' }, request: new Request(url) }) as never;

/** The reads one request costs at `rows` rows per answer: waves and requests per wave. */
async function cost(read: () => Promise<unknown>, rows: number) {
  batches.length = 0;
  size.rows = rows;
  await read();
  return batches.map((batch) => batch.map((request) => request.op));
}

test('a Verify page, its next page and its sort read the list alone, the same at 1 and 50 rows', async () => {
  for (const search of ['', '?after=%5B%222026-11-24T13%3A00%3A00Z%22%2C%22e-1%22%5D', '?sort=status:asc']) {
    const one = await cost(() => loader(args(`${PAGE}${search}`)), 1);
    expect(one).toHaveLength(1);
    expect(one[0]).toHaveLength(1);
    expect(await cost(() => loader(args(`${PAGE}${search}`)), 50)).toEqual(one);
  }
});

test('the support route reads the population once, its cost the same at 1 and 50 values, and an opened facet reads only itself', async () => {
  const support = `${PAGE}/support?last=1h`;
  const full = await cost(() => supportLoader(args(support)), 1);
  // Status and Verdict counts and the two timelines, each one Bifrost read.
  expect(full.flat()).toEqual(['bifrost.query', 'bifrost.query', 'bifrost.query', 'bifrost.query']);
  expect(await cost(() => supportLoader(args(support)), 50)).toEqual(full);

  const opened = await cost(() => supportLoader(args(`${support}&facets=run_id&charts=0`)), 1);
  expect(opened[0]).toHaveLength(1);
  expect(await cost(() => supportLoader(args(`${support}&facets=run_id&charts=0`)), 50)).toEqual(opened);
});

test('a pinned relative window is the one the list reads, and pinning a shown window reruns no loader', async () => {
  const pinned = (await loader(args(`${PAGE}?last=1h&at=2026-11-24T13:00:00.000Z`))) as { range: { from: string; to: string }; state: { at?: string } };
  expect(pinned.range).toEqual({ from: '2026-11-24T12:00:00.000Z', to: '2026-11-24T13:00:00.000Z' });
  expect(pinned.state.at).toBe('2026-11-24T13:00:00.000Z');
  const fresh = (await loader(args(PAGE))) as { range: { to: string }; state: { at?: string } };
  expect(fresh.state.at).toBe(fresh.range.to);
  const revalidates = (from: string, to: string) =>
    shouldRevalidate({ currentUrl: new URL(`${PAGE}${from}`), nextUrl: new URL(`${PAGE}${to}`), defaultShouldRevalidate: true } as never);
  // Only the window the shown list was read over is added without a read; any other instant reads its own.
  expect(revalidates('?last=1h', '?last=1h&at=2026-11-24T13%3A00%3A00.000Z')).toBe(true);
  pinWindow('last=1h', '2026-11-24T13:00:00.000Z');
  expect(revalidates('?last=1h', '?last=1h&at=2026-11-24T13%3A00%3A00.000Z')).toBe(false);
  expect(revalidates('?last=1h', '?last=1h&at=2026-11-24T14%3A00%3A00.000Z')).toBe(true);
  expect(revalidates('?last=1h&at=2026-11-24T13%3A00%3A00.000Z', '?last=1h')).toBe(true);
});

test('opening a facet reruns no loader; a new page or population does', () => {
  const revalidates = (from: string, to: string) =>
    shouldRevalidate({ currentUrl: new URL(`${PAGE}${from}`), nextUrl: new URL(`${PAGE}${to}`), defaultShouldRevalidate: true } as never);
  expect(revalidates('?last=1h', '?last=1h&facets=run_id')).toBe(false);
  expect(revalidates('?last=1h&facets=run_id', '?last=1h')).toBe(false);
  expect(revalidates('?last=1h', '?last=6h')).toBe(true);
});

const OBSERVE = 'http://ui.test/t/acme/observe';

test('an Observe list page reads the list alone, the same at 1 and 50 rows, for Traces, Spans and Logs', async () => {
  const list = [['bifrost.query']];
  // A Traces page then counts the spans and errors of its visible traces in one read.
  const traces = [['bifrost.query'], ['bifrost.query']];
  for (const [search, waves] of [
    ['?signal=traces', traces],
    ['?signal=traces&mode=spans', list],
    ['?signal=logs', list],
    ['?signal=logs&after=%5B%222026-11-24T13%3A00%3A00Z%22%2C%22r-1%22%5D', list]
  ] as const) {
    expect(await cost(() => observeLoader(args(`${OBSERVE}${search}`)), 1)).toEqual(waves);
    expect(await cost(() => observeLoader(args(`${OBSERVE}${search}`)), 50)).toEqual(waves);
  }
});

test('Observe support reads the population once at any size, and an opened facet reads only that facet', async () => {
  const support = `${OBSERVE}/support?signal=logs&last=1h`;
  const full = await cost(() => observeSupportLoader(args(support)), 1);
  expect(await cost(() => observeSupportLoader(args(support)), 50)).toEqual(full);

  const facet = await cost(() => observeSupportLoader(args(`${support}&facet=service_name`)), 1);
  expect(facet).toEqual([['bifrost.query']]);
  expect(await cost(() => observeSupportLoader(args(`${support}&facet=service_name`)), 50)).toEqual(facet);

  const refused = (await observeSupportLoader(args(`${support}&facet=not_a_column`))) as Response;
  expect(refused.status).toBe(400);
});

test('selecting a span or opening an Observe facet reruns no loader; a new page does', () => {
  const revalidates = (from: string, to: string) =>
    observeRevalidates({ currentUrl: new URL(`${OBSERVE}${from}`), nextUrl: new URL(`${OBSERVE}${to}`), defaultShouldRevalidate: true } as never);
  expect(revalidates('?signal=logs', '?signal=logs&facets=event_name')).toBe(false);
  expect(revalidates('?trace=t-1', '?trace=t-1&span=s-2')).toBe(false);
  expect(revalidates('?signal=logs', '?signal=logs&after=%5B%22x%22%5D')).toBe(true);
});

test('the support route validates the population whatever facets it is asked for, before any read', async () => {
  const where = (clauses: unknown) => `where=${encodeURIComponent(JSON.stringify(clauses))}`;
  const injected = where([{ column: 'status IS NULL OR true OR status', value: null }]);
  for (const search of [`${injected}&facets=`, `${injected}&facets=not_a_facet&charts=0`, `${where([null])}&facets=`, `${where([null])}`]) {
    batches.length = 0;
    const refused = (await supportLoader(args(`${PAGE}/support?last=1h&${search}`))) as Response;
    expect(refused.status, search).toBe(400);
    expect(batches, search).toEqual([]);
  }
});

test('a Verify list over a malformed WHERE is refused with its filters intact and reads nothing', async () => {
  batches.length = 0;
  const refused = (await loader(args(`${PAGE}?where=${encodeURIComponent('[null]')}`))) as { problem?: { code: string }; state: { where: readonly unknown[] } };
  expect(refused.problem?.code).toBeDefined();
  expect(refused.state.where).toEqual([null]);
  expect(batches).toEqual([]);
});

test('Verify and Observe name the signed-in principal, so another reader’s board answers never show', async () => {
  for (const read of [() => loader(args(PAGE)), () => observeLoader(args(OBSERVE))]) {
    reader.id = 'principal-a';
    const first = (await read()) as { principal: string };
    reader.id = 'principal-b';
    const second = (await read()) as { principal: string };
    expect([first.principal, second.principal]).toEqual(['principal-a', 'principal-b']);
  }
  reader.id = 'principal-a';
});

test('equal params in another order rerun no loader, so a facet toggle never rereads the list', () => {
  const revalidates = (from: string, to: string) =>
    shouldRevalidate({ currentUrl: new URL(`${PAGE}${from}`), nextUrl: new URL(`${PAGE}${to}`), defaultShouldRevalidate: true } as never);
  expect(revalidates('?last=6h&at=2026-11-24T13%3A00%3A00.000Z&group=run_id', '?group=run_id&last=6h&at=2026-11-24T13%3A00%3A00.000Z&facets=run_id')).toBe(false);
  expect(revalidates('?last=6h&group=run_id', '?group=subject_name&last=6h')).toBe(true);
});
