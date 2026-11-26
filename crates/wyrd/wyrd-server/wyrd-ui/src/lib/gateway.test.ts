import { fireEvent, render } from '@testing-library/svelte';
import { expect, test, vi } from 'vitest';
import type { Executor, WireRequest } from 'wyrd-ai-ui/loaders';
import { draftOf, shapeOverview, windowOf, withLimits } from './gateway';
import { actions, load } from '../routes/t/[tenantKey]/settings/(admin)/gateway/+page.server';
import OverviewTab from '../routes/t/[tenantKey]/settings/(admin)/gateway/Overview.svelte';
import ControlsTab from '../routes/t/[tenantKey]/settings/(admin)/gateway/Controls.svelte';
import DeploymentsTab from '../routes/t/[tenantKey]/settings/(admin)/gateway/Deployments.svelte';

/** Every Bifrost read the Gateway pages issue, per executor batch. */
const batches: WireRequest[][] = [];
const empty = { columns: [], rows: [], terminal: { outcome: 'success', row_count: 0, warnings: [] } };
const executor: Executor = {
  run: async (requests) => {
    batches.push([...requests]);
    // A count answers one row, as Bifrost does; the grouped scans answer none.
    return requests.map((request) => ({ ok: true, value: request.op === 'bifrost.query' && request.sql.startsWith('SELECT count(*)') ? { ...empty, columns: [{ name: 'unpriced' }], rows: [[0]] } : empty })) as never;
  }
};
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => executor }));
/** The page URL Deployments reads its open row from. */
const here = vi.hoisted(() => ({ url: new URL('http://ui.test/') }));
vi.mock('$app/state', () => ({ page: here }));

const NOW = Date.UTC(2026, 10, 24, 13, 30);
const governance = {
  limits: [{ subject: 'tenant', target: 'all', requests_per_minute: 1200, tokens_per_minute: null, concurrent_calls: 64 }],
  budgets: [{ subject: 'tenant', period: 'calendar_month_utc', amount: '900', currency: 'USD' }],
  pricing: [],
  unknown_cost: 'allow_unpriced',
  catalog_revision: 'catalog:abc'
};
const answers: Record<string, unknown> = {
  '/admin/gateway/provider-deployments': [{ name: 'openai', adapter: 'openai', auth: { bearer: { credential: 'openai-key' } }, models: ['gpt-4o'], access: 'open' }],
  '/admin/gateway/provider-credentials': [{ name: 'openai-key', provider: 'openai', source: 'managed_secret', state: 'active' }],
  '/admin/gateway/governance-policy': governance,
  '/admin/gateway/fallback-policy': { rules: [] },
  '/admin/gateway/capture-policy': { mode: 'metadata', payload_fields: [], version: 1 },
  '/admin/gateway/status': {
    catalog: { source: 'genai-prices', state: 'current', revision: 'catalog:abc', refresh_interval_seconds: 3600 },
    prices: [],
    quotas: [
      {
        scope: { budget: { subject: 'tenant', period: 'calendar_month_utc' } },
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
    ],
    deployments: [],
    recording: { staged: 41, dropped: 2, last_staged_at: '2026-11-24T13:28:00Z', last_dropped_at: '2026-11-24T13:20:00Z', last_drop_reason: 'shed' }
  },
  '/principals?limit=200': { principals: [], counts: { active: 0, suspended: 0 } },
  '/access/roles': { roles: [] }
};
/** A browser session answering `answers`; it records each REST call. */
function session(calls: string[]) {
  return {
    client: () => ({}),
    api: async (method: string, path: string, body?: unknown) => {
      calls.push(`${method} ${path}${body === undefined ? '' : ` ${JSON.stringify(body)}`}`);
      return method === 'GET' ? Response.json(answers[path]) : new Response(null, { status: 204 });
    }
  };
}
async function visit(search: string) {
  batches.length = 0;
  const calls: string[] = [];
  const url = new URL(`http://ui.test/t/acme/settings/gateway${search}`);
  vi.useFakeTimers({ now: NOW, toFake: ['Date'] });
  const data = await load({ locals: { browserSession: session(calls) }, url, request: new Request(url) } as never);
  vi.useRealTimers();
  return { data: data as Record<string, unknown>, calls, reads: batches.flat() };
}

test('each Gateway tab issues its Bifrost reads in one batch, every one bound to a started_at range', async () => {
  const overview = await visit('?range=24h&deployment=openai');
  // Overview: one concurrent batch of two grouped scans, never one per deployment or model.
  expect(batches).toHaveLength(1);
  expect(overview.reads).toHaveLength(2);
  const window = windowOf('24h', NOW);
  for (const read of overview.reads) {
    if (read.op !== 'bifrost.query') throw new Error('not a query');
    expect(read.sql).toContain('FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz');
    // The deployment filter is bound, never interpolated.
    expect(read.sql).toContain("requested_model['deployment'] = $3");
    expect(read.sql).not.toContain("'openai'");
    expect(read.params?.slice(0, 3)).toEqual([new Date(window.from).toISOString(), new Date(window.to).toISOString(), 'openai']);
    expect(read.max_rows).toBeLessThanOrEqual(5_000);
  }
  expect(overview.reads[0].op === 'bifrost.query' && overview.reads[0].sql).toContain('GROUP BY GROUPING SETS ((at), (deployment, model), (deployment, model, currency), (currency), ())');
  // Latency percentiles are exact over the scoped call rows, never estimated.
  const grouped = overview.reads[0].op === 'bifrost.query' ? overview.reads[0].sql : '';
  expect(grouped).toContain('percentile_cont(0.5) WITHIN GROUP (ORDER BY latency_s) AS p50');
  expect(grouped).toContain('percentile_cont(0.95) WITHIN GROUP (ORDER BY latency_s) AS p95');
  expect(grouped).not.toMatch(/approx_/);
  // Recording health is one status read beside the list, never another Bifrost read.
  expect(overview.calls.toSorted()).toEqual(['GET /admin/gateway/provider-deployments', 'GET /admin/gateway/status']);

  // Controls: one bounded count of this month's unpriced calls.
  const controls = await visit('?tab=controls');
  expect(controls.reads).toHaveLength(1);
  expect(controls.reads[0]).toMatchObject({ op: 'bifrost.query', params: ['2026-11-01T00:00:00.000Z', new Date(NOW).toISOString()], max_rows: 1 });
  expect(controls.calls).toHaveLength(7);

  // Deployments and Pricing read no calls.
  expect((await visit('?tab=deployments')).reads).toHaveLength(0);
  expect((await visit('?tab=pricing')).reads).toHaveLength(0);
});

test('Overview totals come from SQL rows, keep currencies apart, and leave empty buckets as gaps', () => {
  const window = windowOf('24h', NOW);
  const columns = ['g_at', 'g_model', 'g_currency', 'at', 'deployment', 'model', 'currency', 'requests', 'failed', 'refused', 'unpriced', 'cost', 'p50', 'p95'].map((name) => ({ name }));
  const at = new Date(window.from + 3_600_000).toISOString().replace('Z', '');
  const calls = {
    ...empty,
    columns,
    rows: [
      [0, 1, 1, at, null, null, null, 5, 1, 1, 0, null, 0.5, 2.5],
      [1, 0, 1, null, 'openai', 'gpt-4o', null, 5, 1, 1, 2, null, 0.5, 2.5],
      [1, 0, 0, null, 'openai', 'gpt-4o', 'USD', 3, 0, 0, 0, '0.25', 0.5, 2],
      [1, 0, 0, null, 'openai', 'gpt-4o', 'EUR', 1, 0, 0, 0, '0.10', 0.5, 2],
      [1, 1, 0, null, null, null, 'USD', 3, 0, 0, 0, '0.25', null, null],
      [1, 1, 0, null, null, null, 'EUR', 1, 0, 0, 0, '0.10', null, null],
      [1, 1, 1, null, null, null, null, 5, 1, 1, 2, null, 0.5, 2.5]
    ]
  };
  const tokens = { ...empty, columns: ['deployment', 'model', 'dimension', 'quantity'].map((name) => ({ name })), rows: [['openai', 'gpt-4o', 'input_tokens', '400']] };
  const overview = shapeOverview('24h', window, calls as never, tokens as never);
  expect(overview.totals).toEqual({ requests: 5, failed: 1, refused: 1, unpriced: 2 });
  expect(overview.costs).toEqual([
    { currency: 'USD', amount: '0.25' },
    { currency: 'EUR', amount: '0.10' }
  ]);
  expect(overview.models).toMatchObject([{ deployment: 'openai', model: 'gpt-4o', requests: 5, p95: 2.5, tokens: { input_tokens: 400 }, costs: [{ currency: 'USD' }, { currency: 'EUR' }] }]);
  expect(overview.timeline.x).toHaveLength(24);
  expect(overview.timeline.succeeded.slice(0, 3)).toEqual([null, 3, null]);

  const page = render(OverviewTab, { data: { tab: 'overview', now: NOW, range: '24h', deployment: null, deployments: { value: [], problem: null }, overview, overviewProblem: null }, here: () => '?', to: () => '/' } as never);
  expect(page.getByTestId('gateway-stats')).toHaveTextContent('Known cost, USD');
  expect(page.getByTestId('gateway-stats')).toHaveTextContent('Known cost, EUR');
  expect(page.getByTestId('unpriced')).toHaveTextContent('2Unpriced calls · cost unknown');
  page.unmount();

  // A refused read is its problem, never zero.
  const refused = render(OverviewTab, {
    data: { tab: 'overview', now: NOW, range: '24h', deployment: null, deployments: { value: [], problem: null }, overview: null, overviewProblem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Denied', status: 403 } },
    here: () => '?',
    to: () => '/'
  } as never);
  expect(refused.getByTestId('overview-problem')).toHaveTextContent("You can't read Gateway calls");
  expect(refused.queryByTestId('gateway-stats')).toBeNull();
});

test('Overview shows this server recording health from status, and unknown when status cannot be read', async () => {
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
    data: { ...data, recording: null, recordingProblem: { code: 'WYRD_SERVER_503_SERVICE_UNAVAILABLE', title: 'Unavailable', status: 503 } },
    here: () => '?',
    to: () => '/'
  } as never);
  expect(failed.getByTestId('recording-problem')).toHaveTextContent("Recording health is unknown: this server's status could not be read. WYRD_SERVER_503_SERVICE_UNAVAILABLE");
  expect(failed.queryByTestId('recording-staged')).toBeNull();
  failed.unmount();
});

test('Deployments never call a deployment healthy from a failed read, and describe cooldown as this server', async () => {
  const { data } = await visit('?tab=deployments');
  const pill = (d: Record<string, unknown>) => {
    const page = render(DeploymentsTab, { data: d, here: () => '?', to: () => '/' } as never);
    const text = page.getByRole('row', { name: /openai/ }).textContent;
    page.unmount();
    return text;
  };
  const failure = { value: null, problem: { code: 'WYRD_SERVER_503_SERVICE_UNAVAILABLE', title: 'Unavailable', status: 503 } };
  expect(pill(data)).toContain('Admitting calls');
  expect(pill({ ...data, credentials: failure })).toContain('Status unknown');
  expect(pill({ ...data, status: failure })).toContain('Status unknown');

  const status = data.status as { value: Record<string, unknown> };
  const cooling = { ...data, status: { ...status, value: { ...status.value, deployments: [{ deployment: 'openai', cooling_down: true }] } } };
  expect(pill(cooling)).toContain('Cooling down');
  here.url = new URL('http://ui.test/?d=openai');
  const detail = render(DeploymentsTab, { data: cooling, here: () => '?', to: () => '/' } as never);
  const note = detail.getByTestId('deployment-state');
  expect(note).toHaveTextContent('Cooling down. Its provider failed recently. Until the cooldown ends this server tries its other candidates first and calls it only when none answers');
  expect(note).not.toHaveTextContent('active key');
  detail.unmount();
  here.url = new URL('http://ui.test/');
});

test('saving limits replaces only the limits of the stored governance policy', async () => {
  const calls: string[] = [];
  const draft = draftOf(governance as never, { rules: [] }, { mode: 'disabled', payload_fields: [], version: 1 });
  const form = new FormData();
  form.set('limits', JSON.stringify([{ ...draft.limits[0], rpm: '10', concurrent: '' }]));
  const result = await actions.limits({ request: new Request('http://ui.test', { method: 'POST', body: form }), locals: { browserSession: session(calls) }, setHeaders: () => {} } as never);
  expect(result).toMatchObject({ section: 'limits' });
  const put = calls.find((call) => call.startsWith('PUT'))!;
  const sent = JSON.parse(put.slice(put.indexOf('{')));
  expect(sent.limits).toEqual([{ subject: 'tenant', target: 'all', requests_per_minute: 10, tokens_per_minute: null, concurrent_calls: null }]);
  // Budgets and unknown-cost admission are sent back as stored; the pinned revision is the server's.
  expect(sent.budgets).toEqual(governance.budgets);
  expect(sent.unknown_cost).toBe('allow_unpriced');
  expect(sent).not.toHaveProperty('catalog_revision');
  expect(withLimits(governance as never, draft.limits).limits).toEqual(governance.limits);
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
  const quotas = data.quotas as Record<string, unknown>[];
  const unknown = render(ControlsTab, { data: { ...data, quotas: [{ ...quotas[0], consumed: null, remaining: null, resets_at: null, refreshed_at: null }] }, form: null, to: () => '/' } as never);
  expect(unknown.getByTestId('spent')).toHaveTextContent(/^Unknown$/);
  expect(unknown.getByTestId('budget-enforcement')).toHaveTextContent('Limit $900.00, unknown left · reset unknown, then refused with WYRD_GATEWAY_429_BUDGET_EXCEEDED · approximate across servers, never refreshed');
  unknown.unmount();
  const unread = render(ControlsTab, { data: { ...data, quotas: null }, form: null, to: () => '/' } as never);
  expect(unread.getByTestId('spent')).toHaveTextContent(/^Unknown$/);
  expect(unread.getByTestId('budget-enforcement')).toHaveTextContent(/^Enforcement status could not be read\.$/);
  unread.unmount();
});
