import { fireEvent, render } from '@testing-library/svelte';
import { expect, test, vi } from 'vitest';
import type { Executor, WireRequest } from 'wyrd-ai-ui/loaders';
import { draftOf, shapeOverview, windowOf } from './gateway';
import { actions, load } from '../routes/t/[tenantKey]/settings/(admin)/gateway/+page.server';
import { load as layoutLoad } from '../routes/t/[tenantKey]/settings/(admin)/+layout.server';
import OverviewTab from '../routes/t/[tenantKey]/settings/(admin)/gateway/Overview.svelte';
import ControlsTab from '../routes/t/[tenantKey]/settings/(admin)/gateway/Controls.svelte';
import DeploymentsTab from '../routes/t/[tenantKey]/settings/(admin)/gateway/Deployments.svelte';

/** Every Bifrost read the Gateway pages issue, per executor batch. */
const batches: WireRequest[][] = [];
const empty = { columns: [], rows: [], terminal: { outcome: 'success', row_count: 0, warnings: [] } };
const executor: Executor = {
  run: async (requests) => {
    batches.push([...requests]);
    // A count answers one row, as Bifrost does; the grouped scan answers none.
    return requests.map((request) => ({ ok: true, value: request.op === 'bifrost.query' && request.sql.startsWith('SELECT count(*)') ? { ...empty, columns: [{ name: 'unpriced' }], rows: [[0]] } : empty })) as never;
  }
};
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => executor }));
/** The page URL Deployments reads its open row from. */
const here = vi.hoisted(() => ({ url: new URL('http://ui.test/') }));
vi.mock('$app/state', () => ({ page: here }));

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
  '/principals?kind=user&limit=1': { principals: [], next: null, counts: { active: 3, suspended: 0 } },
  '/principals?kind=service&limit=1': { principals: [], next: null, counts: { active: 1, suspended: 1 } },
  '/access/roles': { roles: [{ name: 'admin' }, { name: 'analyst' }] }
};
/** A browser session answering `answers`, or `overrides` first; it records each REST call. */
function session(calls: string[], overrides: Record<string, unknown> = {}) {
  return {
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
/**
 * Load the Settings layout and then one Gateway tab as SvelteKit does on a full
 * render, counting every REST call and executor batch both make.
 */
async function visit(search: string, overrides: Record<string, unknown> = {}) {
  batches.length = 0;
  const calls: string[] = [];
  const url = new URL(`http://ui.test/t/acme/settings/gateway${search}`);
  const browserSession = session(calls, overrides);
  vi.useFakeTimers({ now: NOW, toFake: ['Date'] });
  const layout = await layoutLoad({ locals: { browserSession } } as never);
  const layoutCalls = calls.splice(0);
  const data = await load({ locals: { browserSession }, url, request: new Request(url), parent: async () => layout } as never);
  vi.useRealTimers();
  return { data: data as Record<string, unknown>, calls, layoutCalls, reads: batches.flat() };
}

test('each Gateway tab reads one administration view, and Overview one scan of its calls', async () => {
  const overview = await visit('?range=24h&deployment=openai');
  expect(overview.calls).toEqual(['GET /admin/gateway/views/overview']);
  // One executor batch of one query: the calls are scanned once, for every figure.
  expect(batches).toHaveLength(1);
  expect(overview.reads).toHaveLength(1);
  const [read] = overview.reads;
  if (read.op !== 'bifrost.query') throw new Error('not a query');
  const window = windowOf('24h', NOW);
  expect(read.sql.match(/FROM bifrost\.gateway\.calls/g)).toHaveLength(1);
  expect(read.sql).toContain('FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND requested_deployment = $3');
  // The deployment filter is bound, never interpolated.
  expect(read.sql).not.toContain("'openai'");
  expect(read.params).toEqual([new Date(window.from).toISOString(), new Date(window.to).toISOString(), 'openai', '1 hour']);
  expect(read.max_rows).toBeLessThanOrEqual(5_000);
  expect(read.sql).toContain('GROUP BY GROUPING SETS ((at), (deployment, model), (deployment, model, currency), (currency), ())');
  // One marker row per call feeds counts, costs and exact percentiles; usage rows feed only token sums.
  expect(read.sql).toContain('unnest(array_prepend(NULL, usage)) AS u');
  expect(read.sql).toContain('count(*) FILTER (WHERE u IS NULL) AS requests');
  expect(read.sql).toContain('percentile_cont(0.5) WITHIN GROUP (ORDER BY CASE WHEN u IS NULL THEN latency_s END) AS p50');
  expect(read.sql).toContain("FILTER (WHERE u['unit'] = 'tokens' AND u['dimension'] = 'input_tokens') AS VARCHAR) AS input_tokens");
  expect(read.sql).not.toMatch(/approx_/);
  // Without a deployment the scan reads every deployment's calls.
  const all = await visit('?range=24h');
  expect(all.reads[0].op === 'bifrost.query' && all.reads[0].sql).not.toContain('requested_deployment = $3');

  const deployments = await visit('?tab=deployments&after=gemini');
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

test('Controls takes Role names from the Settings layout, so one render lists Roles once', async () => {
  const { data, calls, layoutCalls } = await visit('?tab=controls');
  expect([...layoutCalls, ...calls].filter((call) => call === 'GET /access/roles')).toHaveLength(1);
  expect(data.roles).toEqual(['admin', 'analyst']);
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

test('Overview totals come from SQL rows, keep currencies apart, and leave empty buckets as gaps', () => {
  const window = windowOf('24h', NOW);
  const columns = ['g_at', 'g_model', 'g_currency', 'at', 'deployment', 'model', 'currency', 'requests', 'failed', 'refused', 'unpriced', 'cost', 'input_tokens', 'output_tokens', 'cache_read_input_tokens', 'p50', 'p95'].map((name) => ({ name }));
  const at = new Date(window.from + 3_600_000).toISOString().replace('Z', '');
  const calls = {
    ...empty,
    columns,
    rows: [
      [0, 1, 1, at, null, null, null, 5, 1, 1, 0, null, '400', null, null, 0.5, 2.5],
      [1, 0, 1, null, 'openai', 'gpt-4o', null, 5, 1, 1, 2, null, '400', null, null, 0.5, 2.5],
      [1, 0, 0, null, 'openai', 'gpt-4o', 'USD', 3, 0, 0, 0, '0.25', '300', null, null, 0.5, 2],
      [1, 0, 0, null, 'openai', 'gpt-4o', 'EUR', 1, 0, 0, 0, '0.10', '100', null, null, 0.5, 2],
      [1, 1, 0, null, null, null, 'USD', 3, 0, 0, 0, '0.25', '300', null, null, null, null],
      [1, 1, 0, null, null, null, 'EUR', 1, 0, 0, 0, '0.10', '100', null, null, null, null],
      [1, 1, 1, null, null, null, null, 5, 1, 1, 2, null, '400', null, null, 0.5, 2.5]
    ]
  };
  const overview = shapeOverview('24h', window, calls as never);
  expect(overview.totals).toEqual({ requests: 5, failed: 1, refused: 1, unpriced: 2 });
  expect(overview.costs).toEqual([
    { currency: 'USD', amount: '0.25' },
    { currency: 'EUR', amount: '0.10' }
  ]);
  expect(overview.models).toMatchObject([{ deployment: 'openai', model: 'gpt-4o', requests: 5, p95: 2.5, tokens: { input_tokens: 400 }, costs: [{ currency: 'USD' }, { currency: 'EUR' }] }]);
  expect(overview.timeline.x).toHaveLength(24);
  expect(overview.timeline.succeeded.slice(0, 3)).toEqual([null, 3, null]);

  const page = render(OverviewTab, { data: { tab: 'overview', now: NOW, range: '24h', deployment: null, deployments: [], problem: null, recording, overview, overviewProblem: null }, here: () => '?', to: () => '/' } as never);
  expect(page.getByTestId('gateway-stats')).toHaveTextContent('Known cost, USD');
  expect(page.getByTestId('gateway-stats')).toHaveTextContent('Known cost, EUR');
  expect(page.getByTestId('unpriced')).toHaveTextContent('2Unpriced calls · cost unknown');
  page.unmount();

  // A refused read is its problem, never zero.
  const refused = render(OverviewTab, {
    data: { tab: 'overview', now: NOW, range: '24h', deployment: null, deployments: [], problem: null, recording, overview: null, overviewProblem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Denied', status: 403 } },
    here: () => '?',
    to: () => '/'
  } as never);
  expect(refused.getByTestId('overview-problem')).toHaveTextContent("You can't read Gateway calls");
  expect(refused.queryByTestId('gateway-stats')).toBeNull();
});

test('Overview shows this server recording health from its view, and the view refusal instead of any figure', async () => {
  const { data } = await visit('');
  const page = render(OverviewTab, { data, here: () => '?', to: () => '/' } as never);
  const recording = page.getByTestId('recording');
  expect(recording).toHaveTextContent('This server only');
  expect(page.getByTestId('recording-staged')).toHaveTextContent('41 · last 24 Nov 2026, 13:28 UTC');
  expect(page.getByTestId('recording-dropped')).toHaveTextContent('2 · last 24 Nov 2026, 13:20 UTC · reason shed');
  page.unmount();

  const quiet = render(OverviewTab, { data: { ...data, recording: { staged: 0, dropped: 0 } }, here: () => '?', to: () => '/' } as never);
  expect(quiet.getByTestId('recording-staged')).toHaveTextContent('0 · last never on this server');
  expect(quiet.getByTestId('recording-dropped')).toHaveTextContent('0 · last never on this server');
  expect(quiet.getByTestId('recording-dropped')).not.toHaveTextContent('reason');
  quiet.unmount();

  const failed = render(OverviewTab, {
    data: { ...data, deployments: null, recording: null, problem: { code: 'WYRD_SERVER_503_SERVICE_UNAVAILABLE', title: 'Unavailable', status: 503 } },
    here: () => '?',
    to: () => '/'
  } as never);
  expect(failed.container).toHaveTextContent('This section is unavailable');
  expect(failed.queryByTestId('recording-staged')).toBeNull();
  failed.unmount();
});

test('Deployments refuse on a missing or revoked credential and describe cooldown as this server', async () => {
  const { data } = await visit('?tab=deployments');
  const view = (data.view as { value: { deployments: Record<string, unknown>[] } }).value;
  const withRow = (row: Record<string, unknown>) => ({ ...data, view: { value: { ...view, deployments: [{ ...view.deployments[0], ...row }] }, problem: null } });
  const pill = (d: Record<string, unknown>) => {
    const page = render(DeploymentsTab, { data: d, here: () => '?', to: () => '/' } as never);
    const text = page.getByRole('row', { name: /openai/ }).textContent;
    page.unmount();
    return text;
  };
  expect(pill(data)).toContain('Admitting calls');
  expect(pill(withRow({ credential_state: null }))).toContain('Refusing calls');
  expect(pill(withRow({ credential_state: 'revoked' }))).toContain('Refusing calls');

  const cooling = withRow({ cooling_down: true });
  expect(pill(cooling)).toContain('Cooling down');
  here.url = new URL('http://ui.test/?d=openai');
  const detail = render(DeploymentsTab, { data: cooling, here: () => '?', to: () => '/' } as never);
  const note = detail.getByTestId('deployment-state');
  expect(note).toHaveTextContent('Cooling down. Its provider failed recently. Until the cooldown ends this server tries its other candidates first and calls it only when none answers');
  expect(note).not.toHaveTextContent('active key');
  detail.unmount();
  here.url = new URL('http://ui.test/');
});

/** Run one form action with `fields`, returning its result and the REST calls it made. */
async function submit(name: keyof typeof actions, fields: Record<string, string>, overrides: Record<string, unknown> = {}) {
  const calls: string[] = [];
  const form = new FormData();
  for (const [key, value] of Object.entries(fields)) form.set(key, value);
  const result = await actions[name]({ request: new Request('http://ui.test', { method: 'POST', body: form }), locals: { browserSession: session(calls, overrides) }, setHeaders: () => {} } as never);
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
  expect(overview.data).toMatchObject({ deployments: ['d-200'], next: 'd-200' });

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
  expect(refused.result).toMatchObject({ status: 400 });
});

test('Budgets show the stored budget enforcement facts, unchanged by unsaved edits, and this month unpriced count', async () => {
  const { data } = await visit('?tab=controls');
  const page = render(ControlsTab, { data, form: null, to: () => '/' } as never);
  const facts = 'Limit $900.00, $887.50 left · resets 1 Dec 2026, 00:00 UTC, then refused with WYRD_GATEWAY_429_BUDGET_EXCEEDED · approximate across servers, refreshed 13:29 UTC';
  expect(page.getByTestId('spent')).toHaveTextContent(/^\$12\.50$/);
  expect(page.getByTestId('budget-enforcement')).toHaveTextContent(facts);
  await fireEvent.input(page.getByLabelText('Amount in USD'), { target: { value: '50' } });
  expect(page.getByTestId('status-budgets')).toHaveTextContent('Unsaved changes.');
  expect(page.getByTestId('spent')).toHaveTextContent(/^\$12\.50$/);
  expect(page.getByTestId('budget-enforcement')).toHaveTextContent(facts);
  expect(page.getByTestId('unpriced-month')).toHaveTextContent('0 calls this month had no usable price.');
  expect(page.getByTestId('status-limits')).toHaveTextContent('No changes.');
  page.unmount();

  // Unknown enforcement facts stay unknown, never zero.
  const unknown = render(ControlsTab, { data: { ...data, quotas: [{ ...quotas[0], consumed: null, remaining: null, resets_at: null, refreshed_at: null }] }, form: null, to: () => '/' } as never);
  expect(unknown.getByTestId('spent')).toHaveTextContent(/^Unknown$/);
  expect(unknown.getByTestId('budget-enforcement')).toHaveTextContent('Limit $900.00, unknown left · reset unknown, then refused with WYRD_GATEWAY_429_BUDGET_EXCEEDED · approximate across servers, never refreshed');
  unknown.unmount();
  // A report-only budget never refuses.
  const reported = render(ControlsTab, { data: { ...data, quotas: [{ ...quotas[0], refusal_code: null }] }, form: null, to: () => '/' } as never);
  expect(reported.getByTestId('budget-enforcement')).toHaveTextContent('then reported, not refused');
  reported.unmount();
  const unread = render(ControlsTab, { data: { ...data, quotas: null }, form: null, to: () => '/' } as never);
  expect(unread.getByTestId('spent')).toHaveTextContent(/^Unknown$/);
  expect(unread.getByTestId('budget-enforcement')).toHaveTextContent(/^Enforcement status could not be read\.$/);
  unread.unmount();
});
