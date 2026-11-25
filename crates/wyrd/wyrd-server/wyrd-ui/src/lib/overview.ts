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

const RESULTS = 'bifrost.verification.results';
const SPANS = SIGNALS.spans.table;
const ROOT = 'parent_span_id IS NULL';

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

/**
 * Groups with at least one `failed` verdict in `range`, newest failure first,
 * optionally under one owner Service: the recorded verdicts counted as the
 * server recorded them.
 */
export async function readAttention(context: ReadContext, range: AbsoluteRange, workload?: string): Promise<Loaded<readonly Attention[]>> {
  const params: QueryParam[] = [range.from, range.to];
  const owner = workload ? ` AND workload_card_uid = $${params.push(workload)}` : '';
  const sql =
    'SELECT verifier_card_uid, verifier_version, subject_kind, subject_name, subject_version, subject_card_uid, workload_card_uid, ' +
    "count(*) FILTER (WHERE verdict = 'failed') AS failed, count(*) AS results, max(ended_at) FILTER (WHERE verdict = 'failed') AS latest " +
    `FROM ${RESULTS} WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz${owner} ` +
    'GROUP BY verifier_card_uid, verifier_version, subject_kind, subject_name, subject_version, subject_card_uid, workload_card_uid ' +
    `HAVING count(*) FILTER (WHERE verdict = 'failed') > 0 ORDER BY latest DESC, verifier_card_uid LIMIT ${ATTENTION_ROWS}`;
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return read;
  const data = read.data.map(
    (row): Attention => ({
      verifier_card_uid: String(row.verifier_card_uid),
      verifier_version: text(row.verifier_version),
      subject_kind: text(row.subject_kind),
      subject_name: text(row.subject_name),
      subject_version: text(row.subject_version),
      subject_card_uid: text(row.subject_card_uid),
      workload_card_uid: text(row.workload_card_uid),
      failed: Number(row.failed),
      results: Number(row.results),
      latest: String(row.latest)
    })
  );
  return data.length ? { state: 'populated', data } : { state: 'empty', data, reason: 'No failed verification result in this range.' };
}

/** Recorded verdict counts of one group. */
export interface Verdicts {
  readonly passed: number;
  readonly failed: number;
  readonly inconclusive: number;
  readonly results: number;
  readonly latest: string | null;
}

/** The group columns a verdict summary may read. */
type VerdictKey = 'workload_card_uid' | 'subject_card_uid' | 'verifier_card_uid';

/**
 * Verdict counts in `range` per value of `key`, for exactly `uids` of
 * `scope`; a value with no recorded result in range is absent, never zero.
 */
export async function readVerdicts(
  context: ReadContext,
  range: AbsoluteRange,
  key: VerdictKey,
  scope: { readonly column: VerdictKey; readonly uids: readonly string[] }
): Promise<Loaded<ReadonlyMap<string, Verdicts>>> {
  if (scope.uids.length === 0) return { state: 'populated', data: new Map() };
  const params: QueryParam[] = [range.from, range.to];
  const values = scope.uids.map((uid) => `$${params.push(uid)}`).join(', ');
  const sql =
    `SELECT ${key} AS key, count(*) FILTER (WHERE verdict = 'passed') AS passed, count(*) FILTER (WHERE verdict = 'failed') AS failed, ` +
    "count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive, count(*) AS results, max(ended_at) AS latest " +
    `FROM ${RESULTS} WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND ${scope.column} IN (${values}) AND ${key} IS NOT NULL GROUP BY ${key}`;
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return read;
  return {
    state: 'populated',
    data: new Map(
      read.data.map((row) => [
        String(row.key),
        { passed: Number(row.passed), failed: Number(row.failed), inconclusive: Number(row.inconclusive), results: Number(row.results), latest: text(row.latest) }
      ])
    )
  };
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
): Promise<Loaded<ReadonlyMap<string, Activity>>> {
  if (uids.length === 0) return { state: 'populated', data: new Map() };
  const params: QueryParam[] = [range.from, range.to, bucket];
  const values = uids.map((uid) => `$${params.push(uid)}`).join(', ');
  const time = SIGNALS.spans.time;
  const sql =
    `SELECT grouping(at) AS whole, workload_card_uid, at, count(*) AS requests, count(*) FILTER (WHERE status_code = 2) AS errors, ` +
    `approx_percentile_cont(duration_nano, 0.95) AS p95 FROM (SELECT date_bin($3::interval, ${time}) AS at, * FROM ${SPANS} ` +
    `WHERE ${time} >= $1::timestamptz AND ${time} < $2::timestamptz AND ${ROOT} AND workload_card_uid IN (${values})) AS scoped ` +
    'GROUP BY GROUPING SETS ((workload_card_uid, at), (workload_card_uid)) ORDER BY workload_card_uid, whole DESC, at';
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return read;
  const data = new Map<string, { requests: number; errors: number; p95: number | null; trend: number[] }>();
  for (const row of read.data) {
    const uid = String(row.workload_card_uid);
    const entry = data.get(uid) ?? { requests: 0, errors: 0, p95: null, trend: [] };
    if (Number(row.whole) === 1) Object.assign(entry, { requests: Number(row.requests), errors: Number(row.errors), p95: count(row.p95) });
    else entry.trend.push(Number(row.requests));
    data.set(uid, entry);
  }
  return { state: 'populated', data };
}

/** Spans and Gateway calls of one component under its owner Service. */
export interface ComponentActivity {
  readonly spans: number | null;
  readonly errors: number | null;
  readonly p95: number | null;
  readonly calls: number | null;
  readonly tokens: string | null;
  /** Cost per recorded currency; currencies never add up. */
  readonly cost: readonly { readonly amount: string; readonly currency: string }[];
}

/**
 * Spans and Gateway calls in `range` owned by Service `workload`, grouped by
 * the Card each record names as its subject; the null key holds records
 * naming no component.
 */
export async function readComponentActivity(context: ReadContext, range: AbsoluteRange, workload: string): Promise<Loaded<ReadonlyMap<string | null, ComponentActivity>>> {
  const time = SIGNALS.spans.time;
  const spans =
    'SELECT subject_card_uid, count(*) AS spans, count(*) FILTER (WHERE status_code = 2) AS errors, approx_percentile_cont(duration_nano, 0.95) AS p95 ' +
    `FROM ${SPANS} WHERE ${time} >= $1::timestamptz AND ${time} < $2::timestamptz AND workload_card_uid = $3 GROUP BY subject_card_uid`;
  const calls =
    "SELECT subject_card_uid, count(*) AS calls, sum(CASE WHEN u['unit'] = 'tokens' THEN CAST(u['quantity'] AS DECIMAL(38, 12)) END) AS tokens " +
    'FROM (SELECT subject_card_uid, unnest(usage) AS u FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3) AS usage GROUP BY subject_card_uid';
  const cost =
    'SELECT subject_card_uid, currency, sum(CAST(cost AS DECIMAL(38, 12))) AS amount, count(*) AS calls FROM bifrost.gateway.calls ' +
    'WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 GROUP BY subject_card_uid, currency';
  const params = [range.from, range.to, workload];
  const [spanRows, callRows, costRows] = await Promise.all([rows(context, spans, params), rows(context, calls, params), rows(context, cost, params)]);
  for (const read of [spanRows, callRows, costRows]) if (read.state !== 'populated') return read as Loaded<never>;
  const data = new Map<string | null, { spans: number | null; errors: number | null; p95: number | null; calls: number | null; tokens: string | null; cost: { amount: string; currency: string }[] }>();
  const entry = (key: unknown) => {
    const uid = text(key);
    const found = data.get(uid) ?? { spans: null, errors: null, p95: null, calls: null, tokens: null, cost: [] };
    data.set(uid, found);
    return found;
  };
  const all = (read: Rows) => (read.state === 'populated' ? read.data : []);
  for (const row of all(spanRows)) Object.assign(entry(row.subject_card_uid), { spans: count(row.spans), errors: count(row.errors), p95: count(row.p95) });
  for (const row of all(costRows)) {
    const found = entry(row.subject_card_uid);
    found.calls = (found.calls ?? 0) + Number(row.calls);
    if (row.amount !== null && row.currency !== null) found.cost.push({ amount: String(row.amount), currency: String(row.currency) });
  }
  for (const row of all(callRows)) entry(row.subject_card_uid).tokens = text(row.tokens);
  return { state: 'populated', data };
}

/** One pull request reviewed under an owner Service, with its recorded executions. */
export interface ChangeReview {
  readonly pull_request: string;
  readonly repository: string;
  readonly number: number;
  readonly passed: number;
  readonly failed: number;
  /** Executions with no recorded verdict yet. */
  readonly waiting: number;
  readonly latest: string;
}

/**
 * Pull request review executions accepted in `range` whose recorded owner
 * or subject is one of `uids`, newest first. Only what the executions record
 * links a pull request to a Card; nothing is inferred from repository names.
 */
export async function readChangeReviews(context: ReadContext, range: AbsoluteRange, uids: readonly string[]): Promise<Loaded<readonly ChangeReview[]>> {
  const params: QueryParam[] = [range.from, range.to];
  const values = uids.map((uid) => `$${params.push(uid)}`).join(', ');
  const sql =
    "SELECT pull_request, count(*) FILTER (WHERE verdict = 'passed') AS passed, count(*) FILTER (WHERE verdict = 'failed') AS failed, " +
    'count(*) FILTER (WHERE verdict IS NULL) AS waiting, max(recorded_at) AS latest ' +
    `FROM ${SIGNALS.executions.table} WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz AND pull_request IS NOT NULL ` +
    `AND (workload_card_uid IN (${values}) OR subject_card_uid IN (${values})) GROUP BY pull_request ORDER BY latest DESC LIMIT 20`;
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return read;
  const data = read.data.map((row): ChangeReview => {
    const pull = String(row.pull_request);
    const at = pull.lastIndexOf('#');
    return { pull_request: pull, repository: pull.slice(0, at), number: Number(pull.slice(at + 1)), passed: Number(row.passed), failed: Number(row.failed), waiting: Number(row.waiting), latest: String(row.latest) };
  });
  return data.length ? { state: 'populated', data } : { state: 'empty', data, reason: 'No pull request review execution in this range records this Service or its components.' };
}

/** One recorded drift result: its window and each feature's report. */
export interface DriftWindow {
  readonly verifier_card_uid: string;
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

/**
 * Recorded drift requirement reports in `range`, newest first, of results
 * either judging subject `subject` or run by one of `verifiers`: the feature
 * scores and thresholds exactly as the Drift engine reported them.
 */
export async function readDrift(
  context: ReadContext,
  range: AbsoluteRange,
  scope: { readonly column: 'subject_card_uid' | 'verifier_card_uid'; readonly uids: readonly string[] }
): Promise<Loaded<readonly DriftWindow[]>> {
  if (scope.uids.length === 0) return { state: 'empty', data: [], reason: 'No Verifier is bound to read drift for this Card.' };
  const params: QueryParam[] = [range.from, range.to];
  const values = scope.uids.map((uid) => `$${params.push(uid)}`).join(', ');
  const sql =
    'SELECT r.verifier_card_uid, r.ended_at, r.window_start, r.window_end, to_json(o.output) AS output FROM bifrost.verification.results r ' +
    'JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id ' +
    `WHERE r.ended_at >= $1::timestamptz AND r.ended_at < $2::timestamptz AND r.${scope.column} IN (${values}) ORDER BY r.ended_at DESC LIMIT ${DRIFT_RESULTS}`;
  const read = await rows(context, sql, params);
  if (read.state !== 'populated') return read;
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
  return data.length ? { state: 'populated', data } : { state: 'empty', data, reason: 'No drift result was recorded in this range.' };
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

/** Exact Card names for Verifier UIDs, read once each; a refused read leaves that UID unnamed. */
export async function nameVerifiers(context: ReadContext, uids: readonly string[]): Promise<ReadonlyMap<string, CardRef>> {
  const distinct = [...new Set(uids)].slice(0, ATTENTION_ROWS);
  const reads = await context.executor.run(
    distinct.map((card_uid) => ({ op: 'cards.get_by_uid', kind: 'Verifier', card_uid }) as const),
    context.signal
  );
  return new Map(
    distinct.flatMap((uid, index) => {
      const read = reads[index];
      return read.ok ? [[uid, { kind: 'Verifier', name: read.value.metadata.name, version: read.value.metadata.version ?? '', uid } as CardRef] as const] : [];
    })
  );
}
