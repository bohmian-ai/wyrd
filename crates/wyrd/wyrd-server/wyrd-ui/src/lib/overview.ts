/**
 * The Home and Service/Model/Data overview reads. Each is one bounded Bifrost
 * query or Card read run as the viewer, so every count, verdict and order is
 * the server's: SQL aggregates what the retained records say, and nothing
 * here judges. Every value and range bound is a typed `$n` bind; the SQL text
 * is fixed. A refused or failed read is that section's own state, so an
 * unavailable section never hides an available one.
 */
import { failed, SIGNALS, type AbsoluteRange, type CardRef, type Executor, type Loaded, type QueryParam, type QueryResult } from 'wyrd-ai-ui/loaders';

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

const RESULTS = 'bifrost.verification.results';
const SPANS = SIGNALS.spans.table;
const LOGS = SIGNALS.logs.table;
const METRICS = 'bifrost.metrics.points';
const CALLS = 'bifrost.gateway.calls';
const ROOT = 'parent_span_id IS NULL';
const ERROR = 'status_code = 2';
const LOG_ERROR = 'severity_number >= 17';
const DETAIL = ['verifier_card_uid', 'verifier_version', 'subject_kind', 'subject_name', 'subject_version', 'subject_card_uid', 'workload_card_uid'] as const;

/** One group of failed verification results: the Verifier, the subject it judged and its owner Service. */
export interface Attention {
  readonly verifier_card_uid: string;
  readonly verifier_version: string | null;
  readonly subject_kind: string | null;
  readonly subject_name: string | null;
  readonly subject_version: string | null;
  readonly subject_card_uid: string | null;
  readonly workload_card_uid: string | null;
  readonly failed: number;
  readonly results: number;
  readonly latest: string;
}

/** The most failing groups an attention list reads. */
export const ATTENTION_ROWS = 20;

/** Recorded verdict counts of one group. */
export interface Verdicts {
  readonly passed: number;
  readonly failed: number;
  readonly inconclusive: number;
  readonly results: number;
  readonly latest: string | null;
}

/** One binding occurrence: an exact Verifier judging one exact subject. */
export interface Occurrence {
  readonly verifier: string;
  readonly subject: string;
}

/** The map key of one binding occurrence's verdicts. */
export const occurrenceKey = (occurrence: Occurrence) => `${occurrence.verifier}:${occurrence.subject}`;

/** The failed groups and the verdict counts per requested owner, subject and binding occurrence, all from one read. */
export interface Verification {
  readonly attention: readonly Attention[];
  readonly verdicts: {
    readonly workload: ReadonlyMap<string, Verdicts>;
    readonly subject: ReadonlyMap<string, Verdicts>;
    /** Keyed by {@link occurrenceKey}. */
    readonly binding: ReadonlyMap<string, Verdicts>;
  };
}

/**
 * The verification results in `range`, optionally only those owned by Service
 * `workload` and judging one of `subjects`, read once: every group with a
 * failed verdict (newest failure first, at most {@link ATTENTION_ROWS}) and
 * the verdict counts of exactly the requested owner Services, subjects and
 * binding occurrences. One grouping-set aggregate counts each result once per
 * set, so every count is the server's exact count; a value with no result in
 * range is absent, never zero.
 */
export async function readVerification(
  context: ReadContext,
  range: AbsoluteRange,
  scope: {
    readonly workload?: string;
    readonly subjects?: readonly string[];
    readonly by: { readonly workload?: readonly string[]; readonly subject?: readonly string[]; readonly binding?: readonly Occurrence[] };
  }
): Promise<Sourced<Verification>> {
  const params: QueryParam[] = [range.from, range.to];
  const owner = scope.workload ? ` AND workload_card_uid = ${binds(params, [scope.workload])}` : '';
  const subjects = scope.subjects ? ` AND subject_card_uid IN (${binds(params, scope.subjects)})` : '';
  const workloads = scope.by.workload ?? [];
  const judged = scope.by.subject ?? [];
  const occurrences = scope.by.binding ?? [];
  const sets = [
    `(${DETAIL.join(', ')})`,
    ...(workloads.length ? ['(workload_card_uid)'] : []),
    ...(judged.length ? ['(subject_card_uid)'] : []),
    ...(occurrences.length ? ['(verifier_card_uid, subject_card_uid)'] : [])
  ];
  const wanted = [
    '(detail = 0 AND failed > 0)',
    ...(workloads.length ? [`(detail = 1 AND g_workload = 0 AND workload_card_uid IN (${binds(params, workloads)}))`] : []),
    ...(judged.length ? [`(detail = 1 AND g_verifier = 1 AND g_subject = 0 AND subject_card_uid IN (${binds(params, judged)}))`] : []),
    ...(occurrences.length
      ? [`(detail = 1 AND g_verifier = 0 AND (${occurrences.map((each) => `(verifier_card_uid = ${binds(params, [each.verifier])} AND subject_card_uid = ${binds(params, [each.subject])})`).join(' OR ')}))`]
      : [])
  ];
  const sql =
    'SELECT * FROM (SELECT grouping(verifier_version) AS detail, grouping(workload_card_uid) AS g_workload, grouping(subject_card_uid) AS g_subject, grouping(verifier_card_uid) AS g_verifier, ' +
    `${DETAIL.join(', ')}, count(*) FILTER (WHERE verdict = 'passed') AS passed, count(*) FILTER (WHERE verdict = 'failed') AS failed, ` +
    "count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive, count(*) AS results, max(ended_at) AS latest, " +
    "max(ended_at) FILTER (WHERE verdict = 'failed') AS latest_failed " +
    `FROM ${RESULTS} WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz${owner}${subjects} ` +
    `GROUP BY GROUPING SETS (${sets.join(', ')})) AS sets ` +
    `WHERE ${wanted.join(' OR ')} ORDER BY detail DESC, latest_failed DESC, verifier_card_uid ` +
    `LIMIT ${ATTENTION_ROWS + workloads.length + judged.length + occurrences.length}`;
  const query = { sql, params };
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return sourced(read, query);
  const verdicts = { workload: new Map<string, Verdicts>(), subject: new Map<string, Verdicts>(), binding: new Map<string, Verdicts>() };
  const attention: Attention[] = [];
  for (const row of read.data) {
    if (Number(row.detail) === 0) {
      attention.push({
        verifier_card_uid: String(row.verifier_card_uid),
        verifier_version: text(row.verifier_version),
        subject_kind: text(row.subject_kind),
        subject_name: text(row.subject_name),
        subject_version: text(row.subject_version),
        subject_card_uid: text(row.subject_card_uid),
        workload_card_uid: text(row.workload_card_uid),
        failed: Number(row.failed),
        results: Number(row.results),
        latest: String(row.latest_failed)
      });
      continue;
    }
    const counts = { passed: Number(row.passed), failed: Number(row.failed), inconclusive: Number(row.inconclusive), results: Number(row.results), latest: text(row.latest) };
    if (Number(row.g_workload) === 0) verdicts.workload.set(String(row.workload_card_uid), counts);
    else if (Number(row.g_verifier) === 0) verdicts.binding.set(occurrenceKey({ verifier: String(row.verifier_card_uid), subject: String(row.subject_card_uid) }), counts);
    else verdicts.subject.set(String(row.subject_card_uid), counts);
  }
  return sourced({ state: 'populated', data: { attention, verdicts } }, query);
}

/** Root-span activity of one owner Service. */
export interface Activity {
  readonly requests: number;
  readonly errors: number;
  /** p95 root-span duration in nanoseconds. */
  readonly p95: number | null;
  /** Root spans per bucket, oldest first; a bucket with none is absent. */
  readonly trend: readonly number[];
}

/**
 * Root spans in `range` per owner Service among `uids`: requests, error
 * spans and p95 duration, and requests per `bucket`. A Service whose records
 * carry no `workload_card_uid` is absent, never a zero.
 */
export async function readActivity(
  context: ReadContext,
  range: AbsoluteRange,
  bucket: string,
  uids: readonly string[]
): Promise<Sourced<ReadonlyMap<string, Activity>>> {
  const params: QueryParam[] = [range.from, range.to, bucket];
  const values = binds(params, uids);
  const time = SIGNALS.spans.time;
  const sql =
    `SELECT grouping(at) AS whole, workload_card_uid, at, count(*) AS requests, count(*) FILTER (WHERE ${ERROR}) AS errors, ` +
    `percentile_cont(duration_nano, 0.95) AS p95 FROM (SELECT date_bin($3::interval, ${time}) AS at, * FROM ${SPANS} ` +
    `WHERE ${time} >= $1::timestamptz AND ${time} < $2::timestamptz AND ${ROOT} AND workload_card_uid IN (${values})) AS scoped ` +
    'GROUP BY GROUPING SETS ((workload_card_uid, at), (workload_card_uid)) ORDER BY workload_card_uid, whole DESC, at';
  const query = { sql, params };
  if (uids.length === 0) return sourced({ state: 'populated', data: new Map() }, query);
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return sourced(read, query);
  const data = new Map<string, { requests: number; errors: number; p95: number | null; trend: number[] }>();
  for (const row of read.data) {
    const uid = String(row.workload_card_uid);
    const entry = data.get(uid) ?? { requests: 0, errors: 0, p95: null, trend: [] };
    if (Number(row.whole) === 1) Object.assign(entry, { requests: Number(row.requests), errors: Number(row.errors), p95: count(row.p95) });
    else entry.trend.push(Number(row.requests));
    data.set(uid, entry);
  }
  return sourced({ state: 'populated', data }, query);
}

/** Every span in a range: whole-range totals and each bucket's spans and error spans. */
export interface Observed {
  readonly spans: number;
  readonly errors: number;
  /** p95 span duration in nanoseconds; null when no span was recorded. */
  readonly p95: number | null;
  /** Spans and error spans per bucket, oldest first; a bucket with none is absent. */
  readonly buckets: readonly { readonly at: string; readonly spans: number; readonly errors: number }[];
}

/** Every readable span in `range`, whole-range and per `bucket`, in one grouping-set aggregate. */
export async function readObserved(context: ReadContext, range: AbsoluteRange, bucket: string): Promise<Sourced<Observed>> {
  const time = SIGNALS.spans.time;
  const params: QueryParam[] = [range.from, range.to, bucket];
  const sql =
    `SELECT grouping(at) AS whole, at, count(*) AS spans, count(*) FILTER (WHERE ${ERROR}) AS errors, percentile_cont(duration_nano, 0.95) AS p95 ` +
    `FROM (SELECT date_bin($3::interval, ${time}) AS at, * FROM ${SPANS} WHERE ${time} >= $1::timestamptz AND ${time} < $2::timestamptz) AS scoped ` +
    'GROUP BY GROUPING SETS ((at), ()) ORDER BY whole DESC, at';
  const query = { sql, params };
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return sourced(read, query);
  const whole = read.data.find((row) => Number(row.whole) === 1);
  const buckets = read.data.filter((row) => Number(row.whole) === 0).map((row) => ({ at: String(row.at), spans: Number(row.spans), errors: Number(row.errors) }));
  const data = { spans: Number(whole?.spans ?? 0), errors: Number(whole?.errors ?? 0), p95: count(whole?.p95), buckets };
  return sourced(data.spans ? { state: 'populated', data } : { state: 'empty', data, reason: 'No span was recorded in this range.' }, query);
}

/** Spans recorded under one owner Service, for one subject or for the whole Service. */
export interface SpanActivity {
  readonly spans: number;
  readonly errors: number;
  /** p95 span duration in nanoseconds. */
  readonly p95: number | null;
  /** Root spans: the requests the Service served. */
  readonly requests: number;
  /** p95 root-span duration in nanoseconds. */
  readonly rootP95: number | null;
}

/** Gateway calls recorded under one owner Service, for one subject or for the whole Service. */
export interface GatewayUse {
  readonly calls: number;
  /** Summed token quantities of the calls' usage; null when no usage entry is in tokens. */
  readonly tokens: string | null;
  /** Cost per recorded currency; currencies never add up. */
  readonly cost: readonly { readonly amount: string; readonly currency: string }[];
}

/** One source's records for the whole Service, and per subject Card its records name. */
export interface BySubject<T> {
  /** Absent when the source recorded nothing for this Service in range. */
  readonly service: T | undefined;
  /** Per `subject_card_uid`; the null key holds records naming no subject. */
  readonly bySubject: ReadonlyMap<string | null, T>;
}

/**
 * What one Service's records say over a range, one read per source table, so
 * a refused or failed source is only its own state and each section opens
 * exactly its own query.
 */
export interface ServiceTelemetry {
  readonly spans: Sourced<BySubject<SpanActivity>>;
  /** Log records of severity ERROR or above; null when no log record was recorded at all. */
  readonly logs: Sourced<number | null>;
  readonly gateway: Sourced<BySubject<GatewayUse>>;
}

/**
 * The records in `range` owned by Service `workload`, in three concurrent
 * reads, one per table: spans (whole Service and per subject in one
 * grouping-set aggregate), error logs, and Gateway calls. The Gateway read is
 * one scan: each call's usage list is unnested and summed back to one row per
 * call, so call counts, token totals and per-currency cost come from one
 * grouping-set aggregate without counting a call once per usage entry.
 */
export async function readServiceTelemetry(context: ReadContext, range: AbsoluteRange, workload: string): Promise<ServiceTelemetry> {
  const time = SIGNALS.spans.time;
  const params = [range.from, range.to, workload];
  const spans: Query = {
    sql:
      `SELECT grouping(subject_card_uid) AS whole, subject_card_uid, count(*) AS spans, count(*) FILTER (WHERE ${ERROR}) AS errors, ` +
      `percentile_cont(duration_nano, 0.95) AS p95, count(*) FILTER (WHERE ${ROOT}) AS requests, ` +
      `percentile_cont(duration_nano, 0.95) FILTER (WHERE ${ROOT}) AS root_p95 FROM ${SPANS} ` +
      `WHERE ${time} >= $1::timestamptz AND ${time} < $2::timestamptz AND workload_card_uid = $3 GROUP BY GROUPING SETS ((subject_card_uid), ())`,
    params
  };
  const logs: Query = {
    sql: `SELECT count(*) AS logs, count(*) FILTER (WHERE ${LOG_ERROR}) AS errors FROM ${LOGS} WHERE ${SIGNALS.logs.time} >= $1::timestamptz AND ${SIGNALS.logs.time} < $2::timestamptz AND workload_card_uid = $3`,
    params
  };
  // `array_append(usage, NULL)` keeps a call whose usage list is empty or null as one row with no usage entry.
  const gateway: Query = {
    sql:
      'SELECT grouping(subject_card_uid) AS g_subject, grouping(currency) AS g_currency, subject_card_uid, currency, count(*) AS calls, sum(tokens) AS tokens, ' +
      'sum(CAST(cost AS DECIMAL(38, 12))) AS amount FROM (SELECT call_id, subject_card_uid, currency, cost, ' +
      "sum(CASE WHEN u['unit'] = 'tokens' THEN CAST(u['quantity'] AS DECIMAL(38, 12)) END) AS tokens " +
      `FROM (SELECT call_id, subject_card_uid, currency, cost, unnest(array_append(usage, NULL)) AS u FROM ${CALLS} ` +
      'WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3) AS used ' +
      'GROUP BY call_id, subject_card_uid, currency, cost) AS per_call ' +
      'GROUP BY GROUPING SETS ((subject_card_uid, currency), (subject_card_uid), (currency), ())',
    params
  };
  const [spanRead, logRead, gatewayRead] = await Promise.all([spans, logs, gateway].map((each) => rows(context, each.sql, each.params)));
  return { spans: sourced(spanActivity(spanRead), spans), logs: sourced(errorLogs(logRead), logs), gateway: sourced(gatewayUse(gatewayRead), gateway) };
}

/** The span rows per subject and for the whole Service; a grouping set over no span is absent, never a zero. */
function spanActivity(read: Rows): Loaded<BySubject<SpanActivity>> {
  if (read.state !== 'populated') return read;
  let service: SpanActivity | undefined;
  const bySubject = new Map<string | null, SpanActivity>();
  for (const row of read.data.filter((each) => Number(each.spans) > 0)) {
    const activity = { spans: Number(row.spans), errors: Number(row.errors), p95: count(row.p95), requests: Number(row.requests), rootP95: count(row.root_p95) };
    if (Number(row.whole) === 1) service = activity;
    else bySubject.set(text(row.subject_card_uid), activity);
  }
  return { state: 'populated', data: { service, bySubject } };
}

/** Error log records, or null when no log record was recorded at all. */
function errorLogs(read: Rows): Loaded<number | null> {
  if (read.state !== 'populated') return read;
  const [row] = read.data;
  return { state: 'populated', data: Number(row?.logs ?? 0) ? Number(row.errors) : null };
}

/** The Gateway grouping sets: calls and tokens per subject and whole, and cost per currency within each. */
function gatewayUse(read: Rows): Loaded<BySubject<GatewayUse>> {
  if (read.state !== 'populated') return read;
  const totals = new Map<string | null | undefined, { calls: number; tokens: string | null }>();
  const costs = new Map<string | null | undefined, { amount: string; currency: string }[]>();
  for (const row of read.data) {
    // undefined keys the whole Service; null the calls naming no subject.
    const key = Number(row.g_subject) === 1 ? undefined : text(row.subject_card_uid);
    if (Number(row.g_currency) === 1) totals.set(key, { calls: Number(row.calls), tokens: text(row.tokens) });
    else if (row.amount !== null && row.currency !== null) costs.set(key, [...(costs.get(key) ?? []), { amount: String(row.amount), currency: String(row.currency) }]);
  }
  const use = (key: string | null | undefined): GatewayUse | undefined => {
    const total = totals.get(key);
    return total && total.calls ? { ...total, cost: costs.get(key) ?? [] } : undefined;
  };
  const bySubject = new Map<string | null, GatewayUse>();
  for (const key of totals.keys()) {
    const each = use(key);
    if (key !== undefined && each) bySubject.set(key, each);
  }
  return { state: 'populated', data: { service: use(undefined), bySubject } };
}

/** The records naming one exact Card as their subject over a range. */
export interface SubjectTelemetry {
  readonly spans: number;
  readonly errors: number;
  /** p95 span duration in nanoseconds; null when no span was recorded. */
  readonly p95: number | null;
  readonly logs: number;
  readonly metrics: number;
}

/**
 * Spans, log records and metric points in `range` whose `subject_card_uid`
 * is `uid`, in one read: one aggregate per table joined by UNION ALL, each
 * pruned by its own time column.
 */
export async function readSubjectTelemetry(context: ReadContext, range: AbsoluteRange, uid: string): Promise<Sourced<SubjectTelemetry>> {
  const within = (time: string) => `WHERE ${time} >= $1::timestamptz AND ${time} < $2::timestamptz AND subject_card_uid = $3`;
  const sql =
    `SELECT 'spans' AS source, count(*) AS n, count(*) FILTER (WHERE ${ERROR}) AS errors, CAST(percentile_cont(duration_nano, 0.95) AS DOUBLE) AS p95 FROM ${SPANS} ${within(SIGNALS.spans.time)} ` +
    `UNION ALL SELECT 'logs' AS source, count(*) AS n, CAST(NULL AS BIGINT) AS errors, CAST(NULL AS DOUBLE) AS p95 FROM ${LOGS} ${within(SIGNALS.logs.time)} ` +
    `UNION ALL SELECT 'metrics' AS source, count(*) AS n, CAST(NULL AS BIGINT) AS errors, CAST(NULL AS DOUBLE) AS p95 FROM ${METRICS} ${within('time_unix_nano')}`;
  const query = { sql, params: [range.from, range.to, uid] };
  const read = await rows(context, sql, query.params);
  if (read.state !== 'populated') return sourced(read, query);
  const of = (source: string) => read.data.find((row) => row.source === source);
  const data = { spans: Number(of('spans')?.n ?? 0), errors: Number(of('spans')?.errors ?? 0), p95: count(of('spans')?.p95), logs: Number(of('logs')?.n ?? 0), metrics: Number(of('metrics')?.n ?? 0) };
  return sourced(data.spans + data.logs + data.metrics ? { state: 'populated', data } : { state: 'empty', data, reason: 'Nothing recorded names this Card in this range.' }, query);
}

/** One recorded drift result: its window and each feature's report. */
export interface DriftWindow {
  readonly verifier_card_uid: string;
  /** The Service whose binding ran this result; null when the result names none. */
  readonly workload_card_uid: string | null;
  readonly binding_id: string | null;
  readonly requirement: string;
  readonly verdict: string;
  readonly ended_at: string;
  readonly window_start: string | null;
  readonly window_end: string | null;
  readonly features: Readonly<Record<string, { readonly score: number | null; readonly threshold: number | null; readonly verdict: string }>>;
  readonly method: string | null;
}

/** The most drift results one section reads. */
export const DRIFT_RESULTS = 30;

/** The most UIDs one drift query binds: one `cards.related` page. */
export const DRIFT_UIDS = 50;

/** The drift query over `uids` in `range`, newest first, bounded to {@link DRIFT_RESULTS} outputs. */
function driftQuery(range: AbsoluteRange, column: 'subject_card_uid' | 'verifier_card_uid', uids: readonly string[]): Query {
  const params: QueryParam[] = [range.from, range.to];
  const values = binds(params, uids);
  const sql =
    'SELECT r.verifier_card_uid, r.workload_card_uid, r.binding_id, r.ended_at, r.window_start, r.window_end, to_json(o.output) AS output FROM bifrost.verification.results r ' +
    'JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id ' +
    `WHERE r.ended_at >= $1::timestamptz AND r.ended_at < $2::timestamptz AND o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz AND r.${column} IN (${values}) ` +
    // ponytail: a text match on the output; an output naming `"drift":` outside a requirement's detail still takes a slot, and the exact parse below drops it. A Variant list predicate replaces it if that crowds.
    `AND to_json(o.output) LIKE '%"drift":%' ORDER BY r.ended_at DESC LIMIT ${DRIFT_RESULTS}`;
  return { sql, params };
}

/**
 * Recorded drift requirement reports in `range`, newest first, of results
 * either judging subject `subject` or run by one of `verifiers`: the feature
 * scores and thresholds exactly as the Drift engine reported them. Outputs
 * without a drift report are excluded before the {@link DRIFT_RESULTS} bound,
 * so ordinary verification never crowds drift out of the read. UIDs are read
 * {@link DRIFT_UIDS} to a query, concurrently; the newest
 * {@link DRIFT_RESULTS} outputs across them are decoded, and one refused
 * query refuses the section.
 */
export async function readDrift(
  context: ReadContext,
  range: AbsoluteRange,
  scope: { readonly column: 'subject_card_uid' | 'verifier_card_uid'; readonly uids: readonly string[] }
): Promise<Sourced<readonly DriftWindow[]>> {
  const queries = Array.from({ length: Math.ceil(scope.uids.length / DRIFT_UIDS) }, (_, page) =>
    driftQuery(range, scope.column, scope.uids.slice(page * DRIFT_UIDS, (page + 1) * DRIFT_UIDS))
  );
  const query = queries[0] ?? driftQuery(range, scope.column, []);
  if (scope.uids.length === 0) return sourced({ state: 'empty', data: [], reason: 'No Verifier is bound to read drift for this Card.' }, query);
  const reads = await Promise.all(queries.map((each) => rows(context, each.sql, each.params)));
  const refused = reads.find((read): read is Exclude<typeof read, { state: 'populated' }> => read.state !== 'populated');
  if (refused) return sourced(refused, query);
  const newest = reads
    .flatMap((read) => (read.state === 'populated' ? read.data : []))
    .sort((a, b) => Date.parse(String(b.ended_at)) - Date.parse(String(a.ended_at)))
    .slice(0, DRIFT_RESULTS);
  const read = { data: newest };
  type Judged = { id: string; outcome?: string; detail?: { drift?: { method?: string; verdict?: string; features?: Record<string, { score?: number | null; threshold?: number | null; verdict?: string }> } } };
  const data = read.data.flatMap((row) => {
    const output = parse(row.output) as { requirements?: readonly Judged[] } | null;
    return (output?.requirements ?? []).flatMap((judged): DriftWindow[] => {
      const drift = judged.detail?.drift;
      if (!drift) return [];
      const features = Object.fromEntries(
        Object.entries(drift.features ?? {}).map(([name, feature]) => [name, { score: feature.score ?? null, threshold: feature.threshold ?? null, verdict: feature.verdict ?? 'Inconclusive' }])
      );
      return [
        {
          verifier_card_uid: String(row.verifier_card_uid),
          workload_card_uid: text(row.workload_card_uid),
          binding_id: text(row.binding_id),
          requirement: judged.id,
          verdict: drift.verdict ?? 'Inconclusive',
          ended_at: String(row.ended_at),
          window_start: text(row.window_start),
          window_end: text(row.window_end),
          features,
          method: drift.method ?? null
        }
      ];
    });
  });
  return sourced(data.length ? { state: 'populated', data } : { state: 'empty', data, reason: 'No drift result was recorded in this range.' }, query);
}

/** A Variant column arrives as JSON text or as the value itself. */
function parse(value: unknown): unknown {
  if (typeof value !== 'string') return value;
  try {
    return JSON.parse(value);
  } catch {
    return null;
  }
}

/**
 * Exact Card names for at most {@link ATTENTION_ROWS} Verifier UIDs, from one
 * listing filtered to exactly those UIDs. A UID the viewer may not read, or
 * any UID when the listing is refused, stays unnamed.
 */
export async function nameVerifiers(context: ReadContext, uids: readonly string[]): Promise<ReadonlyMap<string, CardRef>> {
  const distinct = [...new Set(uids)].slice(0, ATTENTION_ROWS);
  const names = new Map<string, CardRef>();
  if (distinct.length === 0) return names;
  const filter = `card_uid in [${distinct.map((uid) => JSON.stringify(uid)).join(', ')}]`;
  const [listing] = await context.executor.run([{ op: 'cards.list', kind: 'Verifier', filter, include_prerelease: true, limit: distinct.length }], context.signal);
  if (listing.ok) for (const card of listing.value.items) names.set(card.card_uid, { kind: 'Verifier', name: card.name, version: card.version, uid: card.card_uid });
  return names;
}

/** Verify filtered to one failed group's exact Verifier, subject and owner over the last `last`. */
export function failedHref(
  base: string,
  item: { readonly verifier_card_uid: string; readonly subject_card_uid: string | null; readonly workload_card_uid: string | null },
  last: string
): string {
  const where = [
    { column: 'verifier_card_uid', value: item.verifier_card_uid },
    { column: 'verdict', value: 'failed' },
    ...(item.subject_card_uid ? [{ column: 'subject_card_uid', value: item.subject_card_uid }] : []),
    ...(item.workload_card_uid ? [{ column: 'workload_card_uid', value: item.workload_card_uid }] : [])
  ];
  return `${base}/verify?${new URLSearchParams({ where: JSON.stringify(where), last })}`;
}
