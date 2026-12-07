/**
 * LLM Gateway administration: the Bifrost reads the Settings Gateway pages
 * issue over `bifrost.gateway.calls`, the shaping of their answers, the
 * Controls tab's editable rows and their wire form, and display formatting.
 *
 * Every read is bounded to one `started_at` range, which prunes the table's
 * hourly partitions, and is tenant-scoped by Bifrost itself. Each Overview
 * panel is its own flat aggregate over call rows, never over buckets or
 * groups, so a range total is never a sum of averages and one panel's failure
 * leaves the others. Costs stay per currency as exact decimals and unpriced
 * calls are counted, never valued at zero.
 */
import type { CardTypes } from 'wyrd-ai';
import type { Executor, Problem, QueryResult, WireRequest } from 'wyrd-ai-ui/loaders';

/** The four tabs, in the URL as `?tab=`; Overview has no parameter. */
export const TABS = ['overview', 'deployments', 'controls', 'pricing'] as const;
export type Tab = (typeof TABS)[number];
/** The tab `value` names, or Overview. */
export const tabOf = (value: string | null): Tab => (TABS.includes(value as Tab) ? (value as Tab) : 'overview');

/** The Overview's selectable ranges, with the bucket each chart draws per point. */
export const RANGES = {
  '24h': { label: '24 hours', span: 24 * 3_600_000, bucket: '1 hour', step: 3_600_000, per: 'hour' },
  '7d': { label: '7 days', span: 7 * 86_400_000, bucket: '6 hours', step: 6 * 3_600_000, per: '6 hours' },
  '30d': { label: '30 days', span: 30 * 86_400_000, bucket: '1 day', step: 86_400_000, per: 'day' }
} as const;
export type RangeKey = keyof typeof RANGES;
/** The range a page opens on. */
export const DEFAULT_RANGE: RangeKey = '7d';

/** The range `value` names, or the default. */
export const rangeOf = (value: string | null): RangeKey => (value && Object.hasOwn(RANGES, value) ?(value as RangeKey) : DEFAULT_RANGE);

/** Most rows a per-currency aggregate may return; past it the read fails rather than drop a currency. */
const MAX_ROWS = 5_000;
/** The encoded-result ceiling every Overview read states, the SDK's own default made explicit. */
const MAX_BYTES = 4 * 1024 * 1024;
/** Model-table rows shown per page; each page reads one more to know whether another follows. */
export const MODEL_PAGE = 50;

/** A call admitted by policy that did not succeed. */
const FAILED = "outcome <> 'succeeded' AND NOT refused";
/**
 * A call that consumed provider work but has no usable price: it succeeded or
 * reported usage, and no cost was derived. A refused call or a failure that
 * reported no usage was never billed, so it is not unpriced.
 */
const UNPRICED = "cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR usage IS NOT NULL)";
/** Seconds from a call's start to its terminal outcome, for every terminal call including failures and refusals. */
const DURATION = "date_part('epoch', terminal_at) - date_part('epoch', started_at)";
/** The model a call requested, as the table names it. */
const MODEL = "requested_model['model']";

/** The token dimensions the Overview shows, each in its own column. */
export const TOKEN_DIMENSIONS = ['input_tokens', 'output_tokens', 'cache_read_input_tokens'] as const;
type TokenDimension = (typeof TOKEN_DIMENSIONS)[number];

/** One `[from, to)` instant range in epoch milliseconds. */
export type Window = { from: number; to: number };

/** The `[from, to)` window `range` ends at `now`, aligned to its bucket. */
export function windowOf(range: RangeKey, now: number): Window {
  const { span, step } = RANGES[range];
  const to = Math.ceil(now / step) * step;
  return { from: to - span, to };
}

/** One deployment model the table lists, as `[deployment, model]`; a model-table page cursor in the URL. */
export type ModelKey = [deployment: string, model: string];

/** `value` as a model-table cursor, or null when it is not one. */
export function modelCursor(value: readonly unknown[] | undefined): ModelKey | null {
  if (value?.length !== 2) return null;
  const [deployment, model] = value;
  return typeof deployment === 'string' && typeof model === 'string' ? [deployment, model] : null;
}

/**
 * The window `range` ends at the instant the URL's `at` froze: the one
 * resolved window every Overview read shares, kept while the model table
 * pages. Each resolution stamps its own instant, so a refresh is a new URL
 * even within one bucket. Null when `at` is absent or not an instant.
 */
export function frozenWindow(range: RangeKey, at: string | null): Window | null {
  const instant = Number(at);
  return at && Number.isSafeInteger(instant) && instant > 0 ? windowOf(range, instant) : null;
}

type Query = Extract<WireRequest, { op: 'bifrost.query' }>;
const query = (sql: string, params: string[], max_rows: number): Query => ({ op: 'bifrost.query', sql, params, max_rows, max_bytes: MAX_BYTES });

/**
 * The calls in `window`, binding `lead` after the window bounds and then the
 * selected deployment, which file statistics and a Bloom filter prune.
 */
function calls(window: Window, deployment: string | null, ...lead: string[]) {
  const params = [new Date(window.from).toISOString(), new Date(window.to).toISOString(), ...lead];
  const bind = (value: string) => `$${params.push(value)}`;
  const where = `started_at >= $1::timestamptz AND started_at < $2::timestamptz${deployment ? ` AND requested_deployment = ${bind(deployment)}` : ''}`;
  return { params, bind, where };
}

/** The four count tiles: one row over the whole range. */
export function tilesRead(window: Window, deployment: string | null): Query {
  const { params, where } = calls(window, deployment);
  return query(
    `SELECT count(*) AS requests, count(*) FILTER (WHERE ${FAILED}) AS failed, count(*) FILTER (WHERE refused) AS refused, count(*) FILTER (WHERE ${UNPRICED}) AS unpriced FROM bifrost.gateway.calls WHERE ${where}`,
    params,
    1
  );
}

/** Known cost per currency over the whole range, never from a table page. */
export function costsRead(window: Window, deployment: string | null): Query {
  const { params, where } = calls(window, deployment);
  return query(
    `SELECT currency, CAST(sum(CAST(cost AS DECIMAL(38, 12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE ${where} AND cost IS NOT NULL AND currency IS NOT NULL GROUP BY currency ORDER BY currency`,
    params,
    MAX_ROWS
  );
}

/** Buckets in `range`: the most rows a chart read returns. */
const buckets = (range: RangeKey) => Math.round(RANGES[range].span / RANGES[range].step);

/** Calls per bucket by outcome; buckets start at the window's start. */
export function outcomesRead(range: RangeKey, window: Window, deployment: string | null): Query {
  const { params, where } = calls(window, deployment, RANGES[range].bucket);
  return query(
    `SELECT date_bin($3::interval, started_at, $1::timestamptz) AS at, count(*) FILTER (WHERE outcome = 'succeeded' AND NOT refused) AS succeeded, count(*) FILTER (WHERE ${FAILED}) AS failed, count(*) FILTER (WHERE refused) AS refused FROM bifrost.gateway.calls WHERE ${where} GROUP BY 1 ORDER BY 1`,
    params,
    buckets(range)
  );
}

/** Approximate p50 and p95 call duration in seconds per bucket, over every terminal call. */
export function latencyRead(range: RangeKey, window: Window, deployment: string | null): Query {
  const { params, where } = calls(window, deployment, RANGES[range].bucket);
  return query(
    `SELECT date_bin($3::interval, started_at, $1::timestamptz) AS at, approx_percentile_cont(${DURATION}, 0.50) AS p50_seconds, approx_percentile_cont(${DURATION}, 0.95) AS p95_seconds FROM bifrost.gateway.calls WHERE ${where} GROUP BY 1 ORDER BY 1`,
    params,
    buckets(range)
  );
}

/**
 * One model-table page in deployment then model order, one row past the page.
 * A cursor drops whole preceding deployment models before grouping, so no
 * returned group loses calls; a page before a model reads the reverse order.
 */
export function modelsRead(window: Window, deployment: string | null, cursor: { after: ModelKey } | { before: ModelKey } | null): Query {
  const { params, bind, where } = calls(window, deployment);
  const backward = cursor !== null && 'before' in cursor;
  let seek = '';
  if (cursor) {
    const [d, m] = 'after' in cursor ? cursor.after : cursor.before;
    const [pd, pm, op] = [bind(d), bind(m), backward ? '<' : '>'];
    seek = ` AND (requested_deployment ${op} ${pd} OR (requested_deployment = ${pd} AND ${MODEL} ${op} ${pm}))`;
  }
  const order = backward ? 'deployment DESC, model DESC' : 'deployment, model';
  return query(
    `SELECT requested_deployment AS deployment, ${MODEL} AS model, count(*) AS requests, count(*) FILTER (WHERE ${FAILED}) AS failed, count(*) FILTER (WHERE refused) AS refused, count(*) FILTER (WHERE ${UNPRICED}) AS unpriced, approx_percentile_cont(${DURATION}, 0.95) AS p95_seconds FROM bifrost.gateway.calls WHERE ${where}${seek} GROUP BY 1, 2 ORDER BY ${order} LIMIT ${MODEL_PAGE + 1}`,
    params,
    MODEL_PAGE + 1
  );
}

/** The calls of exactly `models`, one bound pair each. */
function shown(window: Window, models: readonly ModelKey[]) {
  const { params, bind, where } = calls(window, null);
  const pairs = models.map(([d, m]) => `(requested_deployment = ${bind(d)} AND ${MODEL} = ${bind(m)})`).join(' OR ');
  return { params, where: `${where} AND (${pairs})` };
}

/**
 * Token totals per dimension for the shown models, in one read. Only this read
 * expands the usage list, so no call is counted or costed once per amount.
 */
export function tokensRead(window: Window, models: readonly ModelKey[]): Query {
  const { params, where } = shown(window, models);
  const sums = TOKEN_DIMENSIONS.map((name) => `CAST(sum(CAST(amount['quantity'] AS DECIMAL(38, 0))) FILTER (WHERE amount['dimension'] = '${name}') AS VARCHAR) AS ${name}`).join(', ');
  return query(
    `WITH amounts AS (SELECT requested_deployment AS deployment, ${MODEL} AS model, unnest(usage) AS amount FROM bifrost.gateway.calls WHERE ${where}) SELECT deployment, model, ${sums} FROM amounts WHERE amount['unit'] = 'tokens' GROUP BY deployment, model ORDER BY deployment, model`,
    params,
    MODEL_PAGE
  );
}

/** Known cost per currency for the shown models, in one read. */
export function modelCostsRead(window: Window, models: readonly ModelKey[]): Query {
  const { params, where } = shown(window, models);
  return query(
    `SELECT requested_deployment AS deployment, ${MODEL} AS model, currency, CAST(sum(CAST(cost AS DECIMAL(38, 12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE ${where} AND cost IS NOT NULL AND currency IS NOT NULL GROUP BY 1, 2, 3 ORDER BY deployment, model, currency`,
    params,
    MAX_ROWS
  );
}

/**
 * The read counting this UTC month's calls that had no usable price, for the
 * Budgets card. Only the time range is a scan predicate; the unpriced test is
 * an aggregate filter because Bifrost cannot push a `usage IS NOT NULL`
 * list-column predicate into its table scan.
 */
export function unpricedMonthRead(now: number): WireRequest {
  const day = new Date(now);
  const from = new Date(Date.UTC(day.getUTCFullYear(), day.getUTCMonth(), 1)).toISOString();
  return {
    op: 'bifrost.query',
    sql: `SELECT count(*) FILTER (WHERE ${UNPRICED}) AS unpriced FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz`,
    params: [from, new Date(now).toISOString()],
    max_rows: 1
  };
}

/** One currency's known cost, as the server's exact decimal. */
export type Cost = { currency: string; amount: string };
/** Calls by outcome. */
export type Counts = { requests: number; failed: number; refused: number; unpriced: number };
/** One deployment model's range totals. */
export type ModelUsage = Counts & {
  deployment: string;
  model: string;
  /** Approximate seconds; null when no call in the range finished. */
  p95: number | null;
  /** Exact summed tokens per dimension; absent when no call reported that dimension, null when the read failed. */
  tokens: Partial<Record<TokenDimension, string>> | null;
  /** Known cost per currency; null when the read failed. */
  costs: Cost[] | null;
};
/** Bucket starts and, per bucket, one value per series; a bucket without calls is a gap. */
export type Timeline<K extends string> = { x: number[] } & Record<K, (number | null)[]>;
/** One model-table page: its rows, the models either side and each enrichment read's problem. */
export type ModelPage = { rows: ModelUsage[]; next: ModelKey | null; previous: ModelKey | null; tokens: Problem | null; costs: Problem | null };
/** One Overview read's answer, or its problem; a refused or failed read is never an empty answer. */
export type Read<T> = { value: T; problem: null } | { value: null; problem: Problem };

const num = (value: unknown) => (value === null || value === undefined ? null : Number(value));

/** Rows of `result` as records keyed by column name. */
function records(result: QueryResult): Record<string, unknown>[] {
  const names = result.columns.map((column) => column.name);
  return result.rows.map((row) => Object.fromEntries(names.map((name, i) => [name, row[i]])));
}

/** An instant Bifrost returned, as epoch milliseconds; a zone-less timestamp is UTC. */
const instant = (value: unknown) => (typeof value === 'number' ? value : Date.parse(/[zZ]|[+-]\d\d:?\d\d$/.test(String(value)) ? String(value) : `${String(value)}Z`));

const counts = (row: Record<string, unknown> | undefined): Counts => ({
  requests: num(row?.requests) ?? 0,
  failed: num(row?.failed) ?? 0,
  refused: num(row?.refused) ?? 0,
  unpriced: num(row?.unpriced) ?? 0
});
const key = (row: Record<string, unknown>) => `${row.deployment}\u0000${row.model}`;

/** The tiles' counts; no calls is zero calls. */
export const shapeTiles = (result: QueryResult): Counts => counts(records(result)[0]);
/** Known cost per currency, in currency order. */
export const shapeCosts = (result: QueryResult): Cost[] => records(result).map((row) => ({ currency: String(row.currency), amount: String(row.amount) }));

/** `columns` per bucket of `range` over `window`, leaving a bucket no row names as a gap. */
export function shapeTimeline<K extends string>(range: RangeKey, window: Window, result: QueryResult, columns: Record<K, string>): Timeline<K> {
  const x = Array.from({ length: buckets(range) }, (_, i) => window.from + i * RANGES[range].step);
  const rows = new Map(records(result).map((row) => [instant(row.at), row]));
  const series = Object.fromEntries(Object.entries<string>(columns).map(([name, column]) => [name, x.map((at) => num(rows.get(at)?.[column]))]));
  return { x, ...series } as Timeline<K>;
}

/** Run one read and shape its answer, or carry its problem. */
async function read<T>(executor: Executor, request: Query, shape: (result: QueryResult) => T, signal?: AbortSignal): Promise<Read<T>> {
  const [answer] = await executor.run([request], signal);
  return answer.ok ? { value: shape(answer.value as QueryResult), problem: null } : { value: null, problem: answer.problem };
}

/**
 * The Overview's range panels, each its own read started at once, so one
 * panel's refusal or failure leaves the others. The model table pages apart.
 */
export function loadPanels(executor: Executor, range: RangeKey, window: Window, deployment: string | null, signal?: AbortSignal) {
  return {
    tiles: read(executor, tilesRead(window, deployment), shapeTiles, signal),
    costs: read(executor, costsRead(window, deployment), shapeCosts, signal),
    outcomes: read(executor, outcomesRead(range, window, deployment), (r) => shapeTimeline(range, window, r, { succeeded: 'succeeded', failed: 'failed', refused: 'refused' }), signal),
    latency: read(executor, latencyRead(range, window, deployment), (r) => shapeTimeline(range, window, r, { p50: 'p50_seconds', p95: 'p95_seconds' }), signal)
  };
}

/**
 * One model-table page, then its shown models' tokens and costs in two
 * parallel batch reads; an empty page reads neither. A failed batch leaves
 * the page with that column unknown, never zero.
 */
export async function loadModels(
  executor: Executor,
  window: Window,
  deployment: string | null,
  cursor: { after: ModelKey } | { before: ModelKey } | null,
  signal?: AbortSignal
): Promise<Read<ModelPage>> {
  const summary = await read(executor, modelsRead(window, deployment, cursor), records, signal);
  if (!summary.value) return summary;
  const backward = cursor !== null && 'before' in cursor;
  const more = summary.value.length > MODEL_PAGE;
  const rows = summary.value.slice(0, MODEL_PAGE);
  if (backward) rows.reverse();
  const keys = rows.map((row): ModelKey => [String(row.deployment), String(row.model)]);
  const [tokens, costs] = keys.length
    ? await Promise.all([read(executor, tokensRead(window, keys), records, signal), read(executor, modelCostsRead(window, keys), records, signal)])
    : [{ value: [], problem: null }, { value: [], problem: null }];
  const tokensOf = new Map(
    (tokens.value ?? []).map((row) => [key(row), Object.fromEntries(TOKEN_DIMENSIONS.flatMap((name) => (row[name] === null || row[name] === undefined ? [] : [[name, String(row[name])]])))])
  );
  const costsOf = new Map<string, Cost[]>();
  for (const row of costs.value ?? []) costsOf.set(key(row), [...(costsOf.get(key(row)) ?? []), { currency: String(row.currency), amount: String(row.amount) }]);
  return {
    value: {
      rows: rows.map((row) => ({
        deployment: String(row.deployment),
        model: String(row.model),
        ...counts(row),
        p95: num(row.p95_seconds),
        tokens: tokens.value ? (tokensOf.get(key(row)) ?? {}) : null,
        costs: costs.value ? (costsOf.get(key(row)) ?? []) : null
      })),
      next: (backward || more) && keys.length ? keys[keys.length - 1] : null,
      previous: cursor && (!backward || more) && keys.length ? keys[0] : null,
      tokens: tokens.problem,
      costs: costs.problem
    },
    problem: null
  };
}

/**
 * `value` with each promised field settled. SvelteKit sends a page that
 * streams data with status 200, so the page answering a form post, whose
 * status carries the action's refusal, renders from settled data instead.
 */
export async function settled<T extends object>(value: T): Promise<{ [K in keyof T]: Awaited<T[K]> }> {
  return Object.fromEntries(await Promise.all(Object.entries(value).map(async ([key, field]) => [key, await field]))) as never;
}

/** This month's unpriced call count, or null when the read is refused or fails. */
export async function loadUnpricedMonth(executor: Executor, now: number, signal?: AbortSignal): Promise<number | null> {
  const [answer] = await executor.run([unpricedMonthRead(now)], signal);
  return answer.ok ? num((answer.value as QueryResult).rows[0]?.[0]) : null;
}

/* ---- Deployments ------------------------------------------------------------- */

/** What a caller writes to reach one model: `<deployment>/<model>`. */
export const modelPath = (ref: CardTypes.ModelRef) => `${ref.deployment}/${ref.model}`;

/** `<deployment>/<model>` as a model reference; the model may itself contain `/`. */
export function modelRef(path: string): CardTypes.ModelRef {
  const at = path.indexOf('/');
  if (at < 1 || at === path.length - 1) throw new Error('not a deployment model');
  return { deployment: path.slice(0, at), model: path.slice(at + 1) };
}

const ADAPTERS: Record<string, string> = { openai: 'OpenAI', anthropic: 'Anthropic', gemini: 'Google Gemini', vertex: 'Google Vertex', jev: 'Jev', openai_compatible: 'OpenAI-compatible' };
/** A provider adapter's display name. */
export const adapterLabel = (adapter: CardTypes.ProviderAdapter) => ADAPTERS[typeof adapter === 'string' ? adapter : Object.keys(adapter)[0]] ?? 'Other';
/** The named credential a deployment authenticates with, if any. */
export const credentialOf = (deployment: CardTypes.ProviderDeployment): string | null =>
  deployment.auth === 'none' ? null : 'bearer' in deployment.auth ? deployment.auth.bearer.credential : deployment.auth.api_key_header.credential;

/** Every `<deployment>/<model>` a caller can address, in deployment order. */
export const modelPaths = (deployments: readonly Pick<CardTypes.ProviderDeployment, 'name' | 'models'>[]) => deployments.flatMap((d) => (d.models ?? []).map((model) => `${d.name}/${model}`));

/* ---- Controls: editable rows and their wire form ----------------------------- */

/** One Limits row as the form edits it; blank numbers are no limit. */
export type LimitRow = { id: string; subject: string; target: string; rpm: string; tpm: string; concurrent: string };
/** One Budgets row; `period` is `day` or `month`. */
/** One Budget; `target` and `on_exhaustion` are carried unchanged from the stored budget. */
export type BudgetRow = { id: string; subject: string; period: 'day' | 'month'; amount: string; target: CardTypes.GatewayPolicyTarget; on_exhaustion?: CardTypes.BudgetExhaustionAction };
/** One Fallback rule; scope is `global`, `operation:<op>` or `model:<deployment>/<model>`. */
export type FallbackRow = { id: string; scope: string; candidates: string[] };
/** The Controls tab's editable policy, one section per card. */
export type Draft = {
  limits: LimitRow[];
  budgets: BudgetRow[];
  unknown: { cost: CardTypes.UnknownCostPolicy };
  fallback: FallbackRow[];
  capture: { mode: CardTypes.GatewayCaptureMode; request: boolean; response: boolean };
};
/** Each card and the draft sections its Save writes. */
export const SECTIONS = { limits: ['limits'], budgets: ['budgets', 'unknown'], fallback: ['fallback'], capture: ['capture'] } as const;
export type Section = keyof typeof SECTIONS;

const subjectKey = (subject: CardTypes.GatewayPolicySubject | CardTypes.GatewayLimitSubject) =>
  subject === 'tenant' ? 'tenant' : 'principal' in subject ? `principal:${subject.principal.principal_id}` : `role:${subject.role.role_name}`;
const targetKey = (target: CardTypes.GatewayPolicyTarget) =>
  target === 'all' ? 'all' : 'deployment' in target ? `deployment:${target.deployment.deployment}` : `model:${modelPath(target.model.model)}`;
const count = (value: number | null | undefined) => (value ? String(value) : '');

/**
 * The Controls draft of the stored governance, fallback and capture policies. Row ids count within their own
 * section, so saving one card leaves another card's rows matching their stored rows.
 */
export function draftOf(governance: Pick<CardTypes.GatewayGovernancePolicy, 'limits' | 'budgets' | 'unknown_cost'>, fallback: CardTypes.GatewayFallbackPolicy, capture: CardTypes.GatewayCapturePolicy): Draft {
  return {
    limits: governance.limits.map((limit, i) => ({
      id: `l${i + 1}`,
      subject: subjectKey(limit.subject),
      target: targetKey(limit.target),
      rpm: count(limit.requests_per_minute),
      tpm: count(limit.tokens_per_minute),
      concurrent: count(limit.concurrent_calls)
    })),
    budgets: governance.budgets.map((budget, i) => ({ id: `b${i + 1}`, subject: subjectKey(budget.subject), period: budget.period === 'calendar_day_utc' ? 'day' : 'month', amount: budget.amount, target: budget.target, on_exhaustion: budget.on_exhaustion })),
    unknown: { cost: governance.unknown_cost },
    fallback: fallback.rules.map((rule, i) => ({
      id: `f${i + 1}`,
      scope: rule.scope === 'global' ? 'global' : 'operation' in rule.scope ? `operation:${rule.scope.operation.operation}` : `model:${modelPath(rule.scope.model.model)}`,
      candidates: rule.candidates.map(modelPath)
    })),
    capture: { mode: capture.mode, request: capture.payload_fields.includes('request'), response: capture.payload_fields.includes('response') }
  };
}

/** A form subject as a policy subject; roles are only budget subjects. */
function subjectOf(key: string): CardTypes.GatewayPolicySubject {
  if (key === 'tenant') return 'tenant';
  const [kind, ...rest] = key.split(':');
  const value = rest.join(':');
  if (kind === 'principal' && value) return { principal: { principal_id: value } };
  if (kind === 'role' && value) return { role: { role_name: value } };
  throw new Error('unknown subject');
}
function targetOf(key: string): CardTypes.GatewayPolicyTarget {
  if (key === 'all') return 'all';
  if (key.startsWith('deployment:')) return { deployment: { deployment: key.slice('deployment:'.length) } };
  if (key.startsWith('model:')) return { model: { model: modelRef(key.slice('model:'.length)) } };
  throw new Error('unknown target');
}
const limitValue = (value: string) => (value.trim() ? Number(value.trim()) : null);

/** The draft's limits as stored limits. */
export const limitsOf = (rows: readonly LimitRow[]): CardTypes.GatewayLimit[] =>
  rows.map((row) => ({
    subject: subjectOf(row.subject) as CardTypes.GatewayLimitSubject,
    target: targetOf(row.target),
    requests_per_minute: limitValue(row.rpm),
    tokens_per_minute: limitValue(row.tpm),
    concurrent_calls: limitValue(row.concurrent)
  }));

/** The draft's budgets as stored budgets, all in `currency`. */
export const budgetsOf = (rows: readonly BudgetRow[], currency: string): CardTypes.GatewayBudget[] =>
  rows.map((row) => ({ subject: subjectOf(row.subject), target: row.target, period: row.period === 'day' ? 'calendar_day_utc' : 'calendar_month_utc', amount: row.amount.trim(), currency, ...(row.on_exhaustion ? { on_exhaustion: row.on_exhaustion } : {}) }));

/** The fallback policy the draft's rules describe. */
export function fallbackOf(rows: readonly FallbackRow[]): CardTypes.GatewayFallbackPolicy {
  return {
    rules: rows.map((row) => ({
      scope:
        row.scope === 'global'
          ? 'global'
          : row.scope.startsWith('operation:')
            ? { operation: { operation: row.scope.slice('operation:'.length) as CardTypes.GatewayOperation } }
            : { model: { model: modelRef(row.scope.slice('model:'.length)) } },
      candidates: row.candidates.map(modelRef)
    }))
  };
}

/** The capture write the draft describes; payload fields only in payload mode. */
export const captureOf = (capture: Draft['capture']): CardTypes.GatewayCapturePolicyWrite => ({
  mode: capture.mode,
  payload_fields: capture.mode === 'payload' ? [...(capture.request ? ['request' as const] : []), ...(capture.response ? ['response' as const] : [])] : []
});

/* ---- Pricing ----------------------------------------------------------------- */

/** The price-in-force dimensions the Pricing table shows, each in its own column. */
export const PRICE_DIMENSIONS = [
  ['input', 'input_tokens', 'Input'],
  ['output', 'output_tokens', 'Output'],
  ['cached', 'cache_read_input_tokens', 'Cached input']
] as const;
export type PriceField = (typeof PRICE_DIMENSIONS)[number][0];

/** Tokens per billing unit: `tokens`, `1k_tokens` or `1m_tokens`. */
const TOKENS_PER_UNIT: Record<string, number> = { tokens: 1, '1k_tokens': 1_000, '1m_tokens': 1_000_000 };

/**
 * A dimension's base price per million tokens, or null when no rate names it
 * in a token unit. A tiered dimension shows its lowest tier.
 */
export function perMillion(rates: readonly CardTypes.GatewayPriceRate[], dimension: string): number | null {
  const rate = rates.filter((r) => r.dimension === dimension && r.unit in TOKENS_PER_UNIT).sort((a, b) => (a.min_input_tokens ?? 0) - (b.min_input_tokens ?? 0))[0];
  return rate ? (Number(rate.price) * 1_000_000) / TOKENS_PER_UNIT[rate.unit] : null;
}

/** Whether a dimension's price changes above an input-token threshold. */
export const tiered = (rates: readonly CardTypes.GatewayPriceRate[]) => rates.some((rate) => (rate.min_input_tokens ?? 0) > 0);

/* ---- Display formatting ------------------------------------------------------ */

const int = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
const one = new Intl.NumberFormat('en-US', { maximumFractionDigits: 1 });
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const pad = (n: number) => String(n).padStart(2, '0');

export const fmtInt = (n: number) => int.format(n);
export const fmtPct = (n: number) => `${one.format(n * 100)}%`;
/** Compact counts: 1,400 → 1,400; 14,000 → 14k; 2,300,000 → 2.3M. */
export function fmtCompact(n: number | null | undefined): string {
  if (n === null || n === undefined) return '—';
  const abs = Math.abs(n);
  if (abs >= 1e9) return `${one.format(n / 1e9)}B`;
  if (abs >= 1e6) return `${one.format(n / 1e6)}M`;
  if (abs >= 1e4) return `${one.format(n / 1e3)}k`;
  return abs < 10 && n % 1 ? one.format(n) : int.format(n);
}
/** An amount in its own currency; amounts in different currencies are never added together. */
export function fmtMoney(amount: number | string, currency: string, digits = 2): string {
  return new Intl.NumberFormat('en-US', { style: 'currency', currency, minimumFractionDigits: digits, maximumFractionDigits: Math.max(digits, 2) }).format(Number(amount));
}
/** Seconds as `820 ms` or `2.1 s`. */
export function fmtSeconds(seconds: number | null | undefined): string {
  if (seconds === null || seconds === undefined) return '—';
  return seconds < 1 ? `${int.format(seconds * 1000)} ms` : `${one.format(seconds)} s`;
}
/** `24 Nov 2026, 13:00 UTC` */
export function fmtWhen(ms: number): string {
  const d = new Date(ms);
  return `${d.getUTCDate()} ${MONTHS[d.getUTCMonth()]} ${d.getUTCFullYear()}, ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())} UTC`;
}
export const fmtDay = (ms: number) => {
  const d = new Date(ms);
  return `${d.getUTCDate()} ${MONTHS[d.getUTCMonth()]}`;
};
export const fmtClock = (ms: number) => {
  const d = new Date(ms);
  return `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
};
