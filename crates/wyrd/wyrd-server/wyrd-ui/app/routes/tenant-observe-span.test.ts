/** One record read alone: exactly a validated log key or a trace and span pair, over the search's range. */
import { beforeEach, expect, test, vi } from 'vitest';

const reads: unknown[][] = [];
vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ url: new URL(request.url), session: { client: () => ({}), api: () => undefined } }),
}));
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => ({}) }));
vi.mock('wyrd-ai-ui/loaders', async (original) => ({
  ...(await original<typeof import('wyrd-ai-ui/loaders')>()),
  loadPanel: async (...args: unknown[]) => {
    reads.push(args);
    return { input: args[1], result: { state: 'empty', data: { columns: [], rows: [] }, reason: '' } };
  },
}));

const { loader } = await import('./tenant-observe-span');

beforeEach(() => {
  reads.length = 0;
});

const call = (search: string) => loader({ params: { tenantKey: 'acme' }, request: new Request(`http://ui/t/acme/observe/span?${search}`), context: {} } as never);
const RANGE = 'from=2026-12-16T08%3A00%3A00.000Z&to=2026-12-16T09%3A00%3A00.000Z';

test('a log key reads that log record over the frozen bounds', async () => {
  const key = { time_unix_nano: '1765872000000000000', wyrd_row_id: 'r1' };
  await call(`log=${encodeURIComponent(JSON.stringify(key))}&${RANGE}`);
  expect(reads).toHaveLength(1);
  expect(reads[0][0]).toBe('RecordDetail');
  expect(reads[0][1]).toEqual({ log: key });
  expect((reads[0][2] as { range: unknown }).range).toEqual({ from: '2026-12-16T08:00:00.000Z', to: '2026-12-16T09:00:00.000Z' });
});

test('a trace and span read that span', async () => {
  await call(`trace=t1&span=s1&${RANGE}`);
  expect(reads.map((each) => each[1])).toEqual([{ traceId: 't1', spanId: 's1' }]);
});

test('any other shape is refused before a read', async () => {
  for (const search of ['', 'trace=t1', 'span=s1', `log=x&trace=t1&span=s1`, 'log=x&span=s1']) {
    const refused = await call(`${search}&${RANGE}`).then(
      () => undefined,
      (error: unknown) => error,
    );
    expect(refused instanceof Response && refused.status, search).toBe(400);
  }
  expect(reads).toHaveLength(0);
});
