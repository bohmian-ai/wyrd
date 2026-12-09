/**
 * The Home overview reads and starter charts. Each read is one bounded
 * Bifrost query run as the viewer, so every count and order is the server's:
 * SQL aggregates what the retained records say, and nothing here judges.
 * Every value and range bound is a typed `$n` bind; the SQL text is fixed. A
 * refused or failed read is that section's own state, so an unavailable
 * section never hides an available one. Browser-safe: wire types only.
 */
import { executionsCompleted, failed, type AbsoluteRange, type Executor, type Loaded, type QueryParam, type QueryResult } from 'wyrd-ai-ui/loaders';
import type { ChartDefinition, Dashboard } from '$lib/dashboards-host';

/** What every overview read receives. */
export interface ReadContext {
  readonly executor: Executor;
  readonly signal?: AbortSignal;
}

/** The rows of a result as objects keyed by column name. */
export type Row = Readonly<Record<string, unknown>>;

/** Rows read, or the read's refusal; a query never reads as empty here, each section names its own empty reason. */
export type Rows = { readonly state: 'populated'; readonly data: readonly Row[] } | ReturnType<typeof failed>;

/** Run one fixed query with typed binds as the viewer. */
export async function rows(context: ReadContext, sql: string, params: readonly QueryParam[], maxRows?: number): Promise<Rows> {
  const [read] = await context.executor.run([{ op: 'bifrost.query', sql, params: [...params], ...(maxRows ? { max_rows: maxRows } : {}) }], context.signal);
  if (!read.ok) return failed(read.problem);
  return { state: 'populated', data: keyed(read.value) };
}

/** Positional rows as objects keyed by column name. */
export function keyed(result: QueryResult): Row[] {
  return result.rows.map((row) => Object.fromEntries(result.columns.map((column, index) => [column.name, row[index]])));
}

/** A count cell as a number; null stays null. */
export const count = (value: unknown): number | null => (value === null || value === undefined ? null : Number(value));
/** A text cell; null stays null. */
export const text = (value: unknown): string | null => (value === null || value === undefined ? null : String(value));

/** One fixed query and its binds, as Query opens it. */
export interface Query {
  readonly sql: string;
  readonly params: readonly QueryParam[];
}

/** A section's read and the one query that produced it, so the section can open it in Query. */
export type Sourced<T> = Loaded<T> & { readonly query: Query };

/** `read` carrying the `query` it came from. */
const sourced = <T>(read: Loaded<T>, query: Query): Sourced<T> => ({ ...read, query });

/** Query opened on one section's exact SQL and binds, returning to `back`. */
export function queryHref(base: string, query: Query, back: string): string {
  return `${base}/query?${new URLSearchParams({ sql: query.sql, params: JSON.stringify(query.params), back })}`;
}

/** `$n` placeholders for `values`, appended to `params`. */
const binds = (params: QueryParam[], values: readonly string[]) => values.map((value) => `$${params.push(value)}`).join(', ');

/** The range Home reads when the URL names none. */
export const HOME_RANGE = '6h';

/** The most observed Services Home ranks. */
export const HOME_SERVICES = 12;

/** The most failed executions Home lists. */
export const HOME_FAILURES = 10;

/** Spans in `$1`–`$2`. */
const WINDOW = 'start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz';
/** Operations: server and consumer spans, and roots, of a recorded Service name; the population every Service read and chart counts. */
const OPERATIONS = '(kind IN (2, 5) OR parent_span_id IS NULL)';
/** Operations of any recorded Service. */
const NAMED = `service_name IS NOT NULL AND service_name <> '' AND ${OPERATIONS}`;

/** One observed Service in the range, as the server aggregated its operations. */
export interface ServiceSummary {
  readonly service_name: string;
  readonly operations: number;
  readonly errors: number;
  readonly error_percent: number;
  /** Approximate p95 operation duration in milliseconds. */
  readonly p95_ms: number | null;
}

/**
 * The observed Services in `range` with the most errors, then the most
 * operations, then by name, at most {@link HOME_SERVICES}: each one's
 * operations, recorded ERROR operations, their share and approximate p95,
 * across every version of the name.
 */
export async function readServices(context: ReadContext, range: AbsoluteRange): Promise<Sourced<readonly ServiceSummary[]>> {
  const params: QueryParam[] = [range.from, range.to];
  const sql =
    'SELECT service_name, count(*) AS operations, count(*) FILTER (WHERE status_code = 2) AS errors, ' +
    '100.0 * count(*) FILTER (WHERE status_code = 2) / count(*) AS error_percent, approx_percentile_cont(duration_nano, 0.95) / 1000000.0 AS p95_ms ' +
    `FROM bifrost.traces.spans WHERE ${WINDOW} AND ${NAMED} ` +
    `GROUP BY service_name ORDER BY errors DESC, operations DESC, service_name ASC LIMIT ${HOME_SERVICES}`;
  const query = { sql, params };
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return sourced(read, query);
  const data = read.data.map((row) => ({
    service_name: String(row.service_name),
    operations: Number(row.operations),
    errors: Number(row.errors),
    error_percent: Number(row.error_percent),
    p95_ms: count(row.p95_ms)
  }));
  return sourced(data.length ? { state: 'populated', data } : { state: 'empty', data, reason: 'No operation of a named Service was recorded in this range.' }, query);
}

/**
 * Operations per `bucket` of exactly the Services `names`, in one read: one
 * value per bucket of the range, anchored at its start, so a bucket with no
 * recorded operation keeps its place as 0 instead of compressing time.
 */
export async function readTrends(context: ReadContext, range: AbsoluteRange, bucket: { readonly interval: string; readonly width: number }, names: readonly string[]): Promise<Sourced<ReadonlyMap<string, readonly number[]>>> {
  const params: QueryParam[] = [range.from, range.to, bucket.interval];
  const sql =
    'SELECT service_name, date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at, count(*) AS operations ' +
    `FROM bifrost.traces.spans WHERE ${WINDOW} AND service_name IN (${binds(params, names)}) AND ${OPERATIONS} ` +
    'GROUP BY service_name, at ORDER BY service_name, at';
  const query = { sql, params };
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return sourced(read, query);
  const from = Date.parse(range.from);
  const slots = Math.max(1, Math.ceil((Date.parse(range.to) - from) / bucket.width));
  const data = new Map(names.map((name) => [name, Array.from({ length: slots }, () => 0)]));
  for (const row of read.data) {
    const slot = Math.floor((Date.parse(String(row.at)) - from) / bucket.width);
    const trend = data.get(String(row.service_name));
    if (trend && slot >= 0 && slot < slots) trend[slot] = Number(row.operations);
  }
  return sourced({ state: 'populated', data }, query);
}

/** One timeseries chart over inline `sql` binding the range and its bucket. */
const timeseries = (sql: string, y: string, extra: { series?: string; mark?: 'bar' } = {}): ChartDefinition =>
  ({ visualization: { type: 'timeseries', x: 'at', y: [y], ...extra }, query: { inline: { sql, parameters: [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }] } } }) as ChartDefinition;

/**
 * Home's two starter charts, shown until the viewer saves a Home layout:
 * operations per bucket of every named Service, and completed verification
 * outcomes by verdict through the shared execution source, counted when
 * their selected result completed.
 */
export const HOME_STARTERS: Dashboard = {
  default_range: { last: HOME_RANGE },
  panels: [
    {
      id: 'operations',
      title: 'Service operations · per bucket',
      layout: { x: 0, y: 0, w: 6, h: 6 },
      chart: { inline: timeseries(`SELECT date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at, count(*) AS operations FROM bifrost.traces.spans WHERE ${WINDOW} AND ${NAMED} GROUP BY 1 ORDER BY at`, 'operations') }
    },
    {
      id: 'outcomes',
      title: 'Completed verifications · by verdict',
      layout: { x: 6, y: 0, w: 6, h: 6 },
      chart: {
        inline: timeseries(
          `SELECT date_bin($3::interval, ended_at, $1::timestamptz) AS at, verdict, count(*) AS executions FROM ${executionsCompleted()} WHERE result_id IS NOT NULL GROUP BY 1, 2 ORDER BY at, verdict`,
          'executions',
          { series: 'verdict', mark: 'bar' }
        )
      }
    }
  ]
} as Dashboard;
