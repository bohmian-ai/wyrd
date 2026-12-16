/**
 * The Observe host's navigation state. Everything an investigation needs to
 * survive reload, Back or a shared link lives in the URL; this module reads
 * it, writes it, names the shared loader inputs the server loads run, and
 * maps each component intent to the next URL.
 */
import type { CreateAnalyticsAssetRequest } from 'wyrd-ai';
import type { ActionIntent, QueryParam } from 'wyrd-ai-ui';
import {
  MAX_GROUP_KEYS,
  HISTOGRAM_VIEWS,
  METRIC_AGGREGATIONS,
  SIGNALS,
  overviewQueries,
  signalColumns,
  sortColumns,
  resolveRange,
  type AbsoluteRange,
  type HistogramView,
  type ListSort,
  type MetricAggregation,
  type MetricInput,
  type Range
} from 'wyrd-ai-ui/loaders';

/** The Observe signals the host offers. */
export const OBSERVE_SIGNALS = ['traces', 'logs', 'metrics'] as const;
/** Relative ranges the time picker offers. */
export const PRESETS = ['5m', '15m', '30m', '1h', '6h', '24h', '7d', '30d'] as const;
/** The search params that name the open record; the list loads never read them. */
export const DETAIL_PARAMS = ['trace', 'span', 'log'] as const;

/** One applied WHERE clause, as the shared `where` input reads it. */
export interface HostFilter {
  readonly column: string;
  readonly value: QueryParam;
  readonly not?: boolean;
}

/** One log record's exact identity. */
export interface HostLogKey {
  readonly time_unix_nano: string;
  readonly wyrd_row_id: string;
}

/** The whole investigation state; every field round-trips through the URL. */
export interface ObserveState {
  readonly signal: (typeof OBSERVE_SIGNALS)[number];
  readonly mode: 'traces' | 'spans';
  /** The relative preset; with `from`/`to` it is the range a zoom resets to. */
  readonly last: string;
  /** An absolute range, custom or zoomed, applied over the preset. */
  readonly from?: string;
  readonly to?: string;
  /**
   * The instant a relative range ended when its list was read. Paging,
   * sorting, grouping and columns keep it, so one population is counted
   * over one window; another population, or a Live refresh, resolves anew.
   */
  readonly at?: string;
  /** The zone instants are shown and typed in. */
  readonly tz: 'utc' | 'local';
  readonly where: readonly HostFilter[];
  /** The applied, server-normalized predicate; blank applies none. */
  readonly where_sql: string;
  readonly group?: string;
  readonly live: boolean;
  /** The list columns the reader chose; absent shows the signal's defaults. */
  readonly columns?: readonly string[];
  /** The list's server order; absent, newest first. */
  readonly sort?: ListSort;
  /** The list page: after or before one row's cursor values; absent, the first page. */
  readonly page?: { readonly after: readonly QueryParam[] } | { readonly before: readonly QueryParam[] };
  /** The metric aggregation across series, replacing the default; the group keys; every series apart instead. */
  readonly agg?: MetricAggregation;
  readonly by?: readonly string[];
  readonly apart?: boolean;
  /** A histogram's selected view; absent, Percentiles. */
  readonly view?: HistogramView;
  /** Metrics' recorded-points inspector is open; only then is the points list read. */
  readonly points?: boolean;
  readonly trace?: string;
  readonly span?: string;
  readonly log?: HostLogKey;
}

/** Search params, or the subset of them a load may depend on. */
type Params = Pick<URLSearchParams, 'get'>;

/** Parse `text` as JSON, or `undefined` when it is absent or malformed. */
function json(text: string | null): unknown {
  if (text === null) return undefined;
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

/** Facets each signal's rail counts. */
export const FACETS = {
  traces: ['service_name', 'name', 'status_code', 'http_response_status_code', 'gen_ai_operation_name'],
  spans: ['service_name', 'name', 'kind', 'status_code', 'http_response_status_code'],
  logs: ['severity_text', 'service_name', 'event_name', 'exception_type'],
  metrics: ['service_name', 'subject_card_uid']
} as const;

/**
 * Read the state from search params. Unknown or malformed values fall back to
 * the defaults (Traces, last hour, UTC); panel schemas validate everything else.
 */
export function readState(params: Params): ObserveState {
  const signal = OBSERVE_SIGNALS.find((each) => each === params.get('signal')) ?? 'traces';
  const where = json(params.get('where'));
  const columns = json(params.get('columns'));
  const log = json(params.get('log'));
  const from = params.get('from') ?? undefined;
  const to = params.get('to') ?? undefined;
  const absolute = from !== undefined && to !== undefined;
  const agg = METRIC_AGGREGATIONS.find((each) => each === params.get('agg'));
  const [column, direction] = (params.get('sort') ?? '').split(':');
  const after = json(params.get('after'));
  const before = json(params.get('before'));
  const by = json(params.get('by'));
  const at = params.get('at');
  return {
    signal,
    mode: params.get('mode') === 'spans' ? 'spans' : 'traces',
    last: params.get('last') ?? '1h',
    from: absolute ? from : undefined,
    to: absolute ? to : undefined,
    at: !absolute && at !== null && !Number.isNaN(Date.parse(at)) ? new Date(at).toISOString() : undefined,
    tz: params.get('tz') === 'local' ? 'local' : 'utc',
    where: Array.isArray(where) ? (where as HostFilter[]) : [],
    where_sql: params.get('where_sql') ?? '',
    group: params.get('group') ?? undefined,
    live: params.get('live') === '1',
    columns: Array.isArray(columns) && columns.every((each) => typeof each === 'string') ? columns : undefined,
    sort: column && (direction === 'asc' || direction === 'desc') ? { column, desc: direction === 'desc' } : undefined,
    page: Array.isArray(after) ? { after } : Array.isArray(before) ? { before } : undefined,
    agg,
    by: Array.isArray(by) && by.every((each) => typeof each === 'string') && by.length ? by : undefined,
    apart: params.get('apart') === '1',
    view: HISTOGRAM_VIEWS.find((each) => each !== 'percentiles' && each === params.get('view')),
    points: signal === 'metrics' && params.get('points') === '1',
    trace: params.get('trace') ?? undefined,
    span: params.get('span') ?? undefined,
    log: log && typeof log === 'object' ? (log as HostLogKey) : undefined
  };
}

/**
 * A WHERE chip's text: the column, `=` or `≠` for an exclusion, and the JSON
 * value. A malformed clause, which every panel schema refuses, shows as its
 * own JSON, so a refused URL still renders the filters it named.
 */
export function clauseLabel(clause: HostFilter): string {
  if (!isClause(clause)) return JSON.stringify(clause) ?? String(clause);
  return `${clause.column} ${clause.not ? '≠' : '='} ${JSON.stringify(clause.value)}`;
}

/**
 * The Service a list is scoped to, as a Service's Observe or Verify link
 * applies it: its one plain string equality on `service_name`. A refused URL
 * keeps its malformed clauses, so this skips any clause that is not an object.
 */
export function serviceScope(where: readonly HostFilter[]): HostFilter | undefined {
  return where.find((w) => isClause(w) && w.column === 'service_name' && !w.not && typeof w.value === 'string');
}

/** Whether a WHERE entry is a clause object; a refused URL may carry `null` or another malformed entry. */
export function isClause(clause: HostFilter): boolean {
  const each: unknown = clause;
  return typeof each === 'object' && each !== null;
}

/** Write the state as search params, omitting defaults so links stay short. */
export function writeState(state: ObserveState): URLSearchParams {
  const params = new URLSearchParams();
  if (state.signal !== 'traces') params.set('signal', state.signal);
  if (state.signal === 'traces' && state.mode === 'spans') params.set('mode', 'spans');
  if (state.last !== '1h') params.set('last', state.last);
  if (state.from !== undefined && state.to !== undefined) {
    params.set('from', state.from);
    params.set('to', state.to);
  } else if (state.at !== undefined) params.set('at', state.at);
  if (state.tz === 'local') params.set('tz', 'local');
  if (state.where.length) params.set('where', JSON.stringify(state.where));
  if (state.where_sql.trim()) params.set('where_sql', state.where_sql);
  if (state.group) params.set('group', state.group);
  if (state.live) params.set('live', '1');
  if (state.columns) params.set('columns', JSON.stringify(state.columns));
  if (state.sort) params.set('sort', `${state.sort.column}:${state.sort.desc ? 'desc' : 'asc'}`);
  if (state.page && 'after' in state.page) params.set('after', JSON.stringify(state.page.after));
  if (state.page && 'before' in state.page) params.set('before', JSON.stringify(state.page.before));
  if (state.agg) params.set('agg', state.agg);
  if (state.by?.length) params.set('by', JSON.stringify(state.by));
  if (state.apart) params.set('apart', '1');
  if (state.view) params.set('view', state.view);
  if (state.signal === 'metrics' && state.points) params.set('points', '1');
  if (state.trace) params.set('trace', state.trace);
  if (state.span) params.set('span', state.span);
  if (state.log) params.set('log', JSON.stringify(state.log));
  return params;
}

/** The search params a list load may read: every param but the open record's. */
export function listParams(params: Params): Params {
  return { get: (name: string) => ((DETAIL_PARAMS as readonly string[]).includes(name) ? null : params.get(name)) };
}

/** The shared loaders' signal for this state: Traces lists roots or, in Spans mode, every span. */
export function listSignal(state: ObserveState): 'traces' | 'spans' | 'logs' | 'metrics' {
  return state.signal === 'traces' ? state.mode : state.signal;
}

/** Columns a list of the state's signal may group by: its shown columns, then its scalar filters. */
export function groupColumns(state: ObserveState): readonly string[] {
  const signal = SIGNALS[listSignal(state)];
  return [...new Set<string>([...signal.columns, ...signal.filters])];
}

/** The metric the WHERE selects: one metric's name, type and unit, and the temporality and monotonicity it records. */
export type SelectedMetric = Pick<MetricInput, 'metric' | 'type' | 'unit' | 'temporality' | 'monotonic'>;

/**
 * The metric the WHERE selects: its one `=` clause each on `metric_name`,
 * `metric_type` and `unit`, with `aggregation_temporality` and
 * `is_monotonic` where they hold one. Without a name, type and unit no
 * metric is selected.
 */
export function selectedMetric(state: ObserveState): SelectedMetric | undefined {
  const only = (column: string) => {
    const chosen = state.where.filter((each) => each.column === column && !each.not);
    return chosen.length === 1 ? chosen[0].value : undefined;
  };
  const [metric, type, unit, temporality, monotonic] = [only('metric_name'), only('metric_type'), only('unit'), only('aggregation_temporality'), only('is_monotonic')];
  if (typeof metric !== 'string' || typeof type !== 'string' || typeof unit !== 'string') return undefined;
  return { metric, type, unit, ...(typeof temporality === 'number' ? { temporality } : {}), ...(typeof monotonic === 'boolean' ? { monotonic } : {}) };
}

/** The applied range resolved to instants: a relative range ends at `at` when the state pins one, else now. */
export function stateRange(state: ObserveState, applied: Range): AbsoluteRange {
  return resolveRange(applied, state.at === undefined ? undefined : Date.parse(state.at));
}

/** The applied range: the absolute bounds, else the relative preset. */
export function appliedRange(state: ObserveState): { from: string; to: string } | { last: string } {
  return state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last };
}

/** The applied WHERE and predicate every read of the main view shares. */
function filter(state: ObserveState) {
  return { where: state.where, ...(state.where_sql.trim() ? { where_sql: state.where_sql } : {}) };
}

/**
 * The shared loader inputs of the main view: facets and the list for every
 * signal, and the selected metric's series. Every one reads the same range,
 * WHERE and predicate.
 */
export function listInputs(state: ObserveState) {
  const signal = listSignal(state);
  const group = state.group && groupColumns(state).includes(state.group) ? state.group : undefined;
  const offered = signalColumns(signal);
  const chosen = state.columns?.filter((column) => offered.includes(column));
  const columns = chosen?.length ? chosen : undefined;
  const metric = state.signal === 'metrics' ? selectedMetric(state) : undefined;
  const sort = state.sort && sortColumns(signal).includes(state.sort.column) ? state.sort : undefined;
  const by = state.by?.slice(0, MAX_GROUP_KEYS);
  const series: MetricInput | undefined = metric
    ? {
        ...metric,
        ...filter(state),
        ...(state.apart ? { apart: true } : { ...(state.agg && metric.type !== 'histogram' ? { aggregation: state.agg } : {}), ...(by?.length ? { by } : {}) }),
        ...(state.view && metric.type === 'histogram' ? { view: state.view } : {})
      }
    : undefined;
  return {
    filter: filter(state),
    facets: { signal, facets: [...FACETS[signal]], ...filter(state) },
    list: {
      signal,
      ...filter(state),
      ...(group && !(columns ?? (SIGNALS[signal].columns as readonly string[])).includes(group) ? { columns: [...(columns ?? SIGNALS[signal].columns), group] } : columns ? { columns } : {}),
      ...(group ? { groupBy: group } : {}),
      ...(sort ? { sort } : {}),
      ...(sort || !state.sort ? (state.page ?? {}) : {}),
      ...(state.live ? { live: true } : {})
    },
    series
  };
}

/**
 * `next`, back on the list's first page when it reads another list than
 * `state`: another signal, mode, range, WHERE, predicate or sort. Another
 * population also drops the pinned window, so its relative range resolves anew.
 */
export function moved(state: ObserveState, next: ObserveState): ObserveState {
  const list = (each: ObserveState) => JSON.stringify([listSignal(each), each.last, each.from, each.to, each.where, each.where_sql, each.sort]);
  const counted = (each: ObserveState) => writeState(population(each)).toString();
  const windowed = counted(state) === counted(next) ? next : { ...next, at: undefined };
  return list(state) === list(next) ? windowed : { ...windowed, page: undefined };
}

/** The state with nothing open in the drawer. */
export function closed(state: ObserveState): ObserveState {
  return { ...state, trace: undefined, span: undefined, log: undefined };
}

/**
 * The population the supporting reads count: the signal and mode, the range
 * and the filters. The list's own choices (columns, order, page, grouping,
 * metric series and points), Live and the open record are cleared, so paging
 * or sorting names the same population and never reads its support again.
 */
export function population(state: ObserveState): ObserveState {
  return { ...closed(state), at: undefined, tz: 'utc', group: undefined, live: false, columns: undefined, sort: undefined, page: undefined, agg: undefined, by: undefined, apart: undefined, view: undefined, points: false };
}

/** The state over another absolute range, keeping the preset a reset returns to. */
export function zoomed(state: ObserveState, from: number, to: number): ObserveState {
  return { ...closed(state), from: new Date(from).toISOString(), to: new Date(to).toISOString() };
}

/**
 * `state` with nothing open and `clause` applied last: a clause on the same
 * column and value, included or excluded, is replaced, so a value is never
 * both kept and excluded.
 */
export function withClause(state: ObserveState, clause: HostFilter): ObserveState {
  return { ...closed(state), where: [...state.where.filter((each) => each.column !== clause.column || each.value !== clause.value), clause] };
}

/** Where an intent leads: the next Observe state, or the Query inspector's search params. */
export type HostStep = { readonly state: ObserveState } | { readonly query: URLSearchParams } | { readonly unavailable: string };

/**
 * Map one validated component intent to the next step. Filters dedupe by
 * column and value; a brush applies its range to every panel; opening a
 * record from Logs switches to its trace with the Logs state still in
 * history, so Back returns to it; a span's logs open Logs filtered to that
 * span over the same range.
 */
export function step(state: ObserveState, intent: ActionIntent, back: string): HostStep {
  const input = intent.input as Record<string, unknown>;
  switch (intent.name) {
    case 'facet.filter':
    case 'record.filter': {
      return { state: withClause(state, { column: String(input.column), value: input.value as QueryParam, ...(input.not ? { not: true } : {}) }) };
    }
    case 'chart.range':
      return { state: zoomed(state, Date.parse(String(input.from)), Date.parse(String(input.to))) };
    case 'record.open':
      if (input.log) return { state: { ...state, trace: undefined, span: undefined, log: input.log as HostLogKey } };
      return {
        state: {
          ...state,
          ...(state.signal === 'logs' ? { signal: 'traces', mode: 'traces', where: [], where_sql: '', group: undefined, columns: undefined } : {}),
          log: undefined,
          trace: String(input.trace_id),
          span: input.span_id === undefined ? undefined : String(input.span_id)
        }
      };
    case 'record.logs':
      return { state: spanLogs(state, String(input.trace_id), String(input.span_id)) };
    case 'record.sort':
      return { state: { ...closed(state), sort: { column: String(input.column), desc: input.desc === true }, page: undefined } };
    case 'record.page':
      return { state: { ...closed(state), page: input.after ? { after: input.after as QueryParam[] } : { before: input.before as QueryParam[] } } };
    case 'trace.select':
      return { state: { ...state, trace: String(input.trace_id), span: String(input.span_id) } };
    case 'record.open_in_query':
    case 'chart.open_in_query':
      return { query: new URLSearchParams({ sql: String(input.sql), params: JSON.stringify(input.params), back }) };
    default:
      return { unavailable: `Observe does not offer ${intent.name} yet` };
  }
}

/**
 * Logs of one span: `trace_id` and `span_id` replace any clause on either
 * field, filters Logs cannot read are dropped with the list's grouping,
 * columns, page and an order Logs does not offer. The range, the remaining
 * filters and Live stay.
 */
export function spanLogs(state: ObserveState, traceId: string, spanId: string): ObserveState {
  const offered: readonly string[] = SIGNALS.logs.filters;
  const kept = state.where.filter((each) => each.column !== 'trace_id' && each.column !== 'span_id' && offered.includes(each.column));
  return {
    ...closed(state),
    signal: 'logs',
    where: [...kept, { column: 'trace_id', value: traceId }, { column: 'span_id', value: spanId }],
    where_sql: state.signal === 'logs' ? state.where_sql : '',
    group: undefined,
    columns: undefined,
    page: undefined,
    sort: state.sort && sortColumns('logs').includes(state.sort.column) ? state.sort : undefined
  };
}

/**
 * The tenant trace page: `traceId` over the fixed `bounds` its list was read
 * with, selecting `span` when given, returning to the exact list URL `back`.
 */
export function traceHref(base: string, traceId: string, bounds: { readonly from: string; readonly to: string }, back: string, span?: string): string {
  const params = new URLSearchParams({ from: bounds.from, to: bounds.to, back });
  if (span) params.set('span', span);
  return `${base}/observe/traces/${encodeURIComponent(traceId)}?${params}`;
}

/** The tenant trace page over `bounds` for a link from outside Observe: it returns to Observe's trace list over the same bounds. */
export function observedTraceHref(base: string, traceId: string, bounds: { readonly from: string; readonly to: string }, span?: string): string {
  return traceHref(base, traceId, bounds, `${base}/observe?${new URLSearchParams({ from: bounds.from, to: bounds.to })}`, span);
}

/** The log key a `log` search param names, as the record read validates it: its JSON, else the raw text. */
export function logParam(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

/** The Overview's range presets; the first page of Observe defaults to the last day. */
export const OVERVIEW_PRESETS = ['1h', '6h', '24h', '7d'] as const;
/** The Overview's default preset. */
const OVERVIEW_DEFAULT = '24h';
/** The selection columns the Overview carries into a signal's WHERE. */
const OVERVIEW_COLUMNS = { service: 'service_name', environment: 'deployment_environment' } as const;

/**
 * The Overview's selection, as its URL holds it: a preset or an absolute
 * range, and at most one Service and one environment.
 */
export interface OverviewState {
  readonly last: string;
  readonly from?: string;
  readonly to?: string;
  readonly service?: string;
  readonly environment?: string;
}

/** The state without its absent fields, so equal selections compare equal. */
function present(state: OverviewState): OverviewState {
  return Object.fromEntries(Object.entries(state).filter(([, value]) => value !== undefined)) as unknown as OverviewState;
}

/**
 * Read the Overview's selection. An unknown preset falls back to the last
 * day; an absolute range needs both bounds; the range schema validates them.
 */
export function readOverview(params: Params): OverviewState {
  const from = params.get('from') ?? undefined;
  const to = params.get('to') ?? undefined;
  const absolute = from !== undefined && to !== undefined;
  return present({
    last: OVERVIEW_PRESETS.find((each) => each === params.get('last')) ?? OVERVIEW_DEFAULT,
    from: absolute ? from : undefined,
    to: absolute ? to : undefined,
    service: params.get('service') || undefined,
    environment: params.get('environment') || undefined
  });
}

/** Write the Overview's selection, omitting defaults so links stay short. */
export function writeOverview(state: OverviewState): URLSearchParams {
  const params = new URLSearchParams();
  if (state.last !== OVERVIEW_DEFAULT) params.set('last', state.last);
  if (state.from !== undefined && state.to !== undefined) {
    params.set('from', state.from);
    params.set('to', state.to);
  }
  if (state.service) params.set('service', state.service);
  if (state.environment) params.set('environment', state.environment);
  return params;
}

/**
 * The signal page an Overview link opens: the Overview's resolved range as
 * absolute bounds, its preset as the range Reset returns to, and its Service
 * and environment as WHERE clauses before the link's own.
 */
export function fromOverview(state: OverviewState, range: { from: string; to: string }, signal: ObserveState['signal'], where: readonly HostFilter[] = []): ObserveState {
  const selected = (Object.keys(OVERVIEW_COLUMNS) as (keyof typeof OVERVIEW_COLUMNS)[]).flatMap((key) => (state[key] ? [{ column: OVERVIEW_COLUMNS[key], value: state[key] }] : []));
  return { ...readState(new URLSearchParams()), signal, last: state.last, from: range.from, to: range.to, where: [...selected, ...where] };
}

/**
 * The Overview a signal page returns to: its range, and the Service and
 * environment its WHERE selects by one equality clause each. A preset the
 * Overview does not offer falls back to its default.
 */
export function toOverview(state: ObserveState): OverviewState {
  const value = (column: string) => {
    const chosen = state.where.filter((each) => each.column === column && !each.not && typeof each.value === 'string');
    return chosen.length === 1 ? String(chosen[0].value) : undefined;
  };
  return present({
    last: OVERVIEW_PRESETS.find((each) => each === state.last) ?? OVERVIEW_DEFAULT,
    from: state.from,
    to: state.to,
    service: value(OVERVIEW_COLUMNS.service),
    environment: value(OVERVIEW_COLUMNS.environment)
  });
}

/** The Overview trends a saved copy places, left to right: id, title, visualization and unit. */
const OVERVIEW_TRENDS = [
  { id: 'requests', title: 'Requests', visualization: { type: 'timeseries', x: 'at', y: ['requests'], series: 'environment' }, unit: 'spans' },
  { id: 'errorRate', title: 'Error rate', visualization: { type: 'timeseries', x: 'at', y: ['error_rate'] }, unit: '%' },
  { id: 'latency', title: 'Latency', visualization: { type: 'timeseries', x: 'at', y: ['p50', 'p95'] }, unit: 'ms' }
] as const;

/**
 * The private dashboard "Save as dashboard" creates from the Overview at
 * `state`: its three trends side by side, each an inline chart of the
 * trend's own portable SQL. The SQL binds the range and the bucket as the
 * dashboard resolves them, then the selected Service and environment as
 * `service` and `environment` variables defaulting to the selection, so the
 * copy opens on what the reader saw and stays editable. The built-in
 * Overview is never changed.
 */
export function overviewDashboard(state: OverviewState, range: AbsoluteRange): CreateAnalyticsAssetRequest {
  const chosen = (['service', 'environment'] as const).flatMap((name) => (state[name] ? [{ name, value_type: 'string' as const, default: state[name] }] : []));
  // The bound values do not change the SQL text: only the dashboard's own range, bucket and variables reach it.
  const { charts } = overviewQueries({ service: state.service, environment: state.environment }, range, '1 hour');
  const parameters = [{ binding: 'range_start' as const }, { binding: 'range_end' as const }, { binding: 'bucket' as const }, ...chosen.map((variable) => ({ binding: 'variable' as const, ...variable }))];
  const named = [state.service, state.environment].filter(Boolean).join(' · ');
  return {
    title: named ? `Observe Overview · ${named}` : 'Observe Overview',
    definition: {
      kind: 'dashboard',
      spec: {
        default_range: state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last },
        variables: chosen,
        panels: OVERVIEW_TRENDS.map((trend, at) => ({
          id: trend.id.toLowerCase(),
          title: trend.title,
          layout: { x: at * 4, y: 0, w: 4, h: 6 },
          chart: { inline: { visualization: trend.visualization, unit: trend.unit, query: { inline: { sql: charts[trend.id].sql, parameters } } } }
        }))
      }
    }
  };
}
