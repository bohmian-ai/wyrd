import type { CardTypes } from 'wyrd-ai';
import { expect, test } from 'vitest';
import {
  loadExecutionDiscovery,
  loadFacetRail,
  loadMetric,
  loadMetricKeys,
  loadMetricNames,
  METRIC_GROUP_KEYS,
  METRIC_NAMES,
  loadRecordTable,
  loadStatStrip,
  listQuery,
  loadMetricCadence,
  metricResolution,
  snapCadence,
  seriesLabelsQuery,
  validatePanel,
  wyrdProblem,
  type Executor,
  type WireRequest,
  type WireResult
} from 'wyrd-ai-ui/loaders';
import { presetLabel, rangeLabel, readInstant } from './TimePicker.svelte';
import { actions as dashboardActions, load as loadDashboard } from '../routes/t/[tenantKey]/observe/dashboards/[id]/+page.server';
import { load as loadDashboards } from '../routes/t/[tenantKey]/observe/dashboards/+page.server';
import { GET as readDashboardAccess } from '../routes/t/[tenantKey]/observe/dashboards/[id]/access/+server';
import { GET as readPickerCharts } from '../routes/t/[tenantKey]/observe/dashboards/charts/+server';
import { actions as cardDetailActions } from '../routes/t/[tenantKey]/cards/detail/+page.server';
import { DETAIL_PARAMS, closed, groupColumns, listInputs, listParams, moved, population, readState, selectedMetric, step, writeState, zoomed } from './observe-host';

const RANGE = { from: '2026-10-20T00:00:00Z', to: '2026-10-21T00:00:00Z' };
const EMPTY = { columns: [], rows: [], terminal: { outcome: 'success', row_count: 0, warnings: [] } };

/** An executor answering each read with `answer` and recording every request. */
function recording(answer: (request: WireRequest) => WireResult) {
  const calls: WireRequest[] = [];
  const executor: Executor = {
    run: (requests) => Promise.resolve(requests.map((request) => (calls.push(request), answer(request)))) as never
  };
  return { executor, calls };
}

/** Validation normalizes to `normalized`; every query is empty. */
const normalizing = (normalized: string) => (request: WireRequest): WireResult =>
  request.op === 'bifrost.validate_predicate'
    ? { ok: true, value: { expression: normalized } }
    : ({ ok: true, value: EMPTY } as never);

test('observe signal planning and interactions', async () => {
  // A predicate is validated against the signal's own table before any read, then ANDed in parentheses.
  const logs = recording(normalizing('severity_number >= 17 OR body_text LIKE \'%refund%\''));
  const list = await loadRecordTable(
    { signal: 'logs', where: [{ column: 'service_name', value: 'support-desk' }], where_sql: "severity_number>=17 or body_text like '%refund%'" },
    { executor: logs.executor, range: RANGE }
  );
  expect(logs.calls[0]).toEqual({
    op: 'bifrost.validate_predicate',
    namespace: 'bifrost.logs',
    name: 'records',
    expression: "severity_number>=17 or body_text like '%refund%'"
  });
  expect(list.executed?.sql).toContain("AND service_name = $3 AND (severity_number >= 17 OR body_text LIKE '%refund%')");
  expect(list.executed?.params).toEqual([RANGE.from, RANGE.to, 'support-desk']);
  expect(logs.calls).toHaveLength(2);

  // Facets and the strip read the same normalized predicate; trace roots find it on any span of the trace.
  // Panels of one refresh share its context, so the predicate is validated once for all of them.
  const spans = recording(normalizing('http_response_status_code = 404'));
  const refresh = { executor: spans.executor, range: RANGE };
  await Promise.all([
    loadFacetRail({ signal: 'traces', facets: ['name', 'service_name'], where_sql: 'http_response_status_code=404' }, refresh),
    loadStatStrip({ stats: ['traces', 'errors'], where_sql: 'http_response_status_code=404' }, refresh)
  ]);
  const roots = await loadRecordTable({ signal: 'traces', where_sql: 'http_response_status_code=404' }, refresh);
  const queries = spans.calls.filter((call) => call.op === 'bifrost.query');
  expect(spans.calls.filter((call) => call.op === 'bifrost.validate_predicate')).toHaveLength(1);
  expect(queries).toHaveLength(2 + 2 + 1);
  for (const call of queries) expect(call.op === 'bifrost.query' && call.sql).toContain('(http_response_status_code = 404)');
  expect(roots.executed?.sql).toContain('parent_span_id IS NULL AND trace_id IN (SELECT trace_id FROM bifrost.traces.spans WHERE');

  // The Logs timeline counts log records under the logs predicate; severity is the recorded number.
  const timeline = recording(normalizing("body_text LIKE '%refund%'"));
  await loadStatStrip(
    { stats: ['logs', 'log_errors'], where: [{ column: 'severity_text', value: 'ERROR' }], where_sql: "body_text like '%refund%'" },
    { executor: timeline.executor, range: RANGE }
  );
  expect(timeline.calls[0]).toMatchObject({ op: 'bifrost.validate_predicate', namespace: 'bifrost.logs', name: 'records' });
  const logReads = timeline.calls.filter((call) => call.op === 'bifrost.query');
  // Both stats count the same records, so one read answers them; errors are that read's FILTER.
  expect(logReads).toHaveLength(1);
  for (const call of logReads) expect(call.op === 'bifrost.query' && call.sql).toMatch(/FROM bifrost\.logs\.records WHERE .*severity_text = \$\d.*\(body_text LIKE '%refund%'\)/);
  expect(logReads[0].op === 'bifrost.query' && logReads[0].sql).toContain('count(*) AS s0, count(*) FILTER (WHERE severity_number >= 17) AS s1, count(*) FILTER (WHERE severity_number >= 17) AS m1 FROM');
  expect(validatePanel('StatStrip', { stats: ['logs', 'spans'], where: [{ column: 'severity_text', value: 'ERROR' }] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('StatStrip', { stats: ['logs'], where: [{ column: 'name', value: 'x' }] })).toMatchObject({ detail: expect.stringContaining('name is not a logs column') });

  // A refused predicate stops the panel with its stable problem and issues no dependent read.
  for (const [problem, state] of [
    [wyrdProblem('validation', 'unknown column'), 'error'],
    [{ code: 'WYRD_VALA_400_QUERY_INVALID_SQL', title: 'Invalid SQL', status: 400 }, 'error'],
    [{ code: 'WYRD_VALA_403_QUERY_FORBIDDEN', title: 'Forbidden', status: 403 }, 'denied']
  ] as const) {
    const refused = recording(() => ({ ok: false, problem }));
    const panels = [
      await loadRecordTable({ signal: 'spans', where_sql: 'id = 1; DROP TABLE x' }, { executor: refused.executor, range: RANGE }),
      await loadFacetRail({ signal: 'spans', facets: ['name'], where_sql: 'id = 1; DROP TABLE x' }, { executor: refused.executor, range: RANGE }),
      await loadStatStrip({ stats: ['spans'], where_sql: 'id = 1; DROP TABLE x' }, { executor: refused.executor, range: RANGE })
    ];
    for (const panel of panels) expect(panel.result).toEqual({ state, problem });
    expect(refused.calls.map((call) => call.op)).toEqual(Array(3).fill('bifrost.validate_predicate'));
  }

  // A blank predicate asks nothing and adds nothing.
  const blank = recording(normalizing(''));
  const plain = await loadRecordTable({ signal: 'metrics', where_sql: '   ' }, { executor: blank.executor, range: RANGE });
  expect(blank.calls.map((call) => call.op)).toEqual(['bifrost.query']);
  expect(plain.executed?.sql).not.toContain('AND (');

  // The panel schemas bound the predicate and keep it off gateway stats.
  expect(validatePanel('RecordTable', { signal: 'logs', where_sql: 'x'.repeat(8193) })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('StatStrip', { stats: ['calls'], where_sql: 'name = 1' })).toMatchObject({
    detail: 'StatStrip input.where_sql: span predicates do not apply to gateway tokens, calls or cost'
  });

  // The host keeps the whole investigation in the URL and plans valid shared loader inputs from it.
  const shared = new URLSearchParams({
    signal: 'logs',
    last: '6h',
    tz: 'local',
    where: JSON.stringify([{ column: 'service_name', value: 'support-desk' }]),
    where_sql: 'severity_number >= 17',
    group: 'severity_text',
    columns: JSON.stringify(['body_text', 'severity_text']),
    live: '1'
  });
  const state = readState(shared);
  expect(readState(writeState(state))).toEqual(state);
  expect(readState(new URLSearchParams())).toMatchObject({ signal: 'traces', mode: 'traces', last: '1h', tz: 'utc', where: [], where_sql: '', live: false });
  expect(readState(new URLSearchParams({ signal: 'nope', where: '{bad', columns: '[1]' }))).toMatchObject({ signal: 'traces', where: [], columns: undefined, by: undefined });
  // The Metrics recorded-points inspector is reader-opened URL state; no other signal carries it.
  const inspecting = readState(new URLSearchParams({ signal: 'metrics', points: '1' }));
  expect(inspecting.points).toBe(true);
  expect(writeState(inspecting).get('points')).toBe('1');
  expect(readState(writeState(closed(inspecting))).points).toBe(true);
  expect(readState(new URLSearchParams({ signal: 'metrics' })).points).toBe(false);
  expect(readState(new URLSearchParams({ signal: 'logs', points: '1' })).points).toBe(false);
  expect(writeState({ ...inspecting, signal: 'logs' }).has('points')).toBe(false);
  // An absolute range needs both bounds; it applies over the preset, which a reset returns to.
  expect(readState(new URLSearchParams({ from: RANGE.from }))).toMatchObject({ from: undefined, to: undefined });
  const inputs = listInputs(state);
  for (const [component, input] of [['FacetRail', inputs.facets], ['RecordTable', inputs.list]] as const)
    expect(validatePanel(component, input)).not.toHaveProperty('code');
  expect(inputs.list).toEqual({
    signal: 'logs',
    where: [{ column: 'service_name', value: 'support-desk' }],
    where_sql: 'severity_number >= 17',
    columns: ['body_text', 'severity_text'],
    groupBy: 'severity_text',
    live: true
  });
  expect(inputs.facets).toMatchObject({ signal: 'logs', where_sql: 'severity_number >= 17' });
  expect(inputs.series).toBeUndefined();
  // A column the signal does not have is dropped; grouping by an unshown column also reads it.
  expect(listInputs({ ...state, columns: ['nope'], group: 'event_name' }).list).toMatchObject({ columns: expect.arrayContaining(['event_name']), groupBy: 'event_name' });
  expect(listInputs(readState(new URLSearchParams({ mode: 'spans' }))).list).toEqual({ signal: 'spans', where: [] });

  // The time picker reads now, now-2h, yesterday and ISO times in the chosen zone, and refuses anything else.
  const now = Date.parse('2026-10-20T12:30:00Z');
  expect(readInstant('now', 'utc', now)).toBe(now);
  expect(readInstant('now-2h', 'utc', now)).toBe(now - 7_200_000);
  expect(readInstant('yesterday', 'utc', now)).toBe(Date.parse('2026-10-19T00:00:00Z'));
  expect(readInstant('2026-10-13 19:02:10', 'utc', now)).toBe(Date.parse('2026-10-13T19:02:10Z'));
  expect(readInstant('2026-10-13T19:02:10+02:00', 'local', now)).toBe(Date.parse('2026-10-13T17:02:10Z'));
  expect(readInstant('2026-10-13 19:02', 'local', now)).toBe(new Date(2026, 9, 13, 19, 2).getTime());
  for (const bad of ['', 'later', 'now+1h', '2026-13-45']) expect(readInstant(bad, 'utc', now)).toBeUndefined();
  expect(presetLabel('1h')).toBe('Last 1 hour');
  expect(presetLabel('30d')).toBe('Last 30 days');
  expect(rangeLabel({ from: '2026-10-13T19:02:10Z', to: '2026-10-13T19:14:40Z' }, 'utc')).toBe('19:02:10 → 19:14:40');
  expect(rangeLabel({ from: '2026-10-13T19:02:10Z', to: 'yesterday' }, 'utc')).toBe('2026-10-13 19:02 → invalid time');

  // The list load never reads the open record's params, so opening one reloads nothing else.
  const withRecord = new URLSearchParams(writeState({ ...state, trace: 'a'.repeat(32), span: 'b'.repeat(16) }));
  const listOnly = listParams(withRecord);
  for (const name of DETAIL_PARAMS) expect(listOnly.get(name)).toBeNull();
  expect(readState(listOnly)).toEqual(closed(readState(withRecord)));

  // Intents become URL steps: filters dedupe, a brush zooms every panel, records open, queries open in Query.
  const traces = readState(new URLSearchParams());
  const facet = { name: 'facet.filter', input: { signal: 'traces', column: 'service_name', value: 'api' } };
  const filtered = step((step(traces, facet, '/') as { state: ReturnType<typeof readState> }).state, facet, '/') as { state: ReturnType<typeof readState> };
  expect(filtered.state.where).toEqual([{ column: 'service_name', value: 'api' }]);
  const excluded = step(traces, { name: 'record.filter', input: { signal: 'traces', column: 'kind', value: 2, not: true } }, '/');
  expect('state' in excluded && excluded.state.where).toEqual([{ column: 'kind', value: 2, not: true }]);
  const brushed = step({ ...traces, last: '6h' }, { name: 'chart.range', input: { from: '2026-10-20T01:00:00.000Z', to: '2026-10-20T02:00:00.000Z' } }, '/');
  expect('state' in brushed && brushed.state).toMatchObject({ last: '6h', from: '2026-10-20T01:00:00.000Z', to: '2026-10-20T02:00:00.000Z' });
  expect(readState(writeState((brushed as { state: ReturnType<typeof readState> }).state))).toEqual((brushed as { state: ReturnType<typeof readState> }).state);
  expect(zoomed(traces, Date.parse(RANGE.from), Date.parse(RANGE.to))).toMatchObject({ from: '2026-10-20T00:00:00.000Z', to: '2026-10-21T00:00:00.000Z' });
  const trace = 'a'.repeat(32);
  const opened = step(traces, { name: 'record.open', input: { trace_id: trace, span_id: 'b'.repeat(16) } }, '/') as { state: ReturnType<typeof readState> };
  expect(opened.state).toMatchObject({ trace, span: 'b'.repeat(16) });
  expect(closed(opened.state)).toEqual(traces);
  const fromLogs = step(state, { name: 'record.open', input: { trace_id: trace } }, '/') as { state: ReturnType<typeof readState> };
  expect(fromLogs.state).toMatchObject({ signal: 'traces', trace, where: [], where_sql: '', columns: undefined, last: '6h', tz: 'local' });
  const log = { time_unix_nano: '1', wyrd_row_id: '019a0000000070008000000000000001' };
  const record = step(state, { name: 'record.open', input: { log } }, '/') as { state: ReturnType<typeof readState> };
  expect(readState(writeState(record.state)).log).toEqual(log);
  const inspect = step(traces, { name: 'record.open_in_query', input: { sql: 'SELECT $1', params: ['x'] } }, '/t/acme/observe?live=1');
  expect('query' in inspect && Object.fromEntries(inspect.query)).toEqual({ sql: 'SELECT $1', params: '["x"]', back: '/t/acme/observe?live=1' });
  const spanStep = step(opened.state, { name: 'record.logs', input: { trace_id: trace, span_id: 'b'.repeat(16) } }, '/') as { state: ReturnType<typeof readState> };
  expect(spanStep.state).toMatchObject({ signal: 'logs', trace: undefined, span: undefined, last: opened.state.last, where: [{ column: 'trace_id', value: trace }, { column: 'span_id', value: 'b'.repeat(16) }] });
  // Ids are binary columns, so the filter binds their hex text through decode.
  const spanLogs = listQuery({ signal: 'logs', where: [...spanStep.state.where] }, RANGE);
  expect(spanLogs.sql).toContain("trace_id = decode($3, 'hex') AND span_id = decode($4, 'hex')");
  expect(spanLogs.params.slice(2)).toEqual([trace, 'b'.repeat(16)]);
  expect(step(traces, { name: 'card.open', input: {} }, '/')).toHaveProperty('unavailable');

  // Metric points list integers as exact decimal text, nested counts as exact text with their structure kept.
  const points = listQuery({ signal: 'metrics', columns: ['metric_name', 'int_value', 'double_value', 'histogram_count', 'bucket_counts', 'positive_buckets'] }, RANGE).sql;
  expect(points).toMatch(/^SELECT metric_name, CAST\(int_value AS VARCHAR\) AS int_value, double_value, CAST\(histogram_count AS VARCHAR\) AS histogram_count, CAST\(bucket_counts AS VARCHAR\[\]\) AS bucket_counts, /);
  expect(points).toContain("named_struct('offset', positive_buckets['offset'], 'bucket_counts', CAST(positive_buckets['bucket_counts'] AS VARCHAR[])) END AS positive_buckets");
  // The host plans a series only for one metric selected by name, type and unit, with the meaning, calculation and view the URL names.
  const meaning = [
    { column: 'metric_name', value: 'ui.requests' },
    { column: 'metric_type', value: 'sum' },
    { column: 'unit', value: '1' },
    { column: 'aggregation_temporality', value: 2 },
    { column: 'is_monotonic', value: true }
  ];
  const metrics = readState(new URLSearchParams({ signal: 'metrics', where: JSON.stringify(meaning), agg: 'sum', by: JSON.stringify(['service_name']) }));
  expect(selectedMetric(metrics)).toEqual({ metric: 'ui.requests', type: 'sum', unit: '1', temporality: 2, monotonic: true });
  expect(groupColumns(metrics)).toContain('service_name');
  expect(readState(writeState(metrics))).toEqual(metrics);
  const selected = { metric: 'ui.requests', type: 'sum', unit: '1', temporality: 2, monotonic: true, where: meaning };
  expect(listInputs(metrics).series).toEqual({ ...selected, aggregation: 'sum', by: ['service_name'] });
  expect(listInputs({ ...metrics, agg: undefined, by: undefined }).series).toEqual(selected);
  expect(listInputs({ ...metrics, apart: true }).series).toEqual({ ...selected, apart: true });
  expect(listInputs({ ...metrics, where: meaning.slice(0, 2) }).series).toBeUndefined();
  // A histogram names its view and never an aggregation; the view survives the URL and a new population clears it.
  const histogram = readState(new URLSearchParams({ signal: 'metrics', where: JSON.stringify([meaning[0], { column: 'metric_type', value: 'histogram' }, { column: 'unit', value: 's' }, { column: 'aggregation_temporality', value: 1 }]), agg: 'max', view: 'distribution' }));
  expect(histogram.view).toBe('distribution');
  expect(readState(writeState(histogram))).toEqual(histogram);
  expect(listInputs(histogram).series).toMatchObject({ type: 'histogram', unit: 's', temporality: 1, view: 'distribution' });
  expect(listInputs(histogram).series).not.toHaveProperty('aggregation');
  expect(population(histogram).view).toBeUndefined();
  expect(readState(new URLSearchParams({ view: 'heatmap' })).view).toBeUndefined();
});

test('lists sort by a column on the server and page by keyset cursor', async () => {
  // Forward past a row: beyond its service, an empty service last, else the same service and older, else the same instant and a later id.
  const after = listQuery({ signal: 'spans', sort: { column: 'service_name', desc: false }, after: ['api', '2026-10-20T01:00:00.000000001Z', 'aa', 'bb'] }, RANGE);
  expect(after.sql).toContain(
    "WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND " +
      "(service_name > $3 OR service_name IS NULL OR (service_name = $3 AND (start_time_unix_nano < $4::timestamptz OR " +
      "(start_time_unix_nano = $4::timestamptz AND (encode(trace_id, 'hex') > $5 OR (encode(trace_id, 'hex') = $5 AND (encode(span_id, 'hex') > $6))))))) " +
      "ORDER BY service_name ASC NULLS LAST, start_time_unix_nano DESC, encode(trace_id, 'hex') ASC, encode(span_id, 'hex') ASC LIMIT 51"
  );
  expect(after.params).toEqual([RANGE.from, RANGE.to, 'api', '2026-10-20T01:00:00.000000001Z', 'aa', 'bb']);
  // Backward before an empty value: every non-empty value precedes it, and the order reverses with empty values first.
  const before = listQuery({ signal: 'spans', sort: { column: 'service_name', desc: false }, before: [null, '2026-10-20T01:00:00Z', 'aa', 'bb'] }, RANGE);
  expect(before.sql).toContain('(service_name IS NOT NULL OR (service_name IS NULL AND (start_time_unix_nano > $3::timestamptz OR');
  expect(before.sql).toContain("ORDER BY service_name DESC NULLS FIRST, start_time_unix_nano ASC, encode(trace_id, 'hex') DESC, encode(span_id, 'hex') DESC LIMIT 51");
  // A list whose columns omit the cursor columns still reads them.
  expect(listQuery({ signal: 'logs', columns: ['body_text'], sort: { column: 'severity_number', desc: true } }, RANGE).sql).toMatch(
    /^SELECT body_text, encode\(trace_id, 'hex'\) AS trace_id, encode\(span_id, 'hex'\) AS span_id, encode\(wyrd_row_id, 'hex'\) AS wyrd_row_id, severity_number, time_unix_nano FROM/
  );
  // Ids and counts are not sortable, a cursor matches its sort, and metric points page by instant and wyrd_row_id but never sort.
  expect(validatePanel('RecordTable', { signal: 'traces', sort: { column: 'trace_id', desc: true } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('RecordTable', { signal: 'traces', after: ['2026-10-20T01:00:00Z', 'aa'] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('RecordTable', { signal: 'metrics', after: ['2026-10-20T01:00:00Z'] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('RecordTable', { signal: 'metrics', after: ['2026-10-20T01:00:00Z', '0a'] })).not.toHaveProperty('code');
  expect(validatePanel('RecordTable', { signal: 'metrics', sort: { column: 'metric_name', desc: false } })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(listQuery({ signal: 'metrics', after: ['2026-10-20T01:00:00Z', '0a'] }, RANGE).params).toEqual([RANGE.from, RANGE.to, '2026-10-20T01:00:00Z', '0a']);
  expect(validatePanel('RecordTable', { signal: 'traces', sort: { column: 'duration_nano', desc: true }, after: [5, '2026-10-20T01:00:00Z', 'aa', 'bb'] })).not.toHaveProperty('code');

  // One row past the limit says an older page exists; its cursor is the last row shown.
  const columns = ['start_time_unix_nano', 'name', 'service_name', 'duration_nano', 'status_code', 'trace_id', 'span_id'].map((name) => ({ name, data_type: 'Utf8', nullable: true }));
  const rows = (n: number) => ({ ...EMPTY, columns, rows: Array.from({ length: n }, (_, at) => [`t${at}`, 'n', 's', at, 0, `trace${at}`, `span${at}`]) });
  const answer = (n: number) => (request: WireRequest): WireResult => ({ ok: true, value: (request as { sql: string }).sql.includes('AS spans') ? EMPTY : rows(n) }) as never;
  const first = await loadRecordTable({ signal: 'spans', limit: 2 }, { executor: recording(answer(3)).executor, range: RANGE });
  expect(first.result).toMatchObject({ state: 'populated', data: { page: { older: ['t1', 'trace1', 'span1'], newer: undefined } } });
  expect((first.result as { data: { rows: { rows: readonly unknown[] } } }).data.rows.rows).toHaveLength(2);
  // A page read backward shows in list order; at the start it reads the first page again forward.
  const back = await loadRecordTable({ signal: 'spans', limit: 2, before: ['t9', 'x', 'y'] }, { executor: recording(answer(3)).executor, range: RANGE });
  expect(back.result).toMatchObject({ data: { rows: { rows: [['t1'], ['t0']].map(([t]) => expect.arrayContaining([t])) }, page: { older: ['t0', 'trace0', 'span0'], newer: ['t1', 'trace1', 'span1'] } } });
  const start = recording(answer(1));
  const restarted = await loadRecordTable({ signal: 'spans', limit: 2, before: ['t9', 'x', 'y'] }, { executor: start.executor, range: RANGE });
  expect(start.calls).toHaveLength(2);
  expect((start.calls[1] as { sql: string }).sql).toContain('ORDER BY start_time_unix_nano DESC');
  expect(restarted.result).toMatchObject({ data: { page: { older: undefined, newer: undefined } } });
  // Every metric point and log record has a unique server-stamped wyrd_row_id, so equal timestamps keep full pages and advance cleanly.
  const pointColumns = ['time_unix_nano', 'metric_name', 'wyrd_row_id'].map((name) => ({ name, data_type: 'Utf8', nullable: false }));
  const points = (keys: readonly (readonly [string, string])[]) => () => ({ ok: true, value: { ...EMPTY, columns: pointColumns, rows: keys.map(([time, rowId], at) => [time, `p${at}`, rowId]) } }) as never;
  const tiedMetrics = await loadRecordTable({ signal: 'metrics', limit: 2 }, { executor: recording(points([['t1', '01'], ['t1', '02'], ['t1', '03']])).executor, range: RANGE });
  expect(tiedMetrics.result).toMatchObject({ data: { rows: { rows: [['t1', 'p0', '01'], ['t1', 'p1', '02']] }, page: { older: ['t1', '02'], newer: undefined } } });

  // The sort and cursor round-trip through the URL; sorting and another list return to the first page, opening a record keeps it.
  const paged = readState(new URLSearchParams({ sort: 'duration_nano:desc', after: JSON.stringify([5, 't', 'a', 'b']) }));
  expect(paged).toMatchObject({ sort: { column: 'duration_nano', desc: true }, page: { after: [5, 't', 'a', 'b'] } });
  expect(readState(writeState(paged))).toEqual(paged);
  expect(listInputs(paged).list).toMatchObject({ sort: { column: 'duration_nano', desc: true }, after: [5, 't', 'a', 'b'] });
  expect(listInputs({ ...paged, sort: { column: 'trace_id', desc: true } }).list).not.toHaveProperty('after');
  const resorted = step(paged, { name: 'record.sort', input: { column: 'name', desc: false } }, '/');
  expect(resorted).toEqual({ state: { ...paged, sort: { column: 'name', desc: false }, page: undefined } });
  expect(step(paged, { name: 'record.page', input: { before: [1, 't', 'a', 'b'] } }, '/')).toEqual({ state: { ...paged, page: { before: [1, 't', 'a', 'b'] } } });
  expect(moved(paged, { ...paged, where: [{ column: 'name', value: 'x' }] }).page).toBeUndefined();
  expect(moved(paged, { ...paged, trace: 'aa' }).page).toEqual(paged.page);
});

test('the metric rail searches names on the server and reads at most one past its cap', async () => {
  const { executor, calls } = recording(normalizing(''));
  const loaded = await loadMetricNames({ where: [{ column: 'service_name', value: 'checkout' }, { column: 'metric_name', value: 'old' }], search: '  Duration ' }, { executor, range: RANGE });
  const [read] = calls;
  expect(read.op).toBe('bifrost.query');
  if (read.op !== 'bifrost.query') return;
  // The rail reads the series index over the hours the range overlaps, never the points.
  expect(read.sql).toContain("FROM bifrost.metrics.series WHERE hour_unix_nano >= date_bin(INTERVAL '1 hour', $1::timestamptz) AND hour_unix_nano < $2::timestamptz AND service_name = $3 AND strpos(lower(metric_name), lower($4)) > 0");
  expect(read.sql).not.toContain('bifrost.metrics.points');
  expect(read.sql).not.toContain('metric_name = ');
  expect(read.sql).toMatch(new RegExp(`LIMIT ${METRIC_NAMES + 1}$`));
  expect(read.params).toEqual([RANGE.from, RANGE.to, 'checkout', 'Duration']);
  expect(read.max_rows).toBe(METRIC_NAMES + 1);
  expect(loaded).toMatchObject({ state: 'empty', reason: 'No metric names hold “Duration”.' });
});

test('group keys are offered from at most 100 of the metric series index rows', async () => {
  const sets = { columns: ['attributes', 'resource', 'scope'].map((name) => ({ name, data_type: 'Utf8', nullable: true })), rows: [['{"http.route":"/a","code":200}', '{"host.name":"h"}', null], ['{"http.route":"/b"}', 'not json', '[1]']], terminal: EMPTY.terminal };
  const { executor, calls } = recording((request) => ({ ok: true, value: request.op === 'bifrost.query' && request.sql.includes('LIMIT 100') ? sets : EMPTY }) as never);
  const sampled = (call: (typeof calls)[number]) => call.op === 'bifrost.query' && call.sql.includes('LIMIT 100');
  // Drawing a metric never samples its keys; the picker asks for them when the reader opens it.
  await loadMetric({ metric: 'm', type: 'gauge', unit: '1' }, { executor, range: RANGE });
  expect(calls.filter(sampled)).toEqual([]);
  const offered = await loadMetricKeys({ metric: 'm' }, { executor, range: RANGE });
  const [sample] = calls.filter(sampled);
  expect(calls.filter(sampled)).toHaveLength(1);
  expect(sample?.op === 'bifrost.query' && sample.sql).toContain("FROM bifrost.metrics.series WHERE hour_unix_nano >= date_bin(INTERVAL '1 hour', $1::timestamptz) AND hour_unix_nano < $2::timestamptz AND metric_name = $3");
  expect(offered).toEqual({ state: 'populated', data: [...METRIC_GROUP_KEYS, 'attributes.code', 'attributes.http.route', 'resource.host.name'] });
  // A failed sample offers the promoted columns alone; any key can still be typed.
  const failing = recording((request) => (request.op === 'bifrost.query' ? { ok: false, problem: { code: 'WYRD_VALA_500_QUERY_FAILED', title: 'Query failed', status: 500 } } : { ok: true, value: EMPTY }) as never);
  expect(await loadMetricKeys({ metric: 'm' }, { executor: failing.executor, range: RANGE })).toEqual({ state: 'populated', data: METRIC_GROUP_KEYS });
});

test('a metric reads only its selected calculation, at a fixed statement cost whatever its group count', async () => {
  const column = (name: string) => ({ name, data_type: 'Utf8', nullable: true });
  /** A selection of `n` groups, largest first, and an empty chart for any other read. */
  const selecting = (n: number, cells: (index: number) => unknown[], names: readonly string[]) => (request: WireRequest): WireResult =>
    ({ ok: true, value: request.op === 'bifrost.query' && request.max_rows === 21 ? { ...EMPTY, columns: names.map(column), rows: Array.from({ length: Math.min(n, 21) }, (_, at) => cells(at)) } : EMPTY }) as never;
  const COUNTER = { metric: 'm', type: 'sum', unit: '1', temporality: 2, monotonic: true } as const;
  const HISTOGRAM = { metric: 'h', type: 'histogram', unit: 's', temporality: 2 } as const;
  const params = (call: WireRequest) => (call.op === 'bifrost.query' ? (call.params ?? []) : []);
  for (const n of [1, 50]) {
    // Ungrouped, one chart statement; grouped, the selection then the chart; apart, the labels beside the chart.
    const plain = recording(selecting(n, () => [], []));
    await loadMetric(COUNTER, { executor: plain.executor, range: RANGE });
    expect(plain.calls).toHaveLength(1);
    const grouped = recording(selecting(n, (at) => [`g${at}`, n - at], ['g1', 'measure']));
    const keyed = await loadMetric({ ...COUNTER, by: ['service_name'] }, { executor: grouped.executor, range: RANGE });
    expect(grouped.calls).toHaveLength(2);
    // Up to twenty groups are all kept; past twenty, the first ten, and the title says so.
    const kept = n > 20 ? 10 : n;
    expect(params(grouped.calls[1])).toEqual(expect.arrayContaining(Array.from({ length: kept }, (_, at) => `g${at}`)));
    expect(params(grouped.calls[1])).not.toContain(`g${kept}`);
    expect(keyed.chart.input.title?.includes('the 10 largest of more than 20 groups')).toBe(n > 20);
    const apart = recording(selecting(n, (at) => [`0${at}`, n - at], ['series', 'measure']));
    await loadMetric({ ...COUNTER, apart: true }, { executor: apart.executor, range: RANGE });
    expect(apart.calls).toHaveLength(3);
    expect(params(apart.calls[2]).slice(3)).toEqual(Array.from({ length: kept }, (_, at) => `0${at}`));
    // A histogram always selects its layouts first, then reads the one selected view.
    for (const view of ['percentiles', 'rate', 'distribution'] as const) {
      const layouts = recording(selecting(n, (at) => ['s', 2, [at], n - at], ['unit', 'aggregation_temporality', 'explicit_bounds', 'measure']));
      await loadMetric({ ...HISTOGRAM, view }, { executor: layouts.executor, range: RANGE });
      expect(layouts.calls).toHaveLength(2);
    }
  }
  // An empty selection reads no chart; an unplotted type reads nothing.
  const none = recording(selecting(0, () => [], []));
  expect((await loadMetric({ ...COUNTER, by: ['service_name'] }, { executor: none.executor, range: RANGE })).chart.result.state).toBe('empty');
  expect(none.calls).toHaveLength(1);
  const summary = recording(selecting(0, () => [], []));
  expect((await loadMetric({ metric: 'q', type: 'summary', unit: 's' }, { executor: summary.executor, range: RANGE })).chart.result).toMatchObject({ state: 'error' });
  expect(summary.calls).toEqual([]);
  // A refused key reads nothing, whether or not the chart is grouped.
  for (const input of [{ ...COUNTER, by: ['body_text'] }, { ...COUNTER, where: [{ column: 'body_text', value: 'x' }] }]) {
    const refused = recording(selecting(0, () => [], []));
    expect((await loadMetric(input, { executor: refused.executor, range: RANGE })).chart.result).toMatchObject({ state: 'error' });
    expect(refused.calls).toEqual([]);
  }
  // A validated WHERE costs one validation however many statements follow.
  const validated = recording(normalizing('service_name IS NOT NULL'));
  await loadMetric({ ...COUNTER, apart: true, where_sql: 'service_name IS NOT NULL' }, { executor: validated.executor, range: RANGE });
  expect(validated.calls.filter((call) => call.op === 'bifrost.validate_predicate')).toHaveLength(1);
});

test('cumulative timelines resolve by the measured export cadence, probing at most twice', async () => {
  // At most 301 evaluations, at least 15 seconds apart; the window spans four cadences and at least one step past one.
  expect(metricResolution({ from: '2026-10-20T00:00:00Z', to: '2026-10-20T01:00:00Z' })).toEqual({ step: 15, window: 60 });
  expect(metricResolution({ from: '2026-10-20T00:00:00Z', to: '2026-10-20T01:00:00Z' }, 30)).toEqual({ step: 30, window: 120 });
  expect(metricResolution(RANGE)).toEqual({ step: 288, window: 303 });
  expect(metricResolution(RANGE, 60)).toEqual({ step: 300, window: 360 });
  // A cadence wider than the range leaves the base step.
  expect(metricResolution({ from: '2026-10-20T00:00:00Z', to: '2026-10-20T00:05:00Z' }, 600)).toEqual({ step: 15, window: 2400 });
  // A sample count snaps to the nearest common cadence; fewer than two samples, or more than 900 seconds apart, measure none.
  expect([snapCadence(600, 40), snapCadence(600, 21), snapCadence(600, 1), snapCadence(3600, 3)]).toEqual([15, 30, null, null]);
  const probed = (samples: readonly (number | null)[]) => {
    let at = 0;
    return recording(() => ({ ok: true, value: { ...EMPTY, columns: [{ name: 'samples', data_type: 'Int64', nullable: true }], rows: [[samples[at++] ?? null]] } }) as never);
  };
  const COUNTER = { metric: 'm', type: 'sum', unit: '1', temporality: 2, monotonic: true } as const;
  const ten = probed([40]);
  expect(await loadMetricCadence(COUNTER, { executor: ten.executor, range: RANGE })).toEqual({ state: 'populated', data: { cadence: 15 } });
  expect(ten.calls.map((call) => call.op === 'bifrost.query' && call.params?.[1])).toEqual(['600 seconds']);
  const hour = probed([1, 12]);
  expect(await loadMetricCadence(COUNTER, { executor: hour.executor, range: RANGE })).toEqual({ state: 'populated', data: { cadence: 300 } });
  expect(hour.calls.map((call) => call.op === 'bifrost.query' && call.params?.[1])).toEqual(['600 seconds', '3600 seconds']);
  const unmeasured = probed([null, 1]);
  expect(await loadMetricCadence(COUNTER, { executor: unmeasured.executor, range: RANGE })).toEqual({ state: 'populated', data: { cadence: null } });
  expect(unmeasured.calls).toHaveLength(2);
  // Delta histograms, Distribution and every level probe nothing.
  for (const input of [
    { metric: 'h', type: 'histogram', unit: 's', temporality: 1 },
    { metric: 'h', type: 'histogram', unit: 's', temporality: 2, view: 'distribution' as const },
    { metric: 'g', type: 'gauge', unit: '1' }
  ]) {
    const quiet = probed([40]);
    expect(await loadMetricCadence(input, { executor: quiet.executor, range: RANGE })).toEqual({ state: 'populated', data: { cadence: null } });
    expect(quiet.calls).toEqual([]);
  }
});


import { fireEvent, render, waitFor, within } from '@testing-library/svelte';
import { vi } from 'vitest';
import { goto, invalidate, invalidateAll } from '$app/navigation';
import { EXECUTIONS, executions, fixtureExecutor, PROMPT, SERVICE, stateExecutors, VERIFIER, VERIFIER_UIDS, verifiers } from '$lib/ui-fixtures';
import { VERIFY_FACETS, readExecution, verifyInputs, verifyStep, writeExecution } from '$lib/verify-host';
import { load as loadExecutionPage } from '../routes/t/[tenantKey]/verify/executions/[executionId]/+page.server';
import ExecutionPage from '../routes/t/[tenantKey]/verify/executions/[executionId]/+page.svelte';
import { PUT as saveFeedback } from '../routes/t/[tenantKey]/verify/executions/[executionId]/feedback/+server';
import { load as loadCardDetail } from '../routes/t/[tenantKey]/cards/detail/+page.server';
import CardDetail from '../routes/t/[tenantKey]/cards/detail/+page.svelte';
import { load as loadVerify } from '../routes/t/[tenantKey]/verify/+page.server';
import VerifyPage from '../routes/t/[tenantKey]/verify/+page.svelte';
import { load as loadObserve } from '../routes/t/[tenantKey]/observe/+layout.server';

// The page's reads run through the fixture executor here; the real BFF path is the integration journey's.
const host = vi.hoisted(() => ({ executor: undefined as Executor | undefined }));
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: () => host.executor }));
vi.mock('$app/navigation', () => ({ goto: vi.fn(async () => {}), invalidate: vi.fn(async () => {}), invalidateAll: vi.fn(async () => {}), replaceState: vi.fn() }));

test('a Card page reads its Card once and lists versions only when a chooser or Versions tab asks, once', async () => {
  const requests: WireRequest[] = [];
  host.executor = { run: (batch, signal) => (requests.push(...batch), fixtureExecutor.run(batch, signal)) };
  const open = async (ref: { kind: string; name: string; version: string }, extra: Record<string, string> = {}) => {
    requests.length = 0;
    const url = new URL(`http://ui.test/t/acme/cards/detail?${new URLSearchParams({ ...ref, ...extra })}`);
    await loadCardDetail({ locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url) } as never);
    const own = (request: WireRequest) => 'card_ref' in request && request.card_ref.name === ref.name && request.card_ref.version === ref.version;
    return {
      cardReads: requests.filter((request) => request.op === 'cards.get_by_ref' && own(request)).length,
      versionListings: requests.filter((request) => request.op === 'cards.list' && request.name === ref.name).length
    };
  };
  for (const ref of [SERVICE, PROMPT, { kind: 'Verifier', name: 'ticket-policy', version: '1.1.0' }]) {
    expect(await open(ref), `${ref.kind} ${ref.name}@${ref.version}`).toEqual({ cardReads: 1, versionListings: 0 });
    expect(await open(ref, { chooser: '' }), `${ref.kind} chooser`).toEqual({ cardReads: 1, versionListings: 1 });
    // The open chooser and the Versions tab show the same first page, so they share one listing.
    expect(await open(ref, { chooser: '', tab: 'versions' }), `${ref.kind} chooser and Versions`).toEqual({ cardReads: 1, versionListings: 1 });
  }
  expect(requests.find((request) => request.op === 'cards.list')).toMatchObject({ order: 'version_desc', include_prerelease: true, limit: 50, cursor: null });
});

test('a Card page starts its overview reads once the Card is readable, while an open chooser still lists versions', async () => {
  // Version listings are held until released; every other read answers from the fixtures.
  const started: WireRequest['op'][] = [];
  const held: (() => void)[] = [];
  const deferred = (root: Executor): Executor => ({
    run: (batch, signal) => {
      started.push(...batch.map((request) => request.op));
      const answer = () => (batch[0].op === 'cards.get_by_ref' ? root : fixtureExecutor).run(batch, signal);
      return batch.some((request) => request.op === 'cards.list') ? new Promise<void>((release) => held.push(release)).then(answer) : answer();
    }
  });
  const open = (root: Executor, ref: { kind: string; name: string; version: string } = PROMPT) => {
    started.length = 0;
    held.length = 0;
    host.executor = deferred(root);
    const url = new URL(`http://ui.test/t/acme/cards/detail?${new URLSearchParams({ ...ref, chooser: '' })}`);
    return loadCardDetail({ locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url) } as never) as Promise<Record<string, unknown>>;
  };

  // A readable Card: the related pages have started while the version listing is still pending.
  const page = open(fixtureExecutor);
  await waitFor(() => expect(started.filter((op) => op === 'cards.related')).toHaveLength(2));
  expect(held).toHaveLength(1);
  held[0]();
  expect(Object.keys(await page)).toEqual(expect.arrayContaining(['header', 'facts', 'relationships', 'prompt']));

  // A denied or absent Card starts no dependent read and lists no versions.
  for (const [root, ref] of [[stateExecutors.denied, PROMPT], [fixtureExecutor, { ...PROMPT, version: '9.9.9' }]] as const) {
    const refused = await open(root, ref);
    expect(started, `${ref.version}`).toEqual(['cards.get_by_ref']);
    expect(Object.keys(refused)).not.toContain('relationships');
  }
});

test('an exact Verifier Card page shows its definition, versions and where it runs', async () => {
  const requests: WireRequest[] = [];
  const through = (executor: Executor): Executor => ({ run: (batch, signal) => (requests.push(...batch), executor.run(batch, signal)) });
  const open = async (search: string, executor = fixtureExecutor) => {
    host.executor = through(executor);
    requests.length = 0;
    const url = new URL(`http://ui.test/t/acme/cards/detail${search}`);
    const data = await loadCardDetail({ locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url) } as never);
    return render(CardDetail, { data: { ...data, tenant: { key: 'acme', name: 'Acme' } } } as never);
  };

  // The exact version: header, Graph/Files/YAML tabs, description, graph, where it runs, relationships and metadata.
  const page = await open('?kind=Verifier&name=ticket-policy&version=1.1.0');
  await waitFor(() => expect(page.container.querySelector('[data-node="step:classify"]')).toBeInTheDocument());
  expect(page.getByRole('heading', { level: 2, name: 'ticket-policy' })).toBeInTheDocument();
  expect(page.container).toHaveTextContent('Verifier / ticket-policy@1.1.0');
  const tabs = within(page.getByRole('navigation', { name: 'ticket-policy sections' }));
  expect(tabs.getAllByRole('link').map((tab) => tab.textContent)).toEqual(['Graph', 'Files', 'YAML']);
  expect(tabs.getByRole('link', { name: 'Graph' })).toHaveAttribute('aria-current', 'page');
  expect(tabs.getByRole('link', { name: 'YAML' })).toHaveAttribute('href', '/t/acme/cards/detail?kind=Verifier&name=ticket-policy&version=1.1.0&tab=yaml');
  expect(page.container).toHaveTextContent('A support ticket follows the refund policy.');
  expect(page.container.querySelectorAll('[data-node]')).toHaveLength(9);
  expect(page.getByRole('region', { name: 'Runs on' })).toHaveTextContent('component agent · schedule 0 * * * * Europe/Berlin');
  expect(page.getByRole('region', { name: 'Relationships' })).toBeInTheDocument();
  // No version carries a newer-version note; Results in Verify opens the list filtered to this exact Verifier version.
  expect(page.queryByText(/You are viewing/)).toBeNull();
  expect(page.getByRole('link', { name: 'Results in Verify' })).toHaveAttribute(
    'href',
    `/t/acme/verify?${new URLSearchParams({ where: JSON.stringify([{ column: 'verifier_card_uid', value: verifiers['ticket-policy@1.1.0'].metadata.uid }]) })}`
  );
  // Only exact Card reads: the header gates the rest, and nothing reads executions or telemetry.
  expect(new Set(requests.map((request) => request.op))).toEqual(new Set(['cards.get_by_ref', 'cards.related']));
  expect(requests.filter((request) => request.op === 'cards.get_by_ref').every((request) => 'version' in request.card_ref && /^\d/.test(request.card_ref.version))).toBe(true);
  // Where it runs reads one page of its owners in one related read, never one read per owner; Relationships reads one page of the other inbound kinds, so no Card is in both.
  expect(requests.filter((request) => request.op === 'cards.related')).toEqual([
    {
      op: 'cards.related',
      card_ref: { kind: 'Verifier', name: 'ticket-policy', version: '1.1.0' },
      direction: 'inbound',
      kinds: ['Data', 'Model', 'Artifact', 'Experiment', 'Prompt', 'Mcp', 'Audit', 'Verifier', 'Trigger', 'Operator', 'Repository'],
      cursor: null
    },
    { op: 'cards.related', card_ref: { kind: 'Verifier', name: 'ticket-policy', version: '1.1.0' }, direction: 'inbound', kinds: ['Agent', 'Service'], include_spec: true, cursor: null }
  ]);

  // Version navigation is exact and read-only: the chooser is a link that opens on this URL, and each version is that version's URL.
  expect(page.getByRole('link', { name: 'Choose another version of ticket-policy' })).toHaveAttribute('href', '/t/acme/cards/detail?kind=Verifier&name=ticket-policy&version=1.1.0&chooser=');
  page.unmount();
  const choosing = await open('?kind=Verifier&name=ticket-policy&version=1.1.0&chooser=');
  await waitFor(() => expect(choosing.getByRole('navigation', { name: 'Versions of ticket-policy' })).toBeInTheDocument());
  expect(within(choosing.getByRole('navigation', { name: 'Versions of ticket-policy' })).getAllByRole('link').map((each) => each.textContent)).toEqual(['v1.1.0', 'v1.0.0']);
  expect(choosing.getByRole('link', { name: 'v1.0.0' })).toHaveAttribute('href', '/t/acme/cards/detail?kind=Verifier&name=ticket-policy&version=1.0.0');
  choosing.unmount();
  const runsOn = await open('?kind=Verifier&name=ticket-policy&version=1.1.0');
  await waitFor(() => expect(runsOn.getByRole('region', { name: 'Runs on' })).toBeInTheDocument());
  // Opening a binding owner follows its exact reference.
  await fireEvent.click(within(runsOn.getByRole('region', { name: 'Runs on' })).getByRole('button', { name: `${SERVICE.name}@${SERVICE.version}` }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/cards/detail?kind=Service&name=support-api&version=1.0.0', expect.anything());
  runsOn.unmount();

  // An older version draws its own graph and has no binding; it reads no other version to say which is newer.
  const older = await open('?kind=Verifier&name=ticket-policy&version=1.0.0');
  await waitFor(() => expect(older.container.querySelector('[data-node="req:has-answer"]')).toBeInTheDocument());
  expect(older.queryByText(/You are viewing/)).toBeNull();
  expect(requests.map((request) => request.op)).not.toContain('cards.list');
  expect(older.container.querySelectorAll('[data-node]')).toHaveLength(2);
  expect(older.getByRole('region', { name: 'Runs on' })).toHaveTextContent('No binding runs this exact version.');
  older.unmount();

  // The YAML tab shows the Card as returned and loads no graph.
  const yaml = await open('?kind=Verifier&name=ticket-policy&version=1.1.0&tab=yaml');
  expect(yaml.container.querySelector('pre')?.textContent).toContain('description: A support ticket follows the refund policy.');
  expect(yaml.container.querySelector('pre')?.textContent).toContain(`name: ${verifiers['ticket-policy@1.1.0'].metadata.name}`);
  expect(yaml.container.querySelector('[data-node]')).toBeNull();
  yaml.unmount();

  // A denied or missing Card shows only that outcome: no dependent read, no graph, no stale definition.
  const denied = await open('?kind=Verifier&name=ticket-policy&version=1.1.0', stateExecutors.denied);
  expect(denied.container).toHaveTextContent('WYRD_AUTH_403_FORBIDDEN');
  expect(denied.container.querySelector('[data-node]')).toBeNull();
  expect(requests).toEqual([{ op: 'cards.get_by_ref', card_ref: VERIFIER }]);
  denied.unmount();
  const missing = await open('?kind=Verifier&name=ticket-policy&version=9.9.9');
  expect(missing.container).toHaveTextContent('WYRD_REGISTRY_404_CARD_NOT_FOUND');
  expect(missing.container.querySelector('[data-node]')).toBeNull();
  expect(requests).toHaveLength(1);
});

test('an exact execution page keeps its selection in the URL and cancels once through the host', async () => {
  const requests: WireRequest[] = [];
  const open = async (path: string, executor: Executor = fixtureExecutor) => {
    host.executor = { run: (batch, signal) => (requests.push(...batch), executor.run(batch, signal)) };
    requests.length = 0;
    const url = new URL(`http://ui.test/t/acme/verify/executions/${path}`);
    const executionId = url.pathname.split('/').pop() as string;
    const data = await loadExecutionPage({ locals: { browserSession: { client: () => ({}), api: vi.fn() } }, params: { tenantKey: 'acme', executionId }, url, request: new Request(url) } as never);
    return render(ExecutionPage, { data: { ...data, tenant: { key: 'acme', name: 'Acme' } } } as never);
  };
  const here = '/t/acme/verify/executions/exec_settled';

  // The URL round-trips the exact selection: node, nullable item and iteration, one-based attempt, output, details and cursors.
  const selection = { node: 'step:polish', producer: { item_index: 2, iteration_index: null, attempt: 3 }, output: 'draft v2/notes.md', details: true, invocations: 'c+1/=', publications: 'c 2' };
  const search = writeExecution(selection);
  expect(search).toBe('?node=step%3Apolish&item=2&attempt=3&output=draft+v2%2Fnotes.md&details=1&invocations=c%2B1%2F%3D&publications=c+2');
  expect(readExecution('exec_1', new URLSearchParams(search))).toEqual({ executionId: 'exec_1', ...selection });
  // A repeat iteration is part of the producer: it round-trips, and the page reads the output of that exact iteration.
  const repeated = { node: 'step:score', producer: { item_index: null, iteration_index: 1, attempt: 2 }, output: 'units' };
  expect(writeExecution(repeated)).toBe('?node=step%3Ascore&iteration=1&attempt=2&output=units');
  expect(readExecution('exec_1', new URLSearchParams(writeExecution(repeated)))).toEqual({ executionId: 'exec_1', ...repeated });
  const iterated = await open(`exec_settled${writeExecution(repeated)}`);
  expect(requests.find((request) => request.op === 'verification.get_publication')).toEqual({ op: 'verification.get_publication', execution_id: 'exec_settled', step_id: 'score', name: 'units', attempt: 2, item_index: null, iteration_index: 1 });
  iterated.unmount();
  expect(readExecution('exec_1', new URLSearchParams())).toEqual({ executionId: 'exec_1' });
  expect(writeExecution({})).toBe('');
  // A session member page is its offset in the URL; the first page writes none.
  expect(writeExecution({ node: 'input:turns', members: 50 })).toBe('?node=input%3Aturns&members=50');
  expect(readExecution('exec_1', new URLSearchParams('node=input%3Aturns&members=50'))).toEqual({ executionId: 'exec_1', node: 'input:turns', members: 50 });
  expect(writeExecution({ node: 'input:turns', members: 0 })).toBe('?node=input%3Aturns');

  // Opening the exact URL shows that execution with the URL's attempt and output selected; no list is read to get there.
  const page = await open('exec_settled?node=step%3Ascore&attempt=2&output=units');
  await waitFor(() => expect(page.container.querySelector('[data-node="step:score"]')).toHaveAttribute('aria-pressed', 'true'));
  expect(page.container).toHaveTextContent('Verify/Executions/exec_settled');
  expect(page.container.querySelector('[data-producer]')).toHaveAttribute('data-producer', 'attempt 2');
  expect(page.container.querySelector('[data-preview="units"] pre')?.textContent).toBe('{\n  "units": 3\n}');
  expect(requests.find((request) => request.op === 'verification.get_publication')).toEqual({ op: 'verification.get_publication', execution_id: 'exec_settled', step_id: 'score', name: 'units', attempt: 2, item_index: null, iteration_index: null });
  expect(requests.some((request) => request.op === 'cards.list')).toBe(false);

  // Every selection is a navigation to its own URL; opening a member, the Verifier or a file follows exact identities.
  await fireEvent.click(within(page.getByRole('radiogroup', { name: 'Invocations of score' })).getByRole('radio', { name: /attempt 1/ }));
  expect(goto).toHaveBeenLastCalledWith(`${here}?node=step%3Ascore&attempt=1`, { keepFocus: true, noScroll: true });
  await fireEvent.click(page.container.querySelector('[data-node="req:policy-followed"]') as Element);
  expect(goto).toHaveBeenLastCalledWith(`${here}?node=req%3Apolicy-followed`, expect.anything());
  await fireEvent.click(page.getByRole('button', { name: 'Load completed details' }));
  expect(goto).toHaveBeenLastCalledWith(`${here}?node=req%3Apolicy-followed&details=1`, expect.anything());
  await fireEvent.click(page.getByRole('button', { name: 'ticket-policy@1.1.0' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/cards/detail?kind=Verifier&name=ticket-policy&version=1.1.0&uid=card_verifier_ticket-policy_1.1.0', expect.anything());

  // Refresh rereads in place; Copy link copies the address that holds the selection.
  await fireEvent.click(page.getByRole('button', { name: 'Refresh' }));
  expect(invalidateAll).toHaveBeenCalledTimes(1);
  const writeText = vi.fn(async () => {});
  Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
  await fireEvent.click(page.getByRole('button', { name: /Copy link/ }));
  expect(writeText).toHaveBeenCalledWith(window.location.href);
  await waitFor(() => expect(page.container).toHaveTextContent('Link copied'));
  page.unmount();

  // An older navigation finishing does not clear the newer one's pending state, and the newer selection stays shown.
  const settle: (() => void)[] = [];
  vi.mocked(goto).mockImplementation(() => new Promise<void>((resolve) => settle.push(resolve)));
  const racing = await open('exec_settled?node=step%3Ascore');
  await waitFor(() => expect(racing.container.querySelector('[data-node="step:score"]')).toBeInTheDocument());
  await fireEvent.click(racing.container.querySelector('[data-node="step:classify"]') as Element);
  await fireEvent.click(racing.container.querySelector('[data-node="step:summarise"]') as Element);
  settle[0]();
  await new Promise((resolve) => setTimeout(resolve));
  expect(racing.container.querySelector('[data-node="step:summarise"]')).toHaveAttribute('aria-pressed', 'true');
  expect(racing.getByRole('region', { name: 'Step summarise' })).toBeInTheDocument();
  // Until its own answer arrives, the newer selection shows no output body that was read for another one.
  expect(racing.container.querySelector('[data-preview]')).toBeNull();
  settle[1]();
  vi.mocked(goto).mockImplementation(async () => {});
  racing.unmount();

  // Session members and downloads leave through exact URLs.
  const session = await open('exec_session?node=input%3Aoutcomes');
  await fireEvent.click(await session.findByRole('button', { name: 'exec_m2' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/verify/executions/exec_m2', { keepFocus: true, noScroll: false });
  session.unmount();
  const opened = vi.spyOn(window, 'open').mockReturnValue(null);
  const files = await open('exec_settled?node=step%3Asummarise&attempt=1&output=tree');
  await fireEvent.click(within(await files.findByRole('region', { name: 'Files of tree' })).getAllByRole('button', { name: 'Download' })[1]);
  expect(opened).toHaveBeenLastCalledWith(`${here}/download?step=summarise&name=tree&attempt=1&path=nested%2Fb.md`, '_self');
  opened.mockRestore();
  files.unmount();

  // Cancel is one host request: pending disables the control, the answer is the recorded status, and status is read back.
  const answers: ((response: Response) => void)[] = [];
  const fetched = vi.spyOn(globalThis, 'fetch').mockImplementation(() => new Promise<Response>((resolve) => answers.push(resolve)));
  vi.mocked(invalidateAll).mockClear();
  const running = await open('exec_running');
  const cancel = () => running.getByRole('button', { name: /Cancel execution/ });
  await fireEvent.click(cancel());
  await waitFor(() => expect(cancel()).toBeDisabled());
  await fireEvent.click(cancel());
  expect(fetched.mock.calls).toEqual([['/t/acme/verify/executions/exec_running/cancel', { method: 'POST' }]]);
  expect(invalidateAll).not.toHaveBeenCalled();
  // A completion that won the race answers its own terminal status; the page reports that, not "cancelled".
  answers[0](Response.json({ execution_id: 'exec_running', status: 'completed' }));
  await waitFor(() => expect(running.container).toHaveTextContent('Recorded status: completed'));
  expect(invalidateAll).toHaveBeenCalledTimes(1);
  // A refused cancel is shown as denied with the server's code, and the readable execution stays.
  await fireEvent.click(cancel());
  answers[1](Response.json({ code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied', status: 403 }, { status: 403 }));
  await waitFor(() => expect(running.container).toHaveTextContent('WYRD_PERMISSION_403_DENIED_RBAC'));
  expect(running.container.querySelector('[data-execution-status]')).toHaveAttribute('data-execution-status', 'running');
  expect(invalidateAll).toHaveBeenCalledTimes(2);
  fetched.mockRestore();
  running.unmount();

  // An unknown execution shows the server's problem and nothing else; a malformed selection is refused before any read.
  const unknown = await open('exec_nowhere?node=step%3Ascore&attempt=1&output=units');
  expect(unknown.container).toHaveTextContent('WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND');
  expect(unknown.container.querySelector('[data-node], [data-execution-status]')).toBeNull();
  expect(unknown.container.textContent).not.toMatch(/running/i);
  expect(requests).toEqual([{ op: 'verification.get_execution', execution_id: 'exec_nowhere' }]);
  unknown.unmount();
  const malformed = await open('exec_settled?attempt=0');
  expect(malformed.container).toHaveTextContent('WYRD_SPEC_400_VALIDATION');
  expect(requests).toEqual([]);
  const refused = await open('exec_settled', stateExecutors.denied);
  expect(refused.container).toHaveTextContent('WYRD_AUTH_403_FORBIDDEN');
  expect(requests).toHaveLength(1);
});


/** A copy of loaded execution page data in which the server has recorded `decision` for occurrence `approvalId`. */
function withRecordedDecision<T>(data: T, approvalId: string, decision: { status: 'approved' | 'rejected'; actor_id: string; decided_at: string }): T {
  const copy = structuredClone(data) as { execution: { result: { data: { status: { approvals: { approval_id: string }[] } } } } };
  const occurrence = copy.execution.result.data.status.approvals.find((each) => each.approval_id === approvalId);
  if (!occurrence) throw new Error(`no occurrence ${approvalId} in the loaded page`);
  Object.assign(occurrence, decision);
  return copy as T;
}

test('TASK-006: an execution page decides one exact approval occurrence once and reads it back', async () => {
  // Setup: the page shows `exec_approval` on its `release` step, whose occurrence `apo_release_0` is pending.
  host.executor = fixtureExecutor;
  const url = new URL('http://ui.test/t/acme/verify/executions/exec_approval?node=step%3Arelease');
  const loaded = { ...(await loadExecutionPage({ locals: { browserSession: { client: () => ({}), api: vi.fn() } }, params: { tenantKey: 'acme', executionId: 'exec_approval' }, url, request: new Request(url) } as never)), tenant: { key: 'acme', name: 'Acme' } };
  const page = render(ExecutionPage, { data: loaded } as never);
  const here = '/t/acme/verify/executions/exec_approval';
  const occurrence = () => page.container.querySelector('[data-approval="apo_release_0"]') as HTMLElement;
  const approve = () => within(occurrence()).getByRole('button', { name: /Approve/ });
  const answers: ((response: Response | Error) => void)[] = [];
  const fetched = vi.spyOn(globalThis, 'fetch').mockImplementation(() => new Promise<Response>((resolve, reject) => answers.push((answer) => (answer instanceof Error ? reject(answer) : resolve(answer)))));
  vi.mocked(invalidateAll).mockClear();

  // Approve with a reason is one host request for that exact occurrence; a second click while it is pending sends nothing.
  await fireEvent.input(within(occurrence()).getByRole('textbox', { name: /Reason/ }), { target: { value: 'metrics hold' } });
  await fireEvent.click(approve());
  await waitFor(() => expect(approve()).toBeDisabled());
  await fireEvent.click(approve());
  const sent = { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ decision: 'approved', reason: 'metrics hold' }) };
  expect(fetched.mock.calls).toEqual([[`${here}/approvals/apo_release_0`, sent]]);
  expect(occurrence()).toHaveTextContent('Submitting for apo_release_0…');

  // The durable receipt is the mock's page notice for that occurrence, and the status is read again; it claims no finished continuation.
  const notice = () => page.container.querySelector('[data-decision-notice]');
  answers[0](Response.json({ approval_id: 'apo_release_0', status: 'approved', actor_id: 'pr_me', decided_at: '2026-10-20T11:50:00Z', reason: 'metrics hold' }));
  await waitFor(() => expect(notice()).toHaveTextContent('Accepted by the server: approved apo_release_0 (decided by pr_me at 2026-10-20T11:50:00Z). The same execution continues; no new work was started.'));
  expect(invalidateAll).toHaveBeenCalledTimes(1);

  // A conflict the reread cannot explain is the server's stable problem, and the readable occurrence stays.
  await fireEvent.click(approve());
  answers[1](Response.json({ code: 'WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING', title: 'The approval is no longer pending', status: 409 }, { status: 409 }));
  await waitFor(() => expect(notice()).toHaveTextContent('WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING'));
  expect(occurrence().querySelector('[data-approval-status]')).toHaveTextContent('pending');
  expect(invalidateAll).toHaveBeenCalledTimes(2);

  // A lost answer is resolved by reading that occurrence back: still pending, it asks for an explicit retry and sends nothing itself.
  await fireEvent.click(approve());
  answers[2](new TypeError('network'));
  await waitFor(() => expect(notice()).toHaveTextContent('No decision is recorded for apo_release_0; submit it again to retry.'));
  expect(fetched).toHaveBeenCalledTimes(3);
  // When the status cannot be read again, the outcome is unknown rather than pending, and the control is not left waiting.
  vi.mocked(invalidateAll).mockRejectedValueOnce(new Error('offline'));
  await fireEvent.click(approve());
  answers[3](new TypeError('network'));
  await waitFor(() => expect(notice()).toHaveTextContent('Whether apo_release_0 was decided is unknown: its status could not be read. Refresh before deciding again.'));
  expect(approve()).toBeEnabled();
  expect(fetched).toHaveBeenCalledTimes(4);
  // The retry is the same decision and reason, sent only when asked; this time the server recorded it before its answer was lost.
  const decided = withRecordedDecision(loaded, 'apo_release_0', { status: 'approved', actor_id: 'pr_me', decided_at: '2026-10-20T11:52:00Z' });
  vi.mocked(invalidateAll).mockImplementationOnce(async () => void (await page.rerender({ data: decided } as never)));
  await fireEvent.click(approve());
  expect(fetched.mock.calls[4]).toEqual([`${here}/approvals/apo_release_0`, sent]);
  answers[4](Response.json({ code: 'WYRD_SERVICE_503_UNAVAILABLE', title: 'Unavailable', status: 503 }, { status: 503 }));
  await waitFor(() => expect(notice()).toHaveTextContent('Refreshed: the answer was lost; the server records approved apo_release_0 by pr_me at 2026-10-20T11:52:00Z.'));
  expect(occurrence().querySelector('[data-approval-status]')).toHaveTextContent('approved');
  expect(within(occurrence()).queryByRole('button', { name: /Approve/ })).toBeNull();
  expect(fetched).toHaveBeenCalledTimes(5);

  // Someone else decided first: the reread explains the conflict as the mock's notice does, and nothing is applied.
  await page.rerender({ data: loaded } as never);
  const otherFirst = withRecordedDecision(loaded, 'apo_release_0', { status: 'rejected', actor_id: 'pr_bo', decided_at: '2026-10-20T11:49:00Z' });
  vi.mocked(invalidateAll).mockImplementationOnce(async () => void (await page.rerender({ data: otherFirst } as never)));
  await fireEvent.click(approve());
  answers[5](Response.json({ code: 'WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING', title: 'The approval is no longer pending', status: 409 }, { status: 409 }));
  await waitFor(() => expect(notice()).toHaveTextContent('Refreshed: pr_bo already rejected apo_release_0. Your approval was not applied.'));
  expect(occurrence().querySelector('[data-approval-status]')).toHaveTextContent('rejected');

  // A refusal is the server's stable problem; the occurrence stays readable and offers no decision, as the mock's viewer sees it.
  await page.rerender({ data: loaded } as never);
  await fireEvent.click(approve());
  answers[6](Response.json({ code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied', status: 403 }, { status: 403 }));
  await waitFor(() => expect(notice()).toHaveTextContent('WYRD_PERMISSION_403_DENIED_RBAC'));
  expect(occurrence().querySelector('[data-approval-status]')).toHaveTextContent('pending');
  expect(occurrence().querySelector('[data-viewer-note]')).toHaveTextContent('needs approve on this Verifier and read on its Repository');
  expect(within(occurrence()).queryByRole('button', { name: /Approve/ })).toBeNull();
  expect(fetched).toHaveBeenCalledTimes(7);
  fetched.mockRestore();
  page.unmount();
});

test('an execution page opens one finding from its URL and saves feedback on it once through the host', async () => {
  // Setup: the link names the report and its `refund-window` finding; the reader saved `correct` at revision 2.
  expect(writeExecution({ node: 'report', finding: 'refund-window' })).toBe('?node=report&finding=refund-window');
  expect(readExecution('exec_1', new URLSearchParams('node=report&finding=refund-window'))).toEqual({ executionId: 'exec_1', node: 'report', finding: 'refund-window' });
  // A later page of other reviewers keeps the server's cursor beside the finding it continues.
  expect(writeExecution({ node: 'report', finding: 'refund-window', feedback: 'others/1' })).toBe('?node=report&finding=refund-window&feedback=others%2F1');
  expect(readExecution('exec_1', new URLSearchParams('node=report&finding=refund-window&feedback=others%2F1'))).toEqual({ executionId: 'exec_1', node: 'report', finding: 'refund-window', feedback: 'others/1' });
  host.executor = fixtureExecutor;
  const url = new URL(`http://ui.test/t/acme/verify/executions/${EXECUTIONS.reviewed}?node=report&finding=refund-window`);
  const loaded = { ...(await loadExecutionPage({ locals: { browserSession: { client: () => ({}), api: vi.fn() } }, params: { tenantKey: 'acme', executionId: EXECUTIONS.reviewed }, url, request: new Request(url) } as never)), tenant: { key: 'acme', name: 'Acme' } };
  const page = render(ExecutionPage, { data: loaded } as never);
  const feedback = () => page.container.querySelector('[data-finding="refund-window"] [data-feedback]') as HTMLElement;
  expect((page.container.querySelector('[data-finding="refund-window"]') as HTMLDetailsElement).open).toBe(true);
  expect(feedback().querySelector('[data-feedback-assessment]')).toHaveTextContent('Correct');
  const answers: ((response: Response | Error) => void)[] = [];
  const fetched = vi.spyOn(globalThis, 'fetch').mockImplementation(() => new Promise<Response>((resolve, reject) => answers.push((answer) => (answer instanceof Error ? reject(answer) : resolve(answer)))));
  vi.mocked(invalidateAll).mockClear();

  // One PUT names the exact finding, the kept note and the revision read; a second submit while it is pending sends nothing.
  await fireEvent.click(within(feedback()).getByRole('button', { name: 'Change feedback' }));
  await fireEvent.click(within(feedback()).getByRole('radio', { name: 'Incorrect' }));
  await fireEvent.click(within(feedback()).getByRole('button', { name: 'Submit feedback' }));
  await waitFor(() => expect(within(feedback()).getByRole('button', { name: /Submitting feedback/ })).toBeDisabled());
  await fireEvent.submit(feedback().querySelector('form') as HTMLFormElement);
  const sent = { method: 'PUT', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ target: { step: 'review', finding: 'refund-window' }, assessment: 'incorrect', note: 'Policy doc says 30.', expected_revision: 2 }) };
  expect(fetched.mock.calls).toEqual([['/t/acme/verify/executions/exec_reviewed/feedback', sent]]);

  // A stale revision is refused beside the kept form, and the feedback is read again.
  answers[0](Response.json({ code: 'WYRD_VERIFICATION_409_FEEDBACK_CONFLICT', title: 'Feedback changed', status: 409 }, { status: 409 }));
  await waitFor(() => expect(feedback()).toHaveTextContent('Your feedback on this finding changed since you read it.'));
  expect(within(feedback()).getByRole('radio', { name: 'Incorrect' })).toBeChecked();
  expect(invalidateAll).toHaveBeenCalledTimes(1);

  // A save reports the stored revision and that nothing goes to GitHub.
  await fireEvent.click(within(feedback()).getByRole('button', { name: 'Submit feedback' }));
  answers[1](Response.json({ assessment: 'incorrect', revision: 3 }));
  await waitFor(() => expect(feedback()).toHaveTextContent('Feedback saved (revision 3). It is not sent to GitHub.'));
  expect(invalidateAll).toHaveBeenCalledTimes(2);

  // A refused save is denied: the feedback stays readable and offers no save.
  await fireEvent.click(within(feedback()).getByRole('button', { name: 'Change feedback' }));
  await fireEvent.click(within(feedback()).getByRole('radio', { name: 'Correct' }));
  await fireEvent.click(within(feedback()).getByRole('button', { name: 'Submit feedback' }));
  answers[2](Response.json({ code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied', status: 403 }, { status: 403 }));
  await waitFor(() => expect(feedback()).toHaveTextContent('WYRD_PERMISSION_403_DENIED_RBAC'));
  expect(within(feedback()).queryByRole('button', { name: 'Submit feedback' })).toBeNull();
  fetched.mockRestore();
  page.unmount();
});

test('the feedback route forwards only a valid save of the session itself and relays the server answer', async () => {
  const api = vi.fn(async () => Response.json({ revision: 1 }));
  const event = (body: unknown) => ({ locals: { browserSession: { api } }, params: { tenantKey: 'acme', executionId: 'exec/1' }, request: new Request('http://ui.test/x', { method: 'PUT', body: JSON.stringify(body) }) }) as never;
  const save = { target: { step: 'review', finding: 'refund-window' }, assessment: 'correct', note: 'ok', expected_revision: 1 };
  expect(await (await saveFeedback(event(save))).json()).toEqual({ revision: 1 });
  expect(api.mock.calls).toEqual([['PUT', '/verification/executions/exec%2F1/feedback', save]]);
  // An unknown assessment, an over-long note or a field the operation does not take is refused here and never forwarded.
  for (const bad of [{ ...save, assessment: 'maybe' }, { ...save, note: 'x'.repeat(2001) }, { ...save, execution_id: 'other' }, null]) {
    const answer = await saveFeedback(event(bad));
    expect(answer.status).toBe(400);
    expect(await answer.json()).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  }
  expect(api).toHaveBeenCalledTimes(1);
  // The server's stable problem is relayed with its status.
  api.mockResolvedValueOnce(Response.json({ code: 'WYRD_VERIFICATION_409_FEEDBACK_CONFLICT', title: 'Feedback changed', status: 409 }, { status: 409 }));
  const conflict = await saveFeedback(event(save));
  expect(conflict.status).toBe(409);
  expect(await conflict.json()).toMatchObject({ code: 'WYRD_VERIFICATION_409_FEEDBACK_CONFLICT' });
});

test('executions list, facets and charts read one population in bounded shared queries', async () => {
  const where = [{ column: 'status', value: 'completed' }, { column: 'verdict', value: null }];
  const context = () => {
    const recorded = recording(() => ({ ok: true, value: EMPTY }) as never);
    return { ...recorded, context: { executor: recorded.executor, range: RANGE } };
  };
  const sql = (request: WireRequest) => (request as { sql: string }).sql;

  // One row per accepted execution: the input record, its latest recorded state and the result that state selected.
  const list = context();
  const table = await loadRecordTable({ signal: 'executions', where }, list.context);
  expect(list.calls).toHaveLength(1);
  expect(table.executed?.params).toEqual([RANGE.from, RANGE.to, 'completed']);
  expect(sql(list.calls[0])).toMatch(/ORDER BY recorded_at DESC, execution_id ASC LIMIT 51$/);
  // Each row carries its exact identities and correlations, shown or not: the subject Card, the selected result, the binding and the Workload.
  expect(sql(list.calls[0])).toMatch(/^SELECT .*, execution_id, subject_kind, subject_version, subject_card_uid, result_id, binding_id, workload_card_uid FROM /);
  expect(table.result).toMatchObject({ state: 'empty', reason: 'No execution matches these filters in this window.' });
  // Pull request review metadata is read only by a read that names it: a shown column, a filter or a facet.
  expect(sql(list.calls[0])).not.toContain('pull_request_reviews');
  const pulled = context();
  await loadRecordTable({ signal: 'executions', columns: ['recorded_at', 'pull_request', 'status'] }, pulled.context);
  await loadRecordTable({ signal: 'executions', where: [{ column: 'pull_request', value: 'api#7' }] }, pulled.context);
  await loadFacetRail({ signal: 'executions', facets: ['pull_request'] }, pulled.context);
  expect(pulled.calls.map((call) => sql(call).includes('pull_request_reviews'))).toEqual([true, true, true]);
  // A shown pull request carries the provider identity and generation its link opens.
  expect(sql(pulled.calls[0])).toMatch(/^SELECT recorded_at, pull_request, status, .*review_set, pr_repository, pr_host, pr_repository_id, pr_number FROM /);
  expect((pulled.calls[1] as { params?: unknown[] }).params).toEqual([RANGE.from, RANGE.to, 'api#7']);
  // The Repository facet counts the recorded Repository subject before paging or counting, with no review or Card hydration.
  const repository = context();
  await loadFacetRail({ signal: 'executions', facets: ['repository'], where: [{ column: 'repository', value: 'payments-api' }] }, repository.context);
  await loadRecordTable({ signal: 'executions', where: [{ column: 'repository', value: 'payments-api' }] }, repository.context);
  expect(repository.calls.map((call) => [sql(call).includes('pull_request_reviews'), (call as { params?: unknown[] }).params?.at(-1)])).toEqual([[false, 'payments-api'], [false, 'payments-api']]);
  expect(repository.calls.every((call) => sql(call).includes("CASE WHEN i.subject_kind = 'Repository' THEN i.subject_name END AS repository"))).toBe(true);

  // Each facet and chart has its own query, with the same source, range and filters as the list.
  const column = (name: string, data_type = 'Utf8') => ({ name, data_type, nullable: true });
  const answer = (columns: ReturnType<typeof column>[], rows: unknown[][]) => ({ ok: true, value: { columns, rows, terminal: { outcome: 'success', row_count: rows.length, warnings: [] } } }) as never;
  const discovered = recording((request) => {
    const sql = (request as { sql: string }).sql;
    if (sql.startsWith('SELECT status AS value')) return answer([column('value'), column('n', 'Int64')], [['completed', 7]]);
    if (sql.startsWith('SELECT verdict AS value')) return answer([column('value'), column('n', 'Int64')], [[null, 7]]);
    if (sql.startsWith('SELECT verifier_card_uid AS value')) return answer([column('value'), column('n', 'Int64')], [['v1', 3], ['v2', 1], ['v3', 1], ['v4', 1], ['v5', 1]]);
    if (sql.startsWith('WITH counts AS')) return answer(
      [column('at', 'Timestamp(ns, "+00:00")'), column('verifier'), column('place', 'UInt64'), column('verifiers', 'UInt64'), column('executions', 'Int64')],
      [['T1', 'v1', 1, 5, 3], ['T1', 'v2', 2, 5, 1], ['T1', 'v3', 3, 5, 1], ['T1', null, null, 5, 2]]
    );
    return answer([column('at', 'Timestamp(ns, "+00:00")'), column('verdict'), column('executions', 'Int64')], [['T1', 'no verdict', 7]]);
  });
  const drawn = await loadExecutionDiscovery({ signal: 'executions', facets: ['status', 'verdict', 'verifier_card_uid'], where }, { executor: discovered.executor, range: RANGE });
  expect(discovered.calls).toHaveLength(5);
  for (const request of discovered.calls) {
    const plan = request as Extract<WireRequest, { op: 'bifrost.query' }>;
    expect(plan.params?.slice(0, 2)).toEqual([RANGE.from, RANGE.to]);
  }
  expect(drawn.facets.result).toMatchObject({
    state: 'populated',
    data: { facets: [{ column: 'status', values: { rows: [['completed', 7]] } }, { column: 'verdict', values: { rows: [[null, 7]] } }, { column: 'verifier_card_uid', values: { rows: [['v1', 3], ['v2', 1], ['v3', 1], ['v4', 1], ['v5', 1]] } }] }
  });
  expect(drawn.charts.verdicts.input).toMatchObject({ type: 'timeseries', x: 'at', y: ['executions'], series: 'verdict', range: RANGE });
  expect(drawn.charts.verdicts.result).toMatchObject({ state: 'populated', data: { rows: [['T1', 'no verdict', 7]] } });
  expect(drawn.charts.verifiers.input).toMatchObject({ series: 'verifier' });
  // Both charts bin from the range's start, so the first bucket is the window's first instant.
  expect([drawn.charts.verdicts.input.sql, drawn.charts.verifiers.input.sql].every((text) => text.includes('date_bin(') && text.includes('recorded_at, $1::timestamptz)'))).toBe(true);
  expect(drawn.charts.verdicts.executed?.sql).toBe(drawn.charts.verdicts.input.sql);
  expect(drawn.charts.verifiers.executed?.sql).toBe(drawn.charts.verifiers.input.sql);
  expect(drawn.charts.verifiers.result).toMatchObject({ state: 'populated', data: { rows: [['T1', 'v1', 1, 5, 3], ['T1', 'v2', 2, 5, 1], ['T1', 'v3', 3, 5, 1], ['T1', null, null, 5, 2]] } });
  expect(drawn.charts.verifierSeries).toEqual({ top: ['v1', 'v2', 'v3'], more: 2 });

  // A page cursor compares the recorded instant as a timestamp; a predicate is refused, because no table validates it.
  expect(listQuery({ signal: 'executions', after: ['2026-10-20T01:00:00Z', 'e1'] }, RANGE).sql).toContain(
    '(recorded_at < $3::timestamptz OR (recorded_at = $3::timestamptz AND (execution_id > $4)))'
  );
  expect(validatePanel('RecordTable', { signal: 'executions', where_sql: 'status = 1' })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('FacetRail', { signal: 'executions', facets: ['status'], where_sql: 'status = 1' })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validatePanel('RecordTable', { signal: 'executions', where: [{ column: 'inputs', value: 'x' }] })).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
});

test.each([1, 50])('Verify keeps the same statement budget with %i execution rows', async (size) => {
  const calls: WireRequest[] = [];
  const rows = Array.from({ length: size }, (_, index) => executions.rows[0].map((value, column) => executions.columns[column].name === 'execution_id' ? `execution-${index}` : value));
  host.executor = {
    run: (batch, signal) => {
      calls.push(...batch);
      return Promise.all(batch.map(async (request) => {
        if (request.op === 'bifrost.query' && request.sql.startsWith('SELECT recorded_at,'))
          return { ok: true, value: { ...executions, rows, terminal: { ...executions.terminal, row_count: size } } };
        return (await fixtureExecutor.run([request], signal))[0];
      })) as never;
    }
  };
  const window = 'from=2026-10-20T00:00:00Z&to=2026-10-21T00:00:00Z';
  const event = (path: string, isDataRequest: boolean) => {
    const url = new URL(`http://ui.test/t/acme/${path}`);
    return { locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url), depends: () => {}, isDataRequest } as never;
  };
  const counted = () => [calls.filter((request) => request.op === 'bifrost.query').length, calls.filter((request) => request.op === 'cards.lookup').length, calls.length];
  // The first load: the list, the Status and Verdict facets and both charts, then one lookup of the Verifier names they show.
  const data = await loadVerify(event(`verify?${window}`, false)) as unknown as { verify: { list: { result: { data: { rows: { rows: unknown[] } } } } } };
  expect(data.verify.list.result.data.rows.rows).toHaveLength(size);
  expect(counted()).toEqual([5, 1, 6]);
  // Every facet open: a navigation reads the list, and support counts all nine facets and both charts.
  calls.length = 0;
  await loadVerify(event(`verify?${window}`, true));
  const support = await getVerifySupport(event(`verify/support?${window}&facets=${VERIFY_FACETS.join(',')}`, false));
  expect(Object.keys((await support.json()).facets)).toEqual([...VERIFY_FACETS]);
  expect(counted()).toEqual([12, 1, 13]);
});

test('the Verify dashboard reads one population and keeps its investigation in the URL', async () => {
  const requests: WireRequest[] = [];
  const open = async (search: string, executor: Executor = fixtureExecutor) => {
    host.executor = { run: (batch, signal) => (requests.push(...batch), executor.run(batch, signal)) };
    requests.length = 0;
    const url = new URL(`http://ui.test/t/acme/verify${search}`);
    const data = await loadVerify({ locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url), depends: () => {} } as never);
    return render(VerifyPage, { data: { ...data, tenant: { key: 'acme', name: 'Acme' } } } as never);
  };
  const search = (state: Record<string, unknown>) => `?${new URLSearchParams(Object.entries(state).map(([key, value]) => [key, typeof value === 'string' ? value : JSON.stringify(value)]))}`;
  const queries = () => requests.filter((request) => request.op === 'bifrost.query') as Extract<WireRequest, { op: 'bifrost.query' }>[];

  // The dashboard: two charts, counted facets and the execution rows, with Verifiers named from one bounded Card list.
  const page = await open('');
  await waitFor(() => expect(page.getByRole('region', { name: 'executions rows' })).toBeInTheDocument());
  expect(page.getByRole('region', { name: 'Executions' })).toHaveTextContent('no verdict');
  // Each chart states its total; the Verifier chart names its largest Verifiers by name.
  expect(page.getByRole('region', { name: 'By Verifier' })).toHaveTextContent('By Verifier 14 ticket-policylatency-drift');
  const rail = within(page.getByRole('navigation', { name: 'Filter executions' }));
  expect(rail.getByRole('button', { name: /no recorded verdict/ })).toHaveTextContent('2');
  // Bounded shared reads only: every query is one batch read of the executions population, and no row is hydrated.
  // Verifier names come from one lookup of the UIDs the facets and chart show, never a Verifier listing page.
  expect(new Set(requests.map((request) => request.op))).toEqual(new Set(['bifrost.query', 'cards.lookup']));
  expect(requests.filter((request) => request.op === 'cards.lookup')).toEqual([{ op: 'cards.lookup', uids: [VERIFIER_UIDS.policy, VERIFIER_UIDS.drift] }]);
  expect(queries()).toHaveLength(5);
  expect(queries().every((query) => query.sql.includes(') AS executions WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz'))).toBe(true);
  expect(new Set(queries().map((query) => JSON.stringify(query.params?.slice(0, 2)))).size).toBe(1);
  // Status and Verdict are counted as the page loads; every other facet of the approved design is offered, in its order, and counted only once opened.
  expect(rail.getAllByRole('heading').map((heading) => heading.textContent?.trim())).toEqual(['Status', 'Verdict']);
  const more = within(page.getByRole('list', { name: 'More facets' }));
  expect(more.getAllByRole('button').map((button) => [button.textContent?.trim(), button.getAttribute('aria-expanded')])).toEqual(
    ['Verifier', 'Repository', 'Service', 'Card', 'Run', 'Session', 'Pull request'].map((name) => [`+ ${name}`, 'false'])
  );
  // Opening a facet reads that facet alone under the shown population; a refused facet says so in its own place and the others stay counted.
  const forbidden = { code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 };
  const fetched = vi.spyOn(globalThis, 'fetch').mockImplementation(async (path) => {
    const search = new URL(String(path), 'http://ui.test').searchParams;
    if (search.get('facets') === 'run_id') return Response.json(forbidden, { status: 403 });
    return getVerifySupport(asSession(`verify/support?${search}`));
  });
  requests.length = 0;
  await fireEvent.click(more.getByRole('button', { name: '+ Verifier' }));
  await fireEvent.click(more.getByRole('button', { name: '+ Run' }));
  await waitFor(() => expect(rail.getAllByRole('heading').map((heading) => heading.textContent?.trim())).toEqual(['Status', 'Verdict', 'Verifier']));
  await waitFor(() => expect(page.getByRole('list', { name: 'More facets' })).toHaveTextContent(`${forbidden.title} (${forbidden.code})`));
  expect(fetched.mock.calls.map(([path]) => new URL(String(path), 'http://ui.test').searchParams.get('facets'))).toEqual(['verifier_card_uid', 'run_id']);
  expect(queries().map((query) => query.sql.match(/^SELECT (\w+) AS value/)?.[1])).toEqual(['verifier_card_uid']);
  expect(rail.getByRole('button', { name: /latency-drift@1.0.0/ })).toHaveTextContent('2');
  // A Verifier value links to its exact definition.
  expect(rail.getByRole('link', { name: 'Open Verifier latency-drift@1.0.0' })).toHaveAttribute('href', '/t/acme/cards/detail?kind=Verifier&name=latency-drift&version=1.0.0');
  // Closing a facet drops its counts.
  await fireEvent.click(more.getByRole('button', { name: '− Verifier' }));
  expect(rail.getAllByRole('heading').map((heading) => heading.textContent?.trim())).toEqual(['Status', 'Verdict']);
  fetched.mockRestore();
  const table = within(page.getByRole('region', { name: 'executions rows' }));
  expect(table.getAllByRole('row')).toHaveLength(8);
  expect(table.getAllByText('ticket-policy')).toHaveLength(5);
  expect(page.getByLabelText('WHERE: read-only projection of the active filters')).toHaveTextContent('select facet values to filter');

  // A facet value, a brush, grouping, Live and paging are navigations: the URL holds the investigation.
  await fireEvent.click(rail.getByRole('button', { name: /failed/ }));
  expect(goto).toHaveBeenLastCalledWith(`/t/acme/verify${search({ where: [{ column: 'verdict', value: 'failed' }] })}`, { keepFocus: true, noScroll: true });
  // Group by is a row of choices with the current one pressed, beside the total the status facet counts.
  const groups = within(page.getByRole('group', { name: 'Group by' }));
  expect(groups.getAllByRole('button').map((button) => [button.textContent?.trim(), button.getAttribute('aria-pressed')])).toEqual([['none', 'true'], ['run', 'false'], ['Card', 'false'], ['Service', 'false'], ['session', 'false'], ['pull request', 'false']]);
  expect(page.getByText('7 executions')).toBeInTheDocument();
  // The list says how many of them it shows and has no older page to ask for.
  expect(page.getByText('Showing 7 executions')).toBeInTheDocument();
  expect(page.getByRole('button', { name: 'Older ›' })).toBeDisabled();
  await fireEvent.click(groups.getByRole('button', { name: 'session' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/verify?group=group_id', expect.anything());
  // Live is off until asked for, and says so.
  await fireEvent.click(page.getByRole('button', { name: 'Paused' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/verify?live=1', expect.anything());
  for (const title of ['Executions', 'By Verifier']) {
    const plot = page.getByRole('region', { name: title }).querySelector('svg.plot') as SVGSVGElement;
    plot.getBoundingClientRect = () => ({ left: 0, width: 600, top: 0, height: 56, right: 600, bottom: 56, x: 0, y: 0, toJSON: () => ({}) });
    await fireEvent.pointerDown(plot, { clientX: 100, pointerId: 1 });
    await fireEvent.pointerMove(plot, { clientX: 400, pointerId: 1 });
    await fireEvent.pointerUp(plot, { clientX: 400, pointerId: 1 });
    const brushed = new URL(`http://ui.test${vi.mocked(goto).mock.lastCall?.[0]}`).searchParams;
    expect(Date.parse(brushed.get('to') as string)).toBeGreaterThan(Date.parse(brushed.get('from') as string));
  }
  // A row opens its exact execution page as an ordinary navigation, so Back returns to this URL and scroll position.
  await fireEvent.click(table.getAllByRole('row')[1]);
  expect(goto).toHaveBeenLastCalledWith('/t/acme/verify/executions/exec_failed');
  page.unmount();

  // Status and verdict combine: the WHERE projection names both, and rows, facets and both charts bind the same clauses.
  const where = [{ column: 'status', value: 'completed' }, { column: 'verdict', value: 'failed' }];
  const filtered = await open(search({ where, from: '2026-10-20T10:00:00.000Z', to: '2026-10-20T12:00:00.000Z', group: 'service_name' }));
  await waitFor(() => expect(filtered.getByRole('region', { name: 'executions rows' })).toBeInTheDocument());
  expect(filtered.getByLabelText('WHERE: read-only projection of the active filters')).toHaveTextContent(`status = 'completed' AND verdict = 'failed'`);
  expect(queries()).toHaveLength(5);
  expect(queries().every((query) => query.sql.includes('status = $') && query.sql.includes('verdict = $') && query.params?.includes('completed') && query.params?.includes('failed'))).toBe(true);
  expect(queries().every((query) => query.params?.[0] === '2026-10-20T10:00:00.000Z' && query.params?.[1] === '2026-10-20T12:00:00.000Z')).toBe(true);
  // Reset zoom returns to the preset; Clear drops the filters; both keep the grouping.
  await fireEvent.click(filtered.getByRole('button', { name: 'Reset zoom' }));
  expect(goto).toHaveBeenLastCalledWith(`/t/acme/verify${search({ where, group: 'service_name' })}`, expect.anything());
  expect(filtered.getByRole('link', { name: 'Clear' })).toHaveAttribute('href', `/t/acme/verify${search({ from: '2026-10-20T10:00:00.000Z', to: '2026-10-20T12:00:00.000Z', group: 'service_name' })}`);
  filtered.unmount();
  // Real cursor pages: a full page offers Older, naming its last row's order keys; that page binds the cursor and reads at most 51 rows.
  const full = {
    run: (batch, signal) =>
      Promise.all(batch.map(async (request) => {
        if (request.op !== 'bifrost.query' || !request.sql.startsWith('SELECT recorded_at,')) return (await fixtureExecutor.run([request], signal))[0];
        const rows = Array.from({ length: 51 }, (_, index) => executions.rows[0].map((value, column) => (executions.columns[column].name === 'execution_id' ? `e${index}` : value)));
        return { ok: true, value: { ...executions, rows, terminal: { ...executions.terminal, row_count: 51 } } };
      })) as never
  } satisfies Executor;
  const first = await open(search({ where }), full);
  await waitFor(() => expect(first.getByText('Showing 50 executions')).toBeInTheDocument());
  await fireEvent.click(first.getByRole('button', { name: 'Older ›' }));
  const older = new URL(`http://ui.test${vi.mocked(goto).mock.lastCall?.[0]}`);
  expect(JSON.parse(older.searchParams.get('after') ?? 'null')).toEqual([executions.rows[0][0], 'e49']);
  first.unmount();
  const second = await open(older.search);
  await waitFor(() => expect(second.getByRole('region', { name: 'executions rows' })).toBeInTheDocument());
  const paged = queries().filter((query) => query.sql.startsWith('SELECT recorded_at,'));
  expect(paged.map((query) => [query.params?.slice(2), query.sql.endsWith(' LIMIT 51')])).toEqual([[['completed', 'failed', executions.rows[0][0], 'e49'], true]]);
  // Another value adds a clause and the changed list starts from its first page; a pressed value removes its own clause.
  const pressed = within(second.getByRole('navigation', { name: 'Filter executions' }));
  await fireEvent.click(pressed.getByRole('button', { name: /cancelled/ }));
  expect(goto).toHaveBeenLastCalledWith(`/t/acme/verify${search({ where: [...where, { column: 'status', value: 'cancelled' }] })}`, expect.anything());
  await fireEvent.click(pressed.getByRole('button', { name: /failed/ }));
  expect(goto).toHaveBeenLastCalledWith(`/t/acme/verify${search({ where: [where[0]] })}`, expect.anything());
  second.unmount();
  // The chosen order is shown on its column.
  const sorted = await open('?sort=status:asc');
  await waitFor(() => expect(sorted.getByRole('columnheader', { name: /Status/ })).toHaveAttribute('aria-sort', 'ascending'));
  sorted.unmount();

  // An incompatible combination is an empty list, said plainly; a refusal is shown as the refusal, never as empty.
  const empty = await open(search({ where: [{ column: 'status', value: 'cancelled' }, { column: 'verdict', value: 'passed' }] }), stateExecutors.empty);
  await waitFor(() => expect(empty.container).toHaveTextContent('No execution matches these filters in this window.'));
  empty.unmount();
  const denied = await open('', stateExecutors.denied);
  await waitFor(() => expect(denied.container).toHaveTextContent('WYRD_AUTH_403_FORBIDDEN'));
  expect(denied.container).not.toHaveTextContent('No execution matches');
  // The refusals end the load: the list and discovery reads, and no Verifier-name lookup after a refused discovery.
  expect(requests).toHaveLength(5);
  denied.unmount();
  // A malformed range or an unknown filter column issues no read.
  for (const bad of ['?from=yesterday&to=today', search({ where: [{ column: 'secret', value: 1 }] })]) {
    const refused = await open(bad);
    expect(refused.container).toHaveTextContent('WYRD_SPEC_400_VALIDATION');
    expect(requests).toEqual([]);
    refused.unmount();
  }
});

import { pullHref, readIndex, repositoryHref, writeIndex } from '$lib/repositories-host';
import { load as loadRepositories } from '../routes/t/[tenantKey]/repositories/+page.server';
import { load as loadAccount } from '../routes/t/[tenantKey]/settings/account/+page.server';
import { load as loadTenantLayout } from '../routes/t/[tenantKey]/+layout.server';
import { browserSessions, type LoginMethods } from '$lib/server/auth/browser-sessions';
import type { RepositoryIndexProps } from 'wyrd-ai-ui/loaders';
import RepositoriesPage from '../routes/t/[tenantKey]/repositories/+page.svelte';
import { load as loadRepository } from '../routes/t/[tenantKey]/repositories/[name]/+page.server';
import RepositoryPage from '../routes/t/[tenantKey]/repositories/[name]/+page.svelte';
import { load as loadUndeclared } from '../routes/t/[tenantKey]/repositories/github/[repositoryId]/+page.server';
import UndeclaredPage from '../routes/t/[tenantKey]/repositories/github/[repositoryId]/+page.svelte';
import { load as loadPull } from '../routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.server';
import { load as loadLayout } from '../routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+layout.server';
import PullPage from '../routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.svelte';
import { load as loadGithub } from '../routes/t/[tenantKey]/settings/(admin)/integrations/github/+page.server';
import GithubPage from '../routes/t/[tenantKey]/settings/(admin)/integrations/github/+page.svelte';
import { load as loadSecrets } from '../routes/t/[tenantKey]/settings/(admin)/secrets/+page.server';
import { load as loadUsage } from '../routes/t/[tenantKey]/settings/(admin)/usage/+page.server';
import UsagePage from '../routes/t/[tenantKey]/settings/(admin)/usage/+page.svelte';
import StoredSecretsPage from '../routes/platform/ui/secrets/+page.svelte';
import { connectionExecutor, REVIEW } from '$lib/ui-fixtures';
import { EventEmitter } from 'node:events';
import { GET as getObserveSupport } from '../routes/t/[tenantKey]/observe/support/+server';
import { GET as getVerifySupport } from '../routes/t/[tenantKey]/verify/support/+server';
import { GET as getObserveMetrics } from '../routes/t/[tenantKey]/observe/metrics/+server';

/** The supporting reads of Observe and Verify: facets, overview, timeline, discovery charts and Card names. */
const supporting = (request: WireRequest) => request.op === 'cards.list' || request.op === 'cards.lookup' || (request.op === 'bifrost.query' && /GROUPING SETS|grouping\(at\)|^SELECT \w+ AS value, (count|approx_distinct)|^SELECT date_bin|^WITH counts AS|^SELECT count\(\*\) AS spans, approx_distinct|^SELECT approx_percentile_cont/.test(request.sql));
/** One request as this tenant's browser session, over `socket` when one is given. */
const asSession = (path: string, more: Record<string, unknown> = {}) => {
  const url = new URL(`http://ui.test/t/acme/${path}`);
  return { locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url), depends: () => {}, ...more } as never;
};
/** A fixed window, so two reads of one population bind the same bounds. */
const WINDOW = '&from=2026-10-20T00%3A00%3A00.000Z&to=2026-10-21T00%3A00%3A00.000Z';

test('a client navigation reads only its list, and support reads the population whatever the list shows', async () => {
  const requests: WireRequest[] = [];
  host.executor = { run: (batch, signal) => (requests.push(...batch), fixtureExecutor.run(batch, signal)) };
  // Paging, sorting, grouping and shown columns rerun the list and no supporting read.
  for (const [load, path, section] of [
    [loadVerify, `verify?sort=status:asc&after=${encodeURIComponent('["completed","2026-10-20T11:00:00Z","e1"]')}&group=run_id${WINDOW}`, 'verify'],
    [loadObserve, `observe?sort=name:asc&group=name${WINDOW}`, 'observe']
  ] as const) {
    requests.length = 0;
    const data = (await (load as (event: never) => Promise<unknown>)(asSession(path, { isDataRequest: true }))) as Record<string, { list: { result: { state: string } }; support?: unknown }>;
    expect(data[section].list.result.state).not.toBe('error');
    expect(data[section].support).toBeUndefined();
    expect(requests.filter(supporting)).toEqual([]);
    expect(requests.length).toBeGreaterThan(0);
  }

  // The support routes read the population only: list choices change nothing they read or answer.
  const read = async (handler: (event: never) => Response | Promise<Response>, path: string) => {
    requests.length = 0;
    const response = await handler(asSession(path));
    return { status: response.status, body: await response.json(), requests: [...requests] };
  };
  for (const [handler, path, list, facet] of [
    [getVerifySupport, 'verify/support?', `&sort=status:asc&after=${encodeURIComponent('["completed","2026-10-20T11:00:00Z","e1"]')}&group=run_id&live=1`, (body: { facets: Record<string, { result: { state: string } }> }) => body.facets.status],
    [getObserveSupport, 'observe/support?', `&sort=name:asc&columns=${encodeURIComponent('["name"]')}&group=name&live=1&trace=${'a'.repeat(32)}`, (body: { overview: { spans: { result: { state: string } } } }) => body.overview.spans]
  ] as const) {
    const whole = await read(handler, `${path}${WINDOW.slice(1)}`);
    expect(whole.status).toBe(200);
    expect(facet(whole.body).result.state).toBe('populated');
    expect(whole.requests.some(supporting)).toBe(true);
    expect(whole.requests.some((request) => request.op === 'bifrost.query' && !supporting(request))).toBe(false);
    expect(await read(handler, `${path}${WINDOW.slice(1)}${list}`)).toEqual(whole);
    // A refused population is answered with its stable problem and reads nothing.
    const refused = await read(handler, `${path}where=${encodeURIComponent(JSON.stringify([{ column: 'secret', value: 1 }]))}${WINDOW}`);
    expect(refused).toMatchObject({ status: 400, body: { code: 'WYRD_SPEC_400_VALIDATION' }, requests: [] });
  }

  // The first HTML still carries every section; Observe streams its support after the list, with no facet read until one opens.
  const first = (await loadVerify(asSession('verify', { isDataRequest: false }))) as unknown as { verify: { support: { facets: Record<string, { result: { state: string } }> } } };
  expect(Object.values(first.verify.support.facets).map((facet) => facet.result.state)).toEqual(['populated', 'populated']);
  const observed = (await loadObserve(asSession(`observe?${WINDOW.slice(1)}`, { isDataRequest: false }))) as unknown as { observe: { list: { result: { state: string } }; support: Promise<{ overview: { totals: { state: string } }; facets?: unknown }> } };
  expect(observed.observe.list.result.state).toBe('populated');
  expect(observed.observe.support).toBeInstanceOf(Promise);
  const streamedSupport = await observed.observe.support;
  expect(streamedSupport.overview.totals.state).toBe('populated');
  expect(streamedSupport.facets).toBeUndefined();

});

test('each Observe request validates its custom predicate once before reading, and a refused one reads nothing', async () => {
  const requests: WireRequest[] = [];
  let refusal: WireResult | undefined;
  host.executor = {
    run: (batch, signal) => {
      requests.push(...batch);
      if (!batch.some((request) => request.op === 'bifrost.validate_predicate')) return fixtureExecutor.run(batch, signal);
      return Promise.resolve(batch.map(() => refusal ?? { ok: true, value: { expression: 'duration_ms > 5' } })) as never;
    }
  };
  const custom = `signal=traces&where_sql=${encodeURIComponent('duration_ms>5')}${WINDOW}`;
  const ops = () => requests.map((request) => request.op);
  const refresh = async () => {
    requests.length = 0;
    const data = (await loadObserve(asSession(`observe?${custom}`, { isDataRequest: true }))) as unknown as { observe: { list: { result: { state: string } } } };
    const list = { state: data.observe.list.result.state, ops: ops() };
    requests.length = 0;
    const response = await getObserveSupport(asSession(`observe/support?${custom}`));
    return { list, support: { status: response.status, body: await response.json(), ops: ops() } };
  };

  // A client refresh is two host requests; each validates the predicate once, first, then reads under it.
  const valid = await refresh();
  expect(valid.list.state).not.toBe('error');
  expect(valid.list.ops[0]).toBe('bifrost.validate_predicate');
  expect(valid.list.ops.filter((op) => op === 'bifrost.validate_predicate')).toHaveLength(1);
  expect(valid.support.status).toBe(200);
  expect(valid.support.ops[0]).toBe('bifrost.validate_predicate');
  expect(valid.support.ops.filter((op) => op === 'bifrost.validate_predicate')).toHaveLength(1);
  expect(valid.support.ops.length).toBeGreaterThan(1);

  // A refused or denied predicate stops both requests at the validation, with no dependent read.
  for (const [code, status, state] of [
    ['WYRD_VALA_400_QUERY_INVALID_SQL', 400, 'error'],
    ['WYRD_VALA_403_QUERY_FORBIDDEN', 403, 'denied']
  ] as const) {
    refusal = { ok: false, problem: { code, title: code, status } };
    const refused = await refresh();
    expect(refused.list).toEqual({ state, ops: ['bifrost.validate_predicate'] });
    expect(refused.support.ops).toEqual(['bifrost.validate_predicate']);
    expect(refused.support.body.overview.totals).toMatchObject({ state, problem: { code } });
  }
});

test('a support read stops its upstream reads when the browser closes the connection, and leaves the connection as it found it', async () => {
  const signals: AbortSignal[] = [];
  host.executor = {
    run: async (batch, signal) => {
      if (!batch.some(supporting)) return fixtureExecutor.run(batch, signal);
      if (signal) signals.push(signal);
      return new Promise((_, reject) => signal?.addEventListener('abort', () => reject(signal.reason)));
    }
  };
  for (const [handler, path] of [
    [getVerifySupport, 'verify/support'],
    [getObserveSupport, 'observe/support']
  ] as const) {
    signals.length = 0;
    const socket = new EventEmitter();
    const read = handler(asSession(path, { platform: { req: { socket } } }));
    await vi.waitFor(() => expect(signals.length).toBeGreaterThan(0));
    expect(signals.some((signal) => signal.aborted)).toBe(false);
    socket.emit('close');
    expect(signals.every((signal) => signal.aborted)).toBe(true);
    await expect(read).rejects.toBeDefined();
    expect(socket.listenerCount('close')).toBe(0);
  }
  // A completed read stops listening, so a kept-alive connection gathers no listeners.
  host.executor = fixtureExecutor;
  const socket = new EventEmitter();
  expect((await getVerifySupport(asSession('verify/support', { platform: { req: { socket } } }))).status).toBe(200);
  expect(socket.listenerCount('close')).toBe(0);
});

test('every Metrics read stops upstream when the browser closes the connection', async () => {
  const signals: AbortSignal[] = [];
  host.executor = {
    run: async (_batch, signal) => {
      if (signal) signals.push(signal);
      return new Promise((_, reject) => signal?.addEventListener('abort', () => reject(signal.reason)));
    }
  };
  const counter = [
    { column: 'metric_name', value: 'ui.ticks' },
    { column: 'metric_type', value: 'sum' },
    { column: 'unit', value: '1' },
    { column: 'aggregation_temporality', value: 2 },
    { column: 'is_monotonic', value: true }
  ];
  const at = `signal=metrics&from=${RANGE.from}&to=${RANGE.to}&where=${encodeURIComponent(JSON.stringify(counter))}`;
  // The cadence probe, the refined chart, the group keys and the rail search.
  for (const mode of ['cadence=', 'chart=30', 'keys=', 'q=ui']) {
    signals.length = 0;
    const socket = new EventEmitter();
    const read = getObserveMetrics(asSession(`observe/metrics?${at}&${mode}`, { platform: { req: { socket } } }));
    await vi.waitFor(() => expect(signals.length).toBeGreaterThan(0));
    expect(signals.some((signal) => signal.aborted)).toBe(false);
    socket.emit('close');
    expect(signals.every((signal) => signal.aborted)).toBe(true);
    await expect(read).rejects.toBeDefined();
    expect(socket.listenerCount('close')).toBe(0);
  }
});

test('a Verify facet answer that settles after its population changed never shows under the newer population', async () => {
  host.executor = fixtureExecutor;
  const open = async (search: string) => {
    const url = new URL(`http://ui.test/t/acme/verify${search}`);
    return { ...((await loadVerify({ locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url), depends: () => {} } as never)) as object), tenant: { key: 'acme', name: 'Acme' } };
  };
  // The Verifier facet answer for the first population, held until the population has changed; its counts are marked 999.
  let deliver = (_: Response) => {};
  const held = new Promise<Response>((resolve) => (deliver = resolve));
  const fetched = vi.spyOn(globalThis, 'fetch').mockImplementation(async (path) => {
    const search = new URL(String(path), 'http://ui.test').searchParams;
    return search.get('facets') === 'verifier_card_uid' && search.get('charts') === '0' ? held : getVerifySupport(asSession(`verify/support?${search}`));
  });
  const page = render(VerifyPage, { data: await open('') } as never);
  await waitFor(() => expect(page.getByRole('region', { name: 'executions rows' })).toBeInTheDocument());
  await fireEvent.click(within(page.getByRole('list', { name: 'More facets' })).getByRole('button', { name: '+ Verifier' }));
  await vi.waitFor(() => expect(fetched).toHaveBeenCalled());
  const stale = await (await getVerifySupport(asSession('verify/support?facets=verifier_card_uid&charts=0'))).json();
  const facet = stale.facets.verifier_card_uid.result.data.facets[0];
  facet.values.rows = facet.values.rows.map(([value, , ...rest]: unknown[]) => [value, 999, ...rest]);
  // The reader narrows to failed executions, then the first population's answer arrives.
  await page.rerender({ data: await open(`?where=${encodeURIComponent(JSON.stringify([{ column: 'verdict', value: 'failed' }]))}`) } as never);
  deliver(Response.json(stale));
  await new Promise((resolve) => setTimeout(resolve));
  await tick();
  expect(page.getByRole('list', { name: 'More facets' })).toHaveTextContent('− Verifier');
  expect(page.getByRole('navigation', { name: 'Filter executions' })).not.toHaveTextContent('999');
  fetched.mockRestore();
  page.unmount();
});

test('Live starts no refresh until the last refresh has read its support, and stops when the page goes', async () => {
  host.executor = fixtureExecutor;
  const data = await loadVerify(asSession('verify?live=1', { isDataRequest: false }));
  const body = JSON.stringify((data as unknown as { verify: { support: unknown } }).verify.support);
  const answers: ((response: Response) => void)[] = [];
  const fetched = vi.spyOn(globalThis, 'fetch').mockImplementation(() => new Promise<Response>((resolve) => answers.push(resolve)));
  vi.mocked(invalidate).mockReset().mockResolvedValue(undefined);
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval'] });
  try {
    const page = render(VerifyPage, { data: { ...data, tenant: { key: 'acme', name: 'Acme' } } } as never);
    // The list refreshed at once; its support is still being read across three more tick opportunities.
    await vi.advanceTimersByTimeAsync(35_000);
    expect(invalidate).toHaveBeenCalledTimes(1);
    expect(invalidate).toHaveBeenCalledWith('wyrd:verify');
    expect(fetched).toHaveBeenCalledTimes(1);
    const [href, init] = fetched.mock.calls[0] as [string, RequestInit];
    expect(href).toMatch(/^\/t\/acme\/verify\/support\?/);
    expect(new URL(href, 'http://ui.test').searchParams.get('live')).toBeNull();
    expect(init.signal?.aborted).toBe(false);

    // A failed support read settles the refresh: the list stays, the failure is said, and the next tick runs.
    answers[0](new Response(JSON.stringify(wyrdProblem('upstream', 'connection reset')), { status: 502, headers: { 'content-type': 'application/problem+json' } }));
    await vi.advanceTimersByTimeAsync(0);
    expect(page.getByRole('region', { name: 'executions rows' })).toBeInTheDocument();
    expect(page.container).toHaveTextContent('connection reset');
    await vi.advanceTimersByTimeAsync(10_000);
    expect(invalidate).toHaveBeenCalledTimes(2);
    expect(fetched).toHaveBeenCalledTimes(2);

    // A successful one does too, and shows what it read.
    answers[1](new Response(body, { status: 200, headers: { 'content-type': 'application/json' } }));
    await vi.advanceTimersByTimeAsync(0);
    expect(page.container).not.toHaveTextContent('connection reset');
    expect(page.getByRole('region', { name: 'By Verifier' })).toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(invalidate).toHaveBeenCalledTimes(3);

    // Leaving cancels the read in flight, and no tick follows.
    page.unmount();
    expect((fetched.mock.calls[2][1] as RequestInit).signal?.aborted).toBe(true);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(invalidate).toHaveBeenCalledTimes(3);
  } finally {
    vi.useRealTimers();
    fetched.mockRestore();
  }
});

test('the Repositories index lists its Cards without waiting for the GitHub connection', async () => {
  let connected = false;
  const listedBefore: boolean[] = [];
  host.executor = {
    run: async (batch, signal) => {
      if (batch.some((request) => request.op === 'cards.repositories')) listedBefore.push(!connected);
      const answers = await fixtureExecutor.run(batch, signal);
      if (batch.some((request) => request.op === 'github.get_connection')) await new Promise((settle) => setTimeout(settle, 10)).then(() => (connected = true));
      return answers;
    }
  };
  const url = new URL('http://ui.test/t/acme/repositories');
  const data = (await loadRepositories({ locals: { browserSession: { client: () => ({}) } }, params: { tenantKey: 'acme' }, url, request: new Request(url) } as never)) as { index: RepositoryIndexProps };

  expect(data.index.result.state).toBe('populated');
  expect(listedBefore[0]).toBe(true);
});

test('the Repositories workspace keeps its index state, opens exact versions and leads to the connection', async () => {
  const requests: WireRequest[] = [];
  const tenant = { key: 'acme', name: 'Acme' };
  const event = (path: string, params: object, executor: Executor) => {
    host.executor = { run: (batch, signal) => (requests.push(...batch), executor.run(batch, signal)) };
    requests.length = 0;
    const url = new URL(`http://ui.test/t/acme/${path}`);
    return { locals: { browserSession: { client: () => ({}) } }, params: { tenantKey: 'acme', ...params }, url, request: new Request(url) } as never;
  };
  const index = async (search = '', executor: Executor = fixtureExecutor) => render(RepositoriesPage, { data: { ...(await loadRepositories(event(`repositories${search}`, {}, executor))), tenant } } as never);
  const detail = async (rest: string, executor: Executor = fixtureExecutor) =>
    render(RepositoryPage, { data: { ...(await loadRepository(event(`repositories/${rest}`, { name: decodeURIComponent(rest.split('?')[0]) }, executor))), tenant } } as never);
  const undeclared = async (rest: string) =>
    render(UndeclaredPage, { data: { ...(await loadUndeclared(event(`repositories/github/${rest}`, { repositoryId: rest.split('?')[0] }, fixtureExecutor))), tenant } } as never);
  vi.mocked(goto).mockClear();

  // The index URL round-trips search and Show; an unknown Show is refused before any read.
  expect(writeIndex({ query: 'pay', show: 'ready' })).toBe('?q=pay&show=ready');
  expect(readIndex(new URLSearchParams('?q=pay&show=ready'))).toEqual({ query: 'pay', show: 'ready' });
  expect(writeIndex({})).toBe('');
  const refused = await index('?show=paused');
  expect(refused.container).toHaveTextContent('WYRD_SPEC_400_VALIDATION');
  expect(requests).toEqual([]);
  refused.unmount();

  // Rows open the exact version and carry the index state, so the way back restores it.
  const filtered = await index('?q=acme&show=ready');
  expect(filtered.getByRole('heading', { level: 1, name: 'Repositories' })).toBeInTheDocument();
  expect(filtered.container).toHaveTextContent('1 of 4 shown');
  await fireEvent.click(filtered.getByRole('button', { name: 'payments-api' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/repositories/payments-api?version=1.4.0&back=%3Fq%3Dacme%26show%3Dready');
  await fireEvent.click(within(filtered.getByRole('group', { name: 'Show' })).getByRole('button', { name: 'No Card' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/repositories?q=acme&show=undeclared', { keepFocus: true, noScroll: true });
  await fireEvent.click(filtered.getByRole('button', { name: 'GitHub connection' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/settings/integrations/github');
  filtered.unmount();
  const all = await index();
  await fireEvent.click(all.getByRole('button', { name: 'acme/web-checkout' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/repositories/github/741660215');
  all.unmount();

  // The detail: policy and access first, then this Repository's executions from the shared Verify population.
  expect(repositoryHref('/t/acme', { kind: 'Repository', name: 'a b', version: '1.0.0' }, { declaration: 'toml', back: '?q=x' })).toBe('/t/acme/repositories/a%20b?version=1.0.0&declaration=toml&back=%3Fq%3Dx');
  const page = await detail('payments-api?version=1.3.0&back=%3Fq%3Dacme%26show%3Dready');
  expect(page.getByRole('link', { name: 'Repositories' })).toHaveAttribute('href', '/t/acme/repositories?q=acme&show=ready');
  expect(page.container).toHaveTextContent('not selected · viewing only');
  // Activity filters on the Repository the execution recorded as its subject, every version, as Verify's Repository facet does.
  const where = [{ column: 'repository', value: 'payments-api' }];
  const activity = requests.filter((request) => request.op === 'bifrost.query') as Extract<WireRequest, { op: 'bifrost.query' }>[];
  expect(activity).toHaveLength(1);
  expect(activity[0].sql).toContain('repository = $3');
  expect(activity[0].params?.slice(2)).toEqual(['payments-api']);
  // Activity is one list read: no execution's status or detail is read per row.
  expect(requests.some((request) => request.op.startsWith('verification.'))).toBe(false);
  expect(page.getByRole('link', { name: 'View all in Verify' })).toHaveAttribute('href', `/t/acme/verify?${new URLSearchParams({ last: '30d', where: JSON.stringify(where) })}`);
  // The page is three reads in three waves: the exact Card, its activity, and the Verifiers activity names. No connection read, no version listing.
  expect(requests.map((request) => request.op)).toEqual(['cards.get_by_ref', 'bifrost.query', 'cards.lookup']);
  // Navigation is real links: the closed chooser, the selected version, a Verifier definition and the connection.
  expect(page.getByRole('link', { name: '1.3.0 ▾' })).toHaveAttribute('href', '/t/acme/repositories/payments-api?version=1.3.0&chooser=&back=%3Fq%3Dacme%26show%3Dready');
  expect(page.getByRole('link', { name: 'View 1.4.0' })).toHaveAttribute('href', '/t/acme/repositories/payments-api?version=1.4.0&back=%3Fq%3Dacme%26show%3Dready');
  expect(page.getByRole('link', { name: 'Verifier definition' })).toHaveAttribute('href', '/t/acme/cards/detail?kind=Verifier&name=pr-review&version=1.3.0');
  expect(page.getByRole('link', { name: 'Manage connection' })).toHaveAttribute('href', '/t/acme/settings/integrations/github');
  await fireEvent.click(page.getByRole('tab', { name: 'wyrd.toml' }));
  expect(goto).toHaveBeenLastCalledWith('/t/acme/repositories/payments-api?version=1.3.0&declaration=toml&back=%3Fq%3Dacme%26show%3Dready', { keepFocus: true, noScroll: true });
  page.unmount();
  // An open chooser adds one page of the family, highest version first, and each version keeps the page's state.
  const choosing = await detail('payments-api?version=1.3.0&chooser=&back=%3Fq%3Dacme%26show%3Dready');
  expect(requests.map((request) => request.op)).toEqual(['cards.get_by_ref', 'cards.list', 'bifrost.query', 'cards.lookup']);
  expect(requests[1]).toMatchObject({ kind: 'Repository', name: 'payments-api', order: 'version_desc', limit: 50, cursor: null });
  const choices = choosing.container.querySelector('nav.choices') as HTMLElement;
  expect(within(choices).getAllByRole('link').map((each) => each.textContent)).toEqual(['1.4.0 · selected', '1.3.0']);
  expect(within(choices).getByRole('link', { name: '1.4.0 · selected' })).toHaveAttribute('href', '/t/acme/repositories/payments-api?version=1.4.0&back=%3Fq%3Dacme%26show%3Dready');
  choosing.unmount();

  // A refused activity read leaves policy and access readable.
  const noActivity = await detail('payments-api?version=1.4.0', {
    run: (batch, signal) => (batch[0].op === 'bifrost.query' ? stateExecutors.denied.run(batch, signal) : fixtureExecutor.run(batch, signal))
  });
  expect(noActivity.container).toHaveTextContent('✓ selected');
  expect(noActivity.getByRole('region', { name: 'Verification activity' })).toHaveTextContent('WYRD_AUTH_403_FORBIDDEN');
  noActivity.unmount();

  // The URL names one exact version; without it, or for an unknown Card, nothing else is read or shown.
  for (const rest of ['payments-api', 'payments-api?version=latest']) {
    const invalid = await detail(rest);
    expect(invalid.container).toHaveTextContent('WYRD_SPEC_400_VALIDATION');
    expect(requests).toEqual([]);
    invalid.unmount();
  }
  const unknown = await detail('nowhere?version=1.0.0');
  expect(unknown.container).toHaveTextContent('WYRD_REGISTRY_404_CARD_NOT_FOUND');
  expect(requests).toEqual([{ op: 'cards.get_by_ref', card_ref: { kind: 'Repository', name: 'nowhere', version: '1.0.0' } }]);
  expect(unknown.queryByRole('region', { name: 'Verification activity' })).toBeNull();
  unknown.unmount();

  // A reachable repository with no Card explains how to declare it; a foreign id names nothing.
  const declare = await undeclared('741660215?back=%3Fshow%3Dundeclared');
  expect(declare.getByRole('link', { name: 'Repositories' })).toHaveAttribute('href', '/t/acme/repositories?show=undeclared');
  expect(declare.container).toHaveTextContent('wyrd declare wyrd.toml');
  declare.unmount();
  const foreign = await undeclared('999');
  expect(foreign.container).toHaveTextContent('WYRD_SPEC_404_NOT_FOUND');
  expect(foreign.container.textContent).not.toMatch(/acme\/\w/);
});

test('account settings reads the profile and the own key page at once, for the session principal', async () => {
  const requested: string[] = [];
  let profiled = false;
  vi.spyOn(browserSessions, 'methods').mockResolvedValueOnce({ email_discovery: true } as LoginMethods);
  const browserSession = {
    principalId: 'p-1',
    tenantKey: 'acme',
    api: async (_method: string, path: string) => {
      requested.push(`${path} (profile answered: ${profiled})`);
      if (path !== '/principals/me') return Response.json({ items: [], next_cursor: null });
      await new Promise((settle) => setTimeout(settle, 10));
      profiled = true;
      return Response.json({ principal_id: 'p-1' });
    }
  };
  const url = new URL('http://ui.test/t/acme/settings/account?after=k-9');
  const data = await loadAccount({ locals: { browserSession }, url } as never);

  expect(data).toMatchObject({ profile: { principal_id: 'p-1' }, keys: { items: [] }, recovery: true, problem: null });
  expect(requested).toEqual(['/principals/me (profile answered: false)', '/principals/p-1/credentials?limit=50&cursor=k-9 (profile answered: false)']);
});

test('account settings and the tenant layout share one profile read in one request', async () => {
  const requested: string[] = [];
  vi.spyOn(browserSessions, 'methods').mockResolvedValueOnce({ email_discovery: false } as LoginMethods);
  vi.spyOn(browserSessions, 'metadata').mockResolvedValueOnce([] as never);
  const answer = (path: string) => (path === '/principals/me' ? { principal_id: 'p-1', display_name: 'Ada', email: 'ada@example.test' } : { items: [], next_cursor: null });
  const browserSession = { principalId: 'p-1', tenantKey: 'acme', api: async (_method: string, path: string) => (requested.push(path), Response.json(answer(path))) };
  const locals = { browserSession, tenant: { tenant: { key: 'acme', name: 'Acme' } } };
  const url = new URL('http://ui.test/t/acme/settings/account');
  const [layout, page] = await Promise.all([
    loadTenantLayout({ locals, url, cookies: {}, untrack: (read: () => unknown) => read() } as never),
    loadAccount({ locals, url } as never)
  ]);

  // One /principals/me for the request: the name block and the page show the same snapshot.
  expect(requested.filter((path) => path === '/principals/me')).toHaveLength(1);
  expect(layout).toMatchObject({ me: { name: 'Ada', email: 'ada@example.test' } });
  expect(page).toMatchObject({ profile: { principal_id: 'p-1', display_name: 'Ada' } });
});

test('Secrets lists each owner on its own: a refused owner is its problem, never an empty success', async () => {
  const refused = { type: 'about:blank', title: 'Permission denied', status: 403, code: 'WYRD_PERMISSION_403_DENIED_RBAC', remediation: 'Ask an administrator.' };
  const answers: Record<string, unknown> = {
    '/admin/gateway/views/credentials': {
      credentials: [
        {
          credential: { name: 'openai-prod', provider: 'openai', source: 'managed_secret', state: 'active', rotated_at: '2026-11-01T00:00:00Z', revoked_at: null, created_at: '2026-10-01T00:00:00Z', updated_at: '2026-11-01T00:00:00Z' },
          deployments: ['openai']
        },
        {
          credential: { name: 'openai-old', provider: 'openai', source: 'managed_secret', state: 'revoked', rotated_at: null, revoked_at: '2026-10-02T00:00:00Z', created_at: '2026-10-01T00:00:00Z', updated_at: '2026-10-02T00:00:00Z' },
          deployments: []
        }
      ],
      next: null
    },
    '/identity/oidc/connections': { active: { id: 'c-1', state: 'Active', issuer: 'https://idp.example.test/realm', client_id: 'wyrd', client_auth: 'SecretBasic' }, candidate: null, callback_url: null },
    '/admin/trusted-issuers?secret_only=true&limit=100': { issuers: [{ issuer: 'https://ci.example.test', client_id: 'ci', client_auth: 'SecretPost' }], next: 'https://ci.example.test' }
  };
  const requested: string[] = [];
  const browserSession = {
    api: async (_method: string, path: string) => {
      requested.push(path);
      return path in answers ? Response.json(answers[path]) : new Response(JSON.stringify(refused), { status: 403, headers: { 'content-type': 'application/problem+json' } });
    }
  };
  const data = (await loadSecrets({ locals: { browserSession }, url: new URL('http://ui.test/t/acme/settings/secrets') } as never)) as {
    secrets: { name: string; state: string; revoke: boolean; deployments?: string[] }[];
    next: { after: string | null; operators: string | null; issuers: string | null };
    problems: { owner: string; problem: { status: number } }[];
  };

  expect(data.secrets.map(({ name, state, revoke, deployments }) => [name, state, revoke, deployments])).toEqual([
    ['openai-prod', 'active', true, ['openai']],
    ['openai-old', 'revoked', false, []],
    ['idp.example.test', 'active', false, []],
    ['ci.example.test', 'active', false, []]
  ]);
  // Provider keys and the deployments naming each come from one Gateway read, joined by the server.
  expect(requested.filter((path) => path.startsWith('/admin/gateway'))).toEqual(['/admin/gateway/views/credentials']);
  // Operator connections refused: named, not shown as none. Issuers are one bounded page the server keeps to secret holders.
  expect(data.problems).toMatchObject([{ owner: 'operator', problem: { status: 403 } }]);
  expect(requested).toContain('/operator-connections?limit=100');
  expect(data.next).toEqual({ after: null, operators: null, issuers: 'https://ci.example.test' });

  // Past one page, More follows the cursor; a key a deployment links to beyond that page is read by name, once.
  const far = (name: string) => ({ credential: { name, provider: 'openai', source: 'managed_secret', state: 'active', rotated_at: null, revoked_at: null, created_at: '2026-10-01T00:00:00Z', updated_at: '2026-10-01T00:00:00Z' }, deployments: [] });
  answers['/admin/gateway/views/credentials?after=openai-old'] = { credentials: [far('openai-p')], next: 'openai-p' };
  answers['/admin/gateway/views/credentials?name=zz-key'] = { credentials: [far('zz-key')], next: null };
  // Operator connections and issuers each resume from their own key, still one bounded page.
  answers['/operator-connections?limit=100&after=oc-1'] = {
    connections: [{ connection_id: 'oc-2', name: 'ops-slack', provider: 'slack', workspace_id: 'T1', status: 'active', created_at: '2026-10-01T00:00:00Z', updated_at: '2026-10-01T00:00:00Z' }],
    next: null
  };
  answers['/admin/trusted-issuers?secret_only=true&limit=100&after=https%3A%2F%2Fci.example.test'] = { issuers: [], next: null };
  requested.length = 0;
  const paged = (await loadSecrets({
    locals: { browserSession },
    url: new URL('http://ui.test/t/acme/settings/secrets?after=openai-old&key=zz-key&operators=oc-1&issuers=https%3A%2F%2Fci.example.test')
  } as never)) as typeof data;
  expect(paged.secrets.filter((secret) => secret.state === 'active' && secret.name !== 'idp.example.test').map(({ name }) => name)).toEqual(['openai-p', 'zz-key', 'ops-slack']);
  expect(paged.problems).toEqual([]);
  expect(paged.next).toEqual({ after: 'openai-p', operators: null, issuers: null });
  expect(requested.filter((path) => path.startsWith('/admin/gateway'))).toEqual(['/admin/gateway/views/credentials?after=openai-old', '/admin/gateway/views/credentials?name=zz-key']);
});

test('Usage reads its month once and shows a refusal or outage as a problem, never zero', async () => {
  vi.useFakeTimers({ now: Date.UTC(2026, 10, 24, 13, 30), toFake: ['Date'] });
  const report = {
    meter_version: 1,
    accounting_start: '2026-11-03T08:00:00Z',
    retained_from: '2025-10-01T00:00:00Z',
    granularity: 'day',
    from: '2026-10-01T00:00:00Z',
    to: '2026-11-01T00:00:00Z',
    buckets: [
      { start: '2026-11-04T00:00:00Z', source: 'traces', bytes: 3_000_000_000, rows: 10, objects: 0 },
      { start: '2026-11-04T00:00:00Z', source: 'custom_data', bytes: 1_000_000_000, rows: 5, objects: 0 }
    ],
    totals: (['traces', 'logs', 'metrics', 'verification', 'gateway', 'custom_data', 'other_managed'] as const).map((source) => ({
      source,
      bytes: source === 'traces' ? 3_000_000_000 : source === 'custom_data' ? 1_000_000_000 : 0,
      rows: 0,
      objects: 0
    })),
    total_bytes: 4_000_000_000,
    provisional: true,
    freshness: { last_projected_at: '2026-11-24T13:24:00Z', pending_summaries: 2, oldest_pending_at: '2026-11-24T13:00:00Z' },
    storage: { stored_bytes: 312_500_000, standalone_bytes: 12_500_000, measured_at: '2026-11-24T13:30:00Z', provisional: true },
    storage_period: { from: '2026-11-01T00:00:00Z', to: '2026-12-01T00:00:00Z', measured_through: '2026-11-24T13:30:00Z', standalone_byte_microseconds: '0', provisional: true },
    estimate: null
  } satisfies CardTypes.UsageReport;
  const requested: string[] = [];
  const answer = (status: number, body: unknown) => (path: string) => {
    requested.push(path);
    return status === 200 ? Response.json(body) : new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/problem+json' } });
  };
  const visit = async (search: string, api: (path: string) => Response) => {
    requested.length = 0;
    const url = new URL(`http://ui.test/t/acme/settings/usage${search}`);
    return (await loadUsage({ locals: { browserSession: { api: async (_method: string, path: string) => api(path) } }, url } as never)) as { period: { key: string }; periods: { key: string }[] };
  };

  // One read per page load, bound to the picked UTC month at daily granularity.
  const data = await visit('?period=2026-10', answer(200, report));
  expect(requested).toEqual(['/usage?from=2026-10-01T00%3A00%3A00.000Z&to=2026-11-01T00%3A00%3A00.000Z&granularity=day']);
  expect((await visit('?period=1999-01', answer(200, report))).period.key).toBe('2026-11');
  expect(requested).toEqual(['/usage?from=2026-11-01T00%3A00%3A00.000Z&to=2026-12-01T00%3A00%3A00.000Z&granularity=day']);
  expect(data.periods.map(({ key }) => key)).toEqual(['2026-11', '2026-10', '2026-09']);

  const tenant = { key: 'acme', name: 'Acme' };
  const shown = render(UsagePage, { data: { ...(await visit('', answer(200, report))), tenant } } as never);
  expect(shown.getByTestId('usage-total')).toHaveTextContent('4.00 GB');
  expect(shown.getByTestId('usage-freshness')).toHaveTextContent('Counted through 24 Nov 2026, 13:00 UTC · updated 6 min ago');
  expect(shown.getByTestId('usage-freshness')).toHaveTextContent('2 summaries still being counted');
  expect(shown.getByTestId('usage-freshness')).toHaveTextContent('Counted from 3 Nov 2026, 08:00 UTC');
  expect(shown.getByTestId('usage-provisional')).toBeInTheDocument();
  // Every server source is charted and listed in the server's order, never regrouped.
  expect(shown.getAllByRole('button').map((button) => button.textContent?.trim())).toEqual([
    'Traces',
    'Logs',
    'Metrics',
    'Verification evidence',
    'Gateway capture',
    'Custom data',
    'Other managed data'
  ]);
  expect(shown.getByRole('region', { name: 'Accepted ingress by source' }).querySelectorAll('tbody tr')).toHaveLength(7);
  expect(decodeURIComponent(shown.getByTestId('usage-csv').getAttribute('href') ?? '')).toContain(
    'date_utc,source,accepted_bytes\n2026-11-04,traces,3000000000\n2026-11-04,custom_data,1000000000\n'
  );
  expect(shown.getByTestId('retained-stored')).toHaveTextContent('0.31 GB');
  // Current storage that may still change says so, as provisional ingress does.
  expect(shown.getByTestId('retained-provisional')).toHaveTextContent('May still change');
  expect(shown.getByTestId('retained')).toHaveTextContent('312,500,000 bytes');
  // The accepted data storage holds and the compression are never inferred from ingress.
  expect(shown.getByTestId('retained').textContent?.match(/Not measured/g)).toHaveLength(2);
  shown.unmount();

  for (const [status, code, text] of [
    [403, 'WYRD_PERMISSION_403_DENIED_RBAC', "You can't read usage in this workspace"],
    [503, 'WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE', 'Usage is unavailable']
  ] as const) {
    const refused = render(UsagePage, { data: { ...(await visit('', answer(status, { title: 'x', status, code }))), tenant } } as never);
    expect(requested).toHaveLength(1);
    expect(refused.getByTestId('usage-problem')).toHaveTextContent(text);
    expect(refused.queryByTestId('usage-total')).toBeNull();
    expect(refused.queryByTestId('usage-csv')).toBeNull();
    refused.unmount();
  }
  vi.useRealTimers();
});

test('Settings connects and disconnects GitHub once through the host and reads state back', async () => {
  const tenant = { key: 'acme', name: 'Acme' };
  const open = async (executor: Executor) => {
    host.executor = executor;
    const url = new URL('http://ui.test/t/acme/settings/integrations/github');
    return render(GithubPage, { data: { ...(await loadGithub({ locals: { browserSession: { client: () => ({}) } }, params: { tenantKey: 'acme' }, url, request: new Request(url) } as never)), tenant } } as never);
  };
  const here = '/t/acme/settings/integrations/github';
  const answers: ((response: Response) => void)[] = [];
  const fetched = vi.spyOn(globalThis, 'fetch').mockImplementation(() => new Promise<Response>((resolve) => answers.push(resolve)));
  const opened = vi.spyOn(window, 'open').mockReturnValue(null);
  vi.mocked(invalidateAll).mockClear();

  // Connect asks the host for the authorization URL once, then leaves for GitHub in the same tab.
  const start = await open(connectionExecutor({ state: 'not_connected' }));
  expect(start.getByRole('heading', { level: 1, name: 'GitHub' })).toBeInTheDocument();
  const connect = () => start.getByRole('button', { name: 'Connect GitHub' });
  await fireEvent.click(connect());
  await waitFor(() => expect(connect()).toBeDisabled());
  await fireEvent.click(connect());
  expect(fetched.mock.calls).toEqual([[`${here}/connection`, { method: 'POST' }]]);
  answers[0](Response.json({ authorization_url: 'https://github.com/apps/wyrd-verify/installations/new?state=s1' }));
  await waitFor(() => expect(opened).toHaveBeenCalledWith('https://github.com/apps/wyrd-verify/installations/new?state=s1', '_self'));
  start.unmount();
  // A refused connect stays on the page with the server's code.
  const refusedStart = await open(connectionExecutor({ state: 'not_connected' }));
  await fireEvent.click(refusedStart.getByRole('button', { name: 'Connect GitHub' }));
  answers[1](Response.json({ code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied', status: 403 }, { status: 403 }));
  await waitFor(() => expect(refusedStart.container).toHaveTextContent('WYRD_PERMISSION_403_DENIED_RBAC'));
  expect(opened).toHaveBeenCalledTimes(1);
  refusedStart.unmount();

  // Disconnect is one confirmed host request; the page then reads the connection back.
  fetched.mockClear();
  vi.mocked(invalidateAll).mockClear();
  const connected = await open(fixtureExecutor);
  const dialog = connected.container.querySelector('dialog') as HTMLDialogElement;
  dialog.showModal = vi.fn();
  const confirm = async () => {
    await fireEvent.click(connected.getByRole('button', { name: 'Disconnect' }));
    dialog.returnValue = 'confirm';
    await fireEvent(dialog, new Event('close'));
  };
  await confirm();
  await waitFor(() => expect(connected.getByRole('button', { name: 'Disconnect' })).toBeDisabled());
  expect(fetched.mock.calls).toEqual([[`${here}/connection`, { method: 'DELETE' }]]);
  expect(invalidateAll).not.toHaveBeenCalled();
  answers[2](Response.json({ host: 'github.com', app: { id: 4242, slug: 'wyrd-verify' }, state: 'not_connected', repositories: [] }));
  await waitFor(() => expect(invalidateAll).toHaveBeenCalledTimes(1));
  await waitFor(() => expect(connected.getByRole('button', { name: 'Disconnect' })).toBeEnabled());
  // A refusal is shown with its code and the connection stays as the server reports it.
  await confirm();
  answers[3](Response.json({ code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied', status: 403 }, { status: 403 }));
  await waitFor(() => expect(connected.container).toHaveTextContent('WYRD_PERMISSION_403_DENIED_RBAC'));
  expect(connected.container).toHaveTextContent('Connected');
  connected.unmount();

  // Denied, and an App that is not configured, show the problem and no action or Card read.
  const calls: WireRequest[] = [];
  const noApp = await open({ run: (batch) => (calls.push(...batch), Promise.resolve(batch.map(() => ({ ok: false, problem: { code: 'WYRD_GITHUB_503_NOT_CONFIGURED', title: 'GitHub App not configured', status: 503 } }))) as never) });
  expect(noApp.container).toHaveTextContent('WYRD_GITHUB_503_NOT_CONFIGURED');
  expect(noApp.queryByRole('button')).toBeNull();
  expect(calls).toEqual([{ op: 'github.get_connection' }]);
  fetched.mockRestore();
  opened.mockRestore();
});

test('a pull request page follows the latest review, keeps a pinned review and both cursors in its URL and opens a member', async () => {
  const requests: WireRequest[] = [];
  const tenant = { key: 'acme', name: 'Acme' };
  const IDENTITY = `host=${REVIEW.host}&repository_id=${REVIEW.repository_id}`;
  /** The layout and page data of /t/acme/repositories/payments-api/pulls/`rest`, each load's requests kept apart. */
  const load = async (rest: string, executor: Executor = fixtureExecutor) => {
    const waves: (readonly WireRequest[])[] = [];
    host.executor = { run: (batch, signal) => (requests.push(...batch), waves.push(batch), executor.run(batch, signal)) };
    requests.length = 0;
    const url = new URL(`http://ui.test/t/acme/repositories/payments-api/pulls/${rest}`);
    const event = { locals: { browserSession: { client: () => ({}) } }, params: { tenantKey: 'acme', name: 'payments-api', number: rest.split('?')[0] }, url, request: new Request(url) };
    const layout = await loadLayout(event as never);
    const page = (await loadPull({ ...event, parent: async () => layout } as never)) ?? {};
    return { data: { ...layout, ...page, tenant }, waves };
  };
  /** The pull request page at `rest`. */
  const pull = async (rest: string, executor?: Executor) => render(PullPage, { data: (await load(rest, executor)).data } as never);
  vi.mocked(goto).mockClear();
  expect(pullHref('/t/acme', { repository: 'a b', number: 7 })).toBe('/t/acme/repositories/a%20b/pulls/7');
  expect(pullHref('/t/acme', { repository: 'a b', number: 7, host: 'github.com', repository_id: '1', generation: 'g 1', history: ['t', 'g'], members: ['v', '1', 'u', 'e'] })).toBe(
    `/t/acme/repositories/a%20b/pulls/7?${new URLSearchParams({ host: 'github.com', repository_id: '1', set: 'g 1', history: '["t","g"]', members: '["v","1","u","e"]' })}`
  );

  // A link by Repository name alone resolves its provider identity once through the Repository Card, then redirects to the identity link.
  await expect(load('482?set=g1')).rejects.toMatchObject({ status: 307, location: `/t/acme/repositories/payments-api/pulls/482?set=g1&${IDENTITY}` });
  expect(requests.map((request) => request.op)).toEqual(['cards.list', 'cards.get_by_ref']);

  // The plain identity link shows the latest review and its members by the Verifiers admission froze: P1, P2, P3 and P4, one wave each.
  const first = await load(`482?${IDENTITY}`);
  expect(first.waves.map((wave) => wave.map((request) => request.op))).toEqual([['bifrost.query'], ['bifrost.query'], ['bifrost.query'], ['bifrost.query']]);
  const latest = render(PullPage, { data: first.data } as never);
  expect(latest.getByRole('heading', { level: 1 })).toHaveTextContent('Refund window follows the 30-day policy');
  expect(latest.queryByRole('status')).toBeNull();
  expect(latest.getAllByRole('row').slice(1).map((row) => row.querySelectorAll('td')[1].textContent?.trim())).toEqual(['latency-drift@1.0.0', 'ticket-policy@1.1.0']);
  // Each review, member and Verifier is a link: the earlier review's URL pins it, a member leads to its exact execution and a Verifier to its exact definition.
  const reviews = within(latest.getByRole('navigation', { name: 'Reviews of #482' })).getAllByRole('link');
  expect(reviews.map((link) => link.getAttribute('href'))).toEqual([`/t/acme/repositories/payments-api/pulls/482?${IDENTITY}`, `/t/acme/repositories/payments-api/pulls/482?${IDENTITY}&set=${REVIEW.earlier}`]);
  expect(latest.getByRole('link', { name: 'exec_failed' })).toHaveAttribute('href', '/t/acme/verify/executions/exec_failed');
  expect(latest.getByRole('link', { name: 'ticket-policy@1.1.0' })).toHaveAttribute('href', '/t/acme/cards/detail?kind=Verifier&name=ticket-policy&version=1.1.0');
  latest.unmount();

  // The pinned link stays on its review: a refused admission keeps its code beside its own recorded status.
  const pinned = await pull(`482?${IDENTITY}&set=${REVIEW.earlier}`);
  expect(pinned.getByRole('status')).toHaveTextContent('You are viewing earlier review');
  expect(pinned.getAllByRole('row').slice(1).map((row) => [...row.querySelectorAll('td')].slice(0, 4).map((cell) => cell.textContent?.trim()))).toEqual([
    ['exec_waiting', 'latency-drift@1.0.0', 'reserved', '◷waiting'],
    ['exec_cancelled', 'ticket-policy@1.1.0', '✕ refusedWYRD_VERIFICATION_429_ADMISSION_LIMITED', '✕errored']
  ]);
  expect(within(pinned.getByRole('status')).getByRole('link')).toHaveAttribute('href', `/t/acme/repositories/payments-api/pulls/482?${IDENTITY}`);
  pinned.unmount();

  // Each continuation is its own load's read: a member page reads P2–P4 beside the history, and a history page reads P1 with no member read.
  const more = await load(`482?${IDENTITY}&set=${REVIEW.latest}&${new URLSearchParams({ members: JSON.stringify(['latency-drift', '1.0.0', VERIFIER_UIDS.drift, 'exec_passed']) })}`);
  expect(more.data).toMatchObject({ generation: REVIEW.latest, membersCursor: ['latency-drift', '1.0.0', VERIFIER_UIDS.drift, 'exec_passed'] });
  const older = await load(`482?${IDENTITY}&${new URLSearchParams({ history: JSON.stringify(['2026-10-20T11:57:40.000000Z', REVIEW.latest]) })}`);
  expect(older.waves).toHaveLength(1);
  expect(older.data).toMatchObject({ historyCursor: ['2026-10-20T11:57:40.000000Z', REVIEW.latest] });
  expect(older.data).not.toHaveProperty('selected');

  // A pinned review that is not retained is reported and never replaced by the latest.
  const gone = await pull(`482?${IDENTITY}&set=never-retained`);
  expect(gone.getByRole('status')).toHaveTextContent('is not retained for this pull request');
  expect(gone.container.querySelector('table')).toBeNull();
  gone.unmount();

  // Another pull request of the same repository has its own reviews: none retained.
  const none = await pull(`1?${IDENTITY}`);
  expect(none.container).toHaveTextContent('No review is retained for this pull request.');
  expect(none.container.querySelector('table')).toBeNull();
  none.unmount();
  // A refused history read is that refusal, after one statement.
  const denied = await pull(`482?${IDENTITY}`, stateExecutors.denied);
  expect(denied.container).toHaveTextContent('WYRD_AUTH_403_FORBIDDEN');
  expect(requests.map((request) => request.op)).toEqual(['bifrost.query']);
  denied.unmount();
  // A malformed number reads nothing.
  const malformed = await pull(`latest?${IDENTITY}`);
  expect(malformed.container).toHaveTextContent('WYRD_SPEC_400_VALIDATION');
  expect(requests).toEqual([]);
});

test('Repository activity, Verify and an execution each lead to the pull request review sets', async () => {
  const tenant = { key: 'acme', name: 'Acme' };
  const session = { locals: { browserSession: { client: () => ({}), api: () => Promise.resolve(new Response()) } } };
  host.executor = fixtureExecutor;
  vi.mocked(goto).mockClear();

  // Repository activity names each row's pull request; pressing it opens that row's own review set.
  const repositoryUrl = new URL('http://ui.test/t/acme/repositories/payments-api?version=1.4.0');
  const repository = render(RepositoryPage, { data: { ...(await loadRepository({ ...session, params: { tenantKey: 'acme', name: 'payments-api' }, url: repositoryUrl, request: new Request(repositoryUrl) } as never)), tenant } } as never);
  const activity = within(repository.getByRole('region', { name: 'Verification activity' }));
  // Each row names its pull request, the head it reviewed and the policy version that admitted it, in the mock's order.
  expect(activity.getAllByRole('columnheader').map((cell) => cell.textContent?.replace(/[↑↓]/g, '').trim())).toEqual(['Time', 'Pull request', 'Head', 'Verifier', 'Policy', 'Status', 'Verdict']);
  const pulled = activity.getAllByRole('row').find((row) => row.textContent?.includes('payments-api#482'));
  expect(pulled && within(pulled).getByTitle('9f2c1ab0c4')).toHaveTextContent(/^9f2c1ab$/);
  await fireEvent.click(activity.getAllByRole('button', { name: 'payments-api#482' })[0]);
  // The link names the provider identity and exact generation the row's review record holds, so the pull request page reads no Repository Card.
  expect(goto).toHaveBeenLastCalledWith(`/t/acme/repositories/payments-api/pulls/482?host=${REVIEW.host}&repository_id=${REVIEW.repository_id}&set=${REVIEW.latest}`);
  repository.unmount();

  // Verify counts and groups by pull request over the same population, and its rows open the same page.
  const state = readState(new URLSearchParams());
  expect(verifyInputs(state, ['pull_request']).facets).toEqual([expect.objectContaining({ facets: ['pull_request'] })]);
  expect(verifyInputs({ ...state, group: 'pull_request' }).list).toMatchObject({ groupBy: 'pull_request' });
  expect(verifyStep(state, { name: 'pull_request.open', input: { repository: 'a b', number: 7 } }, '')).toEqual({ pull: '/repositories/a%20b/pulls/7' });
  expect(verifyStep(state, { name: 'pull_request.open', input: { repository: 'api', number: 7, generation: 'g1' } }, '')).toEqual({ pull: '/repositories/api/pulls/7?set=g1' });
  // An execution's link carries the provider identity its review row recorded, so the page reads no Repository Card.
  expect(verifyStep(state, { name: 'pull_request.open', input: { repository: 'api', number: 7, host: 'github.com', repository_id: '1', generation: 'g1' } }, '')).toEqual({ pull: '/repositories/api/pulls/7?host=github.com&repository_id=1&set=g1' });
});

import WorkspacePage from '../routes/signup/workspace/+page.svelte';

test('the workspace page renders the configured Turnstile challenge and sends its token', async () => {
  const posted: Record<string, unknown>[] = [];
  vi.stubGlobal('fetch', vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/auth/signup/proof') return Response.json({ method: 'google' });
    posted.push(JSON.parse(String(init?.body)));
    return Response.json({ status: 403, code: 'WYRD_AUTH_403_SIGNUP_CHALLENGE', title: 'Forbidden', remediation: '' }, { status: 403 });
  }));
  // A stub of Cloudflare's widget: each render or reset solves the challenge with the next token.
  type Options = { sitekey: string; action: string; callback: (token: string) => void };
  const widgets: { element: Element; options: Options }[] = [];
  const reset = vi.fn();
  const remove = vi.fn();
  let issued = 0;
  const solve = () => {
    issued += 1;
    widgets[0].options.callback(`tok-${issued}`);
  };
  vi.stubGlobal('turnstile', {
    render(element: Element, options: Options) {
      widgets.push({ element, options });
      solve();
      return 'widget-1';
    },
    reset(id: string) {
      reset(id);
      solve();
    },
    remove
  });
  try {
    const page = render(WorkspacePage, { data: { mail: true, problem: null, challenge: '0x4AAA-site' } } as never);
    await page.findByLabelText('Workspace name');
    await waitFor(() => expect(widgets).toHaveLength(1));
    expect(widgets[0].options).toMatchObject({ sitekey: '0x4AAA-site', action: 'signup' });
    expect(page.getByTestId('turnstile')).toContainElement(widgets[0].element as HTMLElement);
    await fireEvent.input(page.getByLabelText('Workspace name'), { target: { value: 'Acme Research' } });
    await fireEvent.click(page.getByRole('button', { name: 'Create workspace' }));
    await page.findByText('Complete the challenge below, then create the workspace again.');
    expect(posted[0]).toMatchObject({ slug: 'acme-research', challenge_token: 'tok-1' });
    // A Siteverify token is single-use, so a refused attempt asks for a fresh one.
    expect(reset).toHaveBeenCalledWith('widget-1');
    await fireEvent.click(page.getByRole('button', { name: 'Create workspace' }));
    await waitFor(() => expect(posted[1]).toMatchObject({ challenge_token: 'tok-2' }));
    page.unmount();
    await waitFor(() => expect(remove).toHaveBeenCalledWith('widget-1'));

    // Without a configured challenge there is no widget and no token.
    widgets.length = 0;
    posted.length = 0;
    const plain = render(WorkspacePage, { data: { mail: true, problem: null, challenge: null } } as never);
    await fireEvent.input(await plain.findByLabelText('Workspace name'), { target: { value: 'Acme Research' } });
    await fireEvent.click(plain.getByRole('button', { name: 'Create workspace' }));
    await waitFor(() => expect(posted).toHaveLength(1));
    expect(posted[0]).not.toHaveProperty('challenge_token');
    expect(plain.queryByTestId('turnstile')).toBeNull();
    expect(widgets).toHaveLength(0);
  } finally {
    vi.unstubAllGlobals();
  }
});

import SignupPage from '../routes/signup/+page.svelte';

test('a refused provider proof has no code to show, so the problem shows none', () => {
  const page = render(SignupPage, { data: { signup: true, local: true, providers: ['google'], failed: true, problem: null } } as never);
  const problem = page.getByRole('alert');
  expect(problem).toHaveTextContent('Sign-in was not confirmed');
  expect(problem.querySelector('code')).toBeNull();
});

test('a maintenance run that leaves failures lists them in a named, keyboard-reachable scroll region', () => {
  const report = { current: 3, changed: 1, remaining: 1, bounded: false, failures: [{ store: 'operator_connections', data_tenant_id: 'tenant-a', owner: 'ops-slack', reason: 'key_unavailable' }] };
  const page = render(StoredSecretsPage, {
    props: { data: {}, form: { report } } as never,
    context: new Map([['console-reauth', { guard: () => async () => undefined }]])
  });
  const region = page.getByRole('region', { name: 'Rotation failures' });
  expect(region).toHaveAttribute('tabindex', '0');
  expect(within(region).getByRole('table')).toHaveTextContent('key_unavailable');
});

import { overviewExecutor } from '$lib/ui-fixtures';
import { Chart, type QueryResult } from 'wyrd-ai-ui';
import { fromOverview, readOverview, toOverview, writeOverview } from '$lib/observe-host';
import { load as loadOverview } from '../routes/t/[tenantKey]/observe/overview/+page.server';
import { GET as getOverviewSection } from '../routes/t/[tenantKey]/observe/overview/support/+server';
import OverviewPage from '../routes/t/[tenantKey]/observe/overview/+page@[tenantKey].svelte';
import { tick } from 'svelte';

/**
 * The Overview page for `search`: its load, then the page's own section
 * requests, each answered by the `overview/support` route as this session.
 * Resolves once every requested section has settled, with each section's
 * state by name and every request the page made.
 */
const openOverview = async (search: string) => {
  const data = await loadOverview(asSession(`observe/overview?${search}`));
  const asked: URL[] = [];
  const answers: Promise<Response>[] = [];
  const sections: Record<string, { state: string }> = {};
  vi.stubGlobal('fetch', (href: string, init?: RequestInit) => {
    const url = new URL(href, 'http://ui.test');
    asked.push(url);
    const path = `${url.pathname.slice('/t/acme/'.length)}${url.search}`;
    const answer = Promise.resolve(getOverviewSection(asSession(path, { request: new Request(url, { signal: init?.signal }) }))).then(async (response) => {
      const body = await response.clone().json();
      sections[url.searchParams.get('section') ?? ''] = 'result' in body ? body.result : body;
      return response;
    });
    answers.push(answer);
    return answer;
  });
  const page = render(OverviewPage, { data: { ...(data as object), tenant: { key: 'acme', name: 'Acme' } } } as never);
  await tick();
  await Promise.allSettled(answers);
  await new Promise((resolve) => setTimeout(resolve));
  await tick();
  vi.unstubAllGlobals();
  return { data, page, sections, asked };
};

test('the Overview selection lives in the URL and opens each signal over the same population', () => {
  // The default is the last 24 hours, all Services and environments; defaults stay out of the URL.
  expect(readOverview(new URLSearchParams())).toEqual({ last: '24h' });
  expect(writeOverview({ last: '24h' }).toString()).toBe('');
  const chosen = readOverview(new URLSearchParams('last=1h&service=checkout&environment=staging'));
  expect(chosen).toEqual({ last: '1h', service: 'checkout', environment: 'staging' });
  expect(Object.fromEntries(writeOverview(chosen))).toEqual({ last: '1h', service: 'checkout', environment: 'staging' });
  // An unknown preset falls back; an absolute range needs both bounds.
  expect(readOverview(new URLSearchParams('last=90d&from=2026-10-20T00:00:00Z'))).toEqual({ last: '24h' });
  expect(readOverview(new URLSearchParams(`from=${RANGE.from}&to=${RANGE.to}`))).toEqual({ last: '24h', from: RANGE.from, to: RANGE.to });

  // A signal opens over the resolved range with the selection as its WHERE, plus the link's own clauses; Reset returns to the preset.
  const traces = fromOverview(chosen, RANGE, 'traces', [{ column: 'status_code', value: 2 }]);
  expect(traces).toMatchObject({
    signal: 'traces',
    last: '1h',
    from: RANGE.from,
    to: RANGE.to,
    where: [{ column: 'service_name', value: 'checkout' }, { column: 'deployment_environment', value: 'staging' }, { column: 'status_code', value: 2 }]
  });
  expect(readState(writeState(traces))).toEqual(traces);
  // Back to the Overview from a signal keeps its range and its Service and environment clauses.
  expect(toOverview(traces)).toEqual({ last: '1h', from: RANGE.from, to: RANGE.to, service: 'checkout', environment: 'staging' });
  expect(toOverview(readState(new URLSearchParams('signal=logs&last=6h')))).toEqual({ last: '6h' });
  expect(toOverview(readState(new URLSearchParams('last=5m')))).toEqual({ last: '24h' });
});

test('the Overview trends and freshness follow the approved mock', async () => {
  const open = async (executor: Executor, search: string) => {
    host.executor = executor;
    return (await openOverview(search)).page;
  };
  const page = await open(overviewExecutor(), `from=${encodeURIComponent(RANGE.from)}&to=${encodeURIComponent(RANGE.to)}`);
  // Each trend is a 140px plot with a unit, five value gridlines and time labels, a key naming each series with its latest value, and Open in Query; no SQL footer.
  for (const [title, unit, latest] of [['Requests', 'spans', '9'], ['Error rate', '% of spans', 'Error rate11%'], ['Latency', 'seconds', 'p95110 ms']]) {
    const region = page.getByRole('region', { name: title });
    expect(region.querySelector('svg.plot')?.getAttribute('viewBox')).toBe('0 0 560 140');
    expect(region.querySelector('text.unit')).toHaveTextContent(unit);
    expect(region.querySelectorAll('line.grid')).toHaveLength(5);
    expect(region.querySelector('ul.latest')).toHaveTextContent(latest);
    expect(region.querySelector('footer')).toBeNull();
    await fireEvent.click(within(region).getByRole('button', { name: /Open in Query/ }));
  }
  // Open in Query opens the chart's own SQL and binds, returning here.
  const opened = vi.mocked(goto).mock.calls.at(-1)?.[0] as string;
  const query = new URL(opened, 'http://ui.test').searchParams;
  expect(opened.startsWith('/t/acme/query?')).toBe(true);
  expect(query.get('sql')).toContain('approx_percentile_cont(duration_nano, 0.95)');
  // The first two series are a solid line with circles, then a 6 4 dash with squares.
  const keys = [...page.getByRole('region', { name: 'Latency' }).querySelectorAll('ul.latest li')];
  expect(keys.map((key) => [key.getAttribute('data-series'), key.querySelector('line')?.getAttribute('stroke-dasharray') ?? null, key.querySelector('path')?.getAttribute('d')])).toEqual([
    ['p50', '', expect.stringContaining('a3,3')],
    ['p95', '6 4', expect.stringContaining('h6v6')]
  ]);
  expect(JSON.parse(query.get('params') ?? '[]')).toContain(RANGE.from);
  expect(query.has('back')).toBe(true);
  // An absolute range names both ends.
  expect(page.getByTestId('observe-freshness')).toHaveTextContent('2026-10-20 00:00 to 2026-10-21 00:00 UTC');
  page.unmount();

  // A live preset names its end.
  const live = await open(overviewExecutor(), 'last=24h');
  expect(live.getByTestId('observe-freshness')).toHaveTextContent(/^Last 24 hours to \d\d:\d\d UTC$/);
  live.unmount();
});

test('a trend keys five series by the approved marker and dash, the fifth a cross under a 1 3 dash', () => {
  const environments = ['a', 'b', 'c', 'd', 'e'];
  const rows = environments.map((environment, at) => ['2026-10-20T01:00:00Z', environment, at + 1]);
  const trend = render(Chart, {
    input: { type: 'timeseries', title: 'Requests', sql: 'SELECT 1', x: 'at', y: ['requests'], series: 'environment', range: { from: '2026-10-20T00:00:00Z', to: '2026-10-21T00:00:00Z' } },
    result: { state: 'populated', data: { columns: [{ name: 'at', data_type: 'Utf8' }, { name: 'environment', data_type: 'Utf8' }, { name: 'requests', data_type: 'Int64' }], rows, terminal: { outcome: 'success', row_count: 5, warnings: [] } } },
    trend: true
  } as never);
  const styles = [['', 'a3,3'], ['6 4', 'h6v6'], ['2 3', 'l4,7'], ['9 3 2 3', 'l4,4'], ['1 3', 'l6,6M']];
  // Each legend key and each plotted line and marker carry their series' pair.
  const keys = [...trend.container.querySelectorAll('ul.latest li')];
  expect(keys.map((key) => [key.querySelector('line')?.getAttribute('stroke-dasharray'), key.querySelector('path')?.getAttribute('d')])).toEqual(
    styles.map(([dash, shape]) => [dash, expect.stringContaining(shape)])
  );
  expect([...trend.container.querySelectorAll('svg.plot polyline')].map((line) => line.getAttribute('stroke-dasharray'))).toEqual(styles.map(([dash]) => dash));
  const markers = [...trend.container.querySelectorAll('svg.plot path.marker')];
  expect(markers.map((each) => each.getAttribute('d'))).toEqual(styles.map(([, shape]) => expect.stringContaining(shape)));
  // The cross is stroked, in the plot and in the key, so its two strokes show.
  expect(markers[4].getAttribute('stroke')).toBe(markers[4].getAttribute('fill'));
  expect(keys[4].querySelector('path')?.getAttribute('stroke-width')).toBe('1.6');
  trend.unmount();
});

test('the Overview spells counts compactly, durations in ms or s, ages to the minute and week-long dates by day', async () => {
  vi.useFakeTimers({ now: Date.parse('2026-10-20T01:05:00Z'), toFake: ['Date'] });
  const base = overviewExecutor();
  // The fixture's figures, scaled: 12,400 requests and error logs.
  const scaled = (value: QueryResult): QueryResult => {
    const at = (name: string) => value.columns.findIndex((column) => column.name === name);
    const [requests, logs, p95] = [at('requests'), at('error_logs'), at('p95')];
    return { ...value, rows: value.rows.map((row) => row.map((cell, index) => ([requests, logs].includes(index) && cell !== null ? 12_400 : index === p95 && cell !== null ? 1_230 : cell))) };
  };
  host.executor = { run: async (batch, signal) => (await base.run(batch, signal)).map((each) => (each.ok && 'columns' in (each.value as object) ? { ...each, value: scaled(each.value as QueryResult) } : each)) as never };
  const week = { from: '2026-10-13T01:00:00Z', to: '2026-10-20T01:00:00Z' };
  const { page } = await openOverview(`from=${encodeURIComponent(week.from)}&to=${encodeURIComponent(week.to)}`);
  expect(page.getByTestId('stat-requests')).toHaveTextContent(/^12\.4k/);
  expect(page.getByTestId('stat-logs')).toHaveTextContent(/^12\.4k/);
  expect(page.getByTestId('stat-p95')).toHaveTextContent(/^1\.2 s/);
  expect(page.container.querySelector('tr[data-service="checkout"]')).toHaveTextContent('110 ms');
  expect(page.getByTestId('observe-failures')).toHaveTextContent('5 min ago · 100 ms');
  const labels = [...page.getByRole('region', { name: 'Requests' }).querySelectorAll('text.axis:not(.unit)')].map((label) => label.textContent);
  expect(labels).toContain('13 Oct');
  expect(labels).toContain('20 Oct');
  page.unmount();
  vi.useRealTimers();
});

test('each Overview section reads on its own, and missing or refused telemetry is never a zero', async () => {
  const open = async (executor: Executor, search = `from=${encodeURIComponent(RANGE.from)}&to=${encodeURIComponent(RANGE.to)}`) => {
    host.executor = executor;
    return openOverview(search);
  };
  const denied = { code: 'WYRD_VALA_403_QUERY_FORBIDDEN', title: 'Query forbidden', status: 403 };
  const down = { code: 'WYRD_SERVER_503_SERVICE_UNAVAILABLE', title: 'Unavailable', status: 503 };

  // The page load reads nothing; the page asks for its ten sections, each one plain Bifrost read in its own request, never a read per row.
  const batches: (readonly WireRequest[])[] = [];
  const counted = overviewExecutor();
  host.executor = { run: (batch, signal) => (batches.push(batch), counted.run(batch, signal)) };
  await loadOverview(asSession(`observe/overview?from=${encodeURIComponent(RANGE.from)}&to=${encodeURIComponent(RANGE.to)}`));
  expect(batches).toEqual([]);
  const ten = await open({ run: (batch, signal) => (batches.push(batch), counted.run(batch, signal)) });
  ten.page.unmount();
  expect(batches.map((batch) => batch.length)).toEqual(Array(10).fill(1));
  expect(ten.asked.map((url) => url.searchParams.get('section')).sort()).toEqual([...OVERVIEW_SECTIONS].sort());
  expect(new Set(ten.asked.map((url) => url.pathname))).toEqual(new Set(['/t/acme/observe/overview/support']));
  // Every read is a bounded Bifrost read over the resolved range, so Bifrost prunes to its partitions.
  expect(batches.flat().every((request) => request.op === 'bifrost.query' && request.sql.includes('::timestamptz') && request.params?.includes(RANGE.from))).toBe(true);

  // A held chart read holds only its own chart: the tiles, Services and failures render beside it.
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  const slow: Executor = {
    run: async (batch, signal) => {
      if (batch.some((request) => request.op === 'bifrost.query' && request.sql.startsWith('SELECT date_bin'))) await held;
      return overviewExecutor().run(batch, signal);
    }
  };
  host.executor = slow;
  const holding = openOverview(`from=${encodeURIComponent(RANGE.from)}&to=${encodeURIComponent(RANGE.to)}`);
  await vi.waitFor(() => expect(document.querySelector('[data-testid="stat-requests"]')).not.toBeNull());
  const waiting = within(document.body);
  await vi.waitFor(() => expect(waiting.getByTestId('stat-requests')).toHaveTextContent(/^9/));
  expect(waiting.getByTestId('stat-services')).toHaveTextContent(/^2/);
  expect(document.querySelector('tr[data-service="checkout"]')).toHaveTextContent('9');
  expect(waiting.getByTestId('observe-failures')).toHaveTextContent('failed POST /checkout');
  expect(waiting.getByRole('region', { name: 'Requests' })).toHaveTextContent('Running query');
  release();
  const released = (await holding).page;
  await vi.waitFor(() => expect(released.getByRole('region', { name: 'Requests' }).querySelector('svg.plot')).not.toBeNull());
  released.unmount();

  // Logs refused leave every trace section working, and the error-log tile says why.
  const partial = await open(overviewExecutor({ logs: denied }));
  const overview = partial.sections;
  expect([overview.totals.state, overview.services.state, overview.serviceCount.state, overview.failures.state, overview.logTotals.state]).toEqual(['populated', 'populated', 'populated', 'populated', 'denied']);
  const page = partial.page;
  expect(page.getByTestId('stat-requests')).toHaveTextContent('9');
  expect(page.getByTestId('stat-logs')).toHaveTextContent(/not readable/i);
  expect(page.getByTestId('stat-logs')).toHaveTextContent('WYRD_VALA_403_QUERY_FORBIDDEN');
  expect(page.getByRole('region', { name: 'Requests' })).toBeInTheDocument();
  expect(page.container.querySelector('tr[data-service="checkout"]')).toHaveTextContent('9');
  expect(page.container.querySelector('tr[data-service="checkout"]')).toHaveTextContent('11.1%');
  expect(page.getByTestId('stat-services')).toHaveTextContent('2');
  expect(page.getByTestId('observe-failures')).toHaveTextContent('failed POST /checkout');
  page.unmount();

  // Log records with no errors read 0 error logs, never "No logs".
  const calm: Executor = {
    run: async (batch, signal) =>
      (await overviewExecutor().run(batch, signal)).map((each, at) => {
        const request = batch[at];
        return request.op === 'bifrost.query' && request.sql.includes('bifrost.logs.records') && each.ok ? { ...each, value: { ...(each.value as QueryResult), rows: [[0, 2]] } } : each;
      }) as never
  };
  const quiet = (await open(calm)).page;
  expect(quiet.getByTestId('stat-logs')).toHaveTextContent(/^0Error logs/);
  quiet.unmount();

  // Unreadable traces are refused in each trace section, never zeros, while the readable logs still count.
  const none = (await open(overviewExecutor({ traces: denied }))).page;
  for (const tile of ['requests', 'errors', 'p95', 'services']) {
    expect(none.getByTestId(`stat-${tile}`)).toHaveTextContent(/not readable/i);
    expect(none.getByTestId(`stat-${tile}`)).toHaveTextContent('WYRD_VALA_403_QUERY_FORBIDDEN');
  }
  expect(none.getByTestId('stat-logs')).toHaveTextContent(/^1Error logs/);
  expect(none.getByRole('region', { name: 'Services table' })).toHaveTextContent(/not readable.*WYRD_VALA_403_QUERY_FORBIDDEN/i);
  expect(none.getByTestId('observe-failures')).toHaveTextContent(/not readable.*WYRD_VALA_403_QUERY_FORBIDDEN/i);
  expect(none.getByRole('region', { name: 'Requests' })).toHaveTextContent('WYRD_VALA_403_QUERY_FORBIDDEN');
  none.unmount();
  // No traces sent is the empty state: no Service, a counted zero, and no root figures.
  const empty = (await open(overviewExecutor({}, true))).page;
  expect(empty.getByTestId('observe-empty')).toBeInTheDocument();
  expect(empty.getByTestId('stat-requests')).toHaveTextContent(/^—/);
  expect(empty.getByTestId('stat-services')).toHaveTextContent(/^0/);
  empty.unmount();
  // A selection that matches nothing says so and offers to clear it.
  const unmatched = (await open(overviewExecutor({}, true), 'last=1h&service=checkout')).page;
  expect(unmatched.getByTestId('observe-no-match')).toHaveTextContent('checkout');
  unmatched.unmount();

  // A store that does not answer is unavailable in each section, with its stable code, never a zero.
  const unavailable = (await open(overviewExecutor({ traces: down, logs: down }), 'last=1h&service=checkout&environment=production')).page;
  for (const tile of ['requests', 'logs', 'services']) expect(unavailable.getByTestId(`stat-${tile}`)).toHaveTextContent(/^Unavailable.*WYRD_SERVER_503_SERVICE_UNAVAILABLE/);
  expect(unavailable.getByTestId('observe-failures')).toHaveTextContent('WYRD_SERVER_503_SERVICE_UNAVAILABLE');
  expect(unavailable.getByLabelText('Service')).toHaveValue('checkout');
  unavailable.unmount();

  // A malformed range is refused with its stable problem and reads nothing.
  const reads: WireRequest[] = [];
  host.executor = { run: (batch) => (reads.push(...batch), Promise.resolve([]) as never) };
  expect(await loadOverview(asSession('observe/overview?from=2026-10-20T00:00:00Z&to=yesterday'))).toMatchObject({ problem: { code: 'WYRD_SPEC_400_VALIDATION' } });
  expect(reads).toEqual([]);
});

import { overviewDashboard } from '$lib/observe-host';
import { OVERVIEW_SECTIONS, overviewQueries } from 'wyrd-ai-ui/loaders';
import { actions as overviewActions } from '../routes/t/[tenantKey]/observe/overview/+page.server';

test('Save as dashboard creates one editable copy of the Overview trends and reads no telemetry', async () => {
  const range = { from: '2026-10-20T00:00:00Z', to: '2026-10-21T00:00:00Z' };
  const state = { last: '24h', ...range, service: 'checkout', environment: 'production' };
  const copy = overviewDashboard(state, range);
  const { charts } = overviewQueries({ service: 'checkout', environment: 'production' }, range, '1 hour');
  expect(copy.title).toBe('Observe Overview · checkout · production');
  if (copy.definition.kind !== 'dashboard') throw new Error('not a dashboard');
  const spec = copy.definition.spec;
  expect(spec.default_range).toEqual(range);
  expect(spec.variables).toEqual([
    { name: 'service', value_type: 'string', default: 'checkout' },
    { name: 'environment', value_type: 'string', default: 'production' }
  ]);
  // Each panel is the trend's own SQL: the range and bucket the dashboard resolves, then the selection as variables, one binding per placeholder.
  expect(spec.panels.map((panel) => [panel.id, panel.title, panel.layout])).toEqual([
    ['requests', 'Requests', { x: 0, y: 0, w: 4, h: 6 }],
    ['errorrate', 'Error rate', { x: 4, y: 0, w: 4, h: 6 }],
    ['latency', 'Latency', { x: 8, y: 0, w: 4, h: 6 }]
  ]);
  for (const [panel, chart] of spec.panels.map((panel, at) => [panel, [charts.requests, charts.errorRate, charts.latency][at]] as const)) {
    if (!('inline' in panel.chart) || !('inline' in panel.chart.inline.query)) throw new Error('not inline');
    const query = panel.chart.inline.query.inline;
    expect(query.sql).toBe(chart.sql);
    expect(query.parameters?.map((each) => ('name' in each ? each.name : each.binding))).toEqual(['range_start', 'range_end', 'bucket', 'service', 'environment']);
    expect(Math.max(...[...query.sql.matchAll(/\$(\d+)/g)].map((match) => Number(match[1])))).toBe(query.parameters?.length);
  }
  // A preset Overview with no selection saves its preset and no variables.
  const plain = overviewDashboard({ last: '7d' }, range);
  expect(plain.title).toBe('Observe Overview');
  expect(plain.definition.kind === 'dashboard' && [plain.definition.spec.default_range, plain.definition.spec.variables]).toEqual([{ last: '7d' }, []]);

  // The action posts the copy once through the shared analytics API, opens it for editing and reads no Bifrost.
  const posted: [string, string, unknown][] = [];
  const session = {
    client: () => {
      throw new Error('Save as dashboard reads no telemetry');
    },
    api: async (method: string, path: string, body?: unknown) => (posted.push([method, path, body]), Response.json({ summary: { id: 'asset-1' } }, { status: 201 }))
  };
  const url = new URL(`http://ui.test/t/acme/observe/overview?/save&${new URLSearchParams(state)}`);
  const event = { locals: { browserSession: session }, url, request: new Request(url, { method: 'POST', body: new FormData() }), setHeaders: () => {} };
  await expect(overviewActions.save(event as never)).rejects.toMatchObject({ status: 303, location: '/t/acme/observe/dashboards/asset-1?edit=1' });
  expect(posted).toEqual([['POST', '/analytics/assets', copy]]);
  // A malformed range is refused before anything is saved.
  posted.length = 0;
  const bad = new URL('http://ui.test/t/acme/observe/overview?/save&from=2026-10-20T00:00:00Z&to=yesterday');
  expect(await overviewActions.save({ ...event, url: bad, request: new Request(bad, { method: 'POST', body: new FormData() }) } as never)).toMatchObject({ status: 400, data: { problem: { code: 'WYRD_SPEC_400_VALIDATION' } } });
  expect(posted).toEqual([]);
});

import { EXAMPLES, chartDefinition, queryDefinition, rangeBinds, readQuery, reopened, workbenchReads, writeQuery } from '$lib/query-host';
import { computeRanking, insights, layout, statistics } from '$lib/query-profile';
import { actions as queryActions, load as loadQuery } from '../routes/t/[tenantKey]/query/+page.server';
import QueryPage from '../routes/t/[tenantKey]/query/+page.svelte';
import type { QueryExecutionProfile } from 'wyrd-ai-ui';

const REQUEST = '0194c5a2-7e1f-7c3a-9b2d-4f6e8a1b2c3d';
const metric = (name: string, value: number, unit = 'rows', basis = 'actual') => ({ name, value, unit, basis }) as const;
/** A distributed aggregate: a scan pruned by statistics feeds a filter in stage 1, shuffled to the leader's aggregate and projection. */
const PROFILE = {
  version: 1,
  request_id: REQUEST,
  query_class: 'distributed',
  outcome: 'success',
  wall_time_ns: 20_000,
  phases: [{ phase: 'physical_planning', elapsed_ns: 1_500 }],
  stages: [{ id: 1, tasks: 2 }],
  nodes: [
    { id: 0, operator: 'ProjectionExec', expressions: ['service_name@0 as service_name'], metrics: [metric('elapsed_compute', 1_000, 'nanoseconds'), metric('output_rows', 2)] },
    { id: 1, parent: 0, operator: 'AggregateExec', expressions: ['service_name@0', 'count(..)'], metrics: [metric('elapsed_compute', 3_000, 'nanoseconds'), metric('output_rows', 2)] },
    { id: 2, parent: 1, stage: 1, operator: 'NetworkShuffleExec', expressions: [], metrics: [] },
    { id: 3, parent: 2, stage: 1, operator: 'FilterExec', expressions: ['status_code@1 = ?'], metrics: [metric('elapsed_compute', 6_000, 'nanoseconds'), metric('output_rows', 10)] },
    {
      id: 4,
      parent: 3,
      stage: 1,
      operator: 'DataSourceExec',
      expressions: [],
      metrics: [metric('bytes_scanned', 4_096, 'bytes'), metric('output_rows', 1_000), metric('row_groups_pruned_statistics_matched', 1, 'count'), metric('row_groups_pruned_statistics_pruned', 3, 'count'), metric('estimated_rows', 5, 'rows', 'estimated')]
    }
  ],
  edges: [
    { from: 1, to: 0, rows: 2 },
    { from: 2, to: 1, rows: 10 },
    { from: 3, to: 2, rows: 10 },
    { from: 4, to: 3, rows: 1_000 }
  ],
  coverage: { metrics: 'complete', gaps: [], truncated_nodes: 0 },
  source_permissions: []
} as unknown as QueryExecutionProfile;
const RESULT = {
  columns: [
    { name: 'service_name', data_type: 'Utf8', nullable: true },
    { name: 'spans', data_type: 'Int64', nullable: false },
    { name: 'p95_ms', data_type: 'Float64', nullable: true }
  ],
  rows: [
    ['checkout-api', '48210', 412.6],
    [null, '488', null]
  ],
  terminal: { outcome: 'success', query_class: 'interactive', row_count: 2, warnings: [], source_completion: [{ source: 'iceberg', outcome: 'complete' }], profile: PROFILE }
};
const SPANS = {
  entry: { name: 'spans' },
  table_version: '3',
  user_fields: [{ name: 'service_name', data_type: 'Utf8', nullable: true }, { name: 'trace_id', data_type: { FixedSizeBinary: { len: 16 } }, nullable: false }],
  correlation_fields: [{ name: 'subject_card_uid', data_type: 'Utf8', nullable: true }, { name: 'run_id', data_type: 'Utf8', nullable: true }],
  envelope_fields: ['workload_card_uid', 'subject_card_uid', 'run_id', 'sub_principal_id', 'act_principal_id', 'wyrd_request_id'].map((name) => ({ name, data_type: 'Utf8', nullable: true })).concat(
    { name: 'wyrd_ingested_at', data_type: { Timestamp: { unit: 'Microsecond', tz: '+00:00' } }, nullable: false } as never,
    { name: 'wyrd_row_id', data_type: { FixedSizeBinary: { len: 16 } }, nullable: false } as never
  )
};
/** The workbench's server: two tables, `spans` described, the query answered with RESULT, and `history` for a reopened profile. */
const workbench = (history: WireResult = { ok: true, value: { profile: PROFILE, recorded_at: '2026-11-25T10:00:00Z' } } as never) =>
  recording((request): WireResult => {
    if (request.op === 'bifrost.list_tables') return { ok: true, value: { tables: [{ namespace: 'bifrost.traces', name: 'spans', status: 'active' }, { namespace: 'bifrost.logs', name: 'records', status: 'active' }] } } as never;
    if (request.op === 'bifrost.describe_table') return { ok: true, value: SPANS } as never;
    if (request.op === 'bifrost.query_profile') return history;
    if (request.op === 'bifrost.query') return { ok: true, value: RESULT } as never;
    throw new Error(`unexpected ${request.op}`);
  });
const queryEvent = (search: string) => {
  const url = new URL(`http://ui.test/t/acme/query${search}`);
  return { locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url) } as never;
};
const runEvent = (form: Record<string, string>) => {
  const body = new FormData();
  for (const [key, value] of Object.entries(form)) body.set(key, value);
  const url = new URL('http://ui.test/t/acme/query?/run');
  return { locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url, { method: 'POST', body }) } as never;
};

test('Query state round-trips through the URL, and an example binds its range', () => {
  const now = Date.parse('2026-11-24T14:00:00Z');
  const opened = readQuery(new URL('http://ui.test/t/acme/query'), now);
  expect(opened.example?.id).toBe('by-service');
  expect(opened.params).toEqual(['2026-11-24T08:00:00.000Z', '2026-11-24T14:00:00.000Z']);
  expect(writeQuery(opened).toString()).toBe('');
  // $3 binds the range's bucket; a handed-off query keeps its exact binds, back link and view.
  expect(rangeBinds(EXAMPLES[1].sql, [], { last: '6h' }, now)[2]).toBe('5 minutes');
  const handed = readQuery(new URL(`http://ui.test/t/acme/query?sql=SELECT+%241&params=${encodeURIComponent('[42]')}&back=%2Ft%2Facme%2Fobserve&view=profile&request=${REQUEST}&limit=100`), now);
  expect(handed).toMatchObject({ sql: 'SELECT $1', params: [42], ranged: false, back: '/t/acme/observe', view: 'profile', request: REQUEST, limit: 100 });
  expect(readQuery(new URL(`http://ui.test/t/acme/query?${writeQuery(handed)}`), now)).toEqual(handed);
  // Handed-off range binds are the range the picker shows.
  expect(readQuery(new URL(`http://ui.test/t/acme/query?sql=SELECT+%241%2C%242&params=${encodeURIComponent('["2026-10-19T00:00:00.000Z","2026-10-19T12:00:00.000Z"]')}`), now).range).toEqual({ from: '2026-10-19T00:00:00.000Z', to: '2026-10-19T12:00:00.000Z' });
  // A foreign back link, an unknown limit, view or request id fall back to the defaults.
  expect(readQuery(new URL('http://ui.test/t/acme/query?back=https%3A%2F%2Fevil.test&limit=7&view=x&request=nope'), now)).toMatchObject({ back: undefined, limit: 1000, view: 'table', request: undefined });
});

test('Query save: the work becomes a shared saved query or chart and reopens with the same binds and chart', () => {
  // Range-following binds keep their roles; every other bind is a typed variable whose default is its value.
  const ranged = queryDefinition('SELECT $1, $2, $3, $4', ['2026-10-19T00:00:00.000Z', '2026-10-19T12:00:00.000Z', '5 minutes', 7], true);
  expect(ranged).toEqual({
    sql: 'SELECT $1, $2, $3, $4',
    parameters: [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }, { binding: 'variable', name: 'p4', value_type: 'integer', default: 7 }]
  });
  const exact = queryDefinition('SELECT $1, $2, $3', ['42', 1.5, true], false);
  expect(exact.parameters).toEqual([
    { binding: 'variable', name: 'p1', value_type: 'string', default: '42' },
    { binding: 'variable', name: 'p2', value_type: 'float', default: 1.5 },
    { binding: 'variable', name: 'p3', value_type: 'boolean', default: true }
  ]);
  // A chart carries only its type's fields and its query inline.
  const chart = chartDefinition({ type: 'stat', y: ['n'], unit: 'ms', title: 'Latency' }, exact);
  expect(chart).toEqual({ visualization: { type: 'stat', y: 'n' }, unit: 'ms', query: { inline: exact } });
  expect(chartDefinition({ type: 'bar', x: 'service_name', y: ['spans'], series: 'ignored', unit: '', title: 'By service' }, exact).visualization).toEqual({ type: 'bar', x: 'service_name', y: ['spans'] });

  // Reopening gives back the SQL, the binds and the chart; range roles wait for the page's range.
  const asset = (kind: 'query' | 'chart', spec: unknown) => ({ summary: { id: REQUEST }, revision: 3, title: 'Latency', definition: { kind, spec } }) as never;
  expect(reopened(asset('chart', chart), exact)).toEqual({
    id: REQUEST,
    kind: 'chart',
    revision: 3,
    title: 'Latency',
    sql: 'SELECT $1, $2, $3',
    params: ['42', 1.5, true],
    ranged: false,
    chart: { type: 'stat', y: ['n'], unit: 'ms', title: 'Latency' }
  });
  expect(reopened(asset('query', ranged), ranged)).toMatchObject({ kind: 'query', ranged: true, params: [null, null, null, 7] });
  // The reopened asset is part of the URL state.
  const opened = readQuery(new URL(`http://ui.test/t/acme/query?asset=${REQUEST}`));
  expect(opened.asset).toBe(REQUEST);
  expect(writeQuery(opened).get('asset')).toBe(REQUEST);
  expect(readQuery(new URL('http://ui.test/t/acme/query?asset=nope')).asset).toBeUndefined();

  // Range-following authored SQL keeps following through the address: its roles resolve from the range again and save as roles.
  const now = Date.parse('2026-11-24T14:00:00Z');
  const following = { ...opened, sql: 'SELECT $1, $2, $3, $4 FROM bifrost.traces.spans', example: undefined, params: ['2026-11-24T08:00:00.000Z', '2026-11-24T14:00:00.000Z', '5 minutes', 7], ranged: true };
  const reloaded = readQuery(new URL(`http://ui.test/t/acme/query?${writeQuery(following)}`), now);
  expect(reloaded).toMatchObject({ sql: following.sql, ranged: true, params: following.params, range: { last: '6h' } });
  expect(queryDefinition(reloaded.sql, reloaded.params, reloaded.ranged).parameters?.map((each) => each.binding)).toEqual(['range_start', 'range_end', 'bucket', 'variable']);
  // A different range resolves the roles to it and keeps the variable.
  expect(readQuery(new URL(`http://ui.test/t/acme/query?${writeQuery({ ...following, range: { last: '1h' } })}`), now).params).toEqual(['2026-11-24T13:00:00.000Z', '2026-11-24T14:00:00.000Z', '1 minute', 7]);
  // Binds edited by hand stop following and stay exact values.
  const manual = readQuery(new URL(`http://ui.test/t/acme/query?${writeQuery({ ...following, ranged: false })}`), now);
  expect(manual).toMatchObject({ ranged: false, params: following.params });
});

test('Query saved assets: reopening reads the asset beside the table list and profile, describes the restored SQL, and a save writes once', async () => {
  const OTHER = '01a216c7-0000-7000-8000-000000000002';
  const sql = 'SELECT count(*) FROM bifrost.traces.spans WHERE t >= $1 AND t < $2 AND b = $3';
  const query = { sql, parameters: [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }] };
  const asset = (kind: 'query' | 'chart', spec: unknown) => ({ summary: { id: REQUEST }, revision: 2, title: 'Spans', definition: { kind, spec } });
  const api = vi.fn<(method: string, path: string, body?: unknown) => Promise<Response>>();
  const event = (search: string, form?: Record<string, string>) => {
    const url = new URL(`http://ui.test/t/acme/query${search}`);
    const body = form && new FormData();
    for (const [key, value] of Object.entries(form ?? {})) body!.set(key, value);
    return { locals: { browserSession: { client: () => ({}), api } }, url, request: new Request(url, body ? { method: 'POST', body } : undefined) } as never;
  };

  // While the asset is unanswered, the table list and the profile have already started; the describe has not.
  let answer!: (response: Response) => void;
  api.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
  const opened = workbench();
  host.executor = opened.executor;
  const loading = loadQuery(event(`?asset=${REQUEST}&request=${REQUEST}`));
  await vi.waitFor(() => expect(opened.calls.map((call) => call.op)).toEqual(['bifrost.list_tables', 'bifrost.query_profile']));
  expect(api.mock.calls).toEqual([['GET', `/analytics/assets/${REQUEST}/query`, undefined, expect.any(AbortSignal)]]);
  answer(Response.json({ asset: asset('query', query), query }));
  const data = (await loading) as { state: { sql: string; ranged: boolean }; described?: { key: string } };
  // Then exactly one describe of the restored SQL's table; no SQL runs.
  expect(opened.calls).toEqual([{ op: 'bifrost.list_tables', limit: 101 }, { op: 'bifrost.query_profile', request_id: REQUEST }, { op: 'bifrost.describe_table', namespace: 'bifrost.traces', name: 'spans' }]);
  expect([data.state.sql, data.state.ranged, data.described?.key]).toEqual([sql, true, 'bifrost.traces.spans']);

  // A chart pinning a saved query revision is one read: the server resolves the pinned query; no revision follow-up and no SQL runs.
  api.mockReset();
  api.mockResolvedValueOnce(Response.json({ asset: asset('chart', { visualization: { type: 'table' }, query: { saved: { id: OTHER, revision: 4 } } }), query }));
  const pinned = workbench();
  host.executor = pinned.executor;
  const chartData = (await loadQuery(event(`?asset=${REQUEST}`))) as { state: { sql: string }; saved: { kind: string; revision: number } };
  expect(api.mock.calls.map(([method, path]) => `${method} ${path}`)).toEqual([`GET /analytics/assets/${REQUEST}/query`]);
  expect([chartData.state.sql, chartData.saved.kind, chartData.saved.revision]).toEqual([sql, 'chart', 2]);
  expect(pinned.calls.map((call) => call.op)).toEqual(['bifrost.list_tables', 'bifrost.describe_table']);

  // A refused reopen keeps the page's own SQL and still describes it once.
  api.mockReset();
  api.mockResolvedValueOnce(Response.json({ type: 'about:blank', title: 'Not found', status: 404, code: 'not_found' }, { status: 404 }));
  const refused = workbench();
  host.executor = refused.executor;
  const missing = (await loadQuery(event(`?asset=${REQUEST}`))) as { saved: { problem: { status: number } } };
  expect(missing.saved.problem.status).toBe(404);
  expect(refused.calls.map((call) => call.op)).toEqual(['bifrost.list_tables', 'bifrost.describe_table']);

  // Save is one POST for new work and one PUT on the reopened revision; neither runs SQL.
  const saving = workbench();
  host.executor = saving.executor;
  const form = { sql, params: '["2026-11-24T08:00:00.000Z","2026-11-24T14:00:00.000Z","5 minutes"]', limit: '1000', ranged: 'true', title: 'Spans', kind: 'query' };
  api.mockReset();
  api.mockImplementation(() => Promise.resolve(Response.json(asset('query', query))));
  expect(await queryActions.save(event('?/save', form))).toEqual({ saved: { id: REQUEST, kind: 'query', revision: 2, title: 'Spans' } });
  await queryActions.save(event('?/save', { ...form, asset: REQUEST, asset_kind: 'query', base_revision: '2' }));
  expect(api.mock.calls.map(([method, path, body]) => [method, path, body])).toEqual([
    ['POST', '/analytics/assets', { title: 'Spans', definition: { kind: 'query', spec: query } }],
    ['PUT', `/analytics/assets/${REQUEST}`, { base_revision: 2, title: 'Spans', definition: { kind: 'query', spec: query } }]
  ]);
  expect(saving.calls).toHaveLength(0);
});

test('Query reads: the page never runs SQL, a run sends one profiled bounded query, and views read nothing', async () => {
  // Opening the page lists tables and describes only the queried table, in one batch.
  const opened = workbench();
  host.executor = opened.executor;
  const data = await loadQuery(queryEvent(''));
  expect(opened.calls).toEqual([{ op: 'bifrost.list_tables', limit: 101 }, { op: 'bifrost.describe_table', namespace: 'bifrost.traces', name: 'spans' }]);
  expect(workbenchReads(readQuery(new URL('http://ui.test/t/acme/query?sql=SELECT+1')))).toEqual([{ op: 'bifrost.list_tables', limit: 101 }]);
  // A URL naming a profile reopens it from history in the same batch; still no SQL runs.
  const reopened = workbench();
  host.executor = reopened.executor;
  await loadQuery(queryEvent(`?view=profile&request=${REQUEST}`));
  expect(reopened.calls.map((call) => call.op)).toEqual(['bifrost.list_tables', 'bifrost.describe_table', 'bifrost.query_profile']);
  expect(reopened.calls.some((call) => call.op === 'bifrost.query')).toBe(false);

  // Run sends exactly one query: the SQL and binds, bounded by Limit, profiled, under the server deadline.
  const ran = workbench();
  host.executor = ran.executor;
  const form = await queryActions.run(runEvent({ sql: 'SELECT 1', params: '["a",2]', limit: '100' }));
  expect(ran.calls).toEqual([{ op: 'bifrost.query', sql: 'SELECT 1', params: ['a', 2], row_limit: 100, max_rows: 100, profile: true }]);
  // A malformed run is refused before any read.
  const refused = workbench();
  host.executor = refused.executor;
  expect(await queryActions.run(runEvent({ sql: 'SELECT 1', params: '{}', limit: '100' }))).toMatchObject({ status: 400 });
  expect(await queryActions.run(runEvent({ sql: 'SELECT 1', params: '[]', limit: '5' }))).toMatchObject({ status: 400 });
  expect(refused.calls).toHaveLength(0);

  // The rendered workbench: Results are the run's rows; Chart, Details and Profile read nothing more.
  const page = render(QueryPage, { data: { ...data, tenant: { key: 'acme', name: 'Acme' } }, form } as never);
  const before = ran.calls.length + opened.calls.length;
  const grid = page.getByRole('region', { name: 'Query rows' });
  expect(within(grid).getAllByRole('columnheader').map((heading) => heading.textContent?.trim())).toEqual(['Row', 'service_nameUtf8↕', 'spansInt64↕', 'p95_msFloat64↕']);
  expect(within(grid).getAllByRole('row')[1]).toHaveTextContent(/^1checkout-api48,210412\.6$/);
  expect(within(grid).getAllByRole('row')[2]).toHaveTextContent(/^2NULL488NULL$/);
  expect(page.container).toHaveTextContent('2 rows · 3 columns');
  expect(page.container).toHaveTextContent('in returned order');
  expect(page.getByRole('status')).toHaveTextContent('✓ success · 2 rows · interactive · max_rows 100');
  expect(page.getByRole('link', { name: '↧ CSV' }).getAttribute('href')).toContain(encodeURIComponent('service_name,spans,p95_ms\r\ncheckout-api,48210,412.6\r\n,488,'));
  // The schema lists both namespaces; the queried table is open with its fields apart from the envelope.
  const tree = page.getByRole('tree', { name: 'bifrost tables' });
  expect(within(tree).getByRole('treeitem', { name: /spans/ })).toHaveAttribute('aria-selected', 'true');
  expect(tree).toHaveTextContent('Fields · 2');
  expect(tree).toHaveTextContent('Wyrd envelope · 8');
  // The UI groups the envelope from the server's answer: an envelope column is never listed among the fields.
  expect(tree).toHaveTextContent(/Wyrd envelope · 8.*wyrd_ingested_atTimestamp.*wyrd_row_idBinary\(16\)/);
  expect(within(tree).getByTitle('trace_id · FixedSizeBinary{"len":16}')).toHaveTextContent('trace_idBinary(16)');
  await fireEvent.click(page.getByRole('link', { name: 'Details' }));
  expect(page.getByRole('region', { name: 'Request' })).toHaveTextContent('max_rows100');
  await fireEvent.click(page.getByRole('link', { name: 'Chart' }));
  expect(page.getByRole('form', { name: 'Chart settings' })).toBeInTheDocument();
  await fireEvent.click(page.getByRole('link', { name: 'Profile' }));
  expect(page.getByRole('region', { name: 'Profile summary' })).toHaveTextContent(REQUEST);
  // Selecting an operator shows that executed node's measured detail and redacted expressions.
  await fireEvent.click(page.getByRole('button', { name: 'FilterExec #3, stage 1' }));
  const selected = page.getByRole('region', { name: 'Selected operator' });
  expect(selected).toHaveTextContent('FilterExec #3');
  expect(selected).toHaveTextContent('status_code@1 = ?');
  expect(selected).toHaveTextContent('#4 1,000 rows');
  expect(page.getByRole('region', { name: 'Expensive operators' })).toHaveTextContent(/FilterExec #3\s*6 µs · 60%/);
  expect(ran.calls.length + opened.calls.length).toBe(before);
  page.unmount();
});

test('Query tables: the schema browser reads one bounded page per opening, search or next page', async () => {
  // A search or next page is one listing read: the submitted prefix and the last name shown, one more than a page.
  const paged = workbench();
  host.executor = paged.executor;
  const tablesEvent = (form: Record<string, string>) => {
    const body = new FormData();
    for (const [key, value] of Object.entries(form)) body.set(key, value);
    const url = new URL('http://ui.test/t/acme/query?/tables');
    return { locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url, { method: 'POST', body }) } as never;
  };
  expect(await queryActions.tables(tablesEvent({ prefix: 'bifrost.traces.', after: '' }))).toMatchObject({ tables: { tables: [{ name: 'spans' }, { name: 'records' }] } });
  await queryActions.tables(tablesEvent({ prefix: 'bifrost.traces.', after: 'bifrost.traces.spans' }));
  expect(paged.calls).toEqual([
    { op: 'bifrost.list_tables', prefix: 'bifrost.traces.', limit: 101 },
    { op: 'bifrost.list_tables', prefix: 'bifrost.traces.', after: 'bifrost.traces.spans', limit: 101 }
  ]);

  // A full page shows its first hundred tables and offers the next; a short page offers nothing more.
  const many = Array.from({ length: 101 }, (_, at) => ({ namespace: 'bifrost.custom', name: `t${String(at).padStart(3, '0')}`, status: 'active' }));
  const state = readQuery(new URL('http://ui.test/t/acme/query?sql=SELECT+1'));
  const full = render(QueryPage, { data: { state, tables: { ok: true, value: { tables: many } }, tenant: { key: 'acme', name: 'Acme' } }, form: null } as never);
  const tree = full.getByRole('tree', { name: 'bifrost tables' });
  await fireEvent.click(within(tree).getByRole('treeitem', { name: /custom/ }));
  expect(within(tree).getAllByRole('treeitem', { name: /^t\d{3}$/ })).toHaveLength(100);
  expect(within(tree).queryByRole('treeitem', { name: /t100/ })).toBeNull();
  expect(within(tree).getByRole('button', { name: 'More tables' })).toBeInTheDocument();
  full.unmount();
  const short = render(QueryPage, { data: { state, tables: { ok: true, value: { tables: many.slice(0, 3) } }, tenant: { key: 'acme', name: 'Acme' } }, form: null } as never);
  expect(short.queryByRole('button', { name: 'More tables' })).toBeNull();
  short.unmount();
});

test('Query authoring: SQL and typed binds follow the URL without a read, and chart settings outlive a view switch', async () => {
  const { replaceState } = await import('$app/navigation');
  const authored = workbench();
  host.executor = authored.executor;
  const state = readQuery(new URL('http://ui.test/t/acme/query?sql=SELECT+1'));
  const page = render(QueryPage, { data: { state, tables: { ok: true, value: { tables: [] } }, tenant: { key: 'acme', name: 'Acme' } }, form: { ok: true, result: RESULT, run: { sql: 'SELECT 1', params: [], limit: 1000 } } } as never);
  const shown = () => readQuery(new URL(`http://ui.test/t/acme/query${vi.mocked(replaceState).mock.lastCall?.[0]}`));
  const sql = 'SELECT $1, $2, $3, $4';
  await fireEvent.input(page.getByRole('textbox', { name: 'SQL' }), { target: { value: sql } });
  // Opened without binds, the SQL follows the range: $1–$3 resolve from it, the rest are null.
  expect(shown()).toMatchObject({ sql, ranged: true, params: [expect.any(String), expect.any(String), expect.any(String), null] });
  // Each bind takes its own type; the URL and the Run form carry the typed values.
  await fireEvent.change(page.getByLabelText('Bind $1 type'), { target: { value: 'number' } });
  await fireEvent.input(page.getByLabelText('Bind $1'), { target: { value: '42' } });
  await fireEvent.change(page.getByLabelText('Bind $2 type'), { target: { value: 'boolean' } });
  await fireEvent.change(page.getByLabelText('Bind $2'), { target: { value: 'true' } });
  await fireEvent.change(page.getByLabelText('Bind $4 type'), { target: { value: 'string' } });
  await fireEvent.input(page.getByLabelText('Bind $4'), { target: { value: '42' } });
  expect(shown()).toMatchObject({ sql, params: [42, true, null, '42'], ranged: false });
  expect(page.container.querySelector<HTMLInputElement>('input[name="params"]')?.value).toBe('[42,true,null,"42"]');
  expect(page.getByLabelText('Bind $3')).toBeDisabled();
  // An emptied number is null and stays a number.
  await fireEvent.input(page.getByLabelText('Bind $1'), { target: { value: '' } });
  expect(shown().params[0]).toBeNull();
  expect(page.getByLabelText('Bind $1 type')).toHaveValue('number');

  // Chart settings chosen for the shown result survive Results and Details.
  await fireEvent.click(page.getByRole('link', { name: 'Chart' }));
  const settings = () => page.getByRole('form', { name: 'Chart settings' });
  await fireEvent.click(within(settings()).getByRole('button', { name: 'Stat' }));
  await fireEvent.input(within(settings()).getByLabelText('Unit'), { target: { value: 'spans' } });
  await fireEvent.input(within(settings()).getByLabelText('Title'), { target: { value: 'By service' } });
  await fireEvent.click(page.getByRole('link', { name: 'Results' }));
  await fireEvent.click(page.getByRole('link', { name: 'Details' }));
  await fireEvent.click(page.getByRole('link', { name: 'Chart' }));
  expect(within(settings()).getByRole('button', { name: 'Stat' })).toHaveAttribute('aria-pressed', 'true');
  expect(within(settings()).getByLabelText('Unit')).toHaveValue('spans');
  expect(within(settings()).getByLabelText('Title')).toHaveValue('By service');
  // Picking an example starts its own chart again.
  await fireEvent.click(within(page.getByRole('navigation', { name: 'Example queries' })).getAllByRole('link')[0]);
  await fireEvent.click(page.getByRole('link', { name: 'Chart' }));
  expect(within(settings()).getByLabelText('Unit')).not.toHaveValue('spans');
  expect(authored.calls.filter((call) => call.op === 'bifrost.query')).toHaveLength(0);
  page.unmount();
});

test('Query profile evidence: ranks, statistics, unknowns and insights come from measured values', () => {
  const placed = layout(PROFILE);
  expect(placed.nodes.map((node) => node.depth)).toEqual([0, 1, 2, 3, 4]);
  expect(placed.edges.map((edge) => edge.exchange)).toEqual([false, true, false, false]);
  const { summed, ranked, unreported } = computeRanking(PROFILE);
  expect(summed).toBe(10_000);
  expect(ranked.map((each) => [each.node.id, each.share])).toEqual([[3, 0.6], [1, 0.3], [0, 0.1]]);
  expect(unreported).toBe(2);
  const stats = statistics(PROFILE);
  expect(stats.scan.map((each) => [each.name, each.value])).toEqual([['bytes_scanned', 4_096]]);
  expect(stats.pruning.map((each) => each.name)).toEqual(['row_groups_pruned_statistics_matched', 'row_groups_pruned_statistics_pruned']);
  expect(stats.spill).toEqual([]);
  expect(stats.memory).toEqual([]);
  expect(insights(PROFILE).map((each) => each.text)).toEqual([
    'FilterExec #3 reported 60% of summed operator compute.',
    'row groups pruned statistics skipped 3 of 4.',
    'FilterExec #3 kept 10 of 1,000 input rows.',
    'The planner estimated 5 rows for DataSourceExec #4; it produced 1,000.'
  ]);
  // A partial profile says why, and an operator with no metrics is unknown, never zero.
  const partial = { ...PROFILE, coverage: { metrics: 'partial', gaps: ['distributed_metrics_unavailable'], truncated_nodes: 3 } } as QueryExecutionProfile;
  expect(insights(partial).slice(-2).map((each) => each.text)).toEqual(['Metrics are partial: remote stage workers returned no metrics.', '3 operators are not in this profile.']);
  const page = render(QueryPage, {
    data: { state: { ...readQuery(new URL(`http://ui.test/t/acme/query?view=profile&request=${REQUEST}`)) }, tables: { ok: true, value: { tables: [] } }, history: { ok: true, value: { profile: partial, recorded_at: '2026-11-25T10:00:00Z' } }, tenant: { key: 'acme', name: 'Acme' } },
    form: null
  } as never);
  expect(page.getByRole('region', { name: 'Statistics' })).toHaveTextContent('Unknown: no operator reported a spill metric.');
  expect(page.getByRole('region', { name: 'Profile summary' })).toHaveTextContent('recorded 2026-11-25 10:00:00 UTC');
  expect(page.getByRole('region', { name: 'Profile summary' })).toHaveTextContent(/wall time\s*20 µs/);
  expect(page.getByRole('region', { name: 'Profile summary' })).toHaveTextContent(/summed compute\s*10 µs/);
  // Results are independent of the reopened profile: nothing ran, so there are no rows.
  page.unmount();
});

test('Query failure states: a denied run, a missing recording and an unprofiled failure each say so on their own', async () => {
  const base = { state: readQuery(new URL(`http://ui.test/t/acme/query?request=${REQUEST}`)), tables: { ok: true, value: { tables: [] } }, tenant: { key: 'acme', name: 'Acme' } };
  const missing = { ok: false, problem: { code: 'WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND', title: 'Query profile not found', status: 404 } };
  const denied = { problem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Permission denied', status: 403 }, run: { sql: 'SELECT 1', params: [], limit: 1000 } };
  const page = render(QueryPage, { data: { ...base, history: missing }, form: denied } as never);
  // Results show the denial; Profile shows the missing recording; neither borrows the other's state.
  expect(page.getByRole('region', { name: 'Results' })).toHaveTextContent('WYRD_PERMISSION_403_DENIED_RBAC');
  await fireEvent.click(page.getByRole('link', { name: 'Profile' }));
  expect(page.getByRole('region', { name: 'Results' })).toHaveTextContent('No profile is retained for this request');
  page.unmount();
  // A reopen the viewer may not read is refused with its code.
  const forbidden = render(QueryPage, { data: { ...base, state: { ...base.state, view: 'profile' }, history: { ok: false, problem: { code: 'WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN', title: 'Forbidden', status: 403 } } }, form: null } as never);
  expect(forbidden.container).toHaveTextContent('WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN');
  forbidden.unmount();
  // A run that failed with no reopened profile has none to show.
  const failed = render(QueryPage, { data: { ...base, state: { ...readQuery(new URL('http://ui.test/t/acme/query?view=profile')) } }, form: denied } as never);
  expect(failed.container).toHaveTextContent('The run returned no profile');
  failed.unmount();
});

import { exact, notFound, summary } from '$lib/ui-fixtures';

test('Home starts each source at once and each dependent read as soon as its own source answers, within seven requests', async () => {
  const { load: loadHome } = await import('../routes/t/[tenantKey]/+page.server');
  const column = (name: string, data_type = 'Utf8') => ({ name, data_type, nullable: true });
  const result = (names: string[], rows: unknown[][]) => ({ columns: names.map((name) => column(name)), rows, terminal: { outcome: 'success', row_count: rows.length, warnings: [] } });
  const failedRows = result(
    ['recorded_at', 'execution_id', 'verifier_card_uid', 'subject_kind', 'subject_name', 'subject_version', 'service_name', 'status', 'verdict'],
    ['V1', 'V2', 'V1'].map((uid, at) => [RANGE.to, `exec_${at}`, uid, 'Agent', 'a', '1.0.0', 'support-api', 'completed', 'failed'])
  );
  const servicesRows = result(['service_name', 'operations', 'errors', 'error_percent', 'p95_ms'], [['support-api', 4, 1, 25, 12.5], ['search', 9, 0, 0, 3]]);
  const isSummary = (request: WireRequest) => request.op === 'bifrost.query' && request.sql.includes('GROUP BY service_name ORDER BY errors DESC');
  const isTrends = (request: WireRequest) => request.op === 'bifrost.query' && request.sql.includes('service_name IN (');
  const isFailures = (request: WireRequest) => request.op === 'bifrost.query' && request.sql.includes('bifrost.verification.execution_inputs');

  const open = async (options: { saved?: 'none' | 'empty'; failures?: unknown; services?: unknown; holdSummary?: boolean }) => {
    const requests: string[] = [];
    const reads: WireRequest[] = [];
    // The Service summary answers only once the other chains' dependents started: no section waits for another.
    let release!: () => void;
    const released = new Promise<void>((resolve) => (release = resolve));
    const started = () => requests.includes('cards.lookup') && requests.includes('POST /analytics/dashboards/execute') && release();
    host.executor = {
      run: (batch) =>
        Promise.all(
          batch.map(async (request) => {
            reads.push(request);
            requests.push(request.op === 'bifrost.query' ? (isSummary(request) ? 'summary' : isTrends(request) ? 'trends' : isFailures(request) ? 'failures' : 'other') : request.op);
            started();
            if (isSummary(request) && options.holdSummary) await released;
            if (isFailures(request)) return { ok: true, value: options.failures ?? failedRows };
            if (isSummary(request)) return options.services ?? { ok: true, value: servicesRows };
            if (request.op === 'bifrost.query') return { ok: true, value: EMPTY };
            if (request.op === 'cards.inventory') return { ok: true, value: { counts: [], recent: [] } };
            if (request.op === 'cards.lookup') return { ok: true, value: { items: [] } };
            return { ok: false, problem: notFound };
          })
        ) as never
    };
    const board = { ...BOARD, definition: { kind: 'dashboard', spec: { default_range: { last: '6h' }, panels: [] } } };
    const api = async (method: string, path: string) => {
      requests.push(`${method} ${path}`);
      started();
      if (path === '/analytics/home') return Response.json({ dashboard: options.saved === 'empty' ? board : null });
      return Response.json({ range: RANGE, bucket: '5 minutes', panels: [] });
    };
    const url = new URL('http://ui.test/t/acme');
    const loaded = (await loadHome({ locals: { browserSession: { client: () => ({}), api } }, request: new Request(url), url } as never)) as {
      home: {
        charts: Promise<unknown>;
        failures: Promise<unknown>;
        services: { summary: Promise<unknown>; trends: Promise<unknown> };
        inventory: Promise<unknown>;
      };
    };
    const [charts, failures, summary, trends, inventory] = await Promise.all([
      loaded.home.charts,
      loaded.home.failures,
      loaded.home.services.summary,
      loaded.home.services.trends,
      loaded.home.inventory
    ]);
    return { requests: requests.sort(), reads, loaded: { home: { charts, failures, services: { summary, trends }, inventory } } };
  };

  // Defaults: configuration then the two starters, failures then one lookup, summary then one trend read, and the inventory.
  const full = await open({ holdSummary: true });
  expect(full.requests).toEqual(['GET /analytics/home', 'POST /analytics/dashboards/execute', 'cards.inventory', 'cards.lookup', 'failures', 'summary', 'trends']);
  // The lookup names the distinct Verifiers of the listed failures once; the trend read binds exactly the ranked names.
  expect(full.reads.find((request) => request.op === 'cards.lookup')).toMatchObject({ uids: ['V1', 'V2'] });
  expect(full.reads.find(isTrends)).toMatchObject({ params: [expect.any(String), expect.any(String), expect.any(String), 'support-api', 'search'] });

  // No failures and no Services skip their lookup and trend read; a saved empty layout runs no chart.
  const quiet = await open({ saved: 'empty', failures: EMPTY, services: { ok: true, value: EMPTY } });
  expect(quiet.requests).toEqual(['GET /analytics/home', 'cards.inventory', 'failures', 'summary']);
  // A refused summary is its own section's problem: no trend read, every other section still loads.
  const denied = await open({ services: { ok: false, problem: { code: 'WYRD_VALA_403_QUERY_FORBIDDEN', title: 'Forbidden', status: 403 } } });
  expect(denied.requests).toEqual(['GET /analytics/home', 'POST /analytics/dashboards/execute', 'cards.inventory', 'cards.lookup', 'failures', 'summary']);
  expect(denied.loaded.home.services).toMatchObject({ summary: { state: 'denied' }, trends: undefined });
  expect(denied.loaded.home.inventory).toMatchObject({ state: 'populated' });
});

test('saving Home without a starter creates one private dashboard and selects it; a failed selection keeps it for one retry', async () => {
  const { actions } = await import('../routes/t/[tenantKey]/+page.server');
  const created = { ...BOARD, summary: { ...BOARD.summary, id: 'home-1' } };
  let selectable = false;
  const { calls, session } = bffSession((method, path) =>
    path === '/analytics/home'
      ? selectable
        ? new Response(null, { status: 204 })
        : Response.json({ code: 'WYRD_ANALYTICS_404_ASSET_NOT_FOUND', title: 'Not found', status: 404 }, { status: 404 })
      : Response.json(created)
  );
  const submit = (action: 'layout' | 'select' | 'reset', form: Record<string, string>) => {
    const body = new FormData();
    for (const [name, value] of Object.entries(form)) body.set(name, value);
    const url = new URL(`http://ui.test/t/acme?/${action}`);
    return actions[action]({ locals: { browserSession: session }, url, request: new Request(url, { method: 'POST', body }) } as never);
  };
  const definition = JSON.stringify({ default_range: { last: '6h' }, panels: [] });
  // The create commits, the selection fails: the page is told the kept dashboard, and nothing is deleted.
  expect(await submit('layout', { definition })).toMatchObject({ status: 404, data: { unselected: 'home-1', problem: { code: 'WYRD_ANALYTICS_404_ASSET_NOT_FOUND' } } });
  expect(calls.map(([method, path]) => `${method} ${path}`)).toEqual(['POST /analytics/assets', 'PUT /analytics/home']);
  expect(calls[0][2]).toEqual({ title: 'Home', definition: { kind: 'dashboard', spec: JSON.parse(definition) } });
  // The retry selects that same dashboard alone; no second dashboard is created.
  calls.length = 0;
  selectable = true;
  expect(await submit('select', { dashboard_id: 'home-1' })).toMatchObject({ done: 'Saved your Home charts.' });
  expect(calls).toEqual([['PUT', '/analytics/home', { dashboard_id: 'home-1' }]]);
  // Editing a selected dashboard revises it on the revision shown; Reset only clears the selection.
  calls.length = 0;
  await submit('layout', { definition, dashboard: 'home-1', base_revision: '2', title: 'Home' });
  await submit('reset', {});
  expect(calls).toEqual([
    ['PUT', '/analytics/assets/home-1', { base_revision: 2, title: 'Home', definition: { kind: 'dashboard', spec: JSON.parse(definition) } }],
    ['DELETE', '/analytics/home', undefined]
  ]);
});

test('a Service, Model, Data or Prompt overview reads only its Card, its manifest and one inbound page, never telemetry or results', async () => {
  const requests: WireRequest[] = [];
  const data = { apiVersion: 'wyrd/v1', kind: 'Data', metadata: { name: 'orders', version: '1.0.0', uid: 'card_Data_orders' }, spec: { interface: { kind: 'parquet' }, schema: { columns: [{ name: 'latency', dtype: 'float64' }] } } };
  host.executor = {
    run: (batch, signal) => {
      requests.push(...batch);
      const [first] = batch;
      if (first.op === 'cards.get_by_ref' && first.card_ref.kind === 'Data') return Promise.resolve([{ ok: true, value: exact(data as never) }]) as never;
      return fixtureExecutor.run(batch, signal);
    }
  };
  const open = async (ref: { kind: string; name: string; version: string }) => {
    requests.length = 0;
    const url = new URL(`http://ui.test/t/acme/cards/detail?${new URLSearchParams(ref)}`);
    await loadCardDetail({ locals: { browserSession: { client: () => ({}), api: vi.fn() } }, url, request: new Request(url) } as never);
    return requests.map((request) => request.op).sort();
  };
  expect(await open(SERVICE)).toEqual(['cards.get_by_ref', 'cards.related']);
  expect(await open({ kind: 'Model', name: 'ranker', version: '1.4.2' })).toEqual(['cards.get_by_ref', 'cards.list_artifacts', 'cards.related']);
  expect(await open({ kind: 'Data', name: 'orders', version: '1.0.0' })).toEqual(['cards.get_by_ref', 'cards.list_artifacts', 'cards.related']);
  // A Prompt's Used by and Relationships each read one page of disjoint inbound kinds.
  expect(await open(PROMPT)).toEqual(['cards.get_by_ref', 'cards.related', 'cards.related']);
  const related = requests.flatMap((request) => (request.op === 'cards.related' ? [request.kinds ?? []] : []));
  expect(related.find((kinds) => kinds.includes('Agent'))).toEqual(['Agent']);
  expect(related.find((kinds) => !kinds.includes('Agent'))).toHaveLength(12);
});

import HomePage from '../routes/t/[tenantKey]/+page.svelte';
import ServiceOverview from '../routes/t/[tenantKey]/cards/detail/ServiceOverview.svelte';
import SubjectOverview from '../routes/t/[tenantKey]/cards/detail/SubjectOverview.svelte';
import { failed as failedRead } from 'wyrd-ai-ui/loaders';
import { serviceBindings, serviceSelection } from '$lib/service-host';

const forbidden = { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Forbidden', status: 403 };
const noQuery = { sql: 'SELECT 1', params: [RANGE.from, RANGE.to] };

/** Home's page data around `parts`, every section otherwise empty. */
const homeData = (parts: Record<string, unknown> = {}) => ({
  tenant: { key: 'acme', name: 'Acme' },
  session: { subject: { id: 'user', name: 'Jordan Reyes' } },
  me: null,
  home: {
    range: RANGE,
    last: '6h',
    checked: RANGE.to,
    charts: { selected: { dashboard: null }, execution: { range: RANGE, bucket: '5 minutes', panels: [] } },
    failures: { table: { input: {}, result: { state: 'empty', data: { rows: EMPTY }, reason: 'none' } }, labels: {} },
    services: { summary: { ...failedRead(forbidden), query: noQuery }, trends: undefined },
    inventory: { state: 'populated', data: { counts: [], recent: [] } },
    ...parts
  }
});

test('Home draws the inventory in the order the server lists it, whatever the totals', async () => {
  const home = (counts: readonly { kind: string; count: number }[]) => homeData({ inventory: { state: 'populated', data: { counts, recent: [] } } });
  const order = (page: { container: HTMLElement }) => [...page.container.querySelectorAll('ul[aria-label="Registered versions by kind"] > li')].map((item) => item.textContent?.replace(/\s+/g, ' ').trim());
  const server = ['Verifier', 'Service', 'Agent', 'Prompt', 'Model', 'Data'];
  const page = render(HomePage, { data: home(server.map((kind) => ({ kind, count: 2 }))) } as never);
  expect(order(page)).toEqual(server.map((kind) => `${kind} 2`));
  // Unequal totals, then changed totals: the server's order stands.
  await page.rerender({ data: home(server.map((kind, index) => ({ kind, count: index + 1 }))) } as never);
  expect(order(page)).toEqual(server.map((kind, index) => `${kind} ${index + 1}`));
  await page.rerender({ data: home(server.map((kind, index) => ({ kind, count: 10 - index * 3 > 0 ? 10 - index * 3 : 1 + index }))) } as never);
  expect(order(page).map((text) => text?.split(' ')[0])).toEqual(server);
});

test('Home keeps a saved empty layout empty, and an unreadable selection explicit instead of the starters', () => {
  const empty = { ...BOARD, title: 'Mine', definition: { kind: 'dashboard', spec: { default_range: { last: '6h' }, panels: [] } } };
  const saved = render(HomePage, { data: homeData({ charts: { selected: { dashboard: empty } } }) } as never);
  expect(saved.container.textContent).toContain('Your Home layout is empty.');
  expect(saved.container.querySelectorAll('[aria-label="Home charts"]')).toHaveLength(0);
  saved.unmount();
  const denied = render(HomePage, { data: homeData({ charts: { selected: { problem: { code: 'WYRD_ANALYTICS_404_ASSET_NOT_FOUND', title: 'Not found', status: 404 } } } }) } as never);
  expect(denied.container.textContent).toContain('Your Home dashboard is unavailable');
  expect(denied.container.textContent).toContain('WYRD_ANALYTICS_404_ASSET_NOT_FOUND');
  expect(denied.getByRole('button', { name: 'Reset to starters' })).toBeTruthy();
  denied.unmount();
});

test('Home renders completed sections while trends and charts are pending, settles locally, and discards obsolete answers on range change', async () => {
  const deferred = <T,>() => {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>((done) => (resolve = done));
    return { promise, resolve };
  };
  const trends = deferred<unknown>();
  const charts = deferred<unknown>();
  const summary = {
    state: 'populated',
    data: [{ service_name: 'ledger', operations: 4, errors: 1, error_percent: 25, p95_ms: 12 }],
    query: noQuery
  };
  const inventory = {
    state: 'populated',
    data: {
      counts: [{ kind: 'Service', count: 2 }],
      recent: [{ card_uid: 'c1', kind: 'Service', name: 'ledger', version: '1.0.0', created_at: RANGE.to }]
    }
  };
  const failures = {
    table: {
      input: {},
      result: {
        state: 'populated',
        data: {
          rows: {
            columns: ['recorded_at', 'execution_id', 'verifier_card_uid', 'subject_kind', 'subject_name', 'subject_version', 'service_name', 'status', 'verdict'].map((name) => ({
              name,
              data_type: 'Utf8',
              nullable: true
            })),
            rows: [[RANGE.to, 'exec-1', 'v-1', 'Service', 'ledger', '1.0.0', 'ledger', 'completed', 'failed']],
            terminal: { outcome: 'success', row_count: 1, warnings: [] }
          }
        }
      }
    },
    labels: { 'v-1': 'answer-check' }
  };

  const page = render(HomePage, {
    data: homeData({
      failures: Promise.resolve(failures),
      inventory: Promise.resolve(inventory),
      services: { summary: Promise.resolve(summary), trends: trends.promise },
      charts: charts.promise
    })
  } as never);

  // Completed sections appear while trends and charts are still pending.
  await vi.waitFor(() => {
    expect(page.container.textContent).toContain('answer-check failed');
    expect(page.container.querySelector('tr[data-service="ledger"]')).toBeTruthy();
    expect(page.container.textContent).toContain('Cards · 2 registered');
    expect(page.container.textContent).toContain('Loading charts');
  });
  expect(page.container.querySelector('tr[data-service="ledger"] svg')).toBeNull();

  // Trends settle locally with sparklines; charts later refuse locally without hiding other sections.
  trends.resolve({ state: 'populated', data: new Map([['ledger', [1, 3]]]), query: noQuery });
  await vi.waitFor(() => {
    expect(page.container.querySelector('tr[data-service="ledger"] [role="img"]')).toBeTruthy();
  });
  charts.resolve({ selected: { dashboard: null }, execution: { problem: forbidden } });
  await vi.waitFor(() => {
    expect(page.container.textContent).toContain('WYRD_PERMISSION_403_DENIED_RBAC');
    expect(page.container.querySelector('tr[data-service="ledger"]')).toBeTruthy();
  });

  // Switching range replaces the charts promise; an obsolete late answer never overwrites the new range.
  const stale = deferred<unknown>();
  const fresh = deferred<unknown>();
  await page.rerender({ data: homeData({ last: '6h', charts: stale.promise }) } as never);
  await page.rerender({ data: homeData({ last: '24h', charts: fresh.promise }) } as never);
  fresh.resolve({ selected: { dashboard: { ...BOARD, title: 'Fresh 24h', definition: { kind: 'dashboard', spec: { default_range: { last: '24h' }, panels: [] } } } } });
  await vi.waitFor(() => {
    expect(page.container.textContent).toContain('Your charts · Fresh 24h');
  });
  stale.resolve({ selected: { dashboard: { ...BOARD, title: 'Stale 6h', definition: { kind: 'dashboard', spec: { default_range: { last: '6h' }, panels: [] } } } } });
  await Promise.resolve();
  expect(page.container.textContent).toContain('Your charts · Fresh 24h');
  expect(page.container.textContent).not.toContain('Stale 6h');
  page.unmount();
});

test('a Service lists its declared bindings and links once to its verification over the resolved range', () => {
  const card = {
    apiVersion: 'wyrd/v1',
    kind: 'Service',
    metadata: { name: 'support-api', version: '1.0.0', uid: 'S1' },
    spec: {
      components: [
        { alias: 'agent', ref: { kind: 'Agent', name: 'a', version: '1.0.0' }, verified_by: [{ verifier: { kind: 'Verifier', name: 'check', version: '1.0.0' } }] },
        { alias: 'model', ref: { kind: 'Model', name: 'm', version: '1.0.0' }, verified_by: [{ verifier: { kind: 'Verifier', name: 'check', version: '1.0.0' } }] }
      ]
    },
    relationships: {
      outbound_refs: [
        { alias: 'agent', ref: { kind: 'Agent', name: 'a', version: '1.0.0', uid: 'A1' } },
        { alias: 'model', ref: { kind: 'Model', name: 'm', version: '1.0.0', uid: 'M1' } },
        { ref: { kind: 'Verifier', name: 'check', version: '1.0.0', uid: 'V1' } }
      ]
    }
  } as never;
  const selection = serviceSelection(card, '1.0.0')!;
  const page = render(ServiceOverview, { base: '/t/acme', spec: (card as { spec: never }).spec, selection, bindings: serviceBindings(card), range: RANGE });
  // One Verifier bound on two components is two declared rows, each naming where it is bound; no rate, verdict or signal is drawn.
  const rows = [...page.container.querySelectorAll('tr[data-verifier="check"]')];
  expect(rows.map((row) => row.getAttribute('data-alias'))).toEqual(['agent', 'model']);
  expect(rows[0]).toHaveTextContent('Agent component · agent');
  expect(page.container.querySelector('dl[aria-label="Signals"]')).toBeNull();
  expect(page.container).not.toHaveTextContent('%');
  const verify = new URL(page.getByRole('link', { name: 'View verification' }).getAttribute('href')!, 'http://ui.test');
  expect(verify.pathname).toBe('/t/acme/verify');
  expect(Object.fromEntries(verify.searchParams)).toEqual({ from: RANGE.from, to: RANGE.to, where: JSON.stringify([{ column: 'service_name', value: 'support-api' }]) });
});

test('a Model links to its own results in Verify; a Data schema lists its declared columns and reads no drift', () => {
  const artifacts = { input: { cardRef: { kind: 'Model', name: 'm', version: '1.0.0' } }, result: { state: 'empty', data: [], reason: 'none' } } as never;
  const model = {
    apiVersion: 'wyrd/v1',
    kind: 'Model',
    metadata: { name: 'm', version: '1.0.0', uid: 'M1' },
    spec: { task_type: 'classification', interface: { kind: 'sklearn', meta: {} }, signature: { inputs: [], outputs: [] } }
  } as never;
  const modelPage = render(SubjectOverview, { base: '/t/acme', card: model, artifacts, verification: RANGE });
  const verify = new URL(modelPage.getByRole('link', { name: 'Results in Verify' }).getAttribute('href')!, 'http://ui.test');
  expect(Object.fromEntries(verify.searchParams)).toEqual({ from: RANGE.from, to: RANGE.to, where: JSON.stringify([{ column: 'subject_card_uid', value: 'M1' }]) });
  modelPage.unmount();
  const data = { apiVersion: 'wyrd/v1', kind: 'Data', metadata: { name: 'events', version: '1.0.0', uid: 'X1' }, spec: { interface: { kind: 'parquet' }, schema: { columns: [{ name: 'latency', dtype: 'float64' }, { name: 'region', dtype: 'string' }] } } } as never;
  const dataPage = render(SubjectOverview, { base: '/t/acme', card: data, artifacts });
  expect([...dataPage.container.querySelectorAll('tr[data-column]')].map((row) => row.textContent)).toEqual(['latencyfloat64', 'regionstring']);
  expect(dataPage.container).not.toHaveTextContent('drift');
  expect(dataPage.queryByRole('link', { name: /Open in Query|Results in Verify/ })).toBeNull();
});

import examples from '../../../../../wyrd-spec/schemas/ui_problem_examples.json';
import { panelReads, spanRows, type MetricsResponse, type PanelWire, type Section, type ServerTraceDetail } from '$lib/performance';
import type { WyrdProblem } from '$lib/server/problem';
import { load as loadPerformanceLayout } from '../routes/platform/ui/performance/+layout.server';
import { load as loadPerformance } from '../routes/platform/ui/performance/+page.server';
import PerformancePage from '../routes/platform/ui/performance/+page.svelte';
import { load as loadTrace } from '../routes/platform/ui/traces/[traceId]/+page.server';
import TracePage from '../routes/platform/ui/traces/[traceId]/+page.svelte';

/** A platform session that answers `/platform/telemetry/*` from `answer` and records every call and the most in flight at once. */
function telemetrySession(answer: (method: string, path: string, body: Record<string, unknown> | undefined) => Response) {
  const calls: { method: string; path: string; body?: Record<string, unknown> }[] = [];
  let open = 0;
  let peak = 0;
  return {
    calls,
    peak: () => peak,
    session: {
      api: async (method: string, path: string, body?: Record<string, unknown>) => {
        calls.push({ method, path, body });
        peak = Math.max(peak, ++open);
        await new Promise((resolve) => setTimeout(resolve, 1));
        open -= 1;
        return answer(method, path, body);
      }
    }
  };
}
const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
const STATUS_AVAILABLE = { metrics: 'available', traces: { state: 'available', sample_ratio: 1, retention_days: 7, staged: 0, dropped: 0 }, scrape_interval_seconds: 15 };
const T0 = Date.UTC(2026, 10, 25, 9, 0);
const served = (panel: string, series: MetricsResponse['series'], freshness: MetricsResponse['freshness'] = 'live'): MetricsResponse => ({
  panel: panel as MetricsResponse['panel'],
  unit: 'bytes',
  from: new Date(T0).toISOString(),
  to: new Date(T0 + 1_200_000).toISOString(),
  step_seconds: 600,
  freshness,
  latest_sample: series.length ? new Date(T0 + 1_200_000).toISOString() : null,
  series,
  truncated: false
});
/** A metrics answer to `body`: each panel read answered by `answer`, served series or a problem in its place. */
const batchOf = (body: Record<string, unknown> | undefined, answer: (read: PanelWire) => MetricsResponse | WyrdProblem) => ({
  from: new Date(T0).toISOString(),
  to: new Date(T0 + 1_200_000).toISOString(),
  step_seconds: 600,
  panels: (body!.panels as PanelWire[]).map((read) => {
    const outcome = answer(read);
    return { ...read, outcome: 'code' in outcome ? { problem: outcome } : { series: outcome } };
  })
});
const telemetryAnswer = (method: string, path: string, body: Record<string, unknown> | undefined) =>
  path === '/telemetry/status' ? json(STATUS_AVAILABLE) : path === '/telemetry/traces/search' ? json({ traces: [] }) : json(batchOf(body, (read) => served(read.panel, [])));
/** Performance's loads as SvelteKit runs them on opening `search`: the layout's status and streamed traces, the page's metrics under it, then the streamed traces once they arrive. */
const openPerformance = async (search: string, session: { api: unknown }) => {
  const url = new URL(`http://ui.test/platform/ui/performance${search}`);
  const event = { locals: { platformSession: session }, url, request: new Request(url), depends: () => {} };
  const layout = (await loadPerformanceLayout(event as never)) as Record<string, unknown>;
  const page = (await loadPerformance({ ...event, parent: async () => layout } as never)) as Record<string, unknown>;
  return { ...layout, ...page, traces: await layout.traces };
};

test('each Performance section reads the status, then one metrics read of each panel once over one window beside at most one trace search', async () => {
  const expected: Record<Section, [number, number]> = { overview: [8, 10], memory: [8, 8], verification: [5, 5], bifrost: [6, 6], gateway: [4, 4] };
  for (const [section, counts] of Object.entries(expected) as [Section, [number, number]][]) {
    for (const [replica, count] of [[null, counts[0]], ['wyrd-a', counts[1]]] as const) {
      const fake = telemetrySession(telemetryAnswer);
      await openPerformance(`?section=${section}&range=1h${replica ? `&replica=${replica}` : ''}`, fake.session);
      const where = `${section}${replica ? ' for one replica' : ''}`;
      const metrics = fake.calls.filter((call) => call.path === '/telemetry/metrics/query').map((call) => call.body!);
      const searches = fake.calls.filter((call) => call.path === '/telemetry/traces/search').map((call) => call.body!);
      expect(fake.calls.map((call) => call.path).sort(), where).toEqual(
        ['/telemetry/status', '/telemetry/metrics/query', ...(section === 'overview' ? [] : ['/telemetry/traces/search'])].sort()
      );
      expect(fake.calls[0].path, `${where}: the status decides what else is read`).toBe('/telemetry/status');
      const [window] = metrics;
      const panels = (window.panels as PanelWire[]).map((read) => `${read.panel}:${read.replica ?? ''}`);
      expect(panels, where).toHaveLength(count);
      expect(new Set(panels).size, `${where}: no panel twice`).toBe(count);
      expect([...panels].sort()).toEqual(panelReads(section, replica).map(({ panel, scoped }) => `${panel}:${scoped ? replica : ''}`).sort());
      expect(Date.parse(String(window.to)) - Date.parse(String(window.from))).toBe(3_600_000);
      expect(window.step_seconds).toBe(120);
      for (const body of searches) expect(Date.parse(String(body.to)) - Date.parse(String(body.from)), `${where}: the range`).toBe(3_600_000);
      expect(searches, where).toEqual(section === 'overview' ? [] : [expect.objectContaining({ order: 'slowest', limit: 5 })]);
      expect(searches[0]?.subsystem).toBe(section === 'overview' || section === 'memory' ? undefined : section);
      expect(fake.peak(), `${where}: metrics beside at most the trace search`).toBe(section === 'overview' ? 1 : 2);
    }
  }
});

test('Performance shows a refusal, an unconfigured backend and a failed panel each in its own place', async () => {
  const denied = telemetrySession(() => json(examples.denied, 403));
  const refused = await openPerformance('', denied.session);
  expect(denied.calls).toHaveLength(1);
  const deniedPage = render(PerformancePage, { data: refused } as never);
  expect(deniedPage.getByTestId('perf-denied')).toHaveTextContent("You can't view platform performance");
  expect(deniedPage.queryByRole('navigation', { name: 'Performance sections' })).toBeNull();
  deniedPage.unmount();

  const unconfigured = telemetrySession((method, path) =>
    path === '/telemetry/status' ? json({ ...STATUS_AVAILABLE, metrics: 'unconfigured' }) : path === '/telemetry/traces/search' ? json({ traces: [] }) : json(examples.internal, 500)
  );
  const quiet = await openPerformance('?section=bifrost', unconfigured.session);
  expect(unconfigured.calls.map((call) => call.path)).toEqual(['/telemetry/status', '/telemetry/traces/search']);
  const quietPage = render(PerformancePage, { data: quiet } as never);
  expect(quietPage.getByTestId('perf-unconfigured')).toHaveTextContent('No telemetry history is configured');
  expect(quietPage.container.querySelector('[role="region"][aria-label="Slowest recent traces"]')).toHaveTextContent('No slow traces in this range.');
  quietPage.unmount();

  const failing = telemetrySession((method, path, body) =>
    path === '/telemetry/metrics/query' ? json(batchOf(body, (read) => (read.panel === 'bifrost_duration' ? examples.telemetryUnavailable : served(read.panel, [])))) : telemetryAnswer(method, path, body)
  );
  const partial = render(PerformancePage, { data: await openPerformance('?section=bifrost', failing.session) } as never);
  expect(partial.getAllByRole('alert')).toHaveLength(1);
  expect(partial.getByRole('alert')).toHaveTextContent('WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE');
  expect(partial.getByRole('img', { name: /^Gate requests, per second/ })).toBeInTheDocument();
  partial.unmount();
});

test('Performance draws served series per replica, flags stale samples, and rereads only while visible', async () => {
  const fleet = served('fleet_replicas', [
    { labels: { replica: 'wyrd-a' }, points: [{ t: T0 / 1000, v: 1 }] },
    { labels: { replica: 'wyrd-b' }, points: [{ t: T0 / 1000, v: 1 }] }
  ], 'stale');
  const memory = served('managed_memory', [
    { labels: { replica: 'wyrd-a' }, points: [{ t: T0 / 1000, v: 2 * 2 ** 30 }, { t: T0 / 1000 + 1200, v: 3 * 2 ** 30 }] },
    { labels: { replica: 'wyrd-b' }, points: [{ t: T0 / 1000 + 600, v: 2 ** 30 }] }
  ]);
  const capacity = served('managed_memory_capacity', ['wyrd-a', 'wyrd-b'].map((replica) => ({ labels: { replica }, points: [{ t: T0 / 1000 + 1200, v: 12 * 2 ** 30 }] })));
  const session = telemetrySession((method, path, body) =>
    path === '/telemetry/metrics/query'
      ? json(batchOf(body, (read) => ({ fleet_replicas: fleet, managed_memory: memory, managed_memory_capacity: capacity })[read.panel as string] ?? served(read.panel, [])))
      : telemetryAnswer(method, path, body)
  );
  const data = await openPerformance('', session.session);
  vi.mocked(invalidate).mockReset().mockResolvedValue(undefined);
  vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
  let visibility: DocumentVisibilityState = 'visible';
  vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() => visibility);
  try {
    const page = render(PerformancePage, { data } as never);
    expect(page.getByTestId('perf-stale')).toHaveTextContent('the gap is missing data, not zero');
    expect(page.getByTestId('perf-freshness')).toHaveTextContent('Stale');
    const rows = within(page.container.querySelector<HTMLElement>('[role="region"][aria-label="Replicas"]')!).getAllByRole('row').slice(1);
    expect(rows.map((row) => row.querySelector('[data-metric="memory"]')?.textContent)).toEqual(['3.0 GiB of 12 GiB', '1.0 GiB of 12 GiB']);
    const chart = page.getByRole('img', { name: /^Managed memory in use, GiB/ });
    expect(chart).toHaveAccessibleName('Managed memory in use, GiB. wyrd-a: latest 3.0; wyrd-b: latest 1.0');
    expect(page.getAllByText('Plan, 12 GiB').length).toBeGreaterThan(0);
    expect(within(page.getByRole('combobox', { name: 'Replica' })).getAllByRole('option').map((option) => option.textContent)).toEqual(['All replicas', 'wyrd-a', 'wyrd-b']);

    await vi.advanceTimersByTimeAsync(15_000);
    expect(invalidate).toHaveBeenCalledTimes(1);
    expect(invalidate).toHaveBeenCalledWith('platform:performance');
    visibility = 'hidden';
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(invalidate, 'a hidden page waits').toHaveBeenCalledTimes(1);
    visibility = 'visible';
    document.dispatchEvent(new Event('visibilitychange'));
    expect(invalidate, 'a page shown again rereads at once').toHaveBeenCalledTimes(2);
    page.unmount();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(invalidate, 'a closed page stops').toHaveBeenCalledTimes(2);
  } finally {
    vi.useRealTimers();
    vi.restoreAllMocks();
  }
});

test('the Performance refresh rereads metrics only, and an explicit action reads traces once', async () => {
  const fake = telemetrySession(telemetryAnswer);
  const url = new URL('http://ui.test/platform/ui/performance?section=bifrost');
  const keys = { layout: [] as string[], page: [] as string[] };
  const event = (into: string[]) => ({ locals: { platformSession: fake.session }, url, request: new Request(url), depends: (key: string) => into.push(key) });
  const layout = (await loadPerformanceLayout(event(keys.layout) as never)) as Record<string, unknown>;
  const page = () => loadPerformance({ ...event(keys.page), parent: async () => layout } as never);
  await page();
  const count = (path: string) => fake.calls.filter((call) => call.path === path).length;
  expect([count('/telemetry/metrics/query'), count('/telemetry/traces/search')]).toEqual([1, 1]);
  // The timer's invalidate('platform:performance') reruns only the loads that depend on it: the page's.
  expect(keys.page).toEqual(['platform:performance']);
  expect(keys.layout, 'the trace search is not on the refresh key').toEqual([]);
  await page();
  await page();
  expect([count('/telemetry/metrics/query'), count('/telemetry/traces/search')], 'two refresh periods').toEqual([3, 1]);
  // An explicit action (another section, range or a reload) reruns the layout: one search.
  await loadPerformanceLayout(event([]) as never);
  expect(count('/telemetry/traces/search')).toBe(2);
});

test('the Performance metrics read starts while the trace search is still pending', async () => {
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  const paths: string[] = [];
  const session = {
    api: async (method: string, path: string, body?: Record<string, unknown>) => {
      paths.push(path);
      if (path === '/telemetry/traces/search') await held;
      return path === '/telemetry/traces/search' ? json({ traces: [{ trace_id: 'a'.repeat(32), operation: 'gate.query', replica: 'wyrd-a', duration_ns: 2e9 }] }) : telemetryAnswer(method, path, body);
    }
  };
  const url = new URL('http://ui.test/platform/ui/performance?section=bifrost');
  const event = { locals: { platformSession: session }, url, request: new Request(url), depends: () => {} };
  const layout = (await loadPerformanceLayout(event as never)) as Record<string, unknown>;
  const page = (await loadPerformance({ ...event, parent: async () => layout } as never)) as { panels: Record<string, { ok: boolean }> };
  expect(paths, 'the metrics batch ran before the search answered').toEqual(['/telemetry/status', '/telemetry/traces/search', '/telemetry/metrics/query']);
  expect(Object.values(page.panels).every((read) => read.ok)).toBe(true);
  release();
  const traces = (await layout.traces) as { ok: true; data: { traces: { trace_id: string }[] } };
  expect(traces.data.traces.map((trace) => trace.trace_id)).toEqual(['a'.repeat(32)]);
});

test('a failed trace read while metrics are pending is handled and shown safely in its place', async () => {
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  const unhandled: unknown[] = [];
  const record = (reason: unknown) => unhandled.push(reason);
  process.on('unhandledRejection', record);
  try {
    const session = {
      api: async (method: string, path: string, body?: Record<string, unknown>) => {
        if (path === '/telemetry/traces/search') throw new Error('connect ECONNREFUSED 10.0.0.7 secret-host');
        if (path === '/telemetry/metrics/query') await held;
        return telemetryAnswer(method, path, body);
      }
    };
    const url = new URL('http://ui.test/platform/ui/performance?section=bifrost');
    const event = { locals: { platformSession: session }, url, request: new Request(url), depends: () => {} };
    const layout = (await loadPerformanceLayout(event as never)) as Record<string, unknown>;
    const pending = loadPerformance({ ...event, parent: async () => layout } as never);
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(unhandled, 'the trace rejection is handled where it is created').toEqual([]);
    const traces = (await layout.traces) as { ok: false; problem: WyrdProblem };
    expect(traces).toEqual({ ok: false, problem: examples.internal });
    release();
    const view = render(PerformancePage, { data: { ...layout, ...((await pending) as Record<string, unknown>), traces } } as never);
    expect(view.getByRole('img', { name: /^Gate requests, per second/ })).toBeInTheDocument();
    const region = view.container.querySelector('[role="region"][aria-label="Slowest recent traces"]')!;
    expect(region).toHaveTextContent('WYRD_SPEC_500_INTERNAL');
    expect(region.textContent).not.toContain('secret-host');
    view.unmount();
  } finally {
    process.off('unhandledRejection', record);
  }
});

test('Memory shows each pool at its latest sample and its served range peak', async () => {
  const pool = (name: string, values: number[]) => ({ labels: { pool: name }, points: values.map((v, i) => ({ t: T0 / 1000 + i * 600, v })) });
  const GIB = 2 ** 30;
  const session = telemetrySession((method, path, body) =>
    path === '/telemetry/metrics/query'
      ? json(
          batchOf(body, (read) =>
            read.panel === 'memory_pools'
              ? served('memory_pools', [pool('memtable', [1 * GIB, 2 * GIB, 1 * GIB])])
              : read.panel === 'memory_pool_peaks'
                ? served('memory_pool_peaks', [pool('memtable', [7 * GIB])])
                : served(read.panel, [])
          )
        )
      : telemetryAnswer(method, path, body)
  );
  const page = render(PerformancePage, { data: await openPerformance('?section=memory', session.session) } as never);
  const row = within(page.container.querySelector<HTMLElement>('[role="region"][aria-label="Memory by pool"]')!).getAllByRole('row')[1];
  expect([...row.querySelectorAll('td')].map((cell) => cell.textContent)).toEqual(['Active memtable', '1 GiB', '7 GiB', 'bifrost_scribe_active_memtable_bytes']);
  expect(page.container.textContent).not.toContain('largest sample shown');
  page.unmount();
});

test('a platform trace reads one bounded page, draws its spans and links the next page', async () => {
  const detail: ServerTraceDetail = {
    trace_id: '0af7651916cd43dd8448eb211c80319c',
    spans: [
      { trace_id: '0af7651916cd43dd8448eb211c80319c', span_id: 'b7ad6b7169203331', parent_span_id: 'ffffffffffffffff', operation: 'POST /bifrost/query', subsystem: 'bifrost', start_time: '2026-11-25T09:00:00.000000000Z', end_time: '2026-11-25T09:00:00.250000000Z', duration_ns: 250_000_000, outcome: 'ok', replica: 'node-1', role: 'server', version: '0.4.2' },
      { trace_id: '0af7651916cd43dd8448eb211c80319c', span_id: 'c7ad6b7169203332', parent_span_id: 'b7ad6b7169203331', operation: 'oracle.scan', subsystem: 'bifrost', start_time: '2026-11-25T09:00:00.100000000Z', end_time: '2026-11-25T09:00:00.200000000Z', duration_ns: 100_000_000, outcome: 'error', error_code: 'WYRD_SPEC_500_INTERNAL', replica: 'node-1', role: 'server', version: '0.4.2' }
    ],
    coverage: { missing_parents: 1, paged: true },
    next_cursor: 'next-page'
  };
  const fake = telemetrySession(() => json(detail));
  const url = new URL(`http://ui.test/platform/ui/traces/${detail.trace_id}?cursor=first`);
  const data = await loadTrace({ locals: { platformSession: fake.session }, params: { traceId: detail.trace_id }, url, request: new Request(url) } as never);
  expect(fake.calls).toEqual([{ method: 'GET', path: `/telemetry/traces/${detail.trace_id}?cursor=first`, body: undefined }]);
  expect(spanRows(detail).rows[1]).toEqual(['c7ad6b7169203332', 'b7ad6b7169203331', 'oracle.scan', 'node-1', '2026-11-25T09:00:00.100000000Z', 100_000_000, 2]);
  const page = render(TracePage, { data } as never);
  expect(page.getByRole('heading', { level: 1 })).toHaveTextContent(`Trace ${detail.trace_id}`);
  expect(page.getByRole('note')).toHaveTextContent("platform spans only; workspace records and payloads are not included");
  expect(page.getByTestId('trace-coverage')).toHaveTextContent('1 span has a parent this view does not hold');
  expect(page.container).toHaveTextContent('oracle.scan');
  expect(page.getByTestId('trace-next')).toHaveAttribute('href', '?cursor=next-page');
  expect(page.getByRole('link', { name: 'Back to Performance' })).toHaveAttribute('href', '/platform/ui/performance');
  page.unmount();

  const missing = await loadTrace({ locals: { platformSession: telemetrySession(() => json(examples.notFound, 404)).session }, params: { traceId: detail.trace_id }, url: new URL('http://ui.test/x'), request: new Request('http://ui.test/x') } as never);
  const absent = render(TracePage, { data: missing } as never);
  expect(absent.getByRole('alert')).toHaveTextContent('WYRD_SPEC_404_NOT_FOUND');
});

/** A browser session answering each `/v1` call with `answer` and recording it. */
function bffSession(answer: (method: string, path: string) => Response) {
  const calls: [string, string, unknown][] = [];
  return { calls, session: { api: async (method: string, path: string, body?: unknown) => (calls.push([method, path, body]), answer(method, path)) } };
}

const BOARD = {
  summary: { id: 'board-1', revision: 2, archived_at: null, access: { read: true, edit: true, manage: true } },
  revision: 2,
  title: 'Board',
  definition: { kind: 'dashboard', spec: { default_range: { last: '6h' }, variables: [{ name: 'n', value_type: 'integer' }], panels: [] } }
};

test('opening a dashboard is one execution that answers its definition, typing URL variables on the server', async () => {
  const { calls, session } = bffSession(() => Response.json({ dashboard: { id: 'board-1', revision: 2 }, asset: BOARD, range: {}, bucket: '1 minute', panels: [] }));
  const url = new URL('http://ui.test/t/acme/observe/dashboards/board-1?last=15m&var.n=42&env=prod');
  const loaded = await loadDashboard({ locals: { browserSession: session }, params: { id: 'board-1' }, url, request: new Request(url), untrack: (read: () => unknown) => read() } as never);
  expect(calls).toEqual([['POST', '/analytics/dashboards/board-1/execute', { selections: { environment: 'prod', range: { last: '15m' } }, variable_text: { n: '42' } }]]);
  expect(loaded).toMatchObject({ asset: BOARD, dashboard: BOARD.definition.spec, ran: 'env=prod&last=15m&var.n=42' });
  expect(loaded).not.toHaveProperty('charts');

  // A refused execution reads the definition once, so the page still shows what it could not run.
  const refused = bffSession((method) => (method === 'POST' ? Response.json({ code: 'WYRD_SPEC_400_VALIDATION', title: 'bad', status: 400 }, { status: 400 }) : Response.json(BOARD)));
  const shown = await loadDashboard({ locals: { browserSession: refused.session }, params: { id: 'board-1' }, url, request: new Request(url), untrack: (read: () => unknown) => read() } as never);
  expect(refused.calls.map(([method, path]) => `${method} ${path}`)).toEqual(['POST /analytics/dashboards/board-1/execute', 'GET /analytics/assets/board-1']);
  expect(shown).toMatchObject({ asset: BOARD, execution: { problem: { code: 'WYRD_SPEC_400_VALIDATION' } } });
});

test('the dashboard library reads one page per request and names the next', async () => {
  const { calls, session } = bffSession(() => Response.json({ assets: [], next_cursor: 'c1' }));
  const url = new URL('http://ui.test/t/acme/observe/dashboards?archived=1&after=c0');
  expect(await loadDashboards({ locals: { browserSession: session }, url } as never)).toMatchObject({ next: 'c1' });
  expect(calls).toEqual([['GET', '/analytics/assets?kind=dashboard&include_archived=true&after=c0', undefined]]);
});

test('the Share drawer and the chart picker read one page per request, forwarding its cursor', async () => {
  for (const [read, path, expected] of [
    [readDashboardAccess, 'board-1/access', 'GET /analytics/assets/board-1/access'],
    [readDashboardAccess, 'board-1/access?after=b100', 'GET /analytics/assets/board-1/access?after=b100'],
    [readPickerCharts, 'charts', 'GET /analytics/assets?kind=chart'],
    [readPickerCharts, 'charts?after=c100', 'GET /analytics/assets?kind=chart&after=c100']
  ] as const) {
    const { calls, session } = bffSession(() => Response.json({ maintainer: 'p1', grants: [], assets: [], next_cursor: 'n' }));
    const url = new URL(`http://ui.test/t/acme/observe/dashboards/${path}`);
    const response = await read({ locals: { browserSession: session }, params: { id: 'board-1' }, url, request: new Request(url) } as never);
    expect(await response.json()).toMatchObject({ next_cursor: 'n' });
    expect(calls.map(([method, called]) => `${method} ${called}`)).toEqual([expected]);
  }
});

test('saving and archiving a dashboard each make one call', async () => {
  for (const [action, form, expected] of [
    ['save', { base_revision: '2', title: 'Board', definition: JSON.stringify(BOARD.definition.spec) }, 'PUT /analytics/assets/board-1'],
    ['archive', {}, 'POST /analytics/assets/board-1/archive']
  ] as const) {
    const { calls, session } = bffSession(() => Response.json(BOARD));
    const body = new FormData();
    for (const [name, value] of Object.entries(form)) body.set(name, value);
    const url = new URL(`http://ui.test/t/acme/observe/dashboards/board-1?/${action}`);
    const event = { locals: { browserSession: session }, params: { id: 'board-1' }, url, request: new Request(url, { method: 'POST', body }) };
    expect(await dashboardActions[action](event as never)).toMatchObject({ done: expect.any(String) });
    expect(calls.map(([method, path]) => `${method} ${path}`)).toEqual([expected]);
  }
});

test('a grant and a revoke each make one call and answer the access list it returned', async () => {
  const access = { maintainer: 'p1', grants: [] };
  for (const [action, form, expected] of [
    ['grant', { kind: 'user', subject: 'u1', level: 'read' }, 'POST /analytics/assets/board-1/access'],
    ['revoke', { binding_id: 'b1' }, 'DELETE /analytics/assets/board-1/access/b1']
  ] as const) {
    const { calls, session } = bffSession(() => Response.json(access));
    const body = new FormData();
    for (const [name, value] of Object.entries(form)) body.set(name, value);
    const url = new URL(`http://ui.test/t/acme/observe/dashboards/board-1?/${action}`);
    const event = { locals: { browserSession: session }, params: { id: 'board-1' }, url, request: new Request(url, { method: 'POST', body }) };
    expect(await dashboardActions[action](event as never)).toMatchObject({ access });
    expect(calls.map(([method, path]) => `${method} ${path}`)).toEqual([expected]);
  }
});

test('saving a Service chart is one create that places it on the family dashboard', async () => {
  const { calls, session } = bffSession(() => Response.json({ summary: { id: 'chart-1' }, revision: 1, title: 'Errors' }));
  const body = new FormData();
  for (const [name, value] of Object.entries({ service: 'checkout', title: 'Errors', sql: 'SELECT 1 AS n', type: 'stat', y: 'n' })) body.set(name, value);
  const url = new URL('http://ui.test/t/acme/cards/detail?/chart');
  const event = { locals: { browserSession: session }, url, request: new Request(url, { method: 'POST', body }) };
  expect(await cardDetailActions.chart(event as never)).toMatchObject({ done: 'Saved “Errors” to the checkout family.' });
  expect(calls).toHaveLength(1);
  expect(calls[0]).toMatchObject(['POST', '/analytics/assets', { association: { service_family: { name: 'checkout' } }, place_on_family_dashboard: true }]);
});

test('a Service Charts tab runs its starters only while the family has no saved layout, and a removal saves the layout without it', async () => {
  const charts = new URL(`http://ui.test/t/acme/cards/detail?${new URLSearchParams({ ...SERVICE, tab: 'charts' })}`);
  const open = async (family: unknown) => {
    host.executor = fixtureExecutor;
    const { calls, session } = bffSession(() => Response.json({ range: RANGE, bucket: '5 minutes', panels: [], family }));
    const loaded = (await loadCardDetail({ locals: { browserSession: { ...session, client: () => ({}) } }, url: charts, request: new Request(charts) } as never)) as { charts: Record<string, unknown> };
    return { calls, loaded: loaded.charts };
  };
  // No saved layout: the family lookup with the declared charts, then the four starters, both in the family of the recorded name.
  const unsaved = await open(null);
  expect(unsaved.calls.map(([method, path]) => `${method} ${path}`)).toEqual(['POST /analytics/dashboards/execute', 'POST /analytics/dashboards/execute']);
  for (const [, , body] of unsaved.calls) expect(body).toMatchObject({ family: true, selections: { range: { last: '24h' }, service: SERVICE.name } });
  for (const [, , body] of unsaved.calls) expect(body).not.toHaveProperty('selections.scope');
  expect((unsaved.calls[1][2] as { definition: { panels: { id: string }[] } }).definition.panels.map((panel) => panel.id)).toEqual(['operations', 'errors', 'duration', 'verification']);
  // A saved layout, empty included, replaces the starters: one execution and they never run.
  const saved = await open({ asset: { ...BOARD, definition: { kind: 'dashboard', spec: { default_range: { last: '24h' }, panels: [] } } }, panels: [] });
  expect(saved.calls).toHaveLength(1);
  expect(saved.loaded).toHaveProperty('family');
  expect(saved.loaded).not.toHaveProperty('starters');

  const submit = async (action: 'layout' | 'chart', form: Record<string, string>) => {
    const { calls, session } = bffSession(() => Response.json({ summary: { id: 'asset-1' }, revision: 1, title: 'Errors' }));
    const body = new FormData();
    for (const [name, value] of Object.entries(form)) body.set(name, value);
    const url = new URL(`http://ui.test/t/acme/cards/detail?/${action}`);
    await cardDetailActions[action]({ locals: { browserSession: session }, url, request: new Request(url, { method: 'POST', body }) } as never);
    return calls;
  };
  const definition = JSON.stringify({ default_range: { last: '24h' }, panels: [] });
  // The family's first removal creates its associated dashboard; a later one revises it on the revision shown.
  expect(await submit('layout', { service: 'checkout', removed: 'Errors', definition })).toEqual([
    ['POST', '/analytics/assets', { title: 'checkout charts', definition: { kind: 'dashboard', spec: JSON.parse(definition) }, association: { service_family: { name: 'checkout' } } }]
  ]);
  expect(await submit('layout', { service: 'checkout', removed: 'Errors', definition, dashboard: 'board-1', base_revision: '3', title: 'checkout charts' })).toEqual([
    ['PUT', '/analytics/assets/board-1', { base_revision: 3, title: 'checkout charts', definition: { kind: 'dashboard', spec: JSON.parse(definition) } }]
  ]);
  // A new chart while the starters show saves them first, so it joins them rather than replacing them.
  const added = await submit('chart', { service: 'checkout', title: 'Errors', sql: 'SELECT 1 AS n', type: 'stat', y: 'n', starters: definition });
  expect(added.map(([method, path, body]) => [method, path, (body as { association?: unknown }).association])).toEqual([
    ['POST', '/analytics/assets', { service_family: { name: 'checkout' } }],
    ['POST', '/analytics/assets', { service_family: { name: 'checkout' } }]
  ]);
});

test('editing a declared chart reads the Card once, declares once and stages its file without blocking', async () => {
  const { Cards } = await import('wyrd-ai');
  const { access, readFile } = await import('node:fs/promises');
  const declared: unknown[] = [];
  const get = vi.fn(async () => ({ metadata: { name: 'checkout', version: '1.2.0' }, spec: { charts: [{ name: 'errors', title: 'Errors', chart: { visualization: { type: 'stat', y: 'n' }, query: { inline: { sql: 'SELECT 1 AS n' } } } }] } }));
  let staged = '';
  const declareFromPath = vi.fn(async (file: string) => {
    staged = file;
    declared.push(JSON.parse(await readFile(file, 'utf8')));
  });
  const connect = vi.spyOn(Cards, 'connect').mockResolvedValue({ get, declareFromPath } as never);
  try {
    const body = new FormData();
    for (const [name, value] of Object.entries({ name: 'checkout', version: '1.2.0', index: '0', title: 'Failures', sql: 'SELECT 2 AS n', type: 'stat', y: 'n' })) body.set(name, value);
    const url = new URL('http://ui.test/t/acme/cards/detail?/declare');
    const event = { locals: { browserSession: { client: () => ({}) } }, url, request: new Request(url, { method: 'POST', body }) };
    await expect(cardDetailActions.declare(event as never)).rejects.toMatchObject({ status: 303, location: '/t/acme/cards/detail?kind=Service&name=checkout&version=1.3.0&tab=charts' });
    expect(get).toHaveBeenCalledTimes(1);
    expect(declareFromPath).toHaveBeenCalledTimes(1);
    expect(declared).toMatchObject([{ kind: 'Service', metadata: { name: 'checkout', version: '1.3.0' }, spec: { charts: [{ title: 'Failures', chart: { query: { inline: { sql: 'SELECT 2 AS n' } } } }] } }]);
    await expect(access(staged)).rejects.toMatchObject({ code: 'ENOENT' });
  } finally {
    connect.mockRestore();
  }
});
