/**
 * Home's Service reads: the twelve observed Services, then one trend read of
 * exactly the names returned, skipped when none were.
 */
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { LoaderFunctionArgs } from 'react-router';
import type { WireRequest } from 'wyrd-ai-ui/loaders';

/** Every read the loader made, in order: executor requests and `/v1` calls. */
const recorded: { executor: WireRequest[]; api: { method: string; path: string; body?: unknown }[] } = { executor: [], api: [] };
/** The Service rows the next read of Services answers. */
let services: unknown[][] = [];
/** The `/v1` answers by `METHOD path`; any other call answers an empty success. */
let answers: Record<string, () => Response> = {};
/** When set, every read stays pending until its signal aborts, then rejects as `fetch` does. */
let held = false;

/** A read that never answers and rejects with the signal's AbortError once `signal` aborts. */
const pending = (signal?: AbortSignal) =>
  new Promise<never>((_, fail) => signal?.addEventListener('abort', () => fail(signal.reason), { once: true }));

/** A completed query in the server's envelope: `columns` named, every row positional. */
const result = (columns: string[], rows: unknown[][]) => ({
  columns: columns.map((name) => ({ name, data_type: 'Utf8', nullable: true })),
  rows,
  terminal: { outcome: 'completed' },
});

vi.mock('wyrd-ai-ui/node', () => ({
  nodeExecutor: () => ({
    async run(requests: readonly WireRequest[], signal?: AbortSignal) {
      if (held) return pending(signal);
      return requests.map((request) => {
        recorded.executor.push(request);
        if (request.op === 'cards.inventory') return { ok: true, value: { counts: [], recent: [] } };
        if (request.op === 'cards.lookup') return { ok: true, value: { items: [] } };
        if (request.op !== 'bifrost.query') return { ok: true, value: {} };
        if (request.sql.includes('ORDER BY errors DESC')) return { ok: true, value: result(['service_name', 'operations', 'errors', 'error_percent', 'p95_ms'], services) };
        return { ok: true, value: result(['service_name', 'at', 'operations'], []) };
      });
    },
  }),
}));

const session = {
  tenantKey: 'acme',
  client: () => ({}),
  async api(method: string, path: string, body?: unknown, signal?: AbortSignal) {
    if (held) return pending(signal);
    recorded.api.push({ method, path, body });
    const answer = answers[`${method} ${path}`];
    if (answer) return answer();
    if (path === '/analytics/home') return Response.json({ dashboard: null });
    return Response.json({ panels: [] });
  },
};

vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ url: new URL(request.url), session }),
  tenantAction: async (_tenant: string, request: Request, run: (form: FormData, session: unknown) => unknown) => run(await request.formData(), session),
}));

const { action, loader } = await import('./tenant-home');

const NOW = Date.parse('2026-12-16T12:00:00Z');

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['Date'] });
  vi.setSystemTime(NOW);
  recorded.executor = [];
  recorded.api = [];
  answers = {};
  held = false;
});

afterEach(() => {
  vi.useRealTimers();
});

/** Run Home's loader for `?last=15m` and wait for every streamed section. */
async function home() {
  const request = new Request('http://ui.test/t/acme?last=15m');
  const data = (await loader({ params: { tenantKey: 'acme' }, request, context: {} } as unknown as LoaderFunctionArgs)) as Record<string, unknown>;
  const settle = async (value: unknown): Promise<unknown> => {
    if (value instanceof Promise) return settle(await value);
    if (value && typeof value === 'object' && !Array.isArray(value)) await Promise.all(Object.values(value).map(settle));
    return value;
  };
  await settle(data);
  return recorded.executor.filter((each): each is Extract<WireRequest, { op: 'bifrost.query' }> => each.op === 'bifrost.query' && each.sql.includes('bifrost.traces.spans'));
}

test('home skips trends only for empty services', async () => {
  services = [];
  const empty = await home();
  expect(empty).toHaveLength(1);
  expect(empty[0].sql).toContain('ORDER BY errors DESC');
  expect(empty[0].params).toEqual(['2026-12-16T11:45:00.000Z', '2026-12-16T12:00:00.000Z']);

  recorded.executor = [];
  services = [
    ['checkout', 40, 2, 5, 12.5],
    ['search', 10, 0, 0, 3],
  ];
  const named = await home();
  const trends = named.filter((each) => each.sql.includes('date_bin'));
  expect(named).toHaveLength(2);
  expect(trends).toHaveLength(1);
  expect(trends[0].sql).toContain('service_name IN ($4, $5)');
  expect(trends[0].params?.slice(3)).toEqual(['checkout', 'search']);
});

test('a disconnect during Home reads settles every section on its own problem', async () => {
  held = true;
  const unhandled: unknown[] = [];
  const track = (reason: unknown) => unhandled.push(reason);
  process.on('unhandledRejection', track);
  try {
    const disconnect = new AbortController();
    const request = new Request('http://ui.test/t/acme?last=15m', { signal: disconnect.signal });
    const data = await loader({ params: { tenantKey: 'acme' }, request, context: {} } as unknown as LoaderFunctionArgs);
    disconnect.abort();
    const [charts, failures, services, inventory] = await Promise.all([data.charts, data.failures, data.services, data.inventory]);
    await new Promise((settled) => setTimeout(settled, 0));

    expect(charts.selected).toMatchObject({ problem: expect.objectContaining({ code: expect.any(String) }) });
    expect(failures.table.result.state).toBe('error');
    expect(services).toMatchObject({ summary: { state: 'error' }, trends: null });
    expect(inventory.state).toBe('error');
    expect(unhandled).toEqual([]);
  } finally {
    process.off('unhandledRejection', track);
  }
});

/** Post Home's chart form with `fields`; answers what the action returned and its status. */
async function post(fields: Record<string, string>) {
  const body = new FormData();
  for (const [name, value] of Object.entries(fields)) body.set(name, value);
  const request = new Request('http://ui.test/t/acme', { method: 'POST', body });
  const acted = (await action({ params: { tenantKey: 'acme' }, request, context: {} } as unknown as Parameters<typeof action>[0])) as unknown;
  return acted && typeof acted === 'object' && 'data' in acted && 'init' in acted ? { ...(acted as { data: object }).data, status: (acted as { init: { status: number } }).init.status } : acted;
}

const problem = (status: number, code: string) => () => Response.json({ type: 'about:blank', status, code, title: code }, { status, headers: { 'content-type': 'application/problem+json' } });

test('home retries selection without duplicating creation', async () => {
  const starters = JSON.stringify({ default_range: { last: '6h' }, panels: [{ id: 'outcomes' }] });
  answers['POST /analytics/assets'] = () => Response.json({ summary: { id: 'dash-1' }, revision: 1, title: 'Home' });
  answers['PUT /analytics/home'] = problem(503, 'WYRD_ANALYTICS_503_UNAVAILABLE');
  expect(await post({ intent: 'layout', definition: starters })).toMatchObject({ unselected: 'dash-1', problem: expect.any(Object) });

  answers['PUT /analytics/home'] = () => Response.json({});
  expect(await post({ intent: 'select', dashboard_id: 'dash-1' })).toEqual({ done: 'Saved your Home charts.' });
  expect(recorded.api.map(({ method, path, body }) => [method, path, body])).toEqual([
    ['POST', '/analytics/assets', { title: 'Home', definition: { kind: 'dashboard', spec: JSON.parse(starters) } }],
    ['PUT', '/analytics/home', { dashboard_id: 'dash-1' }],
    ['PUT', '/analytics/home', { dashboard_id: 'dash-1' }],
  ]);

  recorded.api = [];
  answers['PUT /analytics/assets/dash-1'] = problem(409, 'WYRD_ANALYTICS_409_REVISION_CONFLICT');
  const draft = { default_range: { last: '6h' }, panels: [] };
  expect(await post({ intent: 'layout', definition: JSON.stringify(draft), dashboard: 'dash-1', base_revision: '1', title: 'Home' })).toMatchObject({ conflict: { base: 1, draft }, status: 409 });
  expect(await post({ intent: 'reset' })).toMatchObject({ done: expect.any(String) });
  expect(recorded.api.map(({ method, path, body }) => [method, path, body])).toEqual([
    ['PUT', '/analytics/assets/dash-1', { base_revision: 1, title: 'Home', definition: { kind: 'dashboard', spec: draft } }],
    ['DELETE', '/analytics/home', undefined],
  ]);
});

test('a lost selection answer keeps the created dashboard for a retry of the selection alone', async () => {
  const { HttpError } = await import('$lib/server/http');
  const starters = JSON.stringify({ default_range: { last: '6h' }, panels: [{ id: 'outcomes' }] });
  answers['POST /analytics/assets'] = () => Response.json({ summary: { id: 'dash-2' }, revision: 1, title: 'Home' });
  answers['PUT /analytics/home'] = () => {
    throw new HttpError(502, { code: 'WYRD_UI_502_UPSTREAM' });
  };
  expect(await post({ intent: 'layout', definition: starters })).toMatchObject({ unselected: 'dash-2', problem: expect.any(Object) });
  expect(await post({ intent: 'select', dashboard_id: 'dash-2' })).toMatchObject({ unselected: 'dash-2' });
  expect(recorded.api.filter(({ path }) => path === '/analytics/assets')).toHaveLength(1);
});
