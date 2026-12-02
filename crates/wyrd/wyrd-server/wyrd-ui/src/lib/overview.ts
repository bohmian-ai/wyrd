/**
 * The Home overview reads. Each is one bounded Bifrost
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
const ROOT = 'parent_span_id IS NULL';
const ERROR = 'status_code = 2';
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

/** The failed groups and the verdict counts per requested owner Service, both from one read. */
export interface Verification {
  readonly attention: readonly Attention[];
  readonly verdicts: { readonly workload: ReadonlyMap<string, Verdicts> };
}

/**
 * The verification results in `range`, read once: every group with a failed
 * verdict (newest failure first, at most {@link ATTENTION_ROWS}) and the
 * verdict counts of exactly the owner Services `workloads`. One grouping-set
 * aggregate counts each result once per set, so every count is the server's
 * exact count; a Service with no result in range is absent, never zero.
 */
export async function readVerification(context: ReadContext, range: AbsoluteRange, workloads: readonly string[]): Promise<Sourced<Verification>> {
  const params: QueryParam[] = [range.from, range.to];
  const sets = [`(${DETAIL.join(', ')})`, ...(workloads.length ? ['(workload_card_uid)'] : [])];
  const wanted = ['(detail = 0 AND failed > 0)', ...(workloads.length ? [`(detail = 1 AND g_workload = 0 AND workload_card_uid IN (${binds(params, workloads)}))`] : [])];
  const sql =
    'SELECT * FROM (SELECT grouping(verifier_version) AS detail, grouping(workload_card_uid) AS g_workload, ' +
    `${DETAIL.join(', ')}, count(*) FILTER (WHERE verdict = 'passed') AS passed, count(*) FILTER (WHERE verdict = 'failed') AS failed, ` +
    "count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive, count(*) AS results, max(ended_at) AS latest, " +
    "max(ended_at) FILTER (WHERE verdict = 'failed') AS latest_failed " +
    `FROM ${RESULTS} WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz ` +
    `GROUP BY GROUPING SETS (${sets.join(', ')})) AS sets ` +
    `WHERE ${wanted.join(' OR ')} ORDER BY detail DESC, latest_failed DESC, verifier_card_uid ` +
    `LIMIT ${ATTENTION_ROWS + workloads.length}`;
  const query = { sql, params };
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return sourced(read, query);
  const workload = new Map<string, Verdicts>();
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
    workload.set(String(row.workload_card_uid), { passed: Number(row.passed), failed: Number(row.failed), inconclusive: Number(row.inconclusive), results: Number(row.results), latest: text(row.latest) });
  }
  return sourced({ state: 'populated', data: { attention, verdicts: { workload } } }, query);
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
