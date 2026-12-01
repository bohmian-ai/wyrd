/**
 * TASK-003, TASK-004 and TASK-005 live proof. The built `ui://wyrd/view` HTML runs in the ext-apps
 * AppBridge test host; every other read goes to a real Wyrd server started by
 * `@wyrd/testing` over repository Postgres, through the SDK, the MCP endpoint,
 * and the BFF's real browser session. Nothing here mocks the server.
 */
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Client, StreamableHTTPClientTransport } from '@modelcontextprotocol/client';
import { AppBridge, PostMessageTransport } from '@modelcontextprotocol/ext-apps/app-bridge';
import type { Cookies } from '@sveltejs/kit';
import { render, within } from '@testing-library/svelte';
import { expect, vi } from 'vitest';
import { StatStrip, TraceWaterfall, VerificationExecution, parseInstant, type RepositoryRow } from 'wyrd-ai-ui';
import { z } from 'zod';
import { Bifrost, Cards, Gateway, GithubConnection, Principals, TableConfig, WyrdClient, WyrdState, verify } from 'wyrd-ai';
import { type NativeWyrdTestServer, signInGithubBrowser } from '@wyrd/testing';
import {
  CardRefSchema,
  loadArtifactTable,
  loadCardFacts,
  loadCardHeader,
  loadCardInventory,
  loadExecution,
  loadExecutionDiscovery,
  loadGithubIntegration,
  loadPromptMessages,
  loadPromptVariables,
  loadRelationshipList,
  loadRepositoryDeclare,
  loadRepositoryIndex,
  loadRepositoryPolicy,
  loadReview,
  loadReviewHistory,
  loadReviewSets,
  type PullRequestReviewPage,
  type ReviewSetsInput,
  type ReviewSetsProps,
  loadRunsOn,
  loadUsedBy,
  loadVerifierDefinition,
  loadVersionDiff,
  loadChart,
  loadFacetRail,
  loadLogTimeline,
  loadMetric,
  loadMetricCadence,
  metricResolution,
  type MetricInput,
  type MetricProps,
  loadObserveOverview,
  OVERVIEW_SERVICES,
  loadRecordDetail,
  loadRecordTable,
  loadStatStrip,
  loadTraceOverview,
  loadTraceWaterfall,
  spanTree,
  type ChartInput,
  type Executor,
  type Filter,
  type QueryResult,
  type WireRequest,
  bucketFor,
  facetQuery,
  statQueries,
  traceOverviewQueries
} from 'wyrd-ai-ui/loaders';
import { mcpExecutor } from 'wyrd-ai-ui/mcp';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { env } from '$env/dynamic/private';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { AGENT, PROMPT, agent as agentCard, card, inventory, notFound, observeAnswer, prompts, registered, related, series, summary, timeseries } from '$lib/ui-fixtures';
import { OVERVIEW_RANGE, declarePolicy, exportOtlp, nanos, seedOverview, seedPopulated, seedSignals } from '$lib/ui-signals.integration';
import { overviewDashboard } from '$lib/observe-host';
import { verifySupport } from '$lib/server/support';
import { POST as loadPanel } from '../routes/t/[tenantKey]/ui/load/+server';
import { POST as cancelExecution } from '../routes/t/[tenantKey]/verify/executions/[executionId]/cancel/+server';
import { POST as decideApproval } from '../routes/t/[tenantKey]/verify/executions/[executionId]/approvals/[approvalId]/+server';
import { GET as downloadPublication } from '../routes/t/[tenantKey]/verify/executions/[executionId]/download/+server';
import { AGREES, assistantTest, judgeReply, toolCall, toolTurn } from '../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/assistant';
import { configureGateway } from '../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/local-development';
import { declared, fixture, groupExecution, runtimeAccount, scheduledResult, serverTest, type DeclaredRef } from '../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/server';
import { load as loadExamplePage } from '../../../../../../examples/ui-app/src/routes/+page.server';
import { POST as loadExamplePanel } from '../../../../../../examples/ui-app/src/routes/view/load/+server';
import { dashboard } from '../../../../../../examples/ui-app/src/panels';

vi.setConfig({ testTimeout: 120_000 });

/** The single-file MCP App the package build emits. */
const ARTIFACT = 'packages/ui/dist/wyrd-view.html';

/**
 * Load the built artifact into an iframe behind a real AppBridge, answer its
 * `tools/call` with `answer`, deliver `doc` as the tool result, and return
 * the iframe's document and the tool calls it made.
 */
async function appBridgeView(doc: unknown, answer: (name: string, args: Record<string, unknown>) => object | Promise<object>) {
  const iframe = document.createElement('iframe');
  document.body.append(iframe);
  const view = iframe.contentWindow as Window & typeof globalThis;
  // jsdom's postMessage leaves `event.source` unset, which ext-apps requires;
  // deliver each message between the two windows with its real source. The
  // host window is the iframe's parent: Vitest's `window` global is not it.
  const host = view.parent as typeof view;
  const deliver = (target: typeof view, source: Window) => (data: unknown) =>
    void setTimeout(() => target.dispatchEvent(new target.MessageEvent('message', { data, source })));
  view.postMessage = deliver(view, host);
  // jsdom has no ResizeObserver; ext-apps observes the body to report its size.
  // Its windows also lack structuredClone and matchMedia, which every real host provides.
  Object.assign(view, { ResizeObserver: class { observe() {} disconnect() {} }, structuredClone, matchMedia: window.matchMedia });
  // ext-apps traces every message at debug level on both sides.
  for (const each of [view.console, console]) vi.spyOn(each, 'debug').mockImplementation(() => {});
  host.postMessage = deliver(host, view);
  const calls: { name: string; arguments: Record<string, unknown> }[] = [];
  const bridge = new AppBridge(null, { name: 'wyrd-test-host', version: '1.0.0' }, { serverTools: {} }, { hostContext: { theme: 'dark' } });
  bridge.oncalltool = async (params) => {
    const args = (params.arguments ?? {}) as Record<string, unknown>;
    calls.push({ name: params.name, arguments: args });
    // An answer that is already a whole tool result (it has `content`) is relayed as is, so a tool's refusal reaches the page as one.
    const answered = (await answer(params.name, args)) as Record<string, unknown>;
    return Array.isArray(answered.content) ? (answered as never) : { content: [], structuredContent: answered };
  };
  const initialized = new Promise<void>((resolve) => (bridge.oninitialized = () => resolve()));
  await bridge.connect(new PostMessageTransport(view, view));
  view.document.open();
  view.document.write(readFileSync(ARTIFACT, 'utf8'));
  view.document.close();
  await initialized;
  await bridge.sendToolResult({ content: [], structuredContent: doc as Record<string, unknown> });
  return { document: view.document, calls, bridge };
}

/** The seeded latency table every live chart reads. */
const LATENCY = { namespace: 'bifrost.datasets', name: 'ui_latency' } as const;
/** The window the seeded rows fall in, and an earlier one holding none. */
const RANGE = { from: '2026-10-19T00:00:00Z', to: '2026-10-19T12:00:00Z' };
const BEFORE = { from: '2026-10-18T00:00:00Z', to: '2026-10-18T12:00:00Z' };
const LATENCY_CHART: ChartInput = {
  type: 'timeseries',
  title: 'p95 latency',
  sql: `SELECT at, model, p95 FROM ${LATENCY.namespace}.${LATENCY.name} WHERE at >= $1 AND at < $2 ORDER BY at, model`,
  x: 'at',
  y: ['p95'],
  series: 'model'
};
const DENIED = 'WYRD_PERMISSION_403_DENIED_RBAC';
/** A Bifrost query over tables the principal's grants do not cover. */
const QUERY_FORBIDDEN = 'WYRD_VALA_403_QUERY_FORBIDDEN';

/** Register the latency table as `client` and publish three rows inside {@link RANGE}. */
async function seedLatency(server: { flushBifrost(): void }, client?: WyrdClient) {
  const writer = await Bifrost.connect({
    client,
    table: TableConfig.fromJsonSchema(
      `${LATENCY.namespace}.${LATENCY.name}`,
      z.object({ at: z.iso.datetime(), model: z.string(), p95: z.number() })
    )
  });
  await writer.register();
  for (const [hour, model, p95] of [[1, 'ranker', 120.5], [1, 'reranker', 80.25], [2, 'ranker', 99]] as const)
    writer.insert({ at: `2026-10-19T0${hour}:00:00Z`, model, p95 });
  await writer.flush();
  await writer.shutdown();
  server.flushBifrost();
}

/** An executor running each read as `client` through the server's MCP endpoint. */
async function mcpOver(baseUrl: string, client: WyrdClient): Promise<{ executor: Executor; close(): Promise<void> }> {
  const mcp = new Client({ name: 'wyrd-ui-journey', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await mcp.connect(new StreamableHTTPClientTransport(new URL('/mcp', baseUrl), { fetch: client.httpAuth }));
  return { executor: mcpExecutor({ callServerTool: (params, options) => mcp.callTool(params, options) }), close: () => mcp.close() };
}

/** A SvelteKit cookie jar holding what the server sets, as a browser would. */
function jar(): Cookies {
  const cookies = new Map<string, string>();
  return {
    get: (name) => cookies.get(name),
    getAll: () => [...cookies].map(([name, value]) => ({ name, value })),
    set: (name, value) => void cookies.set(name, value),
    delete: (name) => void cookies.delete(name),
    serialize: () => ''
  } as Cookies;
}

/** A declared Card as the exact reference a component input takes. */
const exact = (ref: DeclaredRef) => ({ ...CardRefSchema.parse(ref), uid: ref.uid });
type Exact = ReturnType<typeof exact>;

/** The fixture tenant's Cards and latency table, seeded once per file. */
const test = serverTest().extend<{ seeded: { model: Exact; foreign: Exact } }>({
  seeded: [
    async ({ server }, use) => {
      await seedLatency(server);
      const cards = await Cards.connect();
      const model = exact(declared(await cards.declareFromPath(fixture('cards/declare_and_pull/support-model.yaml'))));
      const foreign = exact(declared(await cards.declareFromPath(fixture('cards/latency_baseline/latency-baseline.yaml'))));
      // The custom app example shows the support desk Service.
      await cards.declareFromPath(fixture('cards/declare_and_pull/support-desk.yaml'));
      await use({ model, foreign });
    },
    { scope: 'file' }
  ]
});

test('TASK-003: Identical authorized reads', async ({ server, seeded }) => {
  const client = WyrdClient.connect();
  const sdk = nodeExecutor(client);
  const mcp = await mcpOver(server.baseUrl, client);
  /** Run `request` on both surfaces; they must answer identically. */
  const both = async (request: WireRequest, signal?: AbortSignal) => {
    const [[direct], [tool]] = await Promise.all([sdk.run([request], signal), mcp.executor.run([request], signal)]);
    expect(tool, request.op).toEqual(direct);
    return direct;
  };
  try {
    const reads: WireRequest[] = [
      { op: 'cards.get_by_ref', card_ref: seeded.model },
      { op: 'cards.list', kind: 'Model', name: 'support-model', include_prerelease: true, limit: 10, cursor: null },
      { op: 'bifrost.query', sql: LATENCY_CHART.sql, params: [RANGE.from, RANGE.to] },
      { op: 'bifrost.list_tables' },
      { op: 'bifrost.describe_table', ...LATENCY }
    ];
    for (const request of reads) {
      const result = await both(request);
      expect(result, JSON.stringify(result)).toMatchObject({ ok: true });
    }
    const query = await both(reads[2]);
    expect(query.ok && query.value).toMatchObject({
      columns: [{ name: 'at' }, { name: 'model' }, { name: 'p95' }],
      rows: [
        [expect.stringMatching(/^2026-10-19T01:00:00/), 'ranker', 120.5],
        [expect.stringMatching(/^2026-10-19T01:00:00/), 'reranker', 80.25],
        [expect.stringMatching(/^2026-10-19T02:00:00/), 'ranker', 99]
      ],
      terminal: { outcome: 'success', row_count: 3 }
    });
    expect(await both({ op: 'verification.get_execution', execution_id: '0192f0a0-0000-7000-8000-000000000000' })).toMatchObject({ ok: false, problem: { status: 404 } });

    // Duplicate names and nulls stay positional.
    const table = `${LATENCY.namespace}.${LATENCY.name}`;
    const duplicated = await both({ op: 'bifrost.query', sql: `SELECT a.model, b.model, NULL AS n FROM ${table} a JOIN ${table} b ON a.p95 = b.p95 ORDER BY a.p95 LIMIT 1` });
    expect(duplicated, JSON.stringify(duplicated)).toMatchObject({
      ok: true,
      value: { columns: [{ name: 'model' }, { name: 'model' }, { name: 'n' }], rows: [['reranker', 'reranker', null]] }
    });
    // A placeholder with no bind, a row ceiling and a byte ceiling are refused, never truncated.
    expect(await both({ op: 'bifrost.query', sql: LATENCY_CHART.sql, params: [RANGE.from] })).toMatchObject({ ok: false });
    for (const limit of [{ max_rows: 2 }, { max_bytes: 64 }])
      expect(await both({ op: 'bifrost.query', sql: LATENCY_CHART.sql, params: [RANGE.from, RANGE.to], ...limit })).toMatchObject({
        ok: false,
        problem: { code: 'WYRD_VALA_413_QUERY_RESULT_TOO_LARGE' }
      });
    // A cancelled read rejects on both surfaces rather than answering.
    const cancelled = AbortSignal.abort();
    for (const executor of [sdk, mcp.executor])
      await expect(executor.run([reads[2]], cancelled)).rejects.toMatchObject({ name: 'AbortError' });
  } finally {
    await mcp.close();
  }

  // A principal without query permission is denied identically.
  const reader = WyrdClient.connect({ credential: server.scopedApiKey('ui_card_reader', ['cards:read']) });
  const readerMcp = await mcpOver(server.baseUrl, reader);
  try {
    const request: WireRequest = { op: 'bifrost.query', sql: LATENCY_CHART.sql, params: [RANGE.from, RANGE.to] };
    const [[direct], [tool]] = await Promise.all([nodeExecutor(reader).run([request]), readerMcp.executor.run([request])]);
    expect(tool).toEqual(direct);
    expect(direct).toMatchObject({ ok: false, problem: { code: QUERY_FORBIDDEN } });
  } finally {
    await readerMcp.close();
  }
});

test('TASK-003: Actual four-host foundation proof', async ({ server, seeded }) => {
  // T4: the built HTML renders a view document through host tools/call alone.
  const doc = {
    version: 'wyrd.view/v1',
    catalogId: 'wyrd.ui/v1',
    title: 'Ranker',
    range: { from: '2026-10-19T00:00:00Z', to: '2026-10-19T12:00:00Z' },
    panels: [
      { id: 'header', component: 'CardHeader', input: { cardRef: card } },
      { id: 'latency', component: 'Chart', input: timeseries },
      { id: 'invalid', component: 'Chart', input: { type: 'stat' } }
    ]
  };
  const app = await appBridgeView(doc, (name) => {
    if (name === 'cards.get') return { card: registered, created_at: '2026-10-19T00:00:00Z', updated_at: '2026-10-19T00:00:00Z' };
    if (name === 'cards.list') return { items: [summary('1.4.2')], next_cursor: null };
    return series;
  });
  await vi.waitFor(() => expect(app.document.querySelector('[data-panel="latency"] svg')).not.toBeNull());
  expect(app.document.documentElement.dataset.mode).toBe('dark');
  expect(app.document.querySelector('h2')?.textContent).toBe('Ranker');
  expect(app.document.querySelector('[data-panel="header"]')?.textContent).toContain(registered.metadata.name);
  expect(app.document.querySelector('[data-panel="invalid"]')?.textContent).toContain('WYRD_SPEC_400_VALIDATION');
  // The header's version list may settle after the chart draws.
  await vi.waitFor(() => expect(app.calls.map((call) => call.name).sort()).toEqual(['bifrost.query', 'cards.get', 'cards.list']));
  expect(app.calls.find((call) => call.name === 'bifrost.query')?.arguments).toEqual({
    sql: timeseries.sql,
    params: ['2026-10-19T00:00:00Z', '2026-10-19T12:00:00Z']
  });
  app.bridge.setHostContext({ theme: 'light' });
  await vi.waitFor(() => expect(app.document.documentElement.dataset.mode).toBe('light'));

  // T5 Node: real server data, an empty range, and a denied principal.
  const node = { executor: nodeExecutor(WyrdClient.connect()) };
  const populated = await loadChart(LATENCY_CHART, { ...node, range: RANGE });
  expect(populated.result).toMatchObject({ state: 'populated', data: { terminal: { row_count: 3 } } });
  expect(populated.executed).toEqual({ sql: LATENCY_CHART.sql, params: [RANGE.from, RANGE.to] });
  expect((await loadChart(LATENCY_CHART, { ...node, range: BEFORE })).result).toMatchObject({ state: 'empty' });
  const cardReader = { executor: nodeExecutor(WyrdClient.connect({ credential: server.scopedApiKey('ui_chart_denied', ['cards:read']) })) };
  expect((await loadChart(LATENCY_CHART, { ...cardReader, range: RANGE })).result).toMatchObject({ state: 'denied', problem: { code: QUERY_FORBIDDEN } });
  const header = await loadCardHeader({ cardRef: seeded.model }, node);
  expect(header.result).toMatchObject({
    state: 'populated',
    data: { card: { metadata: { name: 'support-model', uid: seeded.model.uid } }, versions: { state: 'populated', data: { items: [{ version: '1.0.0' }] } } }
  });
  const queryReader = { executor: nodeExecutor(WyrdClient.connect({ credential: server.scopedApiKey('ui_header_denied', ['bifrost_query:read']) })) };
  expect((await loadCardHeader({ cardRef: seeded.model }, queryReader)).result).toMatchObject({ state: 'denied', problem: { code: DENIED } });

  // BFF: a real Rust browser session for another tenant loads only that tenant's panels.
  const tenant = 'ui-acme';
  const adminKey = server.bootstrapServiceInTenant(server.seedTenant(tenant), ['admin'], 'ui-acme-admin');
  const admin = WyrdClient.connect({ credential: adminKey });
  await seedLatency(server, admin);
  const own = declared(await (await Cards.connect({ client: admin })).declareFromPath(fixture('cards/declare_and_pull/support-model.yaml')));
  // The BFF reaches Wyrd at its configured internal origin; Vitest snapshots that env once.
  env.WYRD_SERVER_URL = server.baseUrl;
  const url = new URL(`http://ui.test/t/${tenant}/ui/load`);
  const cookies = jar();
  await browserSessions.signInWithApiKey(tenant, adminKey, url, cookies);
  const browserSession = await browserSessions.read(tenant, url, cookies);
  expect(browserSession).not.toBeNull();
  const secrets = [adminKey, server.apiKey, ...cookies.getAll().map(({ value }) => value)];
  /** POST one panel to the BFF as this browser; the answer never carries a credential. */
  const bff = async (body: unknown, session = browserSession) => {
    const response = await loadPanel({
      locals: { browserSession: session },
      request: new Request(url, { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } })
    } as never);
    const text = await response.text();
    for (const secret of secrets) expect(text).not.toContain(secret);
    return { status: response.status, body: JSON.parse(text) as Record<string, unknown> };
  };
  const chart = await bff({ component: 'Chart', input: LATENCY_CHART, range: RANGE });
  expect(chart, JSON.stringify(chart.body)).toMatchObject({
    status: 200,
    body: { result: { state: 'populated', data: { terminal: { row_count: 3 } } } }
  });
  expect(await bff({ component: 'CardHeader', input: { cardRef: { kind: own.kind, name: own.name, version: own.version } }, range: RANGE })).toMatchObject({
    status: 200,
    body: { result: { state: 'populated', data: { card: { metadata: { uid: own.uid } } } } }
  });
  expect(own.uid).not.toBe(seeded.model.uid);
  // The fixture tenant's Card is not reachable from this tenant's session.
  const foreign = await bff({ component: 'CardHeader', input: { cardRef: seeded.foreign }, range: RANGE });
  expect(foreign.body).toMatchObject({ result: { state: 'error', problem: { code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' } } });
  // Malformed panels are refused before any read.
  for (const [body, detail] of [
    [{ component: 'Nope', input: {}, range: RANGE }, 'Nope input: is not in the catalog'],
    [{ component: 'Chart', input: { type: 'timeseries' }, range: RANGE }, 'Chart input.'],
    [{ component: 'Chart', input: LATENCY_CHART, range: { from: 'yesterday' } }, 'Panel input.range'],
    [{ input: LATENCY_CHART, range: RANGE }, 'Panel input.component']
  ] as const)
    expect(await bff(body)).toMatchObject({ status: 400, body: { code: 'WYRD_SPEC_400_VALIDATION', detail: expect.stringContaining(detail) } });
  await expect(bff({ component: 'Chart', input: LATENCY_CHART, range: RANGE }, null)).rejects.toMatchObject({ status: 401 });

  // Custom app: its server loads props with WYRD_API_KEY; neither page receives the key.
  const page = await loadExamplePage();
  expect(page.header.result).toMatchObject({ state: 'populated', data: { card: { metadata: { name: 'support-desk' } } } });
  expect(page.chart.result.state).toBe('empty');
  expect(JSON.stringify(page)).not.toContain(server.apiKey);
  for (const panel of dashboard.panels) {
    const response = await loadExamplePanel({
      request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component: panel.component, input: panel.input, range: RANGE }) })
    } as never);
    const text = await response.text();
    expect(response.status, panel.id).toBe(200);
    expect(text).not.toContain(server.apiKey);
  }
});

test('TASK-004: Authorized Observe across hosts', async ({ server, seeded }) => {
  const TRACE = '4bf92f3577b34da6a3ce929d0e0e4736';
  const FOREIGN = 'a3ce929d0e0e47364bf92f3577b34da6';
  await seedSignals(server, server.apiKey, { trace: TRACE, service: 'ui-agent', subject: seeded.model.uid });
  const acme = server.bootstrapServiceInTenant(server.seedTenant('ui-observe-foreign'), ['admin'], 'ui-observe-admin');
  await seedSignals(server, acme, { trace: FOREIGN, service: 'foreign-agent' });

  const client = WyrdClient.connect();
  const mcp = await mcpOver(server.baseUrl, client);
  try {
    for (const executor of [nodeExecutor(client), mcp.executor]) {
      const context = { executor, range: RANGE };
      // Traces: one row per root span with counts over the whole trace; the other tenant's trace never appears.
      const traces = await loadRecordTable({ signal: 'traces' }, context);
      expect(traces.result, JSON.stringify(traces.result)).toMatchObject({
        state: 'populated',
        data: {
          rows: { rows: [[expect.stringMatching(/^2026-10-19T03:00:00\.000000007/), 'invoke_agent support', 'ui-agent', 900_000_000, 0, TRACE, '00f067aa0ba902b7']] },
          counts: { state: 'populated', data: { rows: [[TRACE, 3, 1]] } }
        }
      });
      // A traces WHERE matching a child span lists that span's root; facets count each trace once.
      const byChild = await loadRecordTable({ signal: 'traces', where: [{ column: 'name', value: 'execute_tool search' }] }, context);
      expect(byChild.result).toMatchObject({ state: 'populated', data: { rows: { rows: [[expect.any(String), 'invoke_agent support', 'ui-agent', 900_000_000, 0, TRACE, '00f067aa0ba902b7']] } } });
      expect((await loadFacetRail({ signal: 'traces', facets: ['service_name'] }, context)).result).toMatchObject({ state: 'populated', data: { facets: [{ values: { rows: [['ui-agent', 1]] } }] } });
      // Spans filter by a bound WHERE; the waterfall reads the exact trace with nanosecond starts.
      const errors = await loadRecordTable({ signal: 'spans', where: [{ column: 'status_code', value: 2 }] }, context);
      expect(errors.result).toMatchObject({ state: 'populated', data: { rows: { rows: [[expect.any(String), 'execute_tool search', 'ui-agent', 100_000_000, 2, TRACE, 'b9c7c989f97918e1', '53995c3f42cd8ad8']] } } });
      const waterfall = await loadTraceWaterfall({ traceId: TRACE }, context);
      expect(waterfall.result.state === 'populated' && spanTree(waterfall.result.data).map((span) => [span.name, span.depth, span.startMs])).toEqual([
        ['invoke_agent support', 0, 0],
        ['chat ranker', 1, 100],
        ['execute_tool search', 2, 200]
      ]);
      expect((await loadTraceWaterfall({ traceId: FOREIGN }, context)).result.state).toBe('empty');
      // Detail returns the whole span, GenAI messages included, and the log record by its full key.
      const span = await loadRecordDetail({ traceId: TRACE, spanId: '53995c3f42cd8ad8' }, context);
      expect(span.result.state === 'populated' && JSON.stringify(span.result.data.rows[0])).toContain('refund?');
      const logs = await loadRecordTable({ signal: 'logs' }, context);
      expect(logs.result.state, JSON.stringify(logs.result)).toBe('populated');
      const [time, , , , , , , rowId] = logs.result.state === 'populated' ? logs.result.data.rows.rows[0] : [];
      expect(logs.result.state === 'populated' && logs.result.data.rows.rows[0].slice(1, 7)).toEqual(['ERROR', 'ui-agent', 'search timed out', null, TRACE, 'b9c7c989f97918e1']);
      const log = await loadRecordDetail({ log: { time_unix_nano: String(time), wyrd_row_id: String(rowId) } }, context);
      expect(log.result).toMatchObject({ state: 'populated', data: { rows: [expect.anything()] } });
      // Metrics keep their recorded type: the sum is integer-valued as exact decimal text, the gauge double-valued, neither zero-filled.
      const metrics = await loadRecordTable({ signal: 'metrics', columns: ['metric_name', 'metric_type', 'int_value', 'double_value', 'histogram_count'] }, context);
      expect(metrics.result.state === 'populated' && metrics.result.data.rows.rows.map((row) => row.slice(0, 5)).sort((a, b) => String(a[0]).localeCompare(String(b[0])))).toEqual([
        ['ui.load', 'gauge', null, 0.5, null],
        ['ui.requests', 'sum', '7', null, null]
      ]);
      // Facets and stats count this tenant's evidence only.
      expect((await loadFacetRail({ signal: 'spans', facets: ['service_name'] }, context)).result).toMatchObject({ state: 'populated', data: { facets: [{ values: { rows: [['ui-agent', 3]] } }] } });
      // No gateway call was recorded: tokens total null ("—"), cost has no currency.
      const stats = await loadStatStrip({ stats: ['traces', 'spans', 'errors', 'invocations', 'tokens'] }, context);
      expect(stats.result.state !== 'loading' && stats.result.state !== 'denied' && stats.result.state !== 'error' && stats.result.data.stats.map(({ total }) => total.rows)).toEqual([[[1]], [[3]], [[1]], [[1]], [[null]]]);
      const cost = await loadStatStrip({ stats: ['cost'] }, context);
      expect(cost.result.state !== 'loading' && cost.result.state !== 'denied' && cost.result.state !== 'error' && cost.result.data.stats[0].total.rows).toEqual([]);
      // A subject scope counts only the span attributed to that Card; unattributed evidence never counts.
      const scoped = await loadStatStrip({ stats: ['spans', 'errors'], scope: { column: 'subject_card_uid', uid: seeded.model.uid } }, context);
      expect(scoped.result.state === 'populated' && scoped.result.data.stats.map(({ total }) => total.rows)).toEqual([[[1]], [[1]]]);
      expect((await loadStatStrip({ stats: ['spans'], scope: { column: 'subject_card_uid', uid: 'card_unrecorded' } }, context)).result.state).toBe('empty');
      // An earlier range holds nothing.
      expect((await loadRecordTable({ signal: 'traces' }, { executor, range: BEFORE })).result).toMatchObject({ state: 'empty', reason: 'No root spans in bifrost.traces.spans with start_time_unix_nano in this range.' });
      expect((await loadStatStrip({ stats: ['spans'] }, { executor, range: BEFORE })).result.state).toBe('empty');
    }
  } finally {
    await mcp.close();
  }

  // A principal without query permission sees each component's denied state and no dependent read.
  const cardReader = { executor: nodeExecutor(WyrdClient.connect({ credential: server.scopedApiKey('ui_observe_denied', ['cards:read']) })), range: RANGE };
  for (const loaded of await Promise.all([
    loadRecordTable({ signal: 'traces' }, cardReader),
    loadTraceWaterfall({ traceId: TRACE }, cardReader),
    loadRecordDetail({ traceId: TRACE, spanId: '53995c3f42cd8ad8' }, cardReader),
    loadFacetRail({ signal: 'traces', facets: ['service_name'] }, cardReader),
    loadStatStrip({ stats: ['traces'] }, cardReader)
  ]))
    expect(loaded.result).toMatchObject({ state: 'denied', problem: { code: QUERY_FORBIDDEN } });

  // T4: the built HTML renders Observe panels through host tools/call alone.
  const doc = {
    version: 'wyrd.view/v1',
    catalogId: 'wyrd.ui/v1',
    range: RANGE,
    panels: [
      { id: 'list', component: 'RecordTable', input: { signal: 'traces' } },
      { id: 'trace', component: 'TraceWaterfall', input: { traceId: TRACE } }
    ]
  };
  const app = await appBridgeView(doc, (_name, args) => observeAnswer(String(args.sql)) ?? { code: 'WYRD_SPEC_500_INTERNAL', title: 'Unexpected read' });
  await vi.waitFor(() => expect(app.document.querySelector('[data-panel="trace"] [role="tree"]')).not.toBeNull());
  expect(app.document.querySelector('[data-panel="list"]')?.textContent).toContain('invoke_agent support');
  expect(app.calls.map((call) => call.name)).toEqual(['bifrost.query', 'bifrost.query', 'bifrost.query']);
  expect(app.calls.find((call) => String(call.arguments.sql).includes("trace_id = decode($1, 'hex')"))?.arguments).toMatchObject({ params: [TRACE], max_rows: 10_000 });
});

/** The hours {@link seedTied} writes tied evidence in. */
const TIED_RANGE = { from: '2026-10-19T04:00:00Z', to: '2026-10-19T06:00:00Z' };
/** The trace id of tied trace `n`. */
const tied = (n: number) => `d${String(n).padStart(31, '0')}`;
const otlpResource = (service: string) => ({ attributes: [{ key: 'service.name', value: { stringValue: service } }] });
/** One 1 ms OTLP span of `trace` starting at `start`. */
const otlpSpan = (trace: string, id: string, start: string, extra: Record<string, unknown> = {}) => ({ traceId: trace, spanId: id, name: 'tied', kind: 1, startTimeUnixNano: nanos(start), endTimeUnixNano: nanos(start, 1_000_000n), ...extra });

/**
 * A new tenant holding tied evidence at 05:00: 52 traces whose `ui-agent`
 * root and `ui-worker` child start at one instant, trace 0's child failing,
 * and 52 `ui-agent` log records written at that instant in one export,
 * observed a nanosecond apart, record 0 ERROR and the rest INFO. Returns an
 * executor of that tenant that counts the Bifrost statements of each `counted` load.
 */
async function seedTied(server: NativeWyrdTestServer, slug: string) {
  const key = server.bootstrapServiceInTenant(server.seedTenant(slug), ['admin'], `${slug}-admin`);
  const at = '2026-10-19T05:00:00Z';
  const scope = { name: 'wyrd-ui-ties' };
  const ids = Array.from({ length: 52 }, (_, n) => n);
  const id = (prefix: string, n: number) => `${prefix}${String(n).padStart(15, '0')}`;
  await exportOtlp(server, key, '/v1/traces', {
    resourceSpans: [
      { resource: otlpResource('ui-agent'), scopeSpans: [{ scope, spans: ids.map((n) => otlpSpan(tied(n), id('a', n), at)) }] },
      { resource: otlpResource('ui-worker'), scopeSpans: [{ scope, spans: ids.map((n) => otlpSpan(tied(n), id('b', n), at, { parentSpanId: id('a', n), ...(n === 0 ? { status: { code: 2 } } : {}) })) }] }
    ]
  });
  const severity = (n: number) => (n === 0 ? { severityNumber: 17, severityText: 'ERROR' } : { severityNumber: 9, severityText: 'INFO' });
  await exportOtlp(server, key, '/v1/logs', {
    resourceLogs: [{ resource: otlpResource('ui-agent'), scopeLogs: [{ scope, logRecords: ids.map((n) => ({ timeUnixNano: nanos(at), observedTimeUnixNano: nanos(at, BigInt(n)), ...severity(n), body: { stringValue: `tied ${n}` } })) }] }]
  });
  server.flushBifrost();
  const sdk = nodeExecutor(WyrdClient.connect({ credential: key }));
  const reads: WireRequest[] = [];
  const executor: Executor = { run: (requests, signal) => (reads.push(...requests), sdk.run(requests, signal)) };
  const context = { executor, range: TIED_RANGE };
  await vi.waitFor(async () => expect(rowsOf(await loadRecordTable({ signal: 'logs' }, context))?.rows.rows).toHaveLength(50), { timeout: 30_000 });
  /** `load`'s result and the Bifrost statements it issued. */
  const counted = async <T,>(load: () => Promise<T>) => {
    reads.length = 0;
    const loaded = await load();
    return { loaded, statements: reads.filter((read) => read.op === 'bifrost.query').length };
  };
  return { key, context, counted };
}

/** A list's rows and page, when it has rows. */
const rowsOf = (table: Awaited<ReturnType<typeof loadRecordTable>>) => (table.result.state === 'populated' ? table.result.data : undefined);
/** Column `name` of a list's rows. */
const columnOf = (data: { rows: QueryResult } | undefined, name: string) => (data ? data.rows.rows.map((row) => row[data.rows.columns.findIndex((each) => each.name === name)]) : []);
/** A page's cursor as a list input takes it. */
const cursorOf = (at?: readonly (string | number | boolean | null)[]) => at && [...at];

test('Traces, Spans and Logs page tied rows fifty at a time, each row once', async ({ server }) => {
  const { context } = await seedTied(server, 'ui-observe-ties');
  // Traces: a Service only the children carry finds all 52 roots: 50, then the other 2, then back to the same 50.
  const where = [{ column: 'service_name', value: 'ui-worker' }];
  const first = rowsOf(await loadRecordTable({ signal: 'traces', where }, context));
  expect([columnOf(first, 'trace_id').length, new Set(columnOf(first, 'service_name'))]).toEqual([50, new Set(['ui-agent'])]);
  expect(first?.page).toMatchObject({ older: expect.any(Array), newer: undefined });
  const second = rowsOf(await loadRecordTable({ signal: 'traces', where, after: cursorOf(first?.page?.older) }, context));
  expect(second?.page).toMatchObject({ older: undefined, newer: expect.any(Array) });
  const traces = [...columnOf(first, 'trace_id'), ...columnOf(second, 'trace_id')];
  expect([traces.length, new Set(traces).size]).toEqual([52, 52]);
  expect(columnOf(rowsOf(await loadRecordTable({ signal: 'traces', where, before: cursorOf(second?.page?.newer) }, context)), 'trace_id')).toEqual(columnOf(first, 'trace_id'));
  // Each page's one summary counts exactly its displayed traces: two spans each, trace 0 one error.
  expect(first?.counts?.state === 'populated' && first.counts.data.rows.length).toBe(50);
  expect(second?.counts?.state === 'populated' && second.counts.data.rows.map((row) => row.slice(1).map(Number))).toEqual(columnOf(second, 'trace_id').map((trace) => [2, trace === tied(0) ? 1 : 0]));

  // Spans: the 52 matching child spans, 50 then 2, with no trace summary.
  const spans = rowsOf(await loadRecordTable({ signal: 'spans', where }, context));
  const olderSpans = rowsOf(await loadRecordTable({ signal: 'spans', where, after: cursorOf(spans?.page?.older) }, context));
  expect(new Set([...columnOf(spans, 'span_id'), ...columnOf(olderSpans, 'span_id')]).size).toBe(52);
  expect([spans?.counts, columnOf(olderSpans, 'span_id').length]).toEqual([undefined, 2]);

  // Logs: 52 records written at one instant, 50 then 2 then back, each once.
  const logs = rowsOf(await loadRecordTable({ signal: 'logs' }, context));
  const olderLogs = rowsOf(await loadRecordTable({ signal: 'logs', after: cursorOf(logs?.page?.older) }, context));
  expect(new Set([...columnOf(logs, 'body_text'), ...columnOf(olderLogs, 'body_text')]).size).toBe(52);
  expect(columnOf(rowsOf(await loadRecordTable({ signal: 'logs', before: cursorOf(olderLogs?.page?.newer) }, context)), 'body_text')).toEqual(columnOf(logs, 'body_text'));
});

test('Traces, Spans and Logs read a fixed number of statements whatever their rows, plus one per opened facet', async ({ server }) => {
  const { context, counted } = await seedTied(server, 'ui-observe-costs');
  /** The Bifrost statements of one board: its list, its overview or timeline, and each opened facet. */
  const board = async (signal: 'traces' | 'spans' | 'logs', where: Filter[], facets: readonly string[] = []) => {
    const list = await counted(() => loadRecordTable({ signal, where }, context));
    const support = await counted((): Promise<unknown> => (signal === 'logs' ? loadLogTimeline({ where }, context) : loadTraceOverview({ where }, context)));
    let statements = list.statements + support.statements;
    for (const facet of facets) statements += (await counted(() => loadFacetRail({ signal, facets: [facet], where }, context))).statements;
    return { rows: rowsOf(list.loaded)?.rows.rows.length, statements };
  };
  const [worker, failing, error] = [[{ column: 'service_name', value: 'ui-worker' }], [{ column: 'status_code', value: 2 }], [{ column: 'severity_text', value: 'ERROR' }]];
  // A 50-row page and a 1-row page cost the same.
  expect(await board('traces', worker)).toEqual({ rows: 50, statements: 7 });
  expect(await board('traces', failing)).toEqual({ rows: 1, statements: 7 });
  expect(await board('traces', worker, ['service_name', 'name'])).toEqual({ rows: 50, statements: 9 });
  expect(await board('spans', worker)).toEqual({ rows: 50, statements: 6 });
  expect(await board('spans', failing, ['service_name'])).toEqual({ rows: 1, statements: 7 });
  expect(await board('logs', [])).toEqual({ rows: 50, statements: 2 });
  expect(await board('logs', error, ['severity_text', 'service_name'])).toEqual({ rows: 1, statements: 4 });
  // An empty Traces list reads no summary.
  expect(await counted(() => loadRecordTable({ signal: 'traces', where: [{ column: 'service_name', value: 'nobody' }] }, context))).toMatchObject({ loaded: { result: { state: 'empty' } }, statements: 1 });

  // Opened facets count under the same selection: distinct traces, and records with their severity number.
  const values = async (signal: 'traces' | 'logs', facets: string[], where: Filter[] = []) => {
    const rail = (await loadFacetRail({ signal, facets, where }, context)).result;
    return rail.state === 'populated' ? rail.data.facets.map((facet) => facet.values.rows.map((row) => row.map((cell, index) => (index ? Number(cell) : cell)))) : rail;
  };
  expect(await values('traces', ['service_name'], worker)).toEqual([[['ui-worker', 52]]]);
  expect(await values('logs', ['severity_text'])).toEqual([[['INFO', 51, 9], ['ERROR', 1, 17]]]);
  expect(await values('logs', ['severity_text', 'service_name'], error)).toEqual([[['ERROR', 1, 17]], [['ui-agent', 1]]]);
});

test('exact trace, span and log inspectors read one statement by identity and refuse rather than truncate past their ceilings', async ({ server }) => {
  const { key, context, counted } = await seedTied(server, 'ui-observe-inspect');
  // At 09:00, outside the listed range: a trace of 10,001 spans, eleven copies of one span identity and eleven log records sharing one identity.
  const late = '2026-10-19T09:00:00Z';
  const [huge, copied] = [`f${'0'.repeat(31)}`, `e${'0'.repeat(31)}`];
  const scope = { name: 'wyrd-ui-inspect' };
  await exportOtlp(server, key, '/v1/traces', {
    resourceSpans: [
      { resource: otlpResource('ui-agent'), scopeSpans: [{ scope, spans: Array.from({ length: 10_001 }, (_, n) => otlpSpan(huge, (n + 1).toString(16).padStart(16, '0'), late)) }] },
      { resource: otlpResource('ui-agent'), scopeSpans: [{ scope, spans: Array.from({ length: 11 }, () => otlpSpan(copied, 'c'.repeat(16), late)) }] }
    ]
  });
  await exportOtlp(server, key, '/v1/logs', {
    resourceLogs: [{ resource: otlpResource('ui-agent'), scopeLogs: [{ scope, logRecords: Array.from({ length: 11 }, () => ({ timeUnixNano: nanos(late), observedTimeUnixNano: nanos(late), severityNumber: 9, severityText: 'INFO', body: { stringValue: 'copied' } })) }] }]
  });
  server.flushBifrost();
  const identity = (list: ReturnType<typeof rowsOf>) => ({ time_unix_nano: String(columnOf(list, 'time_unix_nano')[0]), wyrd_row_id: String(columnOf(list, 'wyrd_row_id')[0]) });
  const tooLarge = { statements: 1, loaded: { result: { state: 'error', problem: { code: 'WYRD_VALA_413_QUERY_RESULT_TOO_LARGE' } } } };

  // Within their ceilings each reads its record, whatever range the board shows.
  const waterfall = await counted(() => loadTraceWaterfall({ traceId: tied(0) }, context));
  expect([waterfall.statements, waterfall.loaded.result.state === 'populated' && waterfall.loaded.result.data.rows.length]).toEqual([1, 2]);
  const record = identity(rowsOf(await loadRecordTable({ signal: 'logs' }, context)));
  expect(await counted(() => loadRecordDetail({ log: record }, context))).toMatchObject({ statements: 1, loaded: { result: { state: 'populated', data: { rows: [expect.anything()] } } } });
  // Past 10,000 spans or ten duplicate spans, each is refused, never truncated.
  expect(await counted(() => loadTraceWaterfall({ traceId: huge }, context))).toMatchObject(tooLarge);
  expect(await counted(() => loadRecordDetail({ traceId: copied, spanId: 'c'.repeat(16) }, context))).toMatchObject(tooLarge);
  // Eleven tied logs in one export receive distinct server-stamped wyrd_row_ids, so opening one returns exactly one row.
  const copies = rowsOf(await loadRecordTable({ signal: 'logs' }, { ...context, range: { from: '2026-10-19T08:00:00Z', to: '2026-10-19T10:00:00Z' } }));
  expect(columnOf(copies, 'body_text')).toHaveLength(11);
  expect(await counted(() => loadRecordDetail({ log: identity(copies) }, context))).toMatchObject({ statements: 1, loaded: { result: { state: 'populated', data: { rows: [expect.anything()] } } } });
});

test('byte-identical metric points and tied log records page forward and backward without loss or duplicates, and each tied log opens one detail row', async ({ server }) => {
  const slug = 'ui-row-id-paging';
  const key = server.bootstrapServiceInTenant(server.seedTenant(slug), ['admin'], `${slug}-admin`);
  const at = '2026-10-19T05:00:00Z';
  const scope = { name: 'wyrd-row-id-ties' };
  const total = 120;

  await exportOtlp(server, key, '/v1/metrics', {
    resourceMetrics: [
      {
        resource: otlpResource('ui-agent'),
        scopeMetrics: [
          {
            scope,
            metrics: [
              {
                name: 'ui.tied.points',
                unit: '1',
                gauge: { dataPoints: Array.from({ length: total }, () => ({ timeUnixNano: nanos(at), asInt: '42' })) }
              }
            ]
          }
        ]
      }
    ]
  });
  await exportOtlp(server, key, '/v1/logs', {
    resourceLogs: [
      {
        resource: otlpResource('ui-agent'),
        scopeLogs: [
          {
            scope,
            logRecords: Array.from({ length: total }, () => ({
              timeUnixNano: nanos(at),
              observedTimeUnixNano: nanos(at),
              severityNumber: 9,
              severityText: 'INFO',
              body: { stringValue: 'identical tied log' }
            }))
          }
        ]
      }
    ]
  });
  server.flushBifrost();

  const context = { executor: nodeExecutor(WyrdClient.connect({ credential: key })), range: TIED_RANGE };
  await vi.waitFor(async () => expect(rowsOf(await loadRecordTable({ signal: 'metrics' }, context))?.rows.rows).toHaveLength(50), { timeout: 30_000 });
  await vi.waitFor(async () => expect(rowsOf(await loadRecordTable({ signal: 'logs' }, context))?.rows.rows).toHaveLength(50), { timeout: 30_000 });

  const walkSignal = async (signal: 'metrics' | 'logs') => {
    const forwardPages: ReturnType<typeof rowsOf>[] = [];
    let after: ReturnType<typeof cursorOf>;
    while (true) {
      const page = rowsOf(await loadRecordTable({ signal, ...(after ? { after } : {}) }, context));
      expect(page).toBeDefined();
      forwardPages.push(page);
      if (!page?.page?.older) break;
      after = cursorOf(page.page.older);
    }
    const forwardIds = forwardPages.flatMap((page) => columnOf(page, 'wyrd_row_id').map(String));
    expect(forwardPages.map((page) => page?.rows.rows.length)).toEqual([50, 50, 20]);
    expect(forwardIds).toHaveLength(total);
    expect(new Set(forwardIds).size).toBe(total);

    const backwardPages: ReturnType<typeof rowsOf>[] = [forwardPages.at(-1)];
    let before = cursorOf(forwardPages.at(-1)?.page?.newer);
    while (before) {
      const page = rowsOf(await loadRecordTable({ signal, before }, context));
      expect(page).toBeDefined();
      backwardPages.unshift(page);
      before = cursorOf(page?.page?.newer);
    }
    const backwardIds = backwardPages.flatMap((page) => columnOf(page, 'wyrd_row_id').map(String));
    expect(backwardIds).toEqual(forwardIds);
    return { forwardPages, forwardIds };
  };

  await walkSignal('metrics');
  const walkedLogs = await walkSignal('logs');
  const allLogs = walkedLogs.forwardPages.flatMap((page) =>
    columnOf(page, 'time_unix_nano').map((time, index) => ({
      time_unix_nano: String(time),
      wyrd_row_id: String(columnOf(page, 'wyrd_row_id')[index])
    }))
  );
  for (const index of [0, 49, 50, 99, 100, total - 1]) {
    const detail = await loadRecordDetail({ log: allLogs[index] }, context);
    expect(detail.result.state).toBe('populated');
    if (detail.result.state === 'populated') {
      expect(detail.result.data.rows).toHaveLength(1);
    }
  }
});

/** One analytical read as the UI issues it. */
type Read = { readonly sql: string; readonly params: readonly unknown[] };

/** The audited original read `id`, test-only reference SQL, rebound to the fixture's range and `bucket`. */
function originalRead(id: string, bucket: string, range: { from: string; to: string } = RANGE): Read {
  const audit = JSON.parse(readFileSync(join(process.cwd(), '../../../../changes/active/verification-workflow-ui/design/query-audit/queries.json'), 'utf8')) as { queries: (Read & { id: string })[] };
  const found = audit.queries.find((each) => each.id === id);
  if (!found) throw new Error(`no audited query ${id}`);
  const rest = found.params.slice(2).map((param, index) => (index === 0 && /^\d+ \w+$/.test(String(param)) ? bucket : param));
  return { sql: found.sql, params: [range.from, range.to, ...rest] };
}

/** Run a page's reads together, as the page does, timing the batch from submission to its last terminal. */
async function readAll(executor: Executor, reads: readonly Read[]): Promise<{ elapsed: number; values: QueryResult[] }> {
  const started = performance.now();
  const results = await executor.run(reads.map((read) => ({ op: 'bifrost.query', sql: read.sql, params: [...read.params] }) as WireRequest));
  const elapsed = performance.now() - started;
  return {
    elapsed,
    values: results.map((result, index) => {
      if (!result.ok) throw new Error(`${reads[index].sql}: ${JSON.stringify(result.problem)}`);
      return result.value as QueryResult;
    })
  };
}

/**
 * The executed work of `reads`, one `EXPLAIN ANALYZE` at a time: scan operators,
 * the rows they emitted, summed operator `elapsed_compute` and spills. Missing
 * metrics count nothing; summed compute is not wall time.
 */
async function executedWork(executor: Executor, reads: readonly Read[]) {
  const work = { statements: reads.length, scans: 0, scanned: 0, compute_ms: 0, spills: 0 };
  const MS: Record<string, number> = { ns: 1e-6, µs: 1e-3, us: 1e-3, ms: 1, s: 1e3 };
  for (const read of reads) {
    const { values } = await readAll(executor, [{ sql: `EXPLAIN ANALYZE ${read.sql}`, params: read.params }]);
    for (const line of values[0].rows.flatMap((row) => String(row[1]).split('\n'))) {
      const count = (name: string) => Number(line.match(new RegExp(`${name}=([0-9.]+)`))?.[1] ?? 0);
      const timed = line.match(/elapsed_compute=([0-9.]+)(ns|µs|us|ms|s)/);
      if (/(DataSource|Scan|Memtable|Parquet)\w*Exec/.test(line)) {
        work.scans += 1;
        work.scanned += count('output_rows');
      }
      if (timed) work.compute_ms += Number(timed[1]) * MS[timed[2]];
      work.spills += count('spill_count');
    }
  }
  return { ...work, compute_ms: Math.round(work.compute_ms * 1000) / 1000 };
}

/** Add bundle comparisons to the diagnostic report, kept only where the run names a file. */
function recordDiagnostics(bundles: Record<string, unknown>) {
  const path = process.env.WYRD_QUERY_DIAGNOSTICS;
  if (!path) return;
  const kept = existsSync(path) ? (JSON.parse(readFileSync(path, 'utf8')) as Record<string, unknown>) : {};
  writeFileSync(path, JSON.stringify({ ...kept, ...bundles }, null, 2));
}

/** Rows as sorted JSON, compared as a multiset. */
const multiset = (rows: readonly (readonly unknown[])[]) => rows.map((row) => JSON.stringify(row)).sort();

/** The bucket (`whole` 0) or range (`whole` 1) rows of a grouping-set read, keeping `names`. */
const wholeRows = (result: QueryResult, whole: number, names: readonly string[]) =>
  result.rows.filter((row) => Number(row[0]) === whole).map((row) => names.map((name) => row[result.columns.findIndex((column) => column.name === name)]));

test('consolidated Observe bundles return the original results; EXPLAIN ANALYZE compares their work', async ({ server }) => {
  const key = server.bootstrapServiceInTenant(server.seedTenant('ui-consolidated'), ['admin'], 'ui-consolidated-admin');
  await seedSignals(server, key, { trace: '4bf92f3577b34da6a3ce929d0e0e4736', service: 'ui-agent' });
  await seedPopulated(server, key);
  const run = nodeExecutor(WyrdClient.connect({ credential: key }));
  const bucket = '15 minutes';
  const original = (id: string) => originalRead(id, bucket);
  const report: Record<string, unknown> = {};

  // Traces: the five overview reads and each opened facet are plain reads that answer what the audited originals did.
  const facetColumns = ['service_name', 'name', 'status_code', 'http_response_status_code', 'gen_ai_operation_name'];
  const traceOriginal = [...['trace-spans', 'trace-errors', 'trace-duration', 'trace-totals', 'trace-durations'].map(original), ...facetColumns.map((column) => original(`trace-facet-${column}`))];
  const overview = traceOverviewQueries({}, RANGE, bucket);
  const traceNew = [overview.spans, overview.errors, overview.duration, overview.totals, overview.durations, ...facetColumns.map((column) => facetQuery(column, { signal: 'traces', facets: facetColumns }, RANGE))];
  const [before, after] = [await readAll(run, traceOriginal), await readAll(run, traceNew)];
  for (const index of [0, 1, 2]) expect(multiset(after.values[index].rows)).toEqual(multiset(before.values[index].rows));
  // Distinct traces are estimates; at this size they equal the exact counts.
  expect([...after.values[3].rows[0], ...after.values[4].rows[0]].map(Number)).toEqual([...before.values[3].rows[0], ...before.values[4].rows[0]].map(Number));
  // Independent fixture facts: seventeen spans of fifteen traces, one span an error.
  expect(before.values[3].rows[0].slice(0, 3)).toEqual([17, 15, 1]);
  const traceFacets = after.values.slice(5).map((values) => values.rows.map(([value, n]) => [value, Number(n)]));
  facetColumns.forEach((column, index) => expect(multiset(traceFacets[index]), column).toEqual(multiset(before.values[5 + index].rows)));
  // Each facet keeps its own first ten values plus the eleventh, by trace count then value; an empty value ranks by its count.
  const ten = (prefix: string, from = 0) => Array.from({ length: 10 }, (_, n) => [`${prefix}-${String(n + from).padStart(2, '0')}`, 1]);
  const [services, names, , statuses, operations] = traceFacets;
  expect(services).toEqual([['svc-00', 2], ...ten('svc', 1)]);
  expect(names).toEqual([['chat ranker', 1], ['execute_tool search', 1], ['invoke_agent support', 1], ...ten('op').slice(0, 8)]);
  expect(statuses).toEqual([[null, 2], ...Array.from({ length: 10 }, (_, n) => [200 + n, 1])]);
  expect(operations).toEqual([[null, 3], ...ten('gen')]);
  report.traces = { original: { ...(await executedWork(run, traceOriginal)), elapsed_ms: Math.round(before.elapsed) }, plain: { ...(await executedWork(run, traceNew)), elapsed_ms: Math.round(after.elapsed) } };

  // Logs facets: each opened facet is its own read, as the original was.
  const logColumns = ['severity_text', 'service_name', 'event_name', 'exception_type'];
  const logOriginal = logColumns.map((column) => original(`logs-facet-${column}`));
  const logNew = logColumns.map((column) => facetQuery(column, { signal: 'logs', facets: logColumns }, RANGE));
  const [logBefore, logAfter] = [await readAll(run, logOriginal), await readAll(run, logNew)];
  // Severity also carries its number.
  logColumns.forEach((column, index) => expect(multiset(logAfter.values[index].rows), column).toEqual(multiset(logBefore.values[index].rows)));
  const [severities, logServices, events, exceptions] = logAfter.values.map((values) => values.rows);
  expect(severities).toEqual([['INFO', 14, 9], ['ERROR', 1, 17]]);
  expect(logServices).toEqual([['svc-00', 2], ...ten('svc', 1)]);
  expect(events).toEqual([[null, 2], ...ten('event')]);
  expect(exceptions).toEqual([[null, 2], ...ten('Err')]);
  report.logs = { original: { ...(await executedWork(run, logOriginal)), elapsed_ms: Math.round(logBefore.elapsed) }, plain: { ...(await executedWork(run, logNew)), elapsed_ms: Math.round(logAfter.elapsed) } };

  // The stat strip: a total and a bucket read per stat were one read per population.
  const stats = ['traces', 'spans', 'errors', 'duration_p95', 'invocations', 'logs', 'log_errors', 'tokens', 'calls', 'cost'] as const;
  const statOriginal = stats.flatMap((stat) => [original(`stat-${stat}-total`), original(`stat-${stat}-buckets`)]);
  const statNew = statQueries({ stats: [...stats] }, RANGE, bucket);
  const [statBefore, statAfter] = [await readAll(run, statOriginal), await readAll(run, statNew)];
  stats.forEach((stat, index) => {
    const at = statNew.findIndex((plan) => plan.stats.includes(index));
    const currency = stat === 'cost' ? ['currency'] : [];
    expect(multiset(wholeRows(statAfter.values[at], 1, [`s${index}`, ...currency])), `${stat} total`).toEqual(multiset(statBefore.values[index * 2].rows));
  });
  // Every stat's loaded series is its original bucket read: the error stats record one bucket, the counts two.
  const loaded = await loadStatStrip({ stats: [...stats] }, { executor: run, range: RANGE });
  expect(loaded.result.state, JSON.stringify(loaded.result)).toBe('populated');
  const strip = loaded.result.state === 'populated' ? loaded.result.data.stats : [];
  const loadedOriginal = await readAll(run, stats.map((stat) => originalRead(`stat-${stat}-buckets`, bucketFor(RANGE))));
  stats.forEach((stat, index) => expect(strip[index].series.rows, `${stat} buckets`).toEqual(loadedOriginal.values[index].rows));
  expect(strip.map(({ series }) => series.rows.length)).toEqual([2, 2, 1, 2, 1, 2, 1, 0, 0, 0]);
  // One recorded error bucket draws no trend line; the counts over both buckets draw one.
  const view = render(StatStrip, loaded);
  for (const [label, line] of [['Error spans', false], ['Error logs', false], ['Agent invocations', false], ['Spans', true], ['Log records', true]] as const)
    expect(view.getByRole('img', { name: `${label} per bucket` }).querySelector('polyline') !== null, label).toBe(line);
  view.unmount();
  report.statstrip = { original: { ...(await executedWork(run, statOriginal)), elapsed_ms: Math.round(statBefore.elapsed) }, consolidated: { ...(await executedWork(run, statNew)), elapsed_ms: Math.round(statAfter.elapsed) } };
  // The plan comparison is diagnostic evidence, kept only where the run names a file.
  recordDiagnostics(report);
});

/** A gateway whose upstream reports five input and three output tokens, except for `gpt-4o-nano`, which reports no usage. */
const metered = serverTest({
  perTest: true,
  provider: ({ body }) => {
    const reply = judgeReply('ok');
    if (!body.includes('gpt-4o-nano')) return reply;
    const { usage: _, ...unmetered } = reply.body as Record<string, unknown>;
    return { ...reply, body: unmetered };
  }
});

metered('gateway usage stats count tokens apart from calls and never add currencies', async ({ server }) => {
  const client = WyrdClient.connect();
  await configureGateway(client);
  const gateway = await Gateway.connect({ client });
  await gateway.putCapturePolicy({ mode: 'metadata', payload_fields: [] });
  const priced = (model: string, currency: string, input: string, output: string) => ({
    model: { deployment: 'openai', model },
    version: `${model}-v1`,
    currency,
    effective_at: '2020-01-01T00:00:00Z',
    active: true,
    rates: [
      { dimension: 'input_tokens', unit: '1m_tokens', price: input },
      { dimension: 'output_tokens', unit: '1m_tokens', price: output }
    ]
  });
  const call = async (model: string) => {
    const answered = await client.httpAuth(`${server.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: `openai/${model}`, messages: [{ role: 'user', content: 'hi' }] })
    });
    expect(answered.status, await answered.clone().text()).toBe(200);
  };
  // Active pricing has one currency at a time: one EUR call, then, repriced in USD, two USD calls and one unpriced call reporting no tokens.
  const govern = (pricing: ReturnType<typeof priced>[]) => gateway.putGovernancePolicy({ limits: [], budgets: [], unknown_cost: 'allow_unpriced', pricing });
  await govern([priced('gpt-4o-mini', 'EUR', '1', '4')]);
  await call('gpt-4o-mini');
  await govern([priced('gpt-4o', 'USD', '2', '8')]);
  for (const model of ['gpt-4o', 'gpt-4o', 'gpt-4o-nano']) await call(model);
  server.flushBifrost();
  const hour = 3_600_000;
  const now = Math.floor(Date.now() / hour) * hour;
  const range = { from: new Date(now - hour).toISOString(), to: new Date(now + 2 * hour).toISOString() };
  const run = nodeExecutor(client);
  const stats = ['tokens', 'calls', 'cost'] as const;
  const loaded = await loadStatStrip({ stats: [...stats] }, { executor: run, range });
  expect(loaded.result.state, JSON.stringify(loaded.result)).toBe('populated');
  const strip = loaded.result.state === 'populated' ? loaded.result.data.stats : [];
  // Independent facts: eight tokens for each of three metered calls; four calls; 2·5 + 8·3 per million USD twice, 1·5 + 4·3 per million EUR once.
  expect(strip.map(({ total }) => total.rows.map((row) => row.map(String)))).toEqual([[['24']], [['4']], [['0.000017', 'EUR'], ['0.000068', 'USD']]]);
  // Totals and buckets equal the original per-stat reads.
  const original = await readAll(run, stats.flatMap((stat) => [originalRead(`stat-${stat}-total`, bucketFor(range), range), originalRead(`stat-${stat}-buckets`, bucketFor(range), range)]));
  stats.forEach((stat, index) => {
    expect(multiset(strip[index].total.rows), `${stat} total`).toEqual(multiset(original.values[index * 2].rows));
    // The original orders buckets by time alone, so currencies within one bucket compare as a multiset.
    expect(multiset(strip[index].series.rows), `${stat} buckets`).toEqual(multiset(original.values[index * 2 + 1].rows));
  });
  // The strip shows each currency's own amount, never their sum.
  const view = render(StatStrip, loaded);
  expect([...view.container.querySelectorAll('.value')].map((each) => each.textContent)).toEqual(['24', '4', '0.000017 EUR', '0.000068 USD']);
  view.unmount();
});

/** Every section of a loaded Overview, settled, and the Bifrost reads that loading issued. */
async function settledOverview(input: Parameters<typeof loadObserveOverview>[0], context: Parameters<typeof loadObserveOverview>[1]) {
  const reads: WireRequest[] = [];
  const counted = { ...context, executor: { run: ((batch, signal) => (reads.push(...batch), context.executor.run(batch, signal))) as typeof context.executor.run } };
  const loaded = loadObserveOverview(input, counted);
  const [requests, errorRate, latency, totals, logTotals, services, serviceCount, failures, serviceChoices, environmentChoices] = await Promise.all([
    loaded.requests,
    loaded.errorRate,
    loaded.latency,
    loaded.totals,
    loaded.logTotals,
    loaded.services,
    loaded.serviceCount,
    loaded.failures,
    loaded.choices.services,
    loaded.choices.environments
  ]);
  return { reads, requests, errorRate, latency, totals, logTotals, services, serviceCount, failures, choices: { services: serviceChoices, environments: environmentChoices } };
}

/** The `names` cells of every row of a populated section. */
function overviewCells(result: { state: string; data?: QueryResult }, ...names: string[]) {
  expect(result.state, JSON.stringify(result)).toBe('populated');
  const index = names.map((name) => result.data!.columns.findIndex((column) => column.name === name));
  return result.data!.rows.map((row) => index.map((at) => row[at]));
}

test('Overview counts each observed root once and each Service its own entry spans', async ({ server }) => {
  const key = server.bootstrapServiceInTenant(server.seedTenant('ui-overview'), ['admin'], 'ui-overview-admin');
  await seedOverview(server, key);
  const context = { executor: nodeExecutor(WyrdClient.connect({ credential: key })), range: OVERVIEW_RANGE };
  const cells = overviewCells;
  // ten observed roots, not the 29 spans their traces hold nor the retried export's copy.
  await vi.waitFor(async () => expect(cells(await loadObserveOverview({}, context).totals, 'requests')).toEqual([[10]]), { timeout: 30_000 });
  const all = await settledOverview({}, context);
  // Ten plain Bifrost reads, one per section, chart, count and selector.
  expect(all.reads.map((read) => read.op)).toEqual(Array(10).fill('bifrost.query'));
  // errors and latency come from the same roots; pooled p50 is the 100 ms most roots took, never a mean of medians.
  expect(cells(all.totals, 'requests', 'errors', 'error_rate', 'p50_ms')).toEqual([[10, 2, 20, 100]]);
  // Buckets start at the range start: 01:00 and 03:00 are whole 15-minute buckets from 00:00.
  expect(cells(all.requests.result, 'at', 'environment', 'requests')).toEqual([
    [expect.stringMatching(/^2026-10-20T01:00:00/), 'production', 9],
    [expect.stringMatching(/^2026-10-20T03:00:00/), 'staging', 1]
  ]);
  expect(cells(all.errorRate.result, 'error_rate').map(([rate]) => Number(rate).toFixed(2))).toEqual(['11.11', '100.00']);
  expect(cells(all.latency.result, 'p50', 'p95')).toEqual([[100, 100], [1000, 1000]]);
  // Each Service counts its own entry spans, highest error rate first: checkout its roots, inventory the server spans it answered, never checkout's internal span.
  expect(cells(all.services, 'service_name', 'service_version', 'deployment_environment', 'requests', 'errors')).toEqual([
    ['checkout', 'v1.1.0', 'staging', 1, 1],
    ['checkout', '1.0.0', 'production', 9, 1],
    ['inventory', 'v3.2.0', 'production', 9, 0]
  ]);
  expect(cells(all.services, 'error_rate').map(([rate]) => Number(rate).toFixed(2))).toEqual(['100.00', '11.11', '0.00']);
  // checkout in two versions and environments is one traced Service.
  expect(cells(all.serviceCount, 'services')).toEqual([[2]]);
  expect(cells(all.logTotals, 'error_logs', 'records')).toEqual([[1, 2]]);
  expect(cells(all.failures, 'trace_id', 'service_name', 'status_message')).toEqual([
    [`${'e'.repeat(30)}09`, 'checkout', 'failed POST /checkout'],
    [`${'e'.repeat(30)}08`, 'checkout', 'failed POST /checkout']
  ]);
  // The choices stay the whole range's traced Services and environments, whatever the selection.
  const staging = await settledOverview({ environment: 'staging' }, context);
  expect(cells(staging.totals, 'requests', 'errors', 'p50_ms')).toEqual([[1, 1, 1000]]);
  expect(cells(staging.services, 'service_name', 'deployment_environment')).toEqual([['checkout', 'staging']]);
  expect(cells(staging.serviceCount, 'services')).toEqual([[1]]);
  expect(staging.logTotals.state).toBe('empty');
  expect(cells(staging.choices.services, 'service_name')).toEqual([['checkout'], ['inventory']]);
  expect(cells(staging.choices.environments, 'deployment_environment')).toEqual([['production'], ['staging']]);
  // A Service that starts no trace has requests of its own and no roots.
  const inventory = await settledOverview({ service: 'inventory' }, context);
  expect(inventory.totals.state).toBe('empty');
  expect(cells(inventory.services, 'service_name', 'requests')).toEqual([['inventory', 9]]);
  expect(cells(inventory.serviceCount, 'services')).toEqual([[1]]);
  // Another tenant's principal reads none of it: its Service count is a counted zero.
  const other = server.bootstrapServiceInTenant(server.seedTenant('ui-overview-other'), ['admin'], 'ui-overview-other-admin');
  const foreign = await settledOverview({}, { ...context, executor: nodeExecutor(WyrdClient.connect({ credential: other })) });
  expect([foreign.totals.state, foreign.services.state, foreign.logTotals.state, foreign.failures.state, foreign.choices.services.state]).toEqual(['empty', 'empty', 'empty', 'empty', 'empty']);
  expect(cells(foreign.serviceCount, 'services')).toEqual([[0]]);
  expect(foreign.reads).toHaveLength(10);
});

test('Overview percentiles approximate their own roots, and its twelve-row preview never caps the Service count', async ({ server }) => {
  const key = server.bootstrapServiceInTenant(server.seedTenant('ui-overview-scale'), ['admin'], 'ui-overview-scale-admin');
  const resource = (service: string, version: string, environment: string) => ({
    attributes: [
      { key: 'service.name', value: { stringValue: service } },
      { key: 'service.version', value: { stringValue: version } },
      { key: 'deployment.environment', value: { stringValue: environment } }
    ]
  });
  const scope = { name: 'wyrd-ui-overview-scale' };
  /** One span of `ms` milliseconds, `step` quarter-seconds after `at`, failing when `failing`. */
  const span = (n: number, at: string, step: number, ms: number, failing: boolean, parent?: string) => {
    const start = BigInt(Date.parse(at) + step * 250) * 1_000_000n;
    return {
      traceId: `f${n.toString(16).padStart(31, '0')}`,
      spanId: `f${n.toString(16).padStart(15, '0')}`,
      ...(parent ? { parentSpanId: parent } : {}),
      name: 'GET /',
      kind: 2,
      startTimeUnixNano: String(start),
      endTimeUnixNano: String(start + BigInt(ms) * 1_000_000n),
      status: { code: failing ? 2 : 1 }
    };
  };
  // Unequal root populations: 120 fast roots at 01:00, a quarter failing; 80 slow roots at 03:00, every tenth failing; fast 2.0.0 in staging, two roots, one failing.
  type Seeded = { name: string; version: string; environment: string; ms: number; failing: boolean; root: boolean; bucket?: number };
  const seeded: Seeded[] = [
    ...Array.from({ length: 120 }, (_, n) => ({ name: 'fast', version: '1.0.0', environment: 'production', ms: 5 + ((n * 37) % 190), failing: n % 4 === 0, root: true, bucket: 0 })),
    ...Array.from({ length: 80 }, (_, n) => ({ name: 'slow', version: '1.0.0', environment: 'production', ms: 200 + ((n * 53) % 1700), failing: n % 10 === 0, root: true, bucket: 1 })),
    ...[40, 900].map((ms, n) => ({ name: 'fast', version: '2.0.0', environment: 'staging', ms, failing: n === 1, root: true, bucket: 2 })),
    // 13 more Services, named like real workers, each answering one server span inside a trace it does not start; every third fails.
    ...Array.from({ length: 13 }, (_, n) => ({ name: `payments-reconciliation-worker-${String(n).padStart(2, '0')}`, version: '1.0.0', environment: 'production', ms: 5, failing: n % 3 === 0, root: false }))
  ];
  const at = ['2026-10-20T01:00:00Z', '2026-10-20T03:00:00Z', '2026-10-20T04:00:00Z'];
  const groups = Map.groupBy(seeded.map((each, n) => ({ ...each, n })), (each) => JSON.stringify([each.name, each.version, each.environment]));
  await exportOtlp(server, key, '/v1/traces', {
    resourceSpans: [...groups.entries()].map(([identity, spans]) => {
      const [name, version, environment] = JSON.parse(identity) as string[];
      return { resource: resource(name, version, environment), scopeSpans: [{ scope, spans: spans.map((each) => span(each.n, each.root ? at[each.bucket!] : '2026-10-20T02:00:00Z', each.n, each.ms, each.failing, each.root ? undefined : 'a000000000000001')) }] };
    })
  });
  server.flushBifrost();

  const context = { executor: nodeExecutor(WyrdClient.connect({ credential: key })), range: OVERVIEW_RANGE };
  const cells = overviewCells;
  const roots = seeded.filter((each) => each.root);
  await vi.waitFor(async () => expect(cells(await loadObserveOverview({}, context).totals, 'requests')).toEqual([[roots.length]]), { timeout: 30_000 });
  const all = await settledOverview({}, context);
  // The same ten reads at 202 roots and 16 Service versions as at ten roots and three.
  expect(all.reads.map((read) => read.op)).toEqual(Array(10).fill('bifrost.query'));

  // Continuous percentiles of the seeded durations, interpolated between the two nearest.
  const exact = (values: readonly number[], share: number) => {
    const sorted = [...values].sort((a, b) => a - b);
    const rank = share * (sorted.length - 1);
    return sorted[Math.floor(rank)] + (sorted[Math.ceil(rank)] - sorted[Math.floor(rank)]) * (rank - Math.floor(rank));
  };
  /**
   * An approximate percentile of a population of twenty or more stays within
   * 5% of the exact one of that same population, never a mean of other
   * buckets'; of a smaller one, it is still one of the population's own
   * durations' span, not a zero or an interpolation outside it.
   */
  const errors: number[] = [];
  const near = (value: unknown, values: readonly number[], share: number) => {
    if (values.length < 20) {
      expect(Number(value)).toBeGreaterThanOrEqual(Math.min(...values));
      expect(Number(value)).toBeLessThanOrEqual(Math.max(...values));
      return;
    }
    const truth = exact(values, share);
    const error = Math.abs(Number(value) - truth) / truth;
    errors.push(error);
    expect(error, `${value} against ${truth}`).toBeLessThanOrEqual(0.05);
  };
  const [[p50, p95]] = cells(all.totals, 'p50_ms', 'p95_ms');
  near(p50, roots.map((each) => each.ms), 0.5);
  near(p95, roots.map((each) => each.ms), 0.95);
  const buckets = cells(all.latency.result, 'at', 'p50', 'p95');
  expect(buckets.map(([bucket]) => String(bucket).slice(0, 19))).toEqual(at.map((each) => each.slice(0, 19)));
  buckets.forEach(([, bucketP50, bucketP95], index) => {
    const own = roots.filter((each) => each.bucket === index).map((each) => each.ms);
    near(bucketP50, own, 0.5);
    near(bucketP95, own, 0.95);
  });

  // The preview is the twelve Service versions of highest error rate, then by name, version and environment.
  const expected = [...groups.entries()]
    .map(([identity, spans]) => {
      const failing = spans.filter((each) => each.failing).length;
      return { identity: JSON.parse(identity) as string[], requests: spans.length, errors: failing, rate: (failing * 100) / spans.length, durations: spans.map((each) => each.ms) };
    })
    .sort((a, b) => b.rate - a.rate || a.identity.join('\0').localeCompare(b.identity.join('\0')));
  expect(expected.length).toBeGreaterThan(OVERVIEW_SERVICES);
  const preview = cells(all.services, 'service_name', 'service_version', 'deployment_environment', 'requests', 'errors');
  expect(preview).toEqual(expected.slice(0, OVERVIEW_SERVICES).map((each) => [...each.identity, each.requests, each.errors]));
  // Each listed Service's p95 approximates its own entry spans.
  cells(all.services, 'p95_ms').forEach(([value], index) => near(value, expected[index].durations, 0.95));
  // Fifteen distinct names, past the twelve-row preview: fast in two versions and environments counts once.
  expect(cells(all.serviceCount, 'services')).toEqual([[new Set(seeded.map((each) => each.name)).size]]);
  expect(new Set(seeded.map((each) => each.name)).size).toBe(15);
  // A selection narrows the count and the preview together.
  const staging = await settledOverview({ environment: 'staging' }, context);
  expect(cells(staging.serviceCount, 'services')).toEqual([[1]]);
  expect(cells(staging.services, 'service_name', 'service_version', 'requests', 'errors')).toEqual([['fast', '2.0.0', 2, 1]]);
  const last = `payments-reconciliation-worker-12`;
  const chosen = await settledOverview({ service: last }, context);
  expect(cells(chosen.services, 'service_name', 'requests')).toEqual([[last, 1]]);
  expect(cells(chosen.serviceCount, 'services')).toEqual([[1]]);
  expect(chosen.reads).toHaveLength(10);
  // The saved copy's Latency panel reruns the chart's own SQL.
  expect(JSON.stringify(overviewDashboard({ last: '24h' }, OVERVIEW_RANGE).definition)).toContain(JSON.stringify(all.latency.executed!.sql));
  if (process.env.WYRD_QUERY_DIAGNOSTICS) writeFileSync(process.env.WYRD_QUERY_DIAGNOSTICS, JSON.stringify({ max_relative_error: Math.max(...errors), errors }, null, 2));
});

/** An assistant whose upstream reports five input and three output tokens, except for `gpt-4o-nano`, which reports no usage. */
const owned = assistantTest({
  perTest: true,
  judge: ({ body }) => {
    const reply = judgeReply(AGREES);
    if (!body.includes('gpt-4o-nano')) return reply;
    const { usage: _, ...unmetered } = reply.body as Record<string, unknown>;
    return { ...reply, body: unmetered };
  }
});

owned('a Service reads its exact root-span p95, and its Gateway calls, tokens and cost per currency in one scan', async ({ server, assistant }) => {
  const { readServiceTelemetry } = await import('$lib/overview');
  const admin = WyrdClient.connect();
  const agent = (await (await Cards.connect()).get(assistant.agent)).metadata.uid as string;
  const workload = WyrdClient.connect({ serverUrl: server.baseUrl, credential: assistant.key }).forWorkload(assistant.service.uid);

  // Twenty root spans naming the agent, lasting 1 to 20 ms: the exact p95 interpolates to 19.05 ms.
  const token = await workload.accessToken();
  const start = BigInt(Date.now() - 60_000) * 1_000_000n;
  const trace = crypto.randomUUID().replaceAll('-', '');
  const spans = Array.from({ length: 20 }, (_, index) => ({
    traceId: trace,
    spanId: (index + 1).toString(16).padStart(16, '0'),
    name: 'invoke_agent assistant',
    kind: 1,
    startTimeUnixNano: String(start),
    endTimeUnixNano: String(start + BigInt(index + 1) * 1_000_000n),
    status: { code: 0 },
    attributes: [{ key: 'wyrd.card_uid', value: { stringValue: agent } }]
  }));
  const exported = await fetch(new URL('/v1/traces', server.baseUrl), {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-wyrd-access-token': `Bearer ${token}` },
    body: JSON.stringify({ resourceSpans: [{ resource: { attributes: [] }, scopeSpans: [{ scope: { name: 'wyrd-ui-exact' }, spans }] }] })
  });
  expect(exported.status, await exported.clone().text()).toBe(200);

  // One EUR call, then, repriced in USD, two USD calls and one unpriced call reporting no usage, all run as the Service.
  await configureGateway(admin);
  const gateway = await Gateway.connect({ client: admin });
  await gateway.putCapturePolicy({ mode: 'metadata', payload_fields: [] });
  const priced = (model: string, currency: string, input: string, output: string) => ({
    model: { deployment: 'openai', model },
    version: `${model}-v1`,
    currency,
    effective_at: '2020-01-01T00:00:00Z',
    active: true,
    rates: [
      { dimension: 'input_tokens', unit: '1m_tokens', price: input },
      { dimension: 'output_tokens', unit: '1m_tokens', price: output }
    ]
  });
  const call = async (model: string) => {
    const answered = await workload.httpAuth(`${server.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: `openai/${model}`, messages: [{ role: 'user', content: 'hi' }] })
    });
    expect(answered.status, await answered.clone().text()).toBe(200);
  };
  const govern = (pricing: ReturnType<typeof priced>[]) => gateway.putGovernancePolicy({ limits: [], budgets: [], unknown_cost: 'allow_unpriced', pricing });
  await govern([priced('gpt-4o-mini', 'EUR', '1', '4')]);
  await call('gpt-4o-mini');
  await govern([priced('gpt-4o', 'USD', '2', '8')]);
  for (const model of ['gpt-4o', 'gpt-4o', 'gpt-4o-nano']) await call(model);
  server.flushBifrost();

  const hour = 3_600_000;
  const now = Math.floor(Date.now() / hour) * hour;
  const range = { from: new Date(now - hour).toISOString(), to: new Date(now + 2 * hour).toISOString() };
  const telemetry = await readServiceTelemetry({ executor: nodeExecutor(admin) }, range, assistant.service.uid);
  expect(telemetry.spans.state, JSON.stringify(telemetry.spans)).toBe('populated');
  const recorded = telemetry.spans.state === 'populated' ? telemetry.spans.data.bySubject.get(agent) : undefined;
  expect(recorded).toMatchObject({ spans: 20, requests: 20, errors: 0 });
  expect(recorded?.rootP95).toBeCloseTo(19_050_000, 0);
  expect(recorded?.p95).toBeCloseTo(19_050_000, 0);
  // Independent facts: four calls, the unmetered one counted once; eight tokens for each of three metered calls,
  // two usage entries each; 1·5 + 4·3 per million EUR once and 2·5 + 8·3 per million USD twice, never added together.
  expect(telemetry.gateway.state, JSON.stringify(telemetry.gateway)).toBe('populated');
  const use = telemetry.gateway.state === 'populated' ? telemetry.gateway.data.service : undefined;
  expect(use?.calls).toBe(4);
  expect(Number(use?.tokens)).toBe(24);
  expect(use?.cost.map((each) => [Number(each.amount), each.currency]).sort()).toEqual([[0.000017, 'EUR'], [0.000068, 'USD']]);
});

test('TASK-004: Metrics run the approved calculation of the selected meaning and view', async ({ server }) => {
  // One hour resolves to 15-second steps over a 60-second rate window, and gauges, levels and deltas to one-minute windows.
  const range = { from: '2026-10-19T04:00:00Z', to: '2026-10-19T05:00:00Z' };
  const iso = (ms: number) => new Date(ms).toISOString();
  const instant = parseInstant;
  const first = Date.parse('2026-10-19T03:59:00Z');
  /** The k-th sample instant: every 15 seconds from one rate window before the range through its end. */
  const tick = (k: number) => first + k * 15_000;
  const samples = Array.from({ length: 245 }, (_, k) => k);
  const route = (value: string) => [{ key: 'route', value: { stringValue: value } }];
  const point = (time: string, value: Record<string, unknown>) => ({ startTimeUnixNano: nanos('2026-10-19T03:00:00Z'), timeUnixNano: nanos(`2026-10-19T04:${time}Z`), ...value });
  const resource = (service: string, metrics: unknown[]) => ({ resource: { attributes: [{ key: 'service.name', value: { stringValue: service } }] }, scopeMetrics: [{ scope: { name: 'ui-math' }, metrics }] });
  const counter = (name: string, points: unknown[]) => ({ name, unit: '1', sum: { aggregationTemporality: 2, isMonotonic: true, dataPoints: points } });
  const histogram = (name: string, aggregationTemporality: number, dataPoints: unknown[]) => ({ name, unit: 's', histogram: { aggregationTemporality, dataPoints } });
  // A counter past 2^60 gaining 30 every 15 seconds: a restart under a new start at k=124, a smaller value under its start at k=164,
  // and a zero-duration restart marker at k=204. Each restart counts its whole new value, the marker nothing.
  const BASE = 2n ** 60n + 1n;
  const busy = samples.map((k) => {
    const [start, value] = k < 124 ? [nanos('2026-10-19T03:00:00Z'), BASE + 30n * BigInt(k)] : k < 164 ? [String(BigInt(tick(123)) * 1_000_000n), 30n * BigInt(k - 123)] : k < 204 ? [String(BigInt(tick(123)) * 1_000_000n), 30n * BigInt(k - 163)] : [String(BigInt(tick(204)) * 1_000_000n), 30n * BigInt(k - 204)];
    return { startTimeUnixNano: start, timeUnixNano: String(BigInt(tick(k)) * 1_000_000n), asInt: String(value) };
  });
  const quiet = samples.map((k) => ({ startTimeUnixNano: nanos('2026-10-19T03:00:00Z'), timeUnixNano: String(BigInt(tick(k)) * 1_000_000n), asInt: String(15 * k) }));
  // A cumulative histogram gaining one observation in each of two buckets and 3 in sum every 15 seconds: restarted at k=124, re-bucketed at k=184.
  // Bounds are part of a series' identity, so the re-bucketed points are a new series whose first point counts nothing.
  const layered = samples.map((k) => {
    const n = k < 124 ? k : k - 123;
    const start = k < 124 ? nanos('2026-10-19T03:00:00Z') : String(BigInt(tick(123)) * 1_000_000n);
    return { startTimeUnixNano: start, timeUnixNano: String(BigInt(tick(k)) * 1_000_000n), count: String(2 * n), sum: 3 * n, bucketCounts: [String(n), String(n)], explicitBounds: [k < 184 ? 1 : 2] };
  });
  const tenant = 'ui-metric-math';
  const key = server.bootstrapServiceInTenant(server.seedTenant(tenant), ['admin'], 'ui-metric-math-admin');
  await exportOtlp(server, key, '/v1/metrics', {
    resourceMetrics: [
      resource('api', [
        counter('m.counter', busy),
        // A gauge's last value in a window is kept exactly; a level's last values add up across series.
        { name: 'm.gauge', unit: '1', gauge: { dataPoints: [point('11:10', { asInt: '1' }), point('11:40', { asInt: '9007199254740993' })] } },
        { name: 'm.level', unit: '1', sum: { aggregationTemporality: 2, isMonotonic: false, dataPoints: [point('11:40', { asInt: '5', attributes: route('/a') })] } },
        { name: 'm.delta', unit: '1', sum: { aggregationTemporality: 1, isMonotonic: true, dataPoints: [point('11:10', { asInt: '3' }), point('11:40', { asInt: '4' })] } },
        // Twenty-one routes; the lexically last counted most.
        { name: 'm.routes', unit: '1', sum: { aggregationTemporality: 1, isMonotonic: true, dataPoints: Array.from({ length: 21 }, (_, index) => point('11:10', { asInt: index === 20 ? '50' : '1', attributes: route(`/r${String(index).padStart(2, '0')}`) })) } },
        // Delta buckets ≤ 1, 1–2 and > 2 in two steps, and one layout whose first bound is negative.
        histogram('h.delta', 1, [point('11:10', { count: '6', sum: 9, bucketCounts: ['2', '3', '1'], explicitBounds: [1, 2] }), point('11:40', { count: '4', sum: 8, bucketCounts: ['1', '1', '2'], explicitBounds: [1, 2] })]),
        histogram('h.negative', 1, [point('11:10', { count: '4', sum: -8, bucketCounts: ['4', '0', '0'], explicitBounds: [-1, 1] })]),
        histogram('h.cumulative', 2, layered),
        { name: 'm.summary', unit: 's', summary: { dataPoints: [point('11:10', { count: '1', sum: 1, quantileValues: [{ quantile: 0.5, value: 1 }] })] } }
      ]),
      resource('worker', [
        counter('m.counter', quiet),
        { name: 'm.gauge', unit: '1', gauge: { dataPoints: [point('11:30', { asInt: '3' })] } },
        { name: 'm.level', unit: '1', sum: { aggregationTemporality: 2, isMonotonic: false, dataPoints: [point('11:30', { asInt: '7' })] } }
      ])
    ]
  });
  server.flushBifrost();
  // Every statement and wave a load issues, as the executor sees them.
  const executor = nodeExecutor(WyrdClient.connect({ credential: key }));
  let waves: number[] = [];
  const context = { executor: { run: (requests, signal) => (waves.push(requests.length), executor.run(requests, signal)) } as Executor, range };
  const load = async (input: Omit<MetricInput, 'unit'> & { unit?: string }) => {
    waves = [];
    const loaded = await loadMetric({ unit: '1', ...input } as MetricInput, context);
    return { loaded, statements: waves.reduce((sum, each) => sum + each, 0), waves: waves.length };
  };
  const cells = (result: { state: string; data?: { columns: readonly { name: string }[]; rows: readonly (readonly unknown[])[] } }, ...names: string[]) => {
    expect(result.state, JSON.stringify(result)).toBe('populated');
    const index = names.map((name) => result.data!.columns.findIndex((column) => column.name === name));
    return result.data!.rows.map((row) => index.map((at) => row[at]));
  };
  const minute = '2026-10-19T04:11:00';
  const inMinute = (rows: unknown[][]) => rows.filter(([when]) => String(when).startsWith(minute)).map(([, ...rest]) => rest);
  const COUNTER = { metric: 'm.counter', type: 'sum', temporality: 2, monotonic: true } as const;

  // Cumulative counters: api's 2/s, 1.5/s while its marker's zero-duration interval sits inside the window, past 2^60 exactly, plus worker's 1/s.
  await vi.waitFor(async () => expect((await load(COUNTER)).loaded.chart.result.state).toBe('populated'), { timeout: 30_000 });
  const rate = await load(COUNTER);
  expect([rate.statements, rate.waves]).toEqual([1, 1]);
  expect(rate.loaded.resolution).toEqual({ step: 15, window: 60, refinable: true });
  const rates = cells(rate.loaded.chart.result, 'at', 'value');
  expect(rates).toHaveLength(241);
  const marker = ['04:50:00', '04:50:15', '04:50:30', '04:50:45'].map((time) => Date.parse(`2026-10-19T${time}Z`));
  expect(rates.map(([at, value]) => [iso(instant(at)), value])).toEqual(
    Array.from({ length: 241 }, (_, index) => Date.parse(range.from) + index * 15_000).map((at) => [iso(at), marker.includes(at) ? 2.5 : 3])
  );
  const [[latest, max, mean]] = cells(rate.loaded.summary!, 'latest', 'max', 'mean');
  expect([Number(latest), Number(max)]).toEqual([3, 3]);
  expect(Number(mean)).toBeCloseTo((237 * 3 + 4 * 2.5) / 241, 12);
  // Grouped, the selection reads first; each Service keeps its own rate.
  const services = await load({ ...COUNTER, by: ['service_name'] });
  expect([services.statements, services.waves]).toEqual([2, 2]);
  expect(cells(services.loaded.chart.result, 'at', 'service_name', 'value').filter(([at]) => instant(at) === Date.parse('2026-10-19T04:20:00Z')).map(([, ...rest]) => rest).sort()).toEqual([['api', 2], ['worker', 1]]);
  // Apart, the retained series' labels are one batch beside the chart.
  const apart = await load({ ...COUNTER, apart: true });
  expect([apart.statements, apart.waves]).toEqual([3, 2]);
  expect(new Set(cells(apart.loaded.chart.result, 'resource').map(([resource]) => JSON.parse(String(resource))['service.name']))).toEqual(new Set(['api', 'worker']));
  // The cadence probe measures 15-second exports in its first ten minutes; that leaves the step and window, so no refresh is owed.
  waves = [];
  expect(await loadMetricCadence({ ...COUNTER, unit: '1' }, context)).toEqual({ state: 'populated', data: { cadence: 15 } });
  expect(waves).toEqual([1]);
  expect(metricResolution(range, 15)).toEqual({ step: 15, window: 60 });
  // A 30-second cadence would align the step to 30 and widen the window to 120: the refresh reads the same statements.
  const refreshed = await load({ ...COUNTER, cadence: 30 });
  expect([refreshed.statements, refreshed.loaded.resolution]).toEqual([1, { step: 30, window: 120, refinable: true }]);
  expect(cells(refreshed.loaded.chart.result, 'value')).toHaveLength(121);

  // A gauge keeps each series' last value in a minute, then means across series exactly; max keeps the larger exactly.
  const gauge = await load({ metric: 'm.gauge', type: 'gauge' });
  expect([gauge.statements, gauge.waves]).toEqual([1, 1]);
  expect(inMinute(cells(gauge.loaded.chart.result, 'at', 'exact_value'))).toEqual([[expect.stringMatching(/^4503599627370498(\.0+)?$/)]]);
  expect(cells((await load({ metric: 'm.gauge', type: 'gauge', aggregation: 'max' })).loaded.chart.result, 'latest')).toEqual([[expect.stringMatching(/^9007199254740993(\.0+)?$/)]]);
  // A non-monotonic sum adds its series' levels; grouped by a key one series lacks, the unset group stays its own line.
  const LEVEL = { metric: 'm.level', type: 'sum', temporality: 2, monotonic: false } as const;
  expect(inMinute(cells((await load(LEVEL)).loaded.chart.result, 'at', 'value'))).toEqual([[12]]);
  const unset = await load({ ...LEVEL, by: ['attributes.route'] });
  expect(inMinute(cells(unset.loaded.chart.result, 'at', 'attributes.route', 'value'))).toEqual(expect.arrayContaining([['/a', 5], [null, 7]]));
  expect(inMinute(cells(unset.loaded.chart.result, 'at', 'attributes.route', 'value'))).toHaveLength(2);
  // A delta sum's increments add up per window, divided by its seconds.
  expect(inMinute(cells((await load({ metric: 'm.delta', type: 'sum', temporality: 1, monotonic: true })).loaded.chart.result, 'at', 'value'))).toEqual([[7 / 60]]);
  // More than twenty groups keep the first ten by measure, then key; the title says so.
  const routes = await load({ metric: 'm.routes', type: 'sum', temporality: 1, monotonic: true, by: ['attributes.route'] });
  expect([routes.statements, routes.waves]).toEqual([2, 2]);
  expect(new Set(cells(routes.loaded.chart.result, 'attributes.route').map(([value]) => value))).toEqual(new Set(['/r20', ...Array.from({ length: 9 }, (_, index) => `/r0${index}`)]));
  expect(routes.loaded.chart.input.title).toContain('the 10 largest of more than 20 groups');

  // Histogram Percentiles is the default: the mean of recorded sums and interpolated quantiles, an unbounded rank marked as a lower bound.
  const DELTA = { metric: 'h.delta', type: 'histogram', unit: 's', temporality: 1 } as const;
  const percentiles = await load(DELTA);
  expect(percentiles.loaded.chart.result.state, JSON.stringify(percentiles.loaded.chart.result)).toBe('populated');
  expect([percentiles.statements, percentiles.waves]).toEqual([2, 2]);
  expect(percentiles.loaded.resolution).toEqual({ step: 15, window: 60, refinable: false });
  const lines = (loaded: MetricProps) => cells(loaded.chart.result, 'at', 'measure', 'value', 'text').map(([at, ...rest]) => [iso(instant(at)).slice(11, 19), ...rest]);
  expect(lines(percentiles.loaded)).toEqual([
    ['04:11:00', 'mean', 1.5, '1.5'],
    ['04:11:00', 'p50', 1 + 1 / 3, expect.any(String)],
    ['04:11:00', 'p95', 2, '≥ 2'],
    ['04:11:00', 'p99', 2, '≥ 2'],
    ['04:11:30', 'mean', 2, '2'],
    ['04:11:30', 'p50', 2, '2'],
    ['04:11:30', 'p95', 2, '≥ 2'],
    ['04:11:30', 'p99', 2, '≥ 2']
  ]);
  // A rank inside a first bucket bounded at or below zero reads that bound.
  expect(lines((await load({ ...DELTA, metric: 'h.negative' })).loaded).filter(([, measure]) => measure === 'mean' || measure === 'p50')).toEqual([['04:11:00', 'mean', -2, '-2'], ['04:11:00', 'p50', -1, '-1']]);
  // Observation rate counts each delta point in its step; Distribution counts each bucket over the whole range, without a cadence.
  const observed = await load({ ...DELTA, view: 'rate' });
  expect([observed.statements, cells(observed.loaded.chart.result, 'at', 'value').map(([, value]) => value)]).toEqual([2, [6 / 15, 4 / 15]]);
  const distribution = await load({ ...DELTA, view: 'distribution' });
  expect([distribution.statements, distribution.loaded.resolution]).toEqual([2, undefined]);
  expect(cells(distribution.loaded.chart.result, 'bucket', 'count').map(([bucket, count]) => [bucket, Number(count)])).toEqual([['≤ 1', 3], ['1–2', 4], ['> 2', 3]]);
  // A cumulative histogram counts across its restart, and its new layout is its own line from its first increase.
  const CUMULATIVE = { metric: 'h.cumulative', type: 'histogram', unit: 's', temporality: 2 } as const;
  const cumulative = await load(CUMULATIVE);
  expect(cumulative.loaded.resolution).toEqual({ step: 15, window: 60, refinable: true });
  const at = (loaded: MetricProps, time: string, bounds: number) =>
    cells(loaded.chart.result, 'at', 'explicit_bounds', 'measure', 'value', 'text')
      .filter(([when, layout]) => instant(when) === Date.parse(`2026-10-19T${time}Z`) && JSON.stringify(layout) === JSON.stringify([bounds]))
      .map(([, , ...rest]) => rest);
  for (const time of ['04:20:00', '04:30:00', '04:30:30'])
    expect(at(cumulative.loaded, time, 1)).toEqual([['mean', 1.5, '1.5'], ['p50', 1, '1'], ['p95', 1, '≥ 1'], ['p99', 1, '≥ 1']]);
  expect(at(cumulative.loaded, '04:45:00', 2)).toEqual([]);
  expect(at(cumulative.loaded, '04:45:15', 2)).toEqual([['mean', expect.closeTo(1.5, 12), expect.stringMatching(/^1\.(5|49)/)], ['p50', 2, '2'], ['p95', 2, '≥ 2'], ['p99', 2, '≥ 2']]);
  expect(at(cumulative.loaded, '04:47:00', 2)).toEqual([['mean', 1.5, '1.5'], ['p50', 2, '2'], ['p95', 2, '≥ 2'], ['p99', 2, '≥ 2']]);
  // Its observations arrive at 2 per 15 seconds; only windows spanning both layouts extrapolate each series' edge.
  const totals = new Map<number, number>();
  for (const [when, value] of cells((await load({ ...CUMULATIVE, view: 'rate' })).loaded.chart.result, 'at', 'value')) totals.set(instant(when), (totals.get(instant(when)) ?? 0) + Number(value));
  expect(totals.size).toBe(241);
  const spanning = ['04:45:15', '04:45:30', '04:45:45'].map((time) => Date.parse(`2026-10-19T${time}Z`));
  for (const [when, total] of totals) if (!spanning.includes(when)) expect(total, iso(when)).toBeCloseTo(8 / 60, 12);

  // A Summary is listed, never plotted: no statement runs.
  const summary = await load({ metric: 'm.summary', type: 'summary', unit: 's' });
  expect([summary.statements, summary.loaded.chart.result.state]).toEqual([0, 'error']);
});

test('card and prompt components use authorized host reads and actions', async ({ server, seeded }) => {
  const cards = await Cards.connect();
  const ui = (name: string) => fixture(`cards/ui_cards/${name}`);
  /** A declared Prompt as the exact Prompt reference its components take. */
  const asPrompt = (ref: Exact) => ({ ...ref, kind: 'Prompt' as const });
  const older = asPrompt(exact(declared(await cards.declareFromPath(ui('support-reply-1.0.0.yaml')))));
  const prompt = asPrompt(exact(declared(await cards.declareFromPath(ui('support-reply-1.1.0.yaml')))));
  const agent = exact(declared(await cards.declareFromPath(ui('reply-agent.yaml'))));
  const native = asPrompt(exact(declared(await cards.declareFromPath(fixture('cards/declare_and_pull/native-prompt.yaml')))));
  // Another tenant registers a Prompt of its own; this tenant never sees it.
  const tenant = 'ui-cards-foreign';
  const foreignKey = server.bootstrapServiceInTenant(server.seedTenant(tenant), ['admin'], 'ui-cards-admin');
  const foreignCards = await Cards.connect({ client: WyrdClient.connect({ credential: foreignKey }) });
  const theirs = exact(declared(await foreignCards.declareFromPath(fixture('cards/gateway_inference/ask-prompt.yaml'))));

  const client = WyrdClient.connect();
  const mcp = await mcpOver(server.baseUrl, client);
  try {
    for (const [surface, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      const context = { executor };
      // Inventory: one row per version, filtered by kind, name and label; the other tenant's Card never lists.
      const prompts = await loadCardInventory({ kind: 'Prompt' }, context);
      expect(prompts.result.state, surface).toBe('populated');
      const uids = prompts.result.state === 'populated' ? prompts.result.data.items.map((item) => item.card_uid) : [];
      expect(uids).toEqual(expect.arrayContaining([older.uid, prompt.uid, native.uid]));
      expect(uids).not.toContain(theirs.uid);
      const named = await loadCardInventory({ query: 'SUPPORT-reply' }, context);
      expect(named.result.state === 'populated' && named.result.data.items.map((item) => item.version).sort()).toEqual(['1.0.0', '1.1.0']);
      const labelled = await loadCardInventory({ query: 'labels.team = "support"', kind: 'Prompt' }, context);
      expect(labelled.result.state === 'populated' && labelled.result.data.items.map((item) => item.card_uid).sort()).toEqual([older.uid, prompt.uid].sort());
      expect((await loadCardInventory({ query: 'ask-prompt' }, context)).result).toMatchObject({ state: 'empty', reason: 'No Card version matches these filters.' });
      expect((await loadCardInventory({ query: 'name = = "x"' }, context)).result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION' } });

      // Exact detail: facts, relationships in both directions and the registered files.
      expect((await loadCardFacts({ cardRef: agent }, context)).result).toMatchObject({ state: 'populated', data: { metadata: { uid: agent.uid } } });
      expect((await loadRelationshipList({ cardRef: agent }, context)).result).toMatchObject({
        state: 'populated',
        data: { outbound: [{ ref: { kind: 'Prompt', name: 'support-reply', version: '1.1.0', uid: prompt.uid } }] }
      });
      expect((await loadRelationshipList({ cardRef: prompt }, context)).result).toMatchObject({ state: 'populated', data: { inbound: [{ ref: { uid: agent.uid } }] } });
      expect((await loadCardFacts({ cardRef: { ...prompt, version: '9.9.9', uid: undefined } }, context)).result).toMatchObject({
        state: 'error',
        problem: { code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' }
      });
      expect((await loadCardFacts({ cardRef: theirs }, context)).result).toMatchObject({ state: 'error', problem: { code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' } });
      const files = await loadArtifactTable({ cardRef: seeded.model }, context);
      if (surface === 'node') {
        expect(files.result).toMatchObject({ state: 'populated', data: [{ relative_path: 'support-model.bin' }] });
        expect((await loadArtifactTable({ cardRef: agent }, context)).result).toMatchObject({ state: 'empty' });
      } else {
        // The MCP server has no file-listing tool yet; the panel shows its refusal.
        expect(files.result.state, JSON.stringify(files.result)).toBe('error');
      }

      // Prompt: authored forms kept, server-derived variables, its Agent and a comparison.
      expect((await loadPromptMessages({ cardRef: prompt }, context)).result).toMatchObject({
        state: 'populated',
        data: { system: 'You answer support tickets.\nCite the policy section you rely on.', response_format: 'verdict' }
      });
      expect((await loadPromptMessages({ cardRef: native }, context)).result).toMatchObject({
        state: 'populated',
        data: { format: 'chat_completion', body: { seed: 123, future_knob: { enabled: true } } }
      });
      expect((await loadPromptMessages({ cardRef: agent }, context)).result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION' } });
      expect((await loadPromptVariables({ cardRef: prompt }, context)).result).toEqual({
        state: 'populated',
        data: [
          { name: 'ticket', kind: 'text' },
          { name: 'tone', kind: 'text' }
        ]
      });
      expect((await loadUsedBy({ cardRef: prompt }, context)).result).toMatchObject({
        state: 'populated',
        data: { users: [{ ref: { kind: 'Agent', name: agent.name, version: agent.version }, route: { kind: 'native' }, services: [], moreServices: false }] }
      });
      expect((await loadUsedBy({ cardRef: older }, context)).result).toMatchObject({ state: 'empty' });
      const diff = await loadVersionDiff({ cardRef: prompt }, context);
      expect(diff.result.state === 'populated' && [diff.result.data.other, diff.result.data.changes.map((change) => change.field)]).toEqual([
        '1.0.0',
        ['system', 'messages[0]', 'response_format', 'variables']
      ]);
      expect((await loadVersionDiff({ cardRef: older, otherVersion: '1.1.0' }, context)).result).toMatchObject({ state: 'populated', data: { other: '1.1.0' } });
      expect((await loadVersionDiff({ cardRef: native }, context)).result).toMatchObject({ state: 'empty', reason: 'Only version 1.0.0 is registered.' });
    }
  } finally {
    await mcp.close();
  }

  // A principal without card permission sees each component denied and no dependent read.
  const runs: WireRequest[][] = [];
  const queryOnly = nodeExecutor(WyrdClient.connect({ credential: server.scopedApiKey('ui_cards_denied', ['bifrost_query:read']) }));
  // Each loader stands alone here: a page's panels share one context, and with it one read of each Card.
  const denied = (): { executor: Executor } => ({ executor: { run: ((requests, signal) => (runs.push([...requests]), queryOnly.run(requests, signal))) as Executor['run'] } });
  for (const loaded of await Promise.all([
    loadCardInventory({}, denied()),
    loadCardFacts({ cardRef: agent }, denied()),
    loadRelationshipList({ cardRef: agent }, denied()),
    loadArtifactTable({ cardRef: seeded.model }, denied()),
    loadPromptMessages({ cardRef: prompt }, denied()),
    loadPromptVariables({ cardRef: prompt }, denied()),
    loadUsedBy({ cardRef: prompt }, denied()),
    loadVersionDiff({ cardRef: prompt }, denied())
  ]))
    expect(loaded.result).toMatchObject({ state: 'denied', problem: { code: DENIED } });
  expect(runs.every((requests) => requests.length === 1)).toBe(true);
  expect(runs).toHaveLength(8);

  // BFF: the other tenant's browser session lists its own Prompt and never this tenant's.
  env.WYRD_SERVER_URL = server.baseUrl;
  const url = new URL(`http://ui.test/t/${tenant}/ui/load`);
  const cookies = jar();
  await browserSessions.signInWithApiKey(tenant, foreignKey, url, cookies);
  const browserSession = await browserSessions.read(tenant, url, cookies);
  const bff = async (body: unknown) => {
    const response = await loadPanel({
      locals: { browserSession },
      request: new Request(url, { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } })
    } as never);
    const text = await response.text();
    expect(text).not.toContain(foreignKey);
    return JSON.parse(text) as { result: { state: string; data?: { items: { card_uid: string }[] } } };
  };
  const listed = await bff({ component: 'CardInventory', input: {}, range: RANGE });
  const visible = listed.result.data?.items.map((item) => item.card_uid) ?? [];
  expect(visible).toContain(theirs.uid);
  for (const ours of [older, prompt, agent, native, seeded.model]) expect(visible).not.toContain(ours.uid);
  expect(await bff({ component: 'PromptMessages', input: { cardRef: prompt }, range: RANGE })).toMatchObject({
    result: { state: 'error', problem: { code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' } }
  });

  // T4: the built HTML renders Card and Prompt panels through host tools/call alone.
  const doc = {
    version: 'wyrd.view/v1',
    catalogId: 'wyrd.ui/v1',
    range: RANGE,
    panels: [
      { id: 'cards', component: 'CardInventory', input: { kind: 'Prompt' } },
      { id: 'messages', component: 'PromptMessages', input: { cardRef: PROMPT } },
      { id: 'used', component: 'UsedBy', input: { cardRef: PROMPT } }
    ]
  };
  const app = await appBridgeView(doc, (name, args) => {
    if (name === 'cards.list') return { items: inventory.filter((item) => (item as { kind: string }).kind === 'Prompt'), next_cursor: null };
    if (name === 'cards.get') return { card: (args.card_ref as { name: string }).name === AGENT.name ? agentCard : prompts['1.1.0'] };
    if (name === 'cards.related') return related(args as never);
    return notFound;
  });
  await vi.waitFor(() => expect(app.document.querySelector('[data-panel="used"]')?.textContent).toContain(AGENT.name));
  expect(app.document.querySelector('[data-panel="cards"]')?.textContent).toContain(PROMPT.name);
  expect(app.document.querySelector('[data-panel="messages"]')?.textContent).toContain('{{ticket}}');
  expect(app.calls.map((call) => call.name).sort()).toEqual(['cards.get', 'cards.get', 'cards.list', 'cards.related']);
  expect(app.calls.find((call) => call.name === 'cards.list')?.arguments).toMatchObject({ kind: 'Prompt', limit: 50 });
});

test('an exact Verifier definition and where it runs load through every authorized host', async ({ server, seeded: _seeded }) => {
  const cards = await Cards.connect();
  // A Service bound to a three-step Verifier, a component-bound Verifier and a drift Verifier nothing binds.
  const receipt = await cards.declareFromPath(fixture('cards/verifier_building_blocks/policy-desk.yaml'));
  const desk = exact(declared(receipt));
  const review = exact(declared(receipt, 'policy-review'));
  const promise = exact(declared(await cards.declareFromPath(fixture('cards/declare_and_pull/support-desk.yaml')), 'no-refund-promise'));
  const drift = exact(declared(await cards.declareFromPath(fixture('cards/mcp_investigation/drift-verifier.yaml'))));
  const tenant = 'ui-verifier-foreign';
  const foreignKey = server.bootstrapServiceInTenant(server.seedTenant(tenant), ['admin'], 'ui-verifier-admin');

  const client = WyrdClient.connect();
  const mcp = await mcpOver(server.baseUrl, client);
  try {
    for (const [surface, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      const context = { executor };
      // The declared graph: every input, step and requirement, and the dependencies its references name.
      const definition = await loadVerifierDefinition({ cardRef: review }, context);
      if (definition.result.state !== 'populated') throw new Error(`${surface}: ${JSON.stringify(definition.result)}`);
      const { graph, spec } = definition.result.data;
      expect(spec.description).toBe('A support answer follows its refund policy and was looked up, not guessed.');
      expect(graph.inputs.map((input) => [input.id, input.kind])).toEqual([['answer', 'json'], ['policy', 'media'], ['trace', 'trace']]);
      expect(graph.steps.map((step) => [step.id, step.kind, step.needs, step.requirements.map((each) => each.id)])).toEqual([
        ['policy-text', 'extract', [], ['policy-has-text']],
        ['refund-rules', 'agent', ['policy-text'], ['limit-found']],
        ['answer-facts', 'code', ['refund-rules'], []]
      ]);
      expect(graph.requirements.map((each) => each.id)).toEqual(['refund-within-limit', 'policy-looked-up', 'answer-drafted-after-lookup', 'lookup-read-refunds', 'follows-policy', 'names-the-policy']);
      expect(graph.edges).toHaveLength(13);
      expect(graph.edges).toEqual(
        expect.arrayContaining([
          { source: 'input:policy', target: 'step:policy-text' },
          { source: 'step:answer-facts', target: 'req:refund-within-limit', label: 'within_limit' },
          { source: 'input:trace', target: 'req:policy-looked-up' },
          { source: 'step:policy-text', target: 'step:refund-rules', label: 'outline' },
          { source: 'step:refund-rules', target: 'req:follows-policy', label: 'rules' }
        ])
      );
      // Drift-shaped: one samples input judged by one whole-Verifier requirement.
      expect((await loadVerifierDefinition({ cardRef: drift }, context)).result).toMatchObject({
        state: 'populated',
        data: { graph: { inputs: [{ id: 'latency', kind: 'samples' }], steps: [], requirements: [{ kind: 'drift' }], edges: [{ source: 'input:latency', target: 'req:latency-under-threshold' }] } }
      });

      // Where it runs: the Service itself, one component of another Service, and nothing.
      expect((await loadRunsOn({ cardRef: review }, context)).result).toMatchObject({
        state: 'populated',
        data: { owners: [{ ref: { kind: 'Service', name: 'policy-desk', version: desk.version }, bindings: [{ when: 'explicit invocation only' }] }] }
      });
      expect((await loadRunsOn({ cardRef: promise }, context)).result).toMatchObject({
        state: 'populated',
        data: { owners: [{ ref: { kind: 'Service', name: 'support-desk' }, bindings: [{ subject: 'agent', when: 'explicit invocation only' }] }] }
      });
      expect((await loadRunsOn({ cardRef: drift }, context)).result).toMatchObject({ state: 'empty', reason: 'No binding runs this exact version.' });

      // A missing version and a Card of another kind are refused, never replaced by another version.
      for (const load of [loadVerifierDefinition, loadRunsOn]) {
        expect((await load({ cardRef: { ...review, version: '9.9.9', uid: undefined } }, context)).result).toMatchObject({
          state: 'error',
          problem: { code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' }
        });
        expect((await load({ cardRef: desk }, context)).result).toMatchObject({
          state: 'error',
          problem: { code: 'WYRD_SPEC_400_VALIDATION', detail: 'policy-desk@1.0.0 is a Service Card, not a Verifier' }
        });
      }
    }
  } finally {
    await mcp.close();
  }

  // A principal without card permission sees both denied after one read each.
  const runs: WireRequest[][] = [];
  const queryOnly = nodeExecutor(WyrdClient.connect({ credential: server.scopedApiKey('ui_verifier_denied', ['bifrost_query:read']) }));
  const denied = (): { executor: Executor } => ({ executor: { run: ((requests, signal) => (runs.push([...requests]), queryOnly.run(requests, signal))) as Executor['run'] } });
  for (const loaded of [await loadVerifierDefinition({ cardRef: review }, denied()), await loadRunsOn({ cardRef: review }, denied())])
    expect(loaded.result).toMatchObject({ state: 'denied', problem: { code: DENIED } });
  expect(runs.map((requests) => requests.length)).toEqual([1, 1]);

  // BFF: another tenant's browser session cannot read this tenant's Verifier.
  env.WYRD_SERVER_URL = server.baseUrl;
  const url = new URL(`http://ui.test/t/${tenant}/ui/load`);
  const cookies = jar();
  await browserSessions.signInWithApiKey(tenant, foreignKey, url, cookies);
  const browserSession = await browserSessions.read(tenant, url, cookies);
  for (const component of ['VerifierDefinition', 'RunsOn']) {
    const response = await loadPanel({
      locals: { browserSession },
      request: new Request(url, { method: 'POST', body: JSON.stringify({ component, input: { cardRef: review }, range: RANGE }), headers: { 'content-type': 'application/json' } })
    } as never);
    expect(await response.json(), component).toMatchObject({ result: { state: 'error', problem: { code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' } } });
  }

  // Custom app: its server loads the same props with WYRD_API_KEY and never returns the key.
  for (const component of ['VerifierDefinition', 'RunsOn']) {
    const response = await loadExamplePanel({
      request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component, input: { cardRef: review }, range: RANGE }) })
    } as never);
    const text = await response.text();
    expect(text).not.toContain(server.apiKey);
    expect(JSON.parse(text), component).toMatchObject({ result: { state: 'populated' } });
  }

  // The built HTML draws the registered declaration and its binding through host tools/call alone.
  const [verifier, service, owners] = await nodeExecutor(client).run([
    { op: 'cards.get_by_ref', card_ref: review },
    { op: 'cards.get_by_ref', card_ref: desk },
    { op: 'cards.related', card_ref: review, direction: 'inbound', kinds: ['Agent', 'Service'], include_spec: true, cursor: null }
  ]);
  if (!verifier.ok || !service.ok || !owners.ok) throw new Error('the registered Cards did not read back');
  const app = await appBridgeView(
    {
      version: 'wyrd.view/v1',
      catalogId: 'wyrd.ui/v1',
      range: RANGE,
      panels: [
        { id: 'definition', component: 'VerifierDefinition', input: { cardRef: review } },
        { id: 'runs', component: 'RunsOn', input: { cardRef: review } }
      ]
    },
    (name) => (name === 'cards.get' ? { card: verifier.value } : name === 'cards.related' ? owners.value : notFound)
  );
  await vi.waitFor(() => expect(app.document.querySelector('[data-panel="runs"]')?.textContent).toContain('policy-desk'));
  const drawn = app.document.querySelector('[data-panel="definition"]') as Element;
  await vi.waitFor(() => expect(drawn.querySelector('[data-node]')).not.toBeNull());
  expect([...drawn.querySelectorAll('[data-node]')].map((node) => node.getAttribute('data-node'))).toEqual(
    expect.arrayContaining(['input:policy', 'step:refund-rules', 'req:limit-found', 'req:follows-policy'])
  );
  expect(drawn.querySelectorAll('[data-edge]')).toHaveLength(13);
  // Both panels read the Verifier, then RunsOn reads its owners in one related read.
  expect(app.calls.map((call) => call.name).sort()).toEqual(['cards.get', 'cards.get', 'cards.related']);
});

/** The populated data of one execution load, or its refusal as a failure. */
function data(loaded: Awaited<ReturnType<typeof loadExecution>>, surface: string) {
  if (loaded.result.state !== 'populated') throw new Error(`${surface}: ${JSON.stringify(loaded.result)}`);
  return loaded.result.data;
}

test('an unfinished execution shows recorded progress and retained outputs through every authorized host, and cancels once', async ({ server, seeded: _seeded }) => {
  const { executionId, verifier } = server.holdPublications('ui-held');
  server.flushBifrost();
  const attempt = { item_index: null, iteration_index: null, attempt: 1 };
  const tree = { executionId, node: 'step:draft', producer: attempt, output: 'tree' };

  const client = WyrdClient.connect();
  const mcp = await mcpOver(server.baseUrl, client);
  try {
    for (const [surface, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      const context = { executor };
      // Running, with no result: the Verifier it ran is found by its recorded UID, never by name.
      const open = data(await loadExecution({ executionId, node: 'outputs', details: true }, context), surface);
      expect([open.status.status, open.status.result], surface).toEqual(['running', undefined]);
      expect(open.definition, surface).toMatchObject({ state: 'populated', data: { ref: { kind: 'Verifier', uid: verifier }, graph: { requirements: [{ kind: 'drift' }] } } });
      expect(open.publications?.state === 'populated' && open.publications.data.items.map((item) => [item.producer.step_id, item.name, item.kind]), surface).toEqual([
        ['review', 'verdict', 'json'],
        ['review', 'nothing', 'json'],
        ['draft', 'report', 'file'],
        ['draft', 'tree', 'directory']
      ]);
      expect(open.invocations?.state, surface).toBe('populated');
      // No result yet: completed details are not read and say why.
      expect(open.details, surface).toEqual({ state: 'empty', reason: 'Details are recorded when the execution completes with a visible result.' });
      expect(open.publication, surface).toBeUndefined();

      // One exact intermediate publication of one producer attempt, and a recorded null kept apart from no output.
      const selected = data(await loadExecution(tree, context), surface);
      expect(selected.publication, surface).toMatchObject({
        state: 'populated',
        data: { name: 'tree', kind: 'directory', producer: { step_id: 'draft', attempt: 1 }, manifest: { files: [{ path: 'a.md' }, { path: 'nested/b.md' }], directories: ['nested'] } }
      });
      expect(data(await loadExecution({ ...tree, node: 'step:review', output: 'nothing' }, context), surface).publication, surface).toMatchObject({ state: 'populated', data: { kind: 'json', value: null } });
      // A retained text file previews as text where the host can read file content; an MCP host has no such tool and says so, keeping the manifest.
      const report = data(await loadExecution({ ...tree, output: 'report' }, context), surface);
      expect(report.publication, surface).toMatchObject({ state: 'populated', data: { kind: 'file', manifest: { files: [{ path: 'report', size_bytes: 9 }] } } });
      if (surface === 'node') expect(report.text, surface).toEqual({ state: 'populated', data: { text: '# Report\n', truncated: false } });
      else expect(report.text?.state, surface).toBe('error');
      // Another attempt and an unknown output are refusals of that part only.
      for (const missing of [{ ...tree, producer: { ...attempt, attempt: 2 } }, { ...tree, output: 'absent' }]) {
        const loaded = data(await loadExecution(missing, context), surface);
        expect(loaded.publication, surface).toMatchObject({ state: 'error', problem: { status: 404 } });
        expect(loaded.publications?.state, surface).toBe('populated');
      }
      // An execution that does not exist ends the load at its first read.
      expect((await loadExecution({ executionId: '0192f0a0-0000-7000-8000-000000000000' }, context)).result, surface).toMatchObject({
        state: 'error',
        problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' }
      });
    }
  } finally {
    await mcp.close();
  }

  // A principal that may query but not read executions is denied after one read; nothing dependent is asked.
  const runs: WireRequest[][] = [];
  const restrictedKey = server.scopedApiKey('ui_execution_denied', ['bifrost_query:read']);
  const queryOnly = nodeExecutor(WyrdClient.connect({ credential: restrictedKey }));
  const denied: { executor: Executor } = { executor: { run: ((requests, signal) => (runs.push([...requests]), queryOnly.run(requests, signal))) as Executor['run'] } };
  expect((await loadExecution(tree, denied)).result).toMatchObject({ state: 'denied', problem: { code: DENIED } });
  expect(runs.map((requests) => requests.map((request) => request.op))).toEqual([['verification.get_execution']]);

  // BFF: this tenant's browser session loads the same props; another tenant's finds no such execution.
  env.WYRD_SERVER_URL = server.baseUrl;
  const session = async (tenant: string, key: string) => {
    const url = new URL(`http://ui.test/t/${tenant}/ui/load`);
    const cookies = jar();
    await browserSessions.signInWithApiKey(tenant, key, url, cookies);
    return { url, browserSession: await browserSessions.read(tenant, url, cookies) };
  };
  const panel = async ({ url, browserSession }: Awaited<ReturnType<typeof session>>) =>
    (
      await loadPanel({
        locals: { browserSession },
        request: new Request(url, { method: 'POST', body: JSON.stringify({ component: 'VerificationExecution', input: tree, range: RANGE }), headers: { 'content-type': 'application/json' } })
      } as never)
    ).json();
  const own = await session('test-tenant-1', server.apiKey);
  const viewer = await session('test-tenant-1', server.bootstrapService(['viewer'], 'ui-execution-viewer'));
  const foreignKey = server.bootstrapServiceInTenant(server.seedTenant('ui-execution-foreign'), ['admin'], 'ui-execution-admin');
  const foreign = await session('ui-execution-foreign', foreignKey);
  expect(await panel(own)).toMatchObject({
    result: { state: 'populated', data: { status: { status: 'running' }, definition: { state: 'populated', data: { ref: { uid: verifier } } }, publication: { state: 'populated', data: { kind: 'directory' } } } }
  });
  expect(await panel(foreign)).toMatchObject({ result: { state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } } });

  // The host download leaves as an attachment the browser may not sniff; another tenant's session gets the server's refusal.
  const event = (from: Awaited<ReturnType<typeof session>>, path: string) =>
    ({ locals: { browserSession: from.browserSession }, params: { tenantKey: 'test-tenant-1', executionId }, url: new URL(`http://ui.test/x/${path}`) }) as never;
  const file = await downloadPublication(event(own, 'download?step=draft&name=tree&attempt=1&path=nested/b.md'));
  expect([file.status, file.headers.get('content-type'), file.headers.get('content-disposition'), file.headers.get('x-content-type-options'), await file.text()]).toEqual([
    200,
    'application/octet-stream',
    "attachment; filename*=UTF-8''b.md",
    'nosniff',
    'beta'
  ]);
  expect((await downloadPublication(event(foreign, 'download?step=draft&name=report&attempt=1'))).status).toBe(404);
  // A JSON value is not a file: the existing operation refuses it and the host relays that.
  expect((await downloadPublication(event(own, 'download?step=review&name=verdict&attempt=1'))).status).toBe(400);

  // Cancel: a viewer and another tenant are refused and the execution keeps running; the owner's cancel is recorded once and a repeat keeps it.
  expect(await (await cancelExecution(event(viewer, 'cancel'))).json()).toMatchObject({ code: DENIED, status: 403 });
  expect(await (await cancelExecution(event(foreign, 'cancel'))).json()).toMatchObject({ code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND', status: 404 });
  expect(await panel(own)).toMatchObject({ result: { data: { status: { status: 'running' } } } });
  for (const _ of [1, 2]) expect(await (await cancelExecution(event(own, 'cancel'))).json()).toEqual({ execution_id: executionId, status: 'cancelled' });

  // Custom app, after settlement: the same execution, cancelled with no result, still lists what it retained.
  const response = await loadExamplePanel({
    request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component: 'VerificationExecution', input: tree, range: RANGE }) })
  } as never);
  const text = await response.text();
  expect(text).not.toContain(server.apiKey);
  const settled = JSON.parse(text) as Awaited<ReturnType<typeof loadExecution>>;
  expect(settled).toMatchObject({ result: { state: 'populated', data: { status: { status: 'cancelled' }, publication: { state: 'populated', data: { kind: 'directory' } } } } });
  expect(data(settled, 'app').publications).toMatchObject({ state: 'populated', data: { items: [{}, {}, {}, {}] } });
  // Recorded progress stays readable after the cancel, through Node and the custom app alike.
  const afterCancel = data(await loadExecution({ executionId }, { executor: nodeExecutor(client) }), 'node after cancel');
  expect(afterCancel.invocations?.state).toBe('populated');
  expect(data(settled, 'app').invocations).toEqual(afterCancel.invocations);

  // An execution the app's credential cannot find is the server's refusal, not an empty panel.
  const missing = await loadExamplePanel({
    request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component: 'VerificationExecution', input: { executionId: '0192f0a0-0000-7000-8000-000000000000' }, range: RANGE }) })
  } as never);
  expect(await missing.json()).toMatchObject({ result: { state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } } });

  // Run as another tenant's key, the app finds no such execution.
  vi.stubEnv('WYRD_API_KEY', foreignKey);
  const other = await loadExamplePanel({
    request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component: 'VerificationExecution', input: tree, range: RANGE }) })
  } as never);
  vi.stubEnv('WYRD_API_KEY', server.apiKey);
  expect(await other.json()).toMatchObject({ result: { state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } } });

  // The built HTML draws that execution through host tools/call alone, each answered by the real MCP server.
  const host = new Client({ name: 'wyrd-ui-artifact-host', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await host.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: client.httpAuth }));
  try {
    const app = await appBridgeView(
      { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'execution', component: 'VerificationExecution', input: tree }] },
      async (name, args) => ((await host.callTool({ name, arguments: args })).structuredContent ?? {}) as object
    );
    const drawn = () => app.document.querySelector('[data-panel="execution"]') as Element;
    await vi.waitFor(() => expect(drawn().querySelector('[data-execution-status]')?.getAttribute('data-execution-status')).toBe('cancelled'));
    await vi.waitFor(() => expect(drawn().querySelector('[data-node]')).not.toBeNull());
    expect(drawn().querySelector('[data-preview]')?.textContent).toContain('nested/b.md');
    expect(drawn().textContent).not.toMatch(/passed|failed/);
    expect(new Set(app.calls.map((call) => call.name))).toEqual(
      new Set(['verification.get_execution', 'bifrost.query', 'cards.get', 'verification.list_invocations', 'verification.list_publications', 'verification.get_publication'])
    );
    // The same artifact shows the MCP server's refusal of an unknown execution and asks for nothing else.
    const refusing = await appBridgeView(
      { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'execution', component: 'VerificationExecution', input: { executionId: '0192f0a0-0000-7000-8000-000000000000' } }] },
      async (name, args) => (await host.callTool({ name, arguments: args })) as object
    );
    await vi.waitFor(() => expect(refusing.document.querySelector('[data-panel="execution"]')?.textContent).toContain('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND'));
    expect(refusing.calls.map((call) => call.name)).toEqual(['verification.get_execution']);
  } finally {
    await host.close();
  }

  // Answered by the MCP server as another tenant, the artifact shows that refusal for the real execution and reads nothing further.
  const outsider = new Client({ name: 'wyrd-ui-artifact-outsider', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await outsider.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: WyrdClient.connect({ credential: foreignKey }).httpAuth }));
  try {
    const refused = await appBridgeView(
      { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'execution', component: 'VerificationExecution', input: tree }] },
      async (name, args) => (await outsider.callTool({ name, arguments: args })) as object
    );
    await vi.waitFor(() => expect(refused.document.querySelector('[data-panel="execution"]')?.textContent).toContain('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND'));
    expect(refused.calls.map((call) => call.name)).toEqual(['verification.get_execution']);
  } finally {
    await outsider.close();
  }

  // The restricted principal is refused the same way through the remaining hosts: denied, never empty, and nothing asked after the one read.
  const refusal = { result: { state: 'denied', problem: { code: DENIED } } };
  expect(await panel(await session('test-tenant-1', restrictedKey))).toMatchObject(refusal);
  vi.stubEnv('WYRD_API_KEY', restrictedKey);
  const appDenied = await loadExamplePanel({
    request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component: 'VerificationExecution', input: tree, range: RANGE }) })
  } as never);
  vi.stubEnv('WYRD_API_KEY', server.apiKey);
  expect(await appDenied.json()).toMatchObject(refusal);
  const restricted = new Client({ name: 'wyrd-ui-artifact-restricted', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await restricted.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: WyrdClient.connect({ credential: restrictedKey }).httpAuth }));
  try {
    const asked: string[][] = [];
    const tools = mcpExecutor({ callServerTool: (params, options) => restricted.callTool(params, options) });
    const counted: Executor = { run: ((requests, signal) => (asked.push(requests.map((request) => request.op)), tools.run(requests, signal))) as Executor['run'] };
    expect(await loadExecution(tree, { executor: counted })).toMatchObject(refusal);
    expect(asked).toEqual([['verification.get_execution']]);
    const drawn = await appBridgeView(
      { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'execution', component: 'VerificationExecution', input: tree }] },
      async (name, args) => (await restricted.callTool({ name, arguments: args })) as object
    );
    await vi.waitFor(() => expect(drawn.document.querySelector('[data-panel="execution"]')?.textContent).toContain(DENIED));
    expect(drawn.calls.map((call) => call.name)).toEqual(['verification.get_execution']);
  } finally {
    await restricted.close();
  }

  // A server that cannot be reached is a problem through every host: never an empty panel, never recorded state.
  const DOWN = 'http://127.0.0.1:9';
  const unreachable = (surface: string, loaded: unknown) => {
    expect(loaded, surface).toMatchObject({ result: { state: 'error', problem: { code: expect.stringMatching(/^WYRD_/) } } });
    // Unreachable is not "no such execution".
    expect(JSON.stringify(loaded), surface).not.toContain('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND');
  };
  unreachable('node', await loadExecution(tree, { executor: nodeExecutor(WyrdClient.connect({ serverUrl: DOWN, credential: server.apiKey })) }));
  const gone = await mcpOver(server.baseUrl, client);
  await gone.close();
  unreachable('mcp', await loadExecution(tree, { executor: gone.executor }));
  env.WYRD_SERVER_URL = DOWN;
  unreachable('bff', await panel(own));
  env.WYRD_SERVER_URL = server.baseUrl;
  vi.stubEnv('WYRD_SERVER_URL', DOWN);
  const appDown = await loadExamplePanel({
    request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component: 'VerificationExecution', input: tree, range: RANGE }) })
  } as never);
  vi.stubEnv('WYRD_SERVER_URL', server.baseUrl);
  unreachable('app', await appDown.json());
  const dark = await appBridgeView({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'execution', component: 'VerificationExecution', input: tree }] }, async () => {
    throw new Error('the host cannot reach its server');
  });
  await vi.waitFor(() => expect(dark.document.querySelector('[data-panel="execution"]')?.textContent).toMatch(/WYRD_[A-Z0-9_]+/));
  expect(dark.document.querySelector('[data-panel="execution"]')?.textContent).not.toContain('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND');
  expect(dark.document.querySelector('[data-execution-status]')).toBeNull();
});

/** A fresh server that runs Verifiers, with the assistant Service registered. */
const judged = assistantTest({ perTest: true });

judged('a judged execution shows its judgments, accepted inputs, completed details, drift and session through the Node and MCP hosts', async ({ server, assistant, state }) => {
  const cards = await Cards.connect();
  const token = await WyrdClient.connect().accessToken();
  /** The one binding of `owner` whose status carries `field`: a schedule or a session end. */
  const bindingWith = async (owner: Exact, field: string) => {
    for (const id of (await cards.get(owner)).status?.verification?.binding_ids ?? []) {
      const response = await fetch(`${server.baseUrl}/v1/verification/bindings/${id}`, { headers: { 'x-wyrd-access-token': `Bearer ${token}` } });
      if (((await response.json()) as Record<string, unknown>)[field]) return id;
    }
    throw new Error(`${owner.name} has no binding with ${field}`);
  };
  const submit = async (verifier: string, answer: string) => {
    const submitted = await state.run('agent').observe.submit(verifier, { answer });
    if (submitted.kind !== 'queued') throw new Error(`${verifier} queues an execution`);
    await submitted.execution.wait({ timeoutMs: 60_000 });
    return submitted.execution.id;
  };
  // Two Run executions: a failed assertion and a judged answer that cites its input.
  const refused = await submit('answer-check', 'no');
  const agreed = await submit('answer-judged', 'yes');

  // A scheduled drift window far from its fitted baseline.
  const latency = (await cards.get({ kind: 'Verifier', name: 'latency-drift', version: '1.0.0' })).metadata.uid as string;
  server.waitForBaseline(latency, 90_000);
  await state.startBifrost();
  const model = state.run('model');
  for (let sample = 0; sample < 100; sample += 1) await model.observe.submit('latency-drift', { latency: 99 });
  await state.shutdown();
  server.flushBifrost();
  const schedule = await bindingWith(exact(assistant.service), 'next_run_at');
  server.makeBindingDue(schedule);
  const drifted = (await scheduledResult(server, schedule, 90_000)).execution_id;

  // A session: fifty-five turns of one conversation, judged together when it ends.
  const support = await cards.declareFromPath(fixture('cards/verify_in_real_time/support.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-session-'));
  await cards.pull(support.root, bundle);
  const { key } = await runtimeAccount({ kind: 'Service', name: support.root.name });
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await desk.startBifrost();
  const conversation = desk.run('agent');
  for (let turn = 1; turn <= 55; turn += 1) await conversation.observe.verify('turn-check', { turn, answer: `answer ${turn}` }, { positional: true, group_id: 'ui-conversation' });
  await desk.shutdown();
  const session = await groupExecution(server, await bindingWith(exact(declared(support)), 'group_end'), 90_000);
  server.flushBifrost();

  const client = WyrdClient.connect();
  const mcp = await mcpOver(server.baseUrl, client);
  try {
    for (const [surface, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      const context = { executor };
      // A failed execution opens on its first failed requirement, with the judgment the server recorded.
      const failed = await loadExecution({ executionId: refused, details: true }, context);
      expect(failed.input.node, surface).toBe('req:says-yes');
      const open = data(failed, surface);
      expect(open.status, surface).toMatchObject({
        status: 'completed',
        result: { verifier: { name: 'answer-check', uid: assistant.answerCheck.uid }, outcome: { verdict: 'failed', requirements: [{ id: 'says-yes', outcome: 'failed', reason: 'operator Equals returned false', actual: 'no' }] } }
      });
      expect(open.definition, surface).toMatchObject({ state: 'populated', data: { ref: { uid: assistant.answerCheck.uid }, graph: { edges: [{ source: 'input:answer', target: 'req:says-yes' }] } } });
      // A Verifier without steps whose result is recorded reads no progress; outputs are read only when opened.
      expect([open.invocations, open.publications], surface).toEqual([undefined, undefined]);
      expect(data(await loadExecution({ executionId: refused, node: 'outputs' }, context), surface).publications, surface).toMatchObject({ state: 'populated', data: { items: [] } });
      expect(open.details, surface).toMatchObject({ state: 'populated', data: { execution_id: refused, outcome: { requirements: [{ id: 'says-yes' }] } } });
      // Details are read only when asked for; the accepted input is read for its selected node only.
      const input = data(await loadExecution({ executionId: refused, node: 'input:answer' }, context), surface);
      expect([input.details, input.inputs], surface).toEqual([undefined, { state: 'populated', data: { kind: 'json', value: 'no' } }]);
      expect(open.inputs, surface).toBeUndefined();

      // A judged requirement keeps its reason and the citation into the input it judged.
      const cited = data(await loadExecution({ executionId: agreed, node: 'req:agrees' }, context), surface);
      expect(cited.status.result?.outcome, surface).toMatchObject({
        verdict: 'passed',
        requirements: [{ id: 'agrees', outcome: 'passed', reason: 'it agrees', citations: [{ slot: 'answer', locator: { json_pointer: '' } }] }]
      });

      // Drift: the report of this execution, with its binding's retained history ending at this window.
      const drift = data(await loadExecution({ executionId: drifted }, context), surface);
      expect(drift.status.result, surface).toMatchObject({ verifier: { name: 'latency-drift' }, outcome: { verdict: 'failed', requirements: [{ id: 'latency-stable', outcome: 'failed' }] } });
      expect(drift.status.result?.outcome.requirements[0]?.detail?.drift.features.latency?.score ?? 0, surface).toBeGreaterThan(0.25);
      const history = drift.drift?.state === 'populated' ? drift.drift.data.history : [];
      expect(history.map((point) => point.execution_id), surface).toEqual([drifted]);
      expect(history[0]?.scores.latency ?? 0, surface).toBeGreaterThan(0.25);
      expect(drift.drift?.state === 'populated' && drift.drift.data.window_end, surface).toEqual(expect.any(String));
      // A requirement that is not drift reads no drift history.
      expect(open.drift, surface).toBeUndefined();

      // Session: the group execution names its owner and pages its fifty-five recorded members fifty at a time, in source order,
      // each page's statuses and verdicts read by one identity-mode summary query, never one inspection per member.
      const turnIds = session.group?.sources.turns.execution_ids ?? [];
      expect(turnIds, surface).toHaveLength(55);
      for (const [offset, shown] of [[0, turnIds.slice(0, 50)], [50, turnIds.slice(50)]] as const) {
        const requests: WireRequest[] = [];
        const counting: Executor = { run: (batch, signal) => (requests.push(...batch), executor.run(batch, signal)) };
        const group = data(await loadExecution({ executionId: session.execution_id, node: 'input:turns', members: offset }, { executor: counting }), surface);
        expect(group.status, surface).toMatchObject({ group_id: 'ui-conversation', owner_card_uid: declared(support).uid, result: { outcome: { verdict: 'passed' } } });
        expect(group.members?.page.map((member) => [member.execution_id, member.status, member.verdict]), surface).toEqual(shown.map((id) => [id, 'completed', 'passed']));
        expect([group.members?.offset, group.members?.total], surface).toEqual([offset, 55]);
        expect(group.inputs, surface).toBeUndefined();
        expect(requests.filter((request) => request.op === 'bifrost.query'), surface).toHaveLength(1);
        expect(requests.filter((request) => request.op === 'verification.get_execution'), surface).toHaveLength(1);
      }
    }
  } finally {
    await mcp.close();
  }

  // Cancel after completion: the terminal state wins, and the judged result stays readable.
  const late = await client.httpAuth(`${server.baseUrl}/v1/verification/executions/${refused}/cancel`, { method: 'POST' });
  expect([late.status, await late.json()]).toEqual([200, { execution_id: refused, status: 'completed' }]);
  expect(data(await loadExecution({ executionId: refused }, { executor: nodeExecutor(client) }), 'late').status.result?.outcome.verdict).toBe('failed');

  // A turn observed after the session was judged joins no recorded membership: the judged execution keeps its fifty-five pinned members and verdict.
  const later = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await later.startBifrost();
  await later.run('agent').observe.verify('turn-check', { turn: 56, answer: 'answer 56' }, { positional: true, group_id: 'ui-conversation' });
  await later.shutdown();
  server.flushBifrost();
  const pinned = data(await loadExecution({ executionId: session.execution_id, node: 'input:turns' }, { executor: nodeExecutor(client) }), 'later turn');
  expect([pinned.members?.total, pinned.members?.page.map((member) => member.execution_id)]).toEqual([55, session.group?.sources.turns.execution_ids.slice(0, 50)]);
  expect(pinned.status.result?.outcome.verdict).toBe('passed');

  // A second drift window of the same binding: its history holds both windows, oldest first, ending at the viewed one; the first window's own history is unchanged.
  const sampler = WyrdState.fromPath(assistant.bundle, { client: WyrdClient.connect({ credential: assistant.key }) });
  await sampler.startBifrost();
  for (let sample = 0; sample < 100; sample += 1) await sampler.run('model').observe.submit('latency-drift', { latency: 99 });
  await sampler.shutdown();
  server.flushBifrost();
  server.makeBindingDue(schedule);
  const windows = async () => {
    server.flushBifrost();
    const [read] = await nodeExecutor(client).run([{ op: 'bifrost.query', sql: 'SELECT execution_id FROM bifrost.verification.results WHERE binding_id = $1 ORDER BY ended_at', params: [schedule], max_rows: 10 }]);
    return read.ok ? read.value.rows.map(([id]) => String(id)) : [];
  };
  await vi.waitFor(async () => expect(await windows()).toHaveLength(2), { timeout: 90_000, interval: 1_000 });
  const [, second] = await windows();
  for (const [surface, executor] of [['node', nodeExecutor(client)], ['mcp', (await mcpOver(server.baseUrl, client)).executor]] as const) {
    const points = async (executionId: string) => {
      const loaded = data(await loadExecution({ executionId }, { executor }), surface).drift;
      return loaded?.state === 'populated' ? loaded.data.history.map((point) => point.execution_id) : [];
    };
    expect(await points(second), surface).toEqual([drifted, second]);
    expect(await points(drifted), surface).toEqual([drifted]);
  }

  // Another tenant reads none of them, by ID alone, through either host.
  const outsider = WyrdClient.connect({ credential: server.bootstrapServiceInTenant(server.seedTenant('ui-judged-foreign'), ['admin'], 'ui-judged-admin') });
  // A principal that may read executions only: the recorded judgments and the retained inputs load, and the Verifier's definition, a separate Card read, is denied.
  const limited = WyrdClient.connect({ credential: server.scopedApiKey('ui_judged_narrow', ['executions:read']) });
  const [foreignMcp, narrowMcp] = [await mcpOver(server.baseUrl, outsider), await mcpOver(server.baseUrl, limited)];
  try {
    for (const [surface, foreign, narrow] of [['node', nodeExecutor(outsider), nodeExecutor(limited)], ['mcp', foreignMcp.executor, narrowMcp.executor]] as const) {
      for (const executionId of [refused, drifted, session.execution_id])
        expect((await loadExecution({ executionId }, { executor: foreign })).result, surface).toMatchObject({ state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } });
      const partial = data(await loadExecution({ executionId: refused, node: 'input:answer' }, { executor: narrow }), surface);
      expect(partial.status.result?.outcome.verdict, surface).toBe('failed');
      // With the definition denied, recorded progress is the only list left to select from, so it is read.
      expect(partial.invocations, surface).toMatchObject({ state: 'populated', data: { items: [{ state: 'requirement', outcome: 'failed', producer: { step_id: 'says-yes' } }] } });
      expect([partial.definition, partial.inputs], surface).toMatchObject([
        { state: 'denied', problem: { code: DENIED } },
        { state: 'populated', data: { kind: 'json', value: 'no' } }
      ]);
    }
  } finally {
    await foreignMcp.close();
    await narrowMcp.close();
  }
});

judged('Verify lists executions with and without a recorded result as one authorized population through every host', async ({ server, assistant, state }) => {
  const cards = await Cards.connect();
  const client = WyrdClient.connect();
  const token = await client.accessToken();
  const bindingWith = async (owner: Exact, field: string) => {
    for (const id of (await cards.get(owner)).status?.verification?.binding_ids ?? []) {
      const response = await fetch(`${server.baseUrl}/v1/verification/bindings/${id}`, { headers: { 'x-wyrd-access-token': `Bearer ${token}` } });
      if (((await response.json()) as Record<string, unknown>)[field]) return id;
    }
    throw new Error(`${owner.name} has no binding with ${field}`);
  };
  const submit = async (verifier: string, answer: string) => {
    const submitted = await state.run('agent').observe.submit(verifier, { answer });
    if (submitted.kind !== 'queued') throw new Error(`${verifier} queues an execution`);
    await submitted.execution.wait({ timeoutMs: 60_000 });
    return submitted.execution.id;
  };
  // Ordinary Run executions: one failed, one passed.
  const refused = await submit('answer-check', 'no');
  const agreed = await submit('answer-judged', 'yes');
  // Drift: one scheduled window far from its fitted baseline.
  const latency = (await cards.get({ kind: 'Verifier', name: 'latency-drift', version: '1.0.0' })).metadata.uid as string;
  server.waitForBaseline(latency, 90_000);
  await state.startBifrost();
  for (let sample = 0; sample < 100; sample += 1) await state.run('model').observe.submit('latency-drift', { latency: 99 });
  await state.shutdown();
  server.flushBifrost();
  const schedule = await bindingWith(exact(assistant.service), 'next_run_at');
  server.makeBindingDue(schedule);
  const drifted = (await scheduledResult(server, schedule, 90_000)).execution_id;
  // A session: three direct turns of one conversation, then the group execution that judges them together.
  const support = await cards.declareFromPath(fixture('cards/verify_in_real_time/support.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-verify-'));
  await cards.pull(support.root, bundle);
  const { key } = await runtimeAccount({ kind: 'Service', name: support.root.name });
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await desk.startBifrost();
  for (const turn of [1, 2, 3]) await desk.run('agent').observe.verify('turn-check', { turn, answer: `answer ${turn}` }, { positional: true, group_id: 'ui-verify-conversation' });
  await desk.shutdown();
  const session = await groupExecution(server, await bindingWith(exact(declared(support)), 'group_end'), 90_000);
  const turns = session.group?.sources.turns.execution_ids ?? [];
  // A hosted Verifier, whose step can be held waiting for memory, and one execution cancelled while held.
  const capacity = await cards.declareFromPath(fixture('cards/verification_capacity/capacity-desk.yaml'));
  const capacityBundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-verify-capacity-'));
  await cards.pull(capacity.root, capacityBundle);
  const capacityRoot = declared(capacity);
  const counter = WyrdState.fromPath(capacityBundle, { client: WyrdClient.connect({ credential: (await runtimeAccount({ kind: 'Service', name: capacityRoot.name })).key, workloadUid: capacityRoot.uid }) });
  await counter.startBifrost();
  const stopped = server.holdPublications('ui-verify-stopped').executionId;
  expect((await client.httpAuth(`${server.baseUrl}/v1/verification/executions/${stopped}/cancel`, { method: 'POST' })).status).toBe(200);
  server.flushBifrost();

  const range = { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() };
  const named = (read: QueryResult) => read.rows.map((row) => Object.fromEntries(read.columns.map((column, at) => [column.name, row[at]])));
  const total = (read: QueryResult) => read.rows.reduce((sum, row) => sum + Number(row[row.length - 1]), 0);
  /** One page of the list as named rows, or the reason it is empty. */
  const page = async (input: Record<string, unknown>, executor: Executor) => {
    const loaded = await loadRecordTable({ signal: 'executions', ...input } as never, { executor, range });
    if (loaded.result.state === 'empty') return { rows: [], older: undefined, reason: loaded.result.reason };
    if (loaded.result.state !== 'populated') throw new Error(JSON.stringify(loaded.result));
    return { rows: named(loaded.result.data.rows), older: loaded.result.data.page?.older, reason: undefined };
  };
  /** Every row of the list, read three at a time. */
  const all = async (input: Record<string, unknown>, executor: Executor) => {
    const rows: Record<string, unknown>[] = [];
    for (let read = await page({ ...input, limit: 3 }, executor); ; read = await page({ ...input, limit: 3, after: read.older }, executor)) {
      rows.push(...read.rows);
      if (!read.older) return rows;
    }
  };
  const facets = async (where: readonly object[], executor: Executor) => {
    const loaded = await loadFacetRail({ signal: 'executions', facets: ['status', 'verdict', 'verifier_card_uid'], where } as never, { executor, range });
    if (loaded.result.state !== 'populated') throw new Error(JSON.stringify(loaded.result));
    return loaded.result.data.facets.map((facet) => facet.values);
  };

  // The Verify discovery read runs over the same population: its facets and both charts count every listed execution.
  const discovered = await loadExecutionDiscovery({ signal: 'executions', facets: ['status', 'verdict', 'verifier_card_uid'] }, { executor: nodeExecutor(client), range });
  const listed = await all({}, nodeExecutor(client));
  if (discovered.facets.result.state !== 'populated') throw new Error(JSON.stringify(discovered.facets.result));
  expect(discovered.facets.result.data.facets.map((facet) => total(facet.values))).toEqual(Array(3).fill(listed.length));
  expect(discovered.facets.result.data.facets.map((facet) => facet.values.rows)).toEqual((await facets([], nodeExecutor(client))).map((values) => values.rows));
  for (const chart of [discovered.charts.verdicts, discovered.charts.verifiers]) {
    if (chart.result.state !== 'populated') throw new Error(JSON.stringify(chart.result));
    expect(total(chart.result.data)).toBe(listed.length);
  }
  const verifierCount = new Set(listed.map((each) => each.verifier_card_uid)).size;
  expect([discovered.charts.verifierSeries.top.length, discovered.charts.verifierSeries.more]).toEqual([Math.min(3, verifierCount), Math.max(0, verifierCount - 3)]);
  // No execution here recorded a Repository subject, whatever its subject's name: the Repository facet counts all of them as none.
  const repositories = await loadFacetRail({ signal: 'executions', facets: ['repository'] }, { executor: nodeExecutor(client), range });
  expect(repositories.result).toMatchObject({ state: 'populated', data: { facets: [{ column: 'repository', values: { rows: [[null, listed.length]] } }] } });

  // Separate facets and charts preserve the original aggregates, including the top-three/other series.
  const discoveryColumns = ['status', 'verdict', 'verifier_card_uid', 'service_name', 'subject_name', 'run_id', 'group_id'];
  // The charts bin the range into at most 48 bars, whatever its span.
  const separate = await loadExecutionDiscovery({ signal: 'executions', facets: discoveryColumns }, { executor: nodeExecutor(client), range });
  const bucket = separate.charts.bucket ?? 0;
  expect(Math.ceil((Date.parse(range.to) - Date.parse(range.from)) / bucket)).toBeLessThanOrEqual(48);
  const verifyOriginal = [...discoveryColumns.map((column) => `verify-facet-${column}`), 'verify-chart-verdict', 'verify-chart-verifier'].map((id) => originalRead(id, `${bucket / 1000} seconds`, range));
  const verifyBefore = await readAll(nodeExecutor(client), verifyOriginal);
  if (separate.facets.result.state !== 'populated' || separate.charts.verdicts.result.state !== 'populated' || separate.charts.verifiers.result.state !== 'populated') throw new Error(JSON.stringify(separate));
  separate.facets.result.data.facets.forEach((facet, index) => expect(multiset(facet.values.rows), facet.column).toEqual(multiset(verifyBefore.values[index].rows)));
  // Both charts bin from the range start (the original binned from the epoch), so each bar starts a whole number of buckets after it and each series keeps the original's total.
  const fromRange = (rows: readonly (readonly unknown[])[]) => rows.every((row) => (Date.parse(String(row[0])) - Date.parse(range.from)) % bucket === 0);
  const perSeries = (rows: readonly (readonly unknown[])[], series = 1, count = 2) => {
    const sums = new Map<unknown, number>();
    for (const row of rows) sums.set(row[series], (sums.get(row[series]) ?? 0) + Number(row[count]));
    return sums;
  };
  expect(fromRange(separate.charts.verdicts.result.data.rows)).toBe(true);
  expect(perSeries(separate.charts.verdicts.result.data.rows)).toEqual(perSeries(verifyBefore.values[7].rows));
  const chartRows = named(separate.charts.verifiers.result.data);
  expect(fromRange(separate.charts.verifiers.result.data.rows)).toBe(true);
  const kept = chartRows.filter((row) => row.verifier !== null).map((row) => [row.at, row.verifier, row.executions]);
  const namedUids = new Set(kept.map((row) => row[1]));
  const original = perSeries(verifyBefore.values[8].rows);
  expect(perSeries(kept)).toEqual(new Map([...original].filter(([uid]) => namedUids.has(uid))));
  const folded = chartRows.filter((row) => row.verifier === null).reduce((sum, row) => sum + Number(row.executions), 0);
  expect(folded).toBe([...original].filter(([uid]) => !namedUids.has(uid)).reduce((sum, [, n]) => sum + n, 0));

  // Unfinished work: under contended memory each claim returns a queued execution to the queue, so it is listed once, unfinished,
  // with no verdict.
  const memory = server.occupyHostedMemory(64 << 20);
  const claimed = await counter.run('agent').observe.submit('adds-one', { answer: 2 });
  if (claimed.kind !== 'queued') throw new Error('adds-one queues an execution');
  const running = claimed.execution.id;
  server.flushBifrost();
  const unfinished = (await all({}, nodeExecutor(client))).filter((row) => row.execution_id === running);
  expect(unfinished.map((row) => row.verdict)).toEqual([null]);
  expect(['queued', 'pending']).toContain(unfinished[0].status);
  // Given memory it finishes, and the list follows its newest recorded status.
  memory.release();
  await claimed.execution.wait({ timeoutMs: 60_000 });
  await counter.shutdown();
  server.flushBifrost();

  const mcp = await mcpOver(server.baseUrl, client);
  try {
    for (const [surface, direct] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      const ops: string[] = [];
      const executor: Executor = { run: (requests, signal) => (ops.push(...requests.map((request) => request.op)), direct.run(requests, signal)) };
      // Every accepted execution is one row, whatever its origin, exactly once across pages.
      const rows = await all({}, executor);
      const ids = rows.map((row) => row.execution_id);
      expect(new Set(ids).size, surface).toBe(ids.length);
      expect(ids, surface).toEqual(expect.arrayContaining([refused, agreed, drifted, session.execution_id, ...turns, running, stopped]));
      const row = (id: string) => rows.find((each) => each.execution_id === id) as Record<string, unknown>;
      // Status and verdict are separate recorded facts, with the exact Verifier and the recorded correlations.
      expect(row(refused), surface).toMatchObject({ status: 'completed', verdict: 'failed', verifier_card_uid: assistant.answerCheck.uid, group_id: null });
      expect(row(agreed), surface).toMatchObject({ status: 'completed', verdict: 'passed' });
      expect(row(drifted), surface).toMatchObject({ status: 'completed', verdict: 'failed', verifier_card_uid: latency, run_id: null });
      expect(row(session.execution_id), surface).toMatchObject({ status: 'completed', verdict: 'passed', group_id: 'ui-verify-conversation' });
      expect(turns.map((id) => [row(id).status, row(id).verdict, row(id).group_id]), surface).toEqual(turns.map(() => ['completed', 'passed', 'ui-verify-conversation']));
      expect(row(refused).run_id, surface).toEqual(expect.any(String));
      // The execution that was running is now completed with its verdict; the one cancelled while held has its recorded status and no verdict.
      expect([row(running).status, row(running).verdict], surface).toEqual(['completed', 'passed']);
      expect([row(stopped).status, row(stopped).verdict], surface).toEqual(['cancelled', null]);
      // Every queued row agrees with the execution's own exact read.
      for (const id of [refused, agreed, drifted, session.execution_id, running]) {
        const [live] = await direct.run([{ op: 'verification.get_execution', execution_id: id }]);
        expect(live.ok && [live.value.status, live.value.result?.outcome.verdict, live.value.result?.verifier.uid], surface).toEqual([row(id).status, row(id).verdict, row(id).verifier_card_uid]);
        // The row also carries the exact subject Card and the identity of its selected result.
        expect(live.ok && live.value.result?.subject.uid, surface).toBe(row(id).subject_card_uid);
        expect(row(id).result_id, surface).toEqual(expect.any(String));
      }
      const [cancelled] = await direct.run([{ op: 'verification.get_execution', execution_id: stopped }]);
      expect(cancelled.ok && cancelled.value.status, surface).toBe('cancelled');

      // Facets and both charts count the same population the pages hold.
      const [statuses, verdicts, verifiers] = await facets([], executor);
      const { charts } = await loadExecutionDiscovery({ signal: 'executions', facets: ['status', 'verdict', 'verifier_card_uid'] }, { executor, range });
      if (charts.verdicts.result.state !== 'populated' || charts.verifiers.result.state !== 'populated') throw new Error(`${surface}: ${JSON.stringify(charts)}`);
      expect([total(statuses), total(verdicts), total(verifiers), total(charts.verdicts.result.data), total(charts.verifiers.result.data)], surface).toEqual(Array(5).fill(rows.length));
      const count = (read: QueryResult, value: unknown) => Number(read.rows.find((each) => each[0] === value)?.[1] ?? 0);
      for (const status of ['completed', 'running', 'cancelled', 'pending', 'not recorded']) expect(count(statuses, status), `${surface} ${status}`).toBe(rows.filter((each) => each.status === status).length);
      for (const verdict of ['passed', 'failed', null]) expect(count(verdicts, verdict), `${surface} ${verdict}`).toBe(rows.filter((each) => each.verdict === verdict).length);
      // No recorded verdict is its own neutral chart series, never a verdict.
      expect(named(charts.verdicts.result.data).filter((each) => each.verdict === 'no verdict').reduce((sum, each) => sum + Number(each.executions), 0), surface).toBe(count(verdicts, null));

      // Status and verdict combine across pages, and the facets under the same clauses count the same rows.
      const failed = [{ column: 'status', value: 'completed' }, { column: 'verdict', value: 'failed' }];
      const failures = await all({ where: failed }, executor);
      expect(failures.map((each) => each.execution_id).sort(), surface).toEqual(rows.filter((each) => each.verdict === 'failed').map((each) => each.execution_id).sort());
      expect((await facets(failed, executor)).map(total), surface).toEqual(Array(3).fill(failures.length));
      // One exact Verifier, by its recorded UID; a session; no recorded verdict.
      expect((await all({ where: [{ column: 'verifier_card_uid', value: assistant.answerCheck.uid }] }, executor)).map((each) => each.execution_id), surface).toEqual([refused]);
      expect((await all({ where: [{ column: 'group_id', value: 'ui-verify-conversation' }] }, executor)).map((each) => each.execution_id).sort(), surface).toEqual([session.execution_id, ...turns].sort());
      expect((await all({ where: [{ column: 'verdict', value: null }] }, executor)).map((each) => each.execution_id).sort(), surface).toEqual([stopped]);
      // An incompatible combination is empty, and says so.
      expect(await page({ where: [{ column: 'status', value: 'cancelled' }, { column: 'verdict', value: 'passed' }] }, executor), surface).toMatchObject({ rows: [], reason: 'No execution matches these filters in this window.' });
      // An earlier range holds nothing.
      expect((await loadRecordTable({ signal: 'executions' }, { executor, range: BEFORE })).result.state, surface).toBe('empty');
      // Bounded shared queries only: no execution's status or details was read to build the list, counts or charts.
      expect(new Set(ops), surface).toEqual(new Set(['bifrost.query']));
      const openedReads: WireRequest[] = [];
      const opened = data(await loadExecution({ executionId: agreed }, { executor: {
        run: (requests, signal) => (openedReads.push(...requests), direct.run(requests, signal))
      } }), surface);
      expect(opened.status.result?.outcome.verdict, surface).toBe(row(agreed).verdict);
      expect(opened.status.result?.subject.uid, surface).toBe(row(agreed).subject_card_uid);
      expect(opened.invocations, surface).toBeUndefined();
      expect(openedReads.map((read) => read.op), surface).toEqual(['verification.get_execution', 'cards.get_by_ref']);
    }
  } finally {
    await mcp.close();
  }

  // Another tenant sees no row, count or chart bucket; a principal without the query permission is refused, never shown an empty list.
  const foreignKey = server.bootstrapServiceInTenant(server.seedTenant('ui-verify-foreign'), ['admin'], 'ui-verify-admin');
  const outsider = { executor: nodeExecutor(WyrdClient.connect({ credential: foreignKey })), range };
  expect((await loadRecordTable({ signal: 'executions' }, outsider)).result.state).toBe('empty');
  expect((await loadFacetRail({ signal: 'executions', facets: ['status', 'verdict'] }, outsider)).result.state).toBe('empty');
  const { charts: foreignCharts } = await loadExecutionDiscovery({ signal: 'executions', facets: ['status'] }, outsider);
  expect([foreignCharts.verdicts.result.state, foreignCharts.verifiers.result.state]).toEqual(['empty', 'empty']);
  // `verifier:read` alone opens exact executions but grants no discovery read: every panel is denied whole.
  const narrowKey = server.scopedApiKey('ui_verify_narrow', ['verifier:read']);
  const narrowNode = nodeExecutor(WyrdClient.connect({ credential: narrowKey }));
  let narrowBatches = 0;
  const countingExecutor: Executor = {
    run(requests, signal) {
      narrowBatches += 1;
      return narrowNode.run(requests, signal);
    }
  };
  const narrow = { executor: countingExecutor, range };
  const { charts: refusedCharts } = await loadExecutionDiscovery({ signal: 'executions', facets: ['status'] }, narrow);
  for (const loaded of [await loadRecordTable({ signal: 'executions' }, narrow), await loadFacetRail({ signal: 'executions', facets: ['status'] }, narrow), refusedCharts.verdicts, refusedCharts.verifiers])
    expect(loaded.result).toMatchObject({ state: 'denied', problem: { code: DENIED } });
  // The list, standalone facet, discovery facet and each chart issue independent reads, with no dependent read after a refusal.
  expect(narrowBatches).toBe(5);

  // BFF and custom app: the same rows for this tenant's session, nothing for another tenant's.
  env.WYRD_SERVER_URL = server.baseUrl;
  const failedBody = JSON.stringify({ component: 'RecordTable', input: { signal: 'executions', where: [{ column: 'verdict', value: 'failed' }] }, range });
  const app = async (body = failedBody) => JSON.parse(await (await loadExamplePanel({ request: new Request('http://app.test/view/load', { method: 'POST', body }) } as never)).text());
  const signedIn = async (tenant: string, credential: string) => {
    const url = new URL(`http://ui.test/t/${tenant}/ui/load`);
    const cookies = jar();
    await browserSessions.signInWithApiKey(tenant, credential, url, cookies);
    return { url, browserSession: await browserSessions.read(tenant, url, cookies) };
  };
  const bff = async ({ url, browserSession }: Awaited<ReturnType<typeof signedIn>>, body = failedBody) =>
    (await loadPanel({ locals: { browserSession }, request: new Request(url, { method: 'POST', body, headers: { 'content-type': 'application/json' } }) } as never)).json();
  const own = await signedIn('test-tenant-1', server.apiKey);
  const failedIds = [refused, drifted].sort();
  const idsOf = (loaded: { result: { state: string; data?: { rows: QueryResult } } }) => (loaded.result.state === 'populated' && loaded.result.data ? named(loaded.result.data.rows).map((each) => each.execution_id).sort() : loaded.result.state);
  expect(idsOf(await bff(own))).toEqual(failedIds);
  expect(idsOf(await bff(await signedIn('ui-verify-foreign', foreignKey)))).toBe('empty');
  const answered = await app();
  expect(JSON.stringify(answered)).not.toContain(server.apiKey);
  expect(idsOf(answered)).toEqual(failedIds);

  // Each chart is a plain Chart panel over the same population: the BFF and the custom app count every execution the pages hold.
  const { charts } = await loadExecutionDiscovery({ signal: 'executions', facets: ['status'] }, { executor: nodeExecutor(client), range });
  const everything = (await all({}, nodeExecutor(client))).length;
  for (const chart of [charts.verdicts, charts.verifiers]) {
    const chartBody = JSON.stringify({ component: 'Chart', input: chart.input, range });
    for (const loaded of [await bff(own, chartBody), await app(chartBody)]) {
      expect(loaded.result.state, JSON.stringify(loaded.result)).toBe('populated');
      expect(total(loaded.result.data)).toBe(everything);
    }
  }

  // The refusal and the other tenant's empty list read the same through MCP, the BFF and the custom app.
  const refusal = { result: { state: 'denied', problem: { code: DENIED } } };
  const [narrowMcp, foreignMcp] = [await mcpOver(server.baseUrl, WyrdClient.connect({ credential: narrowKey })), await mcpOver(server.baseUrl, WyrdClient.connect({ credential: foreignKey }))];
  try {
    expect(await loadRecordTable({ signal: 'executions' }, { executor: narrowMcp.executor, range })).toMatchObject(refusal);
    expect((await loadRecordTable({ signal: 'executions' }, { executor: foreignMcp.executor, range })).result.state).toBe('empty');
    expect((await loadFacetRail({ signal: 'executions', facets: ['status', 'verdict'] }, { executor: foreignMcp.executor, range })).result.state).toBe('empty');
    const { charts: foreignMcpCharts } = await loadExecutionDiscovery({ signal: 'executions', facets: ['status'] }, { executor: foreignMcp.executor, range });
    expect([foreignMcpCharts.verdicts.result.state, foreignMcpCharts.verifiers.result.state]).toEqual(['empty', 'empty']);
  } finally {
    await narrowMcp.close();
    await foreignMcp.close();
  }
  expect(await bff(await signedIn('test-tenant-1', narrowKey))).toMatchObject(refusal);
  vi.stubEnv('WYRD_API_KEY', narrowKey);
  const appDenied = await app();
  vi.stubEnv('WYRD_API_KEY', foreignKey);
  const appForeign = await app();
  vi.stubEnv('WYRD_API_KEY', server.apiKey);
  expect(appDenied).toMatchObject(refusal);
  expect(idsOf(appForeign)).toBe('empty');

  // The built HTML draws the list and its facets through host tools/call alone, each answered by the real MCP server.
  const host = new Client({ name: 'wyrd-ui-artifact-host', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await host.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: client.httpAuth }));
  const doc = {
    version: 'wyrd.view/v1',
    catalogId: 'wyrd.ui/v1',
    range,
    panels: [
      { id: 'list', component: 'RecordTable', input: { signal: 'executions', where: [{ column: 'verdict', value: null }] } },
      { id: 'facets', component: 'FacetRail', input: { signal: 'executions', facets: ['status', 'verdict'] } },
      { id: 'verdicts', component: 'Chart', input: charts.verdicts.input }
    ]
  };
  try {
    const built = await appBridgeView(doc, async (name, args) => ((await host.callTool({ name, arguments: args })).structuredContent ?? {}) as object);
    const list = () => built.document.querySelector('[data-panel="list"]') as Element;
    await vi.waitFor(() => expect(list().querySelectorAll('tbody tr')).toHaveLength(1));
    expect(list().textContent).toContain('cancelled');
    expect(list().textContent).toContain('none');
    expect(list().textContent).not.toMatch(/passed|failed/);
    await vi.waitFor(() => expect(built.document.querySelector('[data-panel="facets"]')?.textContent).toContain('completed'));
    await vi.waitFor(() => expect(built.document.querySelector('[data-panel="verdicts"] .legend')?.textContent).toContain('no verdict'));
    expect(new Set(built.calls.map((call) => call.name))).toEqual(new Set(['bifrost.query']));
  } finally {
    await host.close();
  }
  // The same built HTML behind another principal's host: a refusal is shown as a refusal, another tenant's list as empty.
  const artifactList = async (credential: string) => {
    const as = new Client({ name: 'wyrd-ui-artifact-host', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
    await as.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: WyrdClient.connect({ credential }).httpAuth }));
    try {
      // The whole tool result is relayed, so a refusal reaches the page as one.
      const view = await appBridgeView(doc, async (name, args) => (await as.callTool({ name, arguments: args })) as object);
      const text = () => view.document.querySelector('[data-panel="list"]')?.textContent ?? '';
      await vi.waitFor(() => expect(text()).toMatch(/WYRD_|No execution matches/));
      return text();
    } finally {
      await as.close();
    }
  };
  const artifactDenied = await artifactList(narrowKey);
  expect(artifactDenied).toContain(DENIED);
  expect(artifactDenied).not.toContain('No execution matches');
  expect(await artifactList(foreignKey)).toContain('No execution matches these filters in this window.');
  // A server that cannot be reached is a problem, never an empty list.
  const DOWN = 'http://127.0.0.1:9';
  const unreachable = { result: { state: 'error', problem: { code: expect.stringMatching(/^WYRD_/) } } };
  expect(await loadRecordTable({ signal: 'executions' }, { executor: nodeExecutor(WyrdClient.connect({ serverUrl: DOWN, credential: server.apiKey })), range })).toMatchObject(unreachable);
  const gone = await mcpOver(server.baseUrl, client);
  await gone.close();
  expect(await loadRecordTable({ signal: 'executions' }, { executor: gone.executor, range })).toMatchObject(unreachable);
  env.WYRD_SERVER_URL = DOWN;
  expect(await bff(own)).toMatchObject(unreachable);
  env.WYRD_SERVER_URL = server.baseUrl;
  vi.stubEnv('WYRD_SERVER_URL', DOWN);
  const appDown = await app();
  vi.stubEnv('WYRD_SERVER_URL', server.baseUrl);
  expect(appDown).toMatchObject(unreachable);
  const dark = await appBridgeView(doc, async () => {
    throw new Error('the host cannot reach its server');
  });
  await vi.waitFor(() => expect(dark.document.querySelector('[data-panel="list"]')?.textContent).toMatch(/WYRD_[A-Z0-9_]+/));
  expect(dark.document.querySelector('[data-panel="list"]')?.textContent).not.toContain('No execution matches');
});

/** A fresh deployment with the GitHub App mock, for a tenant that connects a repository. */
const reviewed = serverTest({ githubApp: true, perTest: true });
/** The same deployment, which also runs Verifiers. */
const deferred = serverTest({ githubApp: true, perTest: true, verificationRuntime: true });

/** An admin of the tenant after it connected installation 101 with `acme/api` (provider id 1), `acme/web` (2) and `more`. */
async function connectGithub(server: NativeWyrdTestServer, more: { id: number; fullName: string }[] = []): Promise<WyrdClient> {
  const github = server.githubApp;
  github.addInstallation(101, [
    { id: 1, fullName: 'acme/api' },
    { id: 2, fullName: 'acme/web' },
    ...more
  ]);
  github.addUser('octo', [101]);
  github.signIn('octo');
  github.installTarget(101);
  const key = server.bootstrapService(['admin'], 'verify_repository_admin');
  const admin = WyrdClient.connect({ credential: key });
  const connection = await (await GithubConnection.connect({ client: admin })).begin();
  expect(signInGithubBrowser(server.baseUrl, server.tenantSlug, key).open(connection.authorization_url).status).toBe(200);
  return admin;
}

deferred('Verify lists an execution waiting for deferred evidence by its recorded status', async ({ server }) => {
  // The repository's `ci-gate` Verifier needs a `ci` input that CI publishes later, so its pull request execution parks.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  await (await Cards.connect({ client: admin })).declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  github.setPullRequest(2, 7, 'b1'.repeat(20), 'a1'.repeat(20));
  expect(github.deliverPullRequest(server.baseUrl, 101, 2, 7, 'opened')).toBe(202);

  const context = { executor: nodeExecutor(admin), range: { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() } };
  let rows: readonly (readonly unknown[])[] = [];
  await vi.waitFor(
    async () => {
      server.flushBifrost();
      const loaded = await loadRecordTable({ signal: 'executions', columns: ['execution_id', 'status', 'verdict'], where: [{ column: 'status', value: 'waiting' }] }, context);
      rows = loaded.result.state === 'populated' ? loaded.result.data.rows.rows : [];
      expect(rows).toHaveLength(1);
    },
    { timeout: 30_000, interval: 500 }
  );
  const [[id, status, verdict]] = rows;
  expect([status, verdict]).toEqual(['waiting', null]);
  // The list's status is the one the execution's own exact read reports, with the input it waits for.
  const [live] = await context.executor.run([{ op: 'verification.get_execution', execution_id: id as string }]);
  expect(live.ok && [live.value.status, live.value.waiting]).toEqual(['waiting', ['ci']]);
});

reviewed('Verify lists pending work admitted for a pull request by its recorded status', async ({ server }) => {
  // The tenant connects installation 101 and declares the review policy of its repository `acme/api` (provider id 1).
  const github = server.githubApp;
  const admin = await connectGithub(server);
  await declarePolicy(await Cards.connect({ client: admin }), github.host, 'acme/api', 'minimal');

  // The pull request opens and is then pushed to, which supersedes its first execution. This deployment runs no Verifier, so the second stays pending.
  github.setPullRequest(1, 7, 'b1', 'a1');
  expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'opened')).toBe(202);
  github.setPullRequest(1, 7, 'b1', 'b2');
  expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'synchronize')).toBe(202);

  const context = { executor: nodeExecutor(admin), range: { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() } };
  const list = async (where: { column: string; value: string }[]) => {
    server.flushBifrost();
    const loaded = await loadRecordTable({ signal: 'executions', columns: ['origin', 'status', 'verdict'], where }, context);
    if (loaded.result.state !== 'populated') return [];
    const { columns, rows } = loaded.result.data.rows;
    return rows.map((row) => Object.fromEntries(columns.map((column, at) => [column.name, row[at]])));
  };

  // The superseded execution is listed as cancelled and its successor as pending, neither with a verdict.
  await vi.waitFor(async () => expect((await list([])).map((row) => [row.status, row.verdict]).sort()).toEqual([['cancelled', null], ['pending', null]]), { timeout: 30_000, interval: 500 });

  // The pending row is the execution its own exact read describes.
  const [pending] = await list([{ column: 'status', value: 'pending' }]);
  expect(pending.origin).toBe('pull_request');
  const [live] = await context.executor.run([{ op: 'verification.get_execution', execution_id: pending.execution_id as string }]);
  expect(live.ok && live.value.status).toBe('pending');
  // Status and verdict combine: unfinished work has no verdict, so pending work that passed matches nothing.
  expect(await list([{ column: 'status', value: 'pending' }, { column: 'verdict', value: 'passed' }])).toEqual([]);

  // A changed policy is a new version of the same Repository Card; the next push admits an execution under it.
  await declarePolicy(await Cards.connect({ client: admin }), github.host, 'acme/api', 'reviewed');
  github.setPullRequest(1, 7, 'b1', 'b3');
  expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'synchronize')).toBe(202);
  const shown = async (where: { column: string; value: string }[]) => {
    server.flushBifrost();
    const loaded = await loadRecordTable({ signal: 'executions', columns: ['subject_kind', 'subject_name', 'subject_version', 'repository', 'pull_request'], where }, context);
    if (loaded.result.state !== 'populated') return [];
    const { columns, rows } = loaded.result.data.rows;
    return rows.map((row) => Object.fromEntries(columns.map((column, at) => [column.name, row[at]])));
  };
  await vi.waitFor(async () => expect(await shown([])).toHaveLength(3), { timeout: 30_000, interval: 500 });
  const rows = await shown([]);
  const name = rows[0].subject_name as string;
  // Every row is the Repository it recorded as its subject, across both versions, and names its pull request with the provider identity and generation its review record holds.
  expect(rows.map((row) => [row.subject_kind, row.repository])).toEqual(Array(3).fill(['Repository', name]));
  expect(new Set(rows.map((row) => row.subject_version)).size).toBe(2);
  expect(rows.map((row) => [row.pull_request, row.pr_host, row.pr_repository_id, Number(row.pr_number)])).toEqual(Array(3).fill([`${name}#7`, github.host, '1', 7]));
  expect(rows.every((row) => typeof row.review_set === 'string')).toBe(true);
  // The Repository filter and facet name the same rows by that identity alone; no pull request review record is read to count them.
  expect((await shown([{ column: 'repository', value: name }])).map((row) => row.execution_id).sort()).toEqual(rows.map((row) => row.execution_id).sort());
  const reads: WireRequest[] = [];
  const counted = await loadFacetRail({ signal: 'executions', facets: ['repository'] }, { ...context, executor: { run: (requests, signal) => (reads.push(...requests), context.executor.run(requests, signal)) } });
  expect(counted.result).toMatchObject({ state: 'populated', data: { facets: [{ column: 'repository', values: { rows: [[name, 3]] } }] } });
  expect(reads.map((read) => read.op === 'bifrost.query' && read.sql.includes('pull_request_reviews'))).toEqual([false]);
  // A pull request filter reads the review record and finds the same rows.
  expect((await shown([{ column: 'pull_request', value: `${name}#7` }])).length).toBe(3);

  // A Service Card shares the Repository's name and records one direct execution.
  const service = mkdtempSync(join(tmpdir(), 'wyrd-ui-same-name-'));
  copyFileSync(fixture('cards/observe_a_run/service-check.yaml'), join(service, 'service-check.yaml'));
  writeFileSync(join(service, 'service.yaml'), `apiVersion: wyrd/v1\nkind: Service\nmetadata: {name: ${name}, version: 1.0.0}\nspec:\n  service_type: agent\n  verified_by:\n    - verifier: ./service-check.yaml\n`);
  const cards = await Cards.connect({ client: admin });
  const declaredService = await cards.declareFromPath(join(service, 'service.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-same-name-bundle-'));
  await cards.pull(declaredService.root, bundle);
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: (await runtimeAccount({ kind: 'Service', name }, admin)).key }) });
  const direct = await desk.run().observe.verify('service-check', 'yes');
  await desk.shutdown();
  await vi.waitFor(async () => expect(await shown([])).toHaveLength(4), { timeout: 30_000, interval: 500 });
  const sameName = (await shown([])).filter((row) => row.subject_kind !== 'Repository');
  expect(sameName.map((row) => [row.execution_id, row.subject_kind, row.subject_name, row.repository])).toEqual([[direct.execution_id, 'Service', name, null]]);
  // The Repository filter and facet still name the three Repository executions alone; the subject name names all four.
  expect((await shown([{ column: 'repository', value: name }])).map((row) => row.execution_id).sort()).toEqual(rows.map((row) => row.execution_id).sort());
  expect((await shown([{ column: 'subject_name', value: name }])).length).toBe(4);
  const recounted = await loadFacetRail({ signal: 'executions', facets: ['repository'] }, context);
  if (recounted.result.state !== 'populated') throw new Error(JSON.stringify(recounted.result));
  expect(recounted.result.data.facets[0].values.rows.filter(([value]) => value !== null)).toEqual([[name, 3]]);

  // A custom Card-read role at the Repository family: Card read compiles to execution read at that family, so it reads the three Repository executions and not the same-name Service's.
  const principals = await Principals.connect({ client: admin });
  await principals.putRole('repository_reader', { operations: [{ resource: 'cards', action: 'read' }] });
  const family = WyrdClient.connect({
    credential: (await principals.createServicePrincipal({ name: 'verify-family-reader', assignments: [{ role: 'repository_reader', scope: { card: { family: { kind: 'Repository', name } } } }] })).credential
  });
  const familyContext = { ...context, executor: nodeExecutor(family) };
  const familyList = await loadRecordTable({ signal: 'executions', columns: ['subject_kind'], where: [{ column: 'pull_request', value: `${name}#7` }] }, familyContext);
  if (familyList.result.state !== 'populated') throw new Error(JSON.stringify(familyList.result));
  expect(familyList.result.data.rows.rows.length).toBe(3);
  expect((await loadRecordTable({ signal: 'executions', where: [{ column: 'subject_name', value: name }] }, familyContext)).result).toMatchObject({ state: 'populated', data: { rows: { rows: { length: 3 } } } });
  // The Verifier facet counts its executions, and only the Verifier names it was not granted are refused: that section shows the UID while the counts stay.
  const familySupport = await verifySupport([], [{ signal: 'executions', facets: ['verifier_card_uid'] }, { signal: 'executions', facets: ['pull_request'] }], familyContext);
  const verifierRows = familySupport.facets.verifier_card_uid.result.state === 'populated' ? familySupport.facets.verifier_card_uid.result.data.facets[0].values.rows : [];
  expect(verifierRows.reduce((sum, [, count]) => sum + Number(count), 0)).toBe(3);
  expect(verifierRows.map(([uid]) => familySupport.labels[String(uid)])).toEqual(verifierRows.map(() => undefined));
  expect(familySupport.facets.pull_request.result).toMatchObject({ state: 'populated', data: { facets: [{ values: { rows: [[`${name}#7`, 3]] } }] } });
  expect(familySupport.charts.verdicts.result.state).not.toBe('denied');

  // A custom role without execution read: the pull request filter is refused with the list and its facet, never dropped to show the unfiltered population.
  const refusedContext = { ...context, executor: nodeExecutor(WyrdClient.connect({ credential: server.scopedApiKey('verify_pr_denied', ['verifier:read']) })) };
  const prFilter = [{ column: 'pull_request', value: `${name}#7` }];
  expect((await loadRecordTable({ signal: 'executions', where: prFilter }, refusedContext)).result).toMatchObject({ state: 'denied', problem: { code: DENIED } });
  expect((await loadFacetRail({ signal: 'executions', facets: ['status'], where: prFilter }, refusedContext)).result).toMatchObject({ state: 'denied', problem: { code: DENIED } });
});

/** The `coding-verifier` statement every request of its `spans-reviewed` check carries. */
const LIVE_REVIEW = 'spans were reviewed live';
/** What a Chat Completions request carrying tool results contains. */
const TOOL_TURN = /"role"\s*:\s*"tool"/;
/** The trace the coding session's first turn names. */
const SESSION_TRACE = '7d3efb1b173fecfa5cf1d7a7e9c2a441';

/**
 * A server whose judge reviews a session's spans: it reads the span names of
 * the trace its answer names through `bifrost.query`, then passes citing the
 * first trace of the session; every other judge agrees.
 */
const traced = assistantTest({
  perTest: true,
  judge: (request) => {
    if (!request.body.includes(LIVE_REVIEW)) return judgeReply(AGREES);
    if (TOOL_TURN.test(request.body)) return judgeReply('{"outcome":"passed","reason":"the spans were read","citations":[{"slot":"traces","locator":{"json_pointer":"/0"}}]}');
    const [traceId] = request.body.match(/[0-9a-f]{32}/) ?? [];
    return toolTurn([toolCall('call-spans', 'bifrost.query', { sql: `SELECT name FROM bifrost.traces.spans WHERE trace_id = decode('${traceId}', 'hex') ORDER BY name`, max_rows: 10 })]);
  }
});

/** A deployment whose model answers every call ten seconds late, past a short Verifier limit. */
const stalled = assistantTest({ perTest: true, judge: () => ({ ...judgeReply('{"done":true}'), delayMs: 10_000 }) });

stalled('Verify lists a timed out and an errored execution by their recorded status', async ({ server, assistant: _ }) => {
  // The assistant fixture deploys the model on the gateway, which the desk's section reviewer calls.
  const cards = await Cards.connect();
  const desk = await cards.declareFromPath(fixture('cards/verifier_orchestration/orchestration-desk.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-deadline-'));
  await cards.pull(desk.root, bundle);
  const { key } = await runtimeAccount({ kind: 'Service', name: desk.root.name });
  const orchestration = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await orchestration.startBifrost();
  // `admission-deadline` allows itself three seconds; its one section review is still waiting on the model when they pass.
  const slow = await orchestration.run().observe.submit('admission-deadline', { sections: ['d0'] });
  // `admission-sweep` declares its sections as strings; the engine refuses a number before any step runs.
  const invalid = await orchestration.run().observe.submit('admission-sweep', { sections: [0] });
  if (slow.kind !== 'queued' || invalid.kind !== 'queued') throw new Error('both submissions queue an execution');

  const context = { executor: nodeExecutor(WyrdClient.connect()), range: { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() } };
  /** The executions the list shows under `status`, by column name. */
  const listed = async (status: string) => {
    server.flushBifrost();
    const loaded = await loadRecordTable({ signal: 'executions', columns: ['status', 'verdict'], where: [{ column: 'status', value: status }] }, context);
    if (loaded.result.state !== 'populated') return [];
    const { columns, rows } = loaded.result.data.rows;
    return rows.map((row) => Object.fromEntries(columns.map((column, at) => [column.name, row[at]])));
  };
  const expected = [
    { execution: slow.execution.id, status: 'timed_out', code: 'execution_timed_out' },
    { execution: invalid.execution.id, status: 'errored', code: 'input_invalid' }
  ];
  for (const { execution, status, code } of expected) {
    await vi.waitFor(
      async () => {
        const rows = await listed(status);
        expect(rows).toMatchObject([{ execution_id: execution, status, verdict: null }]);
        expect(rows).toHaveLength(1);
      },
      { timeout: 45_000, interval: 500 }
    );
    // The list's status is the one the execution's own exact read reports.
    const [live] = await context.executor.run([{ op: 'verification.get_execution', execution_id: execution }]);
    expect(live.ok && [live.value.status, live.value.error?.code]).toEqual([status, code]);
  }
  await orchestration.shutdown();
});

traced('Verify lists an execution retrying for a trace that has not landed by its recorded status', async ({ server, assistant: _ }) => {
  const cards = await Cards.connect();
  const policyDesk = await cards.declareFromPath(fixture('cards/verifier_building_blocks/policy-desk.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-retrying-'));
  await cards.pull(policyDesk.root, bundle);
  const { key } = await runtimeAccount({ kind: 'Service', name: policyDesk.root.name });
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await desk.startBifrost();
  // The check reads a trace nothing has written, so each attempt finds its evidence unavailable and the execution retries.
  const submitted = await desk.run().observe.submit('whole-trace', { trace: 'ab'.repeat(16) });
  if (submitted.kind !== 'queued') throw new Error('whole-trace queues an execution');
  const id = submitted.execution.id;

  const context = { executor: nodeExecutor(WyrdClient.connect()), range: { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() } };
  await vi.waitFor(
    async () => {
      server.flushBifrost();
      const loaded = await loadRecordTable({ signal: 'executions', columns: ['status', 'verdict'], where: [{ column: 'status', value: 'retrying' }] }, context);
      if (loaded.result.state !== 'populated') throw new Error(JSON.stringify(loaded.result));
      const { columns, rows } = loaded.result.data.rows;
      const listed = rows.map((row) => Object.fromEntries(columns.map((column, at) => [column.name, row[at]])));
      expect(listed).toMatchObject([{ execution_id: id, status: 'retrying', verdict: null }]);
      expect(listed).toHaveLength(1);
    },
    { timeout: 30_000, interval: 500 }
  );
  // The list's status is the one the execution's own exact read reports.
  const [live] = await context.executor.run([{ op: 'verification.get_execution', execution_id: id }]);
  expect(live.ok && [live.value.status, live.value.error?.code]).toEqual(['retrying', 'evidence_unavailable']);
  await desk.shutdown();
});

traced('a session judgment cites an exact trace: the citation leads to its pinned member and trace, a later span revises nothing, and trace reads keep their own permission', async ({ server, assistant: _ }) => {
  // A coding session of three turns; the first names a retained trace.
  await seedSignals(server, server.apiKey, { trace: SESSION_TRACE, service: 'coding-agent' });
  const cards = await Cards.connect();
  const coding = await cards.declareFromPath(fixture('cards/verify_in_real_time/coding.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-coding-'));
  await cards.pull(coding.root, bundle);
  const { principalId, key } = await runtimeAccount({ kind: 'Service', name: coding.root.name });
  // The judge reads spans as the Service, which needs the tool and query grants.
  server.scopedApiKey('ui_live_reader', ['tool:invoke', 'bifrost_query:read']);
  await (await Principals.connect()).bind({ subject: { principal: { id: principalId, kind: 'service' } }, role: 'ui_live_reader', scope: 'all' });
  const token = await WyrdClient.connect().accessToken();
  /** The binding of `owner` that judges a session when it ends. */
  const sessionBinding = async (owner: Exact) => {
    for (const id of (await cards.get(owner)).status?.verification?.binding_ids ?? []) {
      const response = await fetch(`${server.baseUrl}/v1/verification/bindings/${id}`, { headers: { 'x-wyrd-access-token': `Bearer ${token}` } });
      if (((await response.json()) as { group_end?: unknown }).group_end) return id;
    }
    throw new Error(`${owner.name} has no session binding`);
  };
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await desk.startBifrost();
  const run = desk.run('agent');
  const calls = [{ call: 'prompt', tests: 'passed' }, { call: 'edit', tests: 'failed' }, { call: 'test', tests: 'passed' }];
  for (const [index, call] of calls.entries()) await run.observe.verify('coding-turn', index === 0 ? { call, trace: SESSION_TRACE } : { call }, { group_id: 'ui-coding' });
  await desk.shutdown();
  const session = await groupExecution(server, await sessionBinding(exact(declared(coding))), 90_000);

  // Another Service ends a session under the same group id: the two stay apart by owner.
  const support = await cards.declareFromPath(fixture('cards/verify_in_real_time/support.yaml'));
  const supportBundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-coding-support-'));
  await cards.pull(support.root, supportBundle);
  const helpdesk = WyrdState.fromPath(supportBundle, { client: WyrdClient.connect({ credential: (await runtimeAccount({ kind: 'Service', name: support.root.name })).key }) });
  await helpdesk.startBifrost();
  for (const turn of [1, 2, 3]) await helpdesk.run('agent').observe.verify('turn-check', { turn, answer: `answer ${turn}` }, { positional: true, group_id: 'ui-coding' });
  await helpdesk.shutdown();
  const other = await groupExecution(server, await sessionBinding(exact(declared(support))), 90_000);
  server.flushBifrost();
  const members = session.group?.sources.traces.execution_ids ?? [];
  expect(members).toHaveLength(3);
  // Same group id, two owners: each judged execution names its own Service and pins only its own members.
  expect([session.group_id, other.group_id]).toEqual(['ui-coding', 'ui-coding']);
  expect([session.owner_card_uid, other.owner_card_uid]).toEqual([declared(coding).uid, declared(support).uid]);
  const otherMembers = other.group?.sources.turns.execution_ids ?? [];
  expect(otherMembers).toHaveLength(3);
  expect(members.filter((id) => otherMembers.includes(id))).toEqual([]);

  const client = WyrdClient.connect();
  const mcp = await mcpOver(server.baseUrl, client);
  /** The session's judgments and pinned members, as one host reads them. */
  const recorded = async (executor: Executor, surface: string) => {
    const judgment = data(await loadExecution({ executionId: session.execution_id, node: 'req:spans-reviewed' }, { executor }), surface);
    const sources = data(await loadExecution({ executionId: session.execution_id, node: 'input:traces' }, { executor }), surface);
    return { verdict: judgment.status.result?.outcome.verdict, requirements: judgment.status.result?.outcome.requirements, members: sources.members?.page.map((member) => member.execution_id) };
  };
  try {
    const before = await recorded(nodeExecutor(client), 'node');
    for (const [surface, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      // The judgment cites the first trace of the session by its exact slot and locator; membership is the recorded snapshot.
      const read = await recorded(executor, surface);
      expect(read, surface).toEqual(before);
      expect(read.verdict, surface).toBe('failed');
      expect(read.requirements?.find((each) => each.id === 'spans-reviewed'), surface).toMatchObject({ outcome: 'passed', citations: [{ slot: 'traces', locator: { json_pointer: '/0' } }] });
      expect(read.members, surface).toEqual(members);
      // The other owner's session, read by the same host, lists only its own members under its own owner.
      const theirs = data(await loadExecution({ executionId: other.execution_id, node: 'input:turns' }, { executor }), surface);
      expect([theirs.status.owner_card_uid, theirs.members?.page.map((member) => member.execution_id)], surface).toEqual([declared(support).uid, otherMembers]);
      // The cited position is the first pinned member, whose accepted input names the exact trace.
      const cited = data(await loadExecution({ executionId: members[0], node: 'input:trace' }, { executor }), surface);
      expect(JSON.stringify(cited.inputs), surface).toContain(SESSION_TRACE);
      // That exact trace is read by its ID alone, with no list range or filter.
      const waterfall = await loadTraceWaterfall({ traceId: SESSION_TRACE }, { executor });
      expect(waterfall.result.state, surface).toBe('populated');
      // A trace list over a later day does not hold this trace; the citation still opens it.
      const listed = await loadRecordTable({ signal: 'traces' }, { executor, range: { from: '2026-10-20T00:00:00Z', to: '2026-10-21T00:00:00Z' } });
      expect(['populated', 'empty'], surface).toContain(listed.result.state);
      expect(JSON.stringify(listed.result), surface).not.toContain(SESSION_TRACE);
    }

    // A span that arrives after the judgment joins the trace and revises neither the judgment nor the membership.
    const late = nanos(new Date().toISOString());
    await exportOtlp(server, server.apiKey, '/v1/traces', {
      resourceSpans: [{ resource: { attributes: [] }, scopeSpans: [{ scope: { name: 'wyrd-ui-journey' }, spans: [{ traceId: SESSION_TRACE, spanId: 'a1b2c3d4e5f60718', name: 'late-test-run', kind: 1, startTimeUnixNano: late, endTimeUnixNano: late, status: { code: 0 }, attributes: [] }] }] }]
    });
    server.flushBifrost();
    for (const [surface, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      const grown = await loadTraceWaterfall({ traceId: SESSION_TRACE }, { executor });
      expect(JSON.stringify(grown.result), surface).toContain('late-test-run');
      expect(await recorded(executor, surface)).toEqual(before);
    }

    // A principal that may read executions but not traces still sees the citation; the trace itself is refused to it, and the refusal is drawn.
    const narrowClient = WyrdClient.connect({ credential: server.scopedApiKey('ui_traced_narrow', ['executions:read']) });
    const narrowMcp = await mcpOver(server.baseUrl, narrowClient);
    try {
      for (const [surface, narrow] of [['node', nodeExecutor(narrowClient)], ['mcp', narrowMcp.executor]] as const) {
        expect((await recorded(narrow, surface)).requirements, surface).toEqual(before.requirements);
        const refused = await loadTraceWaterfall({ traceId: SESSION_TRACE }, { executor: narrow });
        expect(refused.result, surface).toMatchObject({ state: 'denied', problem: { code: QUERY_FORBIDDEN } });
        const drawn = render(TraceWaterfall, refused);
        expect(drawn.container.textContent, surface).toContain(QUERY_FORBIDDEN);
        expect(drawn.container.textContent, surface).not.toContain('edit-file');
        drawn.unmount();
      }
    } finally {
      await narrowMcp.close();
    }
    // Another tenant finds neither the session nor the trace.
    const outsider = nodeExecutor(WyrdClient.connect({ credential: server.bootstrapServiceInTenant(server.seedTenant('ui-traced-foreign'), ['admin'], 'ui-traced-admin') }));
    expect((await loadExecution({ executionId: session.execution_id }, { executor: outsider })).result).toMatchObject({ state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } });
    expect((await loadTraceWaterfall({ traceId: SESSION_TRACE }, { executor: outsider })).result.state).toBe('empty');
  } finally {
    await mcp.close();
  }
});

reviewed('Repository Cards join GitHub access by repository id through the Node and MCP hosts', async ({ server }) => {
  // The tenant connects installation 101 (api, web, docs), declares two versions of `api`, an empty policy for `web`, and nothing for `docs`.
  const github = server.githubApp;
  const admin = await connectGithub(server, [{ id: 3, fullName: 'acme/docs' }]);
  const cards = await Cards.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/verify_in_real_time/answer-check.yaml'));
  const declare = (fullName: string, policy: string) => declarePolicy(cards, github.host, fullName, policy);
  const first = await declare('acme/api', 'minimal');
  const second = await declare('acme/api', 'changed');
  const web = await declare('acme/web', 'empty');
  const api = (version: string) => ({ kind: 'Repository', name: 'api', version }) as const;
  const row = ({ card, fullName, repositoryId, bindings, access, readiness }: RepositoryRow) => ({ card: card?.name, selected: card?.selected, versions: card?.versions, fullName, repositoryId, bindings, access, readiness });
  const read = async (executor: Executor) => {
    const context = { executor };
    return {
      index: await loadRepositoryIndex({}, context),
      inactive: await loadRepositoryIndex({ show: 'inactive', query: 'ACME/' }, context),
      older: await loadRepositoryPolicy({ cardRef: api(first.version), declaration: 'toml' }, context),
      selected: await loadRepositoryPolicy({ cardRef: api(second.version) }, context),
      docs: await loadRepositoryDeclare({ repositoryId: '3' }, context),
      declared: await loadRepositoryDeclare({ repositoryId: '1' }, context),
      unknown: await loadRepositoryDeclare({ repositoryId: '999' }, context),
      github: await loadGithubIntegration({}, context)
    };
  };

  const mcp = await mcpOver(server.baseUrl, admin);
  const node = await read(nodeExecutor(admin));
  // The MCP host reads the same facts through the existing tools.
  expect(JSON.parse(JSON.stringify(await read(mcp.executor)))).toEqual(JSON.parse(JSON.stringify(node)));
  await mcp.close();

  // Registration, access and readiness are separate facts per repository, joined by provider id.
  const index = node.index.result;
  expect(index.state === 'populated' && index.data.rows.map(row)).toEqual([
    { card: 'api', selected: second.version, versions: 2, fullName: 'acme/api', repositoryId: '1', bindings: 2, access: 'granted', readiness: 'ready' },
    { card: 'web', selected: web.version, versions: 1, fullName: 'acme/web', repositoryId: '2', bindings: 0, access: 'granted', readiness: 'none' },
    { card: undefined, selected: undefined, versions: undefined, fullName: 'acme/docs', repositoryId: '3', bindings: 0, access: 'granted', readiness: 'undeclared' }
  ]);
  expect(node.inactive.result.state === 'populated' && [node.inactive.result.data.rows.map((each) => each.card?.name), node.inactive.result.data.total]).toEqual([['web'], 3]);
  // Viewing the older version reads it as not selected; the selected policy and its readiness stay the server's.
  expect(node.older.result.state === 'populated' && node.older.result.data).toMatchObject({
    selected: false,
    selectedVersion: second.version,
    fullName: 'acme/api',
    installation: 101,
    access: 'granted',
    readiness: 'ready',
    selectedBindings: 2,
    bindings: [{ name: 'code-review', startsOn: 'runs_on: pull_request', state: 'not selected' }]
  });
  expect(node.older.result.state === 'populated' && node.older.result.data.declaration).toContain(`# Projection of Repository/api@${first.version}, not the declared file.`);
  expect(node.selected.result.state === 'populated' && [node.selected.result.data.selected, node.selected.result.data.bindings.map((each) => [each.name, each.state])]).toEqual([
    true,
    [['code-review', 'active'], ['answer-check', 'active']]
  ]);
  expect((await cards.get(api(second.version))).status?.repository?.selected).toBe(true);
  // A reachable repository without a Card can be declared; one with a Card, or an id the connection does not reach, names nothing.
  expect(node.docs.result.state === 'populated' && node.docs.result.data).toMatchObject({ repositoryId: '3', fullName: 'acme/docs', host: github.host });
  for (const each of [node.declared, node.unknown]) expect(each.result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_404_NOT_FOUND' } });
  expect(node.github.result.state === 'populated' && [node.github.result.data.connection.state, node.github.result.data.connection.repositories.map((each) => each.full_name)]).toEqual([
    'active',
    ['acme/api', 'acme/web', 'acme/docs']
  ]);
  for (const secret of github.secrets()) expect(JSON.stringify(node)).not.toContain(secret);

  // A viewer reads Cards but not the connection: the refusal stays the connection's, access is not guessed, and Settings reads no Card.
  const requests: WireRequest[] = [];
  const viewer = nodeExecutor(WyrdClient.connect({ credential: server.bootstrapService(['viewer'], 'repositories_viewer') }));
  const recorded: Executor = { run: (batch, signal) => (requests.push(...batch), viewer.run(batch, signal)) };
  const viewed = (await loadRepositoryIndex({}, { executor: recorded })).result;
  expect(viewed.state === 'populated' && viewed.data.connection.state).toBe('denied');
  expect(viewed.state === 'populated' && viewed.data.rows.map(row)).toMatchObject([
    { card: 'api', access: 'granted', readiness: 'ready' },
    { card: 'web', access: 'granted', readiness: 'none' }
  ]);
  requests.length = 0;
  expect((await loadGithubIntegration({}, { executor: recorded })).result).toMatchObject({ state: 'denied', problem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC' } });
  expect((await loadRepositoryDeclare({ repositoryId: '3' }, { executor: recorded })).result.state).toBe('denied');
  expect(requests).toEqual([{ op: 'github.get_connection' }, { op: 'github.get_connection' }]);

  // Another tenant sees none of it by name or id.
  const foreign = { executor: nodeExecutor(WyrdClient.connect({ credential: server.bootstrapServiceInTenant(server.seedTenant('repositories-b'), ['admin'], 'repositories_b_admin') })) };
  const theirs = (await loadRepositoryIndex({}, foreign)).result;
  expect(theirs.state === 'populated' && [theirs.data.total, theirs.data.connection.state === 'populated' && theirs.data.connection.data.state]).toEqual([0, 'not_connected']);
  expect((await loadRepositoryPolicy({ cardRef: api(second.version) }, foreign)).result).toMatchObject({ state: 'error', problem: { status: 404 } });
  expect((await loadRepositoryDeclare({ repositoryId: '3' }, foreign)).result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_404_NOT_FOUND' } });

  // Disconnecting removes access only: the Cards and their selected policy stay, and nothing starts without access.
  await (await GithubConnection.connect({ client: admin })).disconnect();
  const after = (await loadRepositoryIndex({}, { executor: nodeExecutor(admin) })).result;
  expect(after.state === 'populated' && after.data.rows.map(row)).toEqual([
    { card: 'api', selected: second.version, versions: 2, fullName: undefined, repositoryId: '1', bindings: 2, access: 'none', readiness: 'inactive' },
    { card: 'web', selected: web.version, versions: 1, fullName: undefined, repositoryId: '2', bindings: 0, access: 'none', readiness: 'inactive' }
  ]);
});

/** The head commit the reviewed pull request is at. */
const REVIEW_HEAD = 'a1'.repeat(20);
/** Pull request `number` of GitHub repository `repository_id` (1 is `acme/api`, 2 is `acme/web`), by the provider identity its reviews are keyed by. */
const pullOf = (server: NativeWyrdTestServer, repository_id = '1', more: Partial<ReviewSetsInput> = {}): ReviewSetsInput => ({ host: server.githubApp.host, repository_id, number: 7, ...more });
/** The history generations and selected review of `loaded`; anything but a populated history throws with its state. */
function reviewsOf(loaded: ReviewSetsProps, label = '') {
  if (loaded.result.state !== 'populated' || loaded.result.data.history.state !== 'populated') throw new Error(`${label}: ${JSON.stringify(loaded.result)}`);
  const { history, selected } = loaded.result.data;
  return { reviews: history.data.reviews, generations: history.data.reviews.map((review) => review.generation), selected: selected?.state === 'populated' ? selected.data : undefined, selectedState: selected?.state };
}
/** Each member of `page` with the execution state read for it, sorted by execution id. */
const membersOf = (page: PullRequestReviewPage | undefined) =>
  (page?.members ?? [])
    .map((member) => {
      const execution = page?.executions.state === 'populated' ? page.executions.data[member.execution_id] : undefined;
      return { execution_id: member.execution_id, status: execution?.status ?? null, verdict: execution?.verdict ?? null, result_id: execution?.result_id ?? null };
    })
    .sort((a, b) => a.execution_id.localeCompare(b.execution_id));

deferred('TASK-005: the current review set of a pull request loads its recorded members through the Node and MCP hosts', async ({ server }) => {
  // The tenant connects GitHub and declares a policy for `acme/api` that runs two Verifiers on every pull request.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  const policy = await cards.get(await declarePolicy(cards, github.host, 'acme/api', 'gated-review'));

  // One review of pull request 7 admits both Verifiers together; CI then publishes the evidence `ci-gate` waits for.
  github.setPullRequest(1, 7, 'b1'.repeat(20), REVIEW_HEAD);
  const accepted = await (await GithubConnection.connect({ client: admin })).reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, 'task-005-current');
  expect(accepted.executions).toHaveLength(2);
  const members = await Promise.all(accepted.executions.map((id) => verify.Execution.connect(id, { client: admin })));
  // The `ci-gate` member parks until CI publishes; find it by the input it waits for.
  let gated: verify.Execution | undefined;
  await vi.waitFor(
    async () => {
      const states = await Promise.all(members.map((member) => member.status()));
      const waiting = states.findIndex((state) => state.waiting?.includes('ci'));
      expect(waiting).toBeGreaterThanOrEqual(0);
      gated = members[waiting];
    },
    { timeout: 30_000, interval: 200 }
  );
  if (!gated) throw new Error('no member waits for ci');
  await (await verify.Evidence.connect({ client: admin })).publish('ci', { status: 'green' }, { repository: 'acme/api', commit: REVIEW_HEAD });
  const judged = await gated.wait({ timeoutMs: 30_000 });
  expect(judged.outcome.verdict).toBe('passed');

  const retained = await Bifrost.connect({ client: admin });
  const mcp = await mcpOver(server.baseUrl, admin);
  for (const [host, executor] of [['node', nodeExecutor(admin)], ['mcp', mcp.executor]] as const) {
    // What the server records for each member, to compare the set against: its exact status read and its one retained result.
    server.flushBifrost();
    const results = await retained.sql('SELECT execution_id, result_id FROM bifrost.verification.results', [], z.object({ execution_id: z.string(), result_id: z.string() }));
    const recorded = await Promise.all(
      accepted.executions.map(async (id) => {
        const state = await (await verify.Execution.connect(id, { client: admin })).status();
        const result = results.find((row) => row.execution_id === id);
        return { execution_id: id, status: state.status, verdict: state.result?.outcome.verdict ?? null, result_id: result?.result_id ?? null };
      })
    );
    expect(recorded.map((member) => member.result_id), host).not.toContain(null);
    expect(recorded.map((member) => member.verdict), host).toContain('passed');

    const waves: (readonly WireRequest[])[] = [];
    const recording: Executor = { run: (batch, signal) => (waves.push(batch), executor.run(batch, signal)) };
    await vi.waitFor(
      async () => {
        server.flushBifrost();
        waves.length = 0;
        const loaded = await loadReviewSets(pullOf(server), { executor: recording });
        const { generations, selected } = reviewsOf(loaded, host);
        if (!selected) throw new Error(`${host}: no review is selected`);

        // The one retained generation is the latest: the facts admission froze and its members' exact Verifiers.
        expect(generations, host).toEqual([accepted.generation]);
        expect(selected.review, host).toMatchObject({
          generation: accepted.generation,
          head_sha: REVIEW_HEAD,
          // The title and full name GitHub showed when the review was admitted.
          title: 'Change',
          full_name: 'acme/api'
        });
        expect(selected.review.admission_cause, host).toBeTruthy();
        expect(selected.members.map((member) => [member.verifier.kind, member.admission_disposition, typeof member.verifier.uid]), host).toEqual(recorded.map(() => ['Verifier', 'reserved', 'string']));
        // Each member keeps its own status, selected result and verdict; the review has no verdict of its own.
        expect(membersOf(selected), host).toEqual([...recorded].sort((a, b) => a.execution_id.localeCompare(b.execution_id)));
        expect(selected.failed, host).toMatchObject({ state: 'populated' });
        expect(Object.keys(selected), host).not.toContain('verdict');
      },
      { timeout: 30_000, interval: 500 }
    );
    // The latest review is P1, P2, P3 and P4, one statement in each dependent wave, whatever its size: no status or detail read per member.
    expect(waves.map((wave) => wave.map((request) => request.op)), host).toEqual([['bifrost.query'], ['bifrost.query'], ['bifrost.query'], ['bifrost.query']]);
  }
  await mcp.close();

  // The built `ui://wyrd/view` artifact draws the same set through host tools/call alone, each answered by the real MCP server; with no host URLs its navigation stays buttons.
  const host = new Client({ name: 'wyrd-ui-artifact-host', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await host.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: admin.httpAuth }));
  try {
    const range = { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() };
    const doc = { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range, panels: [{ id: 'sets', component: 'ReviewSets', input: pullOf(server) }] };
    const built = await appBridgeView(doc, async (name, args) => ((await host.callTool({ name, arguments: args })).structuredContent ?? {}) as object);
    const panel = () => built.document.querySelector('[data-panel="sets"]') as Element;
    await vi.waitFor(() => expect(panel().querySelectorAll('.outs tbody tr')).toHaveLength(accepted.executions.length));
    expect([...panel().querySelectorAll('.setrow')].map((row) => row.tagName)).toEqual(['BUTTON']);
    expect(panel().querySelector('a[href$="/acme/api/pull/7"]')?.getAttribute('href')).toBe(`https://${github.host}/acme/api/pull/7`);
    expect(panel().querySelector('a:not([href])')).toBeNull();
    expect(new Set(built.calls.map((call) => call.name))).toEqual(new Set(['bifrost.query']));
  } finally {
    await host.close();
  }

  // A custom app's server loads the same set with its own key and never returns the key.
  const custom = await loadExamplePanel({
    request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component: 'ReviewSets', input: pullOf(server), range: { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() } }) })
  } as never);
  const customText = await custom.text();
  expect(customText).not.toContain(server.apiKey);
  expect(JSON.parse(customText)).toMatchObject({ result: { state: 'populated', data: { history: { data: { reviews: [{ generation: accepted.generation }] } }, selected: { state: 'populated', data: { review: { generation: accepted.generation } } } } } });

  // Verify's own list finds the same members by their pull request, each naming the head it reviewed.
  const hour = { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() };
  const listed = await loadRecordTable(
    { signal: 'executions', columns: ['pull_request', 'head', 'status'], where: [{ column: 'pull_request', value: `${policy.metadata.name}#7` }] },
    { executor: nodeExecutor(admin), range: hour }
  );
  if (listed.result.state !== 'populated') throw new Error(JSON.stringify(listed.result));
  const at = (name: string) => listed.result.state === 'populated' ? listed.result.data.rows.columns.findIndex((column) => column.name === name) : -1;
  expect(listed.result.data.rows.rows.map((row) => [row[at('execution_id')], row[at('pull_request')], row[at('head')]]).sort()).toEqual(
    accepted.executions.map((id) => [id, `${policy.metadata.name}#7`, REVIEW_HEAD]).sort()
  );
});

deferred('TASK-005: a pull request follows its newest review while a pinned earlier review stays exact', async ({ server }) => {
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  const policy = await declarePolicy(cards, github.host, 'acme/api', 'gated-review');
  const connection = await GithubConnection.connect({ client: admin });
  const review = (key: string) => connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, key);
  // Verify's own range is a day long ago: reviews are read by provider identity, not by it.
  const context = { executor: nodeExecutor(admin), range: { from: '2020-01-01T00:00:00Z', to: '2020-01-02T00:00:00Z' } };
  /** The reviews once `count` of them are retained. */
  const load = async (count: number, generation?: string) =>
    vi.waitFor(
      async () => {
        server.flushBifrost();
        const loaded = reviewsOf(await loadReviewSets(pullOf(server, '1', generation ? { generation } : {}), context));
        expect(loaded.generations).toHaveLength(count);
        return loaded;
      },
      { timeout: 30_000, interval: 500 }
    );

  // The pull request is reviewed, reviewed again at the same head, and then pushed to.
  github.setPullRequest(1, 7, 'b1'.repeat(20), REVIEW_HEAD);
  const first = await review('task-005-first');
  const again = await review('task-005-again');
  const PUSHED = 'c3'.repeat(20);
  github.setPullRequest(1, 7, 'b1'.repeat(20), PUSHED);
  expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'synchronize')).toBe(202);

  // The plain link follows the newest generation: the push. The rerequest and the first review are earlier generations on the same head.
  const latest = await load(3);
  const pushed = latest.selected?.review;
  expect(latest.reviews.map((each) => [each.generation, each.head_sha])).toEqual([
    [pushed?.generation, PUSHED],
    [again.generation, REVIEW_HEAD],
    [first.generation, REVIEW_HEAD]
  ]);
  // The newest generation's members are the ones whose execution page names it.
  const [member] = latest.selected?.members ?? [];
  const exact = data(await loadExecution({ executionId: member.execution_id, node: 'none' }, context), 'newest member');
  expect(exact.review).toEqual({ repository: policy.name, generation: pushed?.generation });

  // A link pinned to the first review stays on it: its frozen members, each superseded, never the newest review's.
  const pinned = await load(3, first.generation);
  expect(pinned.selected?.review).toMatchObject({ generation: first.generation, head_sha: REVIEW_HEAD });
  expect(membersOf(pinned.selected).map((each) => [each.execution_id, each.status, each.verdict])).toEqual([...first.executions].sort().map((id) => [id, 'cancelled', null]));

  // The pull request is reviewed once more while that link is open: the pin does not move, and the plain link does.
  const newest = await review('task-005-newest');
  const still = await load(4, first.generation);
  expect([still.generations[0], still.selected?.review.generation]).toEqual([newest.generation, first.generation]);
  expect((await load(4)).selected?.review.generation).toBe(newest.generation);

  // A pinned review that was never retained is reported as missing, not replaced by the newest.
  const missing = await load(4, '00000000-0000-7000-8000-000000000000');
  expect([missing.generations[0], missing.selectedState, missing.selected]).toEqual([newest.generation, 'empty', undefined]);
});

/** Declare `acme/api`'s policy `version` binding `count` assert Verifiers named `member-00`, `member-01`, …, from a fresh checkout. */
async function declareMembers(cards: Cards, host: string, version: string, count: number) {
  const checkout = mkdtempSync(join(tmpdir(), 'wyrd-ui-members-'));
  mkdirSync(join(checkout, '.git'));
  writeFileSync(join(checkout, '.git/config'), `[remote "origin"]\n\turl = http://${host}/acme/api.git\n`);
  const names = Array.from({ length: count }, (_, n) => `member-${String(n).padStart(2, '0')}`);
  for (const name of names) {
    const check = '{kind: assert, path: inputs.answer, operator: equals, expected: "approve"}';
    writeFileSync(join(checkout, `${name}.yaml`), `apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: ${name}\n  version: 1.0.0\nspec:\n  inputs:\n    answer: {type: json}\n  requirements:\n    - id: approves\n      statement: The answer is "approve"\n      check: ${check}\n`);
  }
  writeFileSync(join(checkout, 'wyrd.toml'), `[repository.metadata]\nversion = "${version}"\n\n[repository.verified_by]\nverifier = [${names.map((name) => `"./${name}.yaml"`).join(', ')}]\nruns_on = { kind = "pull_request" }\n`);
  return (await cards.declareFromPath(join(checkout, 'wyrd.toml'))).root;
}

deferred('every page of more than fifty reviews and members is reachable within its statement budget, and an old review opens exactly', async ({ server }) => {
  // Setup: pull request 7 of `acme/api` is reviewed fifty times under a one-Verifier policy, then once under a fifty-one-Verifier policy.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  const connection = await GithubConnection.connect({ client: admin });
  github.setPullRequest(1, 7, 'b1'.repeat(20), REVIEW_HEAD);
  await declareMembers(cards, github.host, '0.1.0', 1);
  const single: string[] = [];
  for (let n = 0; n < 50; n += 1) single.push((await connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, `paged-review-${n}`)).generation);
  await declareMembers(cards, github.host, '0.2.0', 51);
  const crowded = await connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, 'paged-crowded');
  expect(crowded.executions).toHaveLength(51);

  const mcp = await mcpOver(server.baseUrl, admin);
  try {
    for (const [host, executor] of [['node', nodeExecutor(admin)], ['mcp', mcp.executor]] as const) {
      /** Each read's statements, kind by kind, in the dependent waves the loader issued them. */
      const waves: string[][] = [];
      const kind = (request: WireRequest) =>
        request.op !== 'bifrost.query' ? request.op : request.sql.startsWith('SELECT result_id') ? 'P4' : request.sql.startsWith('SELECT execution_id') ? 'P3' : request.sql.includes('GROUP BY') ? 'P1' : 'P2';
      const recorder: Executor = { run: (batch, signal) => (waves.push(batch.map(kind)), executor.run(batch, signal)) };
      const context = { executor: recorder };
      const pull = pullOf(server);

      // The first history page holds the fifty newest generations; once every one is retained, the next page holds the oldest alone.
      const first = await vi.waitFor(
        async () => {
          server.flushBifrost();
          const page = await loadReviewHistory(pull, context);
          if (page.state !== 'populated') throw new Error(`${host}: ${JSON.stringify(page)}`);
          expect(page.data.reviews.map((review) => review.generation), host).toEqual([crowded.generation, ...single.slice(1).reverse()]);
          return page.data;
        },
        { timeout: 60_000, interval: 500 }
      );
      waves.length = 0;
      const older = await loadReviewHistory({ ...pull, history: first.next?.slice() }, context);
      // History continuation is P1 alone.
      expect(waves, host).toEqual([['P1']]);
      expect(older.state === 'populated' && [older.data.reviews.map((review) => review.generation), older.data.next], host).toEqual([[single[0]], undefined]);

      // The latest page is P1, P2, P3 and P4 in four waves with fifty members shown; their members page fifty at a time by exact Verifier.
      const latest = await vi.waitFor(
        async () => {
          server.flushBifrost();
          waves.length = 0;
          const loaded = reviewsOf(await loadReviewSets(pull, context), host);
          expect(membersOf(loaded.selected).filter((member) => member.status !== null), host).toHaveLength(50);
          return loaded;
        },
        { timeout: 60_000, interval: 500 }
      );
      expect(waves.map((wave) => wave.length), host).toEqual(waves.map(() => 1));
      expect(waves.flat().slice(0, 3), host).toEqual(['P1', 'P2', 'P3']);
      expect(waves.flat().slice(3), host).toEqual(latest.selected?.failed ? ['P4'] : []);
      const shown = latest.selected?.members ?? [];
      expect(shown.map((member) => member.verifier.name), host).toEqual(Array.from({ length: 50 }, (_, n) => `member-${String(n).padStart(2, '0')}`));
      waves.length = 0;
      const more = await loadReview({ ...pull, members: latest.selected?.next?.slice() }, crowded.generation, context);
      // Member continuation is P2–P4 only, with the generation kept.
      expect(waves.flat().filter((read) => read === 'P1'), host).toEqual([]);
      expect(waves.flat().slice(0, 2), host).toEqual(['P2', 'P3']);
      if (more.state !== 'populated') throw new Error(`${host}: ${JSON.stringify(more)}`);
      expect([more.data.review.generation, more.data.members.map((member) => member.verifier.name), more.data.next], host).toEqual([crowded.generation, ['member-50'], undefined]);
      expect([...shown, ...more.data.members].map((member) => member.execution_id).sort(), host).toEqual([...crowded.executions].sort());

      // The oldest generation, on the second history page only, opens exactly by its pin with its one member; the history beside it is still the newest page.
      waves.length = 0;
      const pinned = reviewsOf(await loadReviewSets({ ...pull, generation: single[0] }, context), host);
      expect([pinned.generations[0], pinned.selected?.review.generation, pinned.selected?.members.length], host).toEqual([crowded.generation, single[0], 1]);
      expect(waves.flat().slice(0, 3).sort(), host).toEqual(['P1', 'P2', 'P3']);

      // At one displayed member the latest page of another pull request reads the same four statements.
      if (host === 'node') {
        github.setPullRequest(1, 8, 'b1'.repeat(20), REVIEW_HEAD);
        await declareMembers(cards, github.host, '0.3.0', 1);
        await connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 8 }, 'paged-review-one');
      }
      const one = await vi.waitFor(
        async () => {
          server.flushBifrost();
          waves.length = 0;
          const loaded = reviewsOf(await loadReviewSets({ ...pull, number: 8 }, context), host);
          expect(membersOf(loaded.selected).filter((member) => member.status !== null), host).toHaveLength(1);
          return loaded;
        },
        { timeout: 60_000, interval: 500 }
      );
      expect(waves.flat().slice(0, 3), host).toEqual(['P1', 'P2', 'P3']);
      expect(waves.flat().slice(3), host).toEqual(one.selected?.failed ? ['P4'] : []);
      expect(waves.map((wave) => wave.length), host).toEqual(waves.map(() => 1));
    }
  } finally {
    await mcp.close();
  }
});

deferred('TASK-005: a member whose Repository policy and Verifier Card were deleted still opens with what it recorded', async ({ server }) => {
  // Setup: one review of pull request 7 admits both Verifiers of the declared policy.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  const policy = await declarePolicy(cards, github.host, 'acme/api', 'gated-review');
  github.setPullRequest(1, 7, 'b1'.repeat(20), REVIEW_HEAD);
  const accepted = await (await GithubConnection.connect({ client: admin })).reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, 'task-005-deleted');
  const executor = nodeExecutor(admin);
  const before = await vi.waitFor(
    async () => {
      server.flushBifrost();
      const { selected } = reviewsOf(await loadReviewSets(pullOf(server), { executor }));
      expect(membersOf(selected).every((member) => member.status !== null)).toBe(true);
      return selected;
    },
    { timeout: 30_000, interval: 500 }
  );
  // The `code-review` member: only this policy references its Verifier, so deleting the policy frees it.
  const verifier = (await cards.list({ kind: 'Verifier' })).items.find((card) => card.name === 'code-review');
  const deleted = before!.members.find((member) => member.verifier.uid === verifier?.card_uid);
  if (!verifier || !deleted) throw new Error('no member runs code-review');

  // Action: the administrator deletes the Repository policy version that bound it, then that member's Verifier Card.
  await cards.delete(policy);
  await cards.delete({ kind: 'Verifier', name: verifier.name, version: verifier.version });
  await expect(cards.get({ kind: 'Verifier', name: verifier.name, version: verifier.version })).rejects.toMatchObject({ code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND' });

  // The review still lists every member by the exact Verifier admission froze, each with its own status and verdict.
  const after = reviewsOf(await loadReviewSets(pullOf(server), { executor })).selected;
  expect(after?.members.map(({ execution_id, verifier }) => ({ execution_id, verifier }))).toEqual(before!.members.map(({ execution_id, verifier }) => ({ execution_id, verifier })));
  expect(membersOf(after)).toEqual(membersOf(before));
  // The member opens with its recorded progress; its definition is reported missing, never drawn.
  const member = data(await loadExecution({ executionId: deleted.execution_id, node: 'none' }, { executor }), 'deleted Verifier');
  expect([member.review?.repository, member.definition.state, member.invocations?.state]).toEqual([policy.name, 'error', 'populated']);
  expect(member.definition.state === 'error' && member.definition.problem.code).toBe('WYRD_REGISTRY_404_CARD_NOT_FOUND');
  expect(member.status.status).toBe(membersOf(before).find((each) => each.execution_id === deleted.execution_id)?.status);
});

deferred('TASK-005: a requirement judged while its execution waits stays readable to a Repository reader who cannot read the Verifier', async ({ server }) => {
  // Setup: `staged-signoff` runs on pull request 7 of `acme/web`; the `review` approval is decided, so its `reviewed` requirement is judged while `release` still waits for a person.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/approvals/staged-repository.yaml'));
  github.setPullRequest(2, 7, 'b2'.repeat(20), REVIEW_HEAD);
  const accepted = await (await GithubConnection.connect({ client: admin })).reviewPullRequest({ host: github.host, repository_id: '2', number: 7 }, 'task-005-checkpoint');
  const [executionId] = accepted.executions;
  const execution = await verify.Execution.connect(executionId, { client: admin });
  const pending = async (step: string) => (await execution.status()).approvals?.find((approval) => approval.step_id === step && approval.status === 'pending');
  await vi.waitFor(async () => expect(await pending('review')).toBeDefined(), { timeout: 30_000, interval: 200 });
  await execution.decide((await pending('review'))!.approval_id, 'approved', 'reviewed the diff');
  await vi.waitFor(
    async () => {
      const { invocations } = data(await loadExecution({ executionId, node: 'none' }, { executor: nodeExecutor(admin) }), 'admin');
      expect(invocations?.state === 'populated' && invocations.data.items.some((item) => item.state === 'requirement')).toBe(true);
    },
    { timeout: 30_000, interval: 200 }
  );
  const state = await execution.status();
  expect([state.status, state.approvals?.map((approval) => [approval.step_id, approval.status])]).toEqual(['waiting', [['review', 'approved'], ['release', 'pending']]]);

  // A viewer of the Repository family may read the execution but not the `staged-signoff` Verifier Card.
  const { credential } = await (await Principals.connect({ client: admin })).createServicePrincipal({
    name: 'checkpoint-repository-viewer',
    assignments: [{ role: 'viewer', scope: { card: { family: { kind: 'Repository', name: 'web' } } } }]
  });
  const executor = nodeExecutor(WyrdClient.connect({ credential }));

  // Action: that reader opens the execution on the judged requirement.
  const loaded = await loadExecution({ executionId, node: 'req:reviewed' }, { executor });
  const opened = data(loaded, 'repository viewer');

  // The server reports the execution still waiting with no result, refuses the definition, and lists the recorded judgment.
  expect([opened.status.status, opened.status.result, opened.definition.state === 'populated']).toEqual(['waiting', undefined, false]);
  const page = opened.invocations?.state === 'populated' ? opened.invocations.data.items : [];
  expect(page.filter((item) => item.state === 'requirement').map((item) => [item.producer.step_id, item.state === 'requirement' && item.outcome, item.producer.attempt])).toEqual([['reviewed', 'passed', 1]]);

  // The shared component shows that judgment as recorded, beside a waiting execution with no verdict.
  const view = render(VerificationExecution, loaded);
  const recorded = within(view.container).getByRole('group', { name: 'Recorded without the definition' });
  expect(within(recorded).getByRole('button', { name: /Requirement reviewed/ })).toHaveAttribute('aria-pressed', 'true');
  expect(within(recorded).getByRole('button', { name: /Requirement reviewed/ })).toHaveTextContent('passed');
  const judgment = view.container.querySelector('.judgment');
  expect(judgment).toHaveAttribute('data-outcome', 'passed');
  expect(judgment).toHaveTextContent('attempt 1');
  expect(view.container).not.toHaveTextContent('Not judged yet.');
  expect(view.container.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', 'waiting');
  expect(view.container.querySelector('[data-verdict]')).toHaveTextContent('none while running');
  view.unmount();
});

/** Releases the model answer held back so far; every answer waits until the test releases it. */
let releaseModel = () => {};
const reviewing = serverTest({ perTest: true, verificationRuntime: true, provider: () => new Promise((resolve) => (releaseModel = () => resolve(judgeReply('{"done":true}')))) });

reviewing('TASK-006: a pending approval waits beside a step still running, then beside the missing input once it parks, with no verdict', async ({ server: _ }) => {
  // Setup: `release-beside-review` runs for the `release-desk` Service. Its `release` approval waits for a person, its `ci` input is still to come for
  // its `ci-review` step and `green` requirement, and its `review-notes` agent step waits on a model that has not answered.
  const admin = WyrdClient.connect();
  await configureGateway(admin);
  const cards = await Cards.connect({ client: admin });
  const desk = await cards.declareFromPath(fixture('cards/approvals/release-desk.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-beside-review-'));
  await cards.pull(desk.root, bundle);
  const { key } = await runtimeAccount({ kind: 'Service', name: desk.root.name });
  const state = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key }) });
  await state.startBifrost();
  try {
    const submitted = await state.run().observe.submit('release-beside-review', { sections: ['notes'] });
    if (submitted.kind !== 'queued') throw new Error('release-beside-review queues an execution');
    const executionId = submitted.execution.id;

    // While the notes review runs, the server records the approval pending beside it, the two tasks waiting for `ci`, and no result.
    // Nothing has parked, so its parked summary is empty, and the blocked `ci-review` has no invocation.
    const principals = await Principals.connect({ client: admin });
    const serviceViewer = { role: 'viewer', scope: { card: { family: { kind: 'Service', name: 'release-desk' } } } };
    const { credential } = await principals.createServicePrincipal({ name: 'beside-review-reader', assignments: [serviceViewer] } as never);
    const reader = WyrdClient.connect({ credential });
    const read = () => loadExecution({ executionId }, { executor: nodeExecutor(reader) });
    const ciWaits = [
      { task_id: 'ci-review', slots: ['ci'] },
      { task_id: 'green', slots: ['ci'] }
    ];
    const steps = (loaded: Awaited<ReturnType<typeof read>>) => {
      const view = render(VerificationExecution, loaded);
      const head = within(view.container).getByRole('region', { name: 'Execution' });
      const recorded = within(view.container).getByRole('group', { name: 'Recorded without the definition' });
      const shown = {
        input: head.querySelector('[data-blocked="awaiting_input"]')?.textContent ?? null,
        approval: head.querySelector('[data-blocked="awaiting_approval"]')?.textContent ?? null,
        verdict: head.querySelector('[data-verdict]')?.textContent,
        steps: within(recorded).getAllByRole('button').map((each) => each.textContent?.replace(/\s+/g, ' ').trim())
      };
      view.unmount();
      return shown;
    };
    await vi.waitFor(
      async () => {
        const { status, invocations } = data(await read(), 'reader while reviewing');
        expect([status.status, status.waiting, status.result, status.approvals?.map((each) => [each.step_id, each.status]), status.input_waits]).toEqual([
          'running',
          undefined,
          undefined,
          [['release', 'pending']],
          ciWaits
        ]);
        expect(invocations?.state === 'populated' && invocations.data.items.map((item) => [item.producer.step_id, item.state])).toEqual([['review-notes', 'started']]);
      },
      { timeout: 30_000, interval: 200 }
    );
    // Without the definition, the shared component shows the running notes review, the waiting approval and each reported task waiting for `ci`, and no verdict.
    const waitingTasks = ['Task ci-review ◷waiting for input ci', 'Task green ◷waiting for input ci'];
    expect(steps(await read())).toEqual({ input: 'waiting for input ci', approval: 'waiting for approval', verdict: 'none while running', steps: ['Step review-notes started', 'Step release ◷waiting for approval', ...waitingTasks] });
    // With the definition, the same reported waits place the consuming step and the whole-Verifier requirement as waiting for `ci`.
    const defined = async (node: string) => {
      const view = render(VerificationExecution, await loadExecution({ executionId, node }, { executor: nodeExecutor(admin) }));
      const note = view.container.querySelector('[data-waiting-input]')?.textContent?.replace(/\s+/g, ' ').trim();
      view.unmount();
      return note;
    };
    expect(await defined('step:ci-review')).toBe('Waiting for input ci. The execution started without it; this step starts when the evidence is provided. Nothing here is judged until then.');
    expect(await defined('req:green')).toBe('Waiting for input ci. The execution started without it; this requirement is judged when the evidence is provided. Nothing here is judged until then.');
    expect(await defined('step:review-notes')).toBeUndefined();

    // Once the model answers, the notes review succeeds and the same execution parks: the missing input and the pending approval are separate reasons, still with no verdict.
    releaseModel();
    await vi.waitFor(
      async () => {
        const { status } = data(await read(), 'reader once parked');
        expect([status.execution_id, status.status, status.waiting, status.result, status.approvals?.map((each) => [each.step_id, each.status]), status.input_waits]).toEqual([
          executionId,
          'waiting',
          ['ci'],
          undefined,
          [['release', 'pending']],
          ciWaits
        ]);
      },
      { timeout: 30_000, interval: 200 }
    );
    expect(steps(await read())).toEqual({ input: 'waiting for input ci', approval: 'waiting for approval', verdict: 'none while running', steps: ['Step review-notes succeeded', 'Step release ◷waiting for approval', ...waitingTasks] });
  } finally {
    releaseModel();
    await state.shutdown();
  }
});

deferred('TASK-006: each reached approval occurrence is read without the Verifier and decided only with approve on that Verifier and read on its Repository', async ({ server }) => {
  // Setup: `release-signoff` runs on pull request 7 of `acme/web`. Its `review` approval repeats until approved, `release` waits beside it, and its `ci` input is still to come.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/approvals/repeated-repository.yaml'));
  github.setPullRequest(2, 7, 'b2'.repeat(20), REVIEW_HEAD);
  const accepted = await (await GithubConnection.connect({ client: admin })).reviewPullRequest({ host: github.host, repository_id: '2', number: 7 }, 'task-006-decide');
  const [executionId] = accepted.executions;
  const execution = await verify.Execution.connect(executionId, { client: admin });
  const occurrence = async (step: string, iteration: number | null = null) => (await execution.status()).approvals?.find((each) => each.step_id === step && (each.iteration ?? null) === iteration);
  await vi.waitFor(async () => expect([await occurrence('review', 0), await occurrence('release')].map((each) => each?.status)).toEqual(['pending', 'pending']), { timeout: 30_000, interval: 200 });
  const firstReview = (await occurrence('review', 0))!;
  const release = (await occurrence('release'))!;
  const parked = await execution.status();
  expect([parked.status, parked.waiting, parked.result]).toEqual(['waiting', ['ci'], undefined]);

  // Five readers: the Repository's viewer, an approver of the exact Verifier who cannot read the Repository, an approver of another Verifier who can, a custom approve role beside the Repository viewer, and another tenant's admin.
  await principals.putRole('verifier_approver', { operations: [{ resource: 'verifier', action: 'approve' }] });
  const repository = { card: { family: { kind: 'Repository', name: 'web' } } } as const;
  const verifierScope = (name: string) => ({ card: { family: { kind: 'Verifier', name } } }) as const;
  const principal = async (name: string, assignments: object[]) => (await principals.createServicePrincipal({ name, assignments } as never)).credential;
  const keys = {
    parentReader: await principal('decide-parent-reader', [{ role: 'viewer', scope: repository }]),
    approverOnly: await principal('decide-approver-only', [{ role: 'approver', scope: verifierScope('release-signoff') }]),
    wrongVerifier: await principal('decide-wrong-verifier', [{ role: 'approver', scope: verifierScope('staged-signoff') }, { role: 'viewer', scope: repository }]),
    both: await principal('decide-both', [{ role: 'verifier_approver', scope: verifierScope('release-signoff') }, { role: 'viewer', scope: repository }])
  };
  const foreign = server.bootstrapServiceInTenant(server.seedTenant('ui-decide-foreign'), ['admin'], 'ui-decide-admin');

  // Shared readers: the Repository viewer reads every occurrence through Node and MCP while the Verifier definition is refused.
  const readerClient = WyrdClient.connect({ credential: keys.parentReader });
  const mcp = await mcpOver(server.baseUrl, readerClient);
  try {
    for (const [surface, executor] of [['node', nodeExecutor(readerClient)], ['mcp', mcp.executor]] as const) {
      const opened = data(await loadExecution({ executionId, node: 'step:review' }, { executor }), surface);
      expect([opened.status.status, opened.status.result, opened.definition.state === 'populated'], surface).toEqual(['waiting', undefined, false]);
      expect(opened.status.approvals?.map((each) => [each.step_id, each.iteration ?? null, each.message, each.status]), surface).toEqual([
        ['review', 0, 'Reviewed?', 'pending'],
        ['release', null, 'Release?', 'pending']
      ]);
    }
  } finally {
    await mcp.close();
  }
  const readerView = render(VerificationExecution, await loadExecution({ executionId, node: 'step:review' }, { executor: nodeExecutor(readerClient) }));
  const recorded = within(readerView.container).getByRole('group', { name: 'Recorded without the definition' });
  expect(within(recorded).getByRole('button', { name: /Step release/ })).toHaveTextContent('waiting');
  expect(readerView.container.querySelector(`[data-approval="${firstReview.approval_id}"]`)).toHaveTextContent(`${executionId} · step review · iteration 0`);
  readerView.unmount();

  // Browser sessions of each reader, through the host route.
  env.WYRD_SERVER_URL = server.baseUrl;
  const session = async (tenant: string, key: string) => {
    const url = new URL(`http://ui.test/t/${tenant}/verify`);
    const cookies = jar();
    await browserSessions.signInWithApiKey(tenant, key, url, cookies);
    return browserSessions.read(tenant, url, cookies);
  };
  const decide = async (browserSession: unknown, approvalId: string, body: unknown, tenantKey = 'test-tenant-1') => {
    const response = await decideApproval({
      locals: { browserSession },
      params: { tenantKey, executionId, approvalId },
      request: new Request('http://ui.test/decide', { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } })
    } as never);
    return { status: response.status, body: (await response.json()) as Record<string, unknown> };
  };
  const sessions = {
    parentReader: await session('test-tenant-1', keys.parentReader),
    approverOnly: await session('test-tenant-1', keys.approverOnly),
    wrongVerifier: await session('test-tenant-1', keys.wrongVerifier),
    both: await session('test-tenant-1', keys.both),
    foreign: await session('ui-decide-foreign', foreign)
  };

  // Read alone, approve alone, approve on another Verifier and another tenant are each refused, and nothing is decided.
  expect(await decide(sessions.parentReader, firstReview.approval_id, { decision: 'approved' })).toMatchObject({ status: 403, body: { code: DENIED } });
  expect(await decide(sessions.approverOnly, firstReview.approval_id, { decision: 'approved' })).toMatchObject({ status: 403, body: { code: DENIED } });
  expect(await decide(sessions.wrongVerifier, firstReview.approval_id, { decision: 'approved' })).toMatchObject({ status: 403, body: { code: DENIED } });
  expect(await decide(sessions.foreign, firstReview.approval_id, { decision: 'approved' }, 'ui-decide-foreign')).toMatchObject({ status: 404, body: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } });
  // A body that is not a decision is refused by the host before anything is sent.
  expect(await decide(sessions.both, firstReview.approval_id, { decision: 'expired' })).toMatchObject({ status: 400, body: { code: 'WYRD_SPEC_400_VALIDATION' } });
  expect((await occurrence('review', 0))?.status).toBe('pending');

  // Both grants: rejecting with no reason returns the durable receipt; the same decision again replays it, and another decision is refused.
  const rejected = await decide(sessions.both, firstReview.approval_id, { decision: 'rejected' });
  expect(rejected).toMatchObject({ status: 200, body: { approval_id: firstReview.approval_id, status: 'rejected', reason: null } });
  expect(rejected.body.actor_id).toBeTruthy();
  expect(await decide(sessions.both, firstReview.approval_id, { decision: 'rejected' })).toEqual(rejected);
  expect(await decide(sessions.both, firstReview.approval_id, { decision: 'approved' })).toMatchObject({ status: 409 });

  // The rejection continues the same execution: the review is asked again as a new occurrence of iteration 1.
  await vi.waitFor(async () => expect((await occurrence('review', 1))?.status).toBe('pending'), { timeout: 30_000, interval: 200 });
  const secondReview = (await occurrence('review', 1))!;
  expect(secondReview.approval_id).not.toBe(firstReview.approval_id);

  // A lost answer: the approval is committed and its answer dropped. Reading that occurrence shows it decided; an explicit retry of the same decision and reason replays one receipt.
  await decide(sessions.both, secondReview.approval_id, { decision: 'approved', reason: 'reviewed the diff' });
  const readBack = data(await loadExecution({ executionId, node: 'step:review' }, { executor: nodeExecutor(readerClient) }), 'reader after decision');
  const decided = readBack.status.approvals?.find((each) => each.approval_id === secondReview.approval_id);
  expect(decided).toMatchObject({ status: 'approved', reason: 'reviewed the diff' });
  expect(await decide(sessions.both, secondReview.approval_id, { decision: 'approved', reason: 'reviewed the diff' })).toMatchObject({
    status: 200,
    body: { approval_id: secondReview.approval_id, status: 'approved', actor_id: decided?.actor_id, decided_at: decided?.decided_at, reason: 'reviewed the diff' }
  });

  // The same execution continues from that decision: its `reviewed` requirement is judged while `release` and the input still wait.
  await vi.waitFor(
    async () => {
      const { invocations } = data(await loadExecution({ executionId, node: 'req:reviewed' }, { executor: nodeExecutor(admin) }), 'admin');
      expect(invocations?.state === 'populated' && invocations.data.items.some((item) => item.state === 'requirement' && item.producer.step_id === 'reviewed' && item.outcome === 'passed')).toBe(true);
    },
    { timeout: 30_000, interval: 200 }
  );
  const continued = await execution.status();
  expect([continued.execution_id, continued.status, continued.waiting, continued.approvals?.map((each) => [each.step_id, each.iteration ?? null, each.status])]).toEqual([
    executionId,
    'waiting',
    ['ci'],
    [
      ['review', 0, 'rejected'],
      ['release', null, 'pending'],
      ['review', 1, 'approved']
    ]
  ]);

  // Removing the Repository grant after the page loaded refuses the next decision in the same session.
  const bothId = (await principals.list({ kind: 'service' })).principals.find((each) => each.name === 'decide-both')!.principal_id;
  const viewerBinding = (await principals.bindings({ principal_id: bothId })).bindings.find((binding) => binding.role === 'viewer')!;
  await principals.unbind(viewerBinding.id);
  await vi.waitFor(async () => expect((await decide(sessions.both, release.approval_id, { decision: 'approved' })).status).toBe(403), { timeout: 30_000, interval: 500 });
  expect((await occurrence('release'))?.status).toBe('pending');

  // Cancelling the parked execution ends it; the undecided occurrence is recorded expired and can no longer be decided, while the recorded progress stays readable.
  const owner = await session('test-tenant-1', server.apiKey);
  const cancel = await cancelExecution({ locals: { browserSession: owner }, params: { tenantKey: 'test-tenant-1', executionId } } as never);
  expect(await cancel.json()).toEqual({ execution_id: executionId, status: 'cancelled' });
  expect((await occurrence('release'))?.status).toBe('expired');
  expect(await decide(owner, release.approval_id, { decision: 'approved' })).toMatchObject({ status: 409 });
  const ended = await loadExecution({ executionId, node: 'step:release' }, { executor: nodeExecutor(admin) });
  expect(data(ended, 'after cancel').invocations?.state).toBe('populated');
  const endedView = render(VerificationExecution, { ...ended, onaction: () => {} });
  expect(endedView.container.querySelector(`[data-approval="${release.approval_id}"] [data-approval-status]`)).toHaveTextContent('expired');
  expect(within(endedView.container).queryByRole('button', { name: 'Approve' })).toBeNull();
  endedView.unmount();
});

test('a reader of the subject but not the Verifier previews and downloads a recorded step output', async ({ server }) => {
  // Setup: an execution of `ui-blind` that retained a file and a directory from its `draft` step.
  const { executionId } = server.holdPublications('ui-blind');
  server.flushBifrost();
  const principals = await Principals.connect({ client: WyrdClient.connect() });
  const { credential } = await principals.createServicePrincipal({
    name: 'ui-blind-subject-reader',
    assignments: [{ role: 'viewer', scope: { card: { family: { kind: 'Service', name: 'ui-blind-subject' } } } }]
  } as never);
  const report = { executionId, node: 'step:draft', producer: { item_index: null, iteration_index: null, attempt: 1 }, output: 'report' };

  // The member opens with its recorded output; the definition is refused, never drawn.
  const opened = data(await loadExecution(report, { executor: nodeExecutor(WyrdClient.connect({ credential })) }), 'subject reader');
  expect([opened.definition.state === 'error' && opened.definition.problem.code, opened.invocations?.state]).toEqual(['WYRD_REGISTRY_404_CARD_NOT_FOUND', 'populated']);
  expect(opened.publication).toMatchObject({ state: 'populated', data: { kind: 'file', producer: { step_id: 'draft', attempt: 1 } } });
  expect(opened.text).toEqual({ state: 'populated', data: { text: '# Report\n', truncated: false } });

  // The host download serves the same file to that reader's browser session.
  env.WYRD_SERVER_URL = server.baseUrl;
  const url = new URL('http://ui.test/t/test-tenant-1/ui/load');
  const cookies = jar();
  await browserSessions.signInWithApiKey('test-tenant-1', credential, url, cookies);
  const browserSession = await browserSessions.read('test-tenant-1', url, cookies);
  const file = await downloadPublication({
    locals: { browserSession },
    params: { tenantKey: 'test-tenant-1', executionId },
    url: new URL('http://ui.test/x/download?step=draft&name=tree&attempt=1&path=nested/b.md')
  } as never);
  expect([file.status, await file.text()]).toEqual([200, 'beta']);
});

/** A deployment hosting Python Verifiers, each test on its own server. */
const capturing = serverTest({ perTest: true, verificationRuntime: true });

capturing('a completed execution shows each step\'s captured value apart from publications, through every host', async ({ server }) => {
  // Setup: `captures-values` ran for two items; its steps captured 0, false, null, a list and one value per item, and published nothing.
  const cards = await Cards.connect();
  const receipt = await cards.declareFromPath(fixture('cards/captured_values/value-desk.yaml'));
  const bundle = mkdtempSync(join(tmpdir(), 'wyrd-ui-value-desk-'));
  await cards.pull(receipt.root, bundle);
  const root = declared(receipt);
  const { key } = await runtimeAccount({ kind: 'Service', name: root.name });
  const desk = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key, workloadUid: root.uid }) });
  await desk.startBifrost();
  const submitted = await desk.run('agent').observe.submit('captures-values', { items: [1, 2] });
  if (submitted.kind !== 'queued') throw new Error('captures-values queues an execution');
  await submitted.execution.wait({ timeoutMs: 60_000 });
  await desk.shutdown();
  const executionId = submitted.execution.id;

  const client = WyrdClient.connect();
  const mcp = await mcpOver(server.baseUrl, client);
  try {
    for (const [host, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
      // The completed details hold every captured value as recorded, falsy and empty ones included.
      const first = await loadExecution({ executionId, node: 'step:none', details: true }, { executor });
      const opened = data(first, host);
      if (opened.details?.state !== 'populated') throw new Error(`${host}: ${JSON.stringify(opened.details)}`);
      expect(opened.details.data.outcome.verdict, host).toBe('passed');
      expect(Object.fromEntries(opened.details.data.outcome.steps.map((step) => [step.id, step.output])), host).toEqual({ zero: 0, off: false, none: null, listed: [2, 'two', null], doubled: [2, 4] });

      // Each step's inspector shows its own value as the final step output, never as missing.
      const shown = render(VerificationExecution, { ...first, onaction: vi.fn() });
      for (const [id, text] of [['zero', '0'], ['off', 'false'], ['none', 'null'], ['listed', '[\n  2,\n  "two",\n  null\n]']] as const) {
        await shown.rerender({ ...(await loadExecution({ executionId, node: `step:${id}`, details: true }, { executor })), onaction: vi.fn() });
        const step = within(shown.container).getByRole('region', { name: `Step ${id}` });
        const final = [...step.querySelectorAll('.field')].find((field) => field.querySelector('.label')?.textContent === 'Final step output');
        expect(final?.querySelector('pre')?.textContent, `${host} ${id}`).toBe(text);
        expect(step, `${host} ${id}`).not.toHaveTextContent('contains no captured step output');
      }

      // A fanout item's invocation keeps its own producer; the final output stays the whole aggregate and no publication appears.
      const item = { item_index: 1, iteration_index: null, attempt: 1 };
      await shown.rerender({ ...(await loadExecution({ executionId, node: 'step:doubled', producer: item, details: true }, { executor })), onaction: vi.fn() });
      const doubled = within(shown.container).getByRole('region', { name: 'Step doubled' });
      expect(doubled.querySelector('[data-producer]'), host).toHaveAttribute('data-producer', 'item 1 · attempt 1');
      const aggregate = [...doubled.querySelectorAll('.field')].find((field) => field.querySelector('.label')?.textContent === 'Final step output');
      expect(aggregate?.querySelector('pre')?.textContent, host).toBe('[\n  2,\n  4\n]');
      expect(doubled.querySelector('[data-preview]'), host).toBeNull();
      shown.unmount();
    }
  } finally {
    await mcp.close();
  }
});

deferred('TASK-005: a Repository grant reads that Repository\'s review sets and nothing of another Repository', async ({ server }) => {
  // Setup: Repositories `api` and `web` both run the `ci-gate` Verifier. `api` is reviewed under two policy versions, `web` once.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  const connection = await GithubConnection.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  github.setPullRequest(1, 7, 'b1'.repeat(20), REVIEW_HEAD);
  github.setPullRequest(2, 7, 'b2'.repeat(20), 'c2'.repeat(20));
  const first = await cards.get(await declarePolicy(cards, github.host, 'acme/api', 'gated'));
  const earlier = await connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, 'task-005-grant-first');
  const second = await cards.get(await declarePolicy(cards, github.host, 'acme/api', 'gated-review'));
  const later = await connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, 'task-005-grant-second');
  const other = await connection.reviewPullRequest({ host: github.host, repository_id: '2', number: 7 }, 'task-005-grant-web');
  const api = first.metadata.name;
  expect(second.metadata.uid).not.toBe(first.metadata.uid);

  // Four readers: the built-in viewer and a custom Card-read role at the `api` family, a viewer of the first policy version only, and a key that may query tables but read no Card.
  await principals.putRole('card_reader', { operations: [{ resource: 'cards', action: 'read' }] });
  const family = { card: { family: { kind: 'Repository', name: api } } } as const;
  const reader = async (name: string, role: string, scope: object) =>
    WyrdClient.connect({ credential: (await principals.createServicePrincipal({ name, assignments: [{ role, scope }] } as never)).credential });
  const readers = {
    viewer: await reader('pr-family-viewer', 'viewer', family),
    custom: await reader('pr-custom-reader', 'card_reader', family),
    exact: await reader('pr-exact-viewer', 'viewer', { card: { version: { kind: 'Repository', name: api, uid: first.metadata.uid } } }),
    tableOnly: WyrdClient.connect({ credential: server.scopedApiKey('pr_table_only', ['bifrost_query:read']) })
  };
  /** Verify's time range for the facet read: the hour these reviews ran in. */
  const lastHour = { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 600_000).toISOString() };
  /** What one reader's loader returns for a pull request of GitHub repository `repository_id`: its generations, the selected members with execution evidence, and the state. */
  const sets = async (client: WyrdClient, repository_id: string, executor = nodeExecutor(client)) => {
    const loaded = await loadReviewSets(pullOf(server, repository_id), { executor });
    if (loaded.result.state !== 'populated') return { state: loaded.result.state, generations: [], members: [] };
    const { generations, selected } = reviewsOf(loaded);
    return { state: 'populated', generations, members: membersOf(selected).filter((member) => member.status !== null).map((member) => member.execution_id) };
  };
  const sorted = (ids: readonly string[]) => [...ids].sort();

  // The administrator sees every set once all three are retained.
  await vi.waitFor(
    async () => {
      server.flushBifrost();
      expect(await sets(admin, '1')).toEqual({ state: 'populated', generations: [later.generation, earlier.generation], members: sorted(later.executions) });
      expect(await sets(admin, '2')).toEqual({ state: 'populated', generations: [other.generation], members: sorted(other.executions) });
    },
    { timeout: 60_000, interval: 500 }
  );

  // A family grant, built-in or custom, reads both `api` sets through either host, and `web` reads as a pull request with no set.
  for (const [role, client] of [['viewer', readers.viewer], ['custom', readers.custom]] as const) {
    const mcp = await mcpOver(server.baseUrl, client);
    try {
      for (const [host, executor] of [['node', nodeExecutor(client)], ['mcp', mcp.executor]] as const) {
        expect(await sets(client, '1', executor), `${role} ${host}`).toEqual({ state: 'populated', generations: [later.generation, earlier.generation], members: sorted(later.executions) });
        expect(await sets(client, '2', executor), `${role} ${host}`).toEqual({ state: 'empty', generations: [], members: [] });
        // Verify's pull request facet and list count `api` alone.
        const rail = await loadFacetRail({ signal: 'executions', facets: ['pull_request'] }, { executor, range: lastHour });
        if (rail.result.state !== 'populated') throw new Error(`${role} ${host}: ${JSON.stringify(rail.result)}`);
        expect(rail.result, `${role} ${host}`).toMatchObject({ state: 'populated', data: { facets: [{ values: { rows: [[`${api}#7`, earlier.executions.length + later.executions.length]] } }] } });
        // A `web` member opened by its link reads as an execution that does not exist.
        expect((await loadExecution({ executionId: other.executions[0] }, { executor })).result, `${role} ${host}`).toMatchObject({ state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } });
        // An `api` member opens with its recorded progress; its Verifier definition is a separate Card this reader was not granted.
        const member = data(await loadExecution({ executionId: later.executions[0], node: 'none' }, { executor }), `${role} ${host}`);
        expect([member.review?.repository, member.definition.state === 'populated', member.invocations?.state], `${role} ${host}`).toEqual([api, false, 'populated']);
      }
    } finally {
      await mcp.close();
    }
  }

  // A grant of the first policy version reads the set that version admitted, and not the set the second version admitted.
  expect(await sets(readers.exact, '1')).toEqual({ state: 'populated', generations: [earlier.generation], members: sorted(earlier.executions) });
  const pinned = reviewsOf(await loadReviewSets(pullOf(server, '1', { generation: earlier.generation }), { executor: nodeExecutor(readers.exact) }));
  expect(pinned.selected?.review.generation).toBe(earlier.generation);
  // The later generation's rows are not this reader's: pinned, it reads as not retained beside the history this reader can see.
  const hidden = reviewsOf(await loadReviewSets(pullOf(server, '1', { generation: later.generation }), { executor: nodeExecutor(readers.exact) }));
  expect([hidden.generations, hidden.selectedState]).toEqual([[earlier.generation], 'empty']);

  // Table permission alone unlocks no Repository's rows.
  expect(await sets(readers.tableOnly, '1')).toEqual({ state: 'empty', generations: [], members: [] });
  expect(await sets(readers.tableOnly, '2')).toEqual({ state: 'empty', generations: [], members: [] });

  // Removing the family grant ends the next read for the same client; granting it again restores it.
  const viewerId = (await principals.list({ kind: 'service' })).principals.find((principal) => principal.name === 'pr-family-viewer')!.principal_id;
  const [binding] = (await principals.bindings({ principal_id: viewerId })).bindings;
  await principals.unbind(binding.id);
  await vi.waitFor(async () => expect((await sets(readers.viewer, '1')).state).not.toBe('populated'), { timeout: 30_000, interval: 500 });
  await principals.bind({ subject: { principal: { id: viewerId, kind: 'service' } }, role: 'viewer', scope: family });
  await vi.waitFor(async () => expect((await sets(readers.viewer, '1')).generations).toEqual([later.generation, earlier.generation]), { timeout: 30_000, interval: 500 });
});

deferred('TASK-007: a pull request execution keeps its recorded GitHub delivery apart from its verdict after its queue row is removed, through the Node and MCP hosts', async ({ server }) => {
  // Setup: `acme/api` runs the `ci-gate` Verifier on pull request 7; `acme/web` is another Repository of the same tenant.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  const connection = await GithubConnection.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  const api = (await declarePolicy(cards, github.host, 'acme/api', 'gated')).name;
  const review = (key: string) => connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, key);

  // Head A is admitted and waits for CI; head B supersedes it, and CI then passes B.
  const NEWER = 'b3'.repeat(20);
  github.setPullRequest(1, 7, 'b1'.repeat(20), REVIEW_HEAD);
  const earlier = await review('task-007-earlier');
  github.setPullRequest(1, 7, 'b1'.repeat(20), NEWER);
  const later = await review('task-007-later');
  const [superseded, current] = [earlier.executions[0], later.executions[0]];
  github.setPullRequest(2, 7, 'b2'.repeat(20), 'c2'.repeat(20));
  const other = (await connection.reviewPullRequest({ host: github.host, repository_id: '2', number: 7 }, 'task-007-web')).executions[0];
  const newer = await verify.Execution.connect(current, { client: admin });
  let head = '';
  await vi.waitFor(
    async () => {
      const waiting = await newer.status();
      expect(waiting.waiting).toContain('ci');
      head = waiting.pull_request?.head.sha ?? '';
    },
    { timeout: 30_000, interval: 200 }
  );
  await (await verify.Evidence.connect({ client: admin })).publish('ci', { status: 'green' }, { repository: 'acme/api', commit: head });
  expect((await newer.wait({ timeoutMs: 30_000 })).outcome.verdict).toBe('passed');

  // The recorded delivery of each, read before any cleanup. The superseded execution never reached a delivery attempt, so nothing is recorded for it: it stays pending, never the newer execution's outcome.
  const status = async (id: string) => (await verify.Execution.connect(id, { client: admin })).status();
  const before = new Map<string, Awaited<ReturnType<typeof status>>>();
  await vi.waitFor(
    async () => {
      const [earlierState, laterState] = [await status(superseded), await status(current)];
      expect([earlierState.status, earlierState.github_delivery, laterState.status, laterState.github_delivery?.status]).toEqual([
        'cancelled',
        { status: 'pending' },
        'completed',
        'delivered'
      ]);
      before.set(superseded, earlierState).set(current, laterState);
    },
    { timeout: 60_000, interval: 500 }
  );

  // Action: the scheduling rows of both settled executions are removed while Postgres stays available.
  server.removeSettledExecutionRow(superseded);
  server.removeSettledExecutionRow(current);
  server.flushBifrost();

  // A viewer of the `api` family only, with no Verifier or GitHub configuration grant.
  const assignments = [{ role: 'viewer', scope: { card: { family: { kind: 'Repository', name: api } } } }] as const;
  const reader = WyrdClient.connect({ credential: (await principals.createServicePrincipal({ name: 'delivery-reader', assignments })).credential });
  const mcp = await mcpOver(server.baseUrl, reader);
  try {
    for (const [host, executor] of [['node', nodeExecutor(reader)], ['mcp', mcp.executor]] as const) {
      const requests: WireRequest[] = [];
      const recording: Executor = { run: (batch, signal) => (requests.push(...batch), executor.run(batch, signal)) };
      for (const [id, generation, outcome] of [
        [superseded, earlier.generation, 'pending'],
        [current, later.generation, 'delivered']
      ] as const) {
        const loaded = await loadExecution({ executionId: id, node: 'none' }, { executor: recording });
        const shown = data(loaded, `${host} ${outcome}`);
        const recorded = before.get(id)!;
        // The same pull request, pinned review set, verdict and delivery the execution recorded before cleanup.
        for (const field of ['status', 'pull_request', 'result', 'github_delivery'] as const) expect(shown.status[field], `${host} ${outcome} ${field}`).toEqual(recorded[field]);
        expect(shown.review?.generation, host).toBe(generation);
        const view = render(VerificationExecution, loaded);
        const delivery = view.container.querySelector('[data-github-delivery]');
        expect(delivery, `${host} ${outcome}`).toHaveAttribute('data-github-delivery', outcome);
        expect(view.container.querySelector('[data-verdict]'), host).toHaveAttribute('data-verdict', recorded.result?.outcome.verdict ?? '');
        expect(view.container.querySelector('[data-execution-status]'), host).toHaveAttribute('data-execution-status', recorded.status);
        if (outcome === 'pending') expect(delivery, host).not.toHaveTextContent('queued');
        view.unmount();
      }
      // Reading is all it does: no write, retry or new verification is requested.
      const reads = ['verification.get_execution', 'cards.get_by_ref', 'cards.get_by_uid', 'bifrost.query', 'verification.list_invocations'];
      expect(requests.filter((request) => !reads.includes(request.op)), host).toEqual([]);
      // Another Repository's execution reads as one that does not exist, with no provider detail.
      const hidden = await loadExecution({ executionId: other, node: 'none' }, { executor });
      expect(hidden.result, host).toMatchObject({ state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } });
      expect(JSON.stringify(hidden.result), host).not.toContain('github_delivery');
    }
  } finally {
    await mcp.close();
  }
});

deferred('TASK-007: refused, recovered and superseded GitHub deliveries read as recorded through the Node and MCP hosts, and reading changes nothing', async ({ server }) => {
  // Setup: `acme/api` runs the `ci-gate` Verifier on its pull requests; each passes once CI publishes for its head.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  const connection = await GithubConnection.connect({ client: admin });
  const evidence = await verify.Evidence.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  const api = (await declarePolicy(cards, github.host, 'acme/api', 'gated')).name;
  const status = async (id: string) => (await verify.Execution.connect(id, { client: admin })).status();
  /** Review pull request `number` at `head` and return its one member once it waits for CI and its in-progress Check is delivered, so its terminal delivery is the Check update. */
  const admit = async (number: number, head: string, key: string) => {
    github.setPullRequest(1, number, 'b1'.repeat(20), head);
    const [id] = (await connection.reviewPullRequest({ host: github.host, repository_id: '1', number }, key)).executions;
    await vi.waitFor(
      async () => {
        const state = await status(id);
        expect([state.waiting?.includes('ci'), state.github_delivery?.status]).toEqual([true, 'delivered']);
      },
      { timeout: 30_000, interval: 200 }
    );
    return id;
  };
  /** `id`'s status once it completed and GitHub delivery recorded something other than pending. */
  const settled = async (id: string) =>
    vi.waitFor(
      async () => {
        const state = await status(id);
        expect([state.status, state.github_delivery?.status === 'pending']).toEqual(['completed', false]);
        return state;
      },
      { timeout: 60_000, interval: 500 }
    );

  // GitHub refuses the terminal Check update of pull request 7: a failed delivery, never retried, beside its passed verdict.
  const refused = await admit(7, 'a7'.repeat(20), 'task-007-refused');
  github.failNextDeliveryRequest('PATCH /check-runs', 'refuse');
  await evidence.publish('ci', { status: 'green' }, { repository: 'acme/api', commit: 'a7'.repeat(20) });
  const refusedState = await settled(refused);
  expect([refusedState.github_delivery, refusedState.result?.outcome.verdict]).toEqual([{ status: 'failed', reason: 'github_refused' }, 'passed']);

  // GitHub applies pull request 8's Check update but its answer is lost: delivery retries and records it delivered.
  const recovered = await admit(8, 'a8'.repeat(20), 'task-007-recovered');
  github.failNextDeliveryRequest('PATCH /check-runs', 'lose_answer');
  await evidence.publish('ci', { status: 'green' }, { repository: 'acme/api', commit: 'a8'.repeat(20) });
  const recoveredState = await settled(recovered);
  expect([recoveredState.github_delivery, recoveredState.result?.outcome.verdict]).toEqual([{ status: 'delivered' }, 'passed']);

  // Pull request 9 is pushed to while its terminal Check update is in flight: the earlier execution is skipped as superseded, and the newer one waits with its own in-progress Check.
  const earlier = await admit(9, 'a9'.repeat(20), 'task-007-earlier');
  const held = github.stallNextDeliveryRequest('PATCH /check-runs');
  await evidence.publish('ci', { status: 'green' }, { repository: 'acme/api', commit: 'a9'.repeat(20) });
  await held.arrived();
  const later = await admit(9, 'b9'.repeat(20), 'task-007-later');
  held.release();
  const earlierState = await settled(earlier);
  expect([earlierState.github_delivery, earlierState.result?.outcome.verdict]).toEqual([{ status: 'skipped', reason: 'superseded' }, 'passed']);
  const laterState = await status(later);
  expect([laterState.status, laterState.github_delivery, laterState.pull_request?.head.sha]).toEqual(['waiting', { status: 'delivered' }, 'b9'.repeat(20)]);

  // The settled executions' scheduling rows are removed while Postgres stays available.
  for (const id of [refused, recovered, earlier]) server.removeSettledExecutionRow(id);
  server.flushBifrost();

  // What the tenant has recorded before any UI read: its executions, its results, and every request GitHub received.
  const retained = await Bifrost.connect({ client: admin });
  const counted = async () => {
    server.flushBifrost();
    const [[executions], [results]] = await Promise.all(
      ['SELECT count(DISTINCT execution_id) AS n FROM bifrost.verification.execution_inputs', 'SELECT count(*) AS n FROM bifrost.verification.results'].map((sql) =>
        retained.sql(sql, [], z.object({ n: z.coerce.number() }))
      )
    );
    return { executions: executions.n, results: results.n, provider: github.deliveryRequests() };
  };
  const recorded = await counted();

  // A viewer of the `api` family only, with no Verifier or GitHub configuration grant.
  const assignments = [{ role: 'viewer', scope: { card: { family: { kind: 'Repository', name: api } } } }] as const;
  const reader = WyrdClient.connect({ credential: (await principals.createServicePrincipal({ name: 'outcome-reader', assignments })).credential });
  const mcp = await mcpOver(server.baseUrl, reader);
  try {
    for (const [host, executor] of [['node', nodeExecutor(reader)], ['mcp', mcp.executor]] as const) {
      const requests: WireRequest[] = [];
      const recording: Executor = { run: (batch, signal) => (requests.push(...batch), executor.run(batch, signal)) };
      for (const [id, before, outcome] of [
        [refused, refusedState, 'failed'],
        [recovered, recoveredState, 'delivered'],
        [earlier, earlierState, 'skipped'],
        [later, laterState, 'delivered']
      ] as const) {
        const loaded = await loadExecution({ executionId: id, node: 'none' }, { executor: recording });
        const shown = data(loaded, `${host} ${outcome}`);
        // Each execution keeps its own pull request head, verdict and delivery: the earlier one on pull request 9 is never the later one's.
        for (const field of ['status', 'pull_request', 'result', 'github_delivery'] as const) expect(shown.status[field], `${host} ${outcome} ${field}`).toEqual(before[field]);
        const view = render(VerificationExecution, loaded);
        const delivery = view.container.querySelector('[data-github-delivery]');
        expect(delivery, `${host} ${outcome}`).toHaveAttribute('data-github-delivery', outcome);
        expect(view.container.querySelector('[data-verdict]'), `${host} ${outcome}`).toHaveAttribute('data-verdict', before.result?.outcome.verdict ?? '');
        view.unmount();
      }
      const reads = ['verification.get_execution', 'cards.get_by_ref', 'cards.get_by_uid', 'bifrost.query', 'verification.list_invocations'];
      expect(requests.filter((request) => !reads.includes(request.op)), host).toEqual([]);
    }
  } finally {
    await mcp.close();
  }
  // Reading started no execution, judged nothing again and sent GitHub nothing: no retry of the refusal, no update of the waiting one's Check.
  expect(await counted()).toEqual(recorded);
});

deferred('TASK-007: a pinned earlier review set and its member keep their recorded GitHub delivery through every host after the queue row is removed and the pull request moves on', async ({ server }) => {
  // Setup: `acme/api` runs `ci-gate` on pull request 7. Head A is reviewed and waits; head B supersedes it before it starts and passes once CI publishes.
  const github = server.githubApp;
  const admin = await connectGithub(server);
  const cards = await Cards.connect({ client: admin });
  const principals = await Principals.connect({ client: admin });
  const connection = await GithubConnection.connect({ client: admin });
  await cards.declareFromPath(fixture('cards/deferred_evidence/repository.yaml'));
  const api = (await declarePolicy(cards, github.host, 'acme/api', 'gated')).name;
  const review = (key: string) => connection.reviewPullRequest({ host: github.host, repository_id: '1', number: 7 }, key);
  github.setPullRequest(1, 7, 'b1'.repeat(20), REVIEW_HEAD);
  const earlier = await review('task-007-pinned');
  github.setPullRequest(1, 7, 'b1'.repeat(20), 'b3'.repeat(20));
  const later = await review('task-007-newer');
  const [member] = earlier.executions;
  const newer = await verify.Execution.connect(later.executions[0], { client: admin });
  await vi.waitFor(async () => expect((await newer.status()).waiting).toContain('ci'), { timeout: 30_000, interval: 200 });
  await (await verify.Evidence.connect({ client: admin })).publish('ci', { status: 'green' }, { repository: 'acme/api', commit: 'b3'.repeat(20) });
  expect((await newer.wait({ timeoutMs: 30_000 })).outcome.verdict).toBe('passed');
  const before = await (await verify.Execution.connect(member, { client: admin })).status();
  expect([before.status, before.github_delivery, before.pull_request?.head.sha]).toEqual(['cancelled', { status: 'pending' }, REVIEW_HEAD]);

  // Action: the member's scheduling row is removed, then the pull request receives a new head while the pinned link is open.
  server.removeSettledExecutionRow(member);
  github.setPullRequest(1, 7, 'b1'.repeat(20), 'c4'.repeat(20));
  expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, 'synchronize')).toBe(202);
  const PINNED = pullOf(server, '1', { generation: earlier.generation });
  const MEMBER = { executionId: member, node: 'none' };
  const range = { from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date(Date.now() + 60_000).toISOString() };

  // A viewer of the `api` family only, with no Verifier or GitHub configuration grant, and a viewer of `web` alone.
  const viewer = async (name: string, family: string) =>
    WyrdClient.connect({ credential: (await principals.createServicePrincipal({ name, assignments: [{ role: 'viewer', scope: { card: { family: { kind: 'Repository', name: family } } } }] })).credential });
  const reader = await viewer('pinned-reader', api);
  const outsider = await viewer('pinned-outsider', 'web');
  const mcp = await mcpOver(server.baseUrl, reader);
  try {
    for (const [host, executor] of [['node', nodeExecutor(reader)], ['mcp', mcp.executor]] as const) {
      // Read twice, as a refresh would: the pinned set stays the earlier one while the plain link has moved on, and its member keeps its own recorded delivery.
      for (const read of ['first', 'refresh']) {
        const sets = await vi.waitFor(
          async () => {
            server.flushBifrost();
            const loaded = reviewsOf(await loadReviewSets(PINNED, { executor, range }), host);
            expect(loaded.generations, `${host} ${read}`).toHaveLength(3);
            return loaded;
          },
          { timeout: 30_000, interval: 500 }
        );
        expect(sets.generations[0], `${host} ${read}`).not.toBe(earlier.generation);
        expect(sets.selected?.review.generation, `${host} ${read}`).toBe(earlier.generation);
        expect(membersOf(sets.selected).map(({ execution_id, status }) => [execution_id, status]), `${host} ${read}`).toEqual([[member, 'cancelled']]);
        const shown = data(await loadExecution(MEMBER, { executor }), `${host} ${read}`);
        for (const field of ['status', 'pull_request', 'result', 'github_delivery'] as const) expect(shown.status[field], `${host} ${read} ${field}`).toEqual(before[field]);
        expect(shown.review, `${host} ${read}`).toEqual({ repository: api, generation: earlier.generation });
      }
    }
  } finally {
    await mcp.close();
  }

  // A custom app's server reads the same pinned set and member with its own key, and never returns the key.
  for (const [component, input] of [['ReviewSets', PINNED], ['VerificationExecution', MEMBER]] as const) {
    const answer = await loadExamplePanel({ request: new Request('http://app.test/view/load', { method: 'POST', body: JSON.stringify({ component, input, range }) }) } as never);
    const text = await answer.text();
    expect(text).not.toContain(server.apiKey);
    expect(JSON.parse(text), component).toMatchObject(
      component === 'ReviewSets'
        ? { result: { state: 'populated', data: { selected: { state: 'populated', data: { review: { generation: earlier.generation }, members: [{ execution_id: member }] } } } } }
        : { result: { state: 'populated', data: { status: { status: 'cancelled', github_delivery: { status: 'pending' }, pull_request: { head: { sha: REVIEW_HEAD } } }, review: { generation: earlier.generation } } } }
    );
  }

  // The built `ui://wyrd/view` artifact draws the pinned set and the member's pending delivery through host tools/call alone, answered by the real MCP server as the reader.
  const artifactHost = new Client({ name: 'wyrd-ui-artifact-host', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await artifactHost.connect(new StreamableHTTPClientTransport(new URL('/mcp', server.baseUrl), { fetch: reader.httpAuth }));
  try {
    const doc = {
      version: 'wyrd.view/v1',
      catalogId: 'wyrd.ui/v1',
      range,
      panels: [
        { id: 'sets', component: 'ReviewSets', input: PINNED },
        { id: 'member', component: 'VerificationExecution', input: MEMBER }
      ]
    };
    const built = await appBridgeView(doc, async (name, args) => ((await artifactHost.callTool({ name, arguments: args })).structuredContent ?? {}) as object);
    const panel = (id: string) => built.document.querySelector(`[data-panel="${id}"]`) as Element;
    await vi.waitFor(() => expect(panel('member').querySelector('[data-github-delivery]')).toHaveAttribute('data-github-delivery', 'pending'));
    await vi.waitFor(() => expect(panel('sets').querySelectorAll('.outs tbody tr')).toHaveLength(1));
    expect(panel('sets').querySelector('.setrow[aria-current="true"]')?.textContent).toContain(earlier.generation.slice(0, 8));
    expect(panel('member').querySelector('[data-github-delivery]')).not.toHaveTextContent('queued');
    // Every MCP tool it called is a read tool.
    const reads = ['verification.get_execution', 'cards.get', 'bifrost.query', 'verification.list_invocations'];
    expect(built.calls.map((call) => call.name).filter((name) => !reads.includes(name))).toEqual([]);
  } finally {
    await artifactHost.close();
  }

  // A reader without the `api` grant finds neither the member nor the pinned set, and reads no provider detail.
  const refused = await loadExecution(MEMBER, { executor: nodeExecutor(outsider) });
  expect(refused.result).toMatchObject({ state: 'error', problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND' } });
  const unseen = await loadReviewSets(PINNED, { executor: nodeExecutor(outsider), range });
  // The pinned set reads exactly as a pull request that was never reviewed.
  const neverReviewed = await loadReviewSets(pullOf(server, '1', { number: 99, generation: earlier.generation }), { executor: nodeExecutor(admin), range });
  expect(unseen.result).toEqual(neverReviewed.result);
  expect(unseen.result).toMatchObject({ state: 'populated', data: { history: { state: 'empty' }, selected: { state: 'empty' } } });
  for (const answer of [refused, unseen]) expect(JSON.stringify(answer.result)).not.toMatch(/github_delivery|acme\/api|b1b1b1/);
});
