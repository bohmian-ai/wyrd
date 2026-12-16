/**
 * Observe loaders: built-in reads of the canonical signal tables. Every SQL
 * text is assembled only from the fixed tables and column allowlists in
 * `SIGNALS`; every value, range bound and identity is a typed `$n` bind.
 */
import { failed, wyrdProblem, type CardRef, type Loaded, type Problem, type QueryParam, type QueryResult, type WireRequest } from './contract.js';
import type { Part } from './execution.js';
import { fmtDuration, fmtNumber, parseInstant } from './format.js';
import { bucketFor, bucketWidth, chartParams, inputProblem, resolveRange, shapeChart, type ChartProps, type LoadContext } from './loaders.js';
import { MAX_SERIES, columnIndex, identityCaptions, numeric } from './plot.js';
import {
  IDS,
  REVIEW_COLUMNS,
  SIGNALS,
  cursorColumns,
  executionSql,
  executionsById,
  ExecutionWhereError,
  parseExecutionWhere,
  withReviews,
  listSort,
  logStats,
  type AbsoluteRange,
  type ChartInput,
  type ExecutionWhere,
  type FacetRailInput,
  type Filter,
  type Range,
  type RecordDetailInput,
  type RecordTableInput,
  type ReviewSetsInput,
  type Signal,
  type Stat,
  type StatStripInput,
  type TraceWaterfallInput
} from './schemas.js';

/** An executed read, for reproducing it in Query. */
export interface Executed {
  readonly sql: string;
  readonly params: readonly QueryParam[];
}

/** Props of `StatStrip`: per stat, its total rows and its bucketed rows. */
export interface StatStripProps {
  readonly input: StatStripInput;
  readonly result: Loaded<{ readonly stats: readonly { readonly stat: Stat; readonly total: QueryResult; readonly series: QueryResult }[] }>;
}

/** Props of `FacetRail`: per facet, `value, n` rows, largest first; an eleventh row means more values exist. */
export interface FacetRailProps {
  readonly input: FacetRailInput;
  readonly result: Loaded<{ readonly facets: readonly { readonly column: string; readonly values: QueryResult }[] }>;
}

/**
 * Props of `RecordTable`. Signal rows carry the shown columns first, then the
 * identity columns of `keyColumns`; trace rows also carry span and error
 * counts read for the visible traces only.
 */
export interface RecordTableProps {
  readonly input: RecordTableInput;
  readonly executed?: Executed;
  readonly result: Loaded<{ readonly rows: QueryResult; readonly counts?: Loaded<QueryResult>; readonly page?: Page }>;
}

/** The cursors of the pages beside a signal list's page; an absent side has no rows. */
export interface Page {
  readonly older?: readonly QueryParam[];
  readonly newer?: readonly QueryParam[];
}

/** Props of `TraceWaterfall`: every retained span of the trace, in start order. */
export interface TraceWaterfallProps {
  readonly input: TraceWaterfallInput;
  readonly result: Loaded<SpanRows>;
}

/** Span rows by canonical column name; a host with its own span read passes just these. */
export type SpanRows = Pick<QueryResult, 'columns' | 'rows'>;

/** Props of `RecordDetail`: the whole stored row; more than one row shares a log key only on a duplicate write. */
export interface RecordDetailProps {
  readonly input: RecordDetailInput;
  readonly result: Loaded<QueryResult>;
}

/** Rows a facet reads: ten shown, the eleventh only reports that more exist. */
export const FACET_VALUES = 10;
/** Rows a list reads unless its input says otherwise. */
export const LIST_LIMIT = 50;
/** Spans a trace may hold before its read is refused as too large rather than shown truncated. */
const TRACE_SPANS = 10_000;

/** The panel's own range, else the view's; a signal read needs one. */
function rangeOf(own: Range | undefined, context: LoadContext): AbsoluteRange | Problem {
  const range = own ? resolveRange(own) : context.range;
  return range ?? wyrdProblem('validation', 'A signal read needs a range and none was supplied.');
}

/** Builds one read's predicate list, binding each value as the next `$n`. */
class Binds {
  readonly params: QueryParam[] = [];
  readonly clauses: string[] = [];

  /** Bind `value` and return its placeholder. */
  bind(value: QueryParam): string {
    this.params.push(value);
    return `$${this.params.length}`;
  }

  /** Start with the event-time range as `$1`/`$2`. */
  static over(time: string, range: AbsoluteRange): Binds {
    const binds = new Binds();
    binds.clauses.push(`${time} >= ${binds.bind(range.from)}::timestamptz AND ${time} < ${binds.bind(range.to)}::timestamptz`);
    return binds;
  }

  /**
   * Start a read of {@link SERIES_TABLE} with the hours `range` overlaps as
   * `$1`/`$2`: a series row covers its whole hour, so the hour holding `from`
   * is read too.
   */
  static hours(range: AbsoluteRange): Binds {
    const binds = new Binds();
    binds.clauses.push(`hour_unix_nano >= date_bin(INTERVAL '1 hour', ${binds.bind(range.from)}::timestamptz) AND hour_unix_nano < ${binds.bind(range.to)}::timestamptz`);
    return binds;
  }

  /**
   * AND one predicate: a server-normalized one, which binds nothing and names
   * only the table's own columns, or a parsed execution expression, whose
   * literals bind after every earlier bind.
   */
  predicate(predicate: Predicate | undefined): this {
    if (typeof predicate === 'string') this.clauses.push(`(${predicate})`);
    else if (predicate) this.clauses.push(`(${executionSql(predicate, (value) => this.bind(value))})`);
    return this;
  }

  /** AND each WHERE clause; the column is already one of the signal's allowlisted names, and an id binds as hex. */
  where(filters: readonly Filter[] = []): this {
    for (const { column, value, not } of filters) {
      const bound = () => ((IDS as readonly string[]).includes(column) ? `decode(${this.bind(value)}, 'hex')` : this.bind(value));
      if (value === null) this.clauses.push(`${column} IS ${not ? 'NOT ' : ''}NULL`);
      else this.clauses.push(`${column} ${not ? 'IS DISTINCT FROM' : '='} ${bound()}`);
    }
    return this;
  }

  /**
   * Keep root spans in the range whose trace has a span matching every
   * predicate so far, so a filter on a child span's column, such as the
   * Card on a model call, finds its trace. The first clause is the range.
   */
  roots(table: string): this {
    const [window, ...rest] = this.clauses;
    const matching = rest.length ? [`trace_id IN (SELECT trace_id FROM ${table} WHERE ${this.sql})`] : [];
    this.clauses.splice(0, this.clauses.length, window, ROOT, ...matching);
    return this;
  }

  get sql(): string {
    return this.clauses.join(' AND ');
  }
}

/** The bifrost.traces.spans predicate that keeps only root spans. */
const ROOT = 'parent_span_id IS NULL';
/** OTLP `STATUS_CODE_ERROR`. */
const STATUS_ERROR = 2;

/** One query of the batch, or the problem that stops it. */
function query(sql: string, params: readonly QueryParam[], max_rows?: number, max_bytes?: number): Extract<WireRequest, { op: 'bifrost.query' }> {
  return { op: 'bifrost.query', sql, params: [...params], ...(max_rows === undefined ? {} : { max_rows }), ...(max_bytes === undefined ? {} : { max_bytes }) };
}

/**
 * Validate a panel's `where_sql` against its signal table before any read
 * uses it: the normalized predicate, `undefined` for none, or the refusal
 * that stops the panel with no dependent read.
 */
async function predicateFor(table: string, whereSql: string | undefined, context: LoadContext): Promise<{ sql?: string } | Loaded<never>> {
  if (!whereSql?.trim()) return {};
  // Panels of one refresh share its context, so they share one validation; the memo dies with the context.
  const memo = VALIDATED.get(context) ?? new Map<string, Promise<{ sql?: string } | Loaded<never>>>();
  VALIDATED.set(context, memo);
  const key = `${table}\n${whereSql}`;
  const shared = memo.get(key) ?? validatePredicate(table, whereSql, context);
  memo.set(key, shared);
  return shared;
}

/** A read's predicate: server-normalized SQL, or a parsed execution expression. */
type Predicate = string | ExecutionWhere;

/**
 * The predicate of a read of `signal`: an execution expression is parsed
 * against the execution grammar here, with no server round trip; any other
 * signal's is validated by {@link predicateFor}. A refusal stops the read.
 */
async function conditionFor(signal: Signal, whereSql: string | undefined, context: LoadContext): Promise<{ predicate?: Predicate } | Loaded<never>> {
  if (signal === 'executions') return executionCondition(whereSql);
  const checked = await predicateFor(SIGNALS[signal].table, whereSql, context);
  return 'state' in checked ? checked : { predicate: checked.sql };
}

/** A parsed execution expression, none for blank, or the validation refusal that stops its read. */
function executionCondition(whereSql: string | undefined): { predicate?: ExecutionWhere } | ReturnType<typeof failed> {
  try {
    return { predicate: whereSql === undefined ? undefined : parseExecutionWhere(whereSql) };
  } catch (error) {
    if (error instanceof ExecutionWhereError) return failed(inputProblem('Verify', { path: ['where_sql'], message: error.message }));
    throw error;
  }
}

/** Each load context's predicate validations, by table and expression. */
const VALIDATED = new WeakMap<LoadContext, Map<string, Promise<{ sql?: string } | Loaded<never>>>>();

/** One `bifrost.validate_predicate` round trip; see {@link predicateFor}. */
async function validatePredicate(table: string, whereSql: string, context: LoadContext): Promise<{ sql?: string } | Loaded<never>> {
  const dot = table.lastIndexOf('.');
  const [checked] = await context.executor.run(
    [{ op: 'bifrost.validate_predicate', namespace: table.slice(0, dot), name: table.slice(dot + 1), expression: whereSql }],
    context.signal
  );
  if (!checked.ok) return failed(checked.problem);
  context.signal?.throwIfAborted();
  return { sql: checked.value.expression || undefined };
}

/** The first refused or failed result of a batch, as the component's state. */
function firstFailure(results: readonly { ok: boolean; problem?: Problem }[]): Loaded<never> | undefined {
  const failure = results.find((each) => !each.ok);
  return failure?.problem ? failed(failure.problem) : undefined;
}

/** The value column and table of each built-in stat. */
const STAT_SOURCES: Record<Stat, { table: string; time: string; value: string; filter?: string; roots?: true; byCurrency?: true }> = {
  traces: { table: SIGNALS.spans.table, time: SIGNALS.spans.time, value: 'count(*)', roots: true },
  spans: { table: SIGNALS.spans.table, time: SIGNALS.spans.time, value: 'count(*)' },
  errors: { table: SIGNALS.spans.table, time: SIGNALS.spans.time, value: 'count(*)', filter: `status_code = ${STATUS_ERROR}` },
  duration_p95: { table: SIGNALS.spans.table, time: SIGNALS.spans.time, value: 'approx_percentile_cont(duration_nano, 0.95)', roots: true },
  invocations: { table: SIGNALS.spans.table, time: SIGNALS.spans.time, value: 'count(*)', filter: "gen_ai_operation_name = 'invoke_agent'" },
  logs: { table: SIGNALS.logs.table, time: SIGNALS.logs.time, value: 'count(*)' },
  // OTLP severity numbers 17-24 are ERROR and FATAL; the recorded number decides, never the text or a name.
  log_errors: { table: SIGNALS.logs.table, time: SIGNALS.logs.time, value: 'count(*)', filter: 'severity_number >= 17' },
  // The gateway's metered usage: one row per call and usage entry, counting only token units, so
  // nested spans never count one call twice. Null, never zero, when no call recorded any.
  tokens: {
    table: '(SELECT started_at, workload_card_uid, subject_card_uid, unnest(usage) AS u FROM bifrost.gateway.calls) AS usage',
    time: 'started_at',
    value: "sum(CAST(u['quantity'] AS DECIMAL(38, 12)))",
    filter: "u['unit'] = 'tokens'"
  },
  calls: { table: 'bifrost.gateway.calls', time: 'started_at', value: 'count(*)' },
  // Amounts in different currencies never add up: one row per recorded currency.
  cost: { table: 'bifrost.gateway.calls', time: 'started_at', value: 'sum(CAST(cost AS DECIMAL(38, 12)))', filter: 'cost IS NOT NULL', byCurrency: true }
};

/**
 * The strip's reads: one per population, the stats over the same table, time
 * column, root restriction and currency grouping. Each read scans once and
 * groups per bucket and over the whole range by grouping sets; `whole` is 1
 * on range rows. Stat `i` of the input reads column `s<i>`; a filter its
 * population does not share becomes that aggregate's `FILTER`, and `m<i>`
 * counts the rows it matched, so a bucket only the population recorded is
 * not one of that stat's buckets.
 */
export function statQueries(input: StatStripInput, range: AbsoluteRange, bucket: string, predicate?: string): (Executed & { readonly stats: readonly number[] })[] {
  const populations = new Map<string, number[]>();
  input.stats.forEach((stat, index) => {
    const source = STAT_SOURCES[stat];
    const key = [source.table, source.time, source.roots, source.byCurrency].join('|');
    populations.set(key, [...(populations.get(key) ?? []), index]);
  });
  return [...populations.values()].map((stats) => {
    const sources = stats.map((index) => STAT_SOURCES[input.stats[index]]);
    const [source] = sources;
    const shared = sources.every((each) => each.filter === source.filter) ? source.filter : undefined;
    const binds = Binds.over(source.time, range);
    const bin = `date_bin(${binds.bind(bucket)}::interval, ${source.time})`;
    if (shared) binds.clauses.push(shared);
    if (input.scope) binds.clauses.push(`${input.scope.column} = ${binds.bind(input.scope.uid)}`);
    if (source.table === SIGNALS.spans.table || source.table === SIGNALS.logs.table) binds.where(input.where).predicate(predicate);
    if (source.roots) binds.roots(source.table);
    const values = stats
      .map((index, at) => {
        const filter = sources[at].filter && !shared ? ` FILTER (WHERE ${sources[at].filter})` : '';
        return `${sources[at].value}${filter} AS s${index}${filter ? `, count(*)${filter} AS m${index}` : ''}`;
      })
      .join(', ');
    const [currency, sets] = source.byCurrency ? [', currency', '(at, currency), (currency)'] : ['', '(at), ()'];
    return {
      stats,
      sql: `SELECT grouping(at) AS whole, at, ${values}${currency} FROM (SELECT ${bin} AS at, * FROM ${source.table} WHERE ${binds.sql}) AS scoped GROUP BY GROUPING SETS (${sets}) ORDER BY whole, at${currency}`,
      params: binds.params
    };
  });
}

/** The bucket (`whole` 0) or range (`whole` 1) rows of a grouping-set read, keeping only `names`, optionally renamed. */
function wholeRows(read: QueryResult, whole: 0 | 1, names: readonly (string | readonly [string, string])[]): QueryResult {
  const picks = names.map((name) => (typeof name === 'string' ? [name, name] : name));
  const at = picks.map(([from]) => read.columns.findIndex((each) => each.name === from));
  const rows = read.rows.filter((row) => Number(row[0]) === whole).map((row) => at.map((index) => row[index]));
  return { columns: at.map((index, i) => ({ ...read.columns[index], name: picks[i][1] })), rows, terminal: { ...read.terminal, row_count: rows.length } };
}

/** Load the strip's population reads in one batch; one refusal refuses the strip. */
export async function loadStatStrip(input: StatStripInput, context: LoadContext): Promise<StatStripProps> {
  const range = rangeOf(input.range, context);
  if ('code' in range) return { input, result: { state: 'error', problem: range } };
  const predicate = await predicateFor(SIGNALS[logStats(input.stats) ? 'logs' : 'spans'].table, input.where_sql, context);
  if ('state' in predicate) return { input, result: predicate };
  const plans = statQueries(input, range, bucketFor(range), predicate.sql);
  const results = await context.executor.run(plans.map((plan) => query(plan.sql, plan.params)), context.signal);
  const failure = firstFailure(results);
  if (failure) return { input, result: failure };
  const reads = new Map(plans.flatMap((plan, at) => plan.stats.map((index) => [index, (results[at] as { value: QueryResult }).value] as const)));
  const stats = input.stats.map((stat, index) => {
    const all = reads.get(index) as QueryResult;
    // A filtered stat's buckets are those where its filter matched a row, as its own WHERE would group them.
    const matched = all.columns.findIndex((column) => column.name === `m${index}`);
    const read = matched < 0 ? all : { ...all, rows: all.rows.filter((row) => Number(row[0]) === 1 || Number(row[matched]) > 0) };
    const value = [`s${index}`, 'value'] as const;
    const currency = STAT_SOURCES[stat].byCurrency ? ['currency'] : [];
    return { stat, total: wholeRows(read, 1, [value, ...currency]), series: wholeRows(read, 0, ['at', value, ...currency]) };
  });
  const recorded = stats.some(({ total }) => total.rows.some((row) => row[0] !== null && Number(row[0]) !== 0));
  if (!recorded) {
    const tables = [...new Set(input.stats.map((stat) => (stat === 'tokens' ? 'bifrost.gateway.calls usage' : STAT_SOURCES[stat].table)))].join(' or ');
    return { input, result: { state: 'empty', data: { stats }, reason: `Nothing recorded in ${tables} in this range${scopeText(input)}.` } };
  }
  return { input, result: { state: 'populated', data: { stats } } };
}

/** The ownership scope as a reason names it. */
function scopeText(input: StatStripInput): string {
  return input.scope ? ` for ${input.scope.column} = ${input.scope.uid}` : '';
}

/** Why a signal list is empty, naming the table, its event-time column and the WHERE that would have to match. */
function emptyList(signal: Signal, where: readonly Filter[] = []): string {
  if (signal === 'executions') return 'No execution matches these filters in this window.';
  const what = signal === 'traces' ? 'root spans' : 'rows';
  const matching = where.length ? ` matching ${where.map((filter) => filter.column).join(', ')}` : '';
  return `No ${what} in ${SIGNALS[signal].table} with ${SIGNALS[signal].time} in this range${matching}.`;
}

/**
 * One facet's value counts under the list's own WHERE and range: the first
 * {@link FACET_VALUES} + 1 values by count, then value, so an eleventh row
 * still reports that more exist. A trace facet estimates the traces with a
 * span of each value; any other counts matching rows. A log severity text
 * also reads the highest severity number recorded with it, so its level
 * comes from the number.
 */
export function facetQuery(column: string, input: FacetRailInput, range: AbsoluteRange, predicate?: Predicate): Executed {
  const binds = Binds.over(SIGNALS[input.signal].time, range).where(input.where).predicate(predicate);
  const n = input.signal === 'traces' ? 'approx_distinct(trace_id)' : 'count(*)';
  const level = input.signal === 'logs' && column === 'severity_text' ? ', max(severity_number) AS severity_number' : '';
  const table = sourceOf(input.signal, [column, ...whereColumns(input.where)]);
  return {
    sql: `SELECT ${column} AS value, ${n} AS n${level} FROM ${table} WHERE ${binds.sql} GROUP BY ${column} ORDER BY n DESC, value LIMIT ${FACET_VALUES + 1}`,
    params: binds.params
  };
}

/** Load each facet as its own read, run together; one refusal refuses the rail. */
export async function loadFacetRail(input: FacetRailInput, context: LoadContext): Promise<FacetRailProps> {
  const range = rangeOf(input.range, context);
  if ('code' in range) return { input, result: { state: 'error', problem: range } };
  const condition = await conditionFor(input.signal, input.where_sql, context);
  if ('state' in condition) return { input, result: condition };
  const columns = [...new Set(input.facets)];
  const plans = columns.map((column) => facetQuery(column, input, range, condition.predicate));
  const reads = await context.executor.run(plans.map((plan) => query(plan.sql, plan.params, FACET_VALUES + 1)), context.signal);
  const failure = firstFailure(reads);
  if (failure) return { input, result: failure };
  const counts = new Map(columns.map((column, index) => [column, (reads[index] as { value: QueryResult }).value]));
  const facets = input.facets.map((column) => ({ column, values: counts.get(column)! }));
  if (facets.every(({ values }) => values.rows.length === 0))
    return { input, result: { state: 'empty', data: { facets }, reason: emptyList(input.signal, input.where) } };
  return { input, result: { state: 'populated', data: { facets } } };
}

/**
 * Columns a list reads after its shown columns, by signal: the row's identity
 * and the cues its cells read, a span's parent and a record's severity number.
 */
export const KEY_COLUMNS: Record<Signal, readonly string[]> = {
  traces: ['trace_id', 'span_id', 'duration_nano'],
  spans: ['trace_id', 'span_id', 'parent_span_id'],
  logs: ['trace_id', 'span_id', 'wyrd_row_id', 'severity_number'],
  metrics: [],
  executions: ['execution_id', 'subject_kind', 'subject_version', 'subject_card_uid', 'result_id', 'binding_id', 'workload_card_uid']
};

/** The review record columns a shown pull request reads beside it, so its link names the exact generation by provider identity. */
const PULL_LINK = ['review_set', 'pr_repository', 'pr_host', 'pr_repository_id', 'pr_number'] as const;

/**
 * The table a read of `signal` names. An executions read that names a pull
 * request review column, as a filter, facet, sort, group or shown column,
 * reads the population with its review records; any other reads the
 * population alone and never the review table.
 */
function sourceOf(signal: Signal, named: readonly (string | undefined)[]): string {
  if (signal !== 'executions' || !named.some((column) => (REVIEW_COLUMNS as readonly string[]).includes(column ?? ''))) return SIGNALS[signal].table;
  return withReviews(SIGNALS.executions.table);
}
const whereColumns = (where: readonly Filter[] = []) => where.map((filter) => filter.column);

/** The columns a signal list shows. */
export function shownColumns(input: Extract<RecordTableInput, { signal: Signal }>): readonly string[] {
  return input.columns ?? SIGNALS[input.signal].columns;
}

/** One column of a list's order, as the query reads it. */
interface OrderKey {
  readonly column: string;
  readonly desc: boolean;
  /** Only the sort column may be empty; it sorts last, so first when a page reads backward. */
  readonly nullable: boolean;
}

/** Binary identity columns a list reads and orders as lowercase hex, which orders as their bytes. */
const HEX: readonly string[] = [...IDS, 'parent_span_id', 'series_id', 'wyrd_row_id'];

/** A column as the order compares it: an id by its lowercase hex. */
const ordered = (column: string) => (HEX.includes(column) ? `encode(${column}, 'hex')` : column);

/**
 * A list's order: the sort column, event time newest first, then the ties
 * ascending. A page before a row reads the reverse order.
 */
function orderKeys(signal: Signal, input: Extract<RecordTableInput, { signal: Signal }>): readonly OrderKey[] {
  const sort = listSort(signal, input.sort);
  const backward = input.before !== undefined;
  return cursorColumns(signal, input.sort).map((column, index) => {
    const desc = column === sort.column ? sort.desc : column === SIGNALS[signal].time;
    return { column, desc: desc !== backward, nullable: index === 0 && column !== SIGNALS[signal].time };
  });
}

/**
 * The rows strictly beyond `values` in the order of `keys`, as a keyset
 * predicate: beyond the first key, or equal to it and beyond the rest. An
 * empty value sorts last forward and first backward.
 */
function beyond(binds: Binds, keys: readonly OrderKey[], values: readonly QueryParam[], backward: boolean): string {
  const placeholders = keys.map(({ column }, index) =>
    values[index] === null ? '' : isInstant(column) ? `${binds.bind(values[index])}::timestamptz` : binds.bind(values[index])
  );
  let rest = '';
  for (let index = keys.length - 1; index >= 0; index -= 1) {
    const { column, desc, nullable } = keys[index];
    const value = values[index];
    const left = ordered(column);
    const placeholder = placeholders[index];
    const past = value === null ? (nullable && backward ? `${left} IS NOT NULL` : '') : `${left} ${desc ? '<' : '>'} ${placeholder}${nullable && !backward ? ` OR ${left} IS NULL` : ''}`;
    const equal = value === null ? `${left} IS NULL` : `${left} = ${placeholder}`;
    rest = `(${[past, rest ? `(${equal} AND ${rest})` : ''].filter(Boolean).join(' OR ') || 'FALSE'})`;
  }
  return rest;
}

/**
 * One page of one signal, shown columns first and then its other key and
 * cursor columns, ids as lowercase hex. Every list reads in its sort order
 * one row past the page, which says whether another page follows.
 */
export function listQuery(input: Extract<RecordTableInput, { signal: Signal }>, range: AbsoluteRange, predicate?: Predicate): Executed {
  const signal = SIGNALS[input.signal];
  const binds = Binds.over(signal.time, range);
  binds.where(input.where).predicate(predicate);
  if (input.signal === 'traces') binds.roots(signal.table);
  const keys = orderKeys(input.signal, input);
  const cursor = input.after ?? input.before;
  if (cursor) binds.clauses.push(beyond(binds, keys, cursor, input.before !== undefined));
  const pulls = input.signal === 'executions' && shownColumns(input).includes('pull_request') ? PULL_LINK : [];
  const read = [...new Set([...KEY_COLUMNS[input.signal], ...pulls, ...cursorColumns(input.signal, input.sort)])]
    .filter((key) => !shownColumns(input).includes(key))
    .map((key) => (HEX.includes(key) ? `encode(${key}, 'hex') AS ${key}` : key));
  const shown = shownColumns(input).map((column) => {
    if (input.signal !== 'metrics') return column;
    if (EXACT.includes(column)) return `CAST(${column} AS VARCHAR) AS ${column}`;
    return NESTED_EXACT[column] ? `${NESTED_EXACT[column]} AS ${column}` : column;
  });
  const order = keys.map(({ column, desc, nullable }) => `${ordered(column)} ${desc ? 'DESC' : 'ASC'}${nullable ? ` NULLS ${input.before ? 'FIRST' : 'LAST'}` : ''}`).join(', ');
  const limit = (input.limit ?? LIST_LIMIT) + 1;
  const table = sourceOf(input.signal, [...shownColumns(input), ...read, ...whereColumns(input.where), input.sort?.column, input.groupBy]);
  return { sql: `SELECT ${[...shown, ...read].join(', ')} FROM ${table} WHERE ${binds.sql} ORDER BY ${order} LIMIT ${limit}`, params: binds.params };
}

/**
 * Metric integer columns a list reads as exact decimal text: JSON numbers
 * cannot carry every int64 or uint64, so the server spells them.
 */
const EXACT: readonly string[] = ['int_value', 'histogram_count', 'summary_count', 'exponential_zero_count'];

/**
 * Nested metric counts a list reads as exact decimal text with their
 * structure kept: OTLP counts are uint64, which JSON numbers cannot carry.
 */
const NESTED_EXACT: Readonly<Record<string, string>> = {
  bucket_counts: 'CAST(bucket_counts AS VARCHAR[])',
  positive_buckets:
    "CASE WHEN positive_buckets IS NULL THEN NULL ELSE named_struct('offset', positive_buckets['offset'], 'bucket_counts', CAST(positive_buckets['bucket_counts'] AS VARCHAR[])) END",
  negative_buckets:
    "CASE WHEN negative_buckets IS NULL THEN NULL ELSE named_struct('offset', negative_buckets['offset'], 'bucket_counts', CAST(negative_buckets['bucket_counts'] AS VARCHAR[])) END"
};

/** Aggregations a metric chart may apply across series at each recorded instant. Percentiles are not offered. */
export const METRIC_AGGREGATIONS = ['sum', 'mean', 'min', 'max'] as const;
/** One offered metric aggregation. */
export type MetricAggregation = (typeof METRIC_AGGREGATIONS)[number];

/** SQL of each aggregation, over exact integers as over doubles. */
const AGGREGATE: Record<MetricAggregation, string> = { sum: 'sum', mean: 'avg', min: 'min', max: 'max' };

/** A point's recorded meaning: points that differ in any of these never share a group. */
const MEANING = ['metric_type', 'unit', 'aggregation_temporality', 'is_monotonic'] as const;

/** Most keys one metric view groups by at once. */
export const MAX_GROUP_KEYS = 3;
/** The Variant each group-key source reads one key of. */
const KEY_SOURCES = { attributes: 'attributes', resource: 'resource_attributes', scope: 'scope_attributes' } as const;
/** Promoted metrics columns a view may group by: every filter column but the metric and its meaning. Variant keys are typed. */
export const METRIC_GROUP_KEYS: readonly string[] = (SIGNALS.metrics.filters as readonly string[]).filter((column) => column !== 'metric_name' && !(MEANING as readonly string[]).includes(column));

/**
 * The SQL that reads one group key, binding a Variant key as text: a promoted
 * column as itself, or `attributes.<key>`, `resource.<key>` or `scope.<key>`
 * as that one key's text form, so no read rebuilds a whole attribute set.
 *
 * @throws when `key` names neither a promoted column nor a Variant key.
 */
function groupKey(key: string, binds: Binds): string {
  if (METRIC_GROUP_KEYS.includes(key)) return key;
  const dot = key.indexOf('.');
  const source = KEY_SOURCES[key.slice(0, dot) as keyof typeof KEY_SOURCES];
  const name = key.slice(dot + 1);
  if (dot < 0 || !source || !name || name.length > 256) throw new Error(`${key} is not a metrics group key`);
  return `variant_get_text(${source}, ${binds.bind(name)})`;
}

/** The three views of an explicit-bucket histogram; only the selected one is read. */
export const HISTOGRAM_VIEWS = ['percentiles', 'rate', 'distribution'] as const;
/** One histogram view; `percentiles` is the default. */
export type HistogramView = (typeof HISTOGRAM_VIEWS)[number];

/**
 * The read of one selected metric: its name, type and unit, and for a sum or
 * histogram its temporality (and a sum's monotonicity), which together decide
 * its one calculation.
 */
export interface MetricInput {
  readonly metric: string;
  readonly type: string;
  readonly unit: string;
  /** OTLP aggregation temporality: 1 delta, 2 cumulative. */
  readonly temporality?: number;
  readonly monotonic?: boolean;
  readonly where?: readonly Filter[];
  readonly where_sql?: string;
  /** Replace the default aggregation across series: mean for gauges, sum otherwise. */
  readonly aggregation?: MetricAggregation;
  /** Keep one group per value of each key, at most {@link MAX_GROUP_KEYS}: promoted columns or `attributes.`, `resource.` or `scope.` keys. */
  readonly by?: readonly string[];
  /** Plot the largest series apart instead of aggregating across them. */
  readonly apart?: boolean;
  /** A histogram's view; absent, Percentiles. */
  readonly view?: HistogramView;
  /** The export interval in seconds a cadence probe measured; absent, the timeline uses the 15-second fallback cadence. */
  readonly cadence?: number;
  readonly range?: Range;
}

/** How a timeline is resolved: its step and rate window in seconds. */
export interface MetricResolution {
  readonly step: number;
  readonly window: number;
}

/**
 * Props of one metric: its one selected Chart, the typed identity columns
 * that key its lines, and for numeric metrics each line's Latest, Max and
 * Mean as the chart statement computed them. A cumulative timeline names its
 * resolution and whether a measured export cadence may refine it.
 */
export interface MetricProps {
  readonly input: MetricInput;
  readonly chart: ChartProps;
  readonly identity: readonly string[];
  readonly summary?: Loaded<QueryResult>;
  readonly resolution?: MetricResolution & { readonly refinable: boolean };
}

/** The calculation a selected metric's meaning decides. */
export type Family = 'gauge' | 'level' | 'delta' | 'counter' | 'histogram';

/** The selected metric's calculation, or `undefined` for a type this page lists under Recorded points but never plots. */
export function familyOf(input: MetricInput): Family | undefined {
  if (input.type === 'gauge') return 'gauge';
  if (input.type === 'histogram') return input.temporality === 1 || input.temporality === 2 ? 'histogram' : undefined;
  if (input.type !== 'sum') return undefined;
  if (input.temporality === 1) return 'delta';
  if (input.temporality !== 2 || input.monotonic === undefined) return undefined;
  return input.monotonic ? 'counter' : 'level';
}

/** Whether the selected view is a timeline over cumulative points, whose step and window a measured cadence refines. */
function refinable(input: MetricInput): boolean {
  const family = familyOf(input);
  return family === 'counter' || (family === 'histogram' && input.temporality === 2 && input.view !== 'distribution');
}

/** The slowest cadence, in seconds, assumed when none was measured, and the floor of any measured one. */
const CADENCE_FLOOR = 15;
/** Most timeline evaluations per displayed group: the range over the step, endpoints included. */
const EVALUATIONS = 300;
/** Cadences metrics are commonly exported at, in seconds; a measured interval snaps to the nearest. */
const COMMON_CADENCES = [1, 5, 10, 15, 30, 60, 120, 300, 600] as const;
/** Windows a cadence probe counts samples over, in seconds; the wider one only when the first measures nothing. */
export const CADENCE_PROBES = [600, 3600] as const;

/**
 * A timeline's step and rate window over `range`: the step is at least 15
 * seconds and at most 301 evaluations wide, raised to a multiple of a
 * measured `cadence` unless that passes the range; the window is
 * max(4 × cadence, step + cadence) with the cadence at least 15 seconds.
 */
export function metricResolution(range: AbsoluteRange, cadence?: number): MetricResolution {
  const seconds = Math.max(0, (Date.parse(range.to) - Date.parse(range.from)) / 1000);
  const base = Math.max(CADENCE_FLOOR, Math.ceil(seconds / EVALUATIONS));
  const aligned = cadence && cadence > 0 ? Math.ceil(base / cadence) * cadence : base;
  const step = aligned > seconds ? base : aligned;
  const each = Math.max(CADENCE_FLOOR, cadence ?? 0);
  return { step, window: Math.max(4 * each, step + each) };
}

/** The common cadence nearest `window / count` samples, or `null` when the count measures none. */
export function snapCadence(window: number, count: number): number | null {
  if (!Number.isFinite(count) || count < 2 || !(window > 0)) return null;
  const measured = window / count;
  if (measured > COMMON_CADENCES[COMMON_CADENCES.length - 1] * 1.5) return null;
  const distance = (interval: number) => Math.abs(Math.log(measured / interval));
  return COMMON_CADENCES.reduce((best, interval) => (distance(interval) < distance(best) ? interval : best));
}

/** The predicate of the selected meaning's points, after its name and unit. */
function meaningPredicate(input: MetricInput, family: Family, binds: Binds): string {
  switch (family) {
    case 'gauge':
      return "metric_type = 'gauge'";
    case 'level':
      return "metric_type = 'sum' AND aggregation_temporality = 2 AND NOT is_monotonic";
    case 'counter':
      return "metric_type = 'sum' AND is_monotonic AND aggregation_temporality = 2";
    case 'delta':
      return `metric_type = 'sum' AND aggregation_temporality = 1${input.monotonic === undefined ? '' : ` AND is_monotonic = ${binds.bind(input.monotonic)}`}`;
    case 'histogram':
      return `metric_type = 'histogram' AND aggregation_temporality = ${binds.bind(input.temporality ?? 0)}`;
  }
}

/** The columns a selection names in the URL's WHERE; the page keeps them as the selected metric, not as a filter. */
const SELECTION: readonly string[] = ['metric_name', ...MEANING];

/** The WHERE beyond the selection itself: its equality on the metric's name and meaning is the selection. */
function beyondSelection(where: readonly Filter[] = []): readonly Filter[] {
  return where.filter(({ column, not }) => not || !SELECTION.includes(column));
}

/**
 * AND the selected metric's points to `binds`, after its time clause: name,
 * unit and meaning, the remaining typed WHERE and the validated predicate.
 *
 * @throws when a WHERE column is not one of the metrics columns.
 */
function selectPoints(input: MetricInput, family: Family, binds: Binds, predicate?: string): void {
  const filters = SIGNALS.metrics.filters as readonly string[];
  for (const { column } of input.where ?? []) if (!filters.includes(column)) throw new Error(`${column} is not a metrics column`);
  binds.clauses.push(`metric_name = ${binds.bind(input.metric)}`, `unit = ${binds.bind(input.unit)}`, meaningPredicate(input, family, binds));
  binds.where(beyondSelection(input.where)).predicate(predicate);
}

/** One group column of a read: its name in the result and the SQL that reads it from a point. */
type GroupColumn = readonly [name: string, sql: string];

/**
 * The group columns of a read: `series` for every series apart, else `g1`…
 * for the group keys.
 *
 * @throws on more than {@link MAX_GROUP_KEYS} keys or one that is not a group key.
 */
function groupColumns(input: MetricInput, binds: Binds): readonly GroupColumn[] {
  if (input.apart) return [['series', "encode(series_id, 'hex')"]];
  const keys = input.by ?? [];
  if (keys.length > MAX_GROUP_KEYS) throw new Error(`at most ${MAX_GROUP_KEYS} group keys`);
  return keys.map((key, index) => [`g${index + 1}`, groupKey(key, binds)] as const);
}

/** Retained groups: their cells by group column, and for a histogram each group's layout. */
interface Selected {
  readonly cells: readonly (readonly QueryParam[])[];
  readonly bounds?: readonly (readonly number[])[];
}

/**
 * Keep the retained groups' points: a series by its id, a group by its key
 * values, an unset value only where it is unset.
 */
function keepGroups(binds: Binds, groups: readonly GroupColumn[], selected: Selected): void {
  if (!groups.length) return;
  if (groups[0][0] === 'series') {
    binds.clauses.push(`series_id IN (${selected.cells.map(([id]) => `decode(${binds.bind(id)}, 'hex')`).join(', ')})`);
    return;
  }
  binds.clauses.push(`(${selected.cells.map((cells) => `(${groups.map(([, sql], index) => `${sql} IS NOT DISTINCT FROM ${binds.bind(cells[index])}`).join(' AND ')})`).join(' OR ')})`);
}

/** A predicate that holds where a row's group and `bounds` layout is one of the retained ones. */
function keptLayouts(binds: Binds, groups: readonly GroupColumn[], selected: Selected): string {
  return `(${selected.cells
    .map((cells, index) => {
      const bounds = selected.bounds?.[index] ?? [];
      const layout = bounds.length ? `bounds = ARRAY[${bounds.map((bound) => `${binds.bind(bound)}::DOUBLE`).join(', ')}]` : 'cardinality(bounds) = 0';
      return `(${[...groups.map(([name], at) => `${name} IS NOT DISTINCT FROM ${binds.bind(cells[at])}`), layout].join(' AND ')})`;
    })
    .join(' OR ')})`;
}

/** Most identities a group selection returns: up to 20 are all kept, a 21st keeps only the first 10. */
const SELECTED = MAX_SERIES + 1;
/** Groups kept when the selection found more than {@link MAX_SERIES}. */
const FOCUSED = 10;

/** `, name`… of the group columns, or `` with none. */
const names = (groups: readonly GroupColumn[]) => groups.map(([name]) => `, ${name}`).join('');
/** `, sql AS name`… of the group columns. */
const reads = (groups: readonly GroupColumn[]) => groups.map(([name, sql]) => `, ${sql} AS ${name}`).join('');
/** The group column names alone, comma separated. */
const keyList = (groups: readonly GroupColumn[]) => groups.map(([name]) => name).join(', ');

/** A point's value as a double: an integer point exactly where it fits, else its double. */
const DOUBLE_VALUE = 'coalesce(CAST(int_value AS DOUBLE), double_value)';
/** A point's integer value as an exact decimal; null for a double point. */
const INTEGER_VALUE = 'CAST(int_value AS DECIMAL(38, 0))';
/** Nanoseconds since the epoch of an instant column, for spacing arithmetic. */
const nanosOf = (instant: string) => `CAST(arrow_cast(${instant}, 'Timestamp(Nanosecond, None)') AS BIGINT)`;

/** The cumulative-counter reset and increase stage over `samples`, shared by the chart and its group selection. */
function counterIncrease(): string {
  return (
    `min(t) AS first_t, max(t) AS last_t, count(*) AS n, first_value(v ORDER BY t) AS first_v, ` +
    `CASE WHEN count(i) = count(*) THEN CAST(sum(CASE WHEN previous_time IS NULL OR start = sample_time THEN CAST(0 AS DECIMAL(38, 0)) ` +
    `WHEN start <> previous_start OR i < previous_i THEN i ELSE i - previous_i END) AS DOUBLE) ` +
    `ELSE sum(CASE WHEN previous_time IS NULL OR start = sample_time THEN 0.0 WHEN start <> previous_start OR v < previous_v THEN v ELSE v - previous_v END) END AS increase`
  );
}

/** The edge extrapolation stages after `observed`: intervals from `start`/`end` instants, extensions and the extrapolated increase. */
function counterExtrapolation(start: string, end: string): string {
  return (
    `intervals AS (SELECT *, (last_t - first_t) / 1e9 AS sampled_seconds, (last_t - first_t) / 1e9 / (n - 1) AS spacing, ` +
    `(first_t - ${nanosOf(start)}) / 1e9 AS to_start, (${nanosOf(end)} - last_t) / 1e9 AS to_end, (${nanosOf(end)} - ${nanosOf(start)}) / 1e9 AS window_seconds FROM observed), ` +
    `extensions AS (SELECT *, CASE WHEN to_start < spacing * 1.1 THEN to_start ELSE spacing / 2 END AS start_extension, ` +
    `CASE WHEN to_end < spacing * 1.1 THEN to_end ELSE spacing / 2 END AS end_extension FROM intervals), ` +
    `per_series_increase AS (SELECT *, increase * (sampled_seconds + CASE WHEN increase > 0 AND first_v >= 0 ` +
    `THEN least(start_extension, sampled_seconds * first_v / increase) ELSE start_extension END + end_extension) / sampled_seconds AS extrapolated_increase FROM extensions)`
  );
}

/** One statement of a metric read, with its row cap. */
interface Planned extends Executed {
  readonly rows: number;
}

/**
 * The group selection of a grouped or apart numeric metric: each group's
 * measure over the range, largest first, at most {@link SELECTED}. A gauge's
 * and a non-monotonic sum's measure aggregates each series' mean; a delta's
 * sums its increases; a counter's sums each series' reset-aware, edge-
 * extrapolated increase over a window ending at the range's end that spans
 * the range and at least one rate window.
 */
function numericSelection(input: MetricInput, family: Exclude<Family, 'histogram'>, range: AbsoluteRange, resolution: MetricResolution, predicate?: string): Planned {
  const binds = new Binds();
  if (family === 'counter') {
    const from = binds.bind(new Date(Math.min(Date.parse(range.from), Date.parse(range.to) - resolution.window * 1000)).toISOString());
    const to = binds.bind(range.to);
    binds.clauses.push(`time_unix_nano >= ${from}::timestamptz AND time_unix_nano <= ${to}::timestamptz`);
    const groups = groupColumns(input, binds);
    selectPoints(input, family, binds, predicate);
    const sql =
      `WITH samples AS (SELECT series_id${reads(groups)}, time_unix_nano AS sample_time, ${nanosOf('time_unix_nano')} AS t, start_time_unix_nano AS start, ` +
      `${INTEGER_VALUE} AS i, ${DOUBLE_VALUE} AS v, lag(time_unix_nano) OVER series AS previous_time, lag(start_time_unix_nano) OVER series AS previous_start, ` +
      `lag(${INTEGER_VALUE}) OVER series AS previous_i, lag(${DOUBLE_VALUE}) OVER series AS previous_v ` +
      `FROM ${SIGNALS.metrics.table} WHERE ${binds.sql} WINDOW series AS (PARTITION BY series_id ORDER BY time_unix_nano)), ` +
      `observed AS (SELECT series_id${names(groups)}, ${counterIncrease()} FROM samples GROUP BY series_id${names(groups)} HAVING count(*) >= 2 AND max(t) > min(t)), ` +
      `${counterExtrapolation(`${from}::timestamptz`, `${to}::timestamptz`)} ` +
      `SELECT ${keyList(groups)}, sum(extrapolated_increase) AS measure FROM per_series_increase GROUP BY ${keyList(groups)} ORDER BY measure DESC NULLS LAST, ${keyList(groups)} LIMIT ${SELECTED}`;
    return { sql, params: binds.params, rows: SELECTED };
  }
  binds.clauses.push(`time_unix_nano >= ${binds.bind(range.from)}::timestamptz AND time_unix_nano < ${binds.bind(range.to)}::timestamptz`);
  const groups = groupColumns(input, binds);
  selectPoints(input, family, binds, predicate);
  const series = `${groups.map(([name, sql]) => `${sql} AS ${name}`).join(', ')}, series_id`;
  const per =
    family === 'delta'
      ? `CASE WHEN count(int_value) = count(*) THEN CAST(sum(${INTEGER_VALUE}) AS DOUBLE) ELSE sum(${DOUBLE_VALUE}) END AS measured`
      : `avg(${DOUBLE_VALUE}) AS measured`;
  const across = family === 'delta' ? 'sum' : AGGREGATE[input.aggregation ?? (family === 'gauge' ? 'mean' : 'sum')];
  const sql =
    `WITH per_series AS (SELECT ${series}, ${per} FROM ${SIGNALS.metrics.table} WHERE ${binds.sql} GROUP BY ${keyList(groups)}, series_id) ` +
    `SELECT ${keyList(groups)}, ${across}(measured) AS measure FROM per_series GROUP BY ${keyList(groups)} ORDER BY measure DESC NULLS LAST, ${keyList(groups)} LIMIT ${SELECTED}`;
  return { sql, params: binds.params, rows: SELECTED };
}

/** Rows a numeric chart over date-binned windows reads: {@link MAX_SERIES} groups by at most 201 windows. */
const PLOT_ROWS = MAX_SERIES * 201;
/** Rows a timeline or distribution reads: {@link MAX_SERIES} groups by at most 301 evaluations or buckets. */
const TIMELINE_ROWS = MAX_SERIES * (EVALUATIONS + 1);
/** Bytes one metric statement reads. */
const PLOT_BYTES = 16 * 1024 * 1024;

/** The Latest, Max and Mean window columns over `value` by `part`, and over exact text where the chart keeps one. */
function legend(part: string, exact: boolean): string {
  const over = part ? `PARTITION BY ${part}` : '';
  if (!exact)
    return (
      `CAST(last_value(value) OVER (${over} ORDER BY at ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS VARCHAR) AS latest, ` +
      `CAST(max(value) OVER grouped AS VARCHAR) AS max, CAST(avg(value) OVER grouped AS VARCHAR) AS mean`
    );
  return (
    `last_value(text) OVER (${over} ORDER BY at ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS latest, ` +
    `first_value(text) OVER (${over} ORDER BY value DESC NULLS LAST, tie DESC NULLS LAST) AS max, ` +
    `CASE WHEN count(exact_value) OVER grouped = count(*) OVER grouped THEN CAST(avg(exact_value) OVER grouped AS VARCHAR) ELSE CAST(avg(value) OVER grouped AS VARCHAR) END AS mean`
  );
}

/**
 * The chart statement of a numeric metric, for the retained groups when
 * grouped. A gauge or non-monotonic sum takes each series' last value per
 * window, then the mean (gauge) or sum across series, integers kept exact; a
 * delta sum adds each series' increments per window and divides by the
 * window's seconds; a cumulative counter evaluates every step, counting each
 * series' reset-aware increase over the rate window ending there, extrapolated
 * to the window's edges, as a rate before the series aggregate. Every row
 * carries its line's Latest, Max and Mean.
 */
function numericChart(input: MetricInput, family: Exclude<Family, 'histogram'>, range: AbsoluteRange, resolution: MetricResolution, predicate?: string, selected?: Selected): Planned {
  const binds = new Binds();
  const across = AGGREGATE[input.aggregation ?? (family === 'gauge' ? 'mean' : 'sum')];
  if (family === 'counter') {
    const [from, to, step, window] = [range.from, range.to, `${resolution.step} seconds`, `${resolution.window} seconds`].map((value) => binds.bind(value));
    binds.clauses.push(`time_unix_nano >= ${from}::timestamptz - ${window}::interval AND time_unix_nano <= ${to}::timestamptz`);
    const groups = groupColumns(input, binds);
    selectPoints(input, family, binds, predicate);
    if (selected) keepGroups(binds, groups, selected);
    const unit = binds.bind(input.unit);
    const part = keyList(groups);
    const sql =
      `WITH evaluations AS (SELECT unnest(generate_series(${from}::timestamptz, ${to}::timestamptz, ${step}::interval)) AS at), ` +
      `points AS (SELECT series_id${reads(groups)}, time_unix_nano, start_time_unix_nano, ${INTEGER_VALUE} AS i, ${DOUBLE_VALUE} AS v FROM ${SIGNALS.metrics.table} WHERE ${binds.sql}), ` +
      `samples AS (SELECT e.at, e.at - ${window}::interval AS window_start, p.series_id${groups.map(([name]) => `, p.${name}`).join('')}, p.time_unix_nano AS sample_time, ` +
      `${nanosOf('p.time_unix_nano')} AS t, p.start_time_unix_nano AS start, p.i, p.v, lag(p.time_unix_nano) OVER series AS previous_time, ` +
      `lag(p.start_time_unix_nano) OVER series AS previous_start, lag(p.i) OVER series AS previous_i, lag(p.v) OVER series AS previous_v ` +
      `FROM points p JOIN evaluations e ON p.time_unix_nano >= e.at - ${window}::interval AND p.time_unix_nano <= e.at ` +
      `WINDOW series AS (PARTITION BY e.at, p.series_id ORDER BY p.time_unix_nano)), ` +
      `observed AS (SELECT at, window_start, series_id${names(groups)}, ${counterIncrease()} FROM samples GROUP BY at, window_start, series_id${names(groups)} HAVING count(*) >= 2 AND max(t) > min(t)), ` +
      `${counterExtrapolation('window_start', 'at')}, ` +
      `rates AS (SELECT at${names(groups)}, ${across}(extrapolated_increase / window_seconds) AS value FROM per_series_increase GROUP BY at${names(groups)}) ` +
      `SELECT at, 'sum' AS metric_type, ${unit}::text AS unit, 2 AS aggregation_temporality, TRUE AS is_monotonic${names(groups)}, value, ${legend(part, false)} ` +
      `FROM rates WINDOW grouped AS (${part ? `PARTITION BY ${part}` : ''}) ORDER BY at`;
    return { sql, params: binds.params, rows: TIMELINE_ROWS };
  }
  binds.clauses.push(`time_unix_nano >= ${binds.bind(range.from)}::timestamptz AND time_unix_nano < ${binds.bind(range.to)}::timestamptz`);
  const bucket = binds.bind(bucketFor(range));
  const groups = groupColumns(input, binds);
  selectPoints(input, family, binds, predicate);
  if (selected) keepGroups(binds, groups, selected);
  const part = [...MEANING, ...groups.map(([name]) => name)].join(', ');
  const head = `SELECT date_bin(${bucket}::interval, time_unix_nano) AS at, ${MEANING.join(', ')}${reads(groups)}, series_id, `;
  const source = `FROM ${SIGNALS.metrics.table} WHERE ${binds.sql} GROUP BY at, ${part}, series_id`;
  if (family === 'delta') {
    const seconds = binds.bind(bucketWidth(range) / 1000);
    const sql =
      `WITH per_series AS (${head}sum(${INTEGER_VALUE}) AS integer_increase, sum(${DOUBLE_VALUE}) AS increase, count(int_value) = count(*) AS integer_only ${source}), ` +
      `rates AS (SELECT at, ${part}, CASE WHEN bool_and(integer_only) THEN CAST(${across}(integer_increase) AS DOUBLE) ELSE ${across}(increase) END / ${seconds} AS value FROM per_series GROUP BY at, ${part}) ` +
      `SELECT at, ${part}, value, ${legend(part, false)} FROM rates WINDOW grouped AS (PARTITION BY ${part}) ORDER BY at`;
    return { sql, params: binds.params, rows: PLOT_ROWS };
  }
  const sql =
    `WITH per_series AS (${head}last_value(${DOUBLE_VALUE} ORDER BY time_unix_nano) AS value, last_value(${INTEGER_VALUE} ORDER BY time_unix_nano) AS integer_value ${source}), ` +
    `bucket_values AS (SELECT at, ${part}, ${across}(value) AS value, CASE WHEN count(integer_value) = count(*) THEN CAST(${across}(integer_value) AS DECIMAL(38, 4)) END AS exact_value FROM per_series GROUP BY at, ${part}), ` +
    // Windows whose doubles tie compare exactly: a double window by its own exact value, so the exactly larger wins whichever representation it has.
    `rendered AS (SELECT *, coalesce(CAST(exact_value AS VARCHAR), CAST(value AS VARCHAR)) AS text, coalesce(exact_value, CASE WHEN abs(value) < 1e19 THEN CAST(value AS DECIMAL(38, 4)) END) AS tie FROM bucket_values) ` +
    `SELECT at, ${part}, value, CAST(exact_value AS VARCHAR) AS exact_value, text, ${legend(part, true)} FROM rendered WINDOW grouped AS (PARTITION BY ${part}) ORDER BY at`;
  return { sql, params: binds.params, rows: PLOT_ROWS };
}

/**
 * The per-point, per-bucket histogram increments over `points`: a delta
 * point counts as recorded; a cumulative point counts its increase over the
 * series' previous point, nothing as its series' first or a zero-duration
 * start, its whole value after a known reset (a changed start, a smaller
 * count or a smaller bucket), and an unknown bucket increase across a layout
 * change. `partition` is the series window (`series_id` or `at, series_id`).
 */
function histogramIncrements(partition: string): string {
  return (
    `previous AS (SELECT *, lag(t) OVER series AS previous_time, lag(started) OVER series AS previous_start, lag(bounds) OVER series AS previous_bounds, ` +
    `lag(buckets) OVER series AS previous_buckets, lag(n) OVER series AS previous_count, lag(s) OVER series AS previous_sum` +
    `${partition === 'series_id' ? '' : ', min(t) OVER whole_series AS first_time, max(t) OVER whole_series AS last_time, count(*) OVER whole_series AS sample_count, first_value(n) OVER series_full AS first_count'} ` +
    `FROM ${partition === 'series_id' ? 'points' : 'samples'} WINDOW series AS (PARTITION BY ${partition} ORDER BY t)` +
    `${partition === 'series_id' ? '' : `, whole_series AS (PARTITION BY ${partition}), series_full AS (PARTITION BY ${partition} ORDER BY t ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)`}), ` +
    `expanded AS (SELECT *, unnest(generate_series(1, CAST(cardinality(buckets) AS BIGINT))) AS bucket_index FROM previous), ` +
    `bucket_samples AS (SELECT *, array_element(buckets, bucket_index) AS bucket_count, array_element(previous_buckets, bucket_index) AS previous_bucket_count FROM expanded), ` +
    `flags AS (SELECT *, coalesce(started <> previous_start, FALSE) OR coalesce(n < previous_count, FALSE) AS known_reset, ` +
    `previous_time IS NOT NULL AND bounds IS DISTINCT FROM previous_bounds AS layout_changed, ` +
    `bool_or(CASE WHEN bounds IS NOT DISTINCT FROM previous_bounds THEN bucket_count < previous_bucket_count ELSE FALSE END) OVER (PARTITION BY ${partition}, t) AS bucket_decreased FROM bucket_samples), ` +
    `increments AS (SELECT *, CASE WHEN aggregation_temporality = 1 THEN bucket_count WHEN previous_time IS NULL OR started = t THEN 0 ` +
    `WHEN known_reset OR bucket_decreased THEN bucket_count WHEN layout_changed THEN NULL ELSE bucket_count - previous_bucket_count END AS bucket_increase, ` +
    `CASE WHEN aggregation_temporality = 1 THEN n WHEN previous_time IS NULL OR started = t THEN 0 WHEN known_reset OR bucket_decreased THEN n ELSE n - previous_count END AS count_increase, ` +
    `CASE WHEN aggregation_temporality = 1 THEN s WHEN previous_time IS NULL OR started = t THEN 0.0 WHEN known_reset OR bucket_decreased THEN s ELSE s - previous_sum END AS sum_increase FROM flags)`
  );
}

/** The histogram point columns every histogram statement reads, with its group columns; lists cast to one plain element type, whichever file or stage they come from. */
const histogramPoints = (groups: readonly GroupColumn[]) =>
  `SELECT series_id, unit, aggregation_temporality${reads(groups)}, time_unix_nano AS t, start_time_unix_nano AS started, CAST(explicit_bounds AS DOUBLE[]) AS bounds, ` +
  `CAST(bucket_counts AS DECIMAL(38, 0)[]) AS buckets, CAST(histogram_count AS DECIMAL(38, 0)) AS n, histogram_sum AS s FROM ${SIGNALS.metrics.table}`;

/**
 * The shared group selection of a histogram: its groups and layouts by
 * observation-count increase over the range (a cumulative series' reset-aware
 * increase extrapolated to the window's edges, over a window that spans the
 * range and at least one rate window), largest first, at most
 * {@link SELECTED}. Every view of the same selection reuses it.
 */
function histogramSelection(input: MetricInput, range: AbsoluteRange, resolution: MetricResolution, predicate?: string): Planned {
  const binds = new Binds();
  const cumulative = input.temporality === 2;
  const from = binds.bind(cumulative ? new Date(Math.min(Date.parse(range.from), Date.parse(range.to) - resolution.window * 1000)).toISOString() : range.from);
  const to = binds.bind(range.to);
  binds.clauses.push(`time_unix_nano >= ${from}::timestamptz AND ((aggregation_temporality = 1 AND time_unix_nano < ${to}::timestamptz) OR (aggregation_temporality = 2 AND time_unix_nano <= ${to}::timestamptz))`);
  const groups = groupColumns(input, binds);
  selectPoints(input, 'histogram', binds, predicate);
  const key = `${names(groups)}, aggregation_temporality, bounds`;
  const sql =
    `WITH points AS (${histogramPoints(groups)} WHERE ${binds.sql}), ${histogramIncrements('series_id')}, ` +
    `observed AS (SELECT series_id, unit, aggregation_temporality, bounds${names(groups)}, count_increase, min(${nanosOf('t')}) OVER whole AS first_t, max(${nanosOf('t')}) OVER whole AS last_t, ` +
    `count(*) OVER whole AS n, first_value(CAST(n AS DOUBLE)) OVER ordered AS first_v, sum(count_increase) OVER whole AS increase FROM increments WHERE bucket_index = 1 ` +
    `WINDOW whole AS (PARTITION BY series_id), ordered AS (PARTITION BY series_id ORDER BY t ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)), ` +
    `intervals AS (SELECT *, (last_t - first_t) / 1e9 AS sampled_seconds, (last_t - first_t) / 1e9 / nullif(n - 1, 0) AS spacing, ` +
    `(first_t - ${nanosOf(`${from}::timestamptz`)}) / 1e9 AS to_start, (${nanosOf(`${to}::timestamptz`)} - last_t) / 1e9 AS to_end FROM observed), ` +
    `extensions AS (SELECT *, CASE WHEN to_start < spacing * 1.1 THEN to_start ELSE spacing / 2 END AS start_extension, CASE WHEN to_end < spacing * 1.1 THEN to_end ELSE spacing / 2 END AS end_extension FROM intervals), ` +
    `contributions AS (SELECT *, CASE WHEN aggregation_temporality = 1 THEN CAST(count_increase AS DOUBLE) WHEN n >= 2 AND sampled_seconds > 0 THEN CAST(count_increase AS DOUBLE) * (sampled_seconds + ` +
    `CASE WHEN increase > 0 AND first_v >= 0 THEN least(start_extension, sampled_seconds * first_v / CAST(increase AS DOUBLE)) ELSE start_extension END + end_extension) / sampled_seconds END AS observation_increase FROM extensions) ` +
    `SELECT ${groups.map(([name]) => `${name}, `).join('')}unit, aggregation_temporality, bounds AS explicit_bounds, sum(observation_increase) AS measure FROM contributions ` +
    `WHERE aggregation_temporality = 1 OR (n >= 2 AND sampled_seconds > 0) GROUP BY unit${key} ORDER BY measure DESC NULLS LAST${key} LIMIT ${SELECTED}`;
  return { sql, params: binds.params, rows: SELECTED };
}

/**
 * The selected view's statement of a histogram, for the retained groups and
 * layouts. Percentiles and Observation rate evaluate every step: a delta
 * point counts in the step it falls in, a cumulative series counts its
 * reset-aware increase over the rate window ending there, scaled to the
 * window's edges. Percentiles reads the mean of recorded sums and the p50,
 * p95 and p99 interpolated inside the bucket holding each rank, a rank in
 * the unbounded top bucket reading that bucket's lower bound; Observation
 * rate sums per-series observation rates. Distribution counts each bucket's
 * increase over the whole range, unknown where any contribution is.
 */
function histogramChart(input: MetricInput, view: HistogramView, range: AbsoluteRange, resolution: MetricResolution, selected: Selected, predicate?: string): Planned {
  const binds = new Binds();
  const [from, to] = [binds.bind(range.from), binds.bind(range.to)];
  if (view === 'distribution') {
    binds.clauses.push(`time_unix_nano >= ${from}::timestamptz AND time_unix_nano < ${to}::timestamptz`);
    const groups = groupColumns(input, binds);
    selectPoints(input, 'histogram', binds, predicate);
    keepGroups(binds, groups, selected);
    const key = `unit, aggregation_temporality, bounds${names(groups)}`;
    const sql =
      `WITH points AS (${histogramPoints(groups)} WHERE ${binds.sql}), ${histogramIncrements('series_id')} ` +
      `SELECT ${groups.map(([name]) => `${name}, `).join('')}unit, aggregation_temporality, bounds AS explicit_bounds, bucket_index, ` +
      `CASE WHEN count(bucket_increase) = count(*) THEN sum(bucket_increase) END AS count FROM increments WHERE ${keptLayouts(binds, groups, selected)} ` +
      `GROUP BY ${key}, bucket_index ORDER BY aggregation_temporality, bounds${names(groups)}, bucket_index`;
    return { sql, params: binds.params, rows: TIMELINE_ROWS };
  }
  const [step, window] = [binds.bind(`${resolution.step} seconds`), binds.bind(`${resolution.window} seconds`)];
  binds.clauses.push(`time_unix_nano >= ${from}::timestamptz - ${window}::interval AND time_unix_nano <= ${to}::timestamptz`);
  const groups = groupColumns(input, binds);
  selectPoints(input, 'histogram', binds, predicate);
  keepGroups(binds, groups, selected);
  const key = `at, unit, aggregation_temporality, bounds${names(groups)}`;
  const prefix =
    `WITH evaluations AS (SELECT unnest(generate_series(${from}::timestamptz, ${to}::timestamptz, ${step}::interval)) AS at), ` +
    `points AS (${histogramPoints(groups)} WHERE ${binds.sql}), ` +
    `samples AS (SELECT e.at, p.*, CASE WHEN aggregation_temporality = 2 THEN e.at - ${window}::interval ELSE e.at END AS window_start, ` +
    `CASE WHEN aggregation_temporality = 2 THEN e.at ELSE e.at + ${step}::interval END AS window_end FROM points p JOIN evaluations e ON ` +
    `((p.aggregation_temporality = 2 AND p.t >= e.at - ${window}::interval AND p.t <= e.at) OR (p.aggregation_temporality = 1 AND p.t >= e.at AND p.t < e.at + ${step}::interval ` +
    `AND p.t >= ${from}::timestamptz AND p.t < ${to}::timestamptz))), ${histogramIncrements('at, series_id')}, ` +
    `series_totals AS (SELECT *, sum(CASE WHEN bucket_index = 1 THEN count_increase ELSE 0 END) OVER (PARTITION BY at, series_id) AS total_count_increase, ` +
    `(${nanosOf('last_time')} - ${nanosOf('first_time')}) / 1e9 AS sampled_seconds, (${nanosOf('first_time')} - ${nanosOf('window_start')}) / 1e9 AS to_start, ` +
    `(${nanosOf('window_end')} - ${nanosOf('last_time')}) / 1e9 AS to_end, (${nanosOf('window_end')} - ${nanosOf('window_start')}) / 1e9 AS window_seconds FROM increments), ` +
    `spacing AS (SELECT *, sampled_seconds / nullif(sample_count - 1, 0) AS spacing FROM series_totals), ` +
    `extensions AS (SELECT *, CASE WHEN to_start < spacing * 1.1 THEN to_start ELSE spacing / 2 END AS start_extension, CASE WHEN to_end < spacing * 1.1 THEN to_end ELSE spacing / 2 END AS end_extension FROM spacing), ` +
    `scaled AS (SELECT *, CASE WHEN aggregation_temporality = 1 THEN 1.0 WHEN sample_count >= 2 AND sampled_seconds > 0 THEN (sampled_seconds + CASE WHEN total_count_increase > 0 AND first_count >= 0 ` +
    `THEN least(start_extension, sampled_seconds * CAST(first_count AS DOUBLE) / CAST(total_count_increase AS DOUBLE)) ELSE start_extension END + end_extension) / sampled_seconds / window_seconds END AS scale FROM extensions), ` +
    `normalized AS (SELECT *, CAST(bucket_increase AS DOUBLE) * scale AS bucket_weight, CAST(count_increase AS DOUBLE) * scale AS observation_count, sum_increase * scale AS observation_sum, ` +
    `CASE WHEN aggregation_temporality = 1 THEN CAST(count_increase AS DOUBLE) / window_seconds ELSE CAST(count_increase AS DOUBLE) * scale END AS observation_rate FROM scaled WHERE scale IS NOT NULL)`;
  const kept = keptLayouts(binds, groups, selected);
  const out = `${groups.map(([name]) => `${name}, `).join('')}at, unit, aggregation_temporality, bounds AS explicit_bounds`;
  if (view === 'rate') {
    const sql = `${prefix} SELECT ${out}, sum(observation_rate) AS rate FROM normalized WHERE bucket_index = 1 AND ${kept} GROUP BY ${key} ORDER BY at, aggregation_temporality, bounds${names(groups)}`;
    return { sql, params: binds.params, rows: TIMELINE_ROWS };
  }
  const part = `PARTITION BY ${key}`;
  const sql =
    `${prefix}, grouped_buckets AS (SELECT ${key}, bucket_index, CASE WHEN count(bucket_weight) = count(*) THEN sum(bucket_weight) END AS bucket_weight, ` +
    `CASE WHEN count(observation_sum) = count(*) THEN sum(observation_sum) END AS observation_sum, sum(observation_count) AS observation_count FROM normalized WHERE ${kept} GROUP BY ${key}, bucket_index), ` +
    `ranks AS (SELECT *, bool_and(bucket_weight IS NOT NULL) OVER whole AS complete, sum(bucket_weight) OVER whole AS population, sum(bucket_weight) OVER prefix AS cumulative_count, ` +
    `coalesce(sum(bucket_weight) OVER preceding, 0.0) AS count_before, CASE WHEN bucket_index = 1 THEN 0.0 ELSE array_element(bounds, bucket_index - 1) END AS lower_bound, ` +
    `array_element(bounds, bucket_index) AS upper_bound FROM grouped_buckets WINDOW whole AS (${part}), prefix AS (${part} ORDER BY bucket_index ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), ` +
    `preceding AS (${part} ORDER BY bucket_index ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING)), ` +
    `candidates AS (SELECT r.*, q.q, CASE WHEN NOT complete OR population <= 0 THEN NULL WHEN upper_bound IS NULL THEN CASE WHEN cardinality(bounds) > 0 THEN lower_bound END ` +
    `WHEN bucket_index = 1 AND upper_bound <= 0 THEN upper_bound ELSE lower_bound + (upper_bound - lower_bound) * (q.q * population - count_before) / nullif(bucket_weight, 0) END AS estimate, ` +
    `complete AND population > 0 AND upper_bound IS NULL AND cardinality(bounds) > 0 AS is_lower_bound FROM ranks r CROSS JOIN (VALUES (0.50), (0.95), (0.99)) AS q(q) ` +
    `WHERE (complete AND population > 0 AND count_before < q.q * population AND cumulative_count >= q.q * population) OR (bucket_index = 1 AND (NOT complete OR population <= 0))) ` +
    `SELECT ${out}, max(observation_sum / nullif(observation_count, 0)) AS mean, max(estimate) FILTER (WHERE q = 0.50) AS p50, max(estimate) FILTER (WHERE q = 0.95) AS p95, ` +
    `max(estimate) FILTER (WHERE q = 0.99) AS p99, bool_or(is_lower_bound) FILTER (WHERE q = 0.50) AS p50_is_lower_bound, bool_or(is_lower_bound) FILTER (WHERE q = 0.95) AS p95_is_lower_bound, ` +
    `bool_or(is_lower_bound) FILTER (WHERE q = 0.99) AS p99_is_lower_bound FROM candidates GROUP BY ${key} ORDER BY at, aggregation_temporality, bounds${names(groups)}`;
  return { sql, params: binds.params, rows: TIMELINE_ROWS };
}

/**
 * The cadence probe of a cumulative metric: the most samples any of its
 * series holds in the `seconds` before the range's end.
 */
export function cadenceQuery(input: MetricInput, range: AbsoluteRange, seconds: number): Executed {
  const binds = new Binds();
  const end = binds.bind(range.to);
  binds.clauses.push(`time_unix_nano > ${end}::timestamptz - ${binds.bind(`${seconds} seconds`)}::interval AND time_unix_nano <= ${end}::timestamptz`);
  binds.clauses.push(`metric_name = ${binds.bind(input.metric)}`, `unit = ${binds.bind(input.unit)}`);
  binds.clauses.push(input.type === 'histogram' ? "metric_type = 'histogram' AND aggregation_temporality = 2" : "metric_type = 'sum' AND aggregation_temporality = 2 AND is_monotonic");
  return { sql: `SELECT max(samples) AS samples FROM (SELECT series_id, count(*) AS samples FROM ${SIGNALS.metrics.table} WHERE ${binds.sql} GROUP BY series_id) AS series_counts`, params: binds.params };
}

/**
 * Measure a cumulative timeline's export cadence: probe ten minutes before
 * the range's end, and an hour only when that measures nothing. `null` when
 * neither measures a cadence or the metric has no cumulative timeline; a
 * failed probe is its problem.
 */
export async function loadMetricCadence(input: MetricInput, context: LoadContext): Promise<Loaded<{ readonly cadence: number | null }>> {
  const range = rangeOf(input.range, context);
  if ('code' in range) return { state: 'error', problem: range };
  if (!refinable(input)) return { state: 'populated', data: { cadence: null } };
  for (const seconds of CADENCE_PROBES) {
    const probe = cadenceQuery(input, range, seconds);
    const [read] = await context.executor.run([query(probe.sql, probe.params, 1)], context.signal);
    if (!read.ok) return failed(read.problem);
    const cadence = snapCadence(seconds, numeric(read.value.rows[0]?.[0] ?? 0));
    if (cadence !== null) return { state: 'populated', data: { cadence } };
  }
  return { state: 'populated', data: { cadence: null } };
}

/** One metric's series in {@link SERIES_TABLE} over the hours `range` overlaps, under the WHERE and predicate. */
function metricSeriesBinds(input: Pick<MetricInput, 'metric' | 'where'>, range: AbsoluteRange, predicate?: string): Binds {
  const filters = SIGNALS.metrics.filters as readonly string[];
  for (const { column } of input.where ?? []) if (!filters.includes(column)) throw new Error(`${column} is not a metrics column`);
  const binds = Binds.hours(range);
  binds.clauses.push(`metric_name = ${binds.bind(input.metric)}`);
  return binds.where(input.where).predicate(predicate);
}

/**
 * The recorded resource, scope and attributes of `series`, by `series_id`,
 * each as its JSON text from the series index's newest hour in the range:
 * the only read of whole attribute sets for a chart, and only for the
 * plotted series.
 */
export function seriesLabelsQuery(input: Pick<MetricInput, 'metric' | 'where'>, range: AbsoluteRange, series: readonly string[], predicate?: string): Executed {
  const binds = metricSeriesBinds(input, range, predicate);
  binds.clauses.push(`series_id IN (${series.map((id) => `decode(${binds.bind(id)}, 'hex')`).join(', ')})`);
  const newest = (column: string) => `last_value(${column} ORDER BY hour_unix_nano)`;
  return {
    sql:
      `SELECT encode(series_id, 'hex') AS series, to_json(${newest('resource_attributes')}) AS resource, ${newest('scope_name')} AS scope_name, ${newest('scope_version')} AS scope_version, ` +
      `to_json(${newest('scope_attributes')}) AS scope, to_json(${newest('attributes')}) AS attributes FROM ${SERIES_TABLE} WHERE ${binds.sql} GROUP BY series_id`,
    params: binds.params
  };
}

/** Most series whose attribute sets suggest group keys. */
const KEY_SAMPLE = 100;

/** The attribute sets of at most {@link KEY_SAMPLE} of the metric's series in range, whose keys the view offers to group by. */
export function groupKeysQuery(input: Pick<MetricInput, 'metric' | 'where'>, range: AbsoluteRange, predicate?: string): Executed {
  const binds = metricSeriesBinds(input, range, predicate);
  return {
    sql: `SELECT to_json(attributes) AS attributes, to_json(resource_attributes) AS resource, to_json(scope_attributes) AS scope FROM ${SERIES_TABLE} WHERE ${binds.sql} LIMIT ${KEY_SAMPLE}`,
    params: binds.params
  };
}

/**
 * The keys a metric's group-by picker offers: the promoted columns, then the
 * keys its sampled series record. Read only when the reader opens the picker,
 * never with the metric's chart. A failed sample offers the promoted columns
 * alone, since any key can still be typed; a refused predicate issues no read.
 */
export async function loadMetricKeys(input: Pick<MetricInput, 'metric' | 'where' | 'where_sql' | 'range'>, context: LoadContext): Promise<Loaded<readonly string[]>> {
  const range = rangeOf(input.range, context);
  if ('code' in range) return { state: 'error', problem: range };
  const predicate = await predicateFor(SIGNALS.metrics.table, input.where_sql, context);
  if ('state' in predicate) return predicate;
  const keyed = groupKeysQuery(input, range, predicate.sql);
  const [sampled] = await context.executor.run([query(keyed.sql, keyed.params, KEY_SAMPLE, PLOT_BYTES)], context.signal);
  return { state: 'populated', data: sampled.ok ? offeredKeys(sampled.value) : METRIC_GROUP_KEYS };
}

/** The promoted group keys, then each `attributes.`, `resource.` or `scope.` key `read`'s sets record, once each and sorted. */
function offeredKeys(read: QueryResult): readonly string[] {
  const found = new Set<string>();
  read.columns.forEach(({ name }, index) => {
    for (const row of read.rows) {
      if (typeof row[index] !== 'string') continue;
      let set: unknown;
      try {
        set = JSON.parse(row[index]);
      } catch {
        continue;
      }
      if (set && typeof set === 'object' && !Array.isArray(set)) for (const key of Object.keys(set)) found.add(`${name}.${key}`);
    }
  });
  return [...METRIC_GROUP_KEYS, ...[...found].sort()];
}

/** The summary columns every numeric chart row carries for its line, computed by its statement. */
const SUMMARY = ['latest', 'max', 'mean'] as const;

/** Each plotted line's statement-computed Latest, Max and Mean, once per line, keyed by `identity`. */
function plottedSummary(chart: QueryResult, identity: readonly string[]): QueryResult {
  const groups = new Map<string, unknown[]>();
  const columns = [...identity, ...SUMMARY].map((name) => columnIndex(chart, name));
  for (const row of chart.rows) {
    const cells = columns.map((index) => row[index]);
    const key = JSON.stringify(cells.slice(0, identity.length));
    if (!groups.has(key)) groups.set(key, cells);
  }
  return { columns: columns.map((index) => chart.columns[index]), rows: [...groups.values()], terminal: chart.terminal };
}

/** Name the read's `g1`… columns by their group keys, and with `labels` replace each series id by its recorded resource, scope and attributes. */
function named(read: QueryResult, keys: readonly string[], labels?: QueryResult): QueryResult {
  const columns = read.columns.map((column) => (/^g\d+$/.test(column.name) ? { ...column, name: keys[Number(column.name.slice(1)) - 1] } : column));
  if (!labels) return { ...read, columns };
  const at = columnIndex(read, 'series');
  const recorded = new Map(labels.rows.map((row) => [row[0], row.slice(1)]));
  const empty = labels.columns.slice(1).map(() => null);
  return {
    columns: [...columns.slice(0, at), ...labels.columns.slice(1), ...columns.slice(at + 1)],
    rows: read.rows.map((row) => [...row.slice(0, at), ...(recorded.get(row[at]) ?? empty), ...row.slice(at + 1)]),
    terminal: read.terminal
  };
}

/** The recorded columns an `apart` series is identified by in place of its id. */
const SERIES_LABELS = ['resource', 'scope_name', 'scope_version', 'scope', 'attributes'] as const;

/** The measure column naming what a Percentiles line plots: `mean`, `p50`, `p95` or `p99`. */
const MEASURE = 'measure';
/** The Percentiles statement's measures, each with its lower-bound flag column where it has one. */
const PERCENTILE_MEASURES = [['mean'], ['p50', 'p50_is_lower_bound'], ['p95', 'p95_is_lower_bound'], ['p99', 'p99_is_lower_bound']] as const;

/**
 * Reshape the Percentiles statement's one row per instant and group into one
 * row per measure: the value as computed, its text marked `≥` where the
 * statement flagged a lower bound. Nothing is recomputed.
 */
function percentileLines(read: QueryResult, keep: readonly string[]): QueryResult {
  const kept = keep.map((name) => columnIndex(read, name));
  const at = columnIndex(read, 'at');
  const rows = read.rows.flatMap((row) =>
    PERCENTILE_MEASURES.map(([measure, flag]) => {
      const value = row[columnIndex(read, measure)] ?? null;
      const bound = flag !== undefined && row[columnIndex(read, flag)] === true;
      return [row[at], ...kept.map((index) => row[index]), measure, value, value === null ? null : `${bound ? '≥ ' : ''}${value}`];
    })
  );
  const columns = (...names: [string, string][]) => names.map(([name, data_type]) => ({ name, data_type, nullable: true }));
  return { columns: [read.columns[at], ...kept.map((index) => read.columns[index]), ...columns([MEASURE, 'Utf8'], ['value', 'Float64'], ['text', 'Utf8'])], rows, terminal: read.terminal };
}

/** A bucket's caption from its layout: `≤ 0.005`, `0.005–0.01`, `> 10`. */
function bucketLabel(bounds: readonly number[], index: number): string {
  if (!bounds.length) return 'all';
  if (index === 0) return `≤ ${fmtNumber(bounds[0])}`;
  if (index >= bounds.length) return `> ${fmtNumber(bounds[bounds.length - 1])}`;
  return `${fmtNumber(bounds[index - 1])}–${fmtNumber(bounds[index])}`;
}

/** Caption each Distribution row by its bucket's bounds, prefixed by its group where several are drawn. Counts stay as read. */
function distributionBars(read: QueryResult, keep: readonly string[]): QueryResult {
  const [bi, ii, ci] = ['explicit_bounds', 'bucket_index', 'count'].map((name) => columnIndex(read, name));
  const cells = (row: readonly unknown[]) => [...keep.map((name) => row[columnIndex(read, name)] ?? null), JSON.stringify(row[bi])];
  const groups = [...new Map(read.rows.map((row) => [JSON.stringify(cells(row)), cells(row)])).values()];
  const captions = identityCaptions(groups);
  const caption = new Map(groups.map((group, index) => [JSON.stringify(group), captions[index]]));
  const rows = read.rows.map((row) => {
    const bucket = bucketLabel(((row[bi] ?? []) as unknown[]).map(numeric), numeric(row[ii]) - 1);
    return [groups.length > 1 ? `${caption.get(JSON.stringify(cells(row)))} ${bucket}` : bucket, row[ci] ?? null];
  });
  return { columns: [{ name: 'bucket', data_type: 'Utf8', nullable: false }, { ...read.columns[ci], name: 'count' }], rows, terminal: read.terminal };
}

/** What each family's chart plots, for its title. */
const PLOTS: Record<Family, string> = {
  gauge: 'latest value per window',
  level: 'latest value per window',
  delta: 'increments per second',
  counter: 'rate per second, reset-aware',
  histogram: ''
};
/** Each histogram view's title. */
const VIEW_TITLES: Record<HistogramView, string> = {
  percentiles: 'mean of recorded sums and p50, p95, p99 estimated from buckets, ≥ marking a lower bound',
  rate: 'observations per second',
  distribution: 'observations per bucket over the range'
};

/**
 * Load one selected metric's one chart over one range and one validated
 * predicate. An ungrouped numeric metric reads its chart alone; a grouped or
 * apart numeric metric and every histogram first select their groups, then
 * read the chart for the retained ones only, with an apart chart's labels
 * read beside it. An empty selection reads no chart; a refused predicate or
 * a type this page does not plot reads nothing. A cumulative timeline reads
 * at the fallback resolution unless `input.cadence` names a measured one.
 */
export async function loadMetric(input: MetricInput, context: LoadContext): Promise<MetricProps> {
  const family = familyOf(input);
  const view = family === 'histogram' ? (input.view ?? 'percentiles') : undefined;
  const title = (suffix = '') => `${input.metric} · ${view ? VIEW_TITLES[view] : PLOTS[family ?? 'gauge']} · ${input.apart ? 'largest series apart' : `${family === 'histogram' ? 'merged' : (input.aggregation ?? (family === 'gauge' ? 'mean' : 'sum'))} across series${input.by?.length ? ` by ${input.by.join(', ')}` : ''}`}${suffix}`;
  const chartInput = (suffix?: string): ChartInput =>
    view === 'distribution'
      ? { type: 'bar', title: title(suffix), sql: '-', x: 'bucket', y: ['count'] }
      : { type: 'timeseries', title: title(suffix), sql: '-', x: 'at', y: ['value'], ...(view === 'rate' ? { unit: '1/s' } : family === 'delta' || family === 'counter' ? { unit: `${input.unit}/s` } : input.unit ? { unit: input.unit } : {}) };
  const stopped = (state: Loaded<never>): MetricProps => ({ input, identity: [], chart: { input: chartInput(), result: state } });
  const range = rangeOf(input.range, context);
  if ('code' in range) return stopped({ state: 'error', problem: range });
  if (!family) return stopped({ state: 'error', problem: inputProblem('Metric', { path: ['type'], message: `${input.type} points are inspected under Recorded points, not plotted` }) });
  const predicate = await predicateFor(SIGNALS.metrics.table, input.where_sql, context);
  if ('state' in predicate) return stopped(predicate);
  const resolution = metricResolution(range, input.cadence);
  const grouped = family === 'histogram' || input.apart || !!input.by?.length;
  const keys = input.apart ? [] : (input.by ?? []);
  const refused = (error: unknown) => stopped({ state: 'error', problem: inputProblem('Metric', { path: ['by'], message: (error as Error).message }) });
  let selection: Planned | undefined;
  let plan: Planned | undefined;
  try {
    // An ungrouped numeric chart is planned now, so a refused input reads nothing; a selected chart is planned for its retained groups.
    selection = !grouped ? undefined : family === 'histogram' ? histogramSelection(input, range, resolution, predicate.sql) : numericSelection(input, family, range, resolution, predicate.sql);
    if (!grouped) plan = numericChart(input, family, range, resolution, predicate.sql);
  } catch (error) {
    return refused(error);
  }
  let selected: Selected | undefined;
  let focused = false;
  if (selection) {
    const [read] = await context.executor.run([query(selection.sql, selection.params, selection.rows, PLOT_BYTES)], context.signal);
    if (!read.ok) return stopped(failed(read.problem));
    focused = read.value.rows.length > MAX_SERIES;
    const rows = read.value.rows.slice(0, focused ? FOCUSED : MAX_SERIES);
    const width = input.apart ? 1 : keys.length;
    selected = {
      cells: rows.map((row) => row.slice(0, width) as QueryParam[]),
      ...(family === 'histogram' ? { bounds: rows.map((row) => ((row[columnIndex(read.value, 'explicit_bounds')] ?? []) as unknown[]).map(numeric)) } : {})
    };
    if (!rows.length) return { input, identity: [], chart: { input: chartInput(), result: { state: 'empty', data: read.value, reason: `No ${input.metric} points in this range.` } } };
  }
  plan ??= family === 'histogram' ? histogramChart(input, view!, range, resolution, selected!, predicate.sql) : numericChart(input, family, range, resolution, predicate.sql, selected);
  const series = input.apart ? selected!.cells.map(([id]) => String(id)) : [];
  const labels = series.length ? seriesLabelsQuery(input, range, series, predicate.sql) : undefined;
  const [chart, labelled] = await context.executor.run(
    [query(plan.sql, plan.params, plan.rows, PLOT_BYTES), ...(labels ? [query(labels.sql, labels.params, series.length)] : [])],
    context.signal
  );
  const noun = input.apart ? 'series' : 'groups';
  const suffix = focused ? ` · the ${FOCUSED} largest of more than ${MAX_SERIES} ${noun}` : '';
  const executed = { sql: plan.sql, params: plan.params };
  const timeline = family === 'counter' || (family === 'histogram' && view !== 'distribution') ? { resolution: { ...resolution, refinable: refinable(input) } } : {};
  const read: typeof chart = !chart.ok || !labelled || labelled.ok ? chart : labelled;
  if (!read.ok) return { input, identity: [], chart: { input: { ...chartInput(suffix), range }, executed, result: failed(read.problem) }, ...timeline };
  const value = named(read.value, keys, labelled?.ok ? labelled.value : undefined);
  const groupCells = input.apart ? [...SERIES_LABELS] : keys;
  const reason = `No ${input.metric} values in this range.`;
  const loaded = (data: QueryResult): Loaded<QueryResult> => (data.rows.length ? { state: 'populated', data } : { state: 'empty', data, reason });
  if (view === 'distribution') return { input, identity: [], chart: { input: chartInput(suffix), executed, result: loaded(distributionBars(value, groupCells)) } };
  if (view) {
    const identity = [...groupCells, 'unit', 'aggregation_temporality', 'explicit_bounds'];
    const shaped = view === 'percentiles' ? percentileLines(value, identity) : { ...value, columns: value.columns.map((column) => (column.name === 'rate' ? { ...column, name: 'value' } : column)) };
    const lines = view === 'percentiles' ? [...identity, MEASURE] : identity;
    return { input, identity: lines, chart: { input: { ...chartInput(suffix), range }, executed, result: loaded(shaped) }, ...timeline };
  }
  const identity = [...MEANING, ...groupCells];
  return {
    input,
    identity,
    chart: { input: { ...chartInput(suffix), range }, executed, result: loaded(value) },
    summary: loaded(plottedSummary(value, identity)),
    ...timeline
  };
}

/** The metric series index: one row per series per hour it has points in, read wherever only series matter. */
const SERIES_TABLE = 'bifrost.metrics.series';

/** Most metric names the rail lists; one more is read to tell that more match. */
export const METRIC_NAMES = 50;

/**
 * The metrics the rail offers under the view's WHERE, read from the series
 * index so its cost follows series, not points: name, type and unit of each,
 * with the temporality and monotonicity that complete its meaning, by name,
 * at most {@link METRIC_NAMES} plus one. `search` keeps names holding it,
 * ignoring case. The selection's own equalities never narrow the rail, so
 * alternatives stay selectable. The WHERE's columns are the series' own; a
 * predicate naming a point-only column is refused by the server.
 */
export function metricNamesQuery(where: readonly Filter[], range: AbsoluteRange, predicate?: string, search?: string): Executed {
  const binds = Binds.hours(range);
  binds.where(beyondSelection(where)).predicate(predicate);
  if (search?.trim()) binds.clauses.push(`strpos(lower(metric_name), lower(${binds.bind(search.trim())})) > 0`);
  const meaning = 'metric_name, metric_type, unit, aggregation_temporality, is_monotonic';
  return {
    sql: `SELECT ${meaning} FROM ${SERIES_TABLE} WHERE ${binds.sql} GROUP BY ${meaning} ORDER BY ${meaning} LIMIT ${METRIC_NAMES + 1}`,
    params: binds.params
  };
}

/** Load the metric rail's names; a refused predicate issues no read. */
export async function loadMetricNames(input: { readonly where?: readonly Filter[]; readonly where_sql?: string; readonly range?: Range; readonly search?: string }, context: LoadContext): Promise<Loaded<QueryResult>> {
  const range = rangeOf(input.range, context);
  if ('code' in range) return { state: 'error', problem: range };
  const predicate = await predicateFor(SIGNALS.metrics.table, input.where_sql, context);
  if ('state' in predicate) return predicate;
  const plan = metricNamesQuery(input.where ?? [], range, predicate.sql, input.search);
  const [read] = await context.executor.run([query(plan.sql, plan.params, METRIC_NAMES + 1)], context.signal);
  if (!read.ok) return failed(read.problem);
  const reason = input.search?.trim() ? `No metric names hold “${input.search.trim()}”.` : emptyList('metrics', beyondSelection(input.where));
  return read.value.rows.length ? { state: 'populated', data: read.value } : { state: 'empty', data: read.value, reason };
}


/** The three overview charts of Traces and Spans, and the totals their headlines read. */
export interface TraceOverviewProps {
  readonly spans: ChartProps;
  readonly errors: ChartProps;
  readonly duration: ChartProps;
  /**
   * `spans, traces, error_traces, span_p95_ms, p95_ms, p50_ms` over the whole
   * range, or the state that stopped either read: the first four over
   * matching spans (`traces` and `error_traces` estimated), the percentiles
   * over the roots of matching traces.
   */
  readonly totals: Loaded<QueryResult>;
}

/**
 * The five trace overview reads, each a plain statement under one range,
 * WHERE and predicate: matching spans and error spans per bucket, root
 * duration p95 and p50 per bucket of traces with a matching span, the
 * matching-span totals, and the root-duration totals. Durations read in
 * milliseconds.
 */
export function traceOverviewQueries(input: { readonly where?: readonly Filter[] }, range: AbsoluteRange, bucket: string, predicate?: string) {
  const spans = SIGNALS.spans;
  const plan = (select: string, roots: boolean, series: boolean) => {
    const binds = Binds.over(spans.time, range);
    const bin = series ? `date_bin(${binds.bind(bucket)}::interval, ${spans.time})` : '';
    binds.where(input.where).predicate(predicate);
    if (roots) binds.roots(spans.table);
    const sql = series
      ? `SELECT ${bin} AS at, ${select} FROM ${spans.table} WHERE ${binds.sql} GROUP BY ${bin} ORDER BY at`
      : `SELECT ${select} FROM ${spans.table} WHERE ${binds.sql}`;
    return { sql, params: binds.params };
  };
  const p = (share: number) => `approx_percentile_cont(duration_nano, ${share}) / 1e6`;
  return {
    spans: plan('count(*) AS spans', false, true),
    errors: plan(`count(*) FILTER (WHERE status_code = ${STATUS_ERROR}) AS errors`, false, true),
    duration: plan(`${p(0.95)} AS p95, ${p(0.5)} AS p50`, true, true),
    totals: plan(`count(*) AS spans, approx_distinct(trace_id) AS traces, approx_distinct(trace_id) FILTER (WHERE status_code = ${STATUS_ERROR}) AS error_traces, ${p(0.95)} AS span_p95_ms`, false, false),
    durations: plan(`${p(0.95)} AS p95_ms, ${p(0.5)} AS p50_ms`, true, false)
  };
}

/** Load the trace overview's five reads together; a failed read fails only what it answers, and one refused predicate refuses every chart with no dependent read. */
export async function loadTraceOverview(input: { readonly where?: readonly Filter[]; readonly where_sql?: string; readonly range?: Range }, context: LoadContext): Promise<TraceOverviewProps> {
  const charts: Record<'spans' | 'errors' | 'duration', Extract<ChartInput, { type: 'timeseries' }>> = {
    spans: { type: 'timeseries', title: 'Spans', sql: '-', x: 'at', y: ['spans'] },
    errors: { type: 'timeseries', title: 'Errors', sql: '-', x: 'at', y: ['errors'] },
    duration: { type: 'timeseries', title: 'Duration', sql: '-', x: 'at', y: ['p95', 'p50'], unit: 'ms' }
  };
  const all = (state: Loaded<never>): TraceOverviewProps => ({
    spans: { input: charts.spans, result: state },
    errors: { input: charts.errors, result: state },
    duration: { input: charts.duration, result: state },
    totals: state
  });
  const range = rangeOf(input.range, context);
  if ('code' in range) return all({ state: 'error', problem: range });
  const predicate = await predicateFor(SIGNALS.spans.table, input.where_sql, context);
  if ('state' in predicate) return all(predicate);
  const plans = traceOverviewQueries(input, range, bucketFor(range), predicate.sql);
  const names = ['spans', 'errors', 'duration', 'totals', 'durations'] as const;
  const [spans, errors, duration, totals, durations] = await context.executor.run(
    names.map((name) => query(plans[name].sql, plans[name].params)),
    context.signal
  );
  const chart = (name: 'spans' | 'errors' | 'duration', read: typeof spans): ChartProps => {
    const chartInput = { ...charts[name], sql: plans[name].sql, range };
    return { input: chartInput, executed: plans[name], result: read.ok ? shapeChart(chartInput, read.value) : failed(read.problem) };
  };
  const whole: Loaded<QueryResult> =
    !totals.ok ? failed(totals.problem)
    : !durations.ok ? failed(durations.problem)
    : { state: 'populated', data: { ...totals.value, columns: [...totals.value.columns, ...durations.value.columns], rows: [[...totals.value.rows[0], ...durations.value.rows[0]]] } };
  return { spans: chart('spans', spans), errors: chart('errors', errors), duration: chart('duration', duration), totals: whole };
}

/** The Observe Overview's selection: one range, and optionally one Service and one environment. */
export interface ObserveOverviewInput {
  readonly service?: string;
  readonly environment?: string;
}

/**
 * Props of the Observe Overview. Each section is its own plain read and its
 * own promise, so a section renders as soon as its read settles and a signal
 * the reader cannot read, or a read that is slow or fails, never holds or
 * blanks the others. `totals` is `requests, errors, error_rate, p50_ms,
 * p95_ms` over the selected root spans of the range, its percentiles
 * approximate; it is `empty` when no root was observed. Each chart's
 * `executed` is the SQL that answered it, so Open in Query and a saved copy
 * rerun exactly what it plots. `services` is a preview of at most
 * {@link OVERVIEW_SERVICES} rows, one per `service_name, service_version,
 * deployment_environment`, counting that Service's entry spans (its server
 * and consumer spans, and trace roots): `requests, errors, error_rate,
 * p95_ms`, highest error rate first. `serviceCount` is `services`, the
 * distinct Service names over the same entry spans, whatever the preview
 * lists, zero when none was observed. `logTotals` is the selected log records' `error_logs, records`.
 * `failures` are the newest failed roots. `choices` are the distinct traced
 * Services and environments of the whole range, whatever the selection, so
 * a selection can always change.
 */
export interface ObserveOverviewProps {
  readonly input: ObserveOverviewInput;
  readonly range: AbsoluteRange;
  /** The interval every chart buckets by. */
  readonly bucket: string;
  readonly requests: Promise<ChartProps>;
  readonly errorRate: Promise<ChartProps>;
  readonly latency: Promise<ChartProps>;
  readonly totals: Promise<Loaded<QueryResult>>;
  readonly logTotals: Promise<Loaded<QueryResult>>;
  readonly services: Promise<Loaded<QueryResult>>;
  readonly serviceCount: Promise<Loaded<QueryResult>>;
  readonly failures: Promise<Loaded<QueryResult>>;
  readonly choices: { readonly services: Promise<Loaded<QueryResult>>; readonly environments: Promise<Loaded<QueryResult>> };
}

/** Service rows the Overview previews; its Service count reads every Service apart from them. */
export const OVERVIEW_SERVICES = 12;
/** Selector choices the Overview lists; one more is read, a bound on what is listed, not on the count. */
export const OVERVIEW_CHOICES = 200;
/** Failed roots the Overview lists. */
export const OVERVIEW_FAILURES = 6;
/** Chart points the Overview keeps a range at or under, so its trends read at a glance. */
const OVERVIEW_POINTS = 30;
/** The Overview's bucket intervals, finest first. */
const OVERVIEW_BUCKETS: readonly [string, number][] = [
  ['5 minutes', 300_000],
  ['15 minutes', 900_000],
  ['1 hour', 3_600_000],
  ['6 hours', 21_600_000],
  ['1 day', 86_400_000]
];

/** The Overview's bucket for `range`: the finest that keeps it at or under thirty points. */
export function overviewBucket(range: AbsoluteRange): string {
  const span = Date.parse(range.to) - Date.parse(range.from);
  return (OVERVIEW_BUCKETS.find(([, width]) => span / width <= OVERVIEW_POINTS) ?? OVERVIEW_BUCKETS[OVERVIEW_BUCKETS.length - 1])[0];
}

/** The Overview selection as the shared WHERE clauses every signal table names alike. */
function overviewWhere(input: ObserveOverviewInput): Filter[] {
  return [
    ...(input.service === undefined ? [] : [{ column: 'service_name', value: input.service }]),
    ...(input.environment === undefined ? [] : [{ column: 'deployment_environment', value: input.environment }])
  ];
}

/** A Service's entry spans: OTLP `SPAN_KIND_SERVER` (2) and `SPAN_KIND_CONSUMER` (5), and trace roots. */
const ENTRY = `(kind IN (2, 5) OR ${ROOT})`;
const ERRORS = `count(*) FILTER (WHERE status_code = ${STATUS_ERROR})`;
const ERROR_RATE = `CAST(${ERRORS} AS DOUBLE) * 100 / nullif(count(*), 0) AS error_rate`;
/** An approximate duration percentile in milliseconds. */
const P = (share: number) => `approx_percentile_cont(duration_nano, ${share}) / 1e6`;

/**
 * The Overview's ten reads, each a plain SELECT over one table. Every read
 * binds `$1`/`$2` to the range; chart SQL binds `$3` to the bucket and bins
 * from the range start `$1`, then the selection, so a saved copy reruns it
 * under its own range, bucket and variables.
 */
export function overviewQueries(input: ObserveOverviewInput, range: AbsoluteRange, bucket: string) {
  const spans = SIGNALS.spans;
  const logs = SIGNALS.logs;
  const where = overviewWhere(input);
  const roots = () => Binds.over(spans.time, range).where([...where]).predicate(ROOT);
  const entries = () => Binds.over(spans.time, range).where(where).predicate(ENTRY);
  const chart = (select: string, group: string) => {
    const binds = Binds.over(spans.time, range);
    const bin = `date_bin(${binds.bind(bucket)}::interval, ${spans.time}, $1::timestamptz)`;
    binds.where(where).predicate(ROOT);
    return { sql: `SELECT ${bin} AS at, ${select} FROM ${spans.table} WHERE ${binds.sql} GROUP BY ${group} ORDER BY ${group}`, params: binds.params };
  };
  const totals = roots();
  const logTotals = Binds.over(logs.time, range).where(where);
  const services = entries();
  const serviceCount = entries();
  const failures = roots();
  const distinct = (column: string) => {
    const binds = Binds.over(spans.time, range);
    return { sql: `SELECT DISTINCT ${column} FROM ${spans.table} WHERE ${binds.sql} AND ${column} IS NOT NULL ORDER BY ${column} LIMIT ${OVERVIEW_CHOICES + 1}`, params: binds.params };
  };
  return {
    charts: {
      requests: chart(`coalesce(deployment_environment, 'unset') AS environment, count(*) AS requests`, '1, 2'),
      errorRate: chart(ERROR_RATE, '1'),
      latency: chart(`${P(0.5)} AS p50, ${P(0.95)} AS p95`, '1')
    },
    totals: { sql: `SELECT count(*) AS requests, ${ERRORS} AS errors, ${ERROR_RATE}, ${P(0.5)} AS p50_ms, ${P(0.95)} AS p95_ms FROM ${spans.table} WHERE ${totals.sql}`, params: totals.params },
    logTotals: { sql: `SELECT count(*) FILTER (WHERE severity_number >= 17) AS error_logs, count(*) AS records FROM ${logs.table} WHERE ${logTotals.sql}`, params: logTotals.params },
    services: {
      sql:
        `SELECT service_name, service_version, deployment_environment, count(*) AS requests, ${ERRORS} AS errors, ${ERROR_RATE}, ${P(0.95)} AS p95_ms ` +
        `FROM ${spans.table} WHERE ${services.sql} GROUP BY service_name, service_version, deployment_environment ` +
        `ORDER BY error_rate DESC NULLS LAST, service_name ASC NULLS LAST, service_version ASC NULLS LAST, deployment_environment ASC NULLS LAST LIMIT ${OVERVIEW_SERVICES}`,
      params: services.params
    },
    serviceCount: { sql: `SELECT count(DISTINCT service_name) AS services FROM ${spans.table} WHERE ${serviceCount.sql}`, params: serviceCount.params },
    failures: {
      sql:
        `SELECT encode(trace_id, 'hex') AS trace_id, encode(span_id, 'hex') AS span_id, name, service_name, deployment_environment, ` +
        `${spans.time}, duration_nano / 1e6 AS duration_ms, status_message FROM ${spans.table} WHERE ${failures.sql} AND status_code = ${STATUS_ERROR} ` +
        `ORDER BY ${spans.time} DESC LIMIT ${OVERVIEW_FAILURES}`,
      params: failures.params
    },
    serviceChoices: distinct('service_name'),
    environmentChoices: distinct('deployment_environment')
  };
}

/** `read` as a section: populated with rows, else empty with why. */
function section(read: QueryResult, reason: string): Loaded<QueryResult> {
  return read.rows.length ? { state: 'populated', data: read } : { state: 'empty', data: read, reason };
}

/** The first `count` rows of `read`. */
function first(read: QueryResult, count: number): QueryResult {
  const rows = read.rows.slice(0, count);
  return { ...read, rows, terminal: { ...read.terminal, row_count: rows.length } };
}

/**
 * Load the Observe Overview as the context's principal: ten independent
 * plain Bifrost reads, one per section, chart and selector, each started at
 * once and returned as its own promise. A refused, failed or slow read stops
 * or holds only its own section.
 */
export function loadObserveOverview(input: ObserveOverviewInput, context: LoadContext & { readonly range: AbsoluteRange }): ObserveOverviewProps {
  const read = overviewSections(input, context);
  const { range, bucket } = read;
  return {
    input,
    range,
    bucket,
    requests: read.requests(),
    errorRate: read.errorRate(),
    latency: read.latency(),
    totals: read.totals(),
    logTotals: read.logTotals(),
    services: read.services(),
    serviceCount: read.serviceCount(),
    failures: read.failures(),
    choices: { services: read.serviceChoices(), environments: read.environmentChoices() }
  };
}

/** The Overview's ten sections by name: three trends, five counts and lists, and the two selectors' choices. */
export const OVERVIEW_SECTIONS = ['requests', 'errorRate', 'latency', 'totals', 'logTotals', 'services', 'serviceCount', 'failures', 'serviceChoices', 'environmentChoices'] as const;
/** One Overview section's name. */
export type OverviewSection = (typeof OVERVIEW_SECTIONS)[number];
/** What one Overview section reads: a trend's chart, or a count's, list's or selector's rows. */
export type OverviewSectionProps<S extends OverviewSection> = S extends 'requests' | 'errorRate' | 'latency' ? ChartProps : Loaded<QueryResult>;

/**
 * Load one section of the Observe Overview, as {@link loadObserveOverview}
 * reads it: one plain Bifrost read. A host that reads each section in its own
 * request uses this, so a held or abandoned section stops only itself.
 */
export function loadOverviewSection<S extends OverviewSection>(section: S, input: ObserveOverviewInput, context: LoadContext & { readonly range: AbsoluteRange }): Promise<OverviewSectionProps<S>> {
  return overviewSections(input, context)[section]() as Promise<OverviewSectionProps<S>>;
}

/** Each Overview section's read, unstarted, over the resolved range and its bucket. */
function overviewSections(input: ObserveOverviewInput, context: LoadContext & { readonly range: AbsoluteRange }) {
  const { range } = context;
  const bucket = overviewBucket(range);
  const plans = overviewQueries(input, range, bucket);
  const read = async (plan: Executed) => (await context.executor.run([query(plan.sql, plan.params)], context.signal))[0];
  const chart = async (input: Extract<ChartInput, { type: 'timeseries' }>, executed: Executed): Promise<ChartProps> => {
    const answer = await read(executed);
    return { input, executed, result: answer.ok ? shapeChart(input, answer.value) : failed(answer.problem) };
  };
  const loaded = async (plan: Executed, reason: string, count = OVERVIEW_CHOICES): Promise<Loaded<QueryResult>> => {
    const answer = await read(plan);
    return answer.ok ? section(first(answer.value, count), reason) : failed(answer.problem);
  };
  // A whole-range aggregate always returns one row; it is empty when its `column` count is zero.
  const counted = async (plan: Executed, column: string, reason: string): Promise<Loaded<QueryResult>> => {
    const answer = await read(plan);
    if (!answer.ok) return failed(answer.problem);
    return Number(answer.value.rows[0]?.[columnIndex(answer.value, column)] ?? 0) ? section(answer.value, reason) : { state: 'empty', data: answer.value, reason };
  };
  return {
    range,
    bucket,
    requests: () => chart({ type: 'timeseries', title: 'Requests', sql: plans.charts.requests.sql, x: 'at', y: ['requests'], series: 'environment', range }, plans.charts.requests),
    errorRate: () => chart({ type: 'timeseries', title: 'Error rate', sql: plans.charts.errorRate.sql, x: 'at', y: ['error_rate'], unit: '%', range }, plans.charts.errorRate),
    latency: () => chart({ type: 'timeseries', title: 'Latency', sql: plans.charts.latency.sql, x: 'at', y: ['p50', 'p95'], unit: 'ms', range }, plans.charts.latency),
    totals: () => counted(plans.totals, 'requests', 'No root span was observed for this selection in the range.'),
    logTotals: () => counted(plans.logTotals, 'records', 'No log record was observed for this selection in the range.'),
    services: () => loaded(plans.services, 'No span was observed for this selection in the range.'),
    serviceCount: () => loaded(plans.serviceCount, 'No Service was observed for this selection in the range.'),
    failures: () => loaded(plans.failures, 'No failed root span in this range.'),
    serviceChoices: () => loaded(plans.serviceChoices, 'No span in this range.'),
    environmentChoices: () => loaded(plans.environmentChoices, 'No environment in this range.')
  } satisfies Record<OverviewSection, () => Promise<unknown>> & { range: AbsoluteRange; bucket: string };
}

/** Log levels by OTLP severity number: 17 and up error, 13 and up warn, 9 and up info, 1 and up debug (TRACE and DEBUG), else unset. */
const LEVEL = "CASE WHEN severity_number >= 17 THEN 'error' WHEN severity_number >= 13 THEN 'warn' WHEN severity_number >= 9 THEN 'info' WHEN severity_number >= 1 THEN 'debug' ELSE 'unset' END";

/** Records per bucket and level under the list's range, WHERE and predicate. */
export function logTimelineQuery(input: { readonly where?: readonly Filter[] }, range: AbsoluteRange, bucket: string, predicate?: string): Executed {
  const logs = SIGNALS.logs;
  const binds = Binds.over(logs.time, range);
  const bin = `date_bin(${binds.bind(bucket)}::interval, ${logs.time})`;
  binds.where(input.where).predicate(predicate);
  return {
    sql: `SELECT ${bin} AS at, ${LEVEL} AS level, count(*) AS records FROM ${logs.table} WHERE ${binds.sql} GROUP BY ${bin}, ${LEVEL} ORDER BY at`,
    params: binds.params
  };
}

/** Load the Logs severity timeline; a refused predicate issues no read. */
export async function loadLogTimeline(input: { readonly where?: readonly Filter[]; readonly where_sql?: string; readonly range?: Range }, context: LoadContext): Promise<ChartProps> {
  const bucket = (range: AbsoluteRange) => bucketFor(range);
  const chartInput = (sql: string, range?: AbsoluteRange): ChartInput => ({
    type: 'timeseries',
    title: `Records per ${range ? bucket(range) : 'bucket'}`,
    sql,
    x: 'at',
    y: ['records'],
    series: 'level',
    ...(range ? { range } : {})
  });
  const range = rangeOf(input.range, context);
  if ('code' in range) return { input: chartInput('-'), result: { state: 'error', problem: range } };
  const predicate = await predicateFor(SIGNALS.logs.table, input.where_sql, context);
  if ('state' in predicate) return { input: chartInput('-', range), result: predicate };
  const plan = logTimelineQuery(input, range, bucket(range), predicate.sql);
  const [read] = await context.executor.run([query(plan.sql, plan.params)], context.signal);
  const chart = chartInput(plan.sql, range);
  return { input: chart, executed: plan, result: read.ok ? shapeChart(chart, read.value) : failed(read.problem) };
}

/** Verify's two charts: executions per bucket by recorded verdict, and by Verifier. */

/** The series of an execution with no recorded verdict: a neutral bucket, never a verdict. */
export const NO_VERDICT = 'no verdict';

/** How an execution status or recorded verdict reads: its glyph, its words and its tone. Hue is never the only channel. */
export type ExecutionMark = readonly [glyph: string, label: string, tone: 'text' | 'muted' | 'run' | 'ok' | 'warn' | 'danger'];
/**
 * The one mark of every recorded execution value: an execution's status (`pending`
 * is work accepted and not yet started, which a reader knows as queued), its
 * verdict, a step's status, a requirement's outcome, a drift verdict's word,
 * and the graph's words for a node with nothing recorded yet.
 */
export const EXECUTION_MARKS: Readonly<Record<string, ExecutionMark>> = {
  pending: ['○', 'queued', 'muted'],
  running: ['●', 'running', 'run'],
  retrying: ['↻', 'retrying', 'run'],
  waiting: ['◷', 'waiting', 'warn'],
  awaiting_input: ['◷', 'waiting for input', 'warn'],
  awaiting_approval: ['◷', 'waiting for approval', 'warn'],
  completed: ['■', 'completed', 'ok'],
  errored: ['✕', 'errored', 'danger'],
  timed_out: ['⧗', 'timed out', 'warn'],
  cancelled: ['⊘', 'cancelled', 'muted'],
  'not recorded': ['○', 'not recorded', 'muted'],
  passed: ['✓', 'passed', 'ok'],
  failed: ['✕', 'failed', 'danger'],
  inconclusive: ['?', 'inconclusive', 'muted'],
  succeeded: ['✓', 'succeeded', 'ok'],
  delivered: ['✓', 'delivered', 'ok'],
  skipped: ['–', 'skipped', 'muted'],
  not_applicable: ['–', 'not applicable', 'muted'],
  'no drift': ['✓', 'no drift', 'ok'],
  drift: ['✕', 'drift', 'danger'],
  'not started': ['○', 'not started', 'muted'],
  'not finished': ['○', 'not finished', 'muted'],
  'not judged': ['○', 'not judged', 'muted'],
  approved: ['✓', 'approved', 'ok'],
  rejected: ['✕', 'rejected', 'danger'],
  expired: ['⧗', 'expired', 'muted']
};
/** The verdicts an execution records, in the order a summary counts them. */
export const EXECUTION_VERDICTS = ['passed', 'failed', 'inconclusive'] as const;

/** How many Verifiers the Verifier chart keys by name; the rest share one series, so its key stays on one line. */
export const NAMED_VERIFIERS = 3;

/** Props of the Verify charts: executions by verdict, and by Verifier with its named Verifiers in place order and how many others it counts together. */
export interface ExecutionChartsProps {
  readonly verdicts: ChartProps;
  readonly verifiers: ChartProps;
  readonly verifierSeries: { readonly top: readonly string[]; readonly more: number };
  /** Each bar's width in milliseconds, so the charts size their bars to the buckets the SQL drew; absent when the range is invalid. */
  readonly bucket?: number;
}

/** How many bars a Verify timeline draws across its range, whatever the span, so a short range still reads as solid bars. */
export const EXECUTION_BUCKETS = 48;

/** The whole-second bucket that splits `range` into at most {@link EXECUTION_BUCKETS} bars. */
function executionBucket(range: AbsoluteRange): number {
  const span = Date.parse(range.to) - Date.parse(range.from);
  return Math.max(1, Math.ceil(span / EXECUTION_BUCKETS / 1000)) * 1000;
}

/** Executions by verdict or Verifier, under the list's range, WHERE and expression. Only the Verifier chart ranks series to keep its three named Verifiers and one other series. */
function executionsBy(series: 'verdict' | 'verifier', input: { readonly where?: readonly Filter[] }, range: AbsoluteRange, predicate?: ExecutionWhere): Executed {
  const time = SIGNALS.executions.time;
  const table = sourceOf('executions', whereColumns(input.where));
  const binds = Binds.over(time, range);
  // Bars start at the range start, so the range never draws an extra partial bar before it.
  const bin = `date_bin(${binds.bind(`${executionBucket(range) / 1000} seconds`)}::interval, ${time}, $1::timestamptz)`;
  binds.where(input.where).predicate(predicate);
  if (series === 'verdict') return {
    sql: `SELECT ${bin} AS at, coalesce(verdict, '${NO_VERDICT}') AS verdict, count(*) AS executions FROM ${table} WHERE ${binds.sql} GROUP BY 1, 2 ORDER BY at, verdict`,
    params: binds.params
  };
  const verifier = `CASE WHEN r.place <= ${NAMED_VERIFIERS} THEN c.verifier END`;
  const place = `CASE WHEN r.place <= ${NAMED_VERIFIERS} THEN r.place END`;
  return {
    sql: `WITH counts AS (
      SELECT ${bin} AS at, verifier_card_uid AS verifier, count(*) AS executions
      FROM ${table} WHERE ${binds.sql} GROUP BY 1, 2
    ), totals AS (
      SELECT verifier, sum(executions) AS n FROM counts GROUP BY verifier
    ), ranked AS (
      SELECT verifier, row_number() OVER (ORDER BY n DESC, verifier) AS place,
        count(*) OVER () AS verifiers FROM totals
    )
    SELECT c.at, ${verifier} AS verifier, ${place} AS place,
      max(r.verifiers) AS verifiers, sum(c.executions) AS executions
    FROM counts c JOIN ranked r ON r.verifier = c.verifier
    GROUP BY c.at, ${verifier}, ${place} ORDER BY c.at, place`,
    params: binds.params
  };
}

/**
 * Load the two execution charts over the list's population, each its own
 * read; a failed chart leaves the other readable. The expression is parsed
 * here, as no catalog schema guards this entry: a refused one reads nothing.
 */
export async function loadExecutionCharts(input: { readonly where?: readonly Filter[]; readonly where_sql?: string; readonly range?: Range }, context: LoadContext): Promise<ExecutionChartsProps> {
  const range = rangeOf(input.range, context);
  const condition = executionCondition(input.where_sql);
  const chart = async (title: string, series: 'verdict' | 'verifier'): Promise<ChartProps> => {
    const plan = 'code' in range || 'state' in condition ? undefined : executionsBy(series, input, range, condition.predicate);
    const chartInput: ChartInput = { type: 'timeseries', title, sql: plan?.sql ?? '-', x: 'at', y: ['executions'], series, ...('code' in range ? {} : { range }) };
    if (!plan) return { input: chartInput, result: { state: 'error', problem: 'code' in range ? range : (condition as ReturnType<typeof failed>).problem } };
    const [read] = await context.executor.run([query(plan.sql, plan.params)], context.signal);
    return { input: chartInput, executed: plan, result: read.ok ? shapeChart(chartInput, read.value as QueryResult) : failed(read.problem) };
  };
  const [verdicts, verifiers] = await Promise.all([chart('Executions', 'verdict'), chart('By Verifier', 'verifier')]);
  const read = verifiers.result;
  let verifierSeries: ExecutionChartsProps['verifierSeries'] = { top: [], more: 0 };
  if (read.state === 'populated') {
    const at = (name: string) => read.data.columns.findIndex((column) => column.name === name);
    const [place, verifier, count] = ['place', 'verifier', 'verifiers'].map(at);
    const named = read.data.rows.filter((row) => row[place] !== null);
    const top = [...new Map(named.map((row) => [Number(row[place]), String(row[verifier])])).entries()].sort(([a], [b]) => a - b).map(([, uid]) => uid);
    verifierSeries = { top, more: Math.max(0, Number(read.data.rows[0]?.[count] ?? 0) - NAMED_VERIFIERS) };
  }
  return { verdicts, verifiers, verifierSeries, ...('code' in range ? {} : { bucket: executionBucket(range) }) };
}

/** Load independent execution facets and charts over the list's population; a failed panel leaves the others readable. */
export async function loadExecutionDiscovery(input: FacetRailInput, context: LoadContext): Promise<{ readonly facets: FacetRailProps; readonly charts: ExecutionChartsProps }> {
  const [facets, charts] = await Promise.all([loadFacetRail(input, context), loadExecutionCharts(input, context)]);
  return { facets, charts };
}

/** One review generation of a pull request as admission froze it; every member row of the generation repeats these facts. */
export interface PullRequestReview {
  /** The admission's opaque identity. */
  readonly generation: string;
  /** The admission's recorded observation time: the newest is the latest generation, the generation breaking ties. */
  readonly observed_at: unknown;
  readonly head_sha: string;
  /** The pull request's title at admission. */
  readonly title: string;
  /** The base repository's `owner/name` at admission, which the provider link names. */
  readonly full_name: string;
  /** What admitted the generation: the delivered pull request action, or `fresh_review` for an explicit request. */
  readonly admission_cause: string;
}

/** One page of a pull request's review generations, newest first. */
export interface ReviewHistory {
  readonly reviews: readonly PullRequestReview[];
  /** The cursor that continues after this page; absent on the last. */
  readonly next?: readonly QueryParam[];
}

/** One member of a review generation as admission recorded it: its execution, exact Verifier and admission decision. */
export interface ReviewMember {
  readonly execution_id: string;
  /** The exact Verifier admission froze; deleting the Card never renames it. */
  readonly verifier: CardRef;
  /** `reserved` to run, or `refused` at admission with its recorded code and message. */
  readonly admission_disposition: string;
  readonly refusal_code: string | null;
  readonly refusal_message: string | null;
}

/** One member execution's recorded lifecycle status, its checkpoint-selected result and that result's verdict. */
export interface ReviewExecution {
  readonly status: string;
  readonly verdict: string | null;
  readonly result_id: string | null;
}

/** One page of one review generation: its frozen facts, its members and their separately read verification state. */
export interface PullRequestReviewPage {
  readonly review: PullRequestReview;
  readonly members: readonly ReviewMember[];
  /** The cursor that continues after this page of members; absent on the last. */
  readonly next?: readonly QueryParam[];
  /** Each member's execution by its id; a member absent here has no readable execution evidence. */
  readonly executions: Part<Readonly<Record<string, ReviewExecution>>>;
  /** Recorded failed requirement ids by selected result id; absent when no member has a selected result. */
  readonly failed?: Part<Readonly<Record<string, readonly string[]>>>;
}

/** What one pull request's reviews read as: one page of history, and the selected generation's page when one is selected. */
export interface ReviewSetsData {
  readonly history: Part<ReviewHistory>;
  readonly selected?: Part<PullRequestReviewPage>;
}

/** Props of one pull request's reviews. */
export interface ReviewSetsProps {
  readonly input: ReviewSetsInput;
  /** A pull request with no retained review is `empty`; a refused history with no pinned generation is that refusal. */
  readonly result: Part<ReviewSetsData> | { readonly state: 'loading' };
}

/** Review generations, or members of one generation, one page shows; one more row is read to know whether another page follows. */
export const REVIEW_PAGE = 50;

const REVIEWS = 'bifrost.github.pull_request_reviews';
const REVIEW_FACTS = 'generation, observed_at, head_sha, title, full_name, admission_cause';
/** History order: newest observation first, the generation breaking ties. */
const HISTORY_KEYS: readonly OrderKey[] = ['observed_at', 'generation'].map((column) => ({ column, desc: true, nullable: false }));
/** Member order: the frozen Verifier name, then its version as text, its UID and the execution id. */
const MEMBER_KEYS: readonly OrderKey[] = ["verifier_ref['name']", "verifier_ref['version']", 'verifier_card_uid', 'execution_id'].map((column) => ({ column, desc: false, nullable: false }));
const orderBy = (keys: readonly OrderKey[]) => keys.map(({ column, desc }) => `${column}${desc ? ' DESC' : ''}`).join(', ');

/** The rows of exactly one pull request by its provider identity, continued after `cursor` in `keys` order. */
function pullRequestBinds(input: ReviewSetsInput, keys: readonly OrderKey[], cursor?: readonly QueryParam[]): Binds {
  const binds = new Binds();
  binds.clauses.push(`host = ${binds.bind(input.host)} AND repository_id = ${binds.bind(input.repository_id)} AND pr_number = ${binds.bind(input.number)}`);
  if (cursor) binds.clauses.push(beyond(binds, keys, cursor, false));
  return binds;
}

/** One page of the pull request's review generations, newest first: one group per generation of its flat member rows. */
export function reviewHistoryQuery(input: ReviewSetsInput): Executed {
  const binds = pullRequestBinds(input, HISTORY_KEYS, input.history);
  return { sql: `SELECT ${REVIEW_FACTS} FROM ${REVIEWS} WHERE ${binds.sql} GROUP BY ${REVIEW_FACTS} ORDER BY ${orderBy(HISTORY_KEYS)} LIMIT ${REVIEW_PAGE + 1}`, params: binds.params };
}

/** One page of the members of exactly `generation`, each row repeating the generation's frozen facts. */
export function reviewMembersQuery(input: ReviewSetsInput, generation: string): Executed {
  const binds = pullRequestBinds(input, MEMBER_KEYS);
  binds.clauses.push(`generation = ${binds.bind(generation)}`);
  if (input.members) binds.clauses.push(beyond(binds, MEMBER_KEYS, input.members, false));
  return {
    sql:
      `SELECT ${REVIEW_FACTS}, verifier_card_uid, verifier_ref, execution_id, admission_disposition, refusal_code, refusal_message ` +
      `FROM ${REVIEWS} WHERE ${binds.sql} ORDER BY ${orderBy(MEMBER_KEYS)} LIMIT ${REVIEW_PAGE + 1}`,
    params: binds.params
  };
}

/** A Variant or struct column arrives as JSON text or as the value itself. */
const variant = (value: unknown): unknown => (typeof value === 'string' ? JSON.parse(value) : value);
const textOf = (value: unknown) => (typeof value === 'string' ? value : null);
/** Rows of `read` as objects by column name. */
const records = (read: QueryResult) => read.rows.map((row) => Object.fromEntries(read.columns.map((column, at) => [column.name, row[at]])) as Record<string, unknown>);
const reviewOf = (row: Record<string, unknown>): PullRequestReview => ({
  generation: String(row.generation),
  observed_at: row.observed_at,
  head_sha: String(row.head_sha),
  title: String(row.title),
  full_name: String(row.full_name),
  admission_cause: String(row.admission_cause)
});

/** One page of the pull request's review history (P1): its frozen facts only, never execution state. */
export async function loadReviewHistory(input: ReviewSetsInput, context: LoadContext): Promise<Part<ReviewHistory>> {
  const { sql, params } = reviewHistoryQuery(input);
  const [read] = await context.executor.run([query(sql, params, REVIEW_PAGE + 1)], context.signal);
  if (!read.ok) return failed(read.problem);
  const rows = records(read.value as QueryResult);
  if (rows.length === 0) return { state: 'empty', reason: input.history ? 'No older review is retained for this pull request.' : 'No review is retained for this pull request.' };
  const reviews = rows.slice(0, REVIEW_PAGE).map(reviewOf);
  const last = reviews.at(-1) as PullRequestReview;
  return { state: 'populated', data: { reviews, ...(rows.length > REVIEW_PAGE ? { next: [last.observed_at as QueryParam, last.generation] } : {}) } };
}

/**
 * One page of exactly `generation` (P2), then its members' executions in one
 * identity read of the shared execution source (P3), then the failed
 * requirements their selected results recorded (P4). Each later read is its
 * own state: a refused execution read keeps the recorded members, and a
 * refused requirement read keeps each status and verdict. A generation with
 * no retained row is `empty`, never another generation.
 */
export async function loadReview(input: ReviewSetsInput, generation: string, context: LoadContext): Promise<Part<PullRequestReviewPage>> {
  const page = reviewMembersQuery(input, generation);
  const [read] = await context.executor.run([query(page.sql, page.params, REVIEW_PAGE + 1)], context.signal);
  if (!read.ok) return failed(read.problem);
  const rows = records(read.value as QueryResult);
  if (rows.length === 0) return { state: 'empty', reason: input.members ? 'No more members of this review are retained.' : 'This review is not retained for this pull request.' };
  const shown = rows.slice(0, REVIEW_PAGE);
  const members = shown.map((row): ReviewMember => {
    const ref = variant(row.verifier_ref) as Record<string, unknown>;
    return {
      execution_id: String(row.execution_id),
      verifier: { kind: 'Verifier', name: String(ref.name), version: String(ref.version), uid: String(row.verifier_card_uid) } as CardRef,
      admission_disposition: String(row.admission_disposition),
      refusal_code: textOf(row.refusal_code),
      refusal_message: textOf(row.refusal_message)
    };
  });
  const last = members.at(-1) as ReviewMember;
  const next = rows.length > REVIEW_PAGE ? [last.verifier.name, last.verifier.version, last.verifier.uid ?? null, last.execution_id] : undefined;

  const summary = new Binds();
  const ids = members.map((member) => summary.bind(member.execution_id)).join(', ');
  const [listed] = await context.executor.run([query(`SELECT execution_id, verifier_card_uid, status, verdict, result_id FROM ${executionsById(ids)}`, summary.params, members.length)], context.signal);
  const executions: Record<string, ReviewExecution> = {};
  if (listed.ok) {
    const uid = new Map(members.map((member) => [member.execution_id, member.verifier.uid]));
    for (const row of records(listed.value as QueryResult)) {
      // A summary counts only for the member's own execution of its own Verifier.
      if (uid.get(String(row.execution_id)) === row.verifier_card_uid) {
        executions[String(row.execution_id)] = { status: String(row.status), verdict: textOf(row.verdict), result_id: textOf(row.result_id) };
      }
    }
  }
  const results = [...new Set(Object.values(executions).flatMap((execution) => (execution.result_id ? [execution.result_id] : [])))];
  let failedIds: PullRequestReviewPage['failed'];
  if (results.length) {
    const outputs = new Binds();
    const [judged] = await context.executor.run(
      [query(`SELECT result_id, execution_id, to_json(output -> 'requirements') AS requirements FROM bifrost.verification.execution_outputs WHERE result_id IN (${results.map((id) => outputs.bind(id)).join(', ')})`, outputs.params)],
      context.signal
    );
    if (!judged.ok) failedIds = failed(judged.problem);
    else {
      const byResult: Record<string, string[]> = {};
      for (const row of records(judged.value as QueryResult)) {
        const requirements = variant(row.requirements ?? null) as readonly { readonly id: string; readonly outcome: string }[] | null;
        const ids = (byResult[String(row.result_id)] ??= []);
        for (const requirement of requirements ?? []) if (requirement.outcome === 'failed' && !ids.includes(requirement.id)) ids.push(requirement.id);
      }
      failedIds = { state: 'populated', data: byResult };
    }
  }
  return {
    state: 'populated',
    data: {
      review: reviewOf(shown[0]),
      members,
      ...(next ? { next } : {}),
      executions: listed.ok ? { state: 'populated', data: executions } : failed(listed.problem),
      ...(failedIds ? { failed: failedIds } : {})
    }
  };
}

/**
 * A pull request's reviews from its history page and selected generation:
 * `empty` when nothing is retained and no generation is pinned, and the
 * history's refusal when it is refused with none pinned. A pinned generation
 * keeps its own state beside the history's.
 */
export function reviewSets(input: ReviewSetsInput, history: Part<ReviewHistory>, selected?: Part<PullRequestReviewPage>): ReviewSetsProps {
  if (!input.generation && history.state !== 'populated') return { input, result: history };
  return { input, result: { state: 'populated', data: { history, ...(selected ? { selected } : {}) } } };
}

/**
 * Load one pull request's reviews: a pinned generation's page is read
 * beside the history, and otherwise the history's newest generation is
 * selected. A continued history page selects nothing it would have to guess.
 * At most four statements, whatever the number of members.
 */
export async function loadReviewSets(input: ReviewSetsInput, context: LoadContext): Promise<ReviewSetsProps> {
  if (input.generation) return reviewSets(input, ...(await Promise.all([loadReviewHistory(input, context), loadReview(input, input.generation, context)])));
  const history = await loadReviewHistory(input, context);
  const latest = !input.history && history.state === 'populated' ? history.data.reviews[0].generation : undefined;
  return reviewSets(input, history, latest ? await loadReview(input, latest, context) : undefined);
}

/** How far a trace's spans may start outside its root's own start and end: clock skew between services, and work that outlives the root. */
const TRACE_SLACK_MS = 3_600_000;

/**
 * Span and error counts of exactly these traces. `roots` is the time their
 * root spans cover, from the earliest start to the latest end; the read keeps
 * spans starting within it, widened by {@link TRACE_SLACK_MS} each side, so
 * it opens only those partitions. Blooms prune an id list of more than three
 * values no further than its min/max statistics, so the time bound carries it.
 */
export function countsQuery(traceIds: readonly string[], roots: { readonly from: number; readonly to: number }): Executed {
  const binds = Binds.over(SIGNALS.spans.time, { from: new Date(roots.from - TRACE_SLACK_MS).toISOString(), to: new Date(roots.to + TRACE_SLACK_MS).toISOString() });
  const ids = traceIds.map((id) => `decode(${binds.bind(id)}, 'hex')`).join(', ');
  // ponytail: a span starting over an hour outside its root's start and end goes uncounted; widen the slack if traces do that.
  return {
    sql:
      `SELECT encode(trace_id, 'hex') AS trace_id, count(*) AS spans, count(*) FILTER (WHERE status_code = ${STATUS_ERROR}) AS errors ` +
      `FROM ${SIGNALS.spans.table} WHERE ${binds.sql} AND trace_id IN (${ids}) GROUP BY trace_id`,
    params: binds.params
  };
}

/**
 * Load one list. Trace rows then read span and error counts for the visible
 * traces only; a refused or failed list issues no count read, and a failed
 * count read keeps the list with its own state.
 */
export async function loadRecordTable(input: RecordTableInput, context: LoadContext): Promise<RecordTableProps> {
  let executed: Executed;
  if ('sql' in input) {
    const range = input.range ? resolveRange(input.range) : context.range;
    const params = chartParams(input.sql, range);
    if (!Array.isArray(params)) return { input, result: { state: 'error', problem: params } };
    executed = { sql: input.sql, params };
  } else {
    const range = rangeOf(input.range, context);
    if ('code' in range) return { input, result: { state: 'error', problem: range } };
    const condition = await conditionFor(input.signal, input.where_sql, context);
    if ('state' in condition) return { input, result: condition };
    executed = listQuery(input, range, condition.predicate);
  }
  const [read] = await context.executor.run([query(executed.sql, executed.params, 'sql' in input ? (input.limit ?? 500) : undefined)], context.signal);
  if (!read.ok) return { input, executed, result: failed(read.problem) };
  let rows = read.value;
  let page: Page | undefined;
  if ('signal' in input) {
    const limit = input.limit ?? LIST_LIMIT;
    const more = rows.rows.length > limit;
    // An underfilled first page reached backward reads again forward, so it is full.
    if (input.before && rows.rows.length < limit) return loadRecordTable({ ...input, before: undefined }, context);
    const at = (row: readonly unknown[] | undefined) => (row ? cursorColumns(input.signal, input.sort).map((column) => row[columnIndex(rows, column)] as QueryParam) : undefined);
    const kept = rows.rows.slice(0, limit);
    rows = { ...rows, rows: input.before ? kept.reverse() : kept };
    page = { older: more || input.before ? at(rows.rows.at(-1)) : undefined, newer: input.after || (input.before && more) ? at(rows.rows[0]) : undefined };
  }
  if (rows.rows.length === 0) {
    const reason = 'sql' in input ? 'The SQL returned no rows in this range.' : emptyList(input.signal, input.where);
    return { input, executed, result: { state: 'empty', data: { rows }, reason } };
  }
  if (!('signal' in input) || input.signal !== 'traces') return { input, executed, result: { state: 'populated', data: { rows, page } } };
  context.signal?.throwIfAborted();
  const at = shownColumns(input).length;
  const [ti, di] = [columnIndex(rows, SIGNALS.traces.time), columnIndex(rows, 'duration_nano')];
  const starts = rows.rows.map((row) => parseInstant(row[ti]));
  const ends = rows.rows.map((row, index) => starts[index] + Math.ceil(numeric(row[di] ?? 0) / 1e6));
  const counted = countsQuery([...new Set(rows.rows.map((row) => String(row[at])))], { from: Math.min(...starts), to: Math.max(...ends) });
  const [counts] = await context.executor.run([query(counted.sql, counted.params)], context.signal);
  const loaded: Loaded<QueryResult> = counts.ok ? { state: 'populated', data: counts.value } : failed(counts.problem);
  return { input, executed, result: { state: 'populated', data: { rows, counts: loaded, page } } };
}

/** Every retained span of one trace; past the ceiling the read is refused, never truncated. */
export function waterfallQuery(traceId: string): Executed {
  return {
    sql:
      "SELECT encode(span_id, 'hex') AS span_id, encode(parent_span_id, 'hex') AS parent_span_id, name, service_name, " +
      `start_time_unix_nano, duration_nano, status_code FROM ${SIGNALS.spans.table} WHERE trace_id = decode($1, 'hex') ORDER BY start_time_unix_nano, span_id`,
    params: [traceId]
  };
}

/** Load one exact trace. The range is navigation context and never narrows the evidence. */
export async function loadTraceWaterfall(input: TraceWaterfallInput, context: LoadContext): Promise<TraceWaterfallProps> {
  const plan = waterfallQuery(input.traceId);
  const [read] = await context.executor.run([query(plan.sql, plan.params, TRACE_SPANS)], context.signal);
  if (!read.ok) return { input, result: failed(read.problem) };
  if (read.value.rows.length === 0)
    return { input, result: { state: 'empty', data: read.value, reason: `No retained span you may read has trace_id ${input.traceId}.` } };
  return { input, result: { state: 'populated', data: read.value } };
}

/** The whole stored row of one span or log record. */
export function detailQuery(input: RecordDetailInput): Executed {
  if ('log' in input)
    return {
      sql: `SELECT * FROM ${SIGNALS.logs.table} WHERE time_unix_nano = $1::timestamptz AND wyrd_row_id = decode($2, 'hex')`,
      params: [input.log.time_unix_nano, input.log.wyrd_row_id]
    };
  return {
    sql: `SELECT * FROM ${SIGNALS.spans.table} WHERE trace_id = decode($1, 'hex') AND span_id = decode($2, 'hex')`,
    params: [input.traceId, input.spanId]
  };
}

/** Load one record with its payload columns; a principal who may not read the table is refused. */
export async function loadRecordDetail(input: RecordDetailInput, context: LoadContext): Promise<RecordDetailProps> {
  const plan = detailQuery(input);
  const [read] = await context.executor.run([query(plan.sql, plan.params, 10)], context.signal);
  if (!read.ok) return { input, result: failed(read.problem) };
  if (read.value.rows.length === 0) {
    const what = 'log' in input ? `log record ${input.log.wyrd_row_id}` : `span ${input.spanId} of trace ${input.traceId}`;
    return { input, result: { state: 'empty', data: read.value, reason: `No retained ${what} you may read.` } };
  }
  return { input, result: { state: 'populated', data: read.value } };
}

/**
 * An Arrow JSON nanosecond timestamp (`2026-10-20T14:05:00.123456789+00:00`)
 * as epoch nanoseconds, exact past the millisecond a `Date` keeps.
 * Returns `undefined` for a value that is not such a timestamp.
 */
export function parseNanos(value: unknown): bigint | undefined {
  if (typeof value !== 'string') return undefined;
  const match = /^([^.]+?)(?:\.(\d{1,9}))?([zZ]|[+-]\d\d:?\d\d)?$/.exec(value);
  const ms = match ? Date.parse(`${match[1]}${match[3] ?? 'Z'}`) : Number.NaN;
  if (!match || Number.isNaN(ms)) return undefined;
  return BigInt(ms) * 1_000_000n + BigInt((match[2] ?? '').padEnd(9, '0'));
}

/** Column headings for the canonical columns; any other column is headed by its name. */
const LABELS: Readonly<Record<string, string>> = {
  start_time_unix_nano: 'Start',
  time_unix_nano: 'Time',
  observed_time_unix_nano: 'Observed',
  name: 'Name',
  service_name: 'Service',
  duration_nano: 'Duration',
  status_code: 'Status',
  kind: 'Kind',
  severity_text: 'Severity',
  severity_number: 'Severity number',
  body_text: 'Message',
  exception_type: 'Exception',
  metric_name: 'Metric',
  metric_type: 'Type',
  unit: 'Unit',
  int_value: 'Integer value',
  double_value: 'Double value',
  workload_card_uid: 'Workload',
  subject_card_uid: 'Card',
  gen_ai_request_model: 'Model',
  gen_ai_operation_name: 'Operation',
  recorded_at: 'Time',
  ended_at: 'Ended',
  verifier_card_uid: 'Verifier',
  subject_name: 'Card',
  subject_kind: 'Card kind',
  subject_version: 'Card version',
  repository: 'Repository',
  run_id: 'Run',
  group_id: 'Session',
  pull_request: 'Pull request',
  review_set: 'Review set',
  head: 'Head',
  policy: 'Policy',
  binding_id: 'Binding',
  origin: 'Origin',
  status: 'Status',
  verdict: 'Verdict',
  execution_id: 'Execution',
  result_id: 'Result',
  service_version: 'Service version',
  deployment_environment: 'Environment'
};

/** Whether `column` holds an instant: a signal table's nanosecond time, or a verification table's `_at` timestamp. */
export function isInstant(column: string): boolean {
  return column.endsWith('_unix_nano') || column.endsWith('_at');
}

/** A column's heading; the column name itself stays available as its title for writing WHERE. */
export function columnLabel(column: string): string {
  return LABELS[column] ?? column;
}

/** The log level of an OTLP severity number: 17 and up error, 13 and up warn, 1 and up info, else unset. */
export function severityLevel(number: unknown): 'error' | 'warn' | 'info' | 'unset' {
  const n = Number(number ?? 0);
  return n >= 17 ? 'error' : n >= 13 ? 'warn' : n >= 1 ? 'info' : 'unset';
}

/** A hex id as its first and last four characters. */
export function shortId(id: string): string {
  return id.length > 10 ? `${id.slice(0, 4)}…${id.slice(-4)}` : id;
}

/** OTLP span status codes by name. */
export const STATUS_NAMES: Readonly<Record<number, string>> = { 0: 'unset', 1: 'ok', 2: 'error' };

/**
 * A row cell as text: null is `∅`, a nanosecond duration reads as time, a
 * timestamp as month-day and time to the millisecond (the exact value is the
 * caller's title), nested values as JSON.
 */
export function cellText(column: string, value: unknown): string {
  if (value === null || value === undefined) return '∅';
  if (column === 'duration_nano') return fmtDuration(Math.round(Number(value) / 1e6));
  const instant = isInstant(column) && typeof value === 'string' && /^\d{4}-(\d\d-\d\d)T(\d\d:\d\d:\d\d)(\.\d{1,3})?/.exec(value);
  if (instant) return `${instant[1]} ${instant[2]}${instant[3] ?? ''}`;
  return typeof value === 'object' ? JSON.stringify(value) : String(value);
}

/** `columns` of `rows` as RFC 4180 CSV, each cell its exact returned text; null is empty and nested values are JSON. */
export function rowsCsv(rows: QueryResult, columns: readonly string[]): string {
  const quote = (value: unknown) => {
    const text = value === null || value === undefined ? '' : typeof value === 'object' ? JSON.stringify(value) : String(value);
    return /[",\r\n]/.test(text) ? `"${text.replaceAll('"', '""')}"` : text;
  };
  const at = columns.map((column) => rows.columns.findIndex((each) => each.name === column));
  return [columns.map(quote).join(','), ...rows.rows.map((row) => at.map((index) => quote(row[index])).join(','))].join('\r\n');
}

/** One span placed in its trace: depth under its parent and offset from the trace start. */
export interface WaterfallSpan {
  readonly spanId: string;
  readonly parentId: string | null;
  readonly depth: number;
  readonly name: string;
  readonly service: string | null;
  readonly startMs: number;
  readonly durationMs: number;
  readonly error: boolean;
  readonly children: number;
}

/**
 * Place spans depth-first in start order. A span whose parent is not
 * retained or not readable, or whose parents form a cycle, becomes a root,
 * so no span is dropped.
 */
export function spanTree(result: SpanRows): WaterfallSpan[] {
  const at = (name: string) => columnIndex(result, name);
  const [id, parent, name, service, start, duration, status] = [
    'span_id', 'parent_span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code'
  ].map(at);
  const ids = new Set(result.rows.map((row) => String(row[id])));
  const children = new Map<string | null, (readonly unknown[])[]>();
  for (const row of result.rows) {
    const key = row[parent] !== null && ids.has(String(row[parent])) ? String(row[parent]) : null;
    children.set(key, [...(children.get(key) ?? []), row]);
  }
  const origin = result.rows.reduce<bigint | undefined>((min, row) => {
    const ns = parseNanos(row[start]);
    return ns !== undefined && (min === undefined || ns < min) ? ns : min;
  }, undefined);
  const placed: WaterfallSpan[] = [];
  const seen = new Set<string>();
  const visit = (key: string | null, depth: number, rows = children.get(key) ?? []) => {
    for (const row of rows) {
      const spanId = String(row[id]);
      if (seen.has(spanId)) continue;
      seen.add(spanId);
      const ns = parseNanos(row[start]);
      placed.push({
        spanId,
        parentId: row[parent] === null ? null : String(row[parent]),
        depth,
        name: String(row[name]),
        service: row[service] === null ? null : String(row[service]),
        startMs: ns !== undefined && origin !== undefined ? Number(ns - origin) / 1e6 : 0,
        durationMs: Number(row[duration]) / 1e6,
        error: Number(row[status]) === STATUS_ERROR,
        children: children.get(spanId)?.length ?? 0
      });
      visit(spanId, depth + 1);
    }
  };
  visit(null, 0);
  // A parent cycle is unreachable from any root; its spans still show, as roots.
  visit(null, 0, result.rows.filter((row) => !seen.has(String(row[id]))));
  return placed;
}
