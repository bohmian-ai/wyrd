import { beforeEach, expect, test, vi } from 'vitest';

/** Every batch of reads either Verify loader sent the server. */
let reads = 0;

vi.mock('~/server/session', async (importOriginal) => ({
  ...(await importOriginal<typeof import('~/server/session')>()),
  requireTenantSession: async (_tenant: string, request: Request) => ({ session: { principalId: 'p', client: () => ({}), api: async () => new Response() }, url: new URL(request.url) }),
  requireApiSession: async () => ({ client: () => ({}), api: async () => new Response() }),
}));
vi.mock('wyrd-ai-ui/node', () => ({
  nodeExecutor: () => ({
    run: async () => {
      reads += 1;
      throw new Error('a refused URL must not read');
    },
  }),
}));

const board = await import('./tenant-verify');
const support = await import('./tenant-verify-support');

beforeEach(() => {
  reads = 0;
});

const MALFORMED = ['[', '{"column":"status"}', '"status"', 'null', '7'];

test.each(MALFORMED)('the board refuses where=%s as a field error and reads nothing', async (where) => {
  const request = new Request(`http://ui.test/t/dev/verify?where=${encodeURIComponent(where)}`, { headers: { Accept: 'text/html' } });
  const data = await board.loader({ params: { tenantKey: 'dev' }, request, context: {} } as never);
  expect(data.problem?.detail).toContain('input.where');
  expect(data.list).toBeUndefined();
  expect(data.support).toBeUndefined();
  expect(reads).toBe(0);
});

test.each(MALFORMED)('support refuses where=%s as a field error and reads nothing', async (where) => {
  const request = new Request(`http://ui.test/t/dev/verify/support?where=${encodeURIComponent(where)}`);
  const response = (await support.loader({ params: { tenantKey: 'dev' }, request, context: {} } as never)) as Response;
  expect(response.status).toBe(400);
  expect(((await response.json()) as { detail: string }).detail).toContain('input.where');
  expect(reads).toBe(0);
});

const HALF = [
  ['from=2026-12-16T08:00:00.000Z', 'input.to'],
  ['to=2026-12-16T09:00:00.000Z', 'input.from'],
] as const;

test.each(HALF)('both Verify entries refuse the half range %s before any read', async (bound, field) => {
  const page = await board.loader({ params: { tenantKey: 'dev' }, request: new Request(`http://ui.test/t/dev/verify?${bound}`, { headers: { Accept: 'text/html' } }), context: {} } as never);
  expect(page.problem?.detail).toContain(field);
  expect(page.list).toBeUndefined();
  expect(page.support).toBeUndefined();
  const response = (await support.loader({ params: { tenantKey: 'dev' }, request: new Request(`http://ui.test/t/dev/verify/support?${bound}`), context: {} } as never)) as Response;
  expect(response.status).toBe(400);
  expect(((await response.json()) as { detail: string }).detail).toContain(field);
  expect(reads).toBe(0);
});

test.each(HALF)('other signals keep their default window for the half range %s', async (bound) => {
  const { readState } = await import('$lib/observe-host');
  expect(readState(new URLSearchParams(`signal=logs&${bound}`))).toMatchObject({ last: '1h', from: undefined, to: undefined });
});
