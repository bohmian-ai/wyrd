// @vitest-environment node
import { beforeEach, expect, test, vi } from 'vitest';
import type { CardTypes } from 'wyrd-ai';
import type { Executor, WireRequest } from 'wyrd-ai-ui/loaders';
import {
  RunCache,
  alignMetrics,
  experimentExecutor,
  experimentPage,
  fileTree,
  filesQuery,
  hardwareSeries,
  latestRequest,
  nextExperimentState,
  parameterRows,
  parseSort,
  readExperimentState,
  runQuery,
  writeExperimentState,
  writeSort,
  type ExperimentUrlState
} from './experiment-host';
import { action } from '~/routes/tenant-cards-experiment';

/** Every batch the route ran, and what the executor answers for each read. */
const batches: WireRequest[][] = [];
const answers: { run: Executor['run'] } = { run: async (requests) => requests.map((request) => ({ ok: true, value: { op: request.op } })) as never };
const executor: Executor = {
  run: async (requests, signal) => {
    batches.push([...requests]);
    return answers.run(requests, signal);
  }
};
/** The browser session the route resolves, or none when signed out. */
const signedIn: { session: unknown } = { session: null };
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => executor }));
vi.mock('$lib/server/auth/browser-sessions', () => ({ browserSessions: { read: async () => signedIn.session } }));

const SESSION = { tenantKey: 'acme', tenantName: 'Acme', principalId: 'principal-1', client: () => ({}), api: async () => Response.json({}) };
const RUN = 'run-1';
const EXPERIMENT = { kind: 'Experiment', name: 'churn', version: '1.0.0', uid: 'exp_1' } as const;

beforeEach(() => {
  batches.length = 0;
  signedIn.session = SESSION;
  answers.run = async (requests) => requests.map((request) => ({ ok: true, value: { op: request.op } })) as never;
});

function post(body: unknown, headers: Record<string, string> = { 'content-type': 'application/json' }) {
  const request = new Request('http://ui.test/t/acme/cards/experiment', { method: 'POST', headers, body: typeof body === 'string' ? body : JSON.stringify(body) });
  return action({ params: { tenantKey: 'acme' }, request } as never) as Promise<Response>;
}

const defaults: ExperimentUrlState = { tab: 'overview', cmp: [], x: 'step', mv: 'chart' };

test('every workspace choice round-trips through the URL beside the Card reference', () => {
  const state: ExperimentUrlState = {
    tab: 'artifacts',
    run: RUN,
    cmp: [],
    metric: 'val/loss',
    x: 'time',
    mv: 'table',
    path: 'reports/eval report.pdf',
    p: 3,
    q: 'roc',
    status: 'finished',
    sort: 'desc:metric:val:accuracy',
    cursor: 'c2',
    fcursor: 'f2'
  };
  const base = new URLSearchParams({ kind: 'Experiment', name: 'churn', version: '1.0.0', tab: 'stale' });
  const search = writeExperimentState(state, base);
  const params = new URLSearchParams(search);
  expect(params.get('kind')).toBe('Experiment');
  expect(params.getAll('tab')).toEqual(['artifacts']);
  expect(readExperimentState(params)).toEqual(state);
  expect(writeExperimentState(defaults)).toBe('');
  expect(readExperimentState(new URLSearchParams())).toEqual(defaults);
  // A comparison is its own shareable page, beside the table's filter and order.
  const compare: ExperimentUrlState = { ...defaults, cmp: ['run-2', 'run-3', 'run-4'], x: 'time', status: 'finished', sort: 'asc:ended_at' };
  expect(readExperimentState(new URLSearchParams(writeExperimentState(compare)))).toEqual(compare);
});

test('the URL names one page: the Run table, one Run, or a comparison', () => {
  expect(experimentPage(defaults)).toBe('table');
  expect(experimentPage({ ...defaults, status: 'running', cursor: 'c' })).toBe('table');
  expect(experimentPage({ ...defaults, run: 'a' })).toBe('run');
  expect(experimentPage({ ...defaults, cmp: ['a', 'b'] })).toBe('compare');
});

test('malformed URL values read as defaults; a named Run drops a comparison, and a comparison drops repeats and a fourth Run', () => {
  const read = readExperimentState(new URLSearchParams('tab=yaml&run=a&cmp=a&cmp=b&x=bogus&mv=grid&p=-2&status=lost&sort=up:started_at'));
  expect(read).toEqual({ ...defaults, run: 'a' });
  expect(readExperimentState(new URLSearchParams('tab=runs&cmp=a&cmp=&cmp=b&cmp=b&cmp=c&cmp=d')).cmp).toEqual(['a', 'b', 'c']);
  expect(readExperimentState(new URLSearchParams('tab=runs')).tab).toBe('overview');
});

test('run orders parse from and write to their URL text, and malformed orders are no order', () => {
  for (const sort of [{ by: 'started_at', direction: 'asc' }, { by: 'ended_at', direction: 'desc' }, { by: 'metric', direction: 'asc', name: 'f1:macro' }] as CardTypes.RunSort[])
    expect(parseSort(writeSort(sort))).toEqual(sort);
  for (const text of ['asc:metric', 'asc:started_at:x', 'sideways:ended_at', '', undefined]) expect(parseSort(text)).toBeUndefined();
});

test('changing a choice resets only what depended on it', () => {
  const state: ExperimentUrlState = { ...defaults, tab: 'artifacts', run: 'a', metric: 'loss', mv: 'table', path: 'x.csv', p: 2, q: 'x', status: 'running', cursor: 'c', fcursor: 'f' };
  // Switching Run keeps the tab and the table's filter and page.
  expect(nextExperimentState(state, { run: 'b' })).toEqual({ ...defaults, tab: 'artifacts', run: 'b', metric: 'loss', mv: 'table', q: 'x', status: 'running', cursor: 'c' });
  expect(nextExperimentState(state, { q: 'roc' })).toEqual({ ...state, q: 'roc', fcursor: undefined });
  expect(nextExperimentState(state, { sort: 'asc:started_at' })).toEqual({ ...state, sort: 'asc:started_at', cursor: undefined });
  expect(nextExperimentState(state, { path: 'y.csv' })).toEqual({ ...state, path: 'y.csv', p: undefined });
  expect(nextExperimentState(state, { tab: 'plots' })).toEqual({ ...state, tab: 'plots' });
  // Back to the table returns to the same filter and page, and leaves every Run choice behind.
  expect(nextExperimentState(state, { run: undefined })).toEqual({ ...defaults, status: 'running', cursor: 'c' });
  const table: ExperimentUrlState = { ...defaults, status: 'running', cursor: 'c' };
  expect(nextExperimentState(table, { cmp: ['b', 'c', 'd', 'e'] })).toEqual({ ...table, cmp: ['b', 'c', 'd'] });
  expect(nextExperimentState({ ...table, cmp: ['b', 'c'] }, { cmp: [] })).toEqual(table);
});

test('the Run listing and file listing carry only the chosen filters, order and page', () => {
  expect(runQuery(defaults, EXPERIMENT)).toEqual({ experiment: EXPERIMENT });
  expect(runQuery({ ...defaults, status: 'failed', sort: 'desc:metric:loss', cursor: 'c' }, EXPERIMENT)).toEqual({
    experiment: EXPERIMENT,
    statuses: ['failed'],
    sort: { by: 'metric', direction: 'desc', name: 'loss' },
    cursor: 'c'
  });
  expect(filesQuery(defaults)).toEqual({});
  expect(filesQuery({ ...defaults, q: 'roc', fcursor: 'f' })).toEqual({ search: 'roc', cursor: 'f' });
});

test('the browser reader posts one batch, names the viewer it was read as and returns each read outcome; a refused batch answers every read with its problem', async () => {
  const calls: { url: string; init: RequestInit }[] = [];
  const viewers: string[] = [];
  const results = [{ ok: true, data: { run_id: RUN } }, { ok: false, problem: { code: 'WYRD_EXPERIMENT_404_RUN_NOT_FOUND', title: 'Not found', status: 404 } }];
  const read = experimentExecutor('ac me', (viewer) => viewers.push(viewer), async (url, init) => {
    calls.push({ url: String(url), init: init! });
    return Response.json({ viewer: 'principal-b', results });
  });
  const reads = [{ read: 'run', run_id: RUN }, { read: 'run', run_id: 'gone' }] as const;
  expect(await read(reads)).toEqual(results);
  expect(viewers).toEqual(['principal-b']);
  expect(calls[0].url).toBe('/t/ac%20me/cards/experiment');
  expect(calls[0].init).toMatchObject({ method: 'POST', headers: { 'content-type': 'application/json' } });
  expect(JSON.parse(String(calls[0].init.body))).toEqual({ reads });

  const signedOut = experimentExecutor('acme', undefined, async () => Response.json({ code: 'WYRD_AUTH_401_UNAUTHENTICATED', title: 'Sign in', status: 401 }, { status: 401 }));
  expect(await signedOut(reads)).toEqual(reads.map(() => ({ ok: false, problem: expect.objectContaining({ code: 'WYRD_AUTH_401_UNAUTHENTICATED' }) })));
  const broken = experimentExecutor('acme', undefined, async () => new Response('<html>', { status: 502 }));
  expect(await broken(reads)).toEqual(reads.map(() => ({ ok: false, problem: expect.objectContaining({ status: 502 }) })));
});

test('a superseded or cancelled request never becomes current, and its signal is aborted', async () => {
  const slot = latestRequest();
  const held: { signal: AbortSignal; answer: (value: string) => void }[] = [];
  const work = (signal: AbortSignal) => new Promise<string>((resolve) => held.push({ signal, answer: resolve }));
  const first = slot.run(work);
  const second = slot.run(work);
  expect(held[0].signal.aborted).toBe(true);
  held[1].answer('second');
  held[0].answer('first');
  expect(await second).toEqual({ current: true, value: 'second' });
  expect(await first).toEqual({ current: false });

  const third = slot.run(work);
  slot.cancel();
  held[2].answer('third');
  expect(held[2].signal.aborted).toBe(true);
  expect(await third).toEqual({ current: false });

  const failing = slot.run(async () => Promise.reject(new Error('refused')));
  await expect(failing).rejects.toThrow('refused');
  const stale = slot.run(async (signal) => {
    slot.run(async () => 'newer');
    expect(signal.aborted).toBe(true);
    throw new DOMException('aborted', 'AbortError');
  });
  expect(await stale).toEqual({ current: false });
});

const summary = (run_id: string, parameters: Record<string, CardTypes.ParameterValue> = {}) =>
  ({ run_id, experiment_ref: EXPERIMENT, labels: {}, metrics: [], parameters, started_at: '2026-12-01T00:00:00Z', status: 'finished', completed_participants: 0, total_participants: 0 }) as unknown as CardTypes.RunSummary;
const record = (run_id: string) => ({ ...summary(run_id), cards: [], hardware: { enabled: true } }) as unknown as CardTypes.RunRecord;

test('loaded Runs are reused across tabs: summaries need no read, a record is read once, and retain forgets Runs off screen', () => {
  const cache = new RunCache();
  cache.remember([summary('a'), summary('b')]);
  expect(cache.missing(['a', 'b'])).toEqual([]);
  expect(cache.missing(['a', 'c', 'c'])).toEqual([{ read: 'run', run_id: 'c' }]);
  expect(cache.missing(['a'], true)).toEqual([{ read: 'run', run_id: 'a' }]);
  cache.remember([record('a')]);
  expect(cache.missing(['a'], true)).toEqual([]);
  expect(cache.record('a')).toMatchObject({ cards: [] });
  expect(cache.run('a')).toBe(cache.record('a'));
  expect(cache.run('b')).toMatchObject({ run_id: 'b' });
  cache.retain(['a']);
  expect(cache.run('b')).toBeUndefined();
  expect(cache.run('a')).toBeDefined();
  cache.clear();
  expect(cache.run('a')).toBeUndefined();
});

test('a newer summary updates a loaded running record and keeps its Cards and hardware state', () => {
  const cache = new RunCache();
  const cards = [{ card: EXPERIMENT, role: 'input' }];
  const hardware = { enabled: true, limitations: [] };
  cache.remember([{ ...record('a'), status: 'running', description: 'old', cards, hardware } as unknown as CardTypes.RunRecord]);
  const metrics = [{ name: 'loss', step: 9, value: 0.1, timestamp: '2026-12-01T00:09:00Z' }];
  cache.remember([{ ...summary('a', { lr: { type: 'float', value: 0.1 } }), status: 'finished', ended_at: '2026-12-01T00:10:00Z', metrics } as unknown as CardTypes.RunSummary]);
  const updated = cache.record('a');
  expect(updated).toMatchObject({ status: 'finished', ended_at: '2026-12-01T00:10:00Z', metrics, parameters: { lr: { type: 'float', value: 0.1 } }, cards, hardware });
  expect(updated).not.toHaveProperty('description');
  expect(cache.run('a')).toBe(updated);
});

test('hardware series keep recorded points in time order with their scope and unit, and a limitation is a gap, never zero', () => {
  const rows = [
    ['network.bytes_recv', 2048, '2026-12-01T00:00:20+00:00', 2, 0],
    ['cpu.cpu_percent_utilization', 41.5, '2026-12-01T00:00:10+00:00', 1, 0],
    ['network.bytes_recv.eth0', 1024, '2026-12-01T00:00:20+00:00', 2, 1],
    ['cpu.cpu_percent_utilization', 12, '2026-12-01T00:00:00+00:00', 0, 0],
    ['process.resident_memory', 5e8, '2026-12-01T00:00:00+00:00', 0, 1],
    ['gpu.temperature', 70, '2026-12-01T00:00:00+00:00', 0, 2]
  ];
  const limitation = { measurement: 'network.bytes_recv', reason: 'no baseline', observed_at: '2026-12-01T00:00:00+00:00', producer_id: 'host/1' };
  const shaped = hardwareSeries(rows, { enabled: true, limitations: [limitation] });
  const t = (seconds: number) => Date.parse(`2026-12-01T00:00:${String(seconds).padStart(2, '0')}Z`);
  expect(shaped.enabled).toBe(true);
  expect(shaped.limitations).toEqual([limitation]);
  expect(shaped.series).toEqual([
    { name: 'cpu.cpu_percent_utilization', group: 'cpu', scope: 'host', unit: 'percent', points: [{ at: t(0), value: 12 }, { at: t(10), value: 41.5 }] },
    { name: 'process.resident_memory', group: 'memory', scope: 'process', unit: 'bytes', points: [{ at: t(0), value: 5e8 }] },
    { name: 'network.bytes_recv', group: 'network', scope: 'host', unit: 'bytes per interval', points: [{ at: t(0), value: null }, { at: t(20), value: 2048 }] },
    { name: 'network.bytes_recv.eth0', group: 'network', scope: 'host', unit: 'bytes per interval', points: [{ at: t(0), value: null }, { at: t(20), value: 1024 }] },
    { name: 'gpu.temperature', group: 'other', scope: 'unknown', unit: '', points: [{ at: t(0), value: 70 }] }
  ]);
  expect(hardwareSeries([], { enabled: false })).toEqual({ enabled: false, limitations: [], series: [] });
});

test('compared Runs align by recorded step or elapsed time with no interpolated values', () => {
  const point = (step: number, seconds: number, value: number) => ({ name: 'loss', step, value, timestamp: `2026-12-01T00:00:${String(seconds).padStart(2, '0')}Z`, recorded_at: '' });
  const runs = [
    { run_id: 'a', started_at: '2026-12-01T00:00:00Z', points: [point(0, 1, 1), point(2, 3, 0.5), point(2, 4, 0.4)] },
    { run_id: 'b', started_at: '2026-12-01T00:00:01Z', points: [point(1, 3, 0.9)] }
  ];
  expect(alignMetrics(runs, 'step')).toEqual({ xs: [0, 1, 2], values: { a: [1, null, 0.4], b: [null, 0.9, null] } });
  expect(alignMetrics(runs, 'time')).toEqual({ xs: [1000, 2000, 3000, 4000], values: { a: [1, null, 0.5, 0.4], b: [null, 0.9, null, null] } });
  expect(alignMetrics([], 'step')).toEqual({ xs: [], values: {} });
});

test('listed files build a directory tree with subdirectories before files, each in name order', () => {
  const file = (path: string) => ({ path }) as CardTypes.RunFile;
  const tree = fileTree([file('reports/b.pdf'), file('notes.txt'), file('reports/a/x.csv'), file('config.json'), file('reports/a.png')]);
  const shape = (node: ReturnType<typeof fileTree>): unknown => node.children.map((child) => (child.kind === 'dir' ? { [child.path]: shape(child) } : child.path));
  expect(shape(tree)).toEqual([{ reports: [{ 'reports/a': ['reports/a/x.csv'] }, 'reports/a.png', 'reports/b.pdf'] }, 'config.json', 'notes.txt']);
  const [reports] = tree.children;
  expect(reports).toMatchObject({ kind: 'dir', name: 'reports', path: 'reports' });
  expect(fileTree([])).toEqual({ kind: 'dir', name: '', path: '', children: [] });
});

test('parameters compare by recorded type and value, and a Run that did not record one differs', () => {
  const runs = [
    summary('a', { lr: { type: 'float', value: 0.1 }, layers: { type: 'json', value: { a: 1, b: [2] } }, seed: { type: 'int', value: 1 }, flag: { type: 'bool', value: true } }),
    summary('b', { lr: { type: 'float', value: 0.1 }, layers: { type: 'json', value: { b: [2], a: 1 } }, seed: { type: 'str', value: '1' } })
  ];
  const rows = parameterRows(runs);
  expect(rows.map(({ name, differs }) => [name, differs])).toEqual([
    ['flag', true],
    ['layers', false],
    ['lr', false],
    ['seed', true]
  ]);
  expect(rows[0].values).toEqual([{ type: 'bool', value: true }, undefined]);
  expect(parameterRows(runs, true).map((row) => row.name)).toEqual(['flag', 'seed']);
  expect(parameterRows([runs[0]]).every((row) => !row.differs)).toBe(true);
});

test('the workspace route validates every read before issuing any, then answers each outcome positionally as the viewer it names', async () => {
  answers.run = async (requests) =>
    requests.map((request, index) =>
      index === 1 ? { ok: false, problem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Denied', status: 403 } } : { ok: true, value: { op: request.op } }
    ) as never;
  const response = await post({ reads: [{ read: 'run', run_id: RUN }, { read: 'files', run_id: RUN, query: {} }] });
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({
    viewer: 'principal-1',
    results: [
      { ok: true, data: { op: 'experiments.get_run' } },
      { ok: false, problem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Denied', status: 403 } }
    ]
  });
  expect(batches).toEqual([[{ op: 'experiments.get_run', run_id: RUN }, { op: 'experiments.run_files', run_id: RUN }]]);
});

test('the workspace route refuses a malformed body or read, a missing session and a non-JSON post with nothing read', async () => {
  for (const body of ['not json', {}, { reads: [] }, { reads: [{ read: 'run', run_id: RUN }, { read: 'sql', sql: 'SELECT 1' }] }]) {
    const response = await post(body);
    expect(response.status, JSON.stringify(body)).toBe(400);
    expect(await response.json()).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  }
  const form = await post({ reads: [{ read: 'run', run_id: RUN }] }, { 'content-type': 'text/plain' });
  expect(form.status).toBe(400);
  signedIn.session = null;
  const signedOut = await post({ reads: [{ read: 'run', run_id: RUN }] });
  expect(signedOut.status).toBe(401);
  expect(await signedOut.json()).toMatchObject({ code: 'WYRD_AUTH_401_UNAUTHENTICATED' });
  expect(batches).toEqual([]);
});

test('an unexpected executor failure answers a safe problem without its diagnostics', async () => {
  answers.run = async () => {
    throw new Error('stack trace with secrets');
  };
  const response = await post({ reads: [{ read: 'run', run_id: RUN }] });
  expect(response.status).toBe(500);
  const body = await response.text();
  expect(body).not.toContain('secrets');
  expect(JSON.parse(body)).toMatchObject({ code: 'WYRD_SPEC_500_INTERNAL' });
});
