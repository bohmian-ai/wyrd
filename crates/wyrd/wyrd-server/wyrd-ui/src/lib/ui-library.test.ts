import { render } from '@testing-library/svelte';
import { createRawSnippet } from 'svelte';
import { expect, test } from 'vitest';
import * as development from '$lib/server/development';
import TenantLayout from '../routes/t/[tenantKey]/+layout.svelte';
import SignedIn from '../routes/t/[tenantKey]/+page.svelte';
import Account from '../routes/t/[tenantKey]/settings/account/+page.svelte';

const tenant = { key: 'acme', name: 'Acme' };
const session = {
  subject: { id: 'user', name: 'Jordan Reyes' },
  tenants: [tenant, { key: 'research', name: 'Research' }],
  expiresAt: 1
};

test('TASK-002: Retained pages without mocks', () => {
  // Retained routes render plain markup: no deleted shared component or feature imports.
  const sources = import.meta.glob('/src/routes/**/*.svelte', {
    query: '?raw',
    import: 'default',
    eager: true
  }) as Record<string, string>;
  for (const [path, source] of Object.entries(sources))
    expect(source, path).not.toMatch(/\$lib\/(components|features)\//);

  // The mock-data switch is gone; only the development identity remains.
  expect(Object.keys(development).filter((name) => /mock/i.test(name))).toEqual([]);

  // The signed-in page greets the principal and names the tenant, with no domain data.
  const page = render(SignedIn, { data: { tenant, session } } as never);
  expect(page.getByRole('heading', { level: 1 })).toHaveTextContent(/^(Good (morning|afternoon|evening)|Hello), Jordan Reyes$/);
  expect(page.container).toHaveTextContent('acme');
  expect(page.container.textContent).not.toMatch(/Recent changes|Recently viewed Cards/);
  page.unmount();

  // The tenant layout's name block opens the person's own account page and carries the mode control.
  const children = createRawSnippet(() => ({ render: () => '<p>child</p>' }));
  const layout = render(TenantLayout, { data: { tenant, session, me: null }, children } as never);
  expect(layout.getByRole('link', { name: /Jordan Reyes/ })).toHaveAttribute('href', '/t/acme/settings/account');
  expect(layout.getByRole('button', { name: /Switch to (light|dark) mode/ })).toBeInTheDocument();
  expect(layout.getByText('child')).toBeInTheDocument();
  layout.unmount();

  // The account page keeps workspace switching and sign-out for the current workspace.
  const account = render(Account, { data: { tenant, session, me: null, profile: null, keys: null, recovery: false, problem: null }, form: null } as never);
  const switches = account.container.querySelectorAll('form[action="/?/switch"] button[name="tenantKey"]');
  expect([...switches].map((button) => button.getAttribute('value'))).toEqual(['acme', 'research']);
  const signOut = account.getByRole('button', { name: 'Sign out' });
  expect(signOut.closest('form')).toHaveAttribute('action', '/?/logout');
  expect(signOut.closest('form')?.querySelector('input[name="tenantKey"]')).toHaveValue('acme');
});

import { fireEvent, waitFor, within } from '@testing-library/svelte';
import { tick } from 'svelte';
import { vi } from 'vitest';
import {
  type ActionIntent,
  type ActionState,
  ArtifactTable,
  CardFacts,
  CardHeader,
  CardInventory,
  CardRefChip,
  PromptMessages,
  PromptVariables,
  RelationshipList,
  UsedBy,
  VersionDiff,
  RunsOn,
  RepositoryIndex,
  RepositoryPolicy,
  ReviewSets,
  RepositoryDeclare,
  GithubIntegration,
  VerifierDefinition,
  VerifierGraph,
  VerificationExecution,
  fmtYaml,
  diffLines,
  Chart,
  Drawer,
  DurationBar,
  EmptyState,
  FacetRail,
  LineChart,
  fmtCardRef,
  RecordDetail,
  RecordTable,
  Sparkline,
  StackedBars,
  StatStrip,
  TraceWaterfall,
  StatusPill,
  StatusMark,
  type CardRef,
  type Executor,
  type QueryResult,
  type WireRequest,
  type WireResult
} from 'wyrd-ai-ui';
import {
  chartParams,
  inventoryFilter,
  loadArtifactTable,
  loadCardFacts,
  loadCardHeader,
  loadCardInventory,
  loadPromptMessages,
  loadPromptVariables,
  loadRelationshipList,
  loadUsedBy,
  loadVersionDiff,
  definitionGraph,
  loadRunsOn,
  verifierLabels as labelVerifiers,
  loadRepositoryIndex,
  loadRepositoryPolicy,
  loadReviewSets,
  loadReview,
  loadReviewHistory,
  loadRepositoryDeclare,
  loadGithubIntegration,
  loadVerifierDefinition,
  executionStates,
  loadExecution,
  loadChart,
  loadFacetRail,
  loadRecordDetail,
  loadRecordTable,
  loadStatStrip,
  loadTraceOverview,
  loadTraceWaterfall,
  parseNanos,
  shapeChart,
  spanTree,
  statQueries,
  validateIntent,
  validatePanel,
  type ChartInput,
  type VersionDiffData
} from 'wyrd-ai-ui/loaders';
import { mountView, remoteLoader, validateView, WyrdView } from 'wyrd-ai-ui/view';
import examples from '../../../../../wyrd-spec/schemas/ui_problem_examples.json';
import { POST as bffLoad } from '../routes/t/[tenantKey]/ui/load/+server';
import { POST as exampleLoad } from '../../../../../../examples/ui-app/src/routes/view/load/+server';
import { mcpExecutor } from 'wyrd-ai-ui/mcp';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { Bifrost, GithubConnection, WyrdError, verify, type CardTypes, type WyrdClient } from 'wyrd-ai';
import catalog from 'wyrd-ai-ui/catalog.json';
import { place as placeAll, rowsHeight } from '../../packages/ui/src/lib/layout';
import { STATE_ROOM, layoutDefinition } from '../../packages/ui/src/lib/verifier-layout';
import { CARD_TABS, PROMPT_TABS, readInventory, writeDetail, writeInventory } from '$lib/cards-host';
import { load as loadCardDetail } from '../routes/t/[tenantKey]/cards/detail/+page.server';
import {
  AGENT,
  agent,
  artifacts,
  AUTHORED_SQL,
  authored,
  connection,
  inventory,
  NATIVE,
  notFound,
  PROMPT,
  lookup,
  prompts,
  SERVICE,
  bareSpan,
  buckets,
  card,
  costs,
  denied,
  DRIFT_VERIFIER,
  driftReport,
  exact,
  executionDetails,
  executionStatus,
  findingFeedback,
  reviewReport,
  reviewedDetails,
  EXECUTIONS,
  invocations,
  facet,
  executions,
  executionsByVerdict,
  VERIFIER_UIDS,
  verifierLabels,
  fixtureExecutor,
  LOG,
  logRow,
  logs,
  observeAnswer,
  RANGE,
  STACKED,
  registered,
  repositories,
  repositoryListing,
  series,
  service,
  SESSION_VERIFIER,
  spanRow,
  spans,
  stateExecutors,
  summary,
  terminal,
  timeseries,
  total,
  trace,
  TRACE,
  traceCounts,
  traces,
  VERIFIER,
  verifiers
} from '$lib/ui-fixtures';
import { reactive } from '$lib/ui-fixtures.svelte';
import { languageOf, languageOfPath, tokenize, type Language } from '../../packages/ui/src/lib/highlight';
import Code from '../../packages/ui/src/lib/components/Code.svelte';

/** An executor answering each read with `answer` and recording every request and signal. */
function recording(answer: (request: WireRequest) => WireResult | Promise<WireResult>) {
  const calls: { request: WireRequest; signal?: AbortSignal }[] = [];
  const executor: Executor = {
    run: (requests, signal) =>
      Promise.all(requests.map((request) => (calls.push({ request, signal }), answer(request)))) as never
  };
  return { executor, calls };
}

test('stacked bars pair colour with pattern, skip uncounted slots and keep one series shown', async () => {
  const bars = render(StackedBars, { label: 'Accepted ingress', ...STACKED, xFormat: String, yFormat: String, unit: 'GB' });
  const slots = () => bars.container.querySelectorAll('svg[role=img] g');
  expect(slots()).toHaveLength(5);
  expect(bars.container.querySelectorAll('rect.partial')).toHaveLength(2);
  const fills = [...bars.container.querySelectorAll('.legendbtn rect')].map((rect) => rect.getAttribute('fill'));
  expect(new Set(fills).size).toBe(3);
  const [traces, logs, objects] = bars.getAllByRole('button');
  await fireEvent.click(traces);
  await fireEvent.click(logs);
  await fireEvent.click(objects);
  expect(objects).toHaveAttribute('aria-pressed', 'true');
  expect(traces).toHaveAttribute('aria-pressed', 'false');
  expect(bars.container.querySelectorAll('svg[role=img] rect.seg')).toHaveLength(1);
  bars.unmount();

  // A 31-day month omits day 30 so the penultimate tick never collides with day 31.
  const days31 = Array.from({ length: 31 }, (_, i) => i + 1);
  const month = render(StackedBars, {
    label: 'Accepted ingress, December 2026',
    slots: days31,
    series: [{ key: 'traces', label: 'Traces', values: days31.map(() => 1) }],
    xFormat: (d: number) => `${d} Dec`,
    yFormat: String,
    unit: 'GB'
  });
  const xLabels = [...month.container.querySelectorAll('svg[role=img] text.tick[text-anchor=middle]')].map((node) => node.textContent);
  expect(xLabels).toContain('1 Dec');
  expect(xLabels).toContain('25 Dec');
  expect(xLabels).toContain('31 Dec');
  expect(xLabels).not.toContain('30 Dec');
  month.unmount();
});

test('a facet rail reads each facet on its own under the same population, keeping its typed values', async () => {
  const column = (name: string, data_type: string) => ({ name, data_type, nullable: true });
  const read = recording((request) => {
    const severity = (request as { sql: string }).sql.includes('severity_text');
    return {
      ok: true,
      value: severity
        ? { columns: [column('value', 'Utf8'), column('n', 'Int64'), column('severity_number', 'Int32')], rows: [['ERROR', 4, 17], [null, 1, null]], terminal: { outcome: 'success', row_count: 2, warnings: [] } }
        : { columns: [column('value', 'Int32'), column('n', 'Int64')], rows: [[9, 5]], terminal: { outcome: 'success', row_count: 1, warnings: [] } }
    } as never;
  });
  const loaded = await loadFacetRail(
    { signal: 'logs', facets: ['severity_text', 'severity_number'], where: [{ column: 'service_name', value: 'search' }] },
    { executor: read.executor, range: RANGE }
  );

  // One bounded read per facet, each under the same range and bound WHERE.
  expect(read.calls.map(({ request }) => request)).toEqual([
    expect.objectContaining({ op: 'bifrost.query', params: [RANGE.from, RANGE.to, 'search'], max_rows: 11 }),
    expect.objectContaining({ op: 'bifrost.query', params: [RANGE.from, RANGE.to, 'search'], max_rows: 11 })
  ]);
  // Each facet keeps its own typed value column, its count, and severity only where it names a level.
  expect(loaded.result).toMatchObject({
    state: 'populated',
    data: {
      facets: [
        { column: 'severity_text', values: { columns: [column('value', 'Utf8'), column('n', 'Int64'), column('severity_number', 'Int32')], rows: [['ERROR', 4, 17], [null, 1, null]] } },
        { column: 'severity_number', values: { columns: [column('value', 'Int32'), column('n', 'Int64')], rows: [[9, 5]] } }
      ]
    }
  });
  // A refused facet refuses its rail; it never shows another facet's counts as its own.
  const refused = recording(() => ({ ok: false, problem: { code: 'WYRD_SPEC_403_QUERY_FORBIDDEN', title: 'Denied', status: 403 } }) as never);
  expect((await loadFacetRail({ signal: 'traces', facets: ['service_name'] }, { executor: refused.executor, range: RANGE })).result).toMatchObject({ state: 'denied' });
});

test('the trace overview reads three charts and two totals as five separate reads, a failed one failing only its own section', async () => {
  const column = (name: string, data_type = 'Int64') => ({ name, data_type, nullable: true });
  const result = (columns: string[], rows: unknown[][]) => ({ ok: true, value: { columns: columns.map((name) => column(name, name === 'at' ? 'Timestamp(ns, "+00:00")' : 'Int64')), rows, terminal: { outcome: 'success', row_count: rows.length, warnings: [] } } });
  const answers = [
    result(['at', 'spans'], [['T1', 12]]),
    { ok: false, problem: { code: 'WYRD_SPEC_503_UNAVAILABLE', title: 'Unavailable', status: 503 } },
    result(['at', 'p95', 'p50'], [['T1', 9, 4]]),
    result(['spans', 'traces', 'error_traces', 'span_p95_ms'], [[12, 5, 1, 7]]),
    result(['p95_ms', 'p50_ms'], [[8, 3]])
  ];
  let next = 0;
  const read = recording(() => answers[next++] as never);
  const overview = await loadTraceOverview({ where: [{ column: 'service_name', value: 'api' }] }, { executor: read.executor, range: RANGE });

  expect(read.calls).toHaveLength(5);
  expect(overview.spans.result).toMatchObject({ state: 'populated', data: { rows: [['T1', 12]] } });
  expect(overview.errors.result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_503_UNAVAILABLE' } });
  expect(overview.duration.result).toMatchObject({ state: 'populated', data: { rows: [['T1', 9, 4]] } });
  // Range totals come from their own whole-range reads, never from buckets.
  expect(overview.totals).toMatchObject({
    state: 'populated',
    data: { columns: ['spans', 'traces', 'error_traces', 'span_p95_ms', 'p95_ms', 'p50_ms'].map((name) => expect.objectContaining({ name })), rows: [[12, 5, 1, 7, 8, 3]] }
  });
  // Each chart's Open in Query SQL is the read that answered it, with the same binds.
  for (const [index, chart] of [overview.spans, overview.errors, overview.duration].entries())
    expect(read.calls[index].request).toMatchObject({ sql: chart.input.sql, params: chart.executed?.params });
});

test('TASK-003: Validated portable rendering', async () => {
  // Every catalog component and its declared states are generated, with view-document shape.
  expect(Object.keys(catalog.components)).toEqual(expect.arrayContaining(['Chart', 'CardHeader']));
  expect(catalog.components.Chart.emits.map((action) => action.name)).toEqual(['chart.range', 'chart.open_in_query']);
  expect(catalog.view.required).toEqual(['version', 'catalogId', 'range', 'panels']);

  // Timeseries: one line per series value, each with a distinct dash and marker in the legend.
  const plot = render(Chart, { input: timeseries, result: { state: 'populated', data: series } });
  expect(plot.getByRole('heading', { name: 'Latency · ms' })).toBeInTheDocument();
  const legend = plot.container.querySelectorAll('.legend tbody th');
  expect([...legend].map((item) => item.textContent?.trim())).toEqual(['a', 'b']);
  expect(new Set([...plot.container.querySelectorAll('.legend line')].map((line) => line.getAttribute('stroke-dasharray'))).size).toBe(2);
  // Focus opens the tooltip on the latest point; Home walks to the first. A zone-less timestamp reads as UTC.
  const svg = plot.getByRole('application');
  await fireEvent.focus(svg);
  expect(plot.getByRole('status')).toHaveTextContent('2026-10-20 11:00 UTC');
  expect(plot.getByRole('status')).toHaveTextContent('b: —');
  await fireEvent.keyDown(svg, { key: 'Home' });
  expect(plot.getByRole('status')).toHaveTextContent('a: 120 ms');
  // Without a host handler, as on the Query page itself, there is no Open in Query.
  expect(plot.queryByRole('button', { name: /Open in Query/ })).toBeNull();
  plot.unmount();

  // The input's bar mark stacks each instant's series as bars instead of lines.
  const stackedPlot = render(Chart, { input: { ...timeseries, mark: 'bar' } as ChartInput, result: { state: 'populated', data: series } });
  expect(stackedPlot.container.querySelectorAll('rect.segment').length).toBeGreaterThan(0);
  expect(stackedPlot.container.querySelectorAll('svg.plot polyline')).toHaveLength(0);
  stackedPlot.unmount();

  // Every series the SQL returns keeps its own line and values; the first twenty are drawn and the rest listed to choose, never summed into "other".
  const models = (count: number): QueryResult => ({ ...series, rows: Array.from({ length: count }, (_, index) => ['2026-10-20T10:00:00Z', `m${index + 1}`, index + 1]), terminal: terminal(count) });
  const captions = (view: { container: Element }) => [...view.container.querySelectorAll('.legend tbody th')].map((item) => item.textContent?.trim());
  for (const count of [5, 20, 21]) {
    const many = render(Chart, { input: timeseries, result: { state: 'populated', data: models(count) } });
    const labels = captions(many);
    expect(labels).toEqual(Array.from({ length: count }, (_, index) => `m${index + 1}`));
    const drawn = Math.min(count, 20);
    const cues = [...many.container.querySelectorAll('.legend svg')].slice(0, drawn).map((icon) => `${icon.querySelector('line')?.getAttribute('stroke-dasharray')}|${icon.querySelector('path')?.getAttribute('d')}`);
    expect(new Set(cues).size).toBe(drawn);
    expect(many.container.querySelectorAll('svg.plot polyline')).toHaveLength(drawn);
    await fireEvent.focus(many.getByRole('application'));
    expect(many.getByRole('status')).toHaveTextContent('m1: 1 ms');
    expect(many.getByRole('status')).not.toHaveTextContent('other');
    many.unmount();
  }
  // An authored series named "other" is one more series, plotted as the SQL returned it.
  const grouped = (groups: [string, number][]): QueryResult => ({ ...series, rows: groups.map(([name, value]) => ['2026-10-20T10:00:00Z', name, value]), terminal: terminal(groups.length) });
  const readings = (view: { container: Element }) => [...view.container.querySelectorAll('.tooltip span')].map((item) => item.textContent);
  const named = render(Chart, { input: timeseries, result: { state: 'populated', data: grouped([['s1', 1], ['other', 21], ['s2', 2]]) } });
  expect(captions(named)).toEqual(['s1', 'other', 's2']);
  await fireEvent.focus(named.getByRole('application'));
  expect(named.getByRole('status')).toHaveTextContent(/s1: 1 ms.*other: 21 ms.*s2: 2 ms/);
  // Two rows of one series at one instant stay two points as the SQL returned them, never one sum.
  await named.rerender({ result: { state: 'populated', data: grouped([['s1', 1], ['s1', 4]]) } });
  expect(captions(named)).toEqual(['s1']);
  expect(named.getByRole('status')).not.toHaveTextContent('5 ms');
  named.unmount();

  // Distinct (series, y) groups never merge; captions that would collide name their typed group instead.
  const instant = '2026-10-20T10:00:00Z';
  const tokens: QueryResult = {
    columns: [{ name: 'at', data_type: 'Timestamp(Microsecond, None)', nullable: false }, { name: 'model', data_type: 'Utf8', nullable: true }, { name: 'tokens', data_type: 'Int64', nullable: true }, { name: 'input tokens', data_type: 'Int64', nullable: true }],
    rows: [[instant, 'model input', 1, 10], [instant, 'model', 2, 20]],
    terminal: terminal(2)
  };
  const pairs = render(Chart, { input: { ...timeseries, y: ['tokens', 'input tokens'] } as ChartInput, result: { state: 'populated', data: tokens } });
  expect(captions(pairs)).toEqual(['"model input","tokens"', 'model input input tokens', 'model tokens', '"model","input tokens"']);
  expect(pairs.container.querySelectorAll('svg.plot polyline')).toHaveLength(4);
  expect(pairs.getByRole('application').getAttribute('aria-label')).toContain('"model input","tokens", model input input tokens, model tokens, "model","input tokens"');
  await fireEvent.focus(pairs.getByRole('application'));
  expect(readings(pairs)).toEqual(['"model input","tokens": 1 ms', 'model input input tokens: 10 ms', 'model tokens: 2 ms', '"model","input tokens": 20 ms']);
  pairs.unmount();
  // Null and the text "null" stay apart.
  const nulls = (groups: [string | null, number][]): QueryResult => ({ ...tokens, rows: groups.map(([name, value]) => [instant, name, value, null]), terminal: terminal(groups.length) });
  const nullable = render(Chart, { input: { ...timeseries, y: ['tokens'] } as ChartInput, result: { state: 'populated', data: nulls([[null, 1], ['null', 2]]) } });
  expect(captions(nullable)).toEqual(['null', '"null"']);
  await fireEvent.focus(nullable.getByRole('application'));
  expect(readings(nullable)).toEqual(['null: 1 ms', '"null": 2 ms']);
  // A rerender with other groups shows only the current captions and values.
  await nullable.rerender({ result: { state: 'populated', data: nulls([[null, 5], ['x', 6]]) } });
  expect(captions(nullable)).toEqual(['null', 'x']);
  expect(readings(nullable)).toEqual(['null: 5 ms', 'x: 6 ms']);
  nullable.unmount();
  // Brushing a chart whose values are all null emits nothing and does not throw.
  const onaction = vi.fn();
  const empty = render(Chart, { input: { ...timeseries, y: ['input tokens'] } as ChartInput, result: { state: 'populated', data: nulls([['x', 1]]) }, onaction });
  const blank = empty.container.querySelector('svg.plot') as SVGSVGElement;
  blank.getBoundingClientRect = () => ({ left: 0, width: 600, top: 0, height: 220, right: 600, bottom: 220, x: 0, y: 0, toJSON: () => ({}) });
  await fireEvent.pointerDown(blank, { clientX: 100, pointerId: 1 });
  await fireEvent.pointerMove(blank, { clientX: 400, pointerId: 1 });
  await fireEvent.pointerUp(blank, { clientX: 400, pointerId: 1 });
  expect(onaction).not.toHaveBeenCalled();
  empty.unmount();

  // Signed values draw finite geometry around a zero baseline.
  const signed = (values: number[]): QueryResult => ({
    columns: [{ name: 'at', data_type: 'Timestamp(Microsecond, None)', nullable: false }, { name: 'model', data_type: 'Utf8', nullable: false }, { name: 'p95', data_type: 'Float64', nullable: false }],
    rows: values.map((value, index) => [`2026-10-20T1${index}:00:00Z`, `c${index}`, value]),
    terminal: terminal(values.length)
  });
  for (const values of [[-5, 10], [-5, -3], [-5, -5], [0, 0], [3, 8]]) {
    const line = render(Chart, { input: { ...timeseries, series: undefined } as ChartInput, result: { state: 'populated', data: signed(values) } });
    const coordinates = [...line.container.querySelectorAll('svg.plot polyline')].flatMap((each) => each.getAttribute('points')!.split(/[ ,]/).map(Number));
    coordinates.push(...[...line.container.querySelectorAll('svg.plot line.grid')].map((each) => Number(each.getAttribute('y1'))));
    expect(coordinates.every(Number.isFinite), `${values}`).toBe(true);
    line.unmount();
    const bar = render(Chart, { input: { type: 'bar', sql: 'SELECT 1', x: 'model', y: ['p95'] }, result: { state: 'populated', data: signed(values) } });
    const zero = Number(bar.container.querySelector('svg.bars line.grid')!.getAttribute('y1'));
    expect(Number.isFinite(zero), `${values}`).toBe(true);
    [...bar.container.querySelectorAll('rect.bar')].forEach((rect, index) => {
      const [y, height] = [Number(rect.getAttribute('y')), Number(rect.getAttribute('height'))];
      expect(height, `${values}`).toBeGreaterThanOrEqual(0);
      if (values[index] < 0) expect(y).toBe(zero);
      else expect(y + height).toBeCloseTo(zero);
    });
    bar.unmount();
  }

  // Bar, stat and table; the table keeps duplicate names and nulls positionally.
  const bars: QueryResult = { columns: [{ name: 'model', data_type: 'Utf8', nullable: false }, { name: 'runs', data_type: 'Int64', nullable: false }], rows: [['a', 3], ['b', 12]], terminal: terminal(2) };
  const bar = render(Chart, { input: { type: 'bar', sql: 'SELECT 1', x: 'model', y: ['runs'] }, result: { state: 'populated', data: bars } });
  expect(bar.getByRole('img', { name: 'Bar chart: a 3, b 12' })).toBeInTheDocument();
  bar.unmount();
  // Dense bars never overprint: values drop and category text thins to a stride, and every bar keeps its full title.
  const dense = render(Chart, { input: { type: 'bar', sql: 'SELECT 1', x: 'model', y: ['runs'] }, result: { state: 'populated', data: { ...bars, rows: Array.from({ length: 48 }, (_, index) => [`model-${index}`, index]), terminal: terminal(48) } } });
  const axis = dense.container.querySelectorAll('text.axis').length;
  expect(dense.container.querySelectorAll('text.value')).toHaveLength(0);
  expect(axis).toBeGreaterThan(0);
  expect(axis).toBeLessThan(48);
  expect(dense.container.querySelectorAll('rect.bar title')).toHaveLength(48);
  dense.unmount();
  const stat = render(Chart, { input: { type: 'stat', sql: 'SELECT 1', unit: 'runs' }, result: { state: 'populated', data: { columns: [{ name: 'n', data_type: 'Int64', nullable: false }], rows: [['12400']], terminal: terminal(1) } } });
  expect(stat.container.querySelector('.stat')).toHaveTextContent('12,400runs');
  stat.unmount();
  const table = render(Chart, {
    input: { type: 'table', sql: 'SELECT 1' },
    result: { state: 'populated', data: { columns: [{ name: 'v', data_type: 'Int64', nullable: true }, { name: 'v', data_type: 'Utf8', nullable: false }], rows: [[null, 'x']], terminal: terminal(1, 'degraded') } }
  });
  expect([...table.container.querySelectorAll('th')].map((cell) => cell.textContent)).toEqual(['v', 'v']);
  expect([...table.container.querySelectorAll('td')].map((cell) => cell.textContent)).toEqual(['∅', 'x']);
  expect(table.container).toHaveTextContent('Partial result');
  expect(table.getByRole('region', { name: 'Result table' })).toHaveAttribute('tabindex', '0');
  table.unmount();

  // Every non-populated state names itself; a refusal carries the server's code verbatim.
  for (const [result, word] of [
    [{ state: 'loading' }, 'Loading'],
    [{ state: 'empty', data: { ...series, rows: [] }, reason: 'The SQL returned no rows for p95 in this range.' }, 'Empty'],
    [{ state: 'denied', problem: denied }, 'Not authorized'],
    [{ state: 'error', problem: { code: 'WYRD_VALA_504_QUERY_TIMEOUT', title: 'Query timed out' } }, 'Error']
  ] as const) {
    const view = render(Chart, { input: timeseries, result });
    expect(view.container).toHaveTextContent(word);
    expect(view.container.querySelector('svg.plot')).toBeNull();
    view.unmount();
  }
  const refused = render(Chart, { input: timeseries, result: { state: 'denied', problem: denied } });
  expect(refused.container).toHaveTextContent('WYRD_AUTH_403_FORBIDDEN');
  refused.unmount();

  // A result that does not match its definition is an error, never a blank chart.
  expect(shapeChart({ ...timeseries, y: ['model'] } as ChartInput, series)).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION', detail: 'y column "model" is Utf8' } });
  expect(shapeChart(timeseries, { ...series, rows: [] }).state).toBe('empty');
  // A duplicated name binds its first column, for validation and drawing alike.
  const v = (data_type: string) => ({ name: 'v', data_type, nullable: false });
  const textFirst: QueryResult = { columns: [v('Utf8'), v('Int64')], rows: [['bad', 3]], terminal: terminal(1) };
  const numberFirst: QueryResult = { columns: [v('Int64'), v('Utf8')], rows: [[3, 'bad']], terminal: terminal(1) };
  const statOf: ChartInput = { type: 'stat', sql: 'SELECT 1', y: ['v'] };
  expect(shapeChart(statOf, textFirst)).toMatchObject({ state: 'error', problem: { detail: 'y column "v" is Utf8' } });
  expect(shapeChart(statOf, numberFirst).state).toBe('populated');
  const firstStat = render(Chart, { input: statOf, result: shapeChart(statOf, numberFirst) });
  expect(firstStat.container.querySelector('.stat')).toHaveTextContent('3');
  firstStat.unmount();
  const at = { name: 'at', data_type: 'Timestamp(Microsecond, None)', nullable: false };
  const lineOf: ChartInput = { type: 'timeseries', sql: 'SELECT 1', x: 'at', y: ['v'], series: 'model' };
  const model = (data_type: string) => ({ name: 'model', data_type, nullable: false });
  expect(shapeChart(lineOf, { columns: [at, model('Int64'), model('Utf8'), v('Float64')], rows: [], terminal: terminal(0) })).toMatchObject({ state: 'error', problem: { detail: 'series column "model" is Int64' } });
  expect(shapeChart(lineOf, { columns: [{ ...at, data_type: 'Utf8' }, at, model('Utf8'), v('Float64')], rows: [], terminal: terminal(0) })).toMatchObject({ state: 'error', problem: { detail: 'x column "at" is Utf8' } });
  expect(shapeChart({ type: 'bar', sql: 'SELECT 1', x: 'v', y: ['n'] }, { columns: [v('Int64'), v('Utf8'), { name: 'n', data_type: 'Int64', nullable: false }], rows: [[1, 'a', 2]], terminal: terminal(1) })).toMatchObject({ state: 'error', problem: { detail: 'x column "v" is Int64' } });

  // CardHeader: exact identity, lifecycle status, copy feedback, tabs, and a version chooser that reads nothing until it opens.
  const writeText = vi.fn(async () => {});
  Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
  const headerLink = (intent: ActionIntent) => `#${intent.name}:${JSON.stringify(intent.input)}`;
  const closedHeader = render(CardHeader, {
    input: { cardRef: card, tabs: [{ id: 'overview', label: 'Overview' }, { id: 'runs', label: 'Runs' }], tab: 'runs' },
    result: { state: 'populated', data: { registered: '2026-10-19T14:02:00Z', card: registered } },
    link: headerLink
  });
  expect(closedHeader.getByRole('link', { name: 'Choose another version of ranker' })).toHaveAttribute('href', '#card.versions:{}');
  expect(closedHeader.queryByRole('navigation', { name: 'Versions of ranker' })).toBeNull();
  expect(closedHeader.container.querySelector('time')).toHaveAttribute('datetime', '2026-10-19T14:02:00Z');
  expect(closedHeader.getByRole('link', { name: 'Runs' })).toHaveAttribute('aria-current', 'page');
  expect(closedHeader.getByRole('link', { name: 'Overview' })).toHaveAttribute('href', '#card.tab:{"tab":"overview"}');
  closedHeader.unmount();
  const header = render(CardHeader, {
    input: { cardRef: card, tabs: [{ id: 'overview', label: 'Overview' }, { id: 'runs', label: 'Runs' }], tab: 'runs', chooser: {} },
    result: { state: 'populated', data: { registered: '2026-10-19T14:02:00Z', card: { ...registered, status: { phase: 'active' } } as never, versions: { state: 'populated', data: { items: [summary('2.0.0'), summary('1.4.1', 'deprecated')], next: 'cursor-2' } } } },
    link: headerLink
  });
  expect(header.getByRole('heading', { level: 2 })).toHaveTextContent('ranker');
  expect(header.container).toHaveTextContent('Model / ranker@1.4.2');
  expect(header.container).toHaveTextContent('✓active');
  // The chooser keeps the server's precedence order, and the shown version stays shown off the page.
  const chooser = header.getByRole('navigation', { name: 'Versions of ranker' });
  expect([...chooser.querySelectorAll('li')].map((item) => item.textContent?.replace(/\s+/g, ' ').trim())).toEqual(['v1.4.2shown', 'v2.0.0 active', 'v1.4.1 deprecated']);
  expect(header.getByRole('link', { name: 'v2.0.0' })).toHaveAttribute('href', `#card.version:${JSON.stringify({ card_ref: { ...card, version: '2.0.0' } })}`);
  expect(header.getByRole('link', { name: 'More versions' })).toHaveAttribute('href', '#card.versions:{"cursor":"cursor-2"}');
  expect(header.getByRole('link', { name: 'Close the versions of ranker' })).toHaveAttribute('href', '#card.tab:{"tab":"runs"}');
  expect(header.container).toHaveTextContent(/registered \S/);
  await fireEvent.click(header.getByRole('button', { name: 'Copy uid' }));
  expect(writeText).toHaveBeenCalledWith('card_01HX');
  expect(await header.findByText('Copied')).toBeInTheDocument();
  // Copy ref writes the canonical reference, so two kinds sharing name@version stay distinct.
  await fireEvent.click(header.getByRole('button', { name: 'Copy ref' }));
  expect(writeText).toHaveBeenLastCalledWith('Model/ranker@1.4.2');
  writeText.mockRejectedValueOnce(new Error('denied'));
  await fireEvent.click(header.getByRole('button', { name: 'Copy ref' }));
  expect(await header.findByText('Copy failed')).toBeInTheDocument();
  header.unmount();
  // A Data Card runs no workload, so its header offers no Open in Observe.
  const dataHeader = render(CardHeader, { input: { cardRef: { ...card, kind: 'Data' } }, result: { state: 'populated', data: { registered: '2026-10-19T14:02:00Z', card: { ...registered, kind: 'Data' } as never } }, onaction: vi.fn() });
  expect(dataHeader.queryByRole('button', { name: /Open in Observe/ })).toBeNull();
  await fireEvent.click(dataHeader.getByRole('button', { name: 'Copy ref' }));
  expect(writeText).toHaveBeenLastCalledWith('Data/ranker@1.4.2');
  dataHeader.unmount();
  expect(fmtCardRef({ ...card, uid: 'card_01HX' })).toBe('Model/ranker@1.4.2#card_01HX');
  expect(fmtCardRef({ ...card, uid: null })).toBe('Model/ranker@1.4.2');
  expect(fmtCardRef(card)).toBe('Model/ranker@1.4.2');
  const noVersions = render(CardHeader, { input: { cardRef: card, chooser: {} }, result: { state: 'populated', data: { registered: '2026-10-19T14:02:00Z', card: registered, versions: { state: 'denied', problem: denied } } } });
  expect(noVersions.container).toHaveTextContent('versions unavailable: Forbidden (WYRD_AUTH_403_FORBIDDEN)');
  expect(noVersions.getByRole('heading', { level: 2 })).toHaveTextContent('ranker');
  noVersions.unmount();
  for (const result of [{ state: 'loading' }, { state: 'denied', problem: denied }, { state: 'error', problem: { code: 'WYRD_SPEC_404_NOT_FOUND', title: 'Not found' } }] as const) {
    const view = render(CardHeader, { input: { cardRef: card }, result });
    expect(view.container.querySelector('.state')).toHaveAttribute('data-state', result.state);
    view.unmount();
  }

  // Primitives.
  const primitives = render(EmptyState, { state: 'error', problem: { code: 'WYRD_X_500_Y', title: 'Broke' } });
  expect(primitives.getByRole('note')).toHaveTextContent('✕ Error Broke WYRD_X_500_Y');
  primitives.unmount();
  const loading = render(EmptyState, { state: 'loading', title: 'Running' });
  expect(loading.getByRole('status')).toHaveAttribute('aria-busy', 'true');
  loading.unmount();
  for (const kind of ['Model', 'Data'] as const) {
    const chip = render(CardRefChip, { cardRef: { ...card, kind }, href: '/cards/x' });
    expect(chip.getByRole('link')).toHaveTextContent(`${kind}/ranker@1.4.2`);
    expect(chip.getByRole('link')).toHaveAttribute('title', `${kind}/ranker@1.4.2`);
    chip.unmount();
  }
  for (const [verdict, text] of [['passed', '✓passed'], ['failed', '✕failed'], ['inconclusive', '?inconclusive']] as const) {
    const pill = render(StatusMark, { value: verdict, badge: true });
    expect(pill.container).toHaveTextContent(text);
    pill.unmount();
  }
  const neutral = render(StatusPill, { label: 'Model' });
  expect(neutral.container.textContent?.trim()).toBe('Model');
  neutral.unmount();
  const spark = render(Sparkline, { points: [1, 3, 2], label: 'Runs this week' });
  expect(spark.getByRole('img', { name: 'Runs this week' }).querySelector('polyline')).not.toBeNull();
  spark.unmount();
  const duration = render(DurationBar, { ms: 4210, max: 8420, label: 'llm.call' });
  expect(duration.container).toHaveTextContent('llm.call 4.21s');
  expect(duration.container.querySelector('.bar')).toHaveStyle({ width: '50%' });
  duration.unmount();
  // A null value is a gap that breaks the line; the legend names each series with its latest value.
  const line = render(LineChart, {
    label: 'Managed memory in use',
    x: [0, 60_000, 120_000, 180_000],
    series: [
      { label: 'wyrd-a', values: [1, null, 3, 4] },
      { label: 'wyrd-b', values: [2, 2, null, null] }
    ],
    xFormat: (ms: number) => `${ms / 60_000}m`,
    yFormat: (v: number) => `${v} GiB`,
    unit: 'GiB',
    threshold: { value: 8, label: 'Plan, 8 GiB' }
  });
  expect(line.getByRole('img', { name: 'Managed memory in use, GiB. wyrd-a: latest 4 GiB; wyrd-b: latest 2 GiB' })).toBeInTheDocument();
  const [first] = line.container.querySelectorAll('svg[role="img"] > path[fill="none"]');
  expect(first.getAttribute('d')?.match(/M/g)).toHaveLength(2);
  expect([...line.container.querySelectorAll('.legend li')].map((item) => item.textContent?.trim())).toEqual(['wyrd-a4 GiB', 'wyrd-b2 GiB', 'Plan, 8 GiB']);
  line.unmount();
  // jsdom has no modal dialog; give it the platform method the browser provides.
  HTMLDialogElement.prototype.showModal ??= function (this: HTMLDialogElement) {
    this.open = true;
  };
  const onclose = vi.fn();
  const drawer = render(Drawer, { open: true, title: 'Span', onclose, children: createRawSnippet(() => ({ render: () => '<p>detail</p>' })) });
  expect(drawer.getByRole('dialog', { name: 'Span' })).toHaveTextContent('detail');
  await fireEvent.click(drawer.getByRole('button', { name: 'Close Span' }));
  expect(onclose).toHaveBeenCalledOnce();
  drawer.unmount();

  // A view document mounts in a plain DOM host; one invalid panel fails alone.
  const { executor } = recording(() => ({ ok: true, value: series }));
  const host = document.createElement('div');
  document.body.append(host);
  const mounted = mountView(host, {
    mode: 'light',
    executor,
    doc: {
      version: 'wyrd.view/v1',
      catalogId: 'wyrd.ui/v1',
      title: 'Ranker',
      range: RANGE,
      panels: [
        { id: 'broken', component: 'Chart', input: { type: 'timeseries', x: 'at', y: ['p95'] } },
        { id: 'latency', component: 'Chart', input: timeseries }
      ]
    }
  });
  await waitFor(() => expect(host.querySelector('[data-panel="latency"] .legend')).not.toBeNull());
  expect(host.querySelector('.wyrd-view')).toHaveAttribute('data-mode', 'light');
  expect(host.querySelector('[data-panel="broken"]')).toHaveTextContent('Chart input.sql');
  mounted.destroy();
  expect(host.childElementCount).toBe(0);
  host.remove();
  expect(validateView({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: { last: '6x' }, panels: [] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  // A span too long to resolve to a dated range is refused at validation, before any read.
  expect(validateView({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: { last: '100000d' }, panels: [] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validateView({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: { last: '99999d' }, panels: [{ id: 'a', component: 'Chart', input: timeseries }] })).not.toHaveProperty('code');
  // A document from another format version or catalog is refused, never half-rendered.
  const panels = [{ id: 'a', component: 'Chart', input: timeseries }];
  expect(validateView({ version: 'wyrd.view/v2', catalogId: 'wyrd.ui/v1', range: RANGE, panels })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validateView({ version: 'wyrd.view/v1', range: RANGE, panels })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('CardHeader', { cardRef: { ...card, space: 'search' } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION', detail: expect.stringContaining('space') });
  expect(validateView({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels })).not.toHaveProperty('code');
});

test('TASK-003: Dependent loads and safe actions', async () => {
  // A denied Card read issues no dependent version listing.
  const refusedCard = recording(() => ({ ok: false, problem: denied }));
  expect((await loadCardHeader({ cardRef: card }, { executor: refusedCard.executor })).result.state).toBe('denied');
  expect(refusedCard.calls.map((call) => call.request.op)).toEqual(['cards.get_by_ref']);

  // A closed chooser reads only the Card; an open one reads one page of the family, highest precedence first.
  const paged = recording((request) => (request.op === 'cards.get_by_ref' ? { ok: true, value: exact(registered) } : { ok: true, value: { items: [summary('2.0.0')], next_cursor: 'cursor-2' } as never }));
  const closed = await loadCardHeader({ cardRef: card }, { executor: paged.executor });
  expect(paged.calls.map((call) => call.request.op)).toEqual(['cards.get_by_ref']);
  expect(closed.result).toMatchObject({ state: 'populated', data: { card: registered } });
  expect((closed.result as { data: object }).data).not.toHaveProperty('versions');
  const opened = await loadCardHeader({ cardRef: card, chooser: { cursor: 'cursor-1' } }, { executor: paged.executor });
  expect(paged.calls.slice(1).map((call) => call.request)).toMatchObject([
    { op: 'cards.get_by_ref' },
    { op: 'cards.list', kind: 'Model', name: 'ranker', include_prerelease: true, order: 'version_desc', limit: 50, cursor: 'cursor-1' }
  ]);
  expect(opened.result).toMatchObject({ state: 'populated', data: { versions: { state: 'populated', data: { items: [{ version: '2.0.0' }], next: 'cursor-2' } } } });
  const unlisted = await loadCardHeader({ cardRef: card, chooser: {} }, { executor: recording((request) => (request.op === 'cards.list' ? { ok: false, problem: denied } : { ok: true, value: exact(registered) })).executor });
  expect(unlisted.result).toMatchObject({ state: 'populated', data: { versions: { state: 'denied' } } });

  // Authored SQL is never rewritten; only referenced range binds are sent.
  expect(chartParams('SELECT 1', undefined)).toEqual([]);
  expect(chartParams('SELECT $1', undefined)).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(chartParams('WHERE at >= $1 AND at < $2 GROUP BY date_bin($3::interval, at)', RANGE)).toEqual([RANGE.from, RANGE.to, '5 minutes']);
  const chart = recording(() => ({ ok: true, value: series }));
  const loaded = await loadChart(timeseries, { executor: chart.executor, range: RANGE });
  expect(chart.calls[0].request).toEqual({ op: 'bifrost.query', sql: timeseries.sql, params: [RANGE.from, RANGE.to] });
  expect(loaded.executed).toEqual({ sql: timeseries.sql, params: [RANGE.from, RANGE.to] });

  // A relative range resolves once per view load; every panel binds the same bounds.
  const pending: ((result: WireResult) => void)[] = [];
  const held = recording(() => new Promise<WireResult>((resolve) => pending.push(resolve)));
  const doc = { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: { last: '6h' }, panels: [{ id: 'a', component: 'Chart', input: timeseries }, { id: 'b', component: 'Chart', input: { ...timeseries, title: 'B' } }] };
  const onaction = vi.fn();
  const view = render(WyrdView, { doc, executor: held.executor, onaction });
  await waitFor(() => expect(held.calls).toHaveLength(2));
  const params = (index: number) => (held.calls[index].request as Extract<WireRequest, { op: 'bifrost.query' }>).params as string[];
  const [first, second] = [params(0), params(1)];
  expect(first).toEqual(second);
  expect(Date.parse(first[1]) - Date.parse(first[0])).toBe(6 * 3_600_000);

  // A replaced document aborts in-flight loads and a late result is never accepted.
  await view.rerender({ doc: { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'a', component: 'Chart', input: { ...timeseries, title: 'Replaced' } }] }, executor: held.executor, onaction });
  await waitFor(() => expect(held.calls).toHaveLength(3));
  expect(held.calls[0].signal?.aborted).toBe(true);
  expect(held.calls[1].signal?.aborted).toBe(true);
  expect(view.container.querySelector('[data-panel="b"]')).toBeNull();
  pending[0]({ ok: true, value: series });
  await tick();
  expect(view.container.querySelector('[data-panel="a"]')).toHaveTextContent('Running query');
  pending[2]({ ok: true, value: series });
  await waitFor(() => expect(view.container.querySelector('[data-panel="a"] .legend')).not.toBeNull());

  // A brushed range is validated, reloads every panel under the new bounds, and can be reset.
  const plot = view.container.querySelector('[data-panel="a"] svg.plot') as SVGSVGElement;
  plot.getBoundingClientRect = () => ({ left: 0, width: 600, top: 0, height: 220, right: 600, bottom: 220, x: 0, y: 0, toJSON: () => ({}) });
  await fireEvent.pointerDown(plot, { clientX: 100, pointerId: 1 });
  await fireEvent.pointerMove(plot, { clientX: 400, pointerId: 1 });
  await fireEvent.pointerUp(plot, { clientX: 400, pointerId: 1 });
  await waitFor(() => expect(held.calls).toHaveLength(4));
  const [from, to] = params(3);
  expect(Date.parse(from)).toBeGreaterThan(Date.parse(RANGE.from));
  expect(Date.parse(to)).toBeLessThan(Date.parse(RANGE.to));
  expect(onaction).not.toHaveBeenCalled();
  expect(view.getByRole('button', { name: 'Reset range' })).toBeInTheDocument();
  pending[3]({ ok: true, value: series });
  await waitFor(() => expect(view.container.querySelector('[data-panel="a"] .legend')).not.toBeNull());

  // An explicit panel range wins over the view's, before and after a brush and its reset.
  const OWN = { from: '2026-10-19T00:00:00Z', to: '2026-10-19T06:00:00Z' };
  const mixed = recording(() => ({ ok: true, value: series }));
  const mixedDoc = { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'own', component: 'Chart', input: { ...timeseries, range: OWN } }, { id: 'shared', component: 'Chart', input: timeseries }] };
  const both = render(WyrdView, { doc: mixedDoc, executor: mixed.executor });
  const binds = () => mixed.calls.slice(-2).map((call) => (call.request as Extract<WireRequest, { op: 'bifrost.query' }>).params);
  await waitFor(() => expect(mixed.calls).toHaveLength(2));
  expect(binds()).toEqual([[OWN.from, OWN.to], [RANGE.from, RANGE.to]]);
  await waitFor(() => expect(both.container.querySelector('[data-panel="shared"] svg.plot')).not.toBeNull());
  const sharedPlot = both.container.querySelector('[data-panel="shared"] svg.plot') as SVGSVGElement;
  sharedPlot.getBoundingClientRect = plot.getBoundingClientRect;
  await fireEvent.pointerDown(sharedPlot, { clientX: 100, pointerId: 1 });
  await fireEvent.pointerMove(sharedPlot, { clientX: 400, pointerId: 1 });
  await fireEvent.pointerUp(sharedPlot, { clientX: 400, pointerId: 1 });
  await waitFor(() => expect(mixed.calls).toHaveLength(4));
  const [brushedOwn, brushedShared] = binds();
  expect(brushedOwn).toEqual([OWN.from, OWN.to]);
  expect(brushedShared).not.toEqual([RANGE.from, RANGE.to]);
  await fireEvent.click(both.container.querySelector('.range button')!);
  await waitFor(() => expect(mixed.calls).toHaveLength(6));
  expect(binds()).toEqual([[OWN.from, OWN.to], [RANGE.from, RANGE.to]]);
  both.unmount();
  // A relative panel range resolves against the clock, not the view's bounds.
  vi.useFakeTimers({ now: Date.parse('2026-10-20T12:00:00Z'), toFake: ['Date'] });
  try {
    const relative = recording(() => ({ ok: true, value: series }));
    const own = await loadChart({ ...timeseries, range: { last: '1h' } }, { executor: relative.executor, range: RANGE });
    expect(own.executed?.params).toEqual(['2026-10-20T11:00:00.000Z', '2026-10-20T12:00:00.000Z']);
  } finally {
    vi.useRealTimers();
  }

  // Host intents: pending blocks a duplicate, and a refusal stays visible.
  let answer: (state: { state: 'denied'; problem: typeof denied }) => void = () => {};
  onaction.mockImplementation(() => new Promise((resolve) => (answer = resolve)));
  const open = view.getByRole('button', { name: 'Open in Query' });
  await fireEvent.click(open);
  await fireEvent.click(open);
  expect(onaction).toHaveBeenCalledOnce();
  expect(onaction).toHaveBeenCalledWith({ name: 'chart.open_in_query', input: { sql: timeseries.sql, params: [from, to] } }, 'a');
  expect(view.getByRole('button', { name: 'Open in Query…' })).toBeDisabled();
  answer({ state: 'denied', problem: denied });
  expect(await view.findByRole('alert')).toHaveTextContent('Forbidden (WYRD_AUTH_403_FORBIDDEN)');
  view.unmount();

  // CardHeader version and tab controls show their host-reported state and never send during pending.
  const tabs = [{ id: 'overview', label: 'Overview' }, { id: 'runs', label: 'Runs' }];
  const listed = { state: 'populated', data: { card: registered, registered: '2026-10-19T14:02:00Z', versions: { state: 'populated', data: { items: [summary('1.4.2'), summary('1.4.1')] } } } } as const;
  const headerAction = vi.fn();
  // The host's reference carries this version's uid; a different version never inherits it.
  const pinned = { ...card, uid: 'card_01HX' };
  const controls = render(CardHeader, { input: { cardRef: pinned, tabs, chooser: {} }, result: listed, onaction: headerAction, actions: { 'card.version': { state: 'pending' }, 'card.tab': { state: 'pending' } } });
  expect(controls.getByRole('button', { name: 'v1.4.1' })).toBeDisabled();
  expect(controls.getByRole('button', { name: 'Runs' })).toBeDisabled();
  for (const [state, text] of [
    [{ state: 'denied', problem: denied }, 'Forbidden (WYRD_AUTH_403_FORBIDDEN)'],
    [{ state: 'error', problem: { code: 'WYRD_SPEC_500_INTERNAL', title: 'Internal error' } }, 'Internal error (WYRD_SPEC_500_INTERNAL)'],
    [{ state: 'unavailable', reason: 'No navigation here' }, 'No navigation here'],
    [{ state: 'success', message: 'Opened 1.4.1' }, 'Opened 1.4.1']
  ] as const) {
    await controls.rerender({ input: { cardRef: pinned, tabs, chooser: {} }, result: listed, onaction: headerAction, actions: { 'card.version': state, 'card.tab': state } });
    expect(controls.getAllByText(text)).toHaveLength(2);
    expect((controls.getByRole('button', { name: 'v1.4.1' }) as HTMLButtonElement).disabled).toBe(state.state === 'unavailable');
  }
  await fireEvent.click(controls.getByRole('button', { name: 'v1.4.1' }));
  expect(headerAction).toHaveBeenCalledExactlyOnceWith({ name: 'card.version', input: { card_ref: { ...card, version: '1.4.1' } } });
  expect(headerAction.mock.calls[0][0].input.card_ref).not.toHaveProperty('uid');
  await fireEvent.click(controls.getByRole('button', { name: 'Runs' }));
  expect(headerAction).toHaveBeenLastCalledWith({ name: 'card.tab', input: { tab: 'runs' } });
  expect(controls.getByRole('button', { name: 'Overview' })).toHaveAttribute('aria-current', 'page');
  controls.unmount();
  // Through a view, opening the chooser reaches the host once and its refusal shows.
  let refuse: (state: { state: 'denied'; problem: typeof denied }) => void = () => {};
  const viewAction = vi.fn(() => new Promise<{ state: 'denied'; problem: typeof denied }>((resolve) => (refuse = resolve)));
  const headed = render(WyrdView, { doc: { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'h', component: 'CardHeader', input: { cardRef: card } }] }, executor: fixtureExecutor, onaction: viewAction });
  const chooserButton = await headed.findByRole('button', { name: 'Choose another version of ranker' });
  await fireEvent.click(chooserButton);
  await fireEvent.click(chooserButton);
  expect(viewAction).toHaveBeenCalledExactlyOnceWith({ name: 'card.versions', input: {} }, 'h');
  refuse({ state: 'denied', problem: denied });
  expect(await headed.findByText('Forbidden (WYRD_AUTH_403_FORBIDDEN)')).toBeInTheDocument();
  headed.unmount();

  // Hosts validate intents against the catalog's action schemas.
  expect(validateIntent('Chart', { name: 'chart.range', input: { from: RANGE.to, to: RANGE.from } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION', detail: 'Chart chart.range input.to: from must precede to' });
  expect(validateIntent('Chart', { name: 'card.tab', input: { tab: 'x' } })).toMatchObject({ detail: 'Chart does not emit card.tab' });
  expect(validateIntent('CardHeader', { name: 'card.tab', input: { tab: 'runs' } })).toEqual({ name: 'card.tab', input: { tab: 'runs' } });

  // The MCP executor maps reads onto existing tools and keeps both refusal shapes.
  const callServerTool = vi.fn(async ({ name }: { name: string }, _options?: { signal?: AbortSignal }) => {
    if (name === 'cards.get') return { content: [], structuredContent: { card: registered, created_at: '', updated_at: '' } };
    if (name === 'bifrost.query') return { content: [], isError: true, structuredContent: { code: 'WYRD_VALA_413_QUERY_RESULT_TOO_LARGE', title: 'Query result too large', status: 413 } };
    throw Object.assign(new Error('denied'), { data: denied });
  });
  const abort = new AbortController();
  const results = await mcpExecutor({ callServerTool } as never).run(
    [{ op: 'cards.get_by_ref', card_ref: card }, { op: 'bifrost.query', sql: 'SELECT $1', params: [1] }, { op: 'bifrost.list_tables' }],
    abort.signal
  );
  expect(results).toEqual([
    { ok: true, value: { card: registered, created_at: '', updated_at: '' } },
    { ok: false, problem: { code: 'WYRD_VALA_413_QUERY_RESULT_TOO_LARGE', title: 'Query result too large', status: 413, detail: undefined } },
    { ok: false, problem: { ...denied, detail: undefined } }
  ]);
  expect(callServerTool.mock.calls.map(([params]) => params)).toEqual([
    { name: 'cards.get', arguments: { card_ref: card } },
    { name: 'bifrost.query', arguments: { sql: 'SELECT $1', params: [1] } },
    { name: 'bifrost.list_tables', arguments: {} }
  ]);
  expect(callServerTool.mock.calls[0][1]).toEqual({ signal: abort.signal });
});

test('Node query acquisition cancellation', async () => {
  const query = [{ op: 'bifrost.query', sql: 'SELECT 1' }] as const;
  const close = vi.fn(async () => ({ done: true as const, value: undefined }));
  let collected: (result: QueryResult) => void = () => {};
  const collect = vi.fn(() => new Promise<QueryResult>((resolve) => (collected = resolve)));
  let started: ((stream: unknown) => void) | undefined;
  const begin = vi.fn(() => new Promise((resolve) => (started = resolve)));
  const connect = vi.spyOn(Bifrost, 'connect').mockResolvedValue({ stream: begin } as never);
  try {
    // Cancelled while the stream starts: it is closed once, never read, and the read never succeeds.
    const starting = new AbortController();
    const run = nodeExecutor({} as WyrdClient).run(query, starting.signal);
    await vi.waitFor(() => expect(started).toBeDefined());
    starting.abort();
    started!({ return: close, collect });
    await expect(run).rejects.toThrow();
    expect(close).toHaveBeenCalledOnce();
    expect(collect).not.toHaveBeenCalled();

    // Cancelled while collecting: closed once, and rows arriving after cancellation are not a success.
    started = undefined;
    const collecting = new AbortController();
    const running = nodeExecutor({} as WyrdClient).run(query, collecting.signal);
    await vi.waitFor(() => expect(started).toBeDefined());
    started!({ return: close, collect });
    await vi.waitFor(() => expect(collect).toHaveBeenCalledOnce());
    collecting.abort();
    collected(series);
    await expect(running).rejects.toThrow();
    expect(close).toHaveBeenCalledTimes(2);

    // Already cancelled: no stream starts.
    begin.mockClear();
    await expect(nodeExecutor({} as WyrdClient).run(query, AbortSignal.abort())).rejects.toThrow();
    expect(begin).not.toHaveBeenCalled();
  } finally {
    connect.mockRestore();
  }
});

test('Node executor reconnects after a failed connect', async () => {
  const query = [{ op: 'bifrost.list_tables' }] as const;
  const connect = vi
    .spyOn(Bifrost, 'connect')
    .mockRejectedValueOnce(new WyrdError('WYRD_UPSTREAM_503' as never, 503, 'Unavailable', 'down'))
    .mockResolvedValue({ listTables: async () => [] } as never);
  try {
    const executor = nodeExecutor({} as WyrdClient);
    expect((await executor.run(query))[0]).toMatchObject({ ok: false });
    expect((await executor.run(query))[0]).toEqual({ ok: true, value: { tables: [] } });
    await executor.run(query);
    expect(connect).toHaveBeenCalledTimes(2);
  } finally {
    connect.mockRestore();
  }
});

test('execution reads run as the existing SDK, HTTP and MCP operations', async () => {
  const producer = { step_id: 'draft', attempt: 2, item_index: 1, iteration_index: null };
  const requests = [
    { op: 'cards.get_by_uid', kind: 'Verifier', card_uid: 'card_1' },
    { op: 'verification.get_execution_details', execution_id: 'exec_1' },
    { op: 'verification.list_invocations', execution_id: 'exec_1', cursor: 'next', limit: 50 },
    { op: 'verification.list_publications', execution_id: 'exec_1' },
    { op: 'verification.get_publication', execution_id: 'exec_1', name: 'tree', ...producer }
  ] as const satisfies readonly WireRequest[];

  // Node: the SDK's execution handle for execution reads; the Card UID read is the existing HTTP operation through the host's authenticated GET.
  const handle = {
    details: vi.fn(async () => 'details'),
    invocations: vi.fn(async () => 'invocations'),
    publications: vi.fn(async () => 'publications'),
    publication: vi.fn(async () => 'publication')
  };
  const connect = vi.spyOn(verify.Execution, 'connect').mockResolvedValue(handle as never);
  const get = vi.fn(async (path: string) => (path.endsWith('card_1') ? Response.json({ card: registered }) : Response.json(notFound, { status: 404 })));
  try {
    const client = {} as WyrdClient;
    expect(await nodeExecutor(client, get).run(requests)).toEqual([
      { ok: true, value: registered },
      { ok: true, value: 'details' },
      { ok: true, value: 'invocations' },
      { ok: true, value: 'publications' },
      { ok: true, value: 'publication' }
    ]);
    expect(get).toHaveBeenCalledWith('/cards/by-uid/Verifier/card_1');
    expect(connect).toHaveBeenCalledWith('exec_1', { client });
    expect(handle.invocations).toHaveBeenCalledWith({ cursor: 'next', limit: 50 });
    expect(handle.publications).toHaveBeenCalledWith({ cursor: undefined, limit: undefined });
    expect(handle.publication).toHaveBeenCalledWith('draft', 'tree', { attempt: 2, item_index: 1, iteration_index: null, path: undefined });
    // A refused UID read keeps the server's problem; a UID is never interpolated as a path.
    expect((await nodeExecutor(client, get).run([{ op: 'cards.get_by_uid', kind: 'Verifier', card_uid: '../x y' }]))[0]).toEqual({ ok: false, problem: { code: notFound.code, title: notFound.title, status: 404, detail: undefined } });
    expect(get).toHaveBeenLastCalledWith('/cards/by-uid/Verifier/..%2Fx%20y');
    // Without a host GET the client's own authenticated fetch reads the same route.
    const httpAuth = vi.fn(async () => Response.json({ card: registered }));
    expect((await nodeExecutor({ serverUrl: 'http://wyrd.test', httpAuth } as never).run([requests[0]]))[0]).toEqual({ ok: true, value: registered });
    expect(httpAuth).toHaveBeenCalledWith('http://wyrd.test/v1/cards/by-uid/Verifier/card_1');
    // The exact read is the existing by-ref route and keeps the server's registration time; a UID the answer does not carry is refused.
    const answer = { card: registered, created_at: '2026-10-19T14:02:00Z', updated_at: '2026-10-19T14:02:00Z' };
    const byRef = vi.fn(async () => Response.json(answer));
    const exactRef = { kind: 'Model', name: 'a b', version: '1.0.0' } as const;
    expect((await nodeExecutor(client, byRef).run([{ op: 'cards.get_by_ref', card_ref: exactRef }]))[0]).toEqual({ ok: true, value: answer });
    expect(byRef).toHaveBeenCalledWith('/cards/by-ref?kind=Model&name=a+b&version=1.0.0');
    expect((await nodeExecutor(client, byRef).run([{ op: 'cards.get_by_ref', card_ref: { ...exactRef, uid: 'another' } }]))[0]).toMatchObject({ ok: false, problem: { code: 'WYRD_SPEC_404_NOT_FOUND' } });
  } finally {
    connect.mockRestore();
  }

  // MCP: each read is the existing tool of the same meaning; cards.get takes kind and UID.
  const app = { callServerTool: vi.fn(async ({ name }: { name: string }) => ({ content: [], structuredContent: name === 'cards.get' ? { card: registered } : { tool: name } })) };
  expect(await mcpExecutor(app as never).run(requests)).toEqual([
    { ok: true, value: registered },
    { ok: true, value: { tool: 'verification.get_execution_details' } },
    { ok: true, value: { tool: 'verification.list_invocations' } },
    { ok: true, value: { tool: 'verification.list_publications' } },
    { ok: true, value: { tool: 'verification.get_publication' } }
  ]);
  expect(app.callServerTool.mock.calls.map(([call]) => call)).toEqual([
    { name: 'cards.get', arguments: { kind: 'Verifier', card_uid: 'card_1' } },
    { name: 'verification.get_execution_details', arguments: { execution_id: 'exec_1' } },
    { name: 'verification.list_invocations', arguments: { execution_id: 'exec_1', cursor: 'next', limit: 50 } },
    { name: 'verification.list_publications', arguments: { execution_id: 'exec_1' } },
    { name: 'verification.get_publication', arguments: { execution_id: 'exec_1', name: 'tree', ...producer } }
  ]);
});

test('the GitHub connection read runs as the existing SDK and MCP operations', async () => {
  const requests = [{ op: 'github.get_connection' }] as const satisfies readonly WireRequest[];
  const connect = vi.spyOn(GithubConnection, 'connect').mockResolvedValue({ get: async () => connection } as never);
  try {
    const client = {} as WyrdClient;
    expect(await nodeExecutor(client).run(requests)).toEqual([{ ok: true, value: connection }]);
    expect(connect).toHaveBeenCalledWith({ client });
  } finally {
    connect.mockRestore();
  }
  const app = { callServerTool: vi.fn(async (_call: unknown) => ({ content: [], structuredContent: connection })) };
  expect(await mcpExecutor(app as never).run(requests)).toEqual([{ ok: true, value: connection }]);
  expect(app.callServerTool.mock.calls[0][0]).toEqual({ name: 'github_connection.get', arguments: {} });
});

test('Canonical UI problem projections', async () => {
  // Local failures carry a catalog problem, with the safe context in `detail`.
  const { validation, internal, upstream } = examples;
  expect(chartParams('SELECT $1', undefined)).toEqual({ ...validation, detail: 'The SQL binds $1..$3 but no range was supplied.' });
  expect(shapeChart({ ...timeseries, y: ['model'] } as ChartInput, series)).toEqual({ state: 'error', problem: { ...validation, detail: 'y column "model" is Utf8' } });
  expect(validateIntent('Chart', { name: 'card.tab', input: {} })).toEqual({ ...validation, detail: 'Chart does not emit card.tab' });
  expect(validateView({})).toMatchObject({ ...validation, detail: expect.stringContaining('View input.version') });
  const [mcpFailure] = await mcpExecutor({ callServerTool: async () => ({ content: [], isError: true }) } as never).run([{ op: 'bifrost.list_tables' }]);
  expect(mcpFailure).toEqual({ ok: false, problem: { ...upstream, detail: 'bifrost.list_tables returned an error' } });
  const remote = remoteLoader('/load', async () => new Response('{}', { status: 502 }));
  expect(await remote('Chart', timeseries, { range: RANGE, signal: new AbortController().signal })).toEqual({ ...upstream, detail: 'The panel endpoint answered 502' });
  // An upstream refusal keeps its own identity and its denied state.
  const refused = await loadChart(timeseries, { executor: recording(() => ({ ok: false, problem: denied })).executor, range: RANGE });
  expect(refused.result).toEqual({ state: 'denied', problem: denied });

  // A host that cannot load, a rejected load and a failed action render catalog problems.
  const doc = { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'a', component: 'Chart', input: timeseries }] };
  const unloaded = render(WyrdView, { doc });
  expect(await unloaded.findByText(internal.code)).toBeInTheDocument();
  unloaded.unmount();
  const rejected = render(WyrdView, { doc, load: () => Promise.reject(new Error('offline')) });
  expect(await rejected.findByText(internal.code)).toBeInTheDocument();
  rejected.unmount();
  const failing = render(WyrdView, { doc, executor: recording(() => ({ ok: true, value: series })).executor, onaction: () => Promise.reject(new Error('boom')) });
  await fireEvent.click(await failing.findByRole('button', { name: 'Open in Query' }));
  expect(await failing.findByRole('alert')).toHaveTextContent(`${internal.title} (${internal.code})`);
  failing.unmount();

  // Both panel endpoints answer a malformed request with the full canonical problem.
  for (const POST of [bffLoad, exampleLoad]) {
    const response = await POST({ locals: { browserSession: { client: () => ({}) } }, request: new Request('http://ui/load', { method: 'POST', body: '{"component":1}' }) } as never);
    expect(response.status).toBe(400);
    expect(response.headers.get('content-type')).toBe('application/problem+json');
    expect(await response.json()).toEqual({ ...validation, detail: expect.stringMatching(/^Panel input/) });
  }

  // Browser exports load no native SDK at runtime.
  const browser = import.meta.glob('/packages/ui/src/lib/{index,contract,loaders,observe,view,plot,format,schemas,layout,mcp}.ts', { query: '?raw', import: 'default', eager: true }) as Record<string, string>;
  expect(Object.keys(browser)).toHaveLength(10);
  for (const [path, source] of Object.entries(browser)) expect(source, path).not.toMatch(/^(import|export) (?!type )[^;]*from 'wyrd-ai'/m);
});

/** A view document over Chart panels with the given layouts; `undefined` leaves a panel unplaced. */
function laidOut(layouts: Record<string, { x: number; y: number; w: number; h: number } | undefined>) {
  return {
    version: 'wyrd.view/v1',
    catalogId: 'wyrd.ui/v1',
    range: RANGE,
    panels: Object.entries(layouts).map(([id, layout]) => ({ id, component: 'Chart', input: { ...timeseries, title: id }, ...(layout && { layout }) }))
  };
}

/** The rendered panel element for `id`. */
const panel = (container: Element, id: string) => container.querySelector<HTMLElement>(`[data-panel="${id}"]`)!;

test('TASK-027: Layout document contract', () => {
  expect(validateView(laidOut({ a: { x: 0, y: 0, w: 8, h: 6 }, b: undefined }))).not.toHaveProperty('code');
  for (const layout of [{ x: 12, y: 0, w: 1, h: 1 }, { x: 0, y: 0, w: 0, h: 1 }, { x: 8, y: 0, w: 5, h: 1 }, { x: 0, y: -1, w: 1, h: 1 }, { x: 0, y: 0, w: 1, h: 49 }, { x: 0, y: 0, w: 1, h: 1.5 }, { x: 0, y: 0, w: 4 }])
    expect(validateView(laidOut({ a: layout as never })), JSON.stringify(layout)).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION', detail: expect.stringContaining('layout') });
  const sized = laidOut({ a: undefined });
  expect(validateView({ ...sized, panels: [{ ...sized.panels[0], width: 'full' }] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION', detail: expect.stringContaining('width') });
  // The published view schema carries layout; no component entry gains a size input.
  expect(Object.keys(catalog.view.properties.panels.items.properties)).toContain('layout');
  expect(JSON.stringify(catalog.components)).not.toMatch(/"(layout|width|height)"/);
});

test('TASK-027: Grid placement', async () => {
  const chart = recording(() => ({ ok: true, value: series }));
  // `d` collides with `a`, and `c` is unplaced, so `d` moves below both; the document is untouched.
  const doc = laidOut({ a: { x: 0, y: 0, w: 8, h: 6 }, b: { x: 8, y: 0, w: 4, h: 6 }, c: undefined, d: { x: 0, y: 0, w: 6, h: 4 } });
  const written = structuredClone(doc);
  const view = render(WyrdView, { doc, executor: chart.executor });
  const place = (id: string) => [panel(view.container, id).style.gridColumn, panel(view.container, id).style.gridRow];
  expect(place('a')).toEqual(['1 / span 8', '1 / span 6']);
  expect(place('b')).toEqual(['9 / span 4', '1 / span 6']);
  expect(place('c')).toEqual(['1 / span 12', '7 / span 1']);
  expect(place('d')).toEqual(['1 / span 6', '8 / span 4']);
  // Placed panels hold their rows; an unplaced panel takes its content height.
  expect(panel(view.container, 'a').style.height).not.toBe('');
  expect(panel(view.container, 'c').style.height).toBe('');
  expect(doc).toEqual(written);
  view.unmount();

  // Without layout, panels flow full width in document order, as before.
  const plain = render(WyrdView, { doc: laidOut({ a: undefined, b: undefined }), executor: chart.executor });
  expect([panel(plain.container, 'a').style.gridRow, panel(plain.container, 'b').style.gridRow]).toEqual(['1 / span 1', '2 / span 1']);
  expect(panel(plain.container, 'b').style.gridColumn).toBe('1 / span 12');
  plain.unmount();

  // An unplaced panel occupies the whole rows its content needs; rows keep their fixed pitch.
  const fixed = { x: 0, y: 4, w: 12, h: 4 };
  expect(placeAll([undefined, fixed], [72.1875])).toEqual([{ x: 0, y: 0, w: 12, h: 2, auto: true }, { ...fixed, auto: false }]);
  expect(placeAll([undefined, fixed], [294])).toEqual([{ x: 0, y: 0, w: 12, h: 6, auto: true }, { ...fixed, y: 6, auto: false }]);
  expect(placeAll([undefined, undefined], [0, 2000])).toEqual([{ x: 0, y: 0, w: 12, h: 1, auto: true }, { x: 0, y: 1, w: 12, h: 39, auto: true }]);
  // The renderer measures that content and places from it, without stretching the panel or writing the document.
  let tall = 294;
  const height = vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockImplementation(function (this: HTMLElement) {
    return this.dataset.panel === 'tall' || this.dataset.panel === '__proto__' ? tall : 0;
  });
  try {
    const mixed = laidOut({ tall: undefined, after: fixed });
    const kept = structuredClone(mixed);
    const measured = render(WyrdView, { doc: mixed, executor: chart.executor });
    expect([panel(measured.container, 'tall').style.gridRow, panel(measured.container, 'after').style.gridRow]).toEqual(['1 / span 6', '7 / span 4']);
    expect(panel(measured.container, 'tall').style.height).toBe('');
    expect(mixed).toEqual(kept);
    measured.unmount();

    // Panel ids that name Object.prototype members place like any other, authored and measured.
    const ids = ['constructor', 'toString', '__proto__'];
    const renamed = (names: string[]) =>
      laidOut(Object.fromEntries([[names[0], { x: 0, y: 0, w: 6, h: 4 }], [names[1], undefined], [names[2], { x: 6, y: 0, w: 6, h: 4 }], ['n', { x: 0, y: 4, w: 12, h: 2 }]]));
    const rows = (view: { container: Element }, names: string[]) => [...names, 'n'].map((id) => [panel(view.container, id).style.gridColumn, panel(view.container, id).style.gridRow, panel(view.container, id).style.height]);
    const special = render(WyrdView, { doc: renamed(ids), executor: chart.executor });
    const plain = render(WyrdView, { doc: renamed(['p', 'q', 'r']), executor: chart.executor });
    expect(rows(special, ids)).toEqual(rows(plain, ['p', 'q', 'r']));
    expect(rows(special, ids)[0].slice(0, 2)).toEqual(['1 / span 6', '1 / span 4']);
    special.unmount();
    plain.unmount();
    // A measured `__proto__` panel occupies its content rows, and follows its content when that changes.
    const grows = render(WyrdView, { doc: laidOut(Object.fromEntries([['__proto__', undefined], ['constructor', fixed]])), executor: chart.executor });
    expect(panel(grows.container, 'constructor').style.gridRow).toBe('7 / span 4');
    tall = 400;
    (ResizeObserver as unknown as { notify(): void }).notify();
    await tick();
    expect(panel(grows.container, '__proto__').style.gridRow).toBe('1 / span 8');
    expect(panel(grows.container, 'constructor').style.gridRow).toBe('9 / span 4');
    grows.unmount();
  } finally {
    height.mockRestore();
  }
});

test('TASK-027: Layout editing', async () => {
  const chart = recording(() => ({ ok: true, value: series }));
  const doc = laidOut({ a: { x: 0, y: 0, w: 8, h: 6 }, b: { x: 8, y: 0, w: 4, h: 6 } });
  const written = structuredClone(doc);

  // Without a host handler there is nothing to grab.
  const readonly = render(WyrdView, { doc, executor: chart.executor });
  expect(readonly.queryByRole('button', { name: /Move or resize/ })).toBeNull();
  readonly.unmount();

  const onlayout = vi.fn();
  const edited = recording(() => ({ ok: true, value: series }));
  const view = render(WyrdView, { doc, executor: edited.executor, onlayout });
  await waitFor(() => expect(edited.calls).toHaveLength(2));
  const handle = view.getByRole('button', { name: 'Move or resize a' });
  handle.focus();
  // Arrows move and Shift+arrows resize as a preview; Enter completes one change.
  await fireEvent.keyDown(handle, { key: 'ArrowRight' });
  await fireEvent.keyDown(handle, { key: 'ArrowDown', shiftKey: true });
  expect([panel(view.container, 'a').style.gridColumn, panel(view.container, 'a').style.gridRow]).toEqual(['2 / span 8', '1 / span 7']);
  expect(onlayout).not.toHaveBeenCalled();
  await fireEvent.keyDown(handle, { key: 'Enter' });
  expect(onlayout).toHaveBeenCalledTimes(1);
  const updated = onlayout.mock.calls[0][0];
  expect(updated).toEqual({ ...written, panels: [{ ...written.panels[0], layout: { x: 1, y: 0, w: 8, h: 7 } }, written.panels[1]] });
  expect(doc).toEqual(written);

  // Escape restores the layout from before the edit and reports nothing.
  await fireEvent.keyDown(handle, { key: 'ArrowDown' });
  await fireEvent.keyDown(handle, { key: 'Escape' });
  expect(panel(view.container, 'a').style.gridRow).toBe('1 / span 7');
  expect(onlayout).toHaveBeenCalledTimes(1);

  // Edits stay inside the grid.
  for (let step = 0; step < 6; step++) await fireEvent.keyDown(handle, { key: 'ArrowRight', shiftKey: true });
  for (let step = 0; step < 4; step++) await fireEvent.keyDown(handle, { key: 'ArrowLeft' });
  await fireEvent.keyDown(handle, { key: 'ArrowUp' });
  await fireEvent.keyDown(handle, { key: 'Enter' });
  expect(onlayout.mock.calls[1][0].panels[0].layout).toEqual({ x: 0, y: 0, w: 11, h: 7 });

  // Neither editing nor the host keeping the edited document reloads a panel.
  await view.rerender({ doc: onlayout.mock.calls[1][0], executor: edited.executor, onlayout });
  await tick();
  expect(edited.calls).toHaveLength(2);
  view.unmount();

  // A host that never echoes still receives every completed edit: each callback carries the earlier ones.
  // Collision and measured height stay out of the document: `c` keeps no layout and `d` keeps its authored box.
  const siblings = laidOut({ a: { x: 0, y: 0, w: 8, h: 6 }, b: { x: 8, y: 0, w: 4, h: 6 }, c: undefined, d: { x: 0, y: 0, w: 6, h: 4 } });
  const authored = structuredClone(siblings);
  const recorded = vi.fn();
  const quiet = recording(() => ({ ok: true, value: series }));
  const silent = render(WyrdView, { doc: siblings, executor: quiet.executor, onlayout: recorded });
  await waitFor(() => expect(quiet.calls).toHaveLength(4));
  for (const id of ['a', 'b']) {
    const grip = silent.getByRole('button', { name: `Move or resize ${id}` });
    grip.focus();
    await fireEvent.keyDown(grip, { key: 'ArrowDown' });
    await fireEvent.keyDown(grip, { key: 'Enter' });
  }
  expect(recorded).toHaveBeenCalledTimes(2);
  const latest = recorded.mock.calls[1][0];
  expect(latest).toEqual({ ...authored, panels: [{ ...authored.panels[0], layout: { x: 0, y: 1, w: 8, h: 6 } }, { ...authored.panels[1], layout: { x: 8, y: 1, w: 4, h: 6 } }, authored.panels[2], authored.panels[3]] });
  expect(latest.panels[2]).not.toHaveProperty('layout');
  expect(siblings).toEqual(authored);
  await silent.rerender({ doc: latest, executor: quiet.executor, onlayout: recorded });
  await tick();
  expect([panel(silent.container, 'a').style.gridRow, panel(silent.container, 'b').style.gridRow]).toEqual(['2 / span 6', '2 / span 6']);
  expect(quiet.calls).toHaveLength(4);
  silent.unmount();

  // Ids naming Object.prototype members edit like any other; untouched ones keep their layout, or its absence.
  const named = laidOut(Object.fromEntries([['a', { x: 0, y: 0, w: 4, h: 4 }], ['constructor', { x: 4, y: 0, w: 4, h: 4 }], ['toString', undefined], ['__proto__', { x: 8, y: 0, w: 4, h: 4 }]]));
  const original = structuredClone(named);
  const told = vi.fn();
  const odd = render(WyrdView, { doc: named, executor: quiet.executor, onlayout: told });
  const press = async (id: string, ...keys: string[]) => {
    const grip = odd.getByRole('button', { name: `Move or resize ${id}` });
    grip.focus();
    for (const key of keys) await fireEvent.keyDown(grip, { key });
  };
  await press('a', 'ArrowDown', 'Enter');
  expect(validateView(told.mock.lastCall![0])).not.toHaveProperty('code');
  expect(told.mock.lastCall![0].panels.slice(1)).toEqual(original.panels.slice(1));
  await press('constructor', 'ArrowDown', 'Escape');
  expect(panel(odd.container, 'constructor').style.gridRow).toBe('1 / span 4');
  expect(told).toHaveBeenCalledOnce();
  for (const id of ['constructor', 'toString', '__proto__']) await press(id, 'ArrowRight', 'Enter');
  expect(told).toHaveBeenCalledTimes(4);
  const last = told.mock.lastCall![0];
  expect(validateView(last)).not.toHaveProperty('code');
  expect(last.panels.map((each: { layout?: unknown }) => each.layout)).toEqual([
    { x: 0, y: 1, w: 4, h: 4 },
    { x: 5, y: 0, w: 4, h: 4 },
    // Full width cannot move right; `__proto__` starts from where collision moved it.
    { x: 0, y: 5, w: 12, h: 1 },
    { x: 8, y: 6, w: 4, h: 4 }
  ]);
  expect(Object.hasOwn(last.panels[3], 'layout')).toBe(true);
  expect(named).toEqual(original);
  odd.unmount();

  // A direct-Svelte host writing its own reactive document replaces local edits with its newer authored values.
  const live = reactive(laidOut({ a: { x: 0, y: 0, w: 8, h: 6 }, b: { x: 8, y: 0, w: 4, h: 6 } }));
  const heard = vi.fn();
  const reads = recording(() => ({ ok: true, value: series }));
  const host = render(WyrdView, { doc: live, executor: reads.executor, onlayout: heard });
  await waitFor(() => expect(reads.calls).toHaveLength(2));
  const finish = async (id: string) => {
    const grip = host.getByRole('button', { name: `Move or resize ${id}` });
    grip.focus();
    await fireEvent.keyDown(grip, { key: 'ArrowDown' });
    await fireEvent.keyDown(grip, { key: 'Enter' });
  };
  const rows = () => [panel(host.container, 'a').style.gridRow, panel(host.container, 'b').style.gridRow];
  await finish('a');
  expect(rows()).toEqual(['2 / span 6', '1 / span 6']);
  live.panels[0].layout!.y = 7;
  await tick();
  expect(rows()).toEqual(['8 / span 6', '1 / span 6']);
  await finish('b');
  expect(heard.mock.lastCall![0].panels.map((each: { layout?: unknown }) => each.layout)).toEqual([{ x: 0, y: 7, w: 8, h: 6 }, { x: 8, y: 1, w: 4, h: 6 }]);
  // The layout-only write loads nothing, and editing never writes the host's document.
  expect(reads.calls).toHaveLength(2);
  const hostValues = laidOut({ a: { x: 0, y: 7, w: 8, h: 6 }, b: { x: 8, y: 0, w: 4, h: 6 } });
  expect(JSON.parse(JSON.stringify(live))).toEqual(hostValues);
  // Re-rendering the unchanged document keeps the completed edit; an equal-content new document drops it.
  await host.rerender({ onlayout: undefined });
  await host.rerender({ onlayout: heard });
  expect(rows()).toEqual(['8 / span 6', '2 / span 6']);
  await host.rerender({ doc: structuredClone(hostValues) });
  expect(rows()).toEqual(['8 / span 6', '1 / span 6']);
  host.unmount();
});

test('TASK-027: Pointer edit cancellation', async () => {
  // jsdom has no pointer capture; give it the platform methods the browser provides.
  HTMLElement.prototype.setPointerCapture ??= () => {};
  HTMLElement.prototype.releasePointerCapture ??= () => {};
  const onlayout = vi.fn();
  const chart = recording(() => ({ ok: true, value: series }));
  const view = render(WyrdView, { doc: laidOut({ a: { x: 0, y: 0, w: 8, h: 6 } }), executor: chart.executor, onlayout });
  const grip = view.getByRole('button', { name: 'Move or resize a' });
  const corner = panel(view.container, 'a').querySelector('.corner')!;
  const box = () => [panel(view.container, 'a').style.gridColumn, panel(view.container, 'a').style.gridRow];
  const original = box();
  // Escape ends a held move or resize, focused on the grip or not; later movement and release change nothing.
  for (const [handle, focused] of [[grip, true], [grip, false], [corner, false]] as const) {
    if (focused) grip.focus();
    else grip.blur();
    await fireEvent.pointerDown(handle, { button: 0, clientX: 0, clientY: 0, pointerId: 1 });
    await fireEvent.pointerMove(handle, { clientX: 2, clientY: 104, pointerId: 1 });
    expect(box()).not.toEqual(original);
    await fireEvent.keyDown(focused ? grip : document.body, { key: 'Escape' });
    expect(box()).toEqual(original);
    await fireEvent.pointerMove(handle, { clientX: 3, clientY: 156, pointerId: 1 });
    await fireEvent.pointerUp(handle, { clientX: 3, clientY: 156, pointerId: 1 });
    expect(box()).toEqual(original);
    expect(onlayout).not.toHaveBeenCalled();
  }
  // A fresh gesture still completes once; a cancelled pointer reports nothing.
  await fireEvent.pointerDown(corner, { button: 0, clientX: 0, clientY: 0, pointerId: 2 });
  await fireEvent.pointerMove(corner, { clientX: 0, clientY: 52, pointerId: 2 });
  await fireEvent.pointerUp(corner, { clientX: 0, clientY: 52, pointerId: 2 });
  expect(onlayout).toHaveBeenCalledOnce();
  expect(onlayout.mock.calls[0][0].panels[0].layout).toEqual({ x: 0, y: 0, w: 8, h: 7 });
  await fireEvent.pointerDown(grip, { button: 0, clientX: 0, clientY: 0, pointerId: 3 });
  await fireEvent.pointerMove(grip, { clientX: 0, clientY: 52, pointerId: 3 });
  await fireEvent.pointerCancel(grip, { pointerId: 3 });
  expect(box()).toEqual(['1 / span 8', '1 / span 7']);
  expect(onlayout).toHaveBeenCalledOnce();
  view.unmount();

  // A host that never echoes: every completion of a held gesture ends it, so later movement and release are inert.
  const quiet = vi.fn();
  const held = render(WyrdView, { doc: laidOut({ a: { x: 0, y: 0, w: 8, h: 6 }, b: { x: 8, y: 0, w: 4, h: 6 } }), executor: chart.executor, onlayout: quiet });
  const heldGrip = held.getByRole('button', { name: 'Move or resize a' });
  const heldCorner = panel(held.container, 'a').querySelector('.corner')!;
  const at = () => [panel(held.container, 'a').style.gridColumn, panel(held.container, 'a').style.gridRow];
  const sibling = held.getByRole('button', { name: 'Move or resize b' });
  sibling.focus();
  await fireEvent.keyDown(sibling, { key: 'ArrowDown' });
  await fireEvent.keyDown(sibling, { key: 'Enter' });
  expect(quiet).toHaveBeenCalledOnce();
  const ends = [(grip: HTMLElement) => grip.blur(), (grip: HTMLElement) => fireEvent.keyDown(grip, { key: 'Enter' })];
  for (const [index, finish] of ends.entries()) {
    for (const handle of [heldGrip, heldCorner]) {
      const before = quiet.mock.calls.length;
      heldGrip.focus();
      await fireEvent.pointerDown(handle, { button: 0, clientX: 0, clientY: 0, pointerId: 10 + index });
      await fireEvent.pointerMove(handle, { clientX: 0, clientY: 52, pointerId: 10 + index });
      await finish(heldGrip);
      await tick();
      expect(quiet).toHaveBeenCalledTimes(before + 1);
      const settled = at();
      expect(panel(held.container, 'a').classList.contains('editing')).toBe(false);
      await fireEvent.pointerMove(handle, { clientX: 0, clientY: 156, pointerId: 10 + index });
      expect(at()).toEqual(settled);
      await fireEvent.pointerUp(handle, { clientX: 0, clientY: 156, pointerId: 10 + index });
      expect(at()).toEqual(settled);
      expect(quiet).toHaveBeenCalledTimes(before + 1);
      // Each callback keeps the sibling's earlier edit.
      expect(quiet.mock.lastCall![0].panels[1].layout).toEqual({ x: 8, y: 1, w: 4, h: 6 });
    }
  }
  // Completing before any movement reports nothing and leaves nothing listening.
  const steady = at();
  heldGrip.focus();
  await fireEvent.pointerDown(heldGrip, { button: 0, clientX: 0, clientY: 0, pointerId: 20 });
  heldGrip.blur();
  await fireEvent.pointerMove(heldGrip, { clientX: 0, clientY: 104, pointerId: 20 });
  await fireEvent.pointerUp(heldGrip, { clientX: 0, clientY: 104, pointerId: 20 });
  expect(at()).toEqual(steady);
  const settledCalls = quiet.mock.calls.length;
  expect(settledCalls).toBe(5);
  // A fresh gesture afterwards still completes exactly once.
  await fireEvent.pointerDown(heldCorner, { button: 0, clientX: 0, clientY: 0, pointerId: 21 });
  await fireEvent.pointerMove(heldCorner, { clientX: 0, clientY: 52, pointerId: 21 });
  await fireEvent.pointerUp(heldCorner, { clientX: 0, clientY: 52, pointerId: 21 });
  expect(quiet).toHaveBeenCalledTimes(settledCalls + 1);

  // Losing editing mid-gesture, by narrowing or by the host dropping its handler, discards only the preview.
  const kept = at();
  const width = vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(1000);
  const notify = () => (ResizeObserver as unknown as { notify(): void }).notify();
  try {
    notify();
    await tick();
    for (const focused of [true, false]) {
      for (const corner of [false, true]) {
        const grip = held.getByRole('button', { name: 'Move or resize a' });
        const handle = corner ? panel(held.container, 'a').querySelector('.corner')! : grip;
        if (focused) grip.focus();
        await fireEvent.pointerDown(handle, { button: 0, clientX: 0, clientY: 0, pointerId: 30 });
        await fireEvent.pointerMove(handle, { clientX: 0, clientY: 104, pointerId: 30 });
        expect(at()).not.toEqual(kept);
        width.mockReturnValue(500);
        notify();
        await tick();
        expect(held.queryByRole('button', { name: /Move or resize/ })).toBeNull();
        await fireEvent.pointerMove(handle, { clientX: 0, clientY: 156, pointerId: 30 });
        await fireEvent.pointerUp(handle, { clientX: 0, clientY: 156, pointerId: 30 });
        width.mockReturnValue(1000);
        notify();
        await tick();
        expect(at()).toEqual(kept);
        expect(held.container.querySelector('.editing')).toBeNull();
        expect(quiet).toHaveBeenCalledTimes(settledCalls + 1);
      }
    }
    for (const focused of [true, false]) {
      const grip = held.getByRole('button', { name: 'Move or resize a' });
      if (focused) grip.focus();
      await fireEvent.pointerDown(grip, { button: 0, clientX: 0, clientY: 0, pointerId: 40 });
      await fireEvent.pointerMove(grip, { clientX: 0, clientY: 104, pointerId: 40 });
      await held.rerender({ onlayout: undefined });
      expect(held.queryByRole('button', { name: /Move or resize/ })).toBeNull();
      await fireEvent.pointerUp(grip, { clientX: 0, clientY: 104, pointerId: 40 });
      await held.rerender({ onlayout: quiet });
      expect(at()).toEqual(kept);
      expect(held.container.querySelector('.editing')).toBeNull();
      expect(quiet).toHaveBeenCalledTimes(settledCalls + 1);
    }
  } finally {
    width.mockRestore();
  }
  held.unmount();

  // A host writing a new range or panel input into its reactive document mid-gesture ends the gesture unreported.
  const live = reactive(laidOut({ a: { x: 0, y: 0, w: 8, h: 6 } }));
  const told = vi.fn();
  const host = render(WyrdView, { doc: live, executor: chart.executor, onlayout: told });
  const hostBox = () => [panel(host.container, 'a').style.gridColumn, panel(host.container, 'a').style.gridRow];
  const authored = hostBox();
  const writes = [() => (live.range = { ...RANGE, to: '2026-10-20T06:00:00Z' }), () => (live.panels[0].input.title = 'renamed')];
  for (const [index, write] of writes.entries()) {
    const handle = index === 0 ? host.getByRole('button', { name: 'Move or resize a' }) : panel(host.container, 'a').querySelector('.corner')!;
    await fireEvent.pointerDown(handle, { button: 0, clientX: 0, clientY: 0, pointerId: 50 + index });
    await fireEvent.pointerMove(handle, { clientX: 2, clientY: 104, pointerId: 50 + index });
    expect(hostBox()).not.toEqual(authored);
    write();
    await tick();
    expect(hostBox()).toEqual(authored);
    await fireEvent.pointerMove(handle, { clientX: 3, clientY: 156, pointerId: 50 + index });
    await fireEvent.pointerUp(handle, { clientX: 3, clientY: 156, pointerId: 50 + index });
    expect(hostBox()).toEqual(authored);
    expect(told).not.toHaveBeenCalled();
  }
  // A fresh gesture still completes once, carrying the host's newer values.
  const fresh = panel(host.container, 'a').querySelector('.corner')!;
  await fireEvent.pointerDown(fresh, { button: 0, clientX: 0, clientY: 0, pointerId: 60 });
  await fireEvent.pointerMove(fresh, { clientX: 0, clientY: 52, pointerId: 60 });
  await fireEvent.pointerUp(fresh, { clientX: 0, clientY: 52, pointerId: 60 });
  expect(told).toHaveBeenCalledOnce();
  expect(told.mock.calls[0][0]).toMatchObject({ range: { to: '2026-10-20T06:00:00Z' }, panels: [{ input: { title: 'renamed' }, layout: { x: 0, y: 0, w: 8, h: 7 } }] });
  host.unmount();
});

test('TASK-027: Narrow views', async () => {
  const width = vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(500);
  try {
    const chart = recording(() => ({ ok: true, value: series }));
    const doc = laidOut({ a: { x: 6, y: 0, w: 6, h: 4 }, b: { x: 0, y: 0, w: 6, h: 4 }, c: { x: 0, y: 4, w: 12, h: 2 } });
    const view = render(WyrdView, { doc, executor: chart.executor, onlayout: vi.fn() });
    const ids = (container: Element) => [...container.querySelectorAll('[data-panel]')].map((each) => each.getAttribute('data-panel'));
    expect(ids(view.container)).toEqual(['b', 'a', 'c']);
    expect(panel(view.container, 'a').style.gridColumn).toBe('1 / -1');
    expect(panel(view.container, 'a').style.height).not.toBe('');
    expect(view.queryByRole('button', { name: /Move or resize/ })).toBeNull();
    view.unmount();

    // A host passing a document with other panels while narrow shows only those, in reading order.
    const pending: ((result: WireResult) => void)[] = [];
    const held = recording((request) =>
      (request as { sql?: string }).sql === 'SELECT failing' ? { ok: false, problem: denied } : new Promise<WireResult>((resolve) => pending.push(resolve))
    );
    const onlayout = vi.fn();
    const host = render(WyrdView, { doc: laidOut({ a: { x: 0, y: 4, w: 6, h: 4 }, b: { x: 0, y: 0, w: 6, h: 4 } }), executor: held.executor, onlayout });
    await waitFor(() => expect(held.calls).toHaveLength(2));
    const replaced = laidOut({ c: { x: 6, y: 0, w: 6, h: 4 }, d: { x: 0, y: 0, w: 6, h: 3 } });
    replaced.panels[0].input = { ...replaced.panels[0].input, sql: 'SELECT failing' };
    await host.rerender({ doc: replaced, executor: held.executor, onlayout });
    await waitFor(() => expect(held.calls).toHaveLength(4));
    expect(ids(host.container)).toEqual(['d', 'c']);
    expect(held.calls[0].signal?.aborted).toBe(true);
    expect(held.calls[1].signal?.aborted).toBe(true);
    expect(panel(host.container, 'd').style.gridColumn).toBe('1 / -1');
    expect(panel(host.container, 'd').style.height).toBe(rowsHeight(3));
    expect(host.queryByRole('button', { name: /Move or resize/ })).toBeNull();
    // The current panels keep their loading and failed states; a late outgoing result never returns.
    expect(panel(host.container, 'd')).toHaveTextContent('Running query');
    await waitFor(() => expect(panel(host.container, 'c')).toHaveTextContent('Forbidden'));
    pending[0]({ ok: true, value: series });
    await tick();
    expect(host.container.querySelector('[data-panel="a"]')).toBeNull();
    expect(panel(host.container, 'd')).toHaveTextContent('Running query');

    // Fewer panels drop the removed ones; invalid input then valid input recovers.
    await host.rerender({ doc: laidOut({ d: { x: 0, y: 0, w: 6, h: 3 } }), executor: held.executor, onlayout });
    expect(ids(host.container)).toEqual(['d']);
    await host.rerender({ doc: { version: 'wyrd.view/v1' }, executor: held.executor, onlayout });
    expect(host.container.querySelector('[data-panel]')).toBeNull();
    await host.rerender({ doc: laidOut({ e: { x: 6, y: 0, w: 6, h: 2 }, f: { x: 0, y: 0, w: 6, h: 2 } }), executor: held.executor, onlayout });
    expect(ids(host.container)).toEqual(['f', 'e']);

    // Same panels with changed input reload; a layout-only change reorders without reading.
    const reads = held.calls.length;
    const renamed = laidOut({ e: { x: 6, y: 0, w: 6, h: 2 }, f: { x: 0, y: 0, w: 6, h: 2 } });
    renamed.panels[0].input = { ...renamed.panels[0].input, title: 'renamed' };
    await host.rerender({ doc: renamed, executor: held.executor, onlayout });
    await waitFor(() => expect(held.calls).toHaveLength(reads + 2));
    renamed.panels[0].layout = { x: 0, y: 0, w: 6, h: 2 };
    renamed.panels[1].layout = { x: 0, y: 2, w: 6, h: 2 };
    await host.rerender({ doc: structuredClone(renamed), executor: held.executor, onlayout });
    expect(ids(host.container)).toEqual(['e', 'f']);
    await tick();
    expect(held.calls).toHaveLength(reads + 2);
    host.unmount();
  } finally {
    width.mockRestore();
  }
});

test('TASK-004: Canonical signal interactions', async () => {
  // The catalog generates every Observe component with its states and typed actions.
  expect(Object.keys(catalog.components)).toEqual([
    'Chart',
    'CardHeader',
    'CardInventory',
    'CardFacts',
    'RelationshipList',
    'ArtifactTable',
    'PromptMessages',
    'PromptVariables',
    'UsedBy',
    'VersionDiff',
    'VerifierDefinition',
    'RunsOn',
    'RepositoryIndex',
    'RepositoryPolicy',
    'ReviewSets',
    'RepositoryDeclare',
    'GithubIntegration',
    'VerificationExecution',
    'StatStrip',
    'FacetRail',
    'RecordTable',
    'TraceWaterfall',
    'RecordDetail'
  ]);
  expect(catalog.components.RecordTable.states).toContain('live');
  expect(catalog.components.RecordDetail.emits.map((action) => action.name)).toEqual(['record.filter', 'record.logs', 'record.open']);

  // Inputs only name allowlisted columns; payload columns are never listable or filterable.
  expect(validatePanel('RecordTable', { signal: 'traces', columns: ['attributes'] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('RecordTable', { signal: 'logs', where: [{ column: 'body', value: 'x' }] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('FacetRail', { signal: 'metrics', facets: ['events'] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('TraceWaterfall', { traceId: "x' OR 1=1" })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('StatStrip', { stats: ['cost'], where: [{ column: 'name', value: 'x' }] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });

  // Traces: root spans of traces with any span matching the bound WHERE, then counts for exactly the visible traces,
  // over the time their roots cover widened by an hour each side, so only those partitions open.
  const where = [{ column: 'service_name', value: 'agent-api' }, { column: 'http_route', value: null, not: true }];
  const listed = recording((request) => ({ ok: true, value: observeAnswer((request as { sql: string }).sql)! }));
  const table = await loadRecordTable({ signal: 'traces', where }, { executor: listed.executor, range: RANGE });
  expect(listed.calls.map((call) => call.request)).toEqual([
    {
      op: 'bifrost.query',
      sql:
        "SELECT start_time_unix_nano, name, service_name, duration_nano, status_code, encode(trace_id, 'hex') AS trace_id, encode(span_id, 'hex') AS span_id " +
        'FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL ' +
        'AND trace_id IN (SELECT trace_id FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz ' +
        "AND service_name = $3 AND http_route IS NOT NULL) ORDER BY start_time_unix_nano DESC, encode(trace_id, 'hex') ASC, encode(span_id, 'hex') ASC LIMIT 51",
      params: [RANGE.from, RANGE.to, 'agent-api']
    },
    {
      op: 'bifrost.query',
      sql:
        "SELECT encode(trace_id, 'hex') AS trace_id, count(*) AS spans, count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans " +
        'WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz ' +
        "AND trace_id IN (decode($3, 'hex'), decode($4, 'hex'), decode($5, 'hex')) GROUP BY trace_id",
      params: ['2026-10-20T10:56:12.500Z', '2026-10-20T12:58:03.960Z', ...traces.rows.map((row) => row[5])]
    }
  ]);
  expect(table.result).toMatchObject({ state: 'populated', data: { counts: { state: 'populated' } } });
  // A refused list issues no dependent read; a failed count read keeps the list.
  const refused = recording(() => ({ ok: false, problem: denied }));
  expect((await loadRecordTable({ signal: 'traces' }, { executor: refused.executor, range: RANGE })).result.state).toBe('denied');
  expect(refused.calls).toHaveLength(1);
  const countless = recording((request) => ((request as { sql: string }).sql.includes('AS spans') ? { ok: false, problem: denied } : { ok: true, value: traces }));
  expect((await loadRecordTable({ signal: 'traces' }, { executor: countless.executor, range: RANGE })).result).toMatchObject({ state: 'populated', data: { counts: { state: 'denied' } } });
  // A signal read needs a range; authored SQL runs unchanged with only its referenced binds.
  expect((await loadRecordTable({ signal: 'spans' }, { executor: refused.executor })).result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION' } });
  const authored = recording(() => ({ ok: true, value: traces }));
  await loadRecordTable({ sql: 'SELECT * FROM t WHERE at >= $1::timestamptz' }, { executor: authored.executor, range: RANGE });
  expect(authored.calls[0].request).toEqual({ op: 'bifrost.query', sql: 'SELECT * FROM t WHERE at >= $1::timestamptz', params: [RANGE.from], max_rows: 500 });

  // An exact trace ignores the range and refuses rather than truncates an oversize trace.
  const exact = recording(() => ({ ok: true, value: trace }));
  await loadTraceWaterfall({ traceId: TRACE, range: RANGE }, { executor: exact.executor, range: RANGE });
  expect(exact.calls[0].request).toMatchObject({ params: [TRACE], max_rows: 10_000 });
  expect((exact.calls[0].request as { sql: string }).sql).not.toContain('$2');
  // Log detail binds its full key.
  const detail = recording(() => ({ ok: true, value: logRow }));
  await loadRecordDetail({ log: LOG }, { executor: detail.executor });
  expect(detail.calls[0].request).toMatchObject({ params: [LOG.time_unix_nano, LOG.wyrd_row_id] });
  // Cost is summed per recorded currency, scoped by a bound Card uid, per bucket and over the range.
  expect(statQueries({ stats: ['cost'], scope: { column: 'workload_card_uid', uid: 'card_01HX' } }, RANGE, '5 minutes')).toEqual([
    {
      stats: [0],
      sql:
        'SELECT grouping(at) AS whole, at, sum(CAST(cost AS DECIMAL(38, 12))) AS s0, currency FROM (SELECT date_bin($3::interval, started_at) AS at, * FROM bifrost.gateway.calls ' +
        'WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND cost IS NOT NULL AND workload_card_uid = $4) AS scoped ' +
        'GROUP BY GROUPING SETS ((at, currency), (currency)) ORDER BY whole, at, currency',
      params: [RANGE.from, RANGE.to, '5 minutes', 'card_01HX']
    }
  ]);

  // Tokens are summed from gateway usage entries whose unit is tokens.
  expect(statQueries({ stats: ['tokens'] }, RANGE, '5 minutes')[0].sql).toBe(
    "SELECT grouping(at) AS whole, at, sum(CAST(u['quantity'] AS DECIMAL(38, 12))) AS s0 FROM (SELECT date_bin($3::interval, started_at) AS at, * FROM " +
      "(SELECT started_at, workload_card_uid, subject_card_uid, unnest(usage) AS u FROM bifrost.gateway.calls) AS usage WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND u['unit'] = 'tokens') AS scoped " +
      'GROUP BY GROUPING SETS ((at), ()) ORDER BY whole, at'
  );

  // Stats over the same rows share one read; a stat's own filter becomes its aggregate's FILTER.
  const shared = recording((request) => {
    const sql = (request as { sql: string }).sql;
    const c = (name: string, data_type = 'Int64') => ({ name, data_type, nullable: true });
    const at = c('at', 'Timestamp(ns, "+00:00")');
    const value =
      sql.includes('parent_span_id IS NULL') ? { columns: [c('whole', 'Int32'), at, c('s0'), c('s3', 'Float64')], rows: [[0, 'T1', 2, 9e6], [1, null, 2, 9e6]] }
      : sql.includes('currency') ? { columns: [c('whole', 'Int32'), at, c('s5', 'Decimal128(38, 12)'), c('currency', 'Utf8')], rows: [[0, 'T1', '0.4', 'EUR'], [1, null, '0.4', 'EUR']] }
      : sql.includes('bifrost.gateway.calls') ? { columns: [c('whole', 'Int32'), at, c('s4')], rows: [[1, null, 0]] }
      : { columns: [c('whole', 'Int32'), at, c('s1'), c('s2')], rows: [[0, 'T1', 7, 1], [1, null, 7, 1]] };
    return { ok: true, value: { ...value, terminal: { outcome: 'success', row_count: value.rows.length, warnings: [] } } } as never;
  });
  const loaded = await loadStatStrip({ stats: ['traces', 'spans', 'errors', 'duration_p95', 'calls', 'cost'] }, { executor: shared.executor, range: RANGE });
  expect(shared.calls).toHaveLength(4);
  expect((shared.calls[1].request as { sql: string }).sql).toContain('count(*) AS s1, count(*) FILTER (WHERE status_code = 2) AS s2, count(*) FILTER (WHERE status_code = 2) AS m2 FROM');
  if (loaded.result.state !== 'populated') throw new Error(JSON.stringify(loaded.result));
  expect(loaded.result.data.stats.map(({ stat, total, series }) => [stat, total.columns.map((each) => each.name), total.rows, series.rows])).toEqual([
    ['traces', ['value'], [[2]], [['T1', 2]]],
    ['spans', ['value'], [[7]], [['T1', 7]]],
    ['errors', ['value'], [[1]], [['T1', 1]]],
    ['duration_p95', ['value'], [[9e6]], [['T1', 9e6]]],
    ['calls', ['value'], [[0]], []],
    ['cost', ['value', 'currency'], [['0.4', 'EUR']], [['T1', '0.4', 'EUR']]]
  ]);
  // Metric structure columns are listable beyond the defaults.
  expect(validatePanel('RecordTable', { signal: 'metrics', columns: ['metric_name', 'bucket_counts', 'explicit_bounds'] })).toMatchObject({ component: 'RecordTable' });

  // Nanosecond offsets stay exact; an unretained parent or a parent cycle still places every span.
  expect(parseNanos('2026-10-20T11:58:02.450000001+00:00')! - parseNanos('2026-10-20T11:58:02.45Z')!).toBe(1n);
  expect(spanTree(trace).map((span) => [span.name, span.depth])).toEqual([
    ['invoke_agent support', 0],
    ['chat gpt-5', 1],
    ['execute_tool search', 1],
    ['GET /search', 2],
    ['late span', 0]
  ]);
  const cyclic = { ...trace, rows: [['aa', 'bb', 'a', null, '2026-10-20T00:00:00Z', 1, 0], ['bb', 'aa', 'b', null, '2026-10-20T00:00:00Z', 1, 0]] };
  expect(spanTree(cyclic)).toHaveLength(2);

  // Every component renders each non-data state with its state word.
  const empty = { state: 'empty', reason: 'Nothing here.' } as const;
  const shells = [
    [StatStrip, { stats: ['traces'] }, { stats: [] }],
    [FacetRail, { signal: 'traces', facets: ['service_name'] }, { facets: [] }],
    [RecordTable, { signal: 'traces' }, { rows: { ...traces, rows: [] } }],
    [TraceWaterfall, { traceId: TRACE }, { ...trace, rows: [] }],
    [RecordDetail, { traceId: TRACE, spanId: 'b9c7c989f97918e1' }, { ...spanRow, rows: [] }]
  ] as const;
  for (const [component, input, data] of shells) {
    for (const [result, word] of [
      [{ state: 'loading' }, 'Loading'],
      [{ ...empty, data }, 'Nothing here.'],
      [{ state: 'denied', problem: denied }, 'Not authorized'],
      [{ state: 'error', problem: { code: 'WYRD_SPEC_500_INTERNAL', title: 'Internal error' } }, 'Error']
    ] as const) {
      const shell = render(component as never, { input, result } as never);
      expect(shell.container, `${component.name} ${result.state}`).toHaveTextContent(word);
      shell.unmount();
    }
  }

  // StatStrip: nothing recorded is "—", never 0; currencies never add up.
  const strip = render(StatStrip, {
    input: { stats: ['tokens', 'cost'] },
    result: { state: 'populated', data: { stats: [{ stat: 'tokens', total: total(null), series: buckets }, { stat: 'cost', total: costs, series: buckets }] } }
  });
  expect(strip.container.querySelectorAll('.value')[0]).toHaveTextContent('—');
  expect([...strip.container.querySelectorAll('.value')].slice(1).map((value) => value.textContent)).toEqual(['1.25 EUR', '0.42 USD']);
  strip.unmount();

  // FacetRail: a null value is "not set" and filters by null; values in the WHERE are pressed.
  const facetAction = vi.fn();
  const rail = render(FacetRail, {
    input: { signal: 'traces', facets: ['service_name'], where: [{ column: 'service_name', value: 'agent-api' }] },
    result: { state: 'populated', data: { facets: [{ column: 'service_name', values: facet }] } },
    onaction: facetAction
  });
  expect(rail.getByRole('button', { name: /agent-api/ })).toHaveAttribute('aria-pressed', 'true');
  await fireEvent.click(rail.getByRole('button', { name: /not set/ }));
  expect(facetAction).toHaveBeenCalledWith({ name: 'facet.filter', input: { signal: 'traces', column: 'service_name', value: null } });
  expect(rail.getByText('Click a value to add it to WHERE')).toBeInTheDocument();
  // A trace facet counts distinct traces by estimate, and says so on every count.
  expect(rail.container.querySelectorAll('.count')).not.toHaveLength(0);
  for (const count of rail.container.querySelectorAll('.count')) {
    expect(count.textContent).toMatch(/^≈\d/);
    expect(count).toHaveAttribute('title', 'Estimated distinct traces');
  }
  rail.unmount();
  // A facet shows five values; "+ N more" counts the hidden values read, with "+" when the read found more than it returns.
  const names = { ...facet, rows: Array.from({ length: 11 }, (_, index) => [`span ${index + 1}`, 200 - index]) };
  const longRail = render(FacetRail, {
    input: { signal: 'spans', facets: ['name', 'status_code'] },
    result: { state: 'populated', data: { facets: [{ column: 'name', values: names }, { column: 'status_code', values: { ...facet, rows: [[1, 9], [2, 3]] } }] } },
    onaction: facetAction
  });
  expect(longRail.queryByText('span 6')).toBeNull();
  await fireEvent.click(longRail.getByRole('button', { name: '+ 5+ more' }));
  expect(longRail.getByText('span 10')).toBeInTheDocument();
  expect(longRail.queryByText('span 11')).toBeNull();
  expect(longRail.getByText('More values exist; filter to narrow them.')).toBeInTheDocument();
  expect(longRail.getByText('error')).toHaveClass('error');
  expect(longRail.getByText('ok')).not.toHaveClass('error');
  // A span facet's counts are exact and unmarked.
  for (const count of longRail.container.querySelectorAll('.count')) {
    expect(count.textContent).toMatch(/^\d/);
    expect(count).not.toHaveAttribute('title');
  }
  longRail.unmount();

  // RecordTable: typed cells, counts per trace, row open; a held live list offers new rows instead of moving.
  const openAction = vi.fn();
  const populated = { state: 'populated', data: { rows: traces, counts: { state: 'populated', data: traceCounts } } } as const;
  const list = render(RecordTable, { input: { signal: 'traces', live: true }, result: populated, onaction: openAction });
  // Headings read as words and keep the column name, which WHERE takes, as their title.
  expect(list.getByRole('columnheader', { name: 'Start' })).toHaveAttribute('title', 'start_time_unix_nano');
  const firstRow = list.getAllByRole('row')[1];
  expect(firstRow.querySelector('time')).toHaveAttribute('datetime', traces.rows[0][0]);
  expect(firstRow).toHaveTextContent('2.84s');
  expect(firstRow).toHaveTextContent('error');
  expect(list.getAllByRole('row')[3]).toHaveTextContent('∅');
  await fireEvent.click(firstRow);
  expect(openAction).toHaveBeenCalledWith({ name: 'record.open', input: { trace_id: TRACE, span_id: '00f067aa0ba902b7' } });
  await fireEvent.mouseEnter(list.getByRole('region'));
  const newer = { ...traces, rows: [['2026-10-20T11:59:00.000000000+00:00', 'new root', 'agent-api', 1_000_000, 0, 'ffffffffffffffffffffffffffffffff', '1111111111111111'], ...traces.rows] };
  await list.rerender({ input: { signal: 'traces', live: true }, result: { state: 'populated', data: { rows: newer } }, onaction: openAction });
  expect(list.queryByText('new root')).toBeNull();
  await fireEvent.click(list.getByRole('button', { name: /↑ 1 new traces/ }));
  expect(list.getByText('new root')).toBeInTheDocument();
  // Opening a record holds the list, counts included, until the reader resumes.
  await fireEvent.mouseLeave(list.getByRole('region'));
  await list.rerender({ input: { signal: 'traces', live: true }, result: populated, onaction: openAction });
  await fireEvent.click(list.getAllByRole('row')[1]);
  expect(list.getByRole('status')).toHaveTextContent('Live paused while a record is open');
  await list.rerender({ input: { signal: 'traces', live: true }, result: { state: 'populated', data: { rows: newer } }, onaction: openAction });
  expect(list.queryByText('new root')).toBeNull();
  expect(list.getAllByRole('row')[1]).not.toHaveTextContent('…');
  await fireEvent.click(list.getByRole('button', { name: /^Live paused while a record is open · ↑ 1 new traces$/ }));
  expect(list.getByRole('status')).toHaveTextContent(/^Live$/);
  expect(list.getByText('new root')).toBeInTheDocument();
  list.unmount();
  // A held list given a new column projection shows the read that carries it: headings, cells, CSV and Query describe one read.
  const read = (columns: readonly string[], sql: string) => ({
    input: { signal: 'logs', live: true, columns },
    executed: { sql, params: [] },
    result: {
      state: 'populated',
      data: {
        rows: {
          columns: [...columns, 'trace_id', 'span_id', 'wyrd_row_id'].map((name) => ({ name, data_type: 'Utf8', nullable: true })),
          rows: [[...columns.map((column) => `${column} value`), TRACE, '00f067aa0ba902b7', '019a0000000070008000000000000001']],
          terminal: { outcome: 'success', row_count: 1, warnings: [] }
        }
      }
    },
    onaction: openAction
  });
  const projected = render(RecordTable, read(['body_text'], 'first') as never);
  await fireEvent.mouseEnter(projected.getByRole('region'));
  await projected.rerender({ ...read(['body_text', 'severity_text'], 'second'), result: { state: 'loading' } } as never);
  expect(projected.queryByRole('columnheader', { name: /severity/i })).toBeNull();
  await projected.rerender(read(['body_text', 'severity_text'], 'second') as never);
  expect(projected.getByRole('status')).toHaveTextContent('Live paused while you read');
  expect(projected.getByRole('columnheader', { name: /severity/i })).toBeInTheDocument();
  expect(projected.getByText('severity_text value')).toBeInTheDocument();
  expect(decodeURIComponent(projected.getByRole('link', { name: 'CSV' }).getAttribute('href') ?? '')).toContain('body_text value,severity_text value');
  await fireEvent.click(projected.getByRole('button', { name: /Open in Query/ }));
  expect(openAction).toHaveBeenLastCalledWith({ name: 'record.open_in_query', input: { sql: 'second', params: [] } });
  projected.unmount();
  // Without a host handler, as on the Query page itself, there is no Open in Query.
  const hostless = render(RecordTable, { ...read(['body_text'], 'first'), onaction: undefined } as never);
  expect(hostless.queryByRole('button', { name: /Open in Query/ })).toBeNull();
  hostless.unmount();
  // The footer states the returned extent, never an unread total; a service is a chip.
  const footed = render(RecordTable, { input: { signal: 'traces' }, result: populated });
  expect(footed.getByText(/^Showing 3\s+traces$/)).toBeInTheDocument();
  expect(footed.getAllByText('agent-api')[0]).toHaveClass('chip');
  footed.unmount();
  // A sortable heading asks for the list in its order, the other way when it is the sort; Newer and Older ask for the pages beside it.
  const pageAction = vi.fn();
  const pagedResult = { state: 'populated', data: { ...populated.data, page: { older: ['t2', 'a', 'b'] } } } as const;
  const pagedList = render(RecordTable, { input: { signal: 'traces' }, result: pagedResult, onaction: pageAction });
  expect(pagedList.getByRole('columnheader', { name: /Start/ })).toHaveAttribute('aria-sort', 'descending');
  expect(within(pagedList.getAllByRole('columnheader').find((heading) => heading.textContent === 'spans')!).queryByRole('button')).toBeNull();
  await fireEvent.click(pagedList.getByRole('button', { name: /Start/ }));
  expect(pageAction).toHaveBeenLastCalledWith({ name: 'record.sort', input: { column: 'start_time_unix_nano', desc: false } });
  await fireEvent.click(pagedList.getByRole('button', { name: 'Service' }));
  expect(pageAction).toHaveBeenLastCalledWith({ name: 'record.sort', input: { column: 'service_name', desc: false } });
  await fireEvent.click(pagedList.getByRole('button', { name: 'Duration' }));
  expect(pageAction).toHaveBeenLastCalledWith({ name: 'record.sort', input: { column: 'duration_nano', desc: true } });
  expect(pagedList.getByRole('button', { name: '‹ Newer' })).toBeDisabled();
  await fireEvent.click(pagedList.getByRole('button', { name: 'Older ›' }));
  expect(pageAction).toHaveBeenLastCalledWith({ name: 'record.page', input: { after: ['t2', 'a', 'b'] } });
  pagedList.unmount();
  // A log's severity sorts by its number, so levels order by rank.
  const bySeverity = render(RecordTable, { input: { signal: 'logs' }, result: { state: 'populated', data: { rows: logs } }, onaction: pageAction });
  await fireEvent.click(bySeverity.getByRole('button', { name: 'Severity' }));
  expect(pageAction).toHaveBeenLastCalledWith({ name: 'record.sort', input: { column: 'severity_number', desc: true } });
  bySeverity.unmount();
  // A log list shows every row it read; it wraps lines and hides columns without another read.
  const logList = render(RecordTable, { input: { signal: 'logs', limit: 120 }, result: { state: 'populated', data: { rows: logs } } });
  expect(logList.getByText('120 records · newest first')).toBeInTheDocument();
  expect(logList.getAllByRole('row')).toHaveLength(121);
  expect(logList.getAllByRole('row')[1]).toHaveTextContent(String(logs.rows[0][3]));
  await fireEvent.click(logList.getByRole('button', { name: 'Wrap lines' }));
  expect(logList.getByRole('button', { name: 'Wrap lines' })).toHaveAttribute('aria-pressed', 'true');
  await fireEvent.click(logList.getByRole('checkbox', { name: 'Message' }));
  expect(logList.queryByRole('columnheader', { name: 'Message' })).toBeNull();
  expect(logList.getByRole('columnheader', { name: 'Severity' })).toBeInTheDocument();
  logList.unmount();
  // Groups are typed values: unset and the text "∅" stay apart, as do durations that both read "1ms".
  const byService = render(RecordTable, { input: { signal: 'spans', groupBy: 'service_name' }, result: { state: 'populated', data: { rows: spans } } });
  expect(byService.getAllByRole('rowheader').map((group) => group.textContent)).toEqual([
    'Service = search · 1',
    'Service = agent-api · 2',
    'Service = ∅ ("∅") · 1',
    'Service = ∅ (null) · 1'
  ]);
  byService.unmount();
  const byDuration = render(RecordTable, { input: { signal: 'spans', groupBy: 'duration_nano' }, result: { state: 'populated', data: { rows: spans } } });
  expect(byDuration.getAllByRole('rowheader').map((group) => group.textContent)).toContain('Duration = 1ms (1000000) · 1');
  expect(byDuration.getAllByRole('rowheader').map((group) => group.textContent)).toContain('Duration = 1ms (1000400) · 1');
  expect(byDuration.getAllByRole('rowheader')).toHaveLength(5);
  byDuration.unmount();
  // Refused counts say why and never read as still loading.
  const refusedCounts = render(RecordTable, { input: { signal: 'traces' }, result: { state: 'populated', data: { rows: traces, counts: { state: 'denied', problem: denied } } } });
  expect(refusedCounts.getByRole('note')).toHaveTextContent('Span and error counts unavailable');
  expect(refusedCounts.getAllByRole('row')[1]).toHaveTextContent('— —');
  expect(refusedCounts.getAllByRole('row')[1]).not.toHaveTextContent('…');
  refusedCounts.unmount();

  // TraceWaterfall: levels below the second start collapsed; expand, errors only, and select.
  const selectAction = vi.fn();
  const fall = render(TraceWaterfall, { input: { traceId: TRACE }, result: { state: 'populated', data: trace }, onaction: selectAction });
  expect(fall.queryByText('GET /search')).toBeNull();
  // The caption says what is collapsed; a collapsed span counts its children; the axis runs from 0 to the trace's end.
  expect(fall.getByText('Waterfall · collapsed below 2 levels · selected path stays open')).toBeInTheDocument();
  expect(fall.getByTitle('1 child spans collapsed')).toHaveTextContent('+1');
  expect([...fall.container.querySelectorAll('.ticks span')].map((tick) => tick.textContent)).toEqual(['0s', '1s', '2s', '2.84s']);
  await fireEvent.click(fall.getByRole('button', { name: 'Expand all' }));
  expect(fall.getByText('GET /search')).toBeInTheDocument();
  await fireEvent.click(fall.getByRole('button', { name: 'Errors only' }));
  expect(fall.queryByText('chat gpt-5')).toBeNull();
  expect(fall.queryByText('late span')).toBeNull();
  await fireEvent.click(fall.getByRole('button', { name: /GET \/search/ }));
  expect(selectAction).toHaveBeenCalledWith({ name: 'trace.select', input: { trace_id: TRACE, span_id: 'c1d2e3f405060708' } });
  fall.unmount();
  // A selected deep span opens its ancestors without Expand all.
  const deep = render(TraceWaterfall, { input: { traceId: TRACE, spanId: 'c1d2e3f405060708' }, result: { state: 'populated', data: trace } });
  expect(deep.getByText('GET /search')).toBeInTheDocument();
  deep.unmount();

  // RecordDetail: recorded messages show; an absent section names what would fill it; filter, exclude and logs intents.
  const detailAction = vi.fn();
  const span = render(RecordDetail, { input: { traceId: TRACE, spanId: 'b9c7c989f97918e1' }, result: { state: 'populated', data: spanRow }, onaction: detailAction });
  expect(span.getByRole('tabpanel')).toHaveTextContent('refund?');
  // Messages read as recorded roles and parts beside the other attributes; tabs count what was recorded.
  expect(span.getAllByRole('tab').map((tab) => tab.textContent)).toEqual(['Messages 3', 'Attributes 6', 'Events 1', 'Exception', 'Raw']);
  expect([...span.getByRole('tabpanel').querySelectorAll('h4')].map((role) => role.textContent)).toEqual(['system instructions', 'user', 'tool']);
  expect(span.getByRole('tabpanel')).toHaveTextContent('"days_since": 20');
  expect(span.getByRole('tabpanel')).not.toHaveTextContent('"role"');
  const side = span.getByLabelText('Other attributes');
  expect(side).toHaveTextContent('gen_ai.request.model');
  expect(side).not.toHaveTextContent('gen_ai.input.messages');
  expect(span.container.querySelector('.exception')).toHaveTextContent('TimeoutError: search timed out');
  expect(span.getByRole('button', { name: 'Filter = execute_tool search' })).toBeInTheDocument();
  await fireEvent.click(span.getByRole('tab', { name: 'Raw' }));
  expect(span.getByRole('tabpanel')).toHaveTextContent('gen_ai.input.messages');
  await fireEvent.click(span.getByRole('tab', { name: 'Exception' }));
  expect(span.getByRole('tabpanel')).toHaveTextContent('TimeoutError');
  await fireEvent.click(span.getByRole('button', { name: 'Exclude' }));
  await fireEvent.click(span.getByRole('button', { name: 'Logs for this span' }));
  expect(detailAction.mock.calls.map(([intent]) => intent)).toEqual([
    { name: 'record.filter', input: { signal: 'spans', column: 'name', value: 'execute_tool search', not: true } },
    { name: 'record.logs', input: { trace_id: TRACE, span_id: 'b9c7c989f97918e1' } }
  ]);
  await span.rerender({ input: { traceId: TRACE, spanId: 'b9c7c989f97918e1' }, result: { state: 'populated', data: bareSpan }, onaction: detailAction });
  await fireEvent.click(span.getByRole('tab', { name: 'Messages' }));
  expect(span.getByRole('tabpanel')).toHaveTextContent('gen_ai.input.messages');
  expect(span.getAllByRole('tab').map((tab) => tab.textContent)).toEqual(['Messages', 'Attributes', 'Events', 'Exception', 'Raw']);
  expect(span.container.querySelector('.exception')).toBeNull();
  span.unmount();
  // A log record reads as severity, body and attributes; it filters by its service and opens its trace.
  const logAction = vi.fn();
  const record = render(RecordDetail, { input: { log: LOG }, result: { state: 'populated', data: logRow }, onaction: logAction });
  expect(record.getByRole('heading', { name: 'ERROR' })).toHaveAttribute('data-tone', 'danger');
  expect(record.container.querySelector('.body')).toHaveTextContent('search timed out');
  expect(record.getByText('latency_ms').nextElementSibling).toHaveTextContent('1412');
  await fireEvent.click(record.getByRole('button', { name: 'Filter = search' }));
  await fireEvent.click(record.getByRole('button', { name: /Open trace/ }));
  expect(logAction.mock.calls.map(([intent]) => intent)).toEqual([
    { name: 'record.filter', input: { signal: 'logs', column: 'service_name', value: 'search' } },
    { name: 'record.open', input: { trace_id: TRACE, span_id: 'b9c7c989f97918e1' } }
  ]);
  expect(record.getByText('Raw')).toBeInTheDocument();
  record.unmount();
  // Without a host to act, the detail offers no dead controls.
  const passive = render(RecordDetail, { input: { traceId: TRACE, spanId: 'b9c7c989f97918e1' }, result: { state: 'populated', data: spanRow } });
  expect(passive.queryByRole('button', { name: 'Exclude' })).toBeNull();
  passive.unmount();
  for (const [name, input] of [
    ['facet.filter', { signal: 'traces', column: 'service_name', value: null }],
    ['trace.select', { trace_id: TRACE, span_id: 'c1d2e3f405060708' }]
  ] as const)
    expect(validateIntent(name === 'facet.filter' ? 'FacetRail' : 'TraceWaterfall', { name, input })).toEqual({ name, input });
  expect(validateIntent('TraceWaterfall', { name: 'trace.select', input: { trace_id: TRACE } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });

  // Metrics series: latest, largest and mean of the plotted values; unticking a series hides only its line.
  const summarized = render(Chart, { input: timeseries, result: { state: 'populated', data: series } });
  const seriesRows = () => [...summarized.container.querySelectorAll('.legend tbody tr')].map((row) => [...row.querySelectorAll('th, td')].map((cell) => cell.textContent?.trim()));
  expect(seriesRows()).toEqual([['', 'a', '140', '140', '130'], ['', 'b', '80', '80', '80']]);
  const stroke = () => [...summarized.container.querySelectorAll('svg.plot polyline')].map((line) => line.getAttribute('stroke'));
  const strokes = stroke();
  await fireEvent.click(summarized.getByRole('checkbox', { name: 'Show a' }));
  expect(stroke()).toEqual([strokes[1]]);
  expect(summarized.getByRole('application')).toHaveAccessibleName('Latency: b');
  expect(summarized.getByText(/2 series · 1 shown/)).toBeInTheDocument();
  await fireEvent.click(summarized.getByRole('button', { name: 'Show all' }));
  expect(stroke()).toEqual(strokes);
  summarized.unmount();

  // A recorded metric keeps every typed series apart: same instant, NULL versus 'not set', past twenty, never summed or folded.
  const metricColumns = [
    { name: 'at', data_type: 'Timestamp(Nanosecond, Some("UTC"))', nullable: false },
    { name: 'metric_type', data_type: 'Utf8', nullable: false },
    { name: 'attributes', data_type: 'Utf8', nullable: true },
    { name: 'value', data_type: 'Float64', nullable: true }
  ];
  const identity = ['metric_type', 'attributes'];
  const attributeSets = ['{"route":"not set"}', null, '{}', ...Array.from({ length: 21 }, (_, index) => `{"route":"/r${index}"}`)];
  const recorded = {
    columns: metricColumns,
    rows: attributeSets.flatMap((attributes, index) => [
      ['2026-10-20T10:00:00Z', 'gauge', attributes, index],
      ['2026-10-20T11:00:00Z', 'gauge', attributes, index + 1]
    ]),
    terminal: { outcome: 'success', row_count: attributeSets.length * 2, warnings: [] }
  };
  const exactSummary = {
    columns: [...metricColumns.slice(1, 3), { name: 'points', data_type: 'Int64', nullable: false }, ...['latest', 'max', 'mean'].map((name) => ({ name, data_type: 'Utf8', nullable: true }))],
    rows: attributeSets.map((attributes, index) => ['gauge', attributes, 2, index === 0 ? '9007199254740993' : String(index + 1), index === 0 ? '9007199254740993' : String(index + 1), `${index}.5`]),
    terminal: { outcome: 'success', row_count: attributeSets.length, warnings: [] }
  };
  const metricInput = { type: 'timeseries', title: 'm', sql: '-', x: 'at', y: ['value'] } as const;
  let picked: ReadonlySet<string> | undefined;
  const metricChart = render(Chart, {
    input: metricInput,
    result: { state: 'populated', data: recorded },
    identity,
    summary: { state: 'populated', data: exactSummary },
    onseries: (next: ReadonlySet<string>) => (picked = next)
  } as never);
  const metricRows = () => [...metricChart.container.querySelectorAll('.legend tbody tr')].map((row) => [...row.querySelectorAll('th, td')].map((cell) => cell.textContent?.trim()));
  expect(metricRows()).toHaveLength(24);
  expect(metricRows().slice(0, 3)).toEqual([
    ['', '{"route":"not set"}', '9007199254740993', '9007199254740993', '0.5'],
    ['', '∅', '2', '2', '1.5'],
    ['', '{}', '3', '3', '2.5']
  ]);
  // A caption opens to every recorded identity cell by name, by keyboard or touch.
  const caption = metricChart.getByRole('button', { name: '{"route":"not set"}' });
  expect(caption).toHaveAttribute('aria-expanded', 'false');
  await fireEvent.click(caption);
  expect(caption).toHaveAttribute('aria-expanded', 'true');
  expect(caption.closest('th')?.querySelector('dl')).toHaveTextContent('metric_typegaugeattributes{"route":"not set"}');
  await fireEvent.click(caption);
  expect(metricRows()[0]).toEqual(['', '{"route":"not set"}', '9007199254740993', '9007199254740993', '0.5']);
  expect(metricChart.container.textContent).not.toMatch(/\bother\b/);
  expect(metricChart.getByText(/24 series · 20 shown · exact Latest, Max and Mean/)).toBeInTheDocument();
  expect(metricChart.container.querySelectorAll('svg.plot polyline')).toHaveLength(20);
  // The host owns the selection: a tick reports the next set, and the host's set is what draws.
  await fireEvent.click(metricChart.getByRole('checkbox', { name: 'Show ∅' }));
  const nullKey = JSON.stringify(['gauge', null]);
  expect(picked?.has(nullKey)).toBe(false);
  expect(picked?.size).toBe(19);
  await metricChart.rerender({ shown: new Set([nullKey, JSON.stringify(['gauge', '{"route":"not set"}'])]) } as never);
  expect(metricChart.container.querySelectorAll('svg.plot polyline')).toHaveLength(2);
  expect(metricChart.getByRole('checkbox', { name: 'Show ∅' })).toBeChecked();
  expect(metricChart.getByRole('checkbox', { name: 'Show {}' })).not.toBeChecked();
  // A refused exact summary is said, never replaced by plotted doubles.
  await metricChart.rerender({ summary: { state: 'denied', problem: denied } } as never);
  expect(metricChart.getByText('Not authorized')).toBeInTheDocument();
  expect(metricRows()[0].slice(2)).toEqual(['—', '—', '—']);
  metricChart.unmount();

  // Two recorded samples of one series at one instant both draw, and the tooltip names both.
  const twin = render(Chart, {
    input: metricInput,
    result: {
      state: 'populated',
      data: { columns: metricColumns, rows: [['2026-10-20T10:00:00Z', 'gauge', '{}', 1], ['2026-10-20T10:00:00Z', 'gauge', '{}', 3]], terminal: { outcome: 'success', row_count: 2, warnings: [] } }
    },
    identity,
    summary: { state: 'populated', data: { ...exactSummary, rows: [['gauge', '{}', 2, '3', '3', '2']] } }
  } as never);
  expect(twin.container.querySelectorAll('svg.plot path.marker')).toHaveLength(2);
  await fireEvent.focus(twin.getByRole('application'));
  expect(twin.getByRole('status')).toHaveTextContent('gauge · {}: 1, 3');
  twin.unmount();

  // Percentile lines keep each group's typed identity through the shared Chart: six groups plot twenty-four whole lines, twenty drawn,
  // never summed into "other"; a percentile in the unbounded top bucket reads as the statement's lower-bound text in the tooltip.
  const measures = ['mean', 'p50', 'p95', 'p99'];
  const percentileRead = {
    columns: ['at', 'service_name', 'unit', 'aggregation_temporality', 'explicit_bounds', 'measure', 'value', 'text'].map((name) => ({ name, data_type: 'Utf8', nullable: true })),
    rows: Array.from({ length: 6 }, (_, index) =>
      measures.map((measure) => {
        const [value, text] = measure === 'mean' ? [(index + 1) / 2, String((index + 1) / 2)] : index === 5 ? [1, '≥ 1'] : [0.99, '0.99'];
        return ['2026-10-20T10:00:00Z', `s${index}`, 's', 2, [1], measure, value, text];
      })
    ).flat(),
    terminal: { outcome: 'success', row_count: 24, warnings: [] }
  };
  const latencyChart = render(Chart, {
    input: metricInput,
    result: { state: 'populated', data: percentileRead },
    identity: ['service_name', 'unit', 'aggregation_temporality', 'explicit_bounds', 'measure']
  } as never);
  expect(latencyChart.getByText(/24 series · 20 shown/)).toBeInTheDocument();
  expect(latencyChart.container.querySelectorAll('svg.plot polyline')).toHaveLength(20);
  expect(latencyChart.container.textContent).not.toMatch(/\bother\b/);
  await fireEvent.click(latencyChart.getByRole('button', { name: 'Show all' }));
  await fireEvent.focus(latencyChart.getByRole('application'));
  expect(latencyChart.getByRole('status')).toHaveTextContent('s5 · p99: ≥ 1');
  expect(latencyChart.getByRole('status')).toHaveTextContent('s0 · p99: 0.99');
  latencyChart.unmount();

  // A host that owns the list's columns is offered every column of the signal, and a toggle reports the next set.
  let chosenColumns: readonly string[] | undefined;
  const pointList = render(RecordTable, {
    input: { signal: 'metrics', columns: ['metric_name', 'int_value'] },
    result: {
      state: 'populated',
      data: {
        rows: {
          columns: [
            { name: 'metric_name', data_type: 'Utf8', nullable: false },
            { name: 'int_value', data_type: 'Utf8', nullable: true },
            { name: 'time_unix_nano', data_type: 'Timestamp(Nanosecond, Some("UTC"))', nullable: false },
            { name: 'wyrd_request_id', data_type: 'Utf8', nullable: false }
          ],
          rows: [['ui.requests', '9007199254740993', '2026-10-20T10:00:00Z', 'r,"1"']],
          terminal: { outcome: 'success', row_count: 1, warnings: [] }
        }
      }
    },
    oncolumns: (next: readonly string[]) => (chosenColumns = next)
  } as never);
  await fireEvent.click(pointList.getByText('Columns'));
  await fireEvent.click(pointList.getByRole('checkbox', { name: /positive/i }));
  expect(chosenColumns).toEqual(['metric_name', 'int_value', 'positive_buckets']);
  // CSV downloads the rows on screen with each cell as its exact returned text.
  const csvLink = pointList.getByRole('link', { name: /CSV/ });
  expect(csvLink).toHaveAttribute('download', 'metrics.csv');
  expect(decodeURIComponent(csvLink.getAttribute('href')!.split(',').slice(1).join(','))).toBe('metric_name,int_value\r\nui.requests,9007199254740993');
  pointList.unmount();

  // A view renders every Observe panel, and a live panel re-reads on its interval until the view leaves.
  vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
  try {
    let counted = () => {};
    const served = recording((request) => {
      if ((request as { sql?: string }).sql?.includes('AS spans')) counted();
      return fixtureExecutor.run([request]).then(([result]) => result);
    });
    const observe = render(WyrdView, {
      doc: {
        version: 'wyrd.view/v1',
        catalogId: 'wyrd.ui/v1',
        range: RANGE,
        panels: [
          { id: 'stats', component: 'StatStrip', input: { stats: ['traces', 'errors', 'cost'] } },
          { id: 'facets', component: 'FacetRail', input: { signal: 'traces', facets: ['service_name'] } },
          { id: 'list', component: 'RecordTable', input: { signal: 'traces', live: true } },
          { id: 'trace', component: 'TraceWaterfall', input: { traceId: TRACE } },
          { id: 'span', component: 'RecordDetail', input: { traceId: TRACE, spanId: 'b9c7c989f97918e1' } }
        ]
      },
      executor: served.executor
    });
    await waitFor(() => expect(observe.container.querySelector('[data-panel="list"]')).toHaveTextContent('invoke_agent support'));
    for (const id of ['stats', 'facets', 'trace', 'span']) expect(observe.container.querySelector(`[data-panel="${id}"] [data-state]`), id).toBeNull();
    const before = served.calls.length;
    const refreshed = new Promise<void>((resolve) => (counted = resolve));
    vi.advanceTimersByTime(5_000);
    await refreshed;
    expect(served.calls.length).toBe(before + 2);
    observe.unmount();
    vi.advanceTimersByTime(5_000);
    expect(served.calls.length).toBe(before + 2);
  } finally {
    vi.useRealTimers();
  }
});

test('TASK-004: Authored query aliases do not declare telemetry semantics', async () => {
  // An authored query names its own columns; matching a telemetry name gives it no telemetry meaning.
  const sql = render(RecordTable, { input: { sql: AUTHORED_SQL }, result: { state: 'populated', data: { rows: authored } } });
  // Each heading is the authored name and its returned type; a row number leads, as in a SQL client.
  expect(sql.getAllByRole('columnheader').map((heading) => heading.textContent?.trim())).toEqual(['Row', 'nameUtf8↕', 'status_codeInt64↕', 'duration_nanoInt64↕']);
  expect(sql.container.querySelector('.pill, .bar, time, .chip, tr.error')).toBeNull();
  expect(sql.getAllByRole('row')[1]).toHaveTextContent(/^1refund policy cited21,500,000,000$/);
  expect(sql.getAllByRole('row')[2]).toHaveTextContent(/^2answer grounded03$/);
  // Authored rows are complete, so a heading sorts them in the page: numbers largest first, then the other way.
  await fireEvent.click(sql.getByRole('button', { name: /duration_nano/ }));
  expect(sql.getAllByRole('row')[1]).toHaveTextContent(/^1refund policy cited21,500,000,000$/);
  await fireEvent.click(sql.getByRole('button', { name: /duration_nano/ }));
  expect(sql.getAllByRole('row')[1]).toHaveTextContent(/^2answer grounded03$/);
  sql.unmount();
  // The same values under a signal list are canonical columns and read as telemetry.
  const signal = render(RecordTable, { input: { signal: 'spans' }, result: { state: 'populated', data: { rows: spans } } });
  expect(signal.getByRole('columnheader', { name: 'Status' })).toBeInTheDocument();
  expect(signal.getAllByRole('row')[1].querySelector('.pill')).toHaveAttribute('data-tone', 'danger');
  expect(signal.getAllByRole('row')[1].querySelector('time')).toBeInTheDocument();
  signal.unmount();
  // Through a view the authored query keeps its raw headings and text.
  const view = render(WyrdView, {
    doc: { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'q', component: 'RecordTable', input: { sql: AUTHORED_SQL } }] },
    executor: fixtureExecutor
  });
  await waitFor(() => expect(view.container.querySelector('[data-panel="q"]')).toHaveTextContent('refund policy cited'));
  const panel = view.container.querySelector('[data-panel="q"]')!;
  expect([...panel.querySelectorAll('th')].map((heading) => heading.textContent?.trim())).toEqual(['Row', 'nameUtf8↕', 'status_codeInt64↕', 'duration_nanoInt64↕']);
  expect(panel.querySelector('.pill, .bar, time, tr.error')).toBeNull();
  view.unmount();
});

test('TASK-004: Telemetry presentation is independent of record names', async () => {
  const tones = (rendered: { container: HTMLElement }) =>
    [...rendered.container.querySelectorAll('tbody tr')].map((row) => [row.classList.contains('error'), row.querySelector('.pill')?.getAttribute('data-tone')]);
  // Status comes from status_code alone: "status.error" with status ok is ok; an HTTP route with status error is an error.
  const list = render(RecordTable, { input: { signal: 'spans' }, result: { state: 'populated', data: { rows: spans } } });
  const original = tones(list);
  expect(original[0]).toEqual([true, 'danger']);
  expect(original[3]).toEqual([false, 'ok']);
  // Renaming every span leaves every tone; changing one recorded status changes only that row.
  const renamed = { ...spans, rows: spans.rows.map((row, index) => [row[0], index === 0 ? 'status.ok' : `error ${index}`, ...row.slice(2)]) };
  await list.rerender({ input: { signal: 'spans' }, result: { state: 'populated', data: { rows: renamed } } });
  expect(tones(list)).toEqual(original);
  const restated = { ...spans, rows: spans.rows.map((row, index) => (index === 3 ? [...row.slice(0, 4), 2, ...row.slice(5)] : row)) };
  await list.rerender({ input: { signal: 'spans' }, result: { state: 'populated', data: { rows: restated } } });
  expect(tones(list)[3]).toEqual([true, 'danger']);
  list.unmount();
  // Facets and row opens carry the exact typed values read.
  const facetAction = vi.fn();
  const rail = render(FacetRail, {
    input: { signal: 'spans', facets: ['status_code', 'duration_nano'] },
    result: { state: 'populated', data: { facets: [{ column: 'status_code', values: { ...facet, rows: [[1, 9], [2, 3]] } }, { column: 'duration_nano', values: { ...facet, rows: [[1_000_000, 1], [1_000_400, 1]] } }] } },
    onaction: facetAction
  });
  await fireEvent.click(rail.getByText('error'));
  await fireEvent.click(rail.getByText('1000400'));
  expect(facetAction.mock.calls.map(([intent]) => intent.input.value)).toEqual([2, 1_000_400]);
  rail.unmount();
  const openAction = vi.fn();
  const opened = render(RecordTable, { input: { signal: 'spans' }, result: { state: 'populated', data: { rows: spans } }, onaction: openAction });
  await fireEvent.click(opened.getAllByRole('row')[4]);
  expect(openAction).toHaveBeenCalledWith({ name: 'record.open', input: { trace_id: 'a3ce929d0e0e47364bf92f3577b34da6', span_id: '53995c3f42cd8ad9' } });
  opened.unmount();
  // A series named like a status draws in its index's style, not a status colour.
  const strokes = (data: typeof series) => {
    const chart = render(Chart, { input: timeseries, result: { state: 'populated', data } });
    const drawn = [...chart.container.querySelectorAll('svg.plot polyline')].map((line) => [line.getAttribute('stroke'), line.getAttribute('stroke-dasharray')]);
    chart.unmount();
    return drawn;
  };
  expect(strokes({ ...series, rows: series.rows.map((row) => [row[0], row[1] === 'a' ? 'error' : 'ok', row[2]]) })).toEqual(strokes(series));
  // The waterfall marks errors by status, whatever the span is called.
  const waterfall = (data: typeof trace) => {
    const fall = render(TraceWaterfall, { input: { traceId: TRACE }, result: { state: 'populated', data } });
    const marked = [...fall.container.querySelectorAll('[role="treeitem"]')].map((row) => row.classList.contains('error'));
    fall.unmount();
    return marked;
  };
  expect(waterfall({ ...trace, rows: trace.rows.map((row, index) => [row[0], row[1], index % 2 ? 'ok span' : 'error span', ...row.slice(3)]) })).toEqual(waterfall(trace));
  // A span with only HTTP attributes has no messages; no role is synthesized from attribute names.
  const http = { ...spanRow, rows: [[...spanRow.rows[0].slice(0, 7), { 'http.route': '/search', 'http.response.status_code': 500, role: 'user' }, [], null, null, null]] };
  const detail = render(RecordDetail, { input: { traceId: TRACE, spanId: 'b9c7c989f97918e1' }, result: { state: 'populated', data: http } });
  expect(detail.getByRole('tabpanel')).toHaveTextContent('No GenAI messages recorded');
  expect(detail.getByRole('tabpanel').querySelector('h4')).toBeNull();
  detail.unmount();
  // Through a view, an ok span named "status.error" still reads ok.
  const view = render(WyrdView, {
    doc: { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 's', component: 'RecordTable', input: { signal: 'spans' } }] },
    executor: fixtureExecutor
  });
  await waitFor(() => expect(view.container.querySelector('[data-panel="s"]')).toHaveTextContent('status.error'));
  const row = [...view.container.querySelectorAll('[data-panel="s"] tbody tr')].find((each) => each.textContent?.includes('status.error'))!;
  expect(row).not.toHaveClass('error');
  expect(row.querySelector('.pill')).toHaveAttribute('data-tone', 'ok');
  view.unmount();
});

test('Observe canvas colour roles and series composition', async () => {
  // Lines take the canonical series order by position, with no status meaning and no blending.
  const six: QueryResult = { ...series, rows: Array.from({ length: 6 }, (_, index) => ['2026-10-20T10:00:00Z', `s${index}`, 10 - index]), terminal: terminal(6) };
  const lines = render(Chart, { input: timeseries, result: { state: 'populated', data: six } });
  expect([...lines.container.querySelectorAll('.legend tbody line')].map((line) => line.getAttribute('stroke'))).toEqual([
    'var(--declare)',
    'var(--observe)',
    'var(--series-3)',
    'var(--series-4)',
    'var(--series-5)',
    'var(--declare)'
  ]);
  lines.unmount();

  // A host's named colours win over position: p95 lime and p50 periwinkle, whatever order the columns read.
  const at = { name: 'at', data_type: 'Timestamp(Nanosecond, Some("UTC"))', nullable: false };
  const durations: QueryResult = {
    columns: [at, { name: 'p95', data_type: 'Float64', nullable: true }, { name: 'p50', data_type: 'Float64', nullable: true }],
    rows: [['2026-10-20T10:00:00Z', 9, 4], ['2026-10-20T10:05:00Z', 8, 3]],
    terminal: terminal(2)
  };
  const duration = render(Chart, {
    input: { type: 'timeseries', title: 'Duration', sql: 'SELECT 1', x: 'at', y: ['p95', 'p50'] } as ChartInput,
    result: { state: 'populated', data: durations },
    compact: true,
    colors: { p95: 'var(--observe)', p50: 'var(--declare)' }
  });
  expect([...duration.container.querySelectorAll('svg.plot polyline')].map((line) => line.getAttribute('stroke'))).toEqual(['var(--observe)', 'var(--declare)']);
  // A compact tile keys each named series and keeps its time labels below the plot, not inside it.
  expect([...duration.getByLabelText('Key').querySelectorAll('i')].map((swatch) => (swatch as HTMLElement).style.background)).toEqual(['var(--observe)', 'var(--declare)']);
  expect(duration.container.querySelectorAll('svg.plot text')).toHaveLength(0);
  expect(duration.container.querySelector('.times')).toHaveTextContent('10:00');
  duration.unmount();

  // Stacked severity bars fill with the exact named role, never an opacity blend.
  const levels: QueryResult = {
    columns: [at, { name: 'level', data_type: 'Utf8', nullable: false }, { name: 'records', data_type: 'Int64', nullable: false }],
    rows: [['2026-10-20T10:00:00Z', 'info', 3], ['2026-10-20T10:00:00Z', 'warn', 2], ['2026-10-20T10:00:00Z', 'error', 1]],
    terminal: terminal(3)
  };
  const timeline = render(Chart, {
    input: { type: 'timeseries', title: 'Records', sql: 'SELECT 1', x: 'at', y: ['records'], series: 'level' } as ChartInput,
    result: { state: 'populated', data: levels },
    compact: true,
    bars: true,
    colors: { info: 'var(--level-info)', warn: 'var(--warn)', error: 'var(--danger)' }
  });
  const segments = [...timeline.container.querySelectorAll('rect.segment')];
  expect(segments.map((segment) => segment.getAttribute('fill')).toSorted()).toEqual(['var(--danger)', 'var(--level-info)', 'var(--warn)']);
  expect(segments.every((segment) => !segment.hasAttribute('opacity') && !segment.hasAttribute('fill-opacity'))).toBe(true);
  timeline.unmount();

  // With a host heading, the chart is two cards: the plot under the heading, then the selectable series summary.
  const heading = createRawSnippet(() => ({ render: () => '<h2>sim.latency</h2>' }));
  const cards = render(Chart, { input: timeseries, result: { state: 'populated', data: series }, heading, onaction: () => {} });
  const frames = cards.container.querySelectorAll('.chart > .frame');
  expect(frames).toHaveLength(2);
  expect(frames[0].querySelector('h2')).toHaveTextContent('sim.latency');
  expect(frames[0].querySelector('svg.plot')).not.toBeNull();
  expect(frames[0].querySelector('table.legend')).toBeNull();
  expect(frames[1].querySelector('table.legend')).not.toBeNull();
  expect(frames[1].querySelectorAll('input[type="checkbox"]')).toHaveLength(2);
  expect(frames[1].querySelector('button')?.textContent).toMatch(/Show all|Open in Query/);
  expect([...frames[1].querySelectorAll('button')].some((button) => /Open in Query/.test(button.textContent ?? ''))).toBe(true);
  // The plot card carries no second header and the summary replaces the SQL footer.
  expect(cards.queryByRole('heading', { name: /Latency/ })).toBeNull();
  expect(cards.container.querySelector('footer')).toBeNull();
  cards.unmount();

  // The waterfall colours each recorded service by series position, errors by status, and keys every service.
  const fall = render(TraceWaterfall, { input: { traceId: TRACE }, result: { state: 'populated', data: trace } });
  await fireEvent.click(fall.getByRole('button', { name: 'Expand all' }));
  const bars = Object.fromEntries(
    [...fall.container.querySelectorAll('[role="treeitem"]')].map((row) => [row.querySelector('.select')?.getAttribute('title'), (row.querySelector('.bar') as HTMLElement).style.background])
  );
  expect(bars).toEqual({
    'invoke_agent support': 'var(--danger)',
    'chat gpt-5': 'var(--declare)',
    'execute_tool search': 'var(--danger)',
    'GET /search': 'var(--danger)',
    'late span': 'var(--observe)'
  });
  const key = fall.getByRole('list', { name: 'Services' });
  expect([...key.querySelectorAll('li')].map((item) => [item.textContent?.trim(), (item.querySelector('i') as HTMLElement).style.background])).toEqual([
    ['agent-api', 'var(--declare)'],
    ['search', 'var(--observe)'],
    ['✕ error', 'var(--danger)']
  ]);
  fall.unmount();
});

/** A fixture answer, recorded; `override` replaces the answer for the reads it matches. */
function fixtureRecording(override: (request: WireRequest) => WireResult | undefined = () => undefined) {
  return recording(async (request) => override(request) ?? (await fixtureExecutor.run([request]))[0]);
}
const ops = (calls: { request: WireRequest }[]) => calls.map((call) => call.request.op);
const failure = { code: 'WYRD_SPEC_500_INTERNAL', title: 'Internal error', status: 500 };

test('Verifier names come from one lookup of the distinct UIDs shown, and a refusal leaves them unnamed', async () => {
  const named = fixtureRecording();
  const labels = await labelVerifiers([VERIFIER_UIDS.policy, VERIFIER_UIDS.drift, VERIFIER_UIDS.policy, '', null], { executor: named.executor });
  expect(named.calls.map((call) => call.request)).toEqual([{ op: 'cards.lookup', uids: [VERIFIER_UIDS.policy, VERIFIER_UIDS.drift] }]);
  expect(labels).toEqual({ [VERIFIER_UIDS.policy]: 'ticket-policy@1.1.0', [VERIFIER_UIDS.drift]: 'latency-drift@1.0.0' });
  const refused = fixtureRecording((request) => (request.op === 'cards.lookup' ? { ok: false, problem: denied } : undefined));
  expect(await labelVerifiers([VERIFIER_UIDS.policy], { executor: refused.executor })).toEqual({});
  const none = fixtureRecording();
  expect(await labelVerifiers([], { executor: none.executor })).toEqual({});
  expect(none.calls).toHaveLength(0);
});

test('card inventory preserves filters cursors and exact references', async () => {
  // A plain word matches names, escaped and case-insensitive; anything else is the metadata query itself.
  expect(inventoryFilter('support')).toBe('name =~ "(?i)support"');
  expect(inventoryFilter(' a.b ')).toBe('name =~ "(?i)a\\\\.b"');
  expect(inventoryFilter('labels.team = "search"')).toBe('labels.team = "search"');
  expect(inventoryFilter('exists')).toBe('exists');
  expect(inventoryFilter('  ')).toBeUndefined();

  // One page is one cards.list: a cursor continues without rereading earlier pages; filters reach cards.list unchanged.
  const paged = fixtureRecording();
  const two = await loadCardInventory({ kind: 'Prompt', status: 'active', include_prerelease: true, query: 'support', cursor: 'page-2' }, { executor: paged.executor });
  expect(paged.calls.map((call) => call.request)).toEqual([
    { op: 'cards.list', limit: 50, cursor: 'page-2', filter: 'name =~ "(?i)support"', kind: 'Prompt', status: 'active', include_prerelease: true }
  ]);
  expect(two.result).toMatchObject({ state: 'populated', data: { items: inventory.slice(3), filtered: true } });
  expect(two.result.state === 'populated' && 'next' in two.result.data).toBe(false);
  const firstPage = fixtureRecording();
  const first = await loadCardInventory({}, { executor: firstPage.executor });
  expect(firstPage.calls.map((call) => call.request)).toEqual([{ op: 'cards.list', limit: 50, cursor: null }]);
  expect(first.result).toMatchObject({ state: 'populated', data: { items: inventory.slice(0, 3), next: 'page-2', filtered: false } });
  // A refused page is the panel's state, never rows beside a failure; empty says why.
  const late = recording((request) => ((request as { cursor: string | null }).cursor ? { ok: false, problem: denied } : { ok: true, value: { items: inventory, next_cursor: 'next' } }));
  expect((await loadCardInventory({ cursor: 'next' }, { executor: late.executor })).result).toEqual({ state: 'denied', problem: denied });
  expect((await loadCardInventory({}, { executor: stateExecutors.error })).result.state).toBe('error');
  expect((await loadCardInventory({}, { executor: stateExecutors.empty })).result).toMatchObject({ state: 'empty', reason: 'This tenant has no registered Cards.' });
  expect((await loadCardInventory({ query: 'x' }, { executor: stateExecutors.empty })).result).toMatchObject({ state: 'empty', reason: 'No Card version matches these filters.' });

  // Only registrable kinds, listable statuses and a non-empty cursor validate.
  for (const input of [{ kind: 'Policy' }, { kind: 'External' }, { status: 'deleted' }, { cursor: '' }, { pages: 2 }])
    expect(validatePanel('CardInventory', input)).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(catalog.components.CardInventory.emits.map((action) => action.name)).toEqual(['cards.filter', 'cards.more', 'card.open']);

  // The URL round-trips filters and the page cursor; a filter change drops the cursor, starting from the first page.
  const search = writeInventory({ query: 'support', kind: 'Prompt', status: 'active', include_prerelease: true, cursor: 'page-2' });
  expect(readInventory(new URLSearchParams(search))).toEqual({ query: 'support', kind: 'Prompt', status: 'active', include_prerelease: true, cursor: 'page-2' });
  expect(writeInventory({ query: 'support' })).toBe('?q=support');

  // Rows open their exact reference; filters, kinds and Next page emit validated intents.
  const onaction = vi.fn();
  const view = render(CardInventory, { input: { kind: 'Prompt' }, result: first.result, onaction });
  expect(within(view.container).getAllByRole('row')).toHaveLength(4);
  await fireEvent.click(within(view.container).getByRole('button', { name: 'Open Prompt/support-reply@1.0.0' }));
  await fireEvent.input(within(view.container).getByRole('textbox'), { target: { value: 'support' } });
  await fireEvent.submit(within(view.container).getByRole('textbox').closest('form') as HTMLFormElement);
  await fireEvent.click(within(within(view.container).getByRole('navigation', { name: 'Kind' })).getByRole('button', { name: 'Model' }));
  await fireEvent.change(within(view.container).getByRole('combobox'), { target: { value: 'deprecated' } });
  await fireEvent.click(within(view.container).getByRole('button', { name: 'Prerelease' }));
  await fireEvent.click(within(view.container).getByRole('button', { name: 'Next page' }));
  const intents = onaction.mock.calls.map(([intent]) => intent);
  expect(intents).toEqual([
    { name: 'card.open', input: { card_ref: { kind: 'Prompt', name: 'support-reply', version: '1.0.0', uid: 'card_Prompt_support-reply_1.0.0' } } },
    { name: 'cards.filter', input: { kind: 'Prompt', query: 'support' } },
    { name: 'cards.filter', input: { kind: 'Model' } },
    { name: 'cards.filter', input: { kind: 'Prompt', status: 'deprecated' } },
    { name: 'cards.filter', input: { kind: 'Prompt', include_prerelease: true } },
    { name: 'cards.more', input: { cursor: 'page-2' } }
  ]);
  for (const intent of intents) expect(validateIntent('CardInventory', intent)).toEqual(intent);
  expect(validateIntent('CardInventory', { name: 'card.open', input: { card_ref: { kind: 'Model', name: 'ranker', version: 'latest' } } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  // A pending action takes no further input.
  await view.rerender({ input: {}, result: first.result, onaction, actions: { 'cards.more': { state: 'pending' } } });
  expect(within(view.container).getByRole('button', { name: 'Next page' })).toBeDisabled();

  // Empty, filtered-empty, denied and failed stay distinct.
  const states = render(CardInventory, { input: { query: 'nothing' }, result: { state: 'empty', data: { items: [], filtered: true }, reason: 'No Card version matches these filters.' }, onaction });
  await fireEvent.click(within(states.container).getByRole('button', { name: 'Clear filter' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'cards.filter', input: {} });
  await states.rerender({ input: {}, result: { state: 'empty', data: { items: [], filtered: false }, reason: 'This tenant has no registered Cards.' } });
  expect(states.container).toHaveTextContent('wyrd declare');
  await states.rerender({ input: { query: 'a ==' }, result: { state: 'error', problem: { code: 'WYRD_QUERY_400_INVALID_SYNTAX', title: 'Invalid query' } } });
  expect(states.container).toHaveTextContent('WYRD_QUERY_400_INVALID_SYNTAX');
  await states.rerender({ input: {}, result: { state: 'denied', problem: denied } });
  expect(states.container).toHaveTextContent("You can't list Cards here");

  // The fixture view document validates and renders through WyrdView.
  const doc = { version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'cards', component: 'CardInventory', input: { cursor: 'page-2' } }] };
  expect(validateView(doc)).toMatchObject({ panels: [{ component: 'CardInventory' }] });
  const rendered = render(WyrdView, { doc, executor: fixtureExecutor });
  await waitFor(() => expect(rendered.container.querySelectorAll('[data-panel="cards"] .row')).toHaveLength(inventory.length - 3));
});

test('exact card detail preserves relationships files and action outcomes', async () => {
  // A refused Card read issues no dependent read.
  for (const load of [loadRelationshipList, loadCardFacts]) {
    const refused = recording(() => ({ ok: false, problem: denied }));
    expect((await load({ cardRef: AGENT }, { executor: refused.executor })).result).toEqual({ state: 'denied', problem: denied });
    expect(ops(refused.calls)).toEqual(['cards.get_by_ref']);
  }

  // Relationships keep the server's exact references and direction; each inbound Card carries its UID.
  const SERVICE_REF = { ...SERVICE, uid: 'card_service' };
  const reads = fixtureRecording();
  const relationships = await loadRelationshipList({ cardRef: AGENT }, { executor: reads.executor });
  // The root read carries no inbound edges: one bounded related page owns that list.
  expect(reads.calls.map((call) => call.request)).toEqual([
    { op: 'cards.get_by_ref', card_ref: AGENT },
    { op: 'cards.related', card_ref: AGENT, direction: 'inbound', cursor: null }
  ]);
  expect(relationships.result).toEqual({ state: 'populated', data: { outbound: [{ ref: PROMPT }], inbound: [{ ref: SERVICE_REF }] } });
  expect((await loadRelationshipList({ cardRef: AGENT }, { executor: stateExecutors.empty })).result.state).toBe('empty');
  // 50 and 51 referrers: one related read per page, every returned row, and a next page only when the server has one.
  for (const next of [null, 'page-2'] as const) {
    const items = Array.from({ length: 50 }, (_, index) => ({ card: summary('1.0.0', 'active', 'Agent', `agent-${index}`) }));
    const paged = fixtureRecording((request) => (request.op === 'cards.related' ? { ok: true, value: { items, next_cursor: next } as never } : undefined));
    const loaded = await loadRelationshipList({ cardRef: PROMPT, ...(next ? { cursor: 'page-1' } : {}) }, { executor: paged.executor });
    expect(paged.calls.map((call) => call.request)).toEqual([
      { op: 'cards.get_by_ref', card_ref: PROMPT },
      { op: 'cards.related', card_ref: PROMPT, direction: 'inbound', cursor: next ? 'page-1' : null }
    ]);
    const shown = loaded.result as Extract<typeof loaded.result, { state: 'populated' }>;
    expect(shown.data.inbound).toHaveLength(50);
    expect(shown.data.next).toBe(next ?? undefined);
    const onmore = vi.fn();
    const panel = render(RelationshipList, { ...loaded, onaction: onmore }).container;
    if (next) {
      await fireEvent.click(within(panel).getByRole('button', { name: 'Next page' }));
      expect(onmore).toHaveBeenLastCalledWith({ name: 'related.more', input: { cursor: next } });
      expect(validateIntent('RelationshipList', onmore.mock.lastCall?.[0])).toEqual({ name: 'related.more', input: { cursor: next } });
    } else expect(within(panel).queryByRole('button', { name: 'Next page' })).toBeNull();
  }

  // Files come from the registered-file listing of that exact version; none is empty, never a missing Card.
  const files = fixtureRecording();
  const populated = await loadArtifactTable({ cardRef: card }, { executor: files.executor });
  expect(files.calls.map((call) => call.request)).toEqual([{ op: 'cards.list_artifacts', card_ref: card }]);
  expect(populated.result).toEqual({ state: 'populated', data: artifacts.artifacts });
  expect((await loadArtifactTable({ cardRef: card }, { executor: stateExecutors.empty })).result).toMatchObject({ state: 'empty', reason: 'Registration recorded no files for this version.' });
  expect((await loadArtifactTable({ cardRef: card }, { executor: stateExecutors.denied })).result.state).toBe('denied');
  expect((await loadArtifactTable({ cardRef: card }, { executor: recording(() => ({ ok: false, problem: failure })).executor })).result).toEqual({ state: 'error', problem: failure });
  const table = render(ArtifactTable, populated);
  expect(table.container).toHaveTextContent('weights/model.bin');
  expect(table.container).toHaveTextContent('4.2 MiB');
  expect(table.container).toHaveTextContent(artifacts.artifacts[0].sha256);
  expect(table.container).toHaveTextContent('application/octet-stream');
  expect(within(table.container).getAllByRole('row')).toHaveLength(3);

  // MCP has no file-listing tool yet: the host's real refusal is the read's outcome.
  const app = { callServerTool: vi.fn(async () => ({ isError: true, content: [], structuredContent: { code: 'WYRD_MCP_404_TOOL_NOT_FOUND', title: 'Tool not found', status: 404 } })) };
  const [refusal] = await mcpExecutor(app as never).run([{ op: 'cards.list_artifacts', card_ref: card }]);
  expect(app.callServerTool).toHaveBeenCalledWith({ name: 'cards.list_artifacts', arguments: { card_ref: card } }, { signal: undefined });
  expect(refusal).toEqual({ ok: false, problem: { code: 'WYRD_MCP_404_TOOL_NOT_FOUND', title: 'Tool not found', status: 404, detail: undefined } });

  // Facts and YAML show the Card as returned.
  const facts = await loadCardFacts({ cardRef: PROMPT }, { executor: fixtureExecutor });
  const shown = render(CardFacts, facts);
  // The header carries the uid and phase; Metadata keeps labels, hashes and update time.
  expect(shown.container).toHaveTextContent('sha256:1.1.0');
  expect(shown.container).toHaveTextContent('team=support');
  const yaml = render(CardFacts, { ...facts, input: { cardRef: PROMPT, yaml: true } });
  expect(yaml.container.querySelector('pre')?.textContent).toBe(fmtYaml(prompts['1.1.0']));
  expect(yaml.container.querySelector('pre[data-language="yaml"] [data-role="keyword"]')).toHaveTextContent('apiVersion');
  expect(fmtYaml({ apiVersion: 'wyrd/v1', spec: { system: 'a\nb', count: 1, empty: [], tags: ['x', 'true'] } })).toBe(
    ['apiVersion: wyrd/v1', 'spec:', '  system: |-', '    a', '    b', '  count: 1', '  empty: []', '  tags:', '    - x', '    - "true"'].join('\n')
  );

  // Following a relationship emits its exact reference, UID included; the host reports each outcome beside it.
  const onaction = vi.fn();
  const list = render(RelationshipList, { ...relationships, onaction });
  await fireEvent.click(within(list.container).getByRole('button', { name: `used by ${fmtCardRef(SERVICE_REF)}` }));
  expect(onaction).toHaveBeenCalledWith({ name: 'card.open', input: { card_ref: SERVICE_REF } });
  expect(validateIntent('RelationshipList', onaction.mock.calls[0][0])).toEqual(onaction.mock.calls[0][0]);
  await list.rerender({ ...relationships, onaction, actions: { 'card.open': { state: 'pending' } } });
  expect(within(list.container).getByRole('button', { name: `used by ${fmtCardRef(SERVICE_REF)}` })).toBeDisabled();
  await list.rerender({ ...relationships, onaction, actions: { 'card.open': { state: 'denied', problem: denied } } });
  expect(within(list.container).getByRole('alert')).toHaveTextContent(denied.code);
  await list.rerender({ ...relationships, onaction: undefined, actions: {} });
  expect(within(list.container).getByRole('button', { name: `used by ${fmtCardRef(SERVICE_REF)}` })).toBeDisabled();

  // Every kind keeps the Files tab; the detail URL names one exact version and nothing else.
  expect(CARD_TABS.map((tab) => tab.id)).toEqual(['overview', 'files', 'yaml']);
  expect(PROMPT_TABS.map((tab) => tab.id)).toEqual(['overview', 'versions', 'files', 'yaml']);
  expect(writeDetail({ ...PROMPT, uid: 'u 1' }, { tab: 'versions', compare: '1.0.0' })).toBe('?kind=Prompt&name=support-reply&version=1.1.0&uid=u+1&tab=versions&compare=1.0.0');
  const detail = (search: string) => loadCardDetail({ locals: {}, url: new URL(`http://ui.test/t/acme/cards/detail${search}`), request: new Request('http://ui.test') } as never);
  for (const search of ['?kind=Model&name=ranker', '?kind=Model&name=ranker&version=latest', '?kind=Policy&name=p&version=1.0.0', '?name=ranker&version=1.0.0'])
    expect(await detail(search)).toMatchObject({ problem: { code: 'WYRD_SPEC_400_VALIDATION' } });

  // A replaced version supersedes its in-flight read; the late old answer never renders.
  const pending: ((result: WireResult) => void)[] = [];
  const held = recording(() => new Promise<WireResult>((resolve) => pending.push(resolve)));
  const doc = (version: string) => ({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'facts', component: 'CardFacts', input: { cardRef: { ...PROMPT, version } } }] });
  const view = render(WyrdView, { doc: doc('1.0.0'), executor: held.executor });
  await waitFor(() => expect(held.calls).toHaveLength(1));
  await view.rerender({ doc: doc('1.1.0'), executor: held.executor });
  await waitFor(() => expect(held.calls).toHaveLength(2));
  expect(held.calls[0].signal?.aborted).toBe(true);
  expect(held.calls[1].request).toEqual({ op: 'cards.get_by_ref', card_ref: { ...PROMPT, version: '1.1.0' } });
  pending[1]({ ok: true, value: exact(prompts['1.1.0']) });
  await waitFor(() => expect(view.container).toHaveTextContent('sha256:1.1.0'));
  pending[0]({ ok: true, value: exact(prompts['1.0.0']) });
  await tick();
  expect(view.container).not.toHaveTextContent('sha256:1.0.0');
});

test('prompt definitions and comparisons preserve authored forms', async () => {
  // Portable and native forms render as authored; nothing reads telemetry.
  const reads = fixtureRecording();
  const portable = await loadPromptMessages({ cardRef: PROMPT }, { executor: reads.executor });
  expect(portable.result).toEqual({ state: 'populated', data: prompts['1.1.0'].spec });
  const shown = render(PromptMessages, portable);
  expect(within(shown.container).getByRole('region', { name: 'Message 1' })).toHaveTextContent('1 · user');
  expect(within(shown.container).getByRole('region', { name: 'System' }).querySelector('.bubble')?.textContent?.trim()).toBe('You answer support tickets.\nCite the policy section you rely on.');
  expect(shown.container).toHaveTextContent('response · verdict');
  // A response schema is reference material: a closed row naming its fields, opened on request, never one long line.
  const authored = (portable.result as Extract<typeof portable.result, { state: 'populated' }>).data;
  const schema = { type: 'object', properties: { outcome: { type: 'string' }, citations: { type: 'array' } }, required: ['outcome'] };
  const structured = render(PromptMessages, { ...portable, result: { state: 'populated', data: { ...authored, response_format: schema } } });
  expect(structured.container.querySelector('.chips')).toHaveTextContent('response · JSON schema');
  expect(structured.container.querySelector('.chips')).not.toHaveTextContent('required');
  const row = structured.container.querySelector('details[aria-label="Response format"]') as HTMLDetailsElement;
  expect(row.open).toBe(false);
  expect(row.querySelector('summary')).toHaveTextContent('Response format · JSON schema · outcome, citations');
  expect(row.querySelector('pre')?.textContent).toBe(JSON.stringify(schema, null, 2));
  // Placeholders are marked as authored, never rewritten.
  expect([...shown.container.querySelectorAll('.var')].map((part) => part.textContent)).toEqual(['{{ticket}}', '{{tone}}']);
  const native = await loadPromptMessages({ cardRef: NATIVE }, { executor: reads.executor });
  const body = render(PromptMessages, native);
  expect(within(body.container).getByRole('region', { name: 'Native body' }).querySelector('pre')?.textContent).toBe(fmtYaml((native.result as { data: { body: unknown } }).data.body));
  expect(body.container).toHaveTextContent('future_knob: true');
  expect(body.container).toHaveTextContent('native responses');
  // Multimodal and long content stay readable; an absent system message says so.
  const long = 'x'.repeat(5000);
  const media = { ...prompts['1.0.0'], spec: { provider: 'anthropic', model: 'claude', messages: [{ role: 'user', content: [{ type: 'text', text: long }, { type: 'image', source: '${media:photo}' }] }] } };
  const multimodal = render(PromptMessages, await loadPromptMessages({ cardRef: PROMPT }, { executor: recording(() => ({ ok: true, value: exact(media as never) })).executor }));
  expect(multimodal.container).toHaveTextContent('No system message.');
  expect(within(multimodal.container).getByRole('region', { name: 'Message 1' })).toHaveTextContent('[image] ${media:photo}');
  expect(within(multimodal.container).getByRole('region', { name: 'Message 1' }).textContent).toContain(long);
  // Only Prompt references validate; a non-Prompt answer is an error, not a reinterpreted spec.
  expect(validatePanel('PromptMessages', { cardRef: card })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect((await loadPromptMessages({ cardRef: PROMPT }, { executor: recording(() => ({ ok: true, value: exact(agent) })).executor })).result.state).toBe('error');

  // Variables are the server's status.prompt derivation, in its order.
  const variables = await loadPromptVariables({ cardRef: PROMPT }, { executor: reads.executor });
  expect(variables.result).toEqual({ state: 'populated', data: [{ name: 'ticket', kind: 'text' }, { name: 'tone', kind: 'text' }] });
  const withMedia = { ...prompts['1.0.0'], status: { phase: 'active', prompt: { variables: [], media_variables: ['photo'] } } };
  expect((await loadPromptVariables({ cardRef: PROMPT }, { executor: recording(() => ({ ok: true, value: exact(withMedia as never) })).executor })).result).toEqual({ state: 'populated', data: [{ name: 'photo', kind: 'media' }] });
  expect((await loadPromptVariables({ cardRef: PROMPT }, { executor: stateExecutors.empty })).result).toMatchObject({ state: 'empty', reason: 'This Prompt renders with no variables.' });
  expect(within(render(PromptVariables, variables).container).getAllByRole('row')).toHaveLength(3);

  // Used by: one related read of the Prompt's readable Agents, and nothing about them beyond their exact references.
  const users = fixtureRecording();
  const usedBy = await loadUsedBy({ cardRef: PROMPT }, { executor: users.executor });
  expect(users.calls.map((call) => call.request)).toEqual([
    { op: 'cards.get_by_ref', card_ref: PROMPT },
    { op: 'cards.related', card_ref: PROMPT, direction: 'inbound', kinds: ['Agent'], cursor: null }
  ]);
  expect(usedBy.result).toEqual({ state: 'populated', data: { users: [AGENT] } });
  const refusedRelated = await loadUsedBy({ cardRef: PROMPT }, { executor: fixtureRecording((request) => (request.op === 'cards.related' ? { ok: false, problem: denied } : undefined)).executor });
  expect(refusedRelated.result).toEqual({ state: 'denied', problem: denied });
  // 0, 1, 50 and 51 Agents: one related read per page, every row the server returned, and a next page only when the server has one.
  const agentPage = (count: number, next: string | null) => ({
    items: Array.from({ length: count }, (_, index) => ({ card: summary('1.0.0', 'active', 'Agent', `agent-${index}`) })),
    next_cursor: next
  });
  for (const [count, next] of [[0, null], [1, null], [50, null], [50, 'page-2']] as const) {
    const paged = fixtureRecording((request) => (request.op === 'cards.related' ? { ok: true, value: agentPage(count, next) as never } : undefined));
    const loaded = await loadUsedBy({ cardRef: PROMPT, ...(next ? { cursor: 'page-1' } : {}) }, { executor: paged.executor });
    expect(ops(paged.calls), `${count} Agents`).toEqual(['cards.get_by_ref', 'cards.related']);
    expect(paged.calls[1].request).toMatchObject({ cursor: next ? 'page-1' : null });
    if (count === 0) expect(loaded.result.state).toBe('empty');
    else expect(loaded.result).toMatchObject({ state: 'populated', data: { users: { length: count } } });
    expect((loaded.result as Extract<typeof loaded.result, { state: 'populated' | 'empty' }>).data.next).toBe(next ?? undefined);
    const panel = render(UsedBy, { ...loaded, onaction: vi.fn() }).container;
    expect(panel.querySelectorAll('tbody tr')).toHaveLength(count);
    expect(within(panel).queryByRole('button', { name: 'Next page' }) !== null, `${count} Agents, next ${next}`).toBe(next !== null);
  }
  const refusedPrompt = recording(() => ({ ok: false, problem: denied }));
  expect((await loadUsedBy({ cardRef: PROMPT }, { executor: refusedPrompt.executor })).result.state).toBe('denied');
  expect(ops(refusedPrompt.calls)).toEqual(['cards.get_by_ref']);
  const onaction = vi.fn();
  const table = render(UsedBy, { ...usedBy, onaction });
  expect([...table.container.querySelectorAll('th')].map((cell) => cell.textContent)).toEqual(['Agent']);
  await fireEvent.click(within(table.container).getByRole('button', { name: `${AGENT.name}@${AGENT.version}` }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'card.open', input: { card_ref: AGENT } });
  // A routing host makes each Agent and the next page real links; the next page is the server's cursor, a valid catalog intent.
  const intentHref = (intent: ActionIntent) => `#${intent.name}:${JSON.stringify(intent.input)}`;
  const continued = render(UsedBy, { input: { cardRef: PROMPT }, result: { state: 'populated', data: { users: [AGENT], next: 'page-2' } }, link: intentHref });
  expect(within(continued.container).getByRole('link', { name: `${AGENT.name}@${AGENT.version}` })).toHaveAttribute('href', `#card.open:${JSON.stringify({ card_ref: AGENT })}`);
  expect(within(continued.container).getByRole('link', { name: 'Next page' })).toHaveAttribute('href', '#related.more:{"cursor":"page-2"}');
  expect(validateIntent('UsedBy', { name: 'related.more', input: { cursor: 'page-2' } })).toEqual({ name: 'related.more', input: { cursor: 'page-2' } });

  // Versions: one page of the family, highest precedence first; nothing is compared, and no other version read, until the reader chooses.
  const compared = fixtureRecording();
  const choices = await loadVersionDiff({ cardRef: PROMPT }, { executor: compared.executor });
  expect(compared.calls.map((call) => call.request)).toEqual([
    { op: 'cards.get_by_ref', card_ref: PROMPT },
    { op: 'cards.list', kind: 'Prompt', name: 'support-reply', order: 'version_desc', include_prerelease: true, limit: 50, cursor: null }
  ]);
  expect(choices.result).toMatchObject({ state: 'populated', data: { versions: { state: 'populated', data: { items: [{ version: '1.1.0' }, { version: '1.0.0' }] } } } });
  expect((choices.result as { data: object }).data).not.toHaveProperty('comparison');
  const listedUid = (choices.result as { data: VersionDiffData }).data.versions;
  const olderUid = listedUid.state === 'populated' ? listedUid.data.items[1].card_uid : '';
  const choosing = render(VersionDiff, { ...choices, link: intentHref }).container;
  expect(within(choosing).getByRole('link', { name: 'compare with v1.0.0' })).toHaveAttribute('href', `#prompt.compare:${JSON.stringify({ other_version: '1.0.0', other_uid: olderUid })}`);
  expect(within(choosing).queryByRole('link', { name: 'compare with v1.1.0' })).toBeNull();
  expect(choosing.querySelectorAll('details')).toHaveLength(0);
  // A chosen exact counterpart is read once, beside the page, and only the authored differences show.
  const chosen = fixtureRecording();
  const diff = await loadVersionDiff({ cardRef: PROMPT, otherVersion: '1.0.0', otherUid: olderUid }, { executor: chosen.executor });
  expect(chosen.calls.map((call) => call.request)).toEqual([
    { op: 'cards.get_by_ref', card_ref: PROMPT },
    { op: 'cards.list', kind: 'Prompt', name: 'support-reply', order: 'version_desc', include_prerelease: true, limit: 50, cursor: null },
    { op: 'cards.get_by_ref', card_ref: { kind: 'Prompt', name: 'support-reply', version: '1.0.0', uid: olderUid } }
  ]);
  const comparison = (diff.result as { data: VersionDiffData }).data.comparison;
  expect(comparison).toMatchObject({ state: 'populated', data: { other: { version: '1.0.0', uid: olderUid } } });
  const changes = comparison?.state === 'populated' ? comparison.data.changes : [];
  expect(changes.map((change) => change.field)).toEqual(['system', 'messages[0]', 'response_format', 'variables']);
  expect(changes.find((change) => change.field === 'response_format')).toEqual({ field: 'response_format', to: 'verdict' });
  expect(changes.find((change) => change.field === 'variables')).toEqual({ field: 'variables', from: ['ticket'], to: ['ticket', 'tone'] });
  // One unified list: removed lines above added ones; a long unchanged run is counted, not drawn.
  const kept = ['a', 'b', 'c', 'd', 'e'].join('\n');
  expect(diffLines(`${kept}\nold\nz`, `${kept}\nnew\nz`)).toEqual([
    { kind: 'same', text: 'a' },
    { kind: 'gap', text: '3 unchanged lines' },
    { kind: 'same', text: 'e' },
    { kind: 'removed', text: 'old' },
    { kind: 'added', text: 'new' },
    { kind: 'same', text: 'z' }
  ]);
  // A field present on one side only is all added or all removed.
  expect(diffLines(undefined, 'verdict')).toEqual([{ kind: 'added', text: 'verdict' }]);
  expect(diffLines('a\nb', undefined).map((line) => line.kind)).toEqual(['removed', 'removed']);
  // A differing middle too long to match line by line is shown whole rather than computed; shared ends stay unchanged.
  const oversized = (side: string) => ['first', ...Array.from({ length: 600 }, (_, index) => `${side} ${index}`), 'last'].join('\n');
  const whole = diffLines(oversized('old'), oversized('new')).map((line) => line.kind);
  expect(whole).toEqual(['same', ...Array.from({ length: 600 }, () => 'removed'), ...Array.from({ length: 600 }, () => 'added'), 'same']);
  // Identical texts have no changed line, whatever their length.
  expect(diffLines(oversized('old'), oversized('old')).map((line) => line.kind)).toEqual(['same', 'gap', 'same']);
  // Each changed field is a section counting its lines; a small change is open, a large one starts closed.
  const drawn = render(VersionDiff, diff).container;
  const format = drawn.querySelector('details[aria-label="response_format"]') as HTMLDetailsElement;
  expect(format.open).toBe(true);
  expect(format.querySelector('summary')).toHaveTextContent('response_format +1');
  expect(format.querySelector('[data-line="added"]')).toHaveTextContent('+ verdict');
  expect(within(drawn).getByRole('group', { name: 'system' }).querySelectorAll('pre')).toHaveLength(1);
  const pageOf = (diff.result as { data: VersionDiffData }).data.versions;
  const large = { ...diff, result: { state: 'populated' as const, data: { versions: pageOf, comparison: { state: 'populated' as const, data: { other: { ...PROMPT, version: '1.0.0' }, changes: [{ field: 'response_format', to: oversized('new') }] } } } } };
  expect((render(VersionDiff, large).container.querySelector('details') as HTMLDetailsElement).open).toBe(false);
  // Any two versions, in either direction; a missing counterpart fails only the comparison, never the page.
  expect((await loadVersionDiff({ cardRef: { ...PROMPT, version: '1.0.0' }, otherVersion: '1.1.0' }, { executor: fixtureExecutor })).result).toMatchObject({ data: { comparison: { state: 'populated', data: { other: { version: '1.1.0' } } } } });
  expect(validatePanel('VersionDiff', { cardRef: PROMPT, otherVersion: PROMPT.version })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('VersionDiff', { cardRef: PROMPT, otherVersion: 'latest' })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('VersionDiff', { cardRef: PROMPT, otherUid: 'card_01HX' })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect((await loadVersionDiff({ cardRef: PROMPT, otherVersion: '9.9.9' }, { executor: fixtureExecutor })).result).toMatchObject({ state: 'populated', data: { versions: { state: 'populated' }, comparison: { state: 'error', problem: notFound } } });
  const single = await loadVersionDiff({ cardRef: NATIVE }, { executor: fixtureExecutor });
  expect(render(VersionDiff, single).container).toHaveTextContent('Only version 1.0.0 is registered.');
  // A later page links back to the highest versions and on to the next.
  const later = render(VersionDiff, { input: { cardRef: PROMPT, cursor: 'page-2' }, result: { state: 'populated', data: { versions: { state: 'populated', data: { items: [summary('0.9.0', 'active', 'Prompt', 'support-reply')], next: 'page-3' } } } }, link: intentHref }).container;
  expect(within(later).getByRole('link', { name: 'Highest versions' })).toHaveAttribute('href', '#card.versions:{}');
  expect(within(later).getByRole('link', { name: 'More versions' })).toHaveAttribute('href', '#card.versions:{"cursor":"page-3"}');
  expect(validateIntent('VersionDiff', { name: 'prompt.compare', input: { other_version: '1.0.0', other_uid: olderUid } })).toEqual({ name: 'prompt.compare', input: { other_version: '1.0.0', other_uid: olderUid } });

  // A Prompt records no telemetry, so its header offers no Open in Observe.
  const promptHeader = render(CardHeader, { input: { cardRef: PROMPT }, result: { state: 'populated', data: { registered: '2026-10-19T14:02:00Z', card: prompts['1.1.0'] } }, onaction });
  expect(within(promptHeader.container).queryByRole('button', { name: /Open in Observe/ })).toBeNull();

  // No Prompt component reads telemetry.
  expect([...reads.calls, ...users.calls, ...compared.calls, ...chosen.calls].map((call) => call.request.op)).not.toContain('bifrost.query');
  for (const name of ['PromptMessages', 'PromptVariables', 'UsedBy', 'VersionDiff'] as const)
    expect(validateView({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range: RANGE, panels: [{ id: 'p', component: name, input: { cardRef: PROMPT } }] })).toMatchObject({ panels: [{ component: name }] });
});

const specOf = (key: string) => verifiers[key].spec as Parameters<typeof definitionGraph>[0];

test('verifier graph projects and lays out the declared topology', () => {
  // Ordinary: every declared input, step, attached and whole-Verifier requirement, with exact ids.
  const graph = definitionGraph(specOf('ticket-policy@1.1.0'));
  expect(graph.inputs).toEqual([
    { key: 'input:ticket', id: 'ticket', kind: 'json', detail: 'JSON matching its schema' },
    { key: 'input:photo', id: 'photo', kind: 'media', detail: 'png, jpeg' }
  ]);
  expect(graph.steps.map((step) => [step.id, step.kind, step.detail])).toEqual([
    ['read-photo', 'extract', 'from inputs.photo'],
    ['score', 'code', 'score()'],
    ['classify', 'agent', 'support@1.0.0'],
    ['summarise', 'code', 'summarise()']
  ]);
  expect(graph.steps[2].requirements).toEqual([{ key: 'req:classified', id: 'classified', kind: 'assert', statement: 'The ticket has exactly one label', step: 'classify' }]);
  expect(graph.requirements.map((each) => [each.id, each.kind, each.step])).toEqual([['policy-followed', 'agent', undefined], ['has-answer', 'assert', undefined]]);
  // Dependencies come from references, the gate and depends_on; a step output's edge is labelled by the argument it is passed as, else the field read; a step never depends on itself.
  expect(graph.edges).toEqual([
    { source: 'input:photo', target: 'step:read-photo' },
    { source: 'input:ticket', target: 'step:score' },
    { source: 'input:ticket', target: 'step:classify' },
    { source: 'step:read-photo', target: 'step:classify', label: 'photo_text' },
    { source: 'step:classify', target: 'step:summarise', label: 'label' },
    { source: 'step:score', target: 'step:summarise', label: 'units' },
    { source: 'step:read-photo', target: 'step:summarise' },
    { source: 'step:summarise', target: 'req:policy-followed', label: 'summary' },
    { source: 'input:ticket', target: 'req:has-answer' }
  ]);
  expect(graph.steps.map((step) => step.needs)).toEqual([[], [], ['read-photo'], ['classify', 'score', 'read-photo']]);
  // Declared repetition and gating are chips on the step that declares them.
  expect(graph.steps.map((step) => step.chips)).toEqual([[], ['↻ ≤ 2 retries'], ['when'], []]);

  // A gate and an attached requirement each add the dependency they read, even when the action reads nothing.
  const code = { kind: 'code', entrypoint: 'f', source: { inline: '' } };
  const gated = definitionGraph({
    inputs: { doc: { type: 'json' } },
    steps: [
      { id: 'a', action: code },
      { id: 'b', action: code, when: { path: 'steps.a.status', operator: 'equals', expected: 'succeeded' }, retries: 1, requirements: [{ id: 'r', statement: 's', check: { kind: 'assert', path: 'inputs.doc.ok', operator: 'is_truthy' } }] }
    ]
  } as never);
  expect(gated.edges).toEqual([{ source: 'step:a', target: 'step:b' }, { source: 'input:doc', target: 'step:b' }]);
  expect(gated.steps[1].chips).toEqual(['when', '↻ ≤ 1 retry']);

  // A pull request extract and an approval read no inputs; an any-succeeded join depends on each predecessor and says so.
  const review = definitionGraph({
    steps: [
      { id: 'source', action: { kind: 'extract', extractor: 'pull_request' } },
      { id: 'lint', action: code, depends_on: ['source'] },
      { id: 'tests', action: code, depends_on: ['source'] },
      { id: 'approve', action: { kind: 'approval', message: 'Ship it?' }, depends_on: { any_succeeded: ['lint', 'tests'] } }
    ]
  } as never);
  expect(review.steps.map((step) => [step.id, step.detail, step.needs, step.chips])).toEqual([
    ['source', 'pull_request extractor', [], []],
    ['lint', 'f()', ['source'], []],
    ['tests', 'f()', ['source'], []],
    ['approve', 'Ship it?', ['lint', 'tests'], ['any succeeded']]
  ]);

  // Session-shaped: group sources are inputs feeding the judgment; drift-shaped: samples feed the drift check. No steps.
  const session = definitionGraph(specOf('session-quality@1.0.0'));
  expect(session.inputs).toEqual([
    { key: 'input:outcomes', id: 'outcomes', kind: 'source', detail: 'verifiers.ticket-policy.requirements.policy-followed.outcome' },
    { key: 'input:tickets', id: 'tickets', kind: 'source', detail: 'verifiers.ticket-policy.inputs.ticket' }
  ]);
  expect(session.edges).toEqual([{ source: 'input:outcomes', target: 'req:all-passed' }]);
  const drift = definitionGraph(specOf('latency-drift@1.0.0'));
  expect(drift.inputs).toEqual([{ key: 'input:latency', id: 'latency', kind: 'samples', detail: 'latency_ms' }]);
  expect(drift.requirements).toEqual([{ key: 'req:latency-stable', id: 'latency-stable', kind: 'drift', statement: 'Latency stays within its fitted baseline' }]);
  expect(drift.edges).toEqual([{ source: 'input:latency', target: 'req:latency-stable' }]);

  // Layout: columns follow dependency rank, parallel steps share a column, and no two nodes overlap.
  const laid = layoutDefinition(graph);
  const at = (key: string) => laid.nodes.find((node) => node.key === key)!;
  expect(at('step:score').x).toBe(at('step:classify').x);
  expect(at('input:ticket').x).toBeLessThan(at('step:read-photo').x);
  expect(at('step:read-photo').x).toBeLessThan(at('step:classify').x);
  expect(at('step:classify').x).toBeLessThan(at('step:summarise').x);
  expect(at('step:summarise').x).toBeLessThan(at('req:policy-followed').x);
  for (const a of laid.nodes)
    for (const b of laid.nodes)
      if (a.key < b.key) expect(a.x + a.width <= b.x || b.x + b.width <= a.x || a.y + a.height <= b.y || b.y + b.height <= a.y, `${a.key} overlaps ${b.key}`).toBe(true);
  // Every edge leaves its source's right side and ends on its target's left boundary, in orthogonal segments.
  for (const edge of laid.edges) {
    const [first, last] = [edge.points[0], edge.points.at(-1)!];
    const [source, target] = [at(edge.source), at(edge.target)];
    expect(first[0], edge.id).toBe(source.x + source.width);
    expect(last[0], edge.id).toBe(target.x);
    expect(last[1] > target.y && last[1] < target.y + target.height, edge.id).toBe(true);
    edge.points.slice(1).forEach((point, index) => expect(point[0] === edge.points[index][0] || point[1] === edge.points[index][1], edge.id).toBe(true));
  }
  // A fan-in shares one final run, so its target has one port per producer lane, and each label is drawn once.
  expect(laid.edges.filter((edge) => edge.labelAt).map((edge) => edge.label).sort()).toEqual(['label', 'photo_text', 'summary', 'units']);
  expect(laid.stages.map((stage) => stage.text)).toEqual(['Inputs', 'Steps', 'After all steps']);
  // A simple graph stays compact, and a Verifier without steps names its last stage Requirements.
  const simple = layoutDefinition(drift);
  expect(simple.stages.map((stage) => stage.text)).toEqual(['Inputs', 'Requirements']);
  expect(simple.height).toBeLessThan(100);
  expect(simple.width).toBeLessThan(laid.width / 2);
  // A single chain of steps stacks vertically in one column.
  const chained = layoutDefinition(
    definitionGraph({ inputs: { doc: { type: 'json' } }, steps: ['a', 'b', 'c'].map((id, index, ids) => ({ id, action: { kind: 'code', entrypoint: id, inputs: { from: index ? `steps.${ids[index - 1]}.output` : 'inputs.doc' }, source: { inline: '' } } })) } as never)
  );
  const [a, b, c] = ['step:a', 'step:b', 'step:c'].map((key) => chained.nodes.find((node) => node.key === key)!);
  expect([b.x, c.x]).toEqual([a.x, a.x]);
  expect(a.y + a.height).toBeLessThan(b.y);
  expect(b.y + b.height).toBeLessThan(c.y);
  // Long text never widens a node past its cap, and an undeclared reference draws no edge.
  const long = definitionGraph({ inputs: { ['x'.repeat(200)]: { type: 'json' } }, requirements: [{ id: 'r', statement: 'y'.repeat(500), check: { kind: 'assert', path: 'inputs.missing', operator: 'is_null' } }] } as never);
  expect(long.edges).toEqual([]);
  expect(Math.max(...layoutDefinition(long).nodes.map((node) => node.width))).toBeLessThanOrEqual(340);
});

test('verifier graph projects fan-out, repetition and speculative controls on one node per step', () => {
  const agentStep = (id: string, extra: object) => ({ id, action: { kind: 'agent', agent: AGENT, inputs: { section: 'item' } }, ...extra });
  const graph = definitionGraph({
    inputs: { document: { type: 'json' } },
    steps: [
      { id: 'read', action: { kind: 'extract', from: 'inputs.document' } },
      agentStep('sections', { foreach: { items: 'steps.read.output.value.sections', max_items: 5 } }),
      agentStep('polish', { foreach: { items: 'steps.read.output.value.sections', max_items: 5, concurrency: 2 }, repeat: { max_iterations: 3, until: { path: 'iteration.output.score', operator: 'greater_than_or_equals', expected: 1 } } }),
      agentStep('votes', { foreach: { count: 3 } }),
      agentStep('extra', { speculative: true, depends_on: { any_succeeded: ['read'] }, when: { path: 'steps.votes.output.agree', operator: 'equals', expected: false } }),
      { id: 'summarize', action: { kind: 'agent', agent: './summarizer.yaml', workspace: { '/inputs/accounts': 'steps.sections.publications' } }, repeat: { max_iterations: 1, until: { path: 'iteration.output.done', operator: 'is_truthy' } } }
    ]
  } as never);
  // One node per authored step, however many items or iterations it declares.
  expect(graph.steps.map((step) => step.id)).toEqual(['read', 'sections', 'polish', 'votes', 'extra', 'summarize']);
  expect(graph.steps.map((step) => step.chips)).toEqual([
    [],
    ['× ≤ 5 items'],
    ['× ≤ 5 items', '↻ ≤ 3 iterations'],
    ['× 3 items'],
    ['when', 'any succeeded', 'speculative'],
    ['↻ ≤ 1 iteration']
  ]);
  // The fanned-out array is a dependency like any other reference; a repeat's own iteration is not.
  expect(graph.edges).toEqual([
    { source: 'input:document', target: 'step:read' },
    { source: 'step:read', target: 'step:sections', label: 'value' },
    { source: 'step:read', target: 'step:polish', label: 'value' },
    { source: 'step:votes', target: 'step:extra', label: 'agree' },
    { source: 'step:read', target: 'step:extra' },
    { source: 'step:sections', target: 'step:summarize' }
  ]);
  // An exact Card a step names is kept as its external reference; a sibling path stays text.
  expect(graph.steps.map((step) => step.ref)).toEqual([undefined, AGENT, AGENT, AGENT, AGENT, undefined]);
  expect(graph.steps[5].detail).toBe('./summarizer.yaml');
  // Layout still gives every step one box and no overlap.
  const laid = layoutDefinition(graph);
  expect(laid.nodes.filter((node) => node.key.startsWith('step:'))).toHaveLength(6);
  for (const a of laid.nodes)
    for (const b of laid.nodes)
      if (a.key < b.key) expect(a.x + a.width <= b.x || b.x + b.width <= a.x || a.y + a.height <= b.y || b.y + b.height <= a.y, `${a.key} overlaps ${b.key}`).toBe(true);
});

test('verifier graph is read-only, selectable and keyboard and zoom operable', async () => {
  const graph = definitionGraph(specOf('ticket-policy@1.1.0'));
  const shown = render(VerifierGraph, { graph });
  const flow = () => shown.container.querySelector('.svelte-flow__viewport') as HTMLElement;
  await waitFor(() => expect(flow()).toBeInTheDocument());
  const node = (key: string) => shown.container.querySelector(`[data-node="${key}"]`) as HTMLButtonElement;
  const positions = () => [...shown.container.querySelectorAll<HTMLElement>('.svelte-flow__node')].map((each) => each.style.transform);
  const placed = positions();

  // Stage headings, every node, an arrowhead per dependency and each output label.
  expect([...shown.container.querySelectorAll('[data-stage]')].map((stage) => stage.textContent)).toEqual(['Inputs', 'Steps', 'After all steps']);
  expect([...shown.container.querySelectorAll('[data-node]')].map((each) => each.getAttribute('data-node')).sort()).toEqual(
    [...graph.inputs, ...graph.steps, ...graph.steps.flatMap((step) => step.requirements), ...graph.requirements].map((each) => each.key).sort()
  );
  expect(shown.container.querySelectorAll('[data-edge] path.arrow')).toHaveLength(graph.edges.length);
  expect([...shown.container.querySelectorAll('[data-edge] text')].map((label) => label.textContent).sort()).toEqual(['label', 'photo_text', 'summary', 'units']);
  expect(node('step:classify')).toHaveTextContent('classifyagent needs read-photo support@1.0.0 when');
  expect(node('step:score')).toHaveTextContent('↻ ≤ 2 retries');
  expect(node('req:has-answer')).toHaveTextContent('The ticket carries an answer');

  // Definition only: no execution word, outcome glyph or state attribute anywhere in the drawing.
  expect(shown.container.textContent).not.toMatch(/passed|failed|running|waiting|skipped|inconclusive|not judged|✓|✕/);
  expect(shown.container.querySelector('[data-outcome], [data-status], .failed, .dim, .bad')).toBeNull();
  expect(shown.container).toHaveTextContent('No execution state is shown.');

  // No authoring gesture: nothing is draggable, connectable, reconnectable or selectable for Svelte Flow.
  expect(shown.container.querySelector('.svelte-flow__node.draggable, .svelte-flow__node.selectable, .svelte-flow__node.connectable, .svelte-flow__handle.connectable, .svelte-flow__edge.selectable, .svelte-flow__edgeupdater')).toBeNull();
  await fireEvent.click(node('step:classify'));
  for (const key of ['Delete', 'Backspace']) await fireEvent.keyDown(node('step:classify'), { key });
  expect(shown.container.querySelectorAll('[data-node]')).toHaveLength(9);
  expect(shown.container.querySelectorAll('[data-edge]')).toHaveLength(graph.edges.length);
  expect(positions()).toEqual(placed);

  // Clicking selects one node and marks its own dependencies; layout does not move.
  expect(node('step:classify')).toHaveAttribute('aria-pressed', 'true');
  expect(shown.container.querySelectorAll('[aria-pressed="true"]')).toHaveLength(1);
  const hot = () => [...shown.container.querySelectorAll('[data-edge].hot')].map((edge) => edge.getAttribute('data-edge'));
  expect(hot()).toEqual(['input:ticket->step:classify', 'step:read-photo->step:classify', 'step:classify->step:summarise']);
  await fireEvent.click(node('req:classified'));
  expect(node('req:classified')).toHaveAttribute('aria-pressed', 'true');
  expect(node('step:classify')).toHaveAttribute('aria-pressed', 'false');
  expect(positions()).toEqual(placed);

  // Arrow keys move by layout position; the moved-to node is selected and focused.
  node('input:ticket').focus();
  await fireEvent.keyDown(node('input:ticket'), { key: 'ArrowRight' });
  expect(node('step:read-photo')).toHaveAttribute('aria-pressed', 'true');
  expect(document.activeElement).toBe(node('step:read-photo'));
  await fireEvent.keyDown(node('step:read-photo'), { key: 'ArrowRight' });
  expect(document.activeElement).toBe(node('step:classify'));
  await fireEvent.keyDown(node('step:classify'), { key: 'ArrowDown' });
  expect(document.activeElement).toBe(node('req:classified'));
  await fireEvent.keyDown(node('req:classified'), { key: 'ArrowUp' });
  expect(document.activeElement).toBe(node('step:classify'));
  await fireEvent.keyDown(node('step:classify'), { key: 'ArrowLeft' });
  expect(document.activeElement).toBe(node('step:read-photo'));
  // Clicking the empty canvas clears the selection.
  await fireEvent.click(shown.container.querySelector('.svelte-flow__pane') as Element);
  expect(shown.container.querySelector('[aria-pressed="true"]')).toBeNull();

  // Zoom in, out, to 100% and to fit, within 60%–160%; zoom never moves a node.
  const zoom = within(shown.container).getByRole('group', { name: 'Zoom' });
  const percent = () => zoom.querySelector('[data-zoom]')?.textContent;
  expect(percent()).toBe('100%');
  await fireEvent.click(within(zoom).getByRole('button', { name: 'Zoom in' }));
  expect(percent()).toBe('120%');
  await waitFor(() => expect(flow().style.transform).toContain('scale(1.2)'));
  for (let presses = 0; presses < 3; presses += 1) await fireEvent.click(within(zoom).getByRole('button', { name: 'Zoom in' }));
  expect(percent()).toBe('160%');
  expect(within(zoom).getByRole('button', { name: 'Zoom in' })).toBeDisabled();
  for (let presses = 0; presses < 8; presses += 1) await fireEvent.click(within(zoom).getByRole('button', { name: 'Zoom out' }));
  expect(percent()).toBe('60%');
  expect(within(zoom).getByRole('button', { name: 'Zoom out' })).toBeDisabled();
  await fireEvent.click(within(zoom).getByRole('button', { name: '100%' }));
  expect(percent()).toBe('100%');
  await fireEvent.click(within(zoom).getByRole('button', { name: 'Fit' }));
  await waitFor(() => expect(flow().style.transform).toBe('translate(16px, 12px) scale(1)'));
  expect(positions()).toEqual(placed);
  shown.unmount();

  // A narrow screen fits no lower than 60% and pans: moving to an off-screen node brings it into view.
  const width = vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(360);
  const narrow = render(VerifierGraph, { graph });
  await waitFor(() => expect(narrow.container.querySelector('.svelte-flow__viewport')).toBeInTheDocument());
  const view = narrow.container.querySelector('.svelte-flow__viewport') as HTMLElement;
  expect(narrow.container.querySelector('[data-zoom]')).toHaveTextContent('60%');
  expect(view.style.transform).toBe('translate(16px, 12px) scale(0.6)');
  const far = narrow.container.querySelector('[data-node="step:summarise"]') as HTMLButtonElement;
  const from = narrow.container.querySelector('[data-node="step:classify"]') as HTMLButtonElement;
  from.focus();
  await fireEvent.keyDown(from, { key: 'ArrowRight' });
  expect(document.activeElement).toBe(far);
  const panned = Number(/translate\((-?[\d.]+)px/.exec(view.style.transform)?.[1]);
  const centre = layoutDefinition(graph).targets.find((target) => target.key === 'step:summarise')!.x * 0.6 + panned;
  expect(centre).toBeGreaterThan(0);
  expect(centre).toBeLessThan(360);
  width.mockRestore();
});

test('verifier definition and bindings stay truthful across hosts and states', async () => {
  // One exact Card read yields the authored spec and its graph; no other read is planned.
  const reads = fixtureRecording();
  const definition = await loadVerifierDefinition({ cardRef: VERIFIER }, { executor: reads.executor });
  expect(reads.calls.map((call) => call.request)).toEqual([{ op: 'cards.get_by_ref', card_ref: VERIFIER }]);
  expect(definition.result).toEqual({ state: 'populated', data: { spec: verifiers['ticket-policy@1.1.0'].spec, graph: definitionGraph(specOf('ticket-policy@1.1.0')) } });

  // The page region: description, graph, and the authored declaration of the selected node.
  const shown = render(VerifierDefinition, definition);
  await waitFor(() => expect(shown.container.querySelector('[data-node="step:score"]')).toBeInTheDocument());
  expect(shown.container).toHaveTextContent('A support ticket follows the refund policy.');
  const declaration = () => within(shown.container).getByRole('region', { name: /Declaration|Input|Step|Requirement/ });
  expect(declaration()).toHaveTextContent('Select an input, step or requirement in the graph to read its declaration.');
  const steps = specOf('ticket-policy@1.1.0').steps!;
  await fireEvent.click(shown.container.querySelector('[data-node="step:score"]') as Element);
  expect(within(shown.container).getByRole('region', { name: 'Step score' }).querySelector('pre')?.textContent).toBe(fmtYaml(steps[1]));
  expect(declaration()).toHaveTextContent('retries: 2');
  await fireEvent.click(shown.container.querySelector('[data-node="req:classified"]') as Element);
  const attached = within(shown.container).getByRole('region', { name: 'Requirement classified' });
  expect(attached).toHaveTextContent('judged after step classify');
  expect(attached.querySelector('pre')?.textContent).toBe(fmtYaml(steps[2].requirements![0]));
  await fireEvent.click(shown.container.querySelector('[data-node="req:has-answer"]') as Element);
  expect(within(shown.container).getByRole('region', { name: 'Requirement has-answer' })).toHaveTextContent('judged after every step');
  await fireEvent.click(shown.container.querySelector('[data-node="input:photo"]') as Element);
  expect(within(shown.container).getByRole('region', { name: 'Input photo' }).querySelector('pre')?.textContent).toBe(fmtYaml({ photo: { type: 'media', formats: ['png', 'jpeg'] } }));
  // Nothing on a definition links to results or edits the Verifier.
  expect(shown.container.querySelector('a, input, textarea, select, [contenteditable]')).toBeNull();
  expect(shown.container.textContent).not.toMatch(/Results in Verify/);

  // Denied, missing, failed and loading reads say so; another kind of Card is refused, never drawn.
  for (const state of ['denied', 'error'] as const) {
    const refused = await loadVerifierDefinition({ cardRef: VERIFIER }, { executor: stateExecutors[state] });
    expect(refused.result.state).toBe(state);
    const empty = render(VerifierDefinition, refused);
    expect(empty.container.querySelector('[data-node]')).toBeNull();
    expect(empty.container).toHaveTextContent((refused.result as { problem: { code: string } }).problem.code);
  }
  expect((await loadVerifierDefinition({ cardRef: { ...VERIFIER, version: '9.9.9' } }, { executor: fixtureExecutor })).result).toEqual({ state: 'error', problem: notFound });
  expect(render(VerifierDefinition, { input: { cardRef: VERIFIER }, result: { state: 'loading' } }).container).toHaveTextContent('Loading the definition of ticket-policy@1.1.0');
  const wrongKind = await loadVerifierDefinition({ cardRef: VERIFIER }, { executor: recording(() => ({ ok: true, value: exact(agent) })).executor });
  expect(wrongKind.result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION', detail: 'ticket-policy@1.1.0 is a Agent Card, not a Verifier' } });
  for (const name of ['VerifierDefinition', 'RunsOn'] as const) {
    expect(validatePanel(name, { cardRef: PROMPT })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
    expect(validatePanel(name, { cardRef: { ...VERIFIER, version: 'latest' } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  }

  // Runs on: one related read of the readable Services and Agents, each with the bindings that pin exactly this version.
  const owners = fixtureRecording();
  const runsOn = await loadRunsOn({ cardRef: VERIFIER }, { executor: owners.executor });
  expect(owners.calls.map((call) => call.request)).toEqual([
    { op: 'cards.get_by_ref', card_ref: VERIFIER },
    { op: 'cards.related', card_ref: VERIFIER, direction: 'inbound', kinds: ['Agent', 'Service'], include_spec: true, cursor: null }
  ]);
  expect(runsOn.result).toEqual({
    state: 'populated',
    data: { owners: [{ ref: SERVICE, bindings: [{ when: 'explicit invocation only' }, { subject: 'agent', when: 'schedule 0 * * * * Europe/Berlin' }] }] }
  });
  const onaction = vi.fn();
  const rail = render(RunsOn, { ...runsOn, onaction });
  expect(rail.container).toHaveTextContent('the whole Card · explicit invocation only');
  expect(rail.container).toHaveTextContent('component agent · schedule 0 * * * * Europe/Berlin');
  // The Service's binding of the older version is not this version's.
  expect(rail.container).not.toHaveTextContent('group end');
  await fireEvent.click(within(rail.container).getByRole('button', { name: `${SERVICE.name}@${SERVICE.version}` }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'card.open', input: { card_ref: SERVICE } });
  expect(validateIntent('RunsOn', onaction.mock.lastCall?.[0])).toEqual(onaction.mock.lastCall?.[0]);
  // The older version is bound at group end; a version nothing binds says so.
  const older = await loadRunsOn({ cardRef: { ...VERIFIER, version: '1.0.0' } }, { executor: fixtureRecording((request) => (request.op === 'cards.related' ? { ok: true, value: lookup({ refs: [SERVICE], include_spec: true }) as never } : undefined)).executor });
  expect(older.result).toMatchObject({ data: { owners: [{ bindings: [{ when: 'group end after 10m' }] }] } });
  const unbound = await loadRunsOn({ cardRef: SESSION_VERIFIER }, { executor: fixtureExecutor });
  expect(unbound.result).toEqual({ state: 'empty', data: { owners: [] }, reason: 'No binding runs this exact version.' });
  expect(render(RunsOn, unbound).container).toHaveTextContent('No binding runs this exact version.');
  // 0, 1, 50 and 51 owners: one related read per page, every returned owner with its bindings, and a next page only when the server has one.
  const serviceSpec = lookup({ refs: [SERVICE], include_spec: true }).items[0].spec;
  for (const [count, next] of [[0, null], [1, null], [50, null], [50, 'page-2']] as const) {
    const items = Array.from({ length: count }, (_, index) => ({ card: summary('1.0.0', 'active', 'Service', `service-${index}`), spec: serviceSpec }));
    const paged = fixtureRecording((request) => (request.op === 'cards.related' ? { ok: true, value: { items, next_cursor: next } as never } : undefined));
    const loaded = await loadRunsOn({ cardRef: VERIFIER, ...(next ? { cursor: 'page-1' } : {}) }, { executor: paged.executor });
    expect(ops(paged.calls), `${count} owners`).toEqual(['cards.get_by_ref', 'cards.related']);
    expect(paged.calls[1].request).toMatchObject({ cursor: next ? 'page-1' : null });
    const shown = loaded.result as Extract<typeof loaded.result, { state: 'populated' | 'empty' }>;
    expect(shown.data.owners.map((owner) => owner.bindings.length)).toEqual(Array(count).fill(2));
    expect(shown.data.next).toBe(next ?? undefined);
    const panel = render(RunsOn, { ...loaded, onaction }).container;
    expect(panel.querySelectorAll('li')).toHaveLength(count);
    if (next) {
      await fireEvent.click(within(panel).getByRole('button', { name: 'Next page' }));
      expect(onaction).toHaveBeenLastCalledWith({ name: 'related.more', input: { cursor: next } });
      expect(validateIntent('RunsOn', onaction.mock.lastCall?.[0])).toEqual({ name: 'related.more', input: { cursor: next } });
    } else expect(within(panel).queryByRole('button', { name: 'Next page' })).toBeNull();
  }
  // A refused related read is the panel's state; a refused Verifier issues no owner read.
  expect((await loadRunsOn({ cardRef: VERIFIER }, { executor: fixtureRecording((request) => (request.op === 'cards.related' ? { ok: false, problem: denied } : undefined)).executor })).result).toEqual({ state: 'denied', problem: denied });
  const refusedVerifier = recording(() => ({ ok: false, problem: denied }));
  expect((await loadRunsOn({ cardRef: VERIFIER }, { executor: refusedVerifier.executor })).result.state).toBe('denied');
  expect(ops(refusedVerifier.calls)).toEqual(['cards.get_by_ref']);
  expect(service.spec).toMatchObject({ verified_by: [{}, {}] });

  // The same loader serves an MCP host through the existing cards.get tool, with the same graph.
  const app = { callServerTool: vi.fn(async () => ({ content: [], structuredContent: { card: verifiers['latency-drift@1.0.0'] } })) };
  const viaMcp = await loadVerifierDefinition({ cardRef: DRIFT_VERIFIER }, { executor: mcpExecutor(app as never) });
  expect(app.callServerTool).toHaveBeenCalledWith({ name: 'cards.get', arguments: { card_ref: DRIFT_VERIFIER } }, { signal: undefined });
  expect(viaMcp.result).toMatchObject({ state: 'populated', data: { graph: definitionGraph(specOf('latency-drift@1.0.0')) } });

  // Both components are placeable in a view document, and the shared renderer draws them from it.
  const doc = (version: string) => ({
    version: 'wyrd.view/v1',
    catalogId: 'wyrd.ui/v1',
    range: RANGE,
    panels: [{ id: 'definition', component: 'VerifierDefinition', input: { cardRef: { ...VERIFIER, version } } }, { id: 'runs-on', component: 'RunsOn', input: { cardRef: { ...VERIFIER, version } } }]
  });
  expect(validateView(doc('1.1.0'))).toMatchObject({ panels: [{ component: 'VerifierDefinition' }, { component: 'RunsOn' }] });
  expect(catalog.components.VerifierDefinition.states).toEqual(['populated', 'denied', 'error', 'loading']);
  expect(catalog.components.RunsOn.emits.map((action) => action.name)).toEqual(['card.open', 'related.more']);
  const placed = render(WyrdView, { doc: doc('1.1.0'), executor: fixtureExecutor });
  await waitFor(() => expect(placed.container.querySelector('[data-node="step:summarise"]')).toBeInTheDocument());
  expect(placed.container).toHaveTextContent('component agent · schedule 0 * * * * Europe/Berlin');
  placed.unmount();

  // A replaced version supersedes its in-flight read; the late old definition never renders.
  const pending: ((result: WireResult) => void)[] = [];
  const held = recording(() => new Promise<WireResult>((resolve) => pending.push(resolve)));
  const one = (version: string) => ({ ...doc(version), panels: [doc(version).panels[0]] });
  const view = render(WyrdView, { doc: one('1.0.0'), executor: held.executor });
  await waitFor(() => expect(held.calls).toHaveLength(1));
  await view.rerender({ doc: one('1.1.0'), executor: held.executor });
  await waitFor(() => expect(held.calls).toHaveLength(2));
  expect(held.calls[0].signal?.aborted).toBe(true);
  pending[1]({ ok: true, value: exact(verifiers['ticket-policy@1.1.0']) });
  await waitFor(() => expect(view.container).toHaveTextContent('A support ticket follows the refund policy.'));
  pending[0]({ ok: true, value: exact(verifiers['ticket-policy@1.0.0']) });
  await tick();
  expect(view.container).not.toHaveTextContent('A support ticket carries an answer.');
  expect(view.container.querySelector('[data-node="step:summarise"]')).toBeInTheDocument();
});

/** The text of each cell of each body row. */
const cells = (table: Element) => [...table.querySelectorAll('tbody tr')].map((row) => [...row.querySelectorAll('td')].map((cell) => cell.textContent?.trim()));
const reads = (calls: { request: WireRequest }[]) => calls.map(({ request }) => (request.op === 'bifrost.query' ? `query ${request.sql.split(' FROM ')[0]}` : request.op));
const partOf = (loaded: Awaited<ReturnType<typeof loadExecution>>) => {
  if (loaded.result.state !== 'populated') throw new Error(`execution is ${loaded.result.state}`);
  return loaded.result.data;
};

test('execution loader reads each part once and keeps refusals apart', async () => {
  // Running, no result: the Verifier comes from retained metadata and the existing UID Card read; details are never read.
  const running = fixtureRecording();
  const live = partOf(await loadExecution({ executionId: EXECUTIONS.running, details: true }, { executor: running.executor }));
  expect(running.calls.map((call) => call.request)).toEqual([
    { op: 'verification.get_execution', execution_id: 'exec_running' },
    { op: 'bifrost.query', sql: 'SELECT verifier_card_uid FROM bifrost.verification.execution_inputs WHERE execution_id = $1 LIMIT 1', params: ['exec_running'], max_rows: 1 },
    { op: 'cards.get_by_uid', kind: 'Verifier', card_uid: 'card_verifier_ticket-policy_1.1.0' },
    { op: 'verification.list_invocations', execution_id: 'exec_running', limit: 200 }
  ]);
  expect(live.definition).toMatchObject({ state: 'populated', data: { ref: { ...VERIFIER, uid: 'card_verifier_ticket-policy_1.1.0' }, graph: definitionGraph(specOf('ticket-policy@1.1.0')) } });
  expect(live.details).toEqual({ state: 'empty', reason: 'Details are recorded when the execution completes with a visible result.' });
  expect(live.status).toBe(executionStatus.exec_running);

  // Settled: the result's exact reference reads the Card; no metadata query; details only when asked for.
  const settled = fixtureRecording();
  const compact = partOf(await loadExecution({ executionId: EXECUTIONS.settled }, { executor: settled.executor }));
  // Outputs are read only for the outputs view or a selected step.
  expect(reads(settled.calls)).toEqual(['verification.get_execution', 'cards.get_by_ref']);
  expect(compact.status.result).toEqual(executionStatus[EXECUTIONS.settled].result);
  expect(compact.invocations).toBeUndefined();
  expect(compact.publications).toBeUndefined();

  // An execution that ran directly has no queued record: the server answers 404 for progress and outputs.
  const notQueued = { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND', title: 'Verification execution not found', status: 404 };
  const ranDirectly = fixtureRecording((request) => {
    if (request.op === 'verification.list_invocations' || request.op === 'verification.list_publications') return { ok: false, problem: notQueued };
  });
  const direct = partOf(await loadExecution({ executionId: EXECUTIONS.settled, node: 'outputs' }, { executor: ranDirectly.executor }));
  expect(direct.invocations).toBeUndefined();
  expect(direct.publications).toEqual({ state: 'empty', reason: 'This execution ran directly and retains no outputs.' });

  expect(settled.calls[1].request).toEqual({ op: 'cards.get_by_ref', card_ref: VERIFIER });
  expect(compact.details).toBeUndefined();
  const asked = fixtureRecording();
  expect(partOf(await loadExecution({ executionId: EXECUTIONS.settled, details: true }, { executor: asked.executor })).details).toEqual({ state: 'populated', data: executionDetails });
  expect(reads(asked.calls)).toContain('verification.get_execution_details');

  // Unknown, foreign and denied executions end the load with the server's problem and no dependent read; 404 is never "running".
  for (const [problem, state] of [[{ code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND', title: 'Execution not found', status: 404 }, 'error'], [denied, 'denied']] as const) {
    const refused = recording(() => ({ ok: false, problem }));
    expect((await loadExecution({ executionId: 'exec_other', node: 'step:score', producer: { attempt: 1 }, output: 'units', details: true }, { executor: refused.executor })).result).toEqual({ state, problem });
    expect(refused.calls).toHaveLength(1);
  }

  // A refused metadata query reads no Card; progress and outputs stay readable. Metadata not yet visible says so.
  const noQuery = fixtureRecording((request) => (request.op === 'bifrost.query' ? { ok: false, problem: denied } : undefined));
  const partial = partOf(await loadExecution({ executionId: EXECUTIONS.running }, { executor: noQuery.executor }));
  expect(partial.definition).toEqual({ state: 'denied', problem: denied });
  expect(reads(noQuery.calls)).not.toContain('cards.get_by_uid');
  expect(partial.invocations?.state).toBe('populated');
  const unseen = fixtureRecording((request) => (request.op === 'bifrost.query' ? { ok: true, value: { columns: [], rows: [], terminal: terminal(0) } } : undefined));
  expect(partOf(await loadExecution({ executionId: EXECUTIONS.running }, { executor: unseen.executor })).definition).toEqual({ state: 'empty', reason: 'The Verifier this execution runs is not yet visible in retained metadata. Refresh to read it again.' });
  expect(reads(unseen.calls)).not.toContain('cards.get_by_uid');
  // A refused Card or output read is its own part; recorded progress is still read, because it is the only list of steps left to select.
  const noCard = partOf(await loadExecution({ executionId: EXECUTIONS.settled, node: 'outputs' }, { executor: fixtureRecording((request) => (request.op === 'cards.get_by_ref' || request.op === 'verification.list_publications' ? { ok: false, problem: denied } : undefined)).executor }));
  expect([noCard.definition.state, noCard.invocations?.state, noCard.publications?.state]).toEqual(['denied', 'populated', 'denied']);
  const wrongKind = partOf(await loadExecution({ executionId: EXECUTIONS.settled }, { executor: fixtureRecording((request) => (request.op === 'cards.get_by_ref' ? { ok: true, value: exact(agent) } : undefined)).executor }));
  expect(wrongKind.definition).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION' } });

  // One publication is read by its exact producer; without a producer nothing is read. Cursors pass through opaque.
  const output = fixtureRecording();
  const shown = partOf(await loadExecution({ executionId: EXECUTIONS.settled, node: 'step:score', producer: { attempt: 2, item_index: null }, output: 'units', invocations: 'c/1=', publications: 'c/2=' }, { executor: output.executor }));
  expect(output.calls.map((call) => call.request)).toEqual(
    expect.arrayContaining([
      { op: 'verification.get_publication', execution_id: 'exec_settled', step_id: 'score', name: 'units', attempt: 2, item_index: null },
      { op: 'verification.list_invocations', execution_id: 'exec_settled', limit: 200, cursor: 'c/1=' },
      { op: 'verification.list_publications', execution_id: 'exec_settled', limit: 200, cursor: 'c/2=' }
    ])
  );
  expect(shown.publication).toMatchObject({ state: 'populated', data: { kind: 'json', value: { units: 3 }, producer: { step_id: 'score', attempt: 2 } } });
  const unpicked = fixtureRecording();
  await loadExecution({ executionId: EXECUTIONS.settled, node: 'step:score', output: 'units' }, { executor: unpicked.executor });
  expect(reads(unpicked.calls)).not.toContain('verification.get_publication');

  // A session source pages its pinned members in recorded order, summarised by one identity read; a member with no retained execution keeps its row.
  const session = fixtureRecording();
  const members = partOf(await loadExecution({ executionId: EXECUTIONS.session, node: 'input:outcomes' }, { executor: session.executor })).members!;
  expect(session.calls.filter((call) => call.request.op === 'verification.get_execution').map((call) => (call.request as { execution_id: string }).execution_id)).toEqual(['exec_session']);
  const summary = session.calls.filter((call) => call.request.op === 'bifrost.query');
  expect(summary.map((call) => (call.request as { params?: unknown[] }).params)).toEqual([['exec_settled', 'exec_m2', 'exec_gone']]);
  expect(members).toEqual({ offset: 0, total: 3, page: [{ execution_id: 'exec_settled', status: 'completed', verdict: 'failed' }, { execution_id: 'exec_m2', status: 'completed', verdict: 'passed' }, { execution_id: 'exec_gone' }] });
  // A source of 120 pinned members reads one page of fifty at a time, in recorded order, with one summary query per page.
  const crowd = Array.from({ length: 120 }, (_, index) => `exec_member_${index}`);
  const crowded = { ...executionStatus.exec_session, group: { sources: { outcomes: { reference: 'verifiers.ticket-policy.requirements.policy-followed.outcome', execution_ids: crowd } } } };
  for (const [offset, first, size] of [[0, 0, 50], [100, 100, 20], [50, 50, 50]] as const) {
    const paged = fixtureRecording((request) => (request.op === 'verification.get_execution' ? { ok: true, value: crowded } : undefined));
    const read = partOf(await loadExecution({ executionId: EXECUTIONS.session, node: 'input:outcomes', members: offset }, { executor: paged.executor })).members!;
    const summaries = paged.calls.filter((call) => call.request.op === 'bifrost.query').map((call) => (call.request as { params?: unknown[] }).params);
    expect(summaries).toEqual([crowd.slice(first, first + size)]);
    expect([read.offset, read.total, read.page.map((member) => member.execution_id)]).toEqual([first, 120, crowd.slice(first, first + size)]);
  }
  // An ordinary input reads the accepted value of that input alone.
  const accepted = fixtureRecording();
  expect(partOf(await loadExecution({ executionId: EXECUTIONS.settled, node: 'input:ticket' }, { executor: accepted.executor })).inputs).toEqual({ state: 'populated', data: { answer: 'Refund issued' } });
  expect(accepted.calls.find((call) => call.request.op === 'bifrost.query')?.request).toMatchObject({ sql: 'SELECT to_json(inputs) AS inputs FROM bifrost.verification.execution_inputs WHERE execution_id = $1 LIMIT 1', params: ['exec_settled'], max_rows: 1 });

  // Drift: the recorded window, then a bounded history of the same binding up to this result, oldest first; nothing is recomputed.
  const drift = fixtureRecording();
  const context = partOf(await loadExecution({ executionId: EXECUTIONS.drift, node: 'req:latency-stable' }, { executor: drift.executor })).drift;
  // Two reads: the execution's own selected result, then its binding's history bound by that result's finish and thirty rows.
  const queries = drift.calls.map((call) => call.request).filter((request) => request.op === 'bifrost.query') as { params?: unknown[]; max_rows?: number }[];
  expect(queries.map((query) => [query.params, query.max_rows])).toEqual([
    [['exec_drift'], 1],
    [['bind_01', '2026-10-20T11:00:05Z'], 30]
  ]);
  expect(context).toMatchObject({ state: 'populated', data: { window_start: '2026-10-20T10:00:00Z', window_end: '2026-10-20T11:00:00Z' } });
  expect((context?.state === 'populated' ? context.data.history : []).map((point) => [point.execution_id, point.scores])).toEqual([
    ['exec_drift_3', { latency_ms: 0.08, tokens: 0.04, cost: null }],
    ['exec_drift_2', { latency_ms: 0.12, tokens: 0.04, cost: null }],
    ['exec_drift_1', { latency_ms: 0.22, tokens: 0.04, cost: null }],
    ['exec_drift', { latency_ms: 0.31, tokens: 0.04, cost: null }]
  ]);
  // A requirement without a drift judgment reads no history; a refused history query is its own part.
  const plain = fixtureRecording();
  await loadExecution({ executionId: EXECUTIONS.settled, node: 'req:has-answer' }, { executor: plain.executor });
  expect(reads(plain.calls).filter((read) => read.startsWith('query'))).toEqual([]);
  const noHistory = partOf(await loadExecution({ executionId: EXECUTIONS.drift, node: 'req:latency-stable' }, { executor: fixtureRecording((request) => (request.op === 'bifrost.query' ? { ok: false, problem: denied } : undefined)).executor }));
  expect(noHistory.drift).toEqual({ state: 'denied', problem: denied });
  expect(noHistory.status.result?.outcome.requirements[0].detail?.drift).toEqual(driftReport);

  // The catalog input is strict: an unknown field or a zero attempt is refused before any read.
  expect(validatePanel('VerificationExecution', { executionId: 'exec_1', node: 'step:a', producer: { attempt: 1, item_index: 0, iteration_index: null }, output: 'o', details: true })).toMatchObject({ component: 'VerificationExecution' });
  expect(validatePanel('VerificationExecution', { executionId: 'exec_1', producer: { attempt: 0 } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('VerificationExecution', { executionId: 'exec_1', primary: true })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
});

test('execution states mark the declared graph with recorded progress', () => {
  const graph = definitionGraph(specOf('ticket-policy@1.1.0'));
  const invocation = (step_id: string, record: object, attempt = 1, item_index: number | null = null, iteration_index: number | null = null) =>
    ({ speculation: 'none', ...record, producer: { step_id, attempt, item_index, iteration_index } }) as never;
  const ok = { state: 'action', status: 'succeeded' };
  const bad = { state: 'action', status: 'failed' };

  // Running: the last attempt of a retried step counts, a started step runs, the rest wait; nothing is judged.
  const running = executionStates(graph, executionStatus.exec_running, [invocation('read-photo', ok), invocation('score', bad), invocation('score', ok, 2), invocation('classify', { state: 'started' })]);
  expect(running).toEqual({
    'step:read-photo': { value: 'succeeded', dim: false },
    'step:score': { value: 'succeeded', dim: false },
    'step:classify': { value: 'running', dim: false },
    'step:summarise': { value: 'not started', dim: false },
    'req:classified': { value: 'not judged', dim: false },
    'req:policy-followed': { value: 'not judged', dim: false },
    'req:has-answer': { value: 'not judged', dim: false }
  });
  // Settled: the compact result judges requirements; a step with no recorded invocation says so, since a direct run records none, and a started step is not running.
  const settled = executionStates(graph, executionStatus.exec_settled, [invocation('read-photo', { state: 'action', status: 'skipped' }), invocation('classify', { state: 'started' })]);
  expect(settled).toMatchObject({
    'step:read-photo': { value: 'skipped' },
    'step:score': { value: 'not recorded', dim: true },
    'step:classify': { value: 'not finished', dim: true },
    'req:classified': { value: 'passed' },
    'req:policy-followed': { value: 'failed' }
  });
  // Before a result is visible a recorded requirement attempt is the judgment shown.
  expect(executionStates(graph, executionStatus.exec_running, [invocation('policy-followed', { state: 'requirement', outcome: 'inconclusive' })])['req:policy-followed']).toEqual({ value: 'inconclusive' });
  // Fan-out and repetition stay one node: mixed items count failures; a discarded speculative step recedes.
  const fanned = executionStates(graph, executionStatus.exec_running, [
    invocation('score', ok, 1, 0, 0),
    invocation('score', bad, 1, 1, 0),
    invocation('score', ok, 1, 1, 1),
    invocation('score', bad, 1, 2, 0),
    invocation('classify', { ...ok, speculation: 'discarded' })
  ]);
  expect(fanned['step:score']).toEqual({ value: 'failed', word: '2 of 4 failed', dim: false });
  expect(fanned['step:classify']).toEqual({ value: 'succeeded', dim: true });
});

test('a code review report reads as findings with retained excerpts and GitHub placement, its severity apart from the verdict', async () => {
  // Setup: `exec_reviewed` failed; its `review` step delivered a two-finding report the server selected, one finding placed inline with a suggestion and one refused as out of range.
  const onaction = vi.fn();
  const reads = fixtureRecording();
  const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report' }, { executor: reads.executor })), onaction });
  // The report opens on demand with completed details; no feedback is read until a finding is open.
  expect(ops(reads.calls)).toContain('verification.get_execution_details');
  expect(ops(reads.calls)).not.toContain('verification.get_finding_feedback');

  const report = within(view.container).getByRole('region', { name: 'Code review report' });
  expect(report).toHaveTextContent(reviewReport.summary);
  expect([...report.querySelectorAll('[data-count]')].map((each) => [each.getAttribute('data-count'), each.querySelector('b')?.textContent])).toEqual([
    ['critical', '0'],
    ['high', '1'],
    ['medium', '0'],
    ['low', '1']
  ]);
  expect(report.querySelector('[data-coverage]')).toHaveAttribute('data-coverage', 'incomplete');
  expect(report).toHaveTextContent('tests/ was not read');
  expect(report).toHaveTextContent('steps.review.output · code_review v1');
  // Severity is a finding's; the verdict stays the authored requirement's.
  expect(view.container.querySelector('[data-verdict]')).toHaveAttribute('data-verdict', 'failed');

  // A location excerpt is cut from the retained source the server placed it in: its line, two either side, the anchored line marked.
  const found = report.querySelector('[data-finding="refund-window"]') as HTMLDetailsElement;
  const location = found.querySelector('[data-anchor="location:src/refund.py:3"]') as HTMLElement;
  expect([...location.querySelectorAll('.ln')].map((line) => [line.querySelector('.no')?.textContent, line.getAttribute('data-mark')])).toEqual([
    ['1', null],
    ['2', null],
    ['3', 'hit'],
    ['4', null],
    ['5', null]
  ]);
  expect(location).toHaveTextContent('window = 31');
  expect(location).toHaveTextContent('steps.read.output/files/src~1refund.py');
  expect(location.querySelector('[data-language-label]')).toHaveTextContent('Python');
  // The server says whether each anchor is on a changed line or context outside the change.
  expect(location.querySelector('[data-anchor-placement]')).toHaveTextContent('changed line');
  expect(found.querySelector('[data-anchor^="evidence:"] [data-anchor-placement]')).toHaveTextContent('context');
  expect(location.querySelector('pre')).toHaveAttribute('data-language', 'python');
  // The unapplied suggestion shows the current lines beside the replacement, and never claims it was applied.
  const suggestion = found.querySelector('[data-suggestion]') as HTMLElement;
  expect(suggestion).toHaveTextContent('Unapplied suggestion replaces src/refund.py:3');
  expect(within(suggestion).getByLabelText('Current lines')).toHaveTextContent('window = 31');
  expect(within(suggestion).getByLabelText('Suggested replacement')).toHaveTextContent('window = 30');
  expect(found.querySelector('[data-on-github]')).toHaveAttribute('data-on-github', 'inline');
  expect(found.querySelector('[data-on-github]')).toHaveTextContent('with the suggested replacement as a GitHub suggestion');

  // A refused anchor keeps the server's reason and is never moved to another line.
  const refused = report.querySelector('[data-finding="docstring"]') as HTMLElement;
  expect(refused.querySelector('[data-no-excerpt]')).toHaveTextContent('anchor_out_of_range');
  expect(refused.querySelector('.ln')).toBeNull();
  expect(refused.querySelector('[data-on-github]')).toHaveAttribute('data-on-github', 'refused');

  // Opening a finding puts it in the link; the producer step opens with the finding to return to.
  found.open = true;
  await fireEvent(found, new Event('toggle'));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.select', input: { node: 'report', finding: 'refund-window' } });
  await view.rerender({ ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'refund-window' }, { executor: fixtureExecutor })), onaction });
  await fireEvent.click(within(view.container).getByRole('button', { name: 'Producer step · review' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.select', input: { node: 'step:review', finding: 'refund-window' } });
  await view.rerender({ ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'step:review', finding: 'refund-window' }, { executor: fixtureExecutor })), onaction });
  await fireEvent.click(within(view.container).getByRole('button', { name: 'Back to finding refund-window' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.select', input: { node: 'report', finding: 'refund-window' } });
});

test('an unknown finding in the link opens nothing in its place and reads no feedback', async () => {
  const reads = fixtureRecording();
  const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'no-such-finding' }, { executor: reads.executor })) });
  expect(ops(reads.calls)).not.toContain('verification.get_finding_feedback');
  expect(view.container.querySelector('[data-finding-missing]')).toHaveTextContent('Finding no-such-finding is not in this report. No other finding was opened in its place.');
  expect([...view.container.querySelectorAll('details[data-finding]')].filter((each) => (each as HTMLDetailsElement).open)).toHaveLength(0);
});

test('an open finding reads its feedback as soon as its report details arrive, not after unrelated reads', async () => {
  // Setup: every read after the status waits until the test answers it, so which reads have started is observable.
  const held: { op: string; answer: () => void }[] = [];
  let holding = true;
  const reads = recording(async (request) => {
    if (holding && request.op !== 'verification.get_execution') await new Promise<void>((answer) => held.push({ op: request.op, answer }));
    return (await fixtureExecutor.run([request]))[0];
  });
  const input = { executionId: EXECUTIONS.reviewed, node: 'report', finding: 'refund-window' } as const;
  const loading = loadExecution(input, { executor: reads.executor });
  const waiting = (op: string) => held.find((read) => read.op === op);
  await vi.waitFor(() => expect(waiting('verification.get_execution_details') && waiting('cards.get_by_ref')).toBeTruthy());

  // Only the details are answered; the Verifier definition stays unanswered.
  waiting('verification.get_execution_details')?.answer();
  await vi.waitFor(() => expect(ops(reads.calls)).toContain('verification.get_finding_feedback'));
  expect(ops(reads.calls)).not.toContain('verification.list_invocations');

  holding = false;
  for (const read of held) read.answer();
  const loaded = await loading;
  expect(loaded.result).toMatchObject({ state: 'populated', data: { feedback: { state: 'populated' } } });
  // The same reads as an unheld load: one feedback read of the exact finding, nothing added.
  const unheld = fixtureRecording();
  await loadExecution(input, { executor: unheld.executor });
  expect(ops(reads.calls).toSorted()).toEqual(ops(unheld.calls).toSorted());
  expect(reads.calls.map((call) => call.request).filter((request) => request.op === 'verification.get_finding_feedback')).toEqual([
    { op: 'verification.get_finding_feedback', execution_id: 'exec_reviewed', step: 'review', finding: 'refund-window' }
  ]);
});

test('each review inspection state the server returns reads as itself, never as a report', async () => {
  const states: [CardTypes.ReviewInspection | null, string][] = [
    [null, 'none'],
    [{ state: 'no_retained_envelope' }, 'no_retained_envelope'],
    [{ state: 'invalid', source: { step: 'review', item: null }, reason: 'version_unsupported', message: 'version 2 is not supported.' }, 'invalid'],
    [{ state: 'ambiguous', candidates: 2, sources: [{ step: 'review', item: 0 }, { step: 'review', item: 1 }] }, 'ambiguous'],
    [{ state: 'unavailable', reason: 'definition_unavailable' }, 'unavailable'],
    [{ state: 'selected', source: { step: 'gone', item: null }, findings: [] }, 'uncaptured']
  ];
  for (const [review, state] of states) {
    const executor = fixtureRecording((request) => (request.op === 'verification.get_execution_details' ? { ok: true, value: { ...reviewedDetails, review } } : undefined)).executor;
    const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report' }, { executor })) });
    const report = within(view.container).getByRole('region', { name: 'Code review report' });
    expect(report.querySelector('[data-report-state]')).toHaveAttribute('data-report-state', state);
    expect(report.querySelector('[data-report-summary]')).toBeNull();
    expect(view.container.querySelector('[data-verdict]')).toHaveAttribute('data-verdict', 'failed');
    if (state === 'ambiguous') expect(within(report).getAllByRole('button').map((each) => each.textContent)).toEqual(['steps.review.output[0]', 'steps.review.output[1]']);
    view.unmount();
  }
});

test('finding feedback saves one assessment of the exact finding, refuses a stale or unpermitted save and keeps what was typed', async () => {
  // Setup: the reader saved `correct` at revision 2 on `refund-window`; another reviewer found it not actionable.
  const onaction = vi.fn();
  const sent = () => onaction.mock.lastCall?.[0];
  const actions = reactive<Record<string, ActionState>>({});
  const reads = fixtureRecording();
  const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'refund-window' }, { executor: reads.executor })), onaction, actions });
  expect(reads.calls.map((call) => call.request).filter((request) => request.op === 'verification.get_finding_feedback')).toEqual([
    { op: 'verification.get_finding_feedback', execution_id: 'exec_reviewed', step: 'review', finding: 'refund-window' }
  ]);
  const feedback = view.container.querySelector('[data-finding="refund-window"] [data-feedback]') as HTMLElement;
  expect(feedback.querySelector('[data-feedback-assessment]')).toHaveTextContent('Correct');
  expect(feedback).toHaveTextContent('revision 2');
  expect(feedback.querySelector('[data-feedback-note]')).toHaveTextContent('Policy doc says 30.');
  expect(feedback.querySelector('[data-feedback-target]')).toHaveTextContent('exec_reviewed · steps.review.output · refund-window');
  expect(feedback.querySelector('[data-feedback-others]')).toHaveTextContent('Not actionable');
  expect(feedback.querySelector('[data-feedback-others]')).toHaveTextContent('user usr_lead · revision 1');

  // Changing it sends the exact target, the choice, the trimmed note and the revision read.
  await fireEvent.click(within(feedback).getByRole('button', { name: 'Change feedback' }));
  await fireEvent.click(within(feedback).getByRole('radio', { name: 'Incorrect' }));
  await fireEvent.input(within(feedback).getByRole('textbox', { name: /Note/ }), { target: { value: '  31 is the grace day.  ' } });
  await fireEvent.click(within(feedback).getByRole('button', { name: 'Submit feedback' }));
  const intent = { name: 'finding.feedback', input: { execution_id: 'exec_reviewed', target: { step: 'review', finding: 'refund-window' }, assessment: 'incorrect', note: '31 is the grace day.', expected_revision: 2 } };
  expect(sent()).toEqual(intent);
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());
  expect(catalog.components.VerificationExecution.emits.find((action) => action.name === 'finding.feedback')?.completion).toBe('host-action');
  expect(validateIntent('VerificationExecution', { ...intent, input: { ...intent.input, assessment: 'maybe' } })).toHaveProperty('code');
  expect(validateIntent('VerificationExecution', { ...intent, input: { ...intent.input, note: 'x'.repeat(2001) } })).toHaveProperty('code');

  // While pending nothing is sent again; a stale refusal keeps the form and the typed note.
  actions['finding.feedback'] = { state: 'pending' };
  await tick();
  expect(within(feedback).getByRole('button', { name: /Submitting feedback/ })).toBeDisabled();
  const sends = onaction.mock.calls.length;
  await fireEvent.submit(feedback.querySelector('form') as HTMLFormElement);
  expect(onaction.mock.calls).toHaveLength(sends);
  actions['finding.feedback'] = { state: 'error', problem: { code: 'WYRD_VERIFICATION_409_FEEDBACK_CONFLICT', title: 'Your feedback on this finding changed since you read it.' } };
  await tick();
  expect(within(feedback).getByRole('textbox', { name: /Note/ })).toHaveValue('  31 is the grace day.  ');
  expect(within(feedback).getByRole('radio', { name: 'Incorrect' })).toBeChecked();
  expect(feedback).toHaveTextContent('WYRD_VERIFICATION_409_FEEDBACK_CONFLICT');

  // A save closes the form onto the stored assessment.
  await fireEvent.click(within(feedback).getByRole('button', { name: 'Submit feedback' }));
  expect(sent()).toEqual(intent);
  actions['finding.feedback'] = { state: 'pending' };
  await tick();
  actions['finding.feedback'] = { state: 'success', message: 'Feedback saved (revision 3). It is not sent to GitHub.' };
  await tick();
  await tick();
  expect(feedback.querySelector('form')).toBeNull();
  expect(feedback).toHaveTextContent('Feedback saved (revision 3)');

  // Denied: the feedback stays readable and no control offers to save.
  actions['finding.feedback'] = { state: 'denied', problem: denied };
  await tick();
  expect(within(feedback).queryByRole('button', { name: 'Change feedback' })).toBeNull();
  expect(feedback.querySelector('[data-feedback-readonly]')).toHaveTextContent('saving feedback needs executions:write');
  view.unmount();

  // With no assessment of the reader's, a choice is required before anything is sent.
  const fresh = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'docstring' }, { executor: fixtureExecutor })), onaction });
  const form = fresh.container.querySelector('[data-finding="docstring"] [data-feedback-form]') as HTMLFormElement;
  const before = onaction.mock.calls.length;
  await fireEvent.click(within(form).getByRole('button', { name: 'Submit feedback' }));
  expect(onaction.mock.calls).toHaveLength(before);
  expect(within(form).getByRole('alert')).toHaveTextContent('Choose an assessment before submitting.');
  expect(within(form).getByRole('radio', { name: 'Correct' })).toHaveFocus();
});

test('finding feedback continues other reviewers from the server cursor for the same finding only', async () => {
  // Setup: the server answers a first page of other reviewers with a cursor, and the page after it for that cursor.
  const first = { ...findingFeedback, next_cursor: 'others/1' } as CardTypes.FindingFeedbackPage;
  const later = { ...findingFeedback, others: [{ ...findingFeedback.others[0], author: { principal_kind: 'user', principal_id: 'usr_late' } }], next_cursor: null } as CardTypes.FindingFeedbackPage;
  const answer = (request: WireRequest): WireResult | undefined =>
    request.op === 'verification.get_finding_feedback' && request.finding === 'refund-window' ? { ok: true, value: request.cursor === 'others/1' ? later : first } : undefined;
  const onaction = vi.fn();
  const reads = fixtureRecording(answer);
  const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'refund-window' }, { executor: reads.executor })), onaction });
  const feedback = view.container.querySelector('[data-finding="refund-window"] [data-feedback]') as HTMLElement;
  expect(feedback.querySelector('[data-feedback-others]')).toHaveTextContent('Other reviewers · 1+');

  // The next page is a host navigation carrying only the server's cursor; the catalog accepts it.
  await fireEvent.click(within(feedback).getByRole('button', { name: 'Next page of other reviewers' }));
  expect(onaction.mock.lastCall?.[0]).toEqual({ name: 'execution.page', input: { feedback: 'others/1' } });
  expect(validateIntent('VerificationExecution', onaction.mock.lastCall?.[0])).toEqual(onaction.mock.lastCall?.[0]);
  view.unmount();

  // Reading with that cursor asks for the same exact finding once and shows the later reviewer beside the reader's own assessment.
  const next = fixtureRecording(answer);
  const paged = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'refund-window', feedback: 'others/1' }, { executor: next.executor })), onaction });
  expect(next.calls.map((call) => call.request).filter((request) => request.op === 'verification.get_finding_feedback')).toEqual([
    { op: 'verification.get_finding_feedback', execution_id: 'exec_reviewed', step: 'review', finding: 'refund-window', cursor: 'others/1' }
  ]);
  const shown = paged.container.querySelector('[data-finding="refund-window"] [data-feedback]') as HTMLElement;
  expect(shown.querySelector('[data-feedback-others]')).toHaveTextContent('user usr_late');
  expect(shown.querySelector('[data-feedback-assessment]')).toHaveTextContent('Correct');
  expect(within(shown).queryByRole('button', { name: 'Next page of other reviewers' })).toBeNull();
  paged.unmount();

  // An unknown finding reads no feedback, cursor or not.
  const unknown = fixtureRecording(answer);
  await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'missing', feedback: 'others/1' }, { executor: unknown.executor });
  expect(ops(unknown.calls)).not.toContain('verification.get_finding_feedback');
});

test('a finding feedback note is bounded by Unicode scalar values, not UTF-16 units', async () => {
  // Setup: no assessment of the reader's on `docstring` yet.
  const onaction = vi.fn();
  const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.reviewed, node: 'report', finding: 'docstring' }, { executor: fixtureExecutor })), onaction });
  const form = view.container.querySelector('[data-finding="docstring"] [data-feedback-form]') as HTMLFormElement;
  const note = within(form).getByRole('textbox', { name: /Note/ });
  expect(note).not.toHaveAttribute('maxlength');
  await fireEvent.click(within(form).getByRole('radio', { name: 'Correct' }));

  // 2,000 astral characters are 4,000 UTF-16 units and still within the bound; they are sent whole.
  const astral = '\u{1F600}'.repeat(2000);
  await fireEvent.input(note, { target: { value: astral } });
  expect(within(form).queryByRole('alert')).toBeNull();
  await fireEvent.click(within(form).getByRole('button', { name: 'Submit feedback' }));
  expect(onaction.mock.lastCall?.[0].input.note).toBe(astral);
  expect(validateIntent('VerificationExecution', onaction.mock.lastCall?.[0])).toEqual(onaction.mock.lastCall?.[0]);

  // One more is refused before anything is sent, and the typed note stays.
  const sends = onaction.mock.calls.length;
  await fireEvent.input(note, { target: { value: `${astral}\u{1F600}` } });
  expect(within(form).getByRole('alert')).toHaveTextContent('The note is 2001 characters; the server keeps at most 2000.');
  await fireEvent.click(within(form).getByRole('button', { name: 'Submit feedback' }));
  expect(onaction.mock.calls).toHaveLength(sends);
  expect(note).toHaveValue(`${astral}\u{1F600}`);
  view.unmount();
});

test('a code block renders its source text exactly, highlighted, numbered or plain', () => {
  const source = 'def f(x):\n    return "a<b>"  # c\n\nend = 1';
  for (const props of [{ language: 'python' as const }, { language: 'text' as const }]) {
    const shown = render(Code, { text: source, ...props });
    expect(shown.container.querySelector('pre')?.textContent).toBe(source);
    shown.unmount();
  }
  // With a gutter, each line keeps its own text; numbers are presentation outside the source.
  const shown = render(Code, { text: source, language: 'python', gutter: source.split('\n').map((_, index) => ({ no: index + 1 })) });
  const lines = [...shown.container.querySelectorAll('.ln')].map((line) => [...line.childNodes].filter((node) => !(node as HTMLElement).classList?.contains('no')).map((node) => node.textContent).join(''));
  expect(lines.join('')).toBe(source);
  expect(lines).toEqual(['def f(x):\n', '    return "a<b>"  # c\n', '\n', 'end = 1']);
  expect(shown.container.querySelector('script, b')).toBeNull();
});

test('the shared highlighter keeps source text exactly and falls back to plain lines', () => {
  const source = 'def f(x):\n    return "a<b>" # c\n';
  const lines = tokenize(source, 'python');
  expect(lines.map((line) => line.map((token) => token.text).join('')).join('\n')).toBe(source);
  expect(lines.flat().some((token) => token.role === 'keyword')).toBe(true);
  expect(tokenize(source, 'text')).toEqual(source.split('\n').map((text) => [{ text, role: '' }]));
  const long = 'x'.repeat(65_537);
  expect(tokenize(long, 'python')).toEqual([[{ text: long, role: '' }]]);
  expect([languageOfPath('src/refund.py'), languageOfPath('web/app.tsx'), languageOfPath('Makefile'), languageOf('YML'), languageOf('cobol')]).toEqual(['python', 'tsx', 'text', 'yaml', 'text']);
});

test('execution inspector shows recorded state, judgments and outputs as separate facts', async () => {
  const onaction = vi.fn();
  const load = (input: Parameters<typeof loadExecution>[0], executor: Executor = fixtureExecutor) => loadExecution(input, { executor });
  const settled = await load({ executionId: EXECUTIONS.settled });
  const shown = render(VerificationExecution, { ...settled, onaction });
  await waitFor(() => expect(shown.container.querySelector('[data-node="step:score"]')).toBeInTheDocument());
  const node = (key: string) => shown.container.querySelector(`[data-node="${key}"]`) as HTMLElement;
  const positions = () => [...shown.container.querySelectorAll<HTMLElement>('.svelte-flow__node')].map((each) => each.style.transform);
  const viewport = () => (shown.container.querySelector('.svelte-flow__viewport') as HTMLElement).style.transform;
  const sent = () => onaction.mock.lastCall?.[0];

  // A judged execution opens on its first failed requirement; the loader says which selection it shows.
  expect(settled.input).toEqual({ executionId: 'exec_settled', node: 'req:policy-followed' });
  expect(node('req:policy-followed')).toHaveAttribute('aria-pressed', 'true');
  expect((await load({ executionId: EXECUTIONS.settled, node: 'none' })).input.node).toBe('none');
  expect((await load({ executionId: EXECUTIONS.running })).input.node).toBeUndefined();
  await fireEvent.click(shown.container.querySelector('.svelte-flow__pane') as Element);
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'none' } });
  expect(within(shown.container).getByRole('region', { name: 'Inspector' })).toBeInTheDocument();

  // Lifecycle status and verdict are separate facts, each a word; the count is what the result records.
  const head = within(shown.container).getByRole('region', { name: 'Execution' });
  expect(head.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', 'completed');
  expect(head.querySelector('[data-verdict]')).toHaveAttribute('data-verdict', 'failed');
  expect(head).toHaveTextContent('3 of 3 requirements');
  expect(head).toHaveTextContent('ticket-policy@1.1.0');
  expect(within(head).queryByRole('button', { name: /Cancel execution/ })).toBeNull();

  // The declared nodes, each with room for its recorded word and glyph beside the id; the definition alone is laid out narrower.
  const declaredGraph = definitionGraph(specOf('ticket-policy@1.1.0'));
  const [bare, roomy] = [layoutDefinition(declaredGraph), layoutDefinition(declaredGraph, STATE_ROOM)];
  expect(roomy.nodes.map((each) => [each.key, each.height])).toEqual(bare.nodes.map((each) => [each.key, each.height]));
  for (const [index, each] of roomy.nodes.entries()) expect(each.width - bare.nodes[index].width, each.key).toBeGreaterThanOrEqual(0);
  expect(roomy.width).toBeGreaterThan(bare.width);
  expect(node('req:policy-followed').querySelector('[data-status]')).toHaveTextContent('✕failed');
  expect(shown.container).toHaveTextContent('Declared dependencies, marked with recorded state.');

  // Selecting a node is a host action carrying the whole shareable selection, and shows at once.
  await fireEvent.click(node('step:score'));
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'step:score' } });
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());
  // The host reloads with the selection, which reads the outputs.
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'step:score' })), onaction });
  const step = () => within(shown.container).getByRole('region', { name: 'Step score' });
  expect(node('step:score').querySelector('[data-status]')).toHaveTextContent('✓succeeded');
  // Every recorded invocation attempt is listed; the latest is shown until one is chosen.
  const attempts = () => within(step()).getAllByRole('radio');
  expect(attempts().map((each) => [each.textContent, each.getAttribute('aria-checked')])).toEqual([['attempt 1 · failed', 'false'], ['attempt 2 · succeeded', 'true']]);
  expect(step()).toHaveTextContent('units');
  await fireEvent.click(attempts()[0]);
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'step:score', producer: { item_index: null, iteration_index: null, attempt: 1 } } });
  expect(step().querySelector('[data-producer]')).toHaveAttribute('data-producer', 'attempt 1');
  expect(step()).toHaveTextContent('timed out');
  expect(step()).toHaveTextContent('This invocation retained no output.');
  expect(positions().length).toBeGreaterThan(0);

  // Refresh with the selection in the input: the exact attempt and output survive, and neither layout nor viewport moves.
  const before = [positions(), viewport()];
  const picked = { executionId: EXECUTIONS.settled, node: 'step:score', producer: { attempt: 2, item_index: null, iteration_index: null }, output: 'units' };
  await shown.rerender({ ...(await load(picked)), onaction });
  expect(node('step:score')).toHaveAttribute('aria-pressed', 'true');
  expect(attempts().map((each) => each.getAttribute('aria-checked'))).toEqual(['false', 'true']);
  expect(step().querySelector('[data-preview="units"] pre')?.textContent).toBe('{\n  "units": 3\n}');
  expect([positions(), viewport()]).toEqual(before);
  // A newer status on refresh changes the marks only.
  await shown.rerender({ ...(await load(picked, fixtureRecording((request) => (request.op === 'verification.list_invocations' ? { ok: true, value: { execution_id: 'exec_settled', history: { acknowledged: 0, pending: 2, failed: 0 }, status: 'completed', items: [], next_cursor: 'next/1' } as never } : undefined)).executor)), onaction });
  expect(node('step:score').querySelector('[data-status]')).toHaveTextContent('not recorded');
  expect([positions(), viewport()]).toEqual(before);
  expect(shown.container.querySelector('[data-part="history"]')).toHaveTextContent('2 history events are not yet retained');
  await fireEvent.click(within(shown.container).getByRole('button', { name: 'Next page of recorded progress' }));
  expect(sent()).toEqual({ name: 'execution.page', input: { invocations: 'next/1' } });
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());

  // Previews are inert: markup in a JSON value is text, a directory is its manifest, and a file leaves only through the host.
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'step:read-photo', producer: { attempt: 1 }, output: 'text' })), onaction });
  expect(shown.container.querySelector('[data-preview="text"] pre')?.textContent).toContain('<script>alert(1)</script>');
  expect(shown.container.querySelector('[data-preview] script, [data-preview] iframe, [data-preview] a')).toBeNull();
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'step:summarise', producer: { attempt: 1 }, output: 'tree' })), onaction });
  const files = within(shown.container).getByRole('region', { name: 'Files of tree' });
  expect(cells(files)).toEqual([['a.md', '4 B', '9f86d081…00a08', 'Download'], ['nested/b.md', '2.0 KiB', '9f86d081…00a08', 'Download']]);
  await fireEvent.click(within(files).getAllByRole('button', { name: 'Download' })[1]);
  expect(sent()).toEqual({ name: 'publication.download', input: { step_id: 'summarise', name: 'tree', producer: { item_index: null, iteration_index: null, attempt: 1 }, path: 'nested/b.md' } });
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());

  // Every retained output is a peer with its producer; none is the step's or the execution's primary result.
  await fireEvent.click(within(shown.container).getByRole('button', { name: 'All retained outputs' }));
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'outputs' } });
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'outputs' })), onaction });
  const all = within(shown.container).getByRole('region', { name: 'Retained outputs' });
  expect(cells(all)).toEqual([['text', 'read-photo', 'attempt 1', 'json', '—'], ['units', 'score', 'attempt 2', 'json', '—'], ['report', 'summarise', 'attempt 1', 'file', '—'], ['tree', 'summarise', 'attempt 1', 'directory', '—']]);
  expect(shown.container.textContent).not.toMatch(/primary|final output|report output/i);
  await fireEvent.click(within(all).getByRole('button', { name: 'units' }));
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'step:score', producer: { item_index: null, iteration_index: null, attempt: 2 }, output: 'units' } });

  // A requirement shows the recorded judgment: outcome, reason, actual value, evidence locators and data; details only once loaded.
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'req:policy-followed' })), onaction });
  const requirement = () => within(shown.container).getByRole('region', { name: 'Requirement policy-followed' });
  expect(requirement().querySelector('[data-outcome]')).toHaveAttribute('data-outcome', 'failed');
  expect(requirement()).toHaveTextContent('policy-followed did not hold');
  expect(requirement()).toHaveTextContent('ticket kind: lines start: 4 end: 9');
  expect(requirement().querySelector('.judgment')).toHaveTextContent('Data { "label": "refund" }');
  expect(requirement().querySelector('[data-details]')).toBeNull();
  // The check names an Agent Card as its judge, so the requirement links to that exact Card; an assert check has no judge to open.
  await fireEvent.click(within(requirement()).getByRole('button', { name: `${AGENT.name}@${AGENT.version}` }));
  expect(sent()).toEqual({ name: 'card.open', input: { card_ref: AGENT } });
  await fireEvent.click(within(shown.container).getByRole('button', { name: 'Load completed details' }));
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'req:policy-followed', details: true } });
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'req:policy-followed', details: true })), onaction });
  expect(requirement().querySelector('[data-details]')).toHaveTextContent('operator: is_non_empty');
  // Refused details leave the compact judgment in place.
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'req:policy-followed', details: true }, fixtureRecording((request) => (request.op === 'verification.get_execution_details' ? { ok: false, problem: denied } : undefined)).executor)), onaction });
  expect(shown.container.querySelector('[data-part="Completed details"]')).toHaveTextContent(denied.code);
  expect(requirement()).toHaveTextContent('policy-followed did not hold');
  shown.unmount();

  // Running: nothing is judged, the in-flight step says running, and Cancel is one host action that cannot be sent twice.
  const actions = reactive<Record<string, { state: 'pending' }>>({});
  const running = render(VerificationExecution, { ...(await load({ executionId: EXECUTIONS.running, node: 'req:has-answer', details: true })), onaction, actions });
  await waitFor(() => expect(running.container.querySelector('[data-node="step:classify"]')).toBeInTheDocument());
  expect(running.container.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', 'running');
  expect(running.container.querySelector('[data-verdict]')).toHaveTextContent('none while running');
  expect(running.container).toHaveTextContent('0 of 3 requirements');
  expect(running.container.querySelector('[data-node="step:classify"] [data-status]')).toHaveTextContent('●running');
  expect(within(running.container).getByRole('region', { name: 'Requirement has-answer' })).toHaveTextContent('Not judged yet.');
  expect(running.container.querySelector('[data-part="Completed details"]')).toHaveTextContent('Details are recorded when the execution completes with a visible result.');
  const cancel = within(running.container).getByRole('button', { name: /Cancel execution/ });
  await fireEvent.click(cancel);
  expect(sent()).toEqual({ name: 'execution.cancel', input: { execution_id: 'exec_running' } });
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());
  expect(catalog.components.VerificationExecution.emits.find((action) => action.name === 'execution.cancel')?.completion).toBe('host-action');
  actions['execution.cancel'] = { state: 'pending' };
  await tick();
  expect(cancel).toBeDisabled();
  const sends = onaction.mock.calls.length;
  await fireEvent.click(cancel);
  expect(onaction.mock.calls).toHaveLength(sends);
  running.unmount();

  // A refused definition explains itself and keeps the status, verdict and outputs that are readable.
  const noGraph = render(VerificationExecution, { ...(await load({ executionId: EXECUTIONS.settled, node: 'outputs' }, fixtureRecording((request) => (request.op === 'cards.get_by_ref' ? { ok: false, problem: denied } : undefined)).executor)), onaction });
  expect(noGraph.container.querySelector('[data-node]')).toBeNull();
  expect(noGraph.container.querySelector('[data-part="Verifier definition"]')).toHaveTextContent(denied.code);
  expect(noGraph.container.querySelector('[data-verdict]')).toHaveAttribute('data-verdict', 'failed');
  expect(within(noGraph.container).getByRole('region', { name: 'Retained outputs' }).querySelectorAll('tbody tr')).toHaveLength(4);
  noGraph.unmount();

  // Session: the pinned members of one source in recorded order, each opened as its own execution; an unreadable member keeps its row.
  const session = render(VerificationExecution, { ...(await load({ executionId: EXECUTIONS.session, node: 'input:outcomes' })), onaction });
  const members = within(session.container).getByRole('list', { name: 'Members of outcomes' });
  expect([...members.querySelectorAll('li')].map((row) => row.textContent?.replace(/\s+/g, ' ').trim())).toEqual([
    expect.stringMatching(/^exec_settled .*completed .*failed$/i),
    expect.stringMatching(/^exec_m2 .*completed .*passed$/i),
    'exec_gone no retained execution'
  ]);
  expect(within(session.container).queryByRole('button', { name: 'Next members' })).toBeNull();
  expect(session.container).toHaveTextContent('session-42');
  await fireEvent.click(within(members).getByRole('button', { name: 'exec_m2' }));
  expect(sent()).toEqual({ name: 'execution.open', input: { execution_id: 'exec_m2' } });
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());
  session.unmount();
  // A source past fifty members shows its page's place and pages through the URL-owned offset.
  const crowd = Array.from({ length: 120 }, (_, index) => `exec_member_${index}`);
  const crowded = { ...executionStatus.exec_session, group: { sources: { outcomes: { reference: 'verifiers.ticket-policy.requirements.policy-followed.outcome', execution_ids: crowd } } } };
  const paged = render(VerificationExecution, { ...(await load({ executionId: EXECUTIONS.session, node: 'input:outcomes', members: 50 }, fixtureRecording((request) => (request.op === 'verification.get_execution' ? { ok: true, value: crowded } : undefined)).executor)), onaction });
  expect(within(paged.container).getByRole('list', { name: 'Members of outcomes' })).toHaveAttribute('start', '51');
  expect(paged.container).toHaveTextContent('Members 51–100 of 120');
  await fireEvent.click(within(paged.container).getByRole('button', { name: 'Next members' }));
  expect(sent()).toEqual({ name: 'execution.page', input: { members: 100 } });
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());
  await fireEvent.click(within(paged.container).getByRole('button', { name: 'Previous members' }));
  expect(sent()).toEqual({ name: 'execution.page', input: { members: 0 } });
  paged.unmount();

  // Drift: method, recorded window, every feature with its recorded score and threshold, drifted first; an absent score stays absent.
  const drift = render(VerificationExecution, { ...(await load({ executionId: EXECUTIONS.drift, node: 'req:latency-stable' })), onaction });
  const table = within(drift.container).getByRole('region', { name: 'Drift features' });
  expect([...table.querySelectorAll('tbody tr')].map((row) => [row.getAttribute('data-feature'), ...[...row.querySelectorAll('td')].slice(1, 4).map((cell) => cell.textContent?.trim())])).toEqual([
    ['latency_ms', '✕drift', '0.31', '0.25'],
    ['cost', '?inconclusive', '—', '—'],
    ['tokens', '✓no drift', '0.04', '0.25']
  ]);
  const spark = table.querySelector('[data-feature="latency_ms"] svg') as SVGElement;
  expect(spark).toHaveAttribute('aria-label', 'latency_ms: 4 recorded scores, this window marked');
  expect(spark.querySelectorAll('.threshold, .current')).toHaveLength(2);
  expect(table.querySelector('[data-feature="cost"] svg')).toBeNull();
  expect(drift.container.querySelector('[data-drift]')).toHaveTextContent('Psi');
  expect(drift.container.querySelector('[data-drift]')).toHaveTextContent('2026-10-20T10:00:00Z → 2026-10-20T11:00:00Z');
  drift.unmount();

  // Whole-read states: a refused or unknown execution shows the server's problem and nothing else; loading names the execution.
  for (const state of ['denied', 'error'] as const) {
    const refused = render(VerificationExecution, await load({ executionId: EXECUTIONS.settled }, stateExecutors[state]));
    expect(refused.container).toHaveTextContent((refused.container.querySelector('code') as HTMLElement).textContent as string);
    expect(refused.container.querySelector('[data-execution-status], [data-node]')).toBeNull();
    refused.unmount();
  }
  expect(render(VerificationExecution, { input: { executionId: 'exec_x' }, result: { state: 'loading' } }).container).toHaveTextContent('Loading execution exec_x');
});


test('TASK-006: a waiting execution shows each reached approval occurrence and decides only the exact one', async () => {
  // Setup: `exec_approval` waits for its `eval_report` input, which its `compare` step reports waiting for, while `audit` runs; `release` fanned out to two approval occurrences and `review` repeated twice. Its Verifier definition is refused.
  const onaction = vi.fn();
  const sent = () => onaction.mock.lastCall?.[0];
  const actions = reactive<Record<string, ActionState>>({});
  const blind = fixtureRecording((request) => (request.op === 'cards.get_by_uid' || request.op === 'cards.get_by_ref' ? { ok: false, problem: denied } : undefined)).executor;
  const load = (node?: string) => loadExecution({ executionId: EXECUTIONS.approval, ...(node ? { node } : {}) }, { executor: blind });
  const view = render(VerificationExecution, { ...(await load()), onaction, actions });

  // Waiting is a status without a verdict; as in the mock, tags beside it name the missing input apart from the pending approvals.
  const head = within(view.container).getByRole('region', { name: 'Execution' });
  expect(head.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', 'waiting');
  expect(head.querySelector('[data-verdict]')).toHaveTextContent('none while running');
  expect(head.querySelector('[data-blocked="awaiting_input"]')).toHaveTextContent('waiting for input eval_report');
  expect(head.querySelector('[data-blocked="awaiting_approval"]')).toHaveTextContent('waiting for approval');
  expect(within(head).getByRole('button', { name: /Cancel execution/ })).toBeEnabled();

  // Without the definition, each approval step is selectable though it recorded no invocation; a pending occurrence reads as waiting for approval.
  // The reported waiting task, whose kind only the definition tells, is a Task waiting for its input.
  const recorded = within(view.container).getByRole('group', { name: 'Recorded without the definition' });
  expect(within(recorded).getAllByRole('button').map((each) => each.textContent?.replace(/\s+/g, ' ').trim())).toEqual([
    'Step gather succeeded',
    'Step audit started',
    'Step release ◷waiting for approval',
    'Step review ◷waiting for approval',
    'Task compare ◷waiting for input eval_report'
  ]);
  await fireEvent.click(within(recorded).getByRole('button', { name: /Task compare/ }));
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'task:compare' } });
  await view.rerender({ ...(await load('task:compare')), onaction, actions });
  expect(within(view.container).getByRole('region', { name: 'Task compare' }).querySelector('[data-waiting-input]')).toHaveTextContent(
    'Waiting for input eval_report. The execution started without it; this task runs when the evidence is provided.'
  );
  await fireEvent.click(within(recorded).getByRole('button', { name: /Step release/ }));
  expect(sent()).toEqual({ name: 'execution.select', input: { node: 'step:release' } });
  await view.rerender({ ...(await load('step:release')), onaction, actions });
  expect(within(view.container).getByRole('region', { name: 'Step release' }).querySelector('[data-waiting-input]')).toBeNull();

  // Each occurrence, laid out as the mock's approval box: boxed state, message, then Occurrence, For, Expires and Decided rows. Expiry is the execution's lifecycle; the server records no per-occurrence time.
  const step = (id: string) => within(view.container).getByRole('region', { name: `Step ${id}` });
  const occurrence = (id: string) => view.container.querySelector(`[data-approval="${id}"]`) as HTMLElement;
  expect([...step('release').querySelectorAll('[data-approval]')].map((each) => [each.getAttribute('data-approval'), each.querySelector('[data-approval-status]')?.textContent])).toEqual([
    ['apo_release_0', '◷pending'],
    ['apo_release_1', '✓approved']
  ]);
  expect(occurrence('apo_release_0')).toHaveTextContent('Promote item 0 of refund-classifier?');
  expect(occurrence('apo_release_0')).toHaveTextContent('exec_approval · step release · item 0');
  expect([...occurrence('apo_release_0').querySelectorAll('dl.dkv dt')].map((each) => each.textContent)).toEqual(['Occurrence', 'For', 'Expires']);
  expect(occurrence('apo_release_0')).toHaveTextContent('Expireswith this execution · at its deadline, on cancellation, or when newer work supersedes it');
  expect(occurrence('apo_release_0').querySelector('[data-approval-status] .badge')).not.toBeNull();
  expect(occurrence('apo_release_1')).toHaveTextContent('approved by pr_ana at 2026-10-20T11:40:00Z · “reviewed the diff”');
  expect(within(occurrence('apo_release_1')).queryByRole('button', { name: 'Approve' })).toBeNull();

  // Approve sends the exact execution, occurrence, decision and reason as one host action.
  const pending = occurrence('apo_release_0');
  await fireEvent.input(within(pending).getByRole('textbox', { name: /Reason/ }), { target: { value: 'metrics hold' } });
  await fireEvent.click(within(pending).getByRole('button', { name: 'Approve' }));
  expect(sent()).toEqual({ name: 'approval.decide', input: { execution_id: 'exec_approval', approval_id: 'apo_release_0', decision: 'approved', reason: 'metrics hold' } });
  expect(validateIntent('VerificationExecution', sent())).toEqual(sent());
  expect(catalog.components.VerificationExecution.emits.find((action) => action.name === 'approval.decide')?.completion).toBe('host-action');
  expect(validateIntent('VerificationExecution', { name: 'approval.decide', input: { execution_id: 'exec_approval', approval_id: 'apo_release_0', decision: 'expired' } })).toHaveProperty('code');

  // While the host answers, no decision can be sent again, from this occurrence or another.
  actions['approval.decide'] = { state: 'pending' };
  await tick();
  expect(within(pending).getByRole('button', { name: /Approve/ })).toBeDisabled();
  expect(within(pending).getByRole('button', { name: /Reject/ })).toBeDisabled();
  const sends = onaction.mock.calls.length;
  await fireEvent.click(within(pending).getByRole('button', { name: /Reject/ }));
  expect(onaction.mock.calls).toHaveLength(sends);

  // Another step selected meanwhile waits too; its decided occurrence keeps its record.
  await view.rerender({ ...(await load('step:review')), onaction, actions });
  expect(within(occurrence('apo_review_1')).getByRole('button', { name: /Approve/ })).toBeDisabled();
  expect(occurrence('apo_review_0')).toHaveTextContent('rejected by pr_bo at 2026-10-20T11:41:00Z');
  expect(occurrence('apo_review_0')).toHaveTextContent('Occurrenceapo_review_0');
  expect(occurrence('apo_review_0')).toHaveTextContent('exec_approval · step review · iteration 0');

  // Reject with no reason sends no reason.
  actions['approval.decide'] = { state: 'success', message: 'Accepted by the server: approved apo_release_0 (decided by pr_me at 2026-10-20T11:50:00Z). The same execution continues; no new work was started.' };
  await tick();
  await fireEvent.click(within(occurrence('apo_review_1')).getByRole('button', { name: 'Reject' }));
  expect(sent()).toEqual({ name: 'approval.decide', input: { execution_id: 'exec_approval', approval_id: 'apo_review_1', decision: 'rejected' } });
  // The host's answer is the page notice the mock shows under the header, naming its occurrence.
  expect(view.container.querySelector('[data-decision-notice]')).toHaveTextContent('Accepted by the server: approved apo_release_0');

  // A refusal is a notice with its stable code, and the occurrence reads as readable but not decidable, as the mock's viewer does.
  actions['approval.decide'] = { state: 'denied', problem: denied };
  await tick();
  expect(view.container.querySelector('[data-decision-notice]')).toHaveTextContent(denied.code);
  expect(occurrence('apo_review_1').querySelector('[data-viewer-note]')).toHaveTextContent('You can read this approval. Approving or rejecting needs approve on this Verifier and read on its Repository.');
  expect(within(occurrence('apo_review_1')).queryByRole('button', { name: 'Approve' })).toBeNull();
  view.unmount();

  // Ended before anyone decided: the occurrence is recorded as expired, with nothing to submit.
  const expired = { ...executionStatus.exec_approval, status: 'timed_out', waiting: [], approvals: executionStatus.exec_approval.approvals?.map((each) => (each.status === 'pending' ? { ...each, status: 'expired' } : each)) };
  const ended = await loadExecution({ executionId: EXECUTIONS.approval, node: 'step:release' }, { executor: fixtureRecording((request) => (request.op === 'verification.get_execution' ? { ok: true, value: expired as never } : undefined)).executor });
  const late = render(VerificationExecution, { ...ended, onaction });
  expect(late.container.querySelector('[data-approval="apo_release_0"] [data-approval-status]')).toHaveTextContent('⧗expired');
  expect(within(late.container).queryByRole('button', { name: 'Approve' })).toBeNull();
  late.unmount();

  // A host without actions draws the occurrence with the mock's read-only note and nothing to send.
  const readOnly = render(VerificationExecution, await load('step:release'));
  const shown = readOnly.container.querySelector('[data-approval="apo_release_0"]') as HTMLElement;
  expect(within(shown).queryByRole('button', { name: 'Approve' })).toBeNull();
  expect(shown.querySelector('[data-viewer-note]')).toHaveTextContent('You can read this approval. This view cannot submit a decision; open the execution in Wyrd to approve or reject.');
  readOnly.unmount();

  // With the definition, each graph node says what it waits for, as the mock's nodes do: an input not provided yet,
  // the step the status reports waiting for that input, a step waiting for approval, and a decided step the server has not yet recorded as an invocation.
  const read = { kind: 'assert', path: 'inputs.eval_report.f1', operator: 'is_truthy' };
  const parked = definitionGraph({
    inputs: { eval_report: { type: 'json', deferred: true } },
    steps: [
      { id: 'release', action: { kind: 'approval', message: 'Promote?' } },
      { id: 'review', action: { kind: 'approval', message: 'Reviewed?' } },
      { id: 'compare', action: { kind: 'code', entrypoint: 'f', source: { inline: '' } }, requirements: [{ id: 'beats', statement: 's', check: read }] },
      { id: 'later', action: { kind: 'code', entrypoint: 'f', source: { inline: '' } }, requirements: [{ id: 'also', statement: 's', check: read }] }
    ],
    requirements: [{ id: 'reported', statement: 's', check: read }]
  } as never);
  const states = executionStates(parked, executionStatus.exec_approval, []);
  expect([states['input:eval_report'], states['step:release'], states['step:review'], states['step:compare']]).toEqual([
    { value: 'not provided', wait: true },
    { value: 'awaiting_approval', wait: true },
    { value: 'awaiting_approval', wait: true },
    { value: 'awaiting_input', wait: true }
  ]);
  // Only reported tasks wait: `later` and `reported` read the same input by their declared edges, but the status names neither.
  // An attached check belongs to its step and is not judged; a reported whole-Verifier requirement waits for its input.
  expect([states['step:later'], states['req:beats'], states['req:reported']]).toEqual([
    { value: 'not started', dim: false },
    { value: 'not judged', dim: false },
    { value: 'not judged', dim: false }
  ]);
  const reported = { ...executionStatus.exec_approval, input_waits: [...(executionStatus.exec_approval.input_waits ?? []), { task_id: 'reported', slots: ['eval_report'] }] };
  expect(executionStates(parked, reported, [])['req:reported']).toEqual({ value: 'awaiting_input', wait: true });
  // A task's reported slot is missing even before the execution parks, and an older state with no reported waits infers none.
  const running = { ...executionStatus.exec_approval, status: 'running' as const, waiting: [] };
  expect([executionStates(parked, running, [])['input:eval_report'], executionStates(parked, running, [])['step:compare']]).toEqual([
    { value: 'not provided', wait: true },
    { value: 'awaiting_input', wait: true }
  ]);
  const older = { ...executionStatus.exec_approval, input_waits: undefined };
  expect([executionStates(parked, older, [])['input:eval_report'], executionStates(parked, older, [])['step:compare']]).toEqual([
    { value: 'not provided', wait: true },
    { value: 'not started', dim: false }
  ]);
  // A settled execution waits for nothing, whatever a stale snapshot says.
  const cancelled = executionStates(parked, { ...reported, status: 'cancelled' }, []);
  expect([cancelled['input:eval_report'], cancelled['step:compare'], cancelled['req:reported']]).toEqual([undefined, { value: 'not recorded', dim: true }, { value: 'not judged', dim: true }]);
  // Once review's only occurrence is decided, the step reads that decision until its invocation is recorded.
  const decidedOnly = { ...executionStatus.exec_approval, approvals: executionStatus.exec_approval.approvals?.filter((each) => each.approval_id === 'apo_review_0') };
  expect(executionStates(parked, decidedOnly, [])['step:review']).toEqual({ value: 'rejected' });
});
test('a retained text file previews as inert text within the bound, and says when it cannot', async () => {
  const file = (output: string) => ({ executionId: EXECUTIONS.settled, node: 'step:summarise', producer: { attempt: 1 }, output });
  // A single file within the bound is read once, after its manifest, for the exact producer attempt.
  const recording = fixtureRecording();
  const report = await loadExecution(file('report'), { executor: recording.executor });
  expect(recording.calls.map((call) => call.request)).toContainEqual({ op: 'verification.read_publication_text', execution_id: 'exec_settled', step_id: 'summarise', name: 'report', attempt: 1, max_bytes: 65_536 });
  expect(partOf(report).text).toEqual({ state: 'populated', data: { text: '# Report\n<img src=x onerror=alert(1)>', truncated: false } });
  const shown = render(VerificationExecution, report);
  const preview = () => shown.container.querySelector('[data-preview] [data-text]') as HTMLElement;
  expect(preview().querySelector('pre')?.textContent).toBe('# Report\n<img src=x onerror=alert(1)>');
  expect(shown.container.querySelector('[data-preview] img, [data-preview] h1, [data-preview] a')).toBeNull();

  // Bytes that are not text are never shown; the file still leaves through the host.
  await shown.rerender(await loadExecution(file('binary'), { executor: fixtureRecording().executor }));
  expect(preview()).toHaveTextContent('This file is not UTF-8 text. Download it to read it.');
  expect(preview().querySelector('pre')).toBeNull();
  expect(within(shown.container).getByRole('button', { name: 'Download' })).toBeInTheDocument();

  // A file over the bound is not read at all, and says so; a directory and a JSON value read no file text.
  const big = fixtureRecording();
  await shown.rerender(await loadExecution(file('big'), { executor: big.executor }));
  expect(reads(big.calls)).not.toContain('verification.read_publication_text');
  expect(preview()).toHaveTextContent('This file is larger than the 64.0 KiB preview bound. Download it to read it.');
  for (const output of ['tree', 'units']) {
    const other = fixtureRecording();
    expect(partOf(await loadExecution(file(output), { executor: other.executor })).text).toBeUndefined();
    expect(reads(other.calls)).not.toContain('verification.read_publication_text');
  }

  // A host that cannot read file content shows that refusal beside the manifest, which stays readable.
  const refusing = fixtureRecording((request) => (request.op === 'verification.read_publication_text' ? { ok: false, problem: denied } : undefined));
  await shown.rerender(await loadExecution(file('report'), { executor: refusing.executor }));
  expect(shown.container.querySelector('[data-part="File text"]')).toHaveTextContent(denied.title);
  expect(within(shown.container).getByRole('region', { name: 'Files of report' })).toBeInTheDocument();
});

test('execution inspector shows a recorded actual value, a discarded output, a cut preview and the next page of outputs', async () => {
  const onaction = vi.fn();
  const big = 'x'.repeat(70_000);
  const executor = fixtureRecording((request): WireResult | undefined => {
    if (request.op === 'verification.list_publications')
      return { ok: true, value: { items: [{ name: 'text', kind: 'json', producer: { step_id: 'read-photo', item_index: null, iteration_index: null, attempt: 1 }, speculation: 'discarded' }], next_cursor: 'outputs/1' } as never };
    if (request.op === 'verification.get_publication') return { ok: true, value: { kind: 'json', name: 'text', value: big, producer: { step_id: 'read-photo', item_index: null, iteration_index: null, attempt: 1 } } as never };
    return undefined;
  }).executor;
  const load = (input: Parameters<typeof loadExecution>[0]) => loadExecution(input, { executor });

  // The compared value of a judgment is shown as recorded.
  const shown = render(VerificationExecution, { ...(await load({ executionId: EXECUTIONS.settled, node: 'req:classified' })), onaction });
  expect(within(shown.container).getByRole('region', { name: 'Requirement classified' }).querySelector('.judgment')).toHaveTextContent('Actual refund');

  // A discarded speculative output says so, and the page of outputs continues through the host with the server's cursor.
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'outputs' })), onaction });
  expect(within(shown.container).getByRole('region', { name: 'Retained outputs' })).toHaveTextContent('discarded');
  await fireEvent.click(within(shown.container).getByRole('button', { name: 'Next page of outputs' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.page', input: { publications: 'outputs/1' } });

  // A JSON value over the preview bound is cut, and says how much more is retained.
  await shown.rerender({ ...(await load({ executionId: EXECUTIONS.settled, node: 'step:read-photo', producer: { attempt: 1 }, output: 'text' })), onaction });
  const preview = shown.container.querySelector('[data-preview="text"]') as HTMLElement;
  expect(preview.querySelector('pre')?.textContent).toHaveLength(65_536);
  expect(preview).toHaveTextContent('Preview stops at 64.0 KiB; 4.4 KiB more is retained.');
});

test('a drift judgment shows its declared baseline and says when its window and history are refused', async () => {
  // The baseline facts are the exact Verifier's declaration: signal and condition, as registered.
  const shown = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.drift, node: 'req:latency-stable' }, { executor: fixtureRecording().executor }));
  const declared = () => shown.container.querySelector('[data-drift] [data-declared]') as HTMLElement;
  expect(declared()).toHaveTextContent('Declared baseline and condition');
  expect(declared().querySelector('pre')?.textContent).toBe('signal:\n  kind: feature\n  name: latency_ms\ncondition:\n  kind: window\n  size: 100');

  // Refused retained context is said in place; the recorded features and the declaration stay readable.
  const refusing = fixtureRecording((request) => (request.op === 'bifrost.query' ? { ok: false, problem: denied } : undefined));
  await shown.rerender(await loadExecution({ executionId: EXECUTIONS.drift, node: 'req:latency-stable' }, { executor: refusing.executor }));
  expect(shown.container.querySelector('[data-drift] [data-part="Window and history"]')).toHaveTextContent(denied.title);
  expect(within(shown.container).getByRole('region', { name: 'Drift features' }).querySelectorAll('tbody tr')).toHaveLength(3);
  expect(declared()).toHaveTextContent('latency_ms');
});

test('an unavailable read, a refused progress read and context not yet retained each say so in place', async () => {
  const unavailable = { code: 'WYRD_SERVER_503_UNAVAILABLE', title: 'Service unavailable', status: 503 };
  const unknown = { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND', title: 'Execution not found', status: 404 };
  // An unavailable execution read shows the server's own problem, which is not the unknown-execution one.
  const down = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.settled }, { executor: recording(() => ({ ok: false, problem: unavailable })).executor }));
  expect(down.container).toHaveTextContent(unavailable.code);
  expect(down.container).not.toHaveTextContent(unknown.title);
  down.unmount();
  const missing = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.settled }, { executor: recording(() => ({ ok: false, problem: unknown })).executor }));
  expect(missing.container).toHaveTextContent(unknown.code);
  expect(missing.container).not.toHaveTextContent(unavailable.title);
  missing.unmount();

  // Progress alone unavailable: its part names the problem; the recorded state, the graph and the outputs stay readable.
  const noProgress = fixtureRecording((request) => (request.op === 'verification.list_invocations' ? { ok: false, problem: unavailable } : undefined));
  const partial = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.settled, node: 'step:score' }, { executor: noProgress.executor }));
  expect(partial.container.querySelector('[data-part="Recorded progress"]')).toHaveTextContent(unavailable.code);
  expect(partial.container.querySelector('[data-part="Retained outputs"], [data-part="Verifier definition"]')).toBeNull();
  expect(partial.container.querySelector('[data-execution-status]')).not.toBeNull();
  expect(partial.container.querySelector('[data-node]')).not.toBeNull();
  expect(partial.container).toHaveTextContent('All retained outputs');
  partial.unmount();

  // A Verifier not yet visible in retained metadata is said where the graph would be.
  const unseen = fixtureRecording((request) => (request.op === 'bifrost.query' ? { ok: true, value: { columns: [], rows: [], terminal: terminal(0) } } : undefined));
  const early = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.running }, { executor: unseen.executor }));
  expect(early.container.querySelector('[data-part="Verifier definition"]')).toHaveTextContent('not yet visible in retained metadata');
  early.unmount();

  // A drift judgment whose retained result has no row yet says so; nothing is drawn as an empty history.
  const drift = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.drift, node: 'req:latency-stable' }, { executor: unseen.executor }));
  expect(drift.container.querySelector('[data-drift] [data-part="Window and history"]')).toHaveTextContent('The retained result of this execution is not yet visible. Refresh to read it again.');
  expect(within(drift.container).getByRole('region', { name: 'Drift features' }).querySelectorAll('tbody tr')).toHaveLength(3);
});

test('declarations and values are highlighted by their YAML, TOML or JSON grammar without changing their text', async () => {
  const roles = (pre: Element | null | undefined, role: string) => [...(pre?.querySelectorAll(`[data-role="${role}"]`) ?? [])].map((each) => each.textContent);
  // A YAML block scalar's lines are its string, never keys; a TOML multi-line string keeps its `key = value` lines inside it.
  const yaml = 'kind: Verifier\nspec:\n  description: |\n    Multi line: "not a key"\n    second <b> line\n  threshold: 0.25\n  enabled: true';
  const toml = '# wyrd.toml\n[repository]\nname = "web"\nrules = """\nmulti = "line"\n"""\nlimit = 3';
  const json = JSON.stringify({ item: '<script>alert(1)</script>', price: 150, late: false, none: null, op: 'a >= b' }, null, 2);
  const block = (text: string, language: Language) => {
    const shown = render(Code, { text, language });
    const pre = shown.container.querySelector('pre');
    expect(pre).toHaveAttribute('data-language', language);
    expect(pre?.textContent).toBe(text);
    expect(pre?.querySelector('script, b')).toBeNull();
    return { pre, shown };
  };
  const yamlBlock = block(yaml, 'yaml');
  expect(roles(yamlBlock.pre, 'keyword')).toEqual(expect.arrayContaining(['kind', 'spec', 'description', 'threshold', 'enabled']));
  expect(roles(yamlBlock.pre, 'keyword')).not.toContain('Multi line');
  expect(roles(yamlBlock.pre, 'string')).toEqual(expect.arrayContaining(['    Multi line: "not a key"', '    second <b> line']));
  expect(roles(yamlBlock.pre, 'constant')).toEqual(['0.25', 'true']);
  const tomlBlock = block(toml, 'toml');
  expect(roles(tomlBlock.pre, 'comment')).toEqual(['# wyrd.toml']);
  expect(roles(tomlBlock.pre, 'string')).toEqual(expect.arrayContaining(['"web"', 'multi = "line"']));
  expect(roles(tomlBlock.pre, 'constant')).toEqual(['3']);
  const jsonBlock = block(json, 'json');
  expect(roles(jsonBlock.pre, 'keyword')).toEqual(['"item"', '"price"', '"late"', '"none"', '"op"']);
  expect(roles(jsonBlock.pre, 'string')).toEqual(['"<script>alert(1)</script>"', '"a >= b"']);
  expect(roles(jsonBlock.pre, 'constant')).toEqual(['150', 'false', 'null']);
  for (const each of [yamlBlock, tomlBlock, jsonBlock]) each.shown.unmount();

  // Past the tokenizer's bound, or as plain text, a block keeps its exact text with no roles.
  for (const [text, language] of [['a: 1\n'.repeat(20_000), 'yaml'], [yaml, 'text']] as const) {
    const { pre, shown } = block(text, language);
    expect(pre?.querySelector('[data-role]')).toBeNull();
    shown.unmount();
  }

  // The callers name their format: a Verifier's authored YAML, a Repository's wyrd.toml projection, and a step's structured value as JSON.
  const definition = render(VerifierDefinition, await loadVerifierDefinition({ cardRef: VERIFIER }, { executor: fixtureExecutor }));
  await waitFor(() => expect(definition.container.querySelector('[data-node="step:score"]')).toBeInTheDocument());
  await fireEvent.click(definition.container.querySelector('[data-node="step:score"]') as Element);
  const authored = definition.container.querySelector('pre[data-language="yaml"]');
  expect(roles(authored, 'keyword')).toContain('id');
  definition.unmount();
  const policy = render(RepositoryPolicy, await loadRepositoryPolicy({ cardRef: { kind: 'Repository', name: 'payments-api', version: '1.3.0' }, declaration: 'toml' }, { executor: fixtureExecutor }));
  expect(roles(policy.container.querySelector('pre[data-language="toml"]'), 'string').length).toBeGreaterThan(0);
  policy.unmount();
  const [first] = executionDetails.outcome.steps;
  const structured = { ...executionDetails, outcome: { ...executionDetails.outcome, steps: [{ ...first, output: { refund: true, days: 30 } }, ...executionDetails.outcome.steps.slice(1)] } };
  const executor = fixtureRecording((request) => (request.op === 'verification.get_execution_details' ? { ok: true, value: structured } : undefined)).executor;
  const execution = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.settled, node: `step:${first.id}`, details: true }, { executor })) });
  const step = within(execution.container).getByRole('region', { name: `Step ${first.id}` });
  const output = [...step.querySelectorAll('.field')].find((field) => field.querySelector('.label')?.textContent === 'Final step output')?.querySelector('pre');
  expect(output).toHaveAttribute('data-language', 'json');
  expect(output?.textContent).toBe(JSON.stringify({ refund: true, days: 30 }, null, 2));
  expect(roles(output, 'constant')).toEqual(['true', '30']);
  execution.unmount();
});

test('an execution reads with one mark per recorded value, in one tone, on Verify, a review set, its graph and its inspector', async () => {
  /** Each status or verdict mark under `root`: its text and tone. */
  const marks = (root: Element) => [...root.querySelectorAll('[data-tone]')].map((mark) => [mark.textContent?.trim(), mark.getAttribute('data-tone')]);

  // Verify's list: a completed failure, a completed inconclusive result and a cancelled execution.
  const list = render(RecordTable, { input: { signal: 'executions' }, result: { state: 'populated', data: { rows: executions } }, labels: verifierLabels });
  expect(marks(list.getAllByRole('row')[1])).toEqual([['■completed', 'ok'], ['✕failed', 'danger']]);
  expect(marks(list.getAllByRole('row')[3])).toEqual([['■completed', 'ok'], ['?inconclusive', 'muted']]);
  expect(marks(list.getAllByRole('row')[4])).toEqual([['⊘cancelled', 'muted']]);
  list.unmount();

  // A review set: a running member and a completed failure.
  const review = generationOf('g1', '2026-10-01T10:00:00Z');
  const members = [memberOf(review, 'e1', 'ci-gate'), memberOf(review, 'e2', 'code-review')];
  const ran = [
    ['e1', 'uid-ci-gate', 'running', null, null],
    ['e2', 'uid-code-review', 'completed', 'failed', 'r2']
  ];
  const set = render(ReviewSets, await loadReviewSets(PULL, { executor: reviewReads({ history: [review], members, executions: ran, outputs: [outputOf('r2', [{ id: 'approves', outcome: 'failed' }])] }).executor }));
  const [running, completed] = set.getAllByRole('row').slice(1);
  expect(marks(running)).toEqual([['●running', 'run']]);
  expect(marks(completed)).toEqual([['■completed', 'ok'], ['✕failed', 'danger']]);
  set.unmount();

  // The execution's own page: the same completed failure.
  const page = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.settled }, { executor: fixtureExecutor }));
  const facts = page.container.querySelector('[data-execution-status]')?.closest('dl') as Element;
  expect(marks(facts)).toEqual([['■completed', 'ok'], ['✕failed', 'danger']]);
  // Its graph and inspector draw from the same mapping: a step, a requirement and its outcome.
  const node = (key: string) => page.container.querySelector(`[data-node="${key}"] [data-status]`) as Element;
  expect(marks(node('req:policy-followed'))).toEqual([['✕failed', 'danger']]);
  expect(marks(page.getByRole('region', { name: 'Requirement policy-followed' }))).toContainEqual(['✕failed', 'danger']);
  await page.rerender(await loadExecution({ executionId: EXECUTIONS.settled, node: 'step:score' }, { executor: fixtureExecutor }));
  expect(marks(node('step:score'))).toEqual([['✓succeeded', 'ok']]);
  page.unmount();

  // Values only a graph records read the same way: inconclusive is muted, a skipped step and a requirement that did not apply recede.
  const shown = render(StatusMark, { value: 'inconclusive' });
  expect(marks(shown.container)).toEqual([['?inconclusive', 'muted']]);
  for (const [value, text] of [['skipped', '–skipped'], ['not_applicable', '–not applicable'], ['not started', '○not started'], ['no drift', '✓no drift'], ['drift', '✕drift']]) {
    await shown.rerender({ value });
    expect(marks(shown.container), value).toEqual([[text, value === 'no drift' ? 'ok' : value === 'drift' ? 'danger' : 'muted']]);
  }
  shown.unmount();
});

test('an executions list keeps status and verdict apart, names Verifiers the host read, and opens one exact execution', async () => {
  const onaction = vi.fn();
  const list = render(RecordTable, { input: { signal: 'executions' }, result: { state: 'populated', data: { rows: executions } }, labels: verifierLabels, onaction });
  expect(list.getAllByRole('columnheader').map((heading) => heading.textContent?.trim())).toEqual(['Time ↓', 'Verifier', 'Card', 'Run', 'Session', 'Service', 'Status', 'Verdict']);
  const cells = (row: number) => [...list.getAllByRole('row')[row].querySelectorAll('td')].map((cell) => cell.textContent?.trim());
  // Status and verdict are separate facts: a completed failure, then a recorded cancel and a direct execution with no result, neither with a verdict.
  expect(cells(1).slice(6)).toEqual(['■completed', '✕failed']);
  expect(cells(4).slice(6)).toEqual(['⊘cancelled', 'none']);
  expect(cells(5).slice(6)).toEqual(['○not recorded', 'none']);
  // A session id is the caller's text, shown whole.
  expect(cells(2)[4]).toBe('conversation-7');
  // Completed before its result row is visible: the recorded status, and no verdict borrowed from anywhere.
  expect(cells(6).slice(6)).toEqual(['■completed', 'none']);
  expect(list.getByText('not recorded').closest('[title]')).toHaveAttribute('title', 'No result of this direct execution is retained.');
  // Unfinished queued work states its recorded lifecycle.
  expect(cells(7).slice(6)).toEqual(['◷waiting', 'none']);
  // The Verifier reads as the name the host supplied, with its exact version on hover; an id without one is shortened, never dropped.
  expect(list.getAllByText('ticket-policy')[0]).toHaveAttribute('title', 'ticket-policy@1.1.0');
  expect(list.getByText('01a1…195f')).toHaveAttribute('title', '01a1e602-c9a9-7d0b-a028-5acc7427195f');
  expect(list.getAllByRole('row')[1].querySelector('time')).toHaveAttribute('datetime', '2026-10-20T11:58:02.412000Z');
  expect(list.getByText(/^Showing 7 executions/)).toBeInTheDocument();
  // A row opens its exact execution, by click or Enter.
  await fireEvent.click(list.getAllByRole('row')[5]);
  await fireEvent.keyDown(list.getAllByRole('row')[1], { key: 'Enter' });
  expect(onaction.mock.calls.map(([intent]) => intent)).toEqual([
    { name: 'record.open', input: { execution_id: 'exec_open' } },
    { name: 'record.open', input: { execution_id: 'exec_failed' } }
  ]);
  for (const [intent] of onaction.mock.calls) expect(validateIntent('RecordTable', intent)).toEqual(intent);
  list.unmount();

  // Facets: no recorded verdict is counted apart and filters by IS NULL; a Verifier value reads as its name and filters by its UID.
  const filter = vi.fn();
  const facets = [
    { column: 'verdict', values: { ...facet, rows: [['passed', 10], [null, 2]] } },
    { column: 'verifier_card_uid', values: { ...facet, rows: [[VERIFIER_UIDS.policy, 9], [VERIFIER_UIDS.drift, 3]] } }
  ];
  const rail = render(FacetRail, { input: { signal: 'executions', facets: ['verdict', 'verifier_card_uid'] }, result: { state: 'populated', data: { facets } }, labels: verifierLabels, onaction: filter });
  await fireEvent.click(rail.getByRole('button', { name: /no recorded verdict\s*2/ }));
  await fireEvent.click(rail.getByRole('button', { name: /latency-drift@1\.0\.0\s*3/ }));
  expect(filter.mock.calls.map(([intent]) => intent.input)).toEqual([
    { signal: 'executions', column: 'verdict', value: null },
    { signal: 'executions', column: 'verifier_card_uid', value: VERIFIER_UIDS.drift }
  ]);
  rail.unmount();

  // Both charts draw the read series; no verdict is a series of its own, outlined instead of filled.
  const chart = render(Chart, {
    input: { type: 'timeseries', title: 'Executions', sql: '-', x: 'at', y: ['executions'], series: 'verdict', range: RANGE },
    result: { state: 'populated', data: executionsByVerdict },
    compact: true,
    bars: true,
    colors: { passed: 'var(--declare)', failed: 'var(--danger)', inconclusive: 'var(--muted)', 'no verdict': 'transparent' }
  });
  expect(chart.container.textContent).toContain('no verdict');
  // A transparent colour is a dashed outline in the key and in the plot, never a filled verdict.
  expect(chart.container.querySelector('.key i.hollow')?.parentElement).toHaveTextContent('no verdict');
  expect(chart.container.querySelectorAll('rect.segment.hollow').length).toBeGreaterThan(0);
  chart.unmount();
});

test('the Repositories index joins Repository Cards and GitHub access by repository id', async () => {
  const reads = fixtureRecording();
  const index = await loadRepositoryIndex({}, { executor: reads.executor });
  // One batch: the connection beside one joined listing page, never a read per Card family.
  expect(reads.calls.map((call) => call.request)).toEqual([{ op: 'github.get_connection' }, { op: 'cards.repositories', limit: 50 }]);
  if (index.result.state !== 'populated') throw new Error(index.result.state);
  expect(index.result.data.total).toBe(4);
  expect(index.result.data.rows).toMatchObject([
    { card: { name: 'docs-site', versions: 2, selected: '0.3.0' }, fullName: 'acme/docs-site', access: 'granted', readiness: 'none', bindings: 0 },
    { card: { name: 'ledger', versions: 2, selected: '1.1.0' }, repositoryId: '702551908', access: 'removed', readiness: 'inactive', bindings: 1 },
    { card: { name: 'payments-api', versions: 2, selected: '1.4.0' }, fullName: 'acme/payments-api', access: 'granted', readiness: 'ready', bindings: 2 },
    { repositoryId: '741660215', fullName: 'acme/web-checkout', access: 'granted', readiness: 'undeclared' }
  ]);
  expect(index.result.data.rows[3].card).toBeUndefined();

  // Search and Show narrow the same bounded join; the total stays the whole of it.
  const shown = async (input: object) => {
    const loaded = await loadRepositoryIndex(input, { executor: fixtureExecutor });
    return loaded.result.state === 'populated' ? loaded.result.data.rows.map((row) => row.card?.name ?? row.fullName) : loaded.result.state;
  };
  expect(await shown({ show: 'ready' })).toEqual(['payments-api']);
  expect(await shown({ show: 'inactive' })).toEqual(['docs-site', 'ledger']);
  expect(await shown({ show: 'undeclared' })).toEqual(['acme/web-checkout']);
  expect(await shown({ query: 'ACME/pay' })).toEqual(['payments-api']);
  expect(await shown({ query: 'ledger', show: 'ready' })).toEqual([]);
  expect(validatePanel('RepositoryIndex', { show: 'paused' })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });

  // The next page continues from the listing's cursor with the same search and Show choice.
  const paged = fixtureRecording();
  await loadRepositoryIndex({ query: 'pay', show: 'ready', cursor: 'c2' }, { executor: paged.executor });
  expect(paged.calls.map((call) => call.request)[1]).toEqual({ op: 'cards.repositories', query: 'pay', show: 'ready', limit: 50, cursor: 'c2' });

  // A lost or absent connection changes access words, never the Cards; nothing without a Card is listed.
  const withConnection = (view: typeof connection | { host: string; app: unknown; state: string; repositories: readonly { repository_id: string; full_name: string }[] }) =>
    fixtureRecording((request) =>
      request.op === 'github.get_connection' ? { ok: true, value: view as never } : request.op === 'cards.repositories' ? { ok: true, value: repositoryListing(request, view.repositories) } : undefined
    ).executor;
  const lost = await loadRepositoryIndex({}, { executor: withConnection({ ...connection, state: 'suspended', repositories: connection.repositories.slice(0, 2) }) });
  expect(lost.result).toMatchObject({ state: 'populated', data: { total: 3, rows: [{ access: 'granted' }, { access: 'lost', readiness: 'inactive' }, { access: 'granted' }] } });
  const none = await loadRepositoryIndex({}, { executor: withConnection({ host: 'github.com', app: connection.app, state: 'not_connected', repositories: [] }) });
  expect(none.result).toMatchObject({ state: 'populated', data: { rows: [{}, { access: 'none', readiness: 'inactive' }, {}] } });

  // Integration permission is separate from Card permission: a refused connection keeps the Cards and guesses no access reason.
  const noIntegration = await loadRepositoryIndex(
    {},
    {
      executor: fixtureRecording((request) =>
        request.op === 'github.get_connection' ? { ok: false, problem: denied } : request.op === 'cards.repositories' ? { ok: true, value: repositoryListing(request, connection.repositories.slice(0, 2), false) } : undefined
      ).executor
    }
  );
  expect(noIntegration.result).toMatchObject({
    state: 'populated',
    data: { total: 3, connection: { state: 'denied' }, rows: [{ access: 'granted', readiness: 'none' }, { access: 'unreachable', readiness: 'inactive' }, { access: 'granted', readiness: 'ready' }] }
  });
  // A refused listing is the panel's state.
  const noCards = fixtureRecording((request) => (request.op === 'cards.repositories' ? { ok: false, problem: denied } : undefined));
  expect((await loadRepositoryIndex({}, { executor: noCards.executor })).result).toEqual({ state: 'denied', problem: denied });
  expect(ops(noCards.calls)).toEqual(['github.get_connection', 'cards.repositories']);

  const onaction = vi.fn();
  const view = render(RepositoryIndex, { ...index, onaction });
  const rows = within(view.container).getAllByRole('row');
  expect(rows).toHaveLength(5);
  expect(within(rows[0]).getAllByRole('columnheader').map((cell) => cell.textContent)).toEqual(['Repository', 'Card version', 'GitHub access', 'Automatic verification']);
  expect(rows[1]).toHaveTextContent('Not configured');
  expect(rows[1]).toHaveTextContent('Selected version 0.3.0 has verifier = [].');
  expect(rows[2]).toHaveTextContent('Removed');
  expect(rows[2]).toHaveTextContent('No new executions start without GitHub access. 1 binding stay declared.');
  expect(rows[3]).toHaveTextContent('Repository Card · acme/payments-api');
  expect(rows[3]).toHaveTextContent('selected of 2');
  expect(rows[3]).toHaveTextContent('2 Verifiers run on pull_request.');
  expect(rows[4]).toHaveTextContent('no Card');
  expect(rows[4]).toHaveTextContent('Not declared');
  expect(view.container).toHaveTextContent('4 of 4 shown');
  expect(view.container).toHaveTextContent('Granting GitHub access never registers a Repository Card or binds Verifiers. Declare a wyrd.toml to register one.');
  expect(view.container.querySelector('[role="status"]')).toBeNull();
  await fireEvent.click(within(rows[3]).getByRole('button', { name: 'payments-api' }));
  await fireEvent.click(within(rows[4]).getByRole('button', { name: 'acme/web-checkout' }));
  await fireEvent.input(within(view.container).getByRole('searchbox', { name: 'Filter repositories' }), { target: { value: 'pay' } });
  await fireEvent.submit(within(view.container).getByRole('searchbox').closest('form') as HTMLFormElement);
  await fireEvent.click(within(within(view.container).getByRole('group', { name: 'Show' })).getByRole('button', { name: 'Not verifying' }));
  const intents = onaction.mock.calls.map(([intent]) => intent);
  expect(intents).toEqual([
    { name: 'card.open', input: { card_ref: { kind: 'Repository', name: 'payments-api', version: '1.4.0' } } },
    { name: 'repository.declare', input: { repository_id: '741660215' } },
    { name: 'repository.filter', input: { query: 'pay' } },
    { name: 'repository.filter', input: { show: 'inactive' } }
  ]);
  for (const intent of intents) expect(validateIntent('RepositoryIndex', intent)).toEqual(intent);

  // Without a working connection the banner says so and leads to the connection; a filter with no match says that.
  const banner = render(RepositoryIndex, { ...lost, onaction });
  expect(within(banner.container).getByRole('status')).toHaveTextContent('GitHub installation access is lost. Registered Repository Cards stay readable; no new verification starts.');
  await fireEvent.click(within(banner.container).getByRole('button', { name: 'Connection settings' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'connection.open', input: {} });
  expect(render(RepositoryIndex, none).container).toHaveTextContent('GitHub is not connected.');
  expect(render(RepositoryIndex, noIntegration).container).toHaveTextContent(`GitHub connection unavailable: ${denied.title} (${denied.code})`);
  expect(render(RepositoryIndex, await loadRepositoryIndex({ query: 'zzz' }, { executor: fixtureExecutor })).container).toHaveTextContent('No repositories match this filter.');
  // A further page is offered as Next page, keeping the search and Show choice.
  const more = render(RepositoryIndex, { input: { query: 'pay' }, result: { state: 'populated', data: { ...(index.result.data as object), next: 'c2' } as never }, onaction });
  await fireEvent.click(within(more.container).getByRole('button', { name: 'Next page' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'repository.filter', input: { query: 'pay', cursor: 'c2' } });
  expect(render(RepositoryIndex, { input: {}, result: { state: 'denied', problem: denied } }).container).toHaveTextContent(denied.code);
  expect(render(RepositoryIndex, { input: {}, result: { state: 'loading' } }).container).toHaveTextContent('Loading repositories');
});

test('a Repository Card shows the viewed version apart from the selected policy, its exact bindings and a read-only declaration', async () => {
  const selected = { kind: 'Repository', name: 'payments-api', version: '1.4.0' } as const;
  const older = { ...selected, version: '1.3.0' } as const;
  const reads = fixtureRecording();
  // The exact Card is the page's one read: access comes from its server-derived status, never from the tenant's connection.
  const policy = await loadRepositoryPolicy({ cardRef: selected }, { executor: reads.executor });
  expect(ops(reads.calls)).toEqual(['cards.get_by_ref']);
  expect(policy.result).toMatchObject({
    state: 'populated',
    data: {
      selected: true,
      access: 'granted',
      readiness: 'ready',
      bindings: [
        { name: 'pr-review', version: '1.3.0', startsOn: 'runs_on: pull_request', state: 'active' },
        { name: 'dependency-audit', version: '0.4.0', startsOn: 'runs_on: pull_request', state: 'active' }
      ]
    }
  });
  const onaction = vi.fn();
  const view = render(RepositoryPolicy, { ...policy, onaction });
  expect(view.container.querySelector('nav.choices')).toBeNull();
  expect(within(view.container).getByRole('heading', { level: 1 })).toHaveTextContent('payments-api');
  expect(view.container).toHaveTextContent('✓ selected');
  expect(view.container).toHaveTextContent('Repository/payments-api@1.4.0');
  expect(view.container).toHaveTextContent('selected 1.4.0');
  expect(view.container).not.toHaveTextContent('versions ·');
  expect(view.container).toHaveTextContent('The GitHub installation can read acme/payments-api.');
  expect(view.container.querySelector('[role="status"]')).toBeNull();
  // Opening the chooser reads one page of the family, highest version first.
  const chooserReads = fixtureRecording();
  const choosing = await loadRepositoryPolicy({ cardRef: selected, chooser: {} }, { executor: chooserReads.executor });
  expect(chooserReads.calls.map((call) => call.request)).toMatchObject([{ op: 'cards.get_by_ref' }, { op: 'cards.list', kind: 'Repository', name: 'payments-api', order: 'version_desc', limit: 50, cursor: null }]);
  const chooser = render(RepositoryPolicy, { ...choosing, onaction });
  expect([...(chooser.container.querySelector('nav.choices')?.querySelectorAll('button') ?? [])].map((choice) => choice.textContent)).toEqual(['1.4.0 · selected', '1.3.0']);
  await fireEvent.click(within(chooser.container).getByRole('button', { name: '1.3.0' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'card.version', input: { card_ref: older } });
  chooser.unmount();
  onaction.mockClear();
  expect(within(view.container).getByRole('link', { name: 'acme/payments-api ↗' })).toHaveAttribute('href', 'https://github.com/acme/payments-api');
  expect(within(view.container).getAllByRole('columnheader').map((cell) => cell.textContent)).toEqual(['Verifier', 'Exact version', 'Starts on', 'Binding', 'Definition']);
  // The declaration is the Card as returned, read-only.
  expect(view.container.querySelector('pre')?.textContent).toBe(fmtYaml(repositories['payments-api@1.4.0']));
  expect(view.container).toHaveTextContent('Read-only. Change policy by editing the declaration and running wyrd declare.');
  expect(view.container.querySelector('input, textarea, [contenteditable]')).toBeNull();
  expect(view.container.textContent).not.toMatch(/Activate|Pause|Roll back/);

  await fireEvent.click(within(view.container).getByRole('button', { name: '1.4.0 ▾' }));
  await fireEvent.click(within(view.container).getAllByRole('button', { name: 'Verifier definition' })[1]);
  await fireEvent.click(within(view.container).getByRole('tab', { name: 'wyrd.toml' }));
  await fireEvent.click(within(view.container).getByRole('button', { name: 'Manage connection' }));
  const intents = onaction.mock.calls.map(([intent]) => intent);
  expect(intents).toEqual([
    { name: 'card.versions', input: {} },
    { name: 'card.open', input: { card_ref: { kind: 'Verifier', name: 'dependency-audit', version: '0.4.0' } } },
    { name: 'repository.declaration', input: { declaration: 'toml' } },
    { name: 'connection.open', input: {} }
  ]);
  for (const intent of intents) expect(validateIntent('RepositoryPolicy', intent)).toEqual(intent);

  // Viewing an older version takes readiness from its status, reads no other version and changes nothing: the page says which is selected.
  const olderReads = fixtureRecording();
  const viewed = await loadRepositoryPolicy({ cardRef: older, declaration: 'toml' }, { executor: olderReads.executor });
  expect(olderReads.calls.map((call) => call.request).filter((request) => request.op === 'cards.get_by_ref')).toEqual([{ op: 'cards.get_by_ref', card_ref: older }]);
  expect(viewed.result).toMatchObject({ state: 'populated', data: { selected: false, selectedVersion: '1.4.0', readiness: 'ready', selectedBindings: 2, bindings: [{ name: 'pr-review', state: 'not selected' }] } });
  const old = render(RepositoryPolicy, { ...viewed, onaction });
  expect(old.container).toHaveTextContent('not selected · viewing only');
  expect(within(old.container).getByRole('status')).toHaveTextContent(
    'You are viewing 1.3.0. Automatic verification uses the selected version 1.4.0; viewing does not change it. To select 1.3.0 again, declare it with wyrd declare.'
  );
  await fireEvent.click(within(old.container).getByRole('button', { name: 'View 1.4.0' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'card.version', input: { card_ref: selected } });
  // The wyrd.toml tab is a labelled projection of the Card, never the file the author wrote.
  const toml = old.container.querySelector('pre')?.textContent ?? '';
  expect(toml).toContain('# Projection of Repository/payments-api@1.3.0, not the declared file.');
  expect(toml).toContain('[repository.verified_by]\nverifier = [\n  { kind = "Verifier", name = "pr-review", version = "1.3.0" },\n]\nruns_on = { kind = "pull_request" }');
  expect(old.container).toHaveTextContent('Reconstructed from the Card');

  // A Card whose status names no repository: access is unavailable, and the bindings stay declared and inactive.
  const removed = await loadRepositoryPolicy({ cardRef: { kind: 'Repository', name: 'ledger', version: '1.1.0' } }, { executor: fixtureExecutor });
  expect(removed.result).toMatchObject({ state: 'populated', data: { access: 'unavailable', readiness: 'inactive', bindings: [{ state: 'inactive · no access' }] } });
  const lostView = render(RepositoryPolicy, removed);
  expect(lostView.container).toHaveTextContent('Unavailable');
  expect(lostView.container).toHaveTextContent('Repository access is unavailable.');
  expect(lostView.container).toHaveTextContent('Inactive');
  expect(lostView.container).toHaveTextContent('repository_id 702551908');
  expect(within(lostView.container).queryByRole('link')).toBeNull();
  // An empty policy is a valid selected version that starts nothing.
  const empty = await loadRepositoryPolicy({ cardRef: { kind: 'Repository', name: 'docs-site', version: '0.3.0' } }, { executor: fixtureExecutor });
  expect(empty.result).toMatchObject({ state: 'populated', data: { selected: true, access: 'granted', readiness: 'none', bindings: [] } });
  expect(render(RepositoryPolicy, empty).container).toHaveTextContent('Version 0.3.0 declares verifier = []. Pull requests start no automatic verification; GitHub access is unaffected.');
  // A version the server has no Repository status for shows its policy and says its readiness is unavailable.
  const unstated = { ...repositories['payments-api@1.4.0'], status: { phase: 'active' } };
  const noStatus = await loadRepositoryPolicy({ cardRef: selected }, { executor: fixtureRecording((request) => (request.op === 'cards.get_by_ref' ? { ok: true, value: exact(unstated as never) } : undefined)).executor });
  expect(noStatus.result).toMatchObject({ state: 'populated', data: { access: 'unavailable', bindings: [{ name: 'pr-review' }, { name: 'dependency-audit' }] } });
  expect((noStatus.result as { data: object }).data).not.toHaveProperty('readiness');
  expect(render(RepositoryPolicy, noStatus).container).toHaveTextContent('This version carries no Repository status.');

  // A refused, missing or foreign Card is the panel's state, with no connection read after it.
  for (const state of ['denied', 'error'] as const) {
    const refused = await loadRepositoryPolicy({ cardRef: selected }, { executor: stateExecutors[state] });
    expect(refused.result.state).toBe(state);
    expect(render(RepositoryPolicy, refused).container.querySelector('table, pre')).toBeNull();
  }
  const missing = fixtureRecording();
  expect((await loadRepositoryPolicy({ cardRef: { ...selected, version: '9.9.9' } }, { executor: missing.executor })).result).toEqual({ state: 'error', problem: notFound });
  expect(ops(missing.calls)).toEqual(['cards.get_by_ref']);
  expect(validatePanel('RepositoryPolicy', { cardRef: VERIFIER })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(render(RepositoryPolicy, { input: { cardRef: selected }, result: { state: 'loading' } }).container).toHaveTextContent('Loading payments-api@1.4.0');
});

test('an accessible repository without a Card shows how to declare one, and an unknown id shows nothing', async () => {
  const declare = await loadRepositoryDeclare({ repositoryId: '741660215' }, { executor: fixtureExecutor });
  expect(declare.result).toMatchObject({ state: 'populated', data: { repositoryId: '741660215', fullName: 'acme/web-checkout', host: 'github.com' } });
  const view = render(RepositoryDeclare, declare);
  expect(within(view.container).getByRole('heading', { level: 1 })).toHaveTextContent('acme/web-checkout');
  expect(view.container).toHaveTextContent('no Repository Card');
  expect(view.container).toHaveTextContent('github · github.com · repository_id 741660215');
  expect(view.container).toHaveTextContent('GitHub access is granted, but nothing is registered. Access alone never creates a Card, binds a Verifier or starts verification.');
  for (const word of ['Not registered', 'Granted', 'Not declared']) expect(view.container).toHaveTextContent(word);
  expect(view.container.querySelector('pre')?.textContent).toContain('[repository.verified_by]\nverifier = [\n  "./review/pr-review.yaml",\n]\nruns_on = { kind = "pull_request" }');
  expect(view.container).toHaveTextContent('wyrd declare wyrd.toml');
  expect(within(view.container).getByRole('link', { name: 'acme/web-checkout ↗' })).toHaveAttribute('href', 'https://github.com/acme/web-checkout');

  // An id the connection does not reach, a foreign one, or one that already has a Card names no repository.
  for (const repositoryId of ['999', '718204331']) {
    const unknown = await loadRepositoryDeclare({ repositoryId }, { executor: fixtureExecutor });
    expect(unknown.result).toMatchObject({ state: 'error', problem: { code: 'WYRD_SPEC_404_NOT_FOUND' } });
    const shown = render(RepositoryDeclare, unknown);
    expect(shown.container.querySelector('pre, dl')).toBeNull();
    expect(shown.container.textContent).not.toMatch(/acme\//);
  }
  // A refused connection read is the panel's state and reads no Card after it.
  const refused = fixtureRecording((request) => (request.op === 'github.get_connection' ? { ok: false, problem: denied } : undefined));
  expect((await loadRepositoryDeclare({ repositoryId: '741660215' }, { executor: refused.executor })).result).toEqual({ state: 'denied', problem: denied });
  expect(ops(refused.calls)).toEqual(['github.get_connection']);
  expect(validatePanel('RepositoryDeclare', { repositoryId: '' })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
});

test('the GitHub integration shows safe connection state and asks before disconnecting', async () => {
  const reads = fixtureRecording();
  const github = await loadGithubIntegration({}, { executor: reads.executor });
  // The connection, then one listing page of reachable repositories: two reads whatever the repository count.
  expect(reads.calls.map((call) => call.request)).toEqual([{ op: 'github.get_connection' }, { op: 'cards.repositories', reachable: true, limit: 200 }]);
  const onaction = vi.fn();
  const view = render(GithubIntegration, { ...github, onaction });
  expect(view.container).toHaveTextContent('Connected');
  for (const fact of ['41822907', 'App wyrd-verify', 'github.com', 'Configured for this deployment']) expect(view.container).toHaveTextContent(fact);
  expect(within(view.container).getByRole('link', { name: 'Manage access on GitHub ↗' })).toHaveAttribute('href', 'https://github.com/apps/wyrd-verify/installations/new');
  const table = within(view.container).getByRole('table');
  expect(within(table).getAllByRole('columnheader').map((cell) => cell.textContent)).toEqual(['GitHub repository', 'repository_id', 'Repository Card (registration is separate)', 'Automatic verification']);
  const rows = within(table).getAllByRole('row');
  expect(rows).toHaveLength(4);
  expect(rows[1]).toHaveTextContent('Repository/payments-api@1.4.0');
  expect(rows[1]).toHaveTextContent('Ready');
  expect(rows[2]).toHaveTextContent('Not configured');
  expect(rows[3]).toHaveTextContent('no Card');
  await fireEvent.click(within(rows[1]).getByRole('button', { name: 'Repository/payments-api@1.4.0' }));
  await fireEvent.click(within(rows[3]).getByRole('button', { name: 'How to declare' }));
  // Disconnect asks first in a native dialog: closing it without confirming sends nothing, confirming sends one intent.
  // jsdom has no modal dialogs, so this drives the dialog's own close event; Chromium proves the real one.
  const dialog = view.container.querySelector('dialog') as HTMLDialogElement;
  const showModal = vi.fn();
  dialog.showModal = showModal;
  await fireEvent.click(within(view.container).getByRole('button', { name: 'Disconnect' }));
  expect(showModal).toHaveBeenCalledOnce();
  expect(onaction).toHaveBeenCalledTimes(2);
  expect(dialog).toHaveTextContent('New verification stops for 2 Repository Cards with access (docs-site, payments-api).');
  expect(dialog).toHaveTextContent('Unfinished executions for those repositories are cancelled.');
  expect(dialog).toHaveTextContent('Recorded executions, verdicts and evidence stay. Repository Cards and versions are unchanged.');
  expect([...dialog.querySelectorAll('button')].map((button) => [button.textContent, button.value])).toEqual([['Cancel', 'cancel'], ['Disconnect GitHub', 'confirm']]);
  expect(dialog.querySelector('form')).toHaveAttribute('method', 'dialog');
  dialog.returnValue = 'cancel';
  await fireEvent(dialog, new Event('close'));
  expect(onaction).toHaveBeenCalledTimes(2);
  dialog.returnValue = 'confirm';
  await fireEvent(dialog, new Event('close'));
  const intents = onaction.mock.calls.map(([intent]) => intent);
  expect(intents).toEqual([
    { name: 'card.open', input: { card_ref: { kind: 'Repository', name: 'payments-api', version: '1.4.0' } } },
    { name: 'repository.declare', input: { repository_id: '741660215' } },
    { name: 'github.disconnect', input: {} }
  ]);
  for (const intent of intents) expect(validateIntent('GithubIntegration', intent)).toEqual(intent);
  // The props and markup carry the redacted view only.
  expect(`${JSON.stringify(github)}${view.container.innerHTML}`).not.toMatch(/secret|private_key|token|pem|webhook/i);

  // A pending or refused action is reported by the host and takes no second press.
  const pending = render(GithubIntegration, { ...github, onaction, actions: { 'github.disconnect': { state: 'pending' } } });
  expect(within(pending.container).getByRole('button', { name: 'Disconnect' })).toBeDisabled();
  const refusedAction = render(GithubIntegration, { ...github, onaction, actions: { 'github.disconnect': { state: 'error', problem: denied } } });
  expect(refusedAction.container).toHaveTextContent(denied.code);
  expect(within(render(GithubIntegration, github).container).getByRole('button', { name: 'Disconnect' })).toBeDisabled();

  // Not connected: one way in, and no repository table.
  const withConnection = (view: object) => fixtureRecording((request) => (request.op === 'github.get_connection' ? { ok: true, value: view as never } : undefined)).executor;
  const none = await loadGithubIntegration({}, { executor: withConnection({ host: 'github.com', app: connection.app, state: 'not_connected', repositories: [] }) });
  const start = render(GithubIntegration, { ...none, onaction });
  expect(start.container).toHaveTextContent('Not connected');
  expect(start.container).toHaveTextContent('GitHub handles App installation, your authorization and which repositories Wyrd may read on github.com.');
  expect(within(start.container).queryByRole('table')).toBeNull();
  await fireEvent.click(within(start.container).getByRole('button', { name: 'Connect GitHub' }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'github.connect', input: {} });
  expect(within(render(GithubIntegration, { ...none, onaction, actions: { 'github.connect': { state: 'pending' } } }).container).getByRole('button', { name: 'Connect GitHub' })).toBeDisabled();
  // Access lost: the state says so and no repository is claimed.
  const lost = render(GithubIntegration, await loadGithubIntegration({}, { executor: withConnection({ ...connection, state: 'suspended', repositories: [] }) }));
  expect(lost.container).toHaveTextContent('Access lost');
  expect(lost.container).toHaveTextContent('No repository access while the installation is suspended or removed. Registered Repository Cards and their history stay readable.');

  // Denied, and an unconfigured App, are the connection's own states; no Card is read after either.
  const notConfigured = { code: 'WYRD_GITHUB_503_NOT_CONFIGURED', title: 'GitHub App not configured', status: 503 };
  for (const problem of [denied, notConfigured]) {
    const refused = fixtureRecording((request) => (request.op === 'github.get_connection' ? { ok: false, problem } : undefined));
    const loaded = await loadGithubIntegration({}, { executor: refused.executor });
    expect(ops(refused.calls)).toEqual(['github.get_connection']);
    const shown = render(GithubIntegration, { ...loaded, onaction });
    expect(shown.container).toHaveTextContent(problem.code);
    expect(within(shown.container).queryByRole('button')).toBeNull();
  }
  // Refused Cards keep the connection and its repositories; registration is then not claimed either way.
  const noCards = await loadGithubIntegration({}, { executor: fixtureRecording((request) => (request.op === 'cards.repositories' ? { ok: false, problem: denied } : undefined)).executor });
  const cardless = render(GithubIntegration, noCards);
  expect(within(cardless.container).getAllByRole('row')).toHaveLength(4);
  expect(cardless.container).toHaveTextContent(`Repository Cards unavailable: ${denied.title} (${denied.code})`);
  expect(cardless.container.textContent).not.toMatch(/no Card|Not declared/);
});

const FACT_COLUMNS = ['generation', 'observed_at', 'head_sha', 'title', 'full_name', 'admission_cause'];
const MEMBER_COLUMNS = [...FACT_COLUMNS, 'verifier_card_uid', 'verifier_ref', 'execution_id', 'admission_disposition', 'refusal_code', 'refusal_message'];
/** One review generation of pull request 7 as admission froze it. */
const generationOf = (generation: string, observed_at: string, head = 'a1', admission_cause = 'opened'): unknown[] => [generation, observed_at, head.padEnd(40, '0'), 'Refund window', 'acme/api', admission_cause];
/** One member row of `review`: its execution of Verifier `name`, admitted or refused with `refusal`. */
const memberOf = (review: readonly unknown[], execution_id: string, name: string, refusal?: readonly [string, string]): unknown[] => [
  ...review,
  `uid-${name}`,
  JSON.stringify({ kind: 'Verifier', name, version: '1.0.0', uid: `uid-${name}` }),
  execution_id,
  refusal ? 'refused' : 'reserved',
  refusal?.[0] ?? null,
  refusal?.[1] ?? null
];
type ReviewRead = 'history' | 'members' | 'executions' | 'outputs';
/**
 * An executor over one pull request's flat review rows: P1 answers `history`,
 * P2 the `members` of the bound generation, P3 the `executions` among the
 * bound ids, P4 the `outputs` of the bound results; `refuse` denies that read.
 * It keeps each statement and the dependent wave it was issued in: a read
 * issued before any earlier read settled shares that read's wave.
 */
function reviewReads({ history = [], members = [], executions = [], outputs = [], refuse }: { history?: unknown[][]; members?: unknown[][]; executions?: unknown[][]; outputs?: unknown[][]; refuse?: ReviewRead }) {
  const statements: { read: ReviewRead; sql: string; params: readonly unknown[]; wave: number }[] = [];
  let settled = 0;
  const kind = (sql: string): ReviewRead =>
    sql.startsWith('SELECT result_id') ? 'outputs' : sql.startsWith('SELECT execution_id') ? 'executions' : sql.includes('GROUP BY') ? 'history' : 'members';
  const answer = (request: WireRequest): WireResult => {
    if (request.op !== 'bifrost.query') return { ok: false, problem: denied };
    const params: readonly unknown[] = request.params ?? [];
    const read = kind(request.sql);
    statements.push({ read, sql: request.sql, params, wave: settled });
    if (read === refuse) return { ok: false, problem: denied };
    const [names, rows] =
      read === 'history'
        ? [FACT_COLUMNS, history]
        : read === 'members'
          ? [MEMBER_COLUMNS, members.filter((row) => row[0] === params[3])]
          : read === 'outputs'
            ? [['result_id', 'execution_id', 'requirements'], outputs.filter((row) => params.includes(row[0]))]
            : [['execution_id', 'verifier_card_uid', 'status', 'verdict', 'result_id'], executions.filter((row) => params.includes(row[0]))];
    return { ok: true, value: { columns: names.map((name) => ({ name, data_type: 'Utf8', nullable: true })), rows, terminal: terminal(rows.length) } };
  };
  const executor: Executor = {
    run: async (batch) => {
      const results = batch.map(answer);
      await Promise.resolve();
      settled += 1;
      return results as never;
    }
  };
  /** The reads in order, and how many dependent waves they took. */
  const reads = () => ({ statements: statements.map((statement) => statement.read), waves: new Set(statements.map((statement) => statement.wave)).size });
  return { executor, statements, reads };
}
const PULL = { host: 'github.com', repository_id: '1', number: 7 };
const outputOf = (result_id: string, requirements: readonly { id: string; outcome: string }[]) => [result_id, null, JSON.stringify(requirements)];

test('a pull request reads its latest review in four statements and four waves at one or fifty members, and each continuation reads only its own page', async () => {
  for (const size of [1, 50]) {
    const latest = generationOf('g2', '2026-10-02T10:00:00Z', 'b2', 'synchronize');
    const members = Array.from({ length: size }, (_, n) => memberOf(latest, `e${n}`, `v${String(n).padStart(2, '0')}`));
    const executions = members.map((member) => [member[8], member[6], 'completed', 'failed', `r${member[8]}`]);
    const outputs = members.map((member) => outputOf(`r${member[8]}`, [{ id: 'approves', outcome: 'failed' }]));
    const table = { history: [latest, generationOf('g1', '2026-10-01T10:00:00Z')], members, executions, outputs };

    // The plain link: P1, then the latest generation's P2, then P3 for its members, then P4 for their results.
    const first = reviewReads(table);
    const loaded = await loadReviewSets(PULL, { executor: first.executor });
    expect(first.reads(), `${size}`).toEqual({ statements: ['history', 'members', 'executions', 'outputs'], waves: 4 });
    expect(loaded.result.state === 'populated' && loaded.result.data.selected?.state === 'populated' && loaded.result.data.selected.data.members).toHaveLength(size);
    // P1 reads by provider identity, never by the Repository name.
    expect(first.statements[0].params).toEqual(['github.com', '1', 7]);
    // P2 reads exactly the selected generation; P3 binds every shown member once; P4 every selected result once.
    expect(first.statements[1].params).toEqual(['github.com', '1', 7, 'g2']);
    expect(first.statements[2].params).toEqual(members.map((member) => member[8]));
    expect(first.statements[3].params).toEqual(members.map((member) => `r${member[8]}`));

    // A pinned generation reads P1 beside P2: three waves.
    const pinned = reviewReads(table);
    await loadReviewSets({ ...PULL, generation: 'g2' }, { executor: pinned.executor });
    expect(pinned.reads(), `${size}`).toEqual({ statements: ['history', 'members', 'executions', 'outputs'], waves: 3 });

    // Following the members reads P2–P4 only; following the history reads P1 only.
    const more = reviewReads(table);
    await loadReview({ ...PULL, members: ['v00', '1.0.0', 'uid-v00', 'e0'] }, 'g2', { executor: more.executor });
    expect(more.reads(), `${size}`).toEqual({ statements: ['members', 'executions', 'outputs'], waves: 3 });
    const older = reviewReads(table);
    await loadReviewHistory({ ...PULL, history: ['2026-10-02T10:00:00Z', 'g2'] }, { executor: older.executor });
    expect(older.reads(), `${size}`).toEqual({ statements: ['history'], waves: 1 });
  }
});

test('review history and members page fifty at a time by their whole order, ties included', async () => {
  // Fifty-one generations, the last two observed at the same instant; fifty-one members, two of the same Verifier name.
  const history = Array.from({ length: 51 }, (_, n) => generationOf(`g${String(99 - n)}`, new Date(Date.UTC(2026, 9, 1) - Math.min(n, 49) * 60_000).toISOString()));
  const review = history[0];
  const members = Array.from({ length: 51 }, (_, n) => memberOf(review, `e${String(n).padStart(2, '0')}`, n === 50 ? 'v49' : `v${String(n).padStart(2, '0')}`));
  const reads = reviewReads({ history, members });

  const first = await loadReviewHistory(PULL, { executor: reads.executor });
  // Fifty are shown; the cursor is the last shown generation's observation and generation.
  expect(first.state === 'populated' && [first.data.reviews.length, first.data.next]).toEqual([50, [history[49][1], history[49][0]]]);
  const page = await loadReview(PULL, 'g99', { executor: reads.executor });
  // Fifty members are shown; the cursor is the last one's Verifier name, version, UID and execution.
  expect(page.state === 'populated' && [page.data.members.length, page.data.next]).toEqual([50, ['v49', '1.0.0', 'uid-v49', 'e49']]);

  // The cursors continue strictly after that row in the same order, so an equal observation or Verifier name is decided by the next key.
  reads.statements.length = 0;
  await loadReviewHistory({ ...PULL, history: first.state === 'populated' ? first.data.next?.slice() : undefined }, { executor: reads.executor });
  expect(reads.statements[0].sql).toContain('AND (observed_at < $4::timestamptz OR (observed_at = $4::timestamptz AND (generation < $5))) GROUP BY');
  expect(reads.statements[0].params).toEqual(['github.com', '1', 7, history[49][1], history[49][0]]);
  await loadReview({ ...PULL, members: page.state === 'populated' ? page.data.next?.slice() : undefined }, 'g99', { executor: reads.executor });
  expect(reads.statements[1].sql).toContain(
    "AND (verifier_ref['name'] > $5 OR (verifier_ref['name'] = $5 AND (verifier_ref['version'] > $6 OR (verifier_ref['version'] = $6 AND (verifier_card_uid > $7 OR (verifier_card_uid = $7 AND (execution_id > $8))))))) ORDER BY verifier_ref['name'], verifier_ref['version'], verifier_card_uid, execution_id LIMIT 51"
  );
});

test('a review keeps each member admission, status, verdict and failed requirement apart, and reads an execution only for its own Verifier', async () => {
  const review = generationOf('g1', '2026-10-01T10:00:00Z');
  const members = [
    memberOf(review, 'e1', 'code-review'),
    memberOf(review, 'e2', 'ci-gate', ['WYRD_VERIFICATION_429_ADMISSION_LIMITED', 'The tenant reached its admission limit.']),
    memberOf(review, 'e3', 'lint'),
    memberOf(review, 'e4', 'style')
  ];
  const table = {
    history: [review],
    members,
    executions: [
      ['e1', 'uid-code-review', 'completed', 'failed', 'r1'],
      ['e2', 'uid-ci-gate', 'errored', null, null],
      // e3 has no readable execution; e4's row belongs to another Verifier.
      ['e4', 'uid-other', 'completed', 'passed', 'r4']
    ],
    outputs: [outputOf('r1', [{ id: 'approves', outcome: 'failed' }, { id: 'green', outcome: 'passed' }]), outputOf('r1', [{ id: 'approves', outcome: 'failed' }])]
  };
  const loaded = await loadReview(PULL, 'g1', { executor: reviewReads(table).executor });
  expect(loaded).toMatchObject({
    state: 'populated',
    data: {
      review: { generation: 'g1', title: 'Refund window', full_name: 'acme/api', admission_cause: 'opened' },
      members: [
        { execution_id: 'e1', verifier: { kind: 'Verifier', name: 'code-review', version: '1.0.0', uid: 'uid-code-review' }, admission_disposition: 'reserved', refusal_code: null },
        { execution_id: 'e2', admission_disposition: 'refused', refusal_code: 'WYRD_VERIFICATION_429_ADMISSION_LIMITED', refusal_message: 'The tenant reached its admission limit.' },
        { execution_id: 'e3', admission_disposition: 'reserved' },
        { execution_id: 'e4', admission_disposition: 'reserved' }
      ],
      executions: { state: 'populated', data: { e1: { status: 'completed', verdict: 'failed', result_id: 'r1' }, e2: { status: 'errored', verdict: null, result_id: null } } },
      failed: { state: 'populated', data: { r1: ['approves'] } }
    }
  });
  expect(loaded.state === 'populated' && Object.keys(loaded.data.executions.state === 'populated' ? loaded.data.executions.data : {})).toEqual(['e1', 'e2']);
  expect(loaded.state === 'populated' && Object.keys(loaded.data)).not.toContain('verdict');

  // A refused requirement read keeps every status and verdict.
  const unjudged = await loadReview(PULL, 'g1', { executor: reviewReads({ ...table, refuse: 'outputs' }).executor });
  expect(unjudged.state === 'populated' && [unjudged.data.executions.state, unjudged.data.failed]).toEqual(['populated', { state: 'denied', problem: denied }]);
  // A refused execution read keeps the recorded members and reads no requirement.
  const unread = reviewReads({ ...table, refuse: 'executions' });
  const kept = await loadReview(PULL, 'g1', { executor: unread.executor });
  expect(kept.state === 'populated' && [kept.data.members.length, kept.data.executions.state, kept.data.failed]).toEqual([4, 'denied', undefined]);
  expect(unread.reads().statements).toEqual(['members', 'executions']);
  // No selected result: no requirement read.
  const open = reviewReads({ ...table, executions: [['e1', 'uid-code-review', 'running', null, null]] });
  await loadReview(PULL, 'g1', { executor: open.executor });
  expect(open.reads().statements).toEqual(['members', 'executions']);
});

test('a pinned review stays exact, a missing pin stays missing, and each read keeps its own state', async () => {
  const latest = generationOf('g2', '2026-10-02T10:00:00Z', 'b2');
  const earlier = generationOf('g1', '2026-10-01T10:00:00Z');
  const table = { history: [latest, earlier], members: [memberOf(latest, 'e2', 'code-review'), memberOf(earlier, 'e1', 'code-review')], executions: [['e1', 'uid-code-review', 'cancelled', null, null]] };

  // No pin selects the newest generation; a pin selects exactly its own, even when older.
  const plain = await loadReviewSets(PULL, { executor: reviewReads(table).executor });
  expect(plain.result.state === 'populated' && plain.result.data.selected).toMatchObject({ state: 'populated', data: { review: { generation: 'g2' } } });
  const pinned = await loadReviewSets({ ...PULL, generation: 'g1' }, { executor: reviewReads(table).executor });
  expect(pinned.result.state === 'populated' && pinned.result.data.selected).toMatchObject({ state: 'populated', data: { review: { generation: 'g1' }, members: [{ execution_id: 'e1' }] } });
  // A pin that is not retained is reported empty beside the history; the latest is never shown in its place.
  const missing = await loadReviewSets({ ...PULL, generation: 'gone' }, { executor: reviewReads(table).executor });
  expect(missing.result.state === 'populated' && [missing.result.data.history.state, missing.result.data.selected?.state]).toEqual(['populated', 'empty']);
  // A continued history page selects nothing rather than guess.
  const older = reviewReads(table);
  const paged = await loadReviewSets({ ...PULL, history: ['2026-10-02T10:00:00Z', 'g2'] }, { executor: older.executor });
  expect(paged.result.state === 'populated' && paged.result.data.selected).toBeUndefined();
  expect(older.reads().statements).toEqual(['history']);

  // With no pin, nothing retained is empty and a refused history is that refusal, after one statement.
  expect((await loadReviewSets(PULL, { executor: reviewReads({}).executor })).result).toMatchObject({ state: 'empty' });
  const refused = reviewReads({ ...table, refuse: 'history' });
  expect((await loadReviewSets(PULL, { executor: refused.executor })).result).toMatchObject({ state: 'denied', problem: denied });
  expect(refused.reads().statements).toEqual(['history']);
  // With a pin, a refused history keeps the pinned review readable.
  const beside = await loadReviewSets({ ...PULL, generation: 'g1' }, { executor: reviewReads({ ...table, refuse: 'history' }).executor });
  expect(beside.result.state === 'populated' && [beside.result.data.history.state, beside.result.data.selected?.state]).toEqual(['denied', 'populated']);
});

test('a pull request shows its reviews, each member with its own admission, status and verdict, and no combined verdict', async () => {
  // Setup: three retained generations; the link is pinned to the first, whose members are a failed review, a refused admission and one with no execution evidence.
  const g3 = generationOf('g3', '2026-10-03T10:00:00Z', 'b2', 'fresh_review');
  const g1 = generationOf('g1', '2026-10-01T10:00:00Z', 'a1', 'opened');
  const table = {
    history: [g3, generationOf('g2', '2026-10-02T10:00:00Z', 'b2', 'synchronize'), g1],
    members: [memberOf(g1, 'e1', 'code-review'), memberOf(g1, 'e2', 'ci-gate', ['WYRD_VERIFICATION_429_ADMISSION_LIMITED', 'The tenant reached its admission limit.']), memberOf(g1, 'e3', 'lint')],
    executions: [
      ['e1', 'uid-code-review', 'completed', 'failed', 'r1'],
      ['e2', 'uid-ci-gate', 'errored', null, null]
    ],
    outputs: [outputOf('r1', [{ id: 'approves', outcome: 'failed' }, { id: 'green', outcome: 'passed' }])]
  };
  const pinned = await loadReviewSets({ ...PULL, generation: 'g1' }, { executor: reviewReads(table).executor });
  const onaction = vi.fn();

  // Action: render it.
  const view = render(ReviewSets, { ...pinned, onaction });
  const page = within(view.container);

  // The pull request is headed by the title its review froze, and links to the provider by the full name it froze.
  expect(page.getByRole('heading', { level: 1 })).toHaveTextContent('Refund window');
  expect(page.getByRole('link', { name: 'acme/api#7 ↗' })).toHaveAttribute('href', 'https://github.com/acme/api/pull/7');
  expect(page.getByRole('link', { name: 'acme/api#7 ↗' })).toHaveAttribute('target', '_blank');
  // Every generation is listed newest first by its recorded cause; the latest is marked and the pinned one is current.
  const rows = within(page.getByRole('navigation', { name: 'Reviews of #7' })).getAllByRole('button');
  expect(rows.map((row) => row.textContent?.replace(/\s+/g, ' ').trim())).toEqual([
    'g3 review requested head b200000 2026-10-03 10:00 UTC · latest',
    'g2 synchronize head b200000 2026-10-02 10:00 UTC',
    'g1 opened head a100000 2026-10-01 10:00 UTC'
  ]);
  expect(rows.map((row) => row.getAttribute('aria-current'))).toEqual([null, null, 'true']);
  expect(page.getByRole('status')).toHaveTextContent('You are viewing earlier review g1. This link stays on it. Latest review g3');
  // Each member keeps its own admission, status, verdict and failed requirements.
  expect(page.getAllByRole('columnheader').map((cell) => cell.textContent)).toEqual(['Execution', 'Verifier', 'Admission', 'Status', 'Verdict', 'Failed requirements', 'Review report']);
  const cells = page.getAllByRole('row').slice(1).map((row) => [...row.querySelectorAll('td')].map((cell) => cell.textContent?.trim()));
  expect(cells).toEqual([
    ['e1', 'code-review@1.0.0', 'reserved', '■completed', '✕failed', 'approves', 'Open review report'],
    ['e2', 'ci-gate@1.0.0', '✕ refusedWYRD_VERIFICATION_429_ADMISSION_LIMITED', '✕errored', 'none', '—', 'Open review report'],
    ['e3', 'lint@1.0.0', 'reserved', 'no execution evidence', 'none', '—', '—']
  ]);
  expect(view.container).toHaveTextContent('Each Verifier records its own status and verdict. A review has no combined verdict.');

  // Action: follow the latest review, open another, open a member and its exact Verifier.
  await fireEvent.click(page.getByRole('button', { name: 'Latest review g3' }));
  await fireEvent.click(rows[1]);
  await fireEvent.click(page.getByRole('button', { name: 'e1' }));
  await fireEvent.click(page.getAllByRole('button', { name: 'Open review report' })[0]);
  await fireEvent.click(page.getByRole('button', { name: 'code-review@1.0.0' }));
  const intents = onaction.mock.calls.map(([intent]) => intent);
  expect(intents).toEqual([
    { name: 'review_set.open', input: {} },
    { name: 'review_set.open', input: { generation: 'g2' } },
    { name: 'record.open', input: { execution_id: 'e1' } },
    { name: 'report.open', input: { execution_id: 'e1' } },
    { name: 'card.open', input: { card_ref: { kind: 'Verifier', name: 'code-review', version: '1.0.0' } } }
  ]);
  for (const intent of intents) expect(validateIntent('ReviewSets', intent)).toEqual(intent);
  view.unmount();

  // In a host that routes each intent to a URL, every navigation is a real link.
  const href = (intent: ActionIntent) => `/to/${intent.name}?${new URLSearchParams(Object.entries(intent.input as Record<string, unknown>).map(([key, value]) => [key, typeof value === 'object' ? JSON.stringify(value) : String(value)]))}`;
  const linked = within(render(ReviewSets, { ...pinned, onaction, link: href }).container);
  const links = within(linked.getByRole('navigation', { name: 'Reviews of #7' })).getAllByRole('link');
  expect(links.map((link) => link.getAttribute('href'))).toEqual(['/to/review_set.open?', '/to/review_set.open?generation=g2', '/to/review_set.open?generation=g1']);
  expect(linked.getByRole('link', { name: 'e1' })).toHaveAttribute('href', '/to/record.open?execution_id=e1');
  expect(linked.getByRole('link', { name: 'code-review@1.0.0' })).toHaveAttribute('href', `/to/card.open?card_ref=${encodeURIComponent(JSON.stringify({ kind: 'Verifier', name: 'code-review', version: '1.0.0' }))}`);
  expect(linked.queryAllByRole('button')).toEqual([]);

  // A host that gives no URL for an intent gets a button for it, never an anchor without a destination.
  const unrouted = render(ReviewSets, { ...pinned, onaction, link: () => undefined });
  expect(unrouted.container.querySelectorAll('a:not([href])')).toHaveLength(0);
});

test('a review says when it is the latest pin, not retained, paged or unavailable', async () => {
  const g2 = generationOf('g2', '2026-10-02T10:00:00Z', 'b2');
  const table = { history: [g2, generationOf('g1', '2026-10-01T10:00:00Z')], members: [memberOf(g2, 'e3', 'code-review')], executions: [['e3', 'uid-code-review', 'running', null, null]] };
  const href = (intent: ActionIntent) => `/to?${new URLSearchParams(Object.entries(intent.input as Record<string, unknown>).map(([key, value]) => [key, typeof value === 'object' ? JSON.stringify(value) : String(value)]))}`;

  // A link pinned to the latest review says so; a running member's report waits for it to settle.
  const latest = render(ReviewSets, await loadReviewSets({ ...PULL, generation: 'g2' }, { executor: reviewReads(table).executor }));
  expect(within(latest.container).getByRole('status')).toHaveTextContent('Pinned to g2, the latest review when this link was made. Follow the latest review');
  expect(latest.container).toHaveTextContent('after it settles');

  // A pinned review that is not retained is reported; the latest is offered, never shown in its place.
  const gone = render(ReviewSets, await loadReviewSets({ ...PULL, generation: 'gone' }, { executor: reviewReads(table).executor }));
  expect(within(gone.container).getByRole('status')).toHaveTextContent('Review gone is not retained for this pull request. Latest review');
  expect(gone.container.querySelector('table')).toBeNull();

  // An unavailable execution read is said beside the recorded members.
  const unread = render(ReviewSets, await loadReviewSets(PULL, { executor: reviewReads({ ...table, refuse: 'executions' }).executor }));
  expect(unread.container).toHaveTextContent(`Execution status is unavailable: ${denied.title} (${denied.code})`);
  expect([...unread.container.querySelectorAll('tbody td')].map((cell) => cell.textContent?.trim())).toContain('unavailable');

  // More history and members than one page: each pager link keeps the selection; the earlier page offers the first.
  const many = Array.from({ length: 51 }, (_, n) => generationOf(`h${String(99 - n)}`, new Date(Date.UTC(2026, 9, 1) - n * 60_000).toISOString()));
  const crowd = Array.from({ length: 51 }, (_, n) => memberOf(many[0], `m${String(n).padStart(2, '0')}`, `v${String(n).padStart(2, '0')}`));
  const paged = within(render(ReviewSets, { ...(await loadReviewSets(PULL, { executor: reviewReads({ history: many, members: crowd }).executor })), link: href }).container);
  expect(paged.getByRole('heading', { name: 'Reviews · 50+' })).toBeInTheDocument();
  expect(paged.getByRole('link', { name: 'Older reviews' })).toHaveAttribute('href', `/to?${new URLSearchParams({ generation: 'h99', history: JSON.stringify([many[49][1], 'h50']) })}`);
  expect(paged.getByRole('link', { name: 'More members' })).toHaveAttribute('href', `/to?${new URLSearchParams({ generation: 'h99', members: JSON.stringify(['v49', '1.0.0', 'uid-v49', 'm49']) })}`);
  const after = within(render(ReviewSets, { ...(await loadReviewSets({ ...PULL, generation: 'h99', members: ['v49', '1.0.0', 'uid-v49', 'm49'] }, { executor: reviewReads({ history: many, members: [] }).executor })), link: href }).container);
  expect(after.getByRole('status')).toHaveTextContent('No more members of this review are retained. First members');

  // Empty, denied, error and loading are the panel's states, with no table.
  expect(render(ReviewSets, await loadReviewSets(PULL, { executor: reviewReads({}).executor })).container).toHaveTextContent('No review is retained for this pull request.');
  for (const state of ['denied', 'error'] as const) {
    const refused = await loadReviewSets(PULL, { executor: stateExecutors[state] });
    expect(refused.result.state).toBe(state);
    expect(render(ReviewSets, refused).container.querySelector('table, nav')).toBeNull();
  }
  expect(render(ReviewSets, { input: PULL, result: { state: 'loading' } }).container).toHaveTextContent('Loading reviews of #7');
});

test('an executions list names the pull request of each row and opens its review sets', async () => {
  // Setup: one pull request execution of Repository api and one execution that is not from a pull request.
  const columns = ['recorded_at', 'pull_request', 'status', 'verdict', 'execution_id', 'review_set', 'pr_repository', 'pr_host', 'pr_repository_id', 'pr_number'].map((name) => ({ name, data_type: 'Utf8', nullable: true }));
  const rows = [
    ['2026-10-20T11:58:02.412000Z', 'api#7', 'completed', 'passed', 'e1', 'g1', 'api', 'github.com', '42', 7],
    ['2026-10-20T11:57:00.000000Z', null, 'completed', 'failed', 'e2', null, null, null, null, null]
  ];
  const input: Parameters<typeof loadRecordTable>[0] = { signal: 'executions', columns: ['recorded_at', 'pull_request', 'status', 'verdict'], where: [{ column: 'pull_request', value: 'api#7' }] };
  expect(validatePanel('RecordTable', input)).toMatchObject({ input });
  expect(validatePanel('FacetRail', { signal: 'executions', facets: ['pull_request'] })).toMatchObject({ component: 'FacetRail' });
  const onaction = vi.fn();

  // Action: render the list and press the pull request of the first row.
  const list = render(RecordTable, { input, result: { state: 'populated', data: { rows: { columns, rows, terminal: terminal(2) } } }, onaction });
  expect(within(list.container).getByRole('columnheader', { name: /Pull request/ })).toBeInTheDocument();
  await fireEvent.click(within(list.container).getByRole('button', { name: 'api#7' }));

  // The exact review set the row belongs to is opened, and the row itself is not.
  const intents = onaction.mock.calls.map(([intent]) => intent);
  expect(intents).toEqual([{ name: 'pull_request.open', input: { repository: 'api', number: 7, host: 'github.com', repository_id: '42', generation: 'g1' } }]);
  expect(validateIntent('RecordTable', intents[0])).toEqual(intents[0]);
  // A row that is not from a pull request names none.
  expect(within(list.container).getAllByRole('button', { name: /#/ })).toHaveLength(1);
});

test('an execution of a pull request names it and opens the review that admitted it', async () => {
  // Setup: the settled execution, admitted for pull request 482 of github.com repository 718204331 in review g1 of policy payments-api.
  const admitted = { host: 'github.com', repository_id: '718204331', number: 482, base: { ref: 'main', sha: 'b1' }, head: { ref: 'refund-window', sha: '9f2c1ab0c4' } };
  const reads = fixtureRecording((request) =>
    request.op === 'verification.get_execution'
      ? { ok: true, value: { ...executionStatus[EXECUTIONS.settled], pull_request: admitted } }
      : request.op === 'bifrost.query' && request.sql.includes('FROM bifrost.github.pull_request_reviews')
        ? { ok: true, value: { columns: ['repository', 'generation'].map((name) => ({ name, data_type: 'Utf8', nullable: true })), rows: [['payments-api', 'g1']], terminal: terminal(1) } }
        : undefined
  );
  const onaction = vi.fn();

  // Action: load and render it, then press its pull request.
  const loaded = await loadExecution({ executionId: EXECUTIONS.settled, node: 'none' }, { executor: reads.executor });
  const view = render(VerificationExecution, { ...loaded, onaction });
  await fireEvent.click(within(view.container).getByRole('button', { name: 'payments-api#482' }));

  // Its one review row is read by provider identity and execution; the link carries that identity and is pinned to the admitting generation.
  const review = reads.calls.map((call) => call.request).filter((request) => request.op === 'bifrost.query' && request.sql.includes('pull_request_reviews'));
  expect(review.map((request) => request.op === 'bifrost.query' && request.params)).toEqual([['github.com', '718204331', 482, EXECUTIONS.settled]]);
  expect(view.container).toHaveTextContent('head 9f2c1ab');
  expect(onaction).toHaveBeenLastCalledWith({ name: 'pull_request.open', input: { repository: 'payments-api', number: 482, host: 'github.com', repository_id: '718204331', generation: 'g1' } });
  expect(validateIntent('VerificationExecution', onaction.mock.lastCall?.[0])).toEqual(onaction.mock.lastCall?.[0]);

  // An execution that is not from a pull request reads no review row and shows no pull request.
  const plain = fixtureRecording();
  const other = await loadExecution({ executionId: EXECUTIONS.settled, node: 'none' }, { executor: plain.executor });
  expect(plain.calls.some((call) => call.request.op === 'bifrost.query' && call.request.sql.includes('pull_request_reviews'))).toBe(false);
  expect(render(VerificationExecution, other).container).not.toHaveTextContent('Pull request');
});

test("a pull request execution shows its recorded GitHub delivery apart from its verdict, and other work shows none", async () => {
  // Setup: one settled pull request execution whose recorded verdict stays the same across every delivery outcome.
  const admitted = { host: 'github.com', repository_id: '718204331', number: 482, base: { ref: 'main', sha: 'b1' }, head: { ref: 'refund-window', sha: '9f2c1ab0c4' } };
  const settledStatus = executionStatus[EXECUTIONS.settled];
  const open = async (github_delivery?: CardTypes.GithubDelivery, refuse?: string, recorded: Partial<typeof settledStatus> = {}) => {
    const reads = fixtureRecording((request) =>
      request.op === 'verification.get_execution'
        ? { ok: true, value: { ...settledStatus, ...recorded, pull_request: admitted, ...(github_delivery === undefined ? {} : { github_delivery }) } }
        : request.op === refuse
          ? { ok: false, problem: { code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 } }
          : undefined
    );
    const loaded = await loadExecution({ executionId: EXECUTIONS.settled, node: 'none' }, { executor: reads.executor });
    return { reads, view: render(VerificationExecution, loaded) };
  };
  const delivery = (view: { container: HTMLElement }) => view.container.querySelector('[data-github-delivery]');
  const verdict = settledStatus.result?.outcome.verdict;

  // Action and outcome: each recorded outcome reads as itself, beside the unchanged status and verdict.
  const delivered = await open({ status: 'delivered' });
  expect(delivery(delivered.view)).toHaveAttribute('data-github-delivery', 'delivered');
  expect(within(delivered.view.container).getByText('GitHub delivery')).toBeInTheDocument();
  expect(delivery(delivered.view)).toHaveTextContent('delivered');
  expect(delivered.view.container.querySelector('[data-verdict]')).toHaveAttribute('data-verdict', verdict);
  expect(delivered.view.container.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', settledStatus.status);
  delivered.view.unmount();

  // A provider refusal is a recorded delivery failure, not a failed verification; refused anchors are named, not moved.
  const failed = await open({ status: 'failed', reason: 'github_refused', problems: [{ finding: 'f-2', reason: 'anchor_out_of_range' }] });
  expect(delivery(failed.view)).toHaveAttribute('data-github-delivery', 'failed');
  expect(delivery(failed.view)).toHaveTextContent('failed');
  expect(delivery(failed.view)).toHaveTextContent('GitHub refused the write');
  expect(delivery(failed.view)).toHaveTextContent('f-2');
  expect(delivery(failed.view)).toHaveTextContent('lines beyond the file');
  expect(failed.view.container.querySelector('[data-verdict]')).toHaveAttribute('data-verdict', verdict);
  expect(failed.view.container.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', settledStatus.status);
  failed.view.unmount();

  const skipped = await open({ status: 'skipped', reason: 'superseded' });
  expect(delivery(skipped.view)).toHaveAttribute('data-github-delivery', 'skipped');
  expect(delivery(skipped.view)).toHaveTextContent('a newer source superseded it');
  skipped.view.unmount();

  // Nothing recorded yet reads as pending, never as queued verification work.
  const pending = await open({ status: 'pending' });
  expect(delivery(pending.view)).toHaveTextContent('pending');
  expect(delivery(pending.view)).not.toHaveTextContent('queued');
  pending.view.unmount();

  // A cancelled member's own error is labelled as the execution's, apart from its still-pending delivery.
  const cancelled = await open({ status: 'pending' }, undefined, { status: 'cancelled', result: undefined, error: { code: 'pull_request_superseded', message: 'a newer head replaced this review set' } });
  const executionError = within(cancelled.view.container).getByRole('note', { name: 'Execution error' });
  expect(executionError).toHaveTextContent('Execution error');
  expect(executionError).toHaveTextContent('pull_request_superseded: a newer head replaced this review set');
  expect(delivery(cancelled.view)).toHaveAttribute('data-github-delivery', 'pending');
  expect(delivery(cancelled.view)).not.toHaveTextContent('queued');
  expect(delivery(cancelled.view)).not.toHaveTextContent('pull_request_superseded');
  expect(cancelled.view.container.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', 'cancelled');
  cancelled.view.unmount();

  // An unreadable Verifier definition does not erase the readable delivery.
  const undefinedVerifier = await open({ status: 'failed', reason: 'github_unavailable' }, 'cards.get_by_ref');
  expect(delivery(undefinedVerifier.view)).toHaveTextContent('GitHub stayed unavailable through every retry');
  undefinedVerifier.view.unmount();

  // No delivery read is added: the status read is the only source.
  expect(delivered.reads.calls.filter((call) => call.request.op === 'verification.get_execution')).toHaveLength(1);

  // Work that is not from a pull request has no delivery section.
  const plain = await loadExecution({ executionId: EXECUTIONS.settled, node: 'none' }, { executor: fixtureRecording().executor });
  const other = render(VerificationExecution, plain);
  expect(other.container).not.toHaveTextContent('GitHub delivery');
  expect(other.container.querySelector('[data-github-delivery]')).toBeNull();
  other.unmount();

  // A refused status read is that refusal, never a fabricated provider state.
  const refused = fixtureRecording((request) => (request.op === 'verification.get_execution' ? { ok: false, problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND', title: 'Execution not found', status: 404 } } : undefined));
  const unread = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.settled, node: 'none' }, { executor: refused.executor }));
  expect(unread.container).toHaveTextContent('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND');
  expect(unread.container).not.toHaveTextContent('GitHub delivery');
});

test('an execution whose Verifier definition is refused still lets a reader select what was recorded', async () => {
  // Setup: a settled execution the reader may open, and a Verifier Card the reader may not.
  const refusal = { code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 };
  const reads = fixtureRecording((request) => (request.op === 'cards.get_by_ref' ? { ok: false, problem: refusal } : undefined));
  const onaction = vi.fn();

  // Action: load it with nothing selected and render it.
  const loaded = await loadExecution({ executionId: EXECUTIONS.settled, node: 'none' }, { executor: reads.executor });
  const view = render(VerificationExecution, { ...loaded, onaction });

  // The definition stays refused and no graph is drawn from the recorded facts.
  expect(view.container.querySelector('[data-part="Verifier definition"]')).toHaveTextContent(refusal.code);
  expect(view.container.querySelector('[data-node]')).toBeNull();

  // The recorded requirements and the steps that recorded an invocation are listed, each with its recorded state.
  const recorded = within(view.container).getByRole('group', { name: 'Recorded without the definition' });
  const names = within(recorded).getAllByRole('button').map((button) => button.textContent?.replace(/\s+/g, ' ').trim());
  expect(names).toEqual(['Requirement classified passed', 'Requirement policy-followed failed', 'Requirement has-answer passed', 'Step read-photo succeeded', 'Step score succeeded', 'Step classify succeeded', 'Step summarise succeeded']);

  // Pressing one selects it through the same intent the graph sends.
  await fireEvent.click(within(recorded).getByRole('button', { name: /Step score/ }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.select', input: { node: 'step:score' } });
  await fireEvent.click(within(recorded).getByRole('button', { name: /Requirement policy-followed/ }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.select', input: { node: 'req:policy-followed' } });
  view.unmount();

  // A selected step shows its recorded invocation and outputs with the definition still refused.
  const step = render(VerificationExecution, await loadExecution({ executionId: EXECUTIONS.settled, node: 'step:score' }, { executor: reads.executor }));
  expect(step.container).toHaveTextContent('attempt 2');
  expect(within(step.container).getByRole('button', { name: 'Preview' })).toBeInTheDocument();
  expect(within(within(step.container).getByRole('group', { name: 'Recorded without the definition' })).getByRole('button', { name: /Step score/ })).toHaveAttribute('aria-pressed', 'true');
});

test('a requirement judged once per item stays one selectable entry with every judgment when the definition is refused', async () => {
  // Setup: a settled execution that judged `classified` for two items, and a Verifier Card the reader may not read.
  const refusal = { code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 };
  const settled = executionStatus[EXECUTIONS.settled];
  const outcome = settled.result!.outcome;
  const repeated = {
    ...settled,
    result: { ...settled.result!, outcome: { ...outcome, requirements: [{ ...outcome.requirements[0], item_index: 0 }, { ...outcome.requirements[0], item_index: 1, outcome: 'failed' as const, reason: 'item 1 has two labels' }] } }
  };
  const reads = fixtureRecording((request) =>
    request.op === 'cards.get_by_ref' ? { ok: false, problem: refusal } : request.op === 'verification.get_execution' ? { ok: true, value: repeated } : undefined
  );
  const onaction = vi.fn();

  // Action: open it with nothing selected, then select the requirement.
  const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.settled, node: 'none' }, { executor: reads.executor })), onaction });
  const recorded = () => within(view.container).getByRole('group', { name: 'Recorded without the definition' });
  const entries = within(recorded()).getAllByRole('button', { name: /Requirement classified/ });
  expect(entries.map((button) => button.textContent?.replace(/\s+/g, ' ').trim())).toEqual(['Requirement classified 1 of 2 failed']);
  await fireEvent.click(entries[0]);
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.select', input: { node: 'req:classified' } });

  // The host answers with the refreshed selection: one pressed entry, both item judgments, and no drawn graph.
  await view.rerender({ ...(await loadExecution({ executionId: EXECUTIONS.settled, node: 'req:classified' }, { executor: reads.executor })), onaction });
  expect(within(recorded()).getByRole('button', { name: /Requirement classified/ })).toHaveAttribute('aria-pressed', 'true');
  const judgments = [...view.container.querySelectorAll('.judgment')].map((each) => [each.getAttribute('data-outcome'), each.textContent?.replace(/\s+/g, ' ')]);
  expect(judgments.map(([outcome]) => outcome)).toEqual(['passed', 'failed']);
  expect(judgments[0][1]).toContain('item 0');
  expect(judgments[1][1]).toContain('item 1');
  expect(judgments[1][1]).toContain('item 1 has two labels');
  expect(view.container.querySelector('[data-node]')).toBeNull();
});

test('a requirement settled while other work runs stays readable from its recorded invocation when the definition is refused', async () => {
  // Setup: a running execution with no result that has recorded one requirement judgment, and a Verifier Card the reader may not read.
  const refusal = { code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 };
  const items: CardTypes.ExecutionInvocation[] = [
    ...invocations[EXECUTIONS.running],
    { state: 'requirement', producer: { step_id: 'has-answer', attempt: 1, item_index: null, iteration_index: 2 }, outcome: 'failed', speculation: 'none', reason: 'the answer is empty' }
  ];
  const page: CardTypes.InvocationPage = { execution_id: EXECUTIONS.running, status: 'running', items, next_cursor: null, history: { acknowledged: 0, pending: 0, failed: 0 } };
  const reads = fixtureRecording((request) =>
    request.op === 'cards.get_by_uid'
      ? { ok: false, problem: refusal }
      : request.op === 'verification.list_invocations'
        ? { ok: true, value: page }
        : undefined
  );
  const onaction = vi.fn();

  // Action: open it with nothing selected, then select the recorded requirement.
  const view = render(VerificationExecution, { ...(await loadExecution({ executionId: EXECUTIONS.running, node: 'none' }, { executor: reads.executor })), onaction });
  const recorded = () => within(view.container).getByRole('group', { name: 'Recorded without the definition' });
  const names = within(recorded()).getAllByRole('button').map((button) => button.textContent?.replace(/\s+/g, ' ').trim());
  expect(names).toEqual(['Requirement has-answer failed', 'Step read-photo succeeded', 'Step score succeeded', 'Step classify started']);
  await fireEvent.click(within(recorded()).getByRole('button', { name: /Requirement has-answer/ }));
  expect(onaction).toHaveBeenLastCalledWith({ name: 'execution.select', input: { node: 'req:has-answer' } });

  // The host answers with the refreshed selection: its recorded outcome, reason and exact invocation, beside a running execution with no verdict.
  await view.rerender({ ...(await loadExecution({ executionId: EXECUTIONS.running, node: 'req:has-answer' }, { executor: reads.executor })), onaction });
  expect(within(recorded()).getByRole('button', { name: /Requirement has-answer/ })).toHaveAttribute('aria-pressed', 'true');
  const judgment = view.container.querySelector('.judgment');
  expect(judgment).toHaveAttribute('data-outcome', 'failed');
  expect(judgment).toHaveTextContent('the answer is empty');
  expect(judgment).toHaveTextContent('iteration 2 · attempt 1');
  expect(view.container).not.toHaveTextContent('Not judged yet.');
  expect(view.container.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', 'running');
  expect(view.container.querySelector('[data-verdict]')).toHaveTextContent('none while running');
});
