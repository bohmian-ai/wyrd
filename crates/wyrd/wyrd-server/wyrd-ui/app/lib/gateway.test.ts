// @vitest-environment node
import { expect, test, vi } from 'vitest';
import type { Executor, Problem, QueryResult, WireRequest } from 'wyrd-ai-ui/loaders';
import { action, loader, shouldRevalidate as gatewayRevalidates } from '~/routes/tenant-settings-gateway';
import { shouldRevalidate as shellRevalidates } from '~/routes/tenant-layout';
import { shouldRevalidate as settingsRevalidates } from '~/routes/tenant-settings-layout';
import { loader as modelsLoader } from '~/routes/tenant-settings-gateway-models';
import { loader as layoutLoader } from '~/routes/tenant-settings-layout';
import { MODEL_PAGE, draftOf, windowOf, type ModelPage, type Read } from './gateway';

type Query = Extract<WireRequest, { op: 'bifrost.query' }>;
/** Every Bifrost read the Gateway pages issue, per executor batch. */
const batches: WireRequest[][] = [];
const empty = { columns: [], rows: [], terminal: { outcome: 'success', row_count: 0, warnings: [] } };
/** A result with `columns` and `rows`. */
const result = (columns: string[], rows: unknown[][]): QueryResult => ({ ...empty, columns: columns.map((name) => ({ name })), rows }) as never;
/** What the stub answers each read; when it answers nothing, a count answers one zero row, as Bifrost does, and anything else no rows. */
let answer: (read: Query) => QueryResult | Problem | undefined = () => undefined;
const executor: Executor = {
  run: async (requests) => {
    batches.push([...requests]);
    return requests.map((request) => {
      const read = request as Query;
      const answered = answer(read) ?? (read.sql.startsWith('SELECT count(*)') ? result(['unpriced'], [[0]]) : (empty as never));
      return 'code' in answered ? { ok: false, problem: answered } : { ok: true, value: answered };
    }) as never;
  }
};
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => executor }));
/** The session every request helper resolves, set per visit or submit. */
const signedIn = vi.hoisted(() => ({ session: null as unknown }));
vi.mock('$lib/server/auth/browser-sessions', () => ({ browserSessions: { read: async () => signedIn.session } }));

const PAGE = 'http://ui.test/t/acme/settings/gateway';

const NOW = Date.UTC(2026, 10, 24, 13, 30);
const PRINCIPAL = '01890f28-7c4a-7cc3-98e7-4f4a3c2d1b07';
const governance = {
  limits: [{ subject: 'tenant', target: 'all', requests_per_minute: 1200, tokens_per_minute: null, concurrent_calls: 64 }],
  budgets: [{ subject: 'tenant', target: 'all', period: 'calendar_month_utc', amount: '900', currency: 'USD', on_exhaustion: 'reject' }],
  unknown_cost: 'allow_unpriced'
};
const openai = { name: 'openai', adapter: 'openai', auth: { bearer: { credential: 'openai-key' } }, models: ['gpt-4o'], access: 'open' };
const recording = { staged: 41, dropped: 2, last_staged_at: '2026-11-24T13:28:00Z', last_dropped_at: '2026-11-24T13:20:00Z', last_drop_reason: 'shed' };
const quotas = [
  {
    scope: { budget: { subject: 'tenant', target: 'all', period: 'calendar_month_utc' } },
    measure: 'spend',
    limit: '900',
    consumed: '12.5',
    remaining: '887.5',
    currency: 'USD',
    refusal_code: 'WYRD_GATEWAY_429_BUDGET_EXCEEDED',
    approximate: true,
    refreshed_at: '2026-11-24T13:29:00Z',
    resets_at: '2026-12-01T00:00:00Z'
  }
];
const answers: Record<string, unknown> = {
  '/admin/gateway/views/overview': { deployments: ['openai'], next: null, recording },
  '/admin/gateway/views/deployments': { deployments: [{ deployment: openai, credential_state: 'active', cooling_down: false }], next: null, fallback: { rules: [] } },
  '/admin/gateway/views/controls': {
    ...governance,
    currency: 'USD',
    fallback: { rules: [] },
    capture: { mode: 'metadata', payload_fields: [], version: 1 },
    quotas,
    deployments: [{ name: 'openai', models: ['gpt-4o'] }],
    next: null
  },
  '/admin/gateway/views/pricing': {
    catalog: { source: 'genai-prices', state: 'current', revision: 'catalog:abc', refresh_interval_seconds: 3600 },
    enforcement_catalog_revision: 'catalog:abc',
    currency: 'USD',
    models: [],
    next: null,
    history: null
  },
  '/admin/gateway/views/pricing?model=openai%2Fgpt-4o&after=openai%2Fgpt-4': { currency: 'USD', models: [], next: null, history: { versions: [] } },
  '/admin/gateway/views/pricing?model=openai%2Fgpt-4o': { currency: 'USD', models: [], next: null, history: { versions: [] } },
  '/principals/choices': { choices: [], next: null },
  '/principals/choices?after=p-200': { choices: [{ principal_id: 'p-201', label: 'Last runner' }], next: null },
  '/admin/gateway/views/overview?after=d-200': { deployments: ['d-201'], next: null, recording },
  [`/principals/choices?ids=${PRINCIPAL}`]: { choices: [{ principal_id: PRINCIPAL, label: 'Batch runner' }], next: null },
  '/access/counts': { people: { active: 3, suspended: 0 }, services: { active: 1, suspended: 1 }, roles: 2 }
};
/** A browser session answering `answers`, or `overrides` first; it records each REST call. */
function session(calls: string[], overrides: Record<string, unknown> = {}) {
  return {
    tenantKey: 'acme',
    tenantName: 'Acme',
    principalId: PRINCIPAL,
    client: () => ({}),
    api: async (method: string, path: string, body?: unknown) => {
      calls.push(`${method} ${path}${body === undefined ? '' : ` ${JSON.stringify(body)}`}`);
      // A write answers what it stored: a section patch the merged governance, a replacement its body.
      if (method === 'PATCH') return Response.json({ ...governance, ...(body as object) });
      if (method !== 'GET') return Response.json(method === 'PUT' ? body : {}, { status: method === 'POST' ? 201 : 200 });
      const answer = path in overrides ? overrides[path] : answers[path];
      return answer === undefined ? Response.json({ code: 'WYRD_SPEC_404_NOT_FOUND', title: 'Not found', status: 404 }, { status: 404 }) : Response.json(answer);
    }
  };
}
/** One loader's arguments for the URL `url`. */
const args = (url: string) => ({ params: { tenantKey: 'acme' }, request: new Request(url) }) as never;
/**
 * Load the Settings layout and then one Gateway tab as a full render at `now`
 * does, counting every REST call and executor batch they make. An Overview URL
 * without its window redirects to the one the loader resolves, which this
 * follows, as the browser does, after checking that nothing was read for the
 * unresolved URL.
 */
async function visit(search: string, overrides: Record<string, unknown> = {}, now = NOW): Promise<{ data: Record<string, unknown>; calls: string[]; layoutCalls: string[]; reads: Query[]; redirected?: string }> {
  batches.length = 0;
  const calls: string[] = [];
  signedIn.session = session(calls, overrides);
  await layoutLoader(args(PAGE));
  const layoutCalls = calls.splice(0);
  vi.useFakeTimers({ now, toFake: ['Date'] });
  try {
    const loaded = (await loader(args(`${PAGE}${search}`))) as Record<string, unknown>;
    // Overview streams each panel and the model page; a full render waits for every one.
    const data = Object.fromEntries(await Promise.all(Object.entries(loaded).map(async ([key, value]) => [key, await value])));
    return { data, calls, layoutCalls, reads: batches.flat() as Query[] };
  } catch (cause) {
    if (!(cause instanceof Response) || cause.status !== 303) throw cause;
    expect([calls, batches]).toEqual([[], []]);
    const target = new URL(cause.headers.get('location')!, PAGE);
    return { ...(await visit(target.search, overrides, now)), redirected: target.search };
  } finally {
    vi.useRealTimers();
  }
}
/** Load only the Overview's model table at `search`, as a table page link does: the Gateway page's loader does not rerun. */
async function pageOnly(search: string) {
  batches.length = 0;
  const calls: string[] = [];
  signedIn.session = session(calls);
  const { models } = await modelsLoader(args(`${PAGE}/models${search}`));
  return { models: models.value!, calls, reads: batches.flat() as Query[] };
}
/** Model-table summary rows for `deployment-000…` models, as the summary read answers them. */
const summaryRows = (count: number, first = 0) =>
  result(
    ['deployment', 'model', 'requests', 'failed', 'refused', 'unpriced', 'p95_seconds'],
    Array.from({ length: count }, (_, i) => [`d-${String(first + i).padStart(3, '0')}`, 'm', 3, 1, 1, 1, 0.25])
  );
const isSummary = (read: Query) => read.sql.includes('AS p95_seconds FROM');
const isTokens = (read: Query) => read.sql.startsWith('WITH amounts');
const isModelCosts = (read: Query) => read.sql.includes('GROUP BY 1, 2, 3');

test('each Gateway tab reads one administration view; Overview reads seven flat statements and pages its table in three', async () => {
  answer = (read) => (isSummary(read) ? summaryRows(MODEL_PAGE + 1) : undefined) as never;
  const overview = await visit('?range=24h&deployment=openai');
  const window = windowOf('24h', NOW);
  // The layout resolves one window and freezes it in the URL; every read, the page's included, binds that window.
  expect(overview.redirected).toBe(`?range=24h&deployment=openai&at=${NOW}`);
  expect(overview.calls).toEqual(['GET /admin/gateway/views/overview']);
  // Four range panels, the table page, then one token batch and one cost batch for its shown models: each its own read.
  expect(batches.map((batch) => batch.length)).toEqual([1, 1, 1, 1, 1, 1, 1]);
  const [from, to] = [new Date(window.from).toISOString(), new Date(window.to).toISOString()];
  for (const read of overview.reads) {
    expect(read.max_bytes).toBe(4 * 1024 * 1024);
    expect(read.sql.match(/FROM bifrost\.gateway\.calls/g)).toHaveLength(1);
    expect(read.sql).not.toMatch(/GROUPING|array_prepend|percentile_cont\(0/);
    // The deployment filter is bound, never interpolated.
    expect(read.sql).not.toContain("'openai'");
    expect(read.params?.slice(0, 2)).toEqual([from, to]);
  }
  const [tiles, costs, outcomes, latency, summary, tokens, modelCosts] = overview.reads;
  expect(tiles).toMatchObject({ params: [from, to, 'openai'], max_rows: 1 });
  expect(tiles.sql).toContain('requested_deployment = $3');
  expect(costs).toMatchObject({ params: [from, to, 'openai'], max_rows: 5_000 });
  for (const chart of [outcomes, latency]) {
    expect(chart).toMatchObject({ params: [from, to, '1 hour', 'openai'], max_rows: 24 });
    expect(chart.sql).toContain('date_bin($3::interval, started_at, $1::timestamptz)');
    expect(chart.sql).toContain('requested_deployment = $4');
  }
  expect(latency.sql).toContain('approx_percentile_cont(');
  expect(summary).toMatchObject({ params: [from, to, 'openai'], max_rows: MODEL_PAGE + 1 });
  expect(summary.sql).toContain(`ORDER BY deployment, model LIMIT ${MODEL_PAGE + 1}`);
  // Only the token batch expands usage; both batches bind exactly the 50 shown models.
  expect(overview.reads.filter((read) => read.sql.includes('unnest('))).toEqual([tokens]);
  for (const batch of [tokens, modelCosts]) expect(batch.params).toHaveLength(2 + 2 * MODEL_PAGE);
  expect(modelCosts.max_rows).toBe(5_000);
  const page = overview.data.models as Read<ModelPage>;
  expect(page.value).toMatchObject({ next: ['d-049', 'm'], previous: null });
  expect(page.value!.rows).toHaveLength(MODEL_PAGE);

  // Without a deployment every read covers every deployment.
  const all = await visit('?range=24h');
  expect(all.reads.slice(0, 5).some((read) => read.sql.includes('requested_deployment = $'))).toBe(false);

  // The next page reruns only the table, over the frozen window whatever this clock says, then the two batches.
  const frozen = `?range=24h&at=${NOW}`;
  answer = (read) => (isSummary(read) ? summaryRows(2, 50) : undefined) as never;
  const next = await pageOnly(`${frozen}&deployment=openai&after=${encodeURIComponent(JSON.stringify(['d-049', 'm']))}`);
  expect(next.calls).toEqual([]);
  expect(next.reads).toHaveLength(3);
  expect(next.reads[0].params).toEqual([from, to, 'openai', 'd-049', 'm']);
  expect(next.reads[0].sql).toContain("(requested_deployment > $4 OR (requested_deployment = $4 AND requested_model['model'] > $5))");
  expect(next.models).toMatchObject({ next: null, previous: ['d-050', 'm'] });
  // A page before a model reads backward and shows its rows in order; the first page has no previous page.
  answer = (read) => (isSummary(read) ? result(['deployment', 'model'], summaryRows(MODEL_PAGE).rows.toReversed() as unknown[][]) : undefined) as never;
  const back = await pageOnly(`${frozen}&before=${encodeURIComponent(JSON.stringify(['d-050', 'm']))}`);
  expect(back.reads[0].sql).toContain('ORDER BY deployment DESC, model DESC');
  expect(back.models.rows.map((row) => row.deployment).slice(0, 2)).toEqual(['d-000', 'd-001']);
  expect(back.models).toMatchObject({ previous: null, next: ['d-049', 'm'] });
  // An empty page reads no batch, and a failed token batch leaves the page with tokens unknown, never zero.
  answer = () => undefined;
  expect((await pageOnly(frozen)).reads).toHaveLength(1);
  answer = (read) => (isSummary(read) ? summaryRows(1) : isTokens(read) ? { code: 'WYRD_SERVER_503_SERVICE_UNAVAILABLE', title: 'Unavailable', status: 503 } : isModelCosts(read) ? result(['deployment', 'model', 'currency', 'amount'], [['d-000', 'm', 'USD', '0.25'], ['d-000', 'm', 'EUR', '0.10']]) : undefined) as never;
  const partial = await pageOnly(frozen);
  expect(partial.models).toMatchObject({ rows: [{ deployment: 'd-000', requests: 3, p95: 0.25, tokens: null, costs: [{ currency: 'USD', amount: '0.25' }, { currency: 'EUR', amount: '0.10' }] }], tokens: { status: 503 } });
  answer = () => undefined;

  const deployments = await visit('?tab=deployments&after=gemini');
  // A tab holds the Settings layout's read, so the tab's own answer names the viewer it was read as.
  expect(deployments.data.viewer).toBe(PRINCIPAL);
  expect(deployments.calls).toEqual(['GET /admin/gateway/views/deployments?after=gemini']);
  expect(deployments.reads).toHaveLength(0);

  const pricing = await visit(`?tab=pricing&model=${encodeURIComponent('openai/gpt-4o')}&before=2026-11-01T00%3A00%3A00Z`);
  expect(pricing.calls).toEqual([`GET /admin/gateway/views/pricing?model=${encodeURIComponent('openai/gpt-4o')}&before=2026-11-01T00%3A00%3A00Z`]);
  expect(pricing.reads).toHaveLength(0);

  // Controls: its view, one page of principal choices and one bounded count of this month's unpriced calls.
  const controls = await visit('?tab=controls');
  expect(controls.calls.toSorted()).toEqual(['GET /admin/gateway/views/controls', 'GET /principals/choices']);
  expect(controls.reads).toHaveLength(1);
  expect(controls.reads[0]).toMatchObject({ op: 'bifrost.query', params: ['2026-11-01T00:00:00.000Z', new Date(NOW).toISOString()], max_rows: 1 });
});

test('a Settings render reads its shell counts once and lists no Roles; Controls pages its Roles itself', async () => {
  const { data, calls, layoutCalls } = await visit('?tab=controls');
  expect(layoutCalls).toEqual(['GET /access/counts']);
  expect(calls.filter((call) => call.startsWith('GET /access/'))).toEqual([]);
  expect(data).not.toHaveProperty('roles');
});

test('a stored subject beyond the first page of choices is named in one batch', async () => {
  const controls = answers['/admin/gateway/views/controls'] as Record<string, unknown>;
  const stored = { principal: { principal_id: PRINCIPAL } };
  const { data, calls } = await visit('?tab=controls', {
    '/admin/gateway/views/controls': { ...controls, limits: [{ ...governance.limits[0], subject: stored }], budgets: [{ ...governance.budgets[0], subject: stored }] }
  });
  expect(calls).toEqual(['GET /admin/gateway/views/controls', 'GET /principals/choices', `GET /principals/choices?ids=${PRINCIPAL}`]);
  expect(data.principals).toEqual([{ id: PRINCIPAL, label: 'Batch runner' }]);
});

test('Overview keeps currencies apart and answers each failed read as its own problem', async () => {
  answer = (read) =>
    (read.sql.startsWith('SELECT currency')
      ? result(['currency', 'amount'], [['EUR', '0.10'], ['USD', '0.25']])
      : read.sql.includes('AS p50_seconds')
        ? { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Denied', status: 403 }
        : undefined) as never;
  const { data } = await visit('?range=24h');
  answer = () => undefined;
  expect(data.costs).toMatchObject({ value: [{ currency: 'EUR', amount: '0.10' }, { currency: 'USD', amount: '0.25' }], problem: null });
  // One refused chart is its own problem; the other chart, the tiles and the table still answer.
  expect(data.latency).toMatchObject({ value: null, problem: { status: 403 } });
  for (const panel of [data.tiles, data.outcomes, data.models]) expect(panel).toMatchObject({ problem: null });
});

test('an Overview URL without its window resolves one new window for every panel and starts the table over', async () => {
  // Two hours after the shown window was frozen, a range link names no window and carries the old model cursor.
  const later = NOW + 2 * 3_600_000;
  const now = windowOf('24h', later);
  answer = (read) => (isSummary(read) ? summaryRows(2, 50) : undefined) as never;
  const refreshed = await visit(`?range=24h&after=${encodeURIComponent(JSON.stringify(['d-049', 'm']))}`, {}, later);
  answer = () => undefined;
  expect(refreshed.redirected).toBe(`?range=24h&at=${later}`);
  expect(refreshed.reads).toHaveLength(7);
  for (const read of refreshed.reads) expect(read.params?.slice(0, 2)).toEqual([new Date(now.from).toISOString(), new Date(now.to).toISOString()]);
  // The table starts over: no seek past the old page's last model.
  expect(refreshed.reads.find(isSummary)?.sql).not.toContain('requested_deployment > $');
});

/** Run the Gateway form `intent` names with `fields`, returning its answer and the REST calls it made. */
async function submit(intent: string, fields: Record<string, string>, overrides: Record<string, unknown> = {}) {
  const calls: string[] = [];
  signedIn.session = session(calls, overrides);
  const form = new FormData();
  form.set('intent', intent);
  for (const [key, value] of Object.entries(fields)) form.set(key, value);
  const result = await action({ params: { tenantKey: 'acme' }, request: new Request(PAGE, { method: 'POST', headers: { origin: new URL(PAGE).origin }, body: form }) } as never);
  return { result, calls };
}

test('each save is one section or model mutation, never a read of the stored policy first, and answers what the card shows in place', async () => {
  const draft = draftOf(governance as never, { rules: [] }, { mode: 'disabled', payload_fields: [], version: 1 });
  const limits = await submit('limits', { limits: JSON.stringify([{ ...draft.limits[0], rpm: '10', concurrent: '' }]) });
  // The card takes back exactly its own sections, as the server stored them, so the page is not reloaded.
  expect(limits.result).toEqual({ section: 'limits', at: expect.any(Number), stored: { limits: [{ ...draft.limits[0], rpm: '10', concurrent: '' }] } });
  expect(limits.calls).toEqual([
    `PATCH /admin/gateway/governance-policy ${JSON.stringify({ limits: [{ subject: 'tenant', target: 'all', requests_per_minute: 10, tokens_per_minute: null, concurrent_calls: null }] })}`
  ]);

  // A budget save also answers enforcement's facts for the saved budgets, from one bounded Controls read.
  const raised = [{ ...quotas[0], limit: '1800', remaining: '1787.5' }];
  const budgets = await submit(
    'budgets',
    { budgets: JSON.stringify(draft.budgets), unknown: JSON.stringify(draft.unknown), currency: 'USD' },
    { '/admin/gateway/views/controls?limit=1': { ...(answers['/admin/gateway/views/controls'] as object), quotas: raised } }
  );
  expect(budgets.calls).toEqual([`PATCH /admin/gateway/governance-policy ${JSON.stringify({ budgets: governance.budgets, unknown_cost: 'allow_unpriced' })}`, 'GET /admin/gateway/views/controls?limit=1']);
  expect(budgets.result).toMatchObject({ section: 'budgets', quotas: raised });
  // When the facts cannot be read they are unknown, never the replaced configuration's.
  const unread = await submit('budgets', { budgets: JSON.stringify(draft.budgets), unknown: JSON.stringify(draft.unknown), currency: 'USD' });
  expect(unread.result).toMatchObject({ section: 'budgets', quotas: null });

  const fallback = await submit('fallback', { fallback: JSON.stringify([{ id: 'f1', scope: 'global', candidates: ['openai/gpt-4o'] }]) });
  expect(fallback.result).toEqual({ section: 'fallback', at: expect.any(Number), stored: { fallback: [{ id: 'f1', scope: 'global', candidates: ['openai/gpt-4o'] }] } });
  const cleared = await submit('fallback', { fallback: '[]' });
  expect(cleared.calls).toEqual(['DELETE /admin/gateway/fallback-policy']);
  expect(cleared.result).toMatchObject({ stored: { fallback: [] } });

  // A price save re-reads only the saved model's Pricing view, on the page of models it was made from.
  const price = await submit('price', { model: 'openai/gpt-4o', from: '2026-12-01', input: '2.5', output: '', cached: '', currency: 'USD', after: 'openai/gpt-4' });
  expect(price.result).toMatchObject({ section: 'pricing', model: 'openai/gpt-4o', view: { history: { versions: [] } } });
  expect(price.calls).toEqual([
    `POST /admin/gateway/model-prices ${JSON.stringify({ model: { deployment: 'openai', model: 'gpt-4o' }, currency: 'USD', effective_at: '2026-12-01T00:00:00Z', rates: [{ dimension: 'input_tokens', unit: '1m_tokens', price: '2.5' }] })}`,
    'GET /admin/gateway/views/pricing?model=openai%2Fgpt-4o&after=openai%2Fgpt-4'
  ]);

  const retire = await submit('unprice', { model: 'openai/gpt-4o' });
  expect(retire.calls).toEqual([`POST /admin/gateway/model-prices/retire ${JSON.stringify({ model: { deployment: 'openai', model: 'gpt-4o' } })}`, 'GET /admin/gateway/views/pricing?model=openai%2Fgpt-4o']);
});

test('a select pages past its first 200 choices one bounded owner read per More, and never on load', async () => {
  const controls = answers['/admin/gateway/views/controls'] as Record<string, unknown>;
  const loaded = await visit('?tab=controls', {
    '/admin/gateway/views/controls': { ...controls, next: 'openai' },
    '/principals/choices': { choices: [{ principal_id: 'p-200', label: 'Runner 200' }], next: 'p-200' }
  });
  expect(loaded.calls.toSorted()).toEqual(['GET /admin/gateway/views/controls', 'GET /principals/choices']);
  expect(loaded.data).toMatchObject({ next: 'openai', principalsNext: 'p-200' });
  const overview = await visit('', { '/admin/gateway/views/overview': { deployments: ['d-200'], next: 'd-200', recording } });
  expect(overview.calls).toEqual(['GET /admin/gateway/views/overview']);
  expect(overview.data).toMatchObject({ view: { deployments: ['d-200'], next: 'd-200', recording } });

  const principals = await submit('more', { list: 'principals', after: 'p-200' });
  expect(principals.calls).toEqual(['GET /principals/choices?after=p-200']);
  expect(principals.result).toEqual({ more: { list: 'principals', items: [{ id: 'p-201', label: 'Last runner' }], next: null } });
  const deployments = await submit('more', { list: 'overview', after: 'd-200' });
  expect(deployments.calls).toEqual(['GET /admin/gateway/views/overview?after=d-200']);
  expect(deployments.result).toEqual({ more: { list: 'overview', items: ['d-201'], next: null } });
  const targets = await submit('more', { list: 'controls', after: 'openai' }, { '/admin/gateway/views/controls?after=openai': { ...controls, deployments: [{ name: 'zeta', models: ['m'] }], next: null } });
  expect(targets.calls).toEqual(['GET /admin/gateway/views/controls?after=openai']);
  expect(targets.result).toEqual({ more: { list: 'controls', items: [{ name: 'zeta', models: ['m'] }], next: null } });
  const refused = await submit('more', { list: 'everything', after: 'x' });
  expect(refused.calls).toEqual([]);
  expect(refused.result).toMatchObject({ init: { status: 400 } });
});

test('paging Overview models reruns no shell, Settings or Gateway loader; the table reads its own page', () => {
  const at = (search: string) => new URL(`https://wyrd.example/t/acme/settings/gateway?tab=overview&range=24h&at=1${search}`);
  const paging = {
    currentUrl: at(''),
    nextUrl: at('&after=m_200'),
    currentParams: { tenantKey: 'acme' },
    nextParams: { tenantKey: 'acme' },
    defaultShouldRevalidate: true,
  } as never;
  expect([shellRevalidates(paging), settingsRevalidates(paging), gatewayRevalidates(paging)]).toEqual([false, false, false]);
});
