// @vitest-environment node
import { expect, test, vi } from 'vitest';
import type { Executor, QueryResult, WireRequest } from 'wyrd-ai-ui/loaders';
import { loader, shouldRevalidate } from '~/routes/tenant-verify';
import { loader as supportLoader } from '~/routes/tenant-verify-support';

/** Every read the Verify board issues, per executor batch (one sequential wave each). */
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
    columns: [{ name: 'value' }, { name: 'executions' }],
    rows: Array.from({ length: rows }, (_, i) => [`v-${i}`, 1]),
    terminal: { outcome: 'success', row_count: rows, warnings: [] }
  }) as never;
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => executor }));
vi.mock('$lib/server/auth/browser-sessions', () => ({
  browserSessions: { read: async () => ({ tenantKey: 'acme', tenantName: 'Acme', client: () => ({}), api: async () => Response.json({ items: [] }) }) }
}));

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
  for (const search of ['', '?after=%5B%222026-11-24T13%3A00%3A00Z%22%2C%22e-1%22%5D', '?sort=status&dir=asc']) {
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

test('opening a facet reruns no loader; a new page or population does', () => {
  const revalidates = (from: string, to: string) =>
    shouldRevalidate({ currentUrl: new URL(`${PAGE}${from}`), nextUrl: new URL(`${PAGE}${to}`), defaultShouldRevalidate: true } as never);
  expect(revalidates('?last=1h', '?last=1h&facets=run_id')).toBe(false);
  expect(revalidates('?last=1h&facets=run_id', '?last=1h')).toBe(false);
  expect(revalidates('?last=1h', '?last=6h')).toBe(true);
});
