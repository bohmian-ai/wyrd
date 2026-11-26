/**
 * The Query workbench host's state and reads. The SQL, its binds, range,
 * row limit, view and profiled request live in the URL so a shared link or
 * reload opens the same work; this module reads and writes that state, plans
 * the page load's reads and the one bounded query a Run sends.
 *
 * Opening the page never runs SQL: it lists the authorized tables, describes
 * only the table the SQL reads, and reopens a retained profile when the URL
 * names one, all in one concurrent batch. Run sends exactly one profiled
 * query, and the Profile view reads that run's own terminal profile.
 *
 * Save stores the work as a shared saved query or chart, and `asset=` in the
 * URL reopens it: range-following binds keep their range roles and every
 * other bind is a typed variable with its value as the default.
 */
import type { AnalyticsAsset, AnalyticsDefinition } from 'wyrd-ai';
import type { PickedRange } from './TimePicker.svelte';
import {
  bucketFor,
  resolveRange,
  wyrdProblem,
  type Executor,
  type Problem,
  type QueryParam,
  type QueryProfileHistoryEntry,
  type TableDescriptionWire,
  type TableListing,
  type WireRequest,
  type WireResult
} from 'wyrd-ai-ui/loaders';

/** Row limits Limit offers, as the query's `max_rows`. */
export const LIMITS = [100, 1000, 10000] as const;
/** The views over one bounded result. */
export const VIEWS = ['table', 'chart', 'details', 'profile'] as const;
export type QueryView = (typeof VIEWS)[number];
/** Relative ranges the time picker offers. */
export const PRESETS = ['15m', '1h', '6h', '24h', '7d'] as const;

/** A chart definition the builder starts from: only `ChartInputSchema` fields. */
export interface ExampleChart {
  readonly type: 'timeseries' | 'bar' | 'stat' | 'table';
  readonly x?: string;
  readonly y?: readonly string[];
  readonly series?: string;
  readonly unit?: string;
}

/** What the chart builder edits: the chart's type, axes, unit and title. */
export type ChartSettings = { type: ExampleChart['type']; x?: string; y: string[]; series?: string; unit: string; title: string };

/** One example query: the SQL, the tables it reads and the chart it suggests. */
export interface Example {
  readonly id: string;
  readonly title: string;
  readonly tables: string;
  readonly sql: string;
  readonly chart: ExampleChart;
}

const RANGE_WHERE = `WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)
  AND start_time_unix_nano <  CAST($2 AS TIMESTAMP)`;

/** Example analytics over `bifrost.traces.spans`; `$1`/`$2` bind the range and `$3` its bucket. */
export const EXAMPLES: readonly Example[] = [
  {
    id: 'by-service',
    title: 'Latency and errors by service',
    tables: 'traces.spans',
    sql: `SELECT service_name,
       count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms
FROM bifrost.traces.spans
${RANGE_WHERE}
GROUP BY service_name
ORDER BY errors DESC`,
    chart: { type: 'bar', x: 'service_name', y: ['p95_ms'], unit: 'ms' }
  },
  {
    id: 'over-time',
    title: 'p95 latency over time',
    tables: 'traces.spans',
    sql: `SELECT date_bin(CAST($3 AS INTERVAL), start_time_unix_nano) AS bucket,
       service_name,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms
FROM bifrost.traces.spans
${RANGE_WHERE}
GROUP BY 1, 2
ORDER BY 1, 2`,
    chart: { type: 'timeseries', x: 'bucket', y: ['p95_ms'], series: 'service_name', unit: 'ms' }
  },
  {
    id: 'tokens',
    title: 'Token usage by model',
    tables: 'traces.spans',
    sql: `SELECT gen_ai_request_model,
       sum(gen_ai_usage_input_tokens) AS input_tokens,
       sum(gen_ai_usage_output_tokens) AS output_tokens
FROM bifrost.traces.spans
${RANGE_WHERE}
  AND gen_ai_operation_name IS NOT NULL
GROUP BY gen_ai_request_model
ORDER BY input_tokens DESC`,
    chart: { type: 'bar', x: 'gen_ai_request_model', y: ['input_tokens'], unit: 'tokens' }
  }
];

/** The workbench state; every field round-trips through the URL. */
export interface QueryState {
  /** The SQL to show: handed off or edited, else the example's. */
  readonly sql: string;
  /** The example the SQL came from, when it is one. */
  readonly example?: Example;
  /** Exact binds; `ranged` when `$1`/`$2` (and a `$3` bucket) follow the range. */
  readonly params: readonly QueryParam[];
  readonly ranged: boolean;
  readonly range: PickedRange;
  readonly limit: (typeof LIMITS)[number];
  readonly view: QueryView;
  /** The profiled request the Profile view reopens from history. */
  readonly request?: string;
  /** A same-origin page the handoff returns to. */
  readonly back?: string;
  /** The exact Service version whose population every scan of a Run keeps, when one handed the query off. */
  readonly service?: string;
  /** The saved query or chart this work was reopened from or saved as. */
  readonly asset?: string;
}

const PARAM = (value: unknown): value is QueryParam => value === null || ['string', 'number', 'boolean'].includes(typeof value);
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** The highest `$n` the SQL references. */
export function bindCount(sql: string): number {
  return Math.max(0, ...Array.from(sql.matchAll(/\$(\d+)(?!\d)/g), (match) => Number(match[1])));
}

/**
 * `params` with `$1`/`$2` bound to `range` resolved at `now`, and `$3` to its
 * bucket when the SQL references it; positions past the SQL's last bind are
 * dropped and missing ones read as null.
 */
export function rangeBinds(sql: string, params: readonly QueryParam[], range: PickedRange, now = Date.now()): QueryParam[] {
  const bounds = resolveRange(range, now);
  const count = bindCount(sql);
  const next = Array.from({ length: count }, (_, at) => params[at] ?? null);
  if (count >= 1) next[0] = bounds.from;
  if (count >= 2) next[1] = bounds.to;
  if (count >= 3) next[2] = bucketFor(bounds);
  return next;
}

/** An ISO-8601 UTC instant, as range binds are written. */
const ISO = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z$/;

/** Read the workbench state from `url`; anything malformed falls back to its default. */
export function readQuery(url: URL, now = Date.now()): QueryState {
  const search = url.searchParams;
  const from = search.get('from');
  const to = search.get('to');
  const last = search.get('last');
  const range: PickedRange =
    from && to && !Number.isNaN(Date.parse(from)) && Date.parse(from) < Date.parse(to)
      ? { from, to }
      : last && /^[1-9]\d{0,4}[mhd]$/.test(last)
        ? { last }
        : { last: '6h' };
  const authored = search.get('sql');
  const example = authored ? undefined : (EXAMPLES.find((each) => each.id === search.get('q')) ?? EXAMPLES[0]);
  const sql = authored ?? example!.sql;
  let params: QueryParam[] | undefined;
  try {
    const parsed: unknown = JSON.parse(search.get('params') ?? 'null');
    if (Array.isArray(parsed) && parsed.every(PARAM)) params = parsed;
  } catch {
    // Malformed binds fall back to the range's.
  }
  // Authored SQL whose binds follow the range says so; its $1/$2 (and $3) resolve from the range again.
  const following = params === undefined || search.get('ranged') === '1';
  // Handed-off binds carry their own range as $1/$2; the picker shows that range, not a default it never applied.
  const [lower, upper] = params ?? [];
  const bound = !following && !search.has('from') && !search.has('last') && typeof lower === 'string' && typeof upper === 'string' && ISO.test(lower) && ISO.test(upper) && Date.parse(lower) < Date.parse(upper);
  const limit = LIMITS.find((each) => String(each) === search.get('limit')) ?? 1000;
  const view = VIEWS.find((each) => each === search.get('view')) ?? 'table';
  const request = search.get('request') ?? undefined;
  const back = search.get('back') ?? undefined;
  const service = search.get('service_uid') ?? undefined;
  const asset = search.get('asset') ?? undefined;
  return {
    sql,
    example,
    params: following ? rangeBinds(sql, params ?? [], range, now) : params!,
    ranged: following,
    range: bound ? { from: lower, to: upper } : range,
    limit,
    view,
    request: request && UUID.test(request) ? request : undefined,
    back: back?.startsWith('/t/') && !back.startsWith('//') ? back : undefined,
    service: service && UUID.test(service) ? service : undefined,
    asset: asset && UUID.test(asset) ? asset : undefined
  };
}

/** The URL search for `state`: defaults are omitted, and an example's binds follow its range. */
export function writeQuery(state: QueryState): URLSearchParams {
  const search = new URLSearchParams();
  if (state.example && state.sql === state.example.sql) {
    if (state.example !== EXAMPLES[0]) search.set('q', state.example.id);
  } else search.set('sql', state.sql);
  if (!state.ranged || !(state.example && state.sql === state.example.sql)) {
    search.set('params', JSON.stringify(state.params));
    if (state.ranged) search.set('ranged', '1');
  }
  if ('from' in state.range) {
    search.set('from', state.range.from);
    search.set('to', state.range.to);
  } else if (state.range.last !== '6h') search.set('last', state.range.last);
  if (state.limit !== 1000) search.set('limit', String(state.limit));
  if (state.view !== 'table') search.set('view', state.view);
  if (state.request) search.set('request', state.request);
  if (state.back) search.set('back', state.back);
  if (state.service) search.set('service_uid', state.service);
  if (state.asset) search.set('asset', state.asset);
  return search;
}

type QuerySpec = Extract<AnalyticsDefinition, { kind: 'query' }>['spec'];
type ChartSpec = Extract<AnalyticsDefinition, { kind: 'chart' }>['spec'];

/** `$n`'s bind as a typed variable of a saved or draft query, its value the default. */
export const variable = (value: QueryParam, index: number) => ({
  binding: 'variable' as const,
  name: `p${index + 1}`,
  value_type: typeof value === 'boolean' ? ('boolean' as const) : typeof value === 'number' ? (Number.isInteger(value) ? ('integer' as const) : ('float' as const)) : ('string' as const),
  default: value
});

const ROLES = ['range_start', 'range_end', 'bucket'] as const;

/** The saved query for this work: a range-following `$1`/`$2`/`$3` keeps its role, every other bind is a variable. */
export function queryDefinition(sql: string, params: readonly QueryParam[], ranged: boolean): QuerySpec {
  return { sql, parameters: Array.from({ length: bindCount(sql) }, (_, at) => (ranged && at < ROLES.length ? { binding: ROLES[at] } : variable(params[at] ?? null, at))) };
}

/** The saved chart for these settings, carrying its query inline. */
export function chartDefinition(chart: ChartSettings, query: QuerySpec): ChartSpec {
  const visualization =
    chart.type === 'timeseries'
      ? { type: 'timeseries' as const, x: chart.x ?? '', y: chart.y, ...(chart.series ? { series: chart.series } : {}) }
      : chart.type === 'bar'
        ? { type: 'bar' as const, x: chart.x ?? '', y: chart.y }
        : chart.type === 'stat'
          ? { type: 'stat' as const, ...(chart.y[0] ? { y: chart.y[0] } : {}) }
          : { type: 'table' as const };
  return { visualization, ...(chart.unit ? { unit: chart.unit } : {}), query: { inline: query } };
}

/** A saved query or chart as the workbench reopens it. */
export interface Reopened {
  readonly id: string;
  readonly kind: 'query' | 'chart';
  readonly revision: number;
  readonly title: string;
  readonly sql: string;
  /** Variable defaults by position; range roles read null until the page's range binds them. */
  readonly params: readonly QueryParam[];
  readonly ranged: boolean;
  readonly chart?: ChartSettings;
}

/** `asset` reopened over `query`, the chart's own query or the revision it references. */
export function reopened(asset: AnalyticsAsset, query: QuerySpec): Reopened {
  const parameters = query.parameters ?? [];
  const ranged = parameters[0]?.binding === 'range_start' && parameters[1]?.binding === 'range_end';
  const params = parameters.map((each) => (each.binding === 'variable' ? (each.default ?? null) : null));
  const base = { id: asset.summary.id, revision: asset.revision, title: asset.title, sql: query.sql, params, ranged };
  if (asset.definition.kind !== 'chart') return { ...base, kind: 'query' };
  const { visualization: shown, unit } = asset.definition.spec;
  const chart: ChartSettings =
    shown.type === 'timeseries'
      ? { type: 'timeseries', x: shown.x, y: [...shown.y], series: shown.series ?? undefined, unit: unit ?? '', title: asset.title }
      : shown.type === 'bar'
        ? { type: 'bar', x: shown.x, y: [...shown.y], unit: unit ?? '', title: asset.title }
        : shown.type === 'stat'
          ? { type: 'stat', y: shown.y ? [shown.y] : [], unit: unit ?? '', title: asset.title }
          : { type: 'table', y: [], unit: unit ?? '', title: asset.title };
  return { ...base, kind: 'chart', chart };
}

/** The `bifrost.<namespace>.<table>` the SQL reads first, as listed. */
export function queriedTable(sql: string): { readonly namespace: string; readonly name: string } | undefined {
  const match = /\bFROM\s+(bifrost\.\w+)\.(\w+)/i.exec(sql);
  return match ? { namespace: match[1].toLowerCase(), name: match[2].toLowerCase() } : undefined;
}

/** What opening the page read: the tables, the queried table's columns and the reopened profile. */
export interface Workbench {
  readonly tables: WireResult<{ op: 'bifrost.list_tables' }>;
  readonly described?: { readonly key: string; readonly result: WireResult<{ op: 'bifrost.describe_table'; namespace: string; name: string }> };
  readonly history?: WireResult<{ op: 'bifrost.query_profile'; request_id: string }>;
}

/** Tables the schema browser shows per page; it reads one more to learn whether another page exists. */
export const TABLE_PAGE = 100;

/** One page of the table listing: `prefix` narrows by `namespace.name`, `after` continues from the last name shown. */
export function tablePage(prefix = '', after = ''): WireRequest & { op: 'bifrost.list_tables' } {
  return { op: 'bifrost.list_tables', ...(prefix ? { prefix } : {}), ...(after ? { after } : {}), limit: TABLE_PAGE + 1 };
}

/** The page load's reads, in one concurrent batch: never the SQL itself. */
export function workbenchReads(state: QueryState): WireRequest[] {
  const table = queriedTable(state.sql);
  return [
    tablePage(),
    ...(table ? [{ op: 'bifrost.describe_table' as const, ...table }] : []),
    ...(state.request ? [{ op: 'bifrost.query_profile' as const, request_id: state.request }] : [])
  ];
}

/**
 * Read what the page opens with as one batch. When `opening` still restores
 * the SQL (a saved query reopening), the table list and profile start at once
 * and only the queried table's describe waits for that SQL.
 */
export async function loadWorkbench(executor: Executor, state: QueryState, signal?: AbortSignal, opening?: Promise<QueryState>): Promise<Workbench> {
  const reads = workbenchReads(opening ? { ...state, sql: '' } : state);
  const describing = opening?.then(async (opened) => {
    const table = queriedTable(opened.sql);
    return table && { key: `${table.namespace}.${table.name}`, result: (await executor.run([{ op: 'bifrost.describe_table', ...table }], signal))[0] as never };
  });
  const [results, late] = await Promise.all([executor.run(reads, signal), describing]);
  const table = queriedTable(state.sql);
  const at = (op: WireRequest['op']) => results[reads.findIndex((read) => read.op === op)];
  const described = opening ? late || undefined : table && { key: `${table.namespace}.${table.name}`, result: at('bifrost.describe_table') as never };
  return {
    tables: results[0] as Workbench['tables'],
    ...(described ? { described } : {}),
    ...(state.request ? { history: at('bifrost.query_profile') as Workbench['history'] } : {})
  };
}

/** A Run as the form submits it. */
export interface RunForm {
  readonly sql: string;
  readonly params: readonly QueryParam[];
  readonly limit: number;
}

/** Read a submitted Run; a refusal names the malformed field. */
export function readRun(form: FormData): RunForm | Problem {
  const sql = String(form.get('sql') ?? '');
  if (!sql.trim()) return wyrdProblem('validation', 'sql is required');
  let params: unknown;
  try {
    params = JSON.parse(String(form.get('params') ?? '[]'));
  } catch {
    return wyrdProblem('validation', 'params must be a JSON array');
  }
  if (!Array.isArray(params) || !params.every(PARAM)) return wyrdProblem('validation', 'params must be a JSON array of strings, numbers, booleans or nulls');
  const limit = LIMITS.find((each) => String(each) === form.get('limit'));
  if (!limit) return wyrdProblem('validation', `limit must be one of ${LIMITS.join(', ')}`);
  return { sql, params, limit };
}

/** The one read a Run sends: the SQL, which the server itself stops at `limit` rows, profiled, under the server's deadline. */
export function runRequest(run: RunForm): WireRequest & { op: 'bifrost.query' } {
  return { op: 'bifrost.query', sql: run.sql, params: run.params, row_limit: run.limit, max_rows: run.limit, profile: true };
}

/** One table description as the schema browser lists it: the table's own fields, then the Wyrd envelope. */
export interface DescribedColumns {
  readonly fields: readonly (readonly [name: string, type: string, full: string])[];
  readonly envelope: readonly (readonly [name: string, type: string, full: string])[];
}

/** An Arrow logical type as one word; `FixedSizeBinary` reads as `Binary(len)`, the full type is its title. */
export function typeName(type: TableDescriptionWire['user_fields'][number]['data_type']): readonly [short: string, full: string] {
  if (typeof type === 'string') return [type, type];
  const [key] = Object.keys(type);
  const value: unknown = Object.values(type)[0];
  const len = typeof value === 'number' ? value : (value as { len?: unknown } | null)?.len;
  return [key === 'FixedSizeBinary' ? `Binary${typeof len === 'number' ? `(${len})` : ''}` : key, `${key}${JSON.stringify(value)}`];
}

/** The columns of one described table. */
export function describedColumns(table: TableDescriptionWire): DescribedColumns {
  const row = (field: TableDescriptionWire['user_fields'][number]) => [field.name, ...typeName(field.data_type)] as const;
  return { fields: table.user_fields.map(row), envelope: table.envelope_fields.map(row) };
}

/** Listed tables grouped by namespace, in listed order. */
export function namespaces(tables: TableListing['tables']): { readonly namespace: string; readonly tables: readonly string[] }[] {
  const grouped = new Map<string, string[]>();
  for (const { namespace, name } of tables) {
    const names = grouped.get(namespace);
    if (names) names.push(name);
    else grouped.set(namespace, [name]);
  }
  return [...grouped].map(([namespace, tables]) => ({ namespace, tables }));
}

/** One read page as the schema browser shows it: at most `TABLE_PAGE` tables, and whether the server holds more. */
export function shownPage(listing: TableListing): { readonly tables: TableListing['tables']; readonly more: boolean } {
  return { tables: listing.tables.slice(0, TABLE_PAGE), more: listing.tables.length > TABLE_PAGE };
}

/** The reopened profile, or its refusal. */
export type ProfileHistory = WireResult<{ op: 'bifrost.query_profile'; request_id: string }>;
export type { QueryProfileHistoryEntry };
