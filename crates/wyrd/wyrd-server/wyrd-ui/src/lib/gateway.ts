/**
 * LLM Gateway administration: the Bifrost reads the Settings Gateway pages
 * issue over `bifrost.gateway.calls`, the shaping of their answers, the
 * Controls tab's editable rows and their wire form, and display formatting.
 *
 * Every read is bounded to one `started_at` range, which prunes the table's
 * hourly partitions, and is tenant-scoped by Bifrost itself. Counts, costs and
 * exact percentiles (`percentile_cont`) are aggregated in SQL over call rows, never over buckets or
 * groups, so a range total is never a sum of averages. Costs stay per
 * currency and unpriced calls are counted, never valued at zero.
 */
import type { CardTypes } from 'wyrd-ai';
import type { Executor, Problem, QueryResult, WireRequest } from 'wyrd-ai-ui/loaders';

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
export const rangeOf = (value: string | null): RangeKey => (value && value in RANGES ? (value as RangeKey) : DEFAULT_RANGE);

/** Most rows one grouped read may return; a tenant's deployment models and buckets stay far below it. */
const MAX_ROWS = 5_000;

/** A call admitted by policy that did not succeed. */
const FAILED = "outcome <> 'succeeded' AND NOT refused";
/**
 * A call that consumed provider work but has no usable price: it succeeded or
 * reported usage, and no cost was derived. A refused call or a failure that
 * reported no usage was never billed, so it is not unpriced.
 */
const UNPRICED = "cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR usage IS NOT NULL)";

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

/**
 * The Overview's two reads, issued together: one scan of the calls grouped
 * per bucket, per deployment model, per deployment model and currency, per
 * currency and over the range; and one scan of their usage amounts grouped
 * per deployment model and token dimension. `deployment`, when set, narrows
 * both to one deployment.
 */
export function overviewReads(range: RangeKey, window: Window, deployment: string | null): WireRequest[] {
  const params: string[] = [new Date(window.from).toISOString(), new Date(window.to).toISOString()];
  const scope = `started_at >= $1::timestamptz AND started_at < $2::timestamptz${deployment ? ` AND requested_model['deployment'] = $3` : ''}`;
  if (deployment) params.push(deployment);
  const bucket = `$${params.length + 1}::interval`;
  const calls = [
    `SELECT grouping(at) AS g_at, grouping(deployment) AS g_model, grouping(currency) AS g_currency, at, deployment, model, currency,`,
    ` count(*) AS requests, count(*) FILTER (WHERE ${FAILED}) AS failed, count(*) FILTER (WHERE refused) AS refused,`,
    ` count(*) FILTER (WHERE ${UNPRICED}) AS unpriced,`,
    ` CAST(sum(CAST(cost AS DECIMAL(38, 12))) AS VARCHAR) AS cost,`,
    ` percentile_cont(0.5) WITHIN GROUP (ORDER BY latency_s) AS p50, percentile_cont(0.95) WITHIN GROUP (ORDER BY latency_s) AS p95`,
    ` FROM (SELECT date_bin(${bucket}, started_at) AS at, requested_model['deployment'] AS deployment, requested_model['model'] AS model,`,
    ` outcome, refused, cost, currency, usage, date_part('epoch', terminal_at) - date_part('epoch', started_at) AS latency_s`,
    ` FROM bifrost.gateway.calls WHERE ${scope}) AS scoped`,
    ` GROUP BY GROUPING SETS ((at), (deployment, model), (deployment, model, currency), (currency), ())`,
    ` ORDER BY g_at, at, deployment, model, currency`
  ].join('');
  const tokens = [
    `SELECT deployment, model, dimension, CAST(sum(CAST(quantity AS DECIMAL(38, 0))) AS VARCHAR) AS quantity`,
    ` FROM (SELECT requested_model['deployment'] AS deployment, requested_model['model'] AS model, u['dimension'] AS dimension, u['unit'] AS unit, u['quantity'] AS quantity`,
    ` FROM (SELECT requested_model, unnest(usage) AS u FROM bifrost.gateway.calls WHERE ${scope}) AS amounts) AS usage`,
    ` WHERE unit = 'tokens' AND dimension IN (${TOKEN_DIMENSIONS.map((name) => `'${name}'`).join(', ')})`,
    ` GROUP BY deployment, model, dimension ORDER BY deployment, model, dimension`
  ].join('');
  return [
    { op: 'bifrost.query', sql: calls, params: [...params, RANGES[range].bucket], max_rows: MAX_ROWS },
    { op: 'bifrost.query', sql: tokens, params, max_rows: MAX_ROWS }
  ];
}

/**
 * The read counting this UTC month's calls that had no usable price, for the
 * Budgets card. Only the time range is a scan predicate; the unpriced test is
 * an aggregate filter, as in the Overview, because Bifrost cannot push a
 * `usage IS NOT NULL` list-column predicate into its table scan.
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
type Counts = { requests: number; failed: number; refused: number; unpriced: number };
/** One deployment model's range totals. */
export type ModelUsage = Counts & {
  deployment: string;
  model: string;
  /** Seconds; null when no call in the range finished. */
  p95: number | null;
  /** Summed tokens per dimension; absent when no call reported that dimension. */
  tokens: Partial<Record<TokenDimension, number>>;
  costs: Cost[];
};
/** The Overview's figures, all from the two reads. */
export type Overview = {
  totals: Counts;
  costs: Cost[];
  models: ModelUsage[];
  /** Bucket starts and, per bucket, outcome counts and latency percentiles; a bucket without calls is a gap. */
  timeline: { x: number[]; succeeded: (number | null)[]; failed: (number | null)[]; refused: (number | null)[]; p50: (number | null)[]; p95: (number | null)[] };
};

const num = (value: unknown) => (value === null || value === undefined ? null : Number(value));

/** Rows of `result` as records keyed by column name. */
function records(result: QueryResult): Record<string, unknown>[] {
  const names = result.columns.map((column) => column.name);
  return result.rows.map((row) => Object.fromEntries(names.map((name, i) => [name, row[i]])));
}

/** An instant Bifrost returned, as epoch milliseconds; a zone-less timestamp is UTC. */
const instant = (value: unknown) => (typeof value === 'number' ? value : Date.parse(/[zZ]|[+-]\d\d:?\d\d$/.test(String(value)) ? String(value) : `${String(value)}Z`));

/** Shape the Overview's two answers over `window`, bucketed per `range`. */
export function shapeOverview(range: RangeKey, window: Window, calls: QueryResult, tokens: QueryResult): Overview {
  const rows = records(calls);
  const counts = (row: Record<string, unknown>): Counts => ({
    requests: num(row.requests) ?? 0,
    failed: num(row.failed) ?? 0,
    refused: num(row.refused) ?? 0,
    unpriced: num(row.unpriced) ?? 0
  });
  const set = (at: number, model: number, currency: number) =>
    rows.filter((row) => num(row.g_at) === at && num(row.g_model) === model && num(row.g_currency) === currency);
  const priced = (row: Record<string, unknown>): Cost[] => (row.currency !== null && row.cost !== null ? [{ currency: String(row.currency), amount: String(row.cost) }] : []);
  const key = (row: Record<string, unknown>) => `${row.deployment}\u0000${row.model}`;
  const costs = new Map<string, Cost[]>();
  for (const row of set(1, 0, 0)) costs.set(key(row), [...(costs.get(key(row)) ?? []), ...priced(row)]);
  const usage = new Map<string, ModelUsage['tokens']>();
  for (const row of records(tokens)) {
    const quantity = num(row.quantity);
    if (quantity !== null) usage.set(key(row), { ...usage.get(key(row)), [String(row.dimension)]: quantity });
  }
  const models = set(1, 0, 1).map((row) => ({
    deployment: String(row.deployment),
    model: String(row.model),
    ...counts(row),
    p95: num(row.p95),
    tokens: usage.get(key(row)) ?? {},
    costs: costs.get(key(row)) ?? []
  }));
  const { step } = RANGES[range];
  const x = Array.from({ length: Math.round((window.to - window.from) / step) }, (_, i) => window.from + i * step);
  const buckets = new Map(set(0, 1, 1).map((row) => [instant(row.at), row]));
  const series = (pick: (row: Record<string, unknown>) => number | null) => x.map((at) => (buckets.has(at) ? pick(buckets.get(at)!) : null));
  const total = set(1, 1, 1)[0];
  return {
    totals: total ? counts(total) : { requests: 0, failed: 0, refused: 0, unpriced: 0 },
    costs: set(1, 1, 0).flatMap(priced),
    models,
    timeline: {
      x,
      succeeded: series((row) => (num(row.requests) ?? 0) - (num(row.failed) ?? 0) - (num(row.refused) ?? 0)),
      failed: series((row) => num(row.failed)),
      refused: series((row) => num(row.refused)),
      p50: series((row) => num(row.p50)),
      p95: series((row) => num(row.p95))
    }
  };
}

/**
 * Run the Overview's two reads as one concurrent batch and shape them; a
 * refused or failed read is its problem, never an empty Overview.
 */
export async function loadOverview(executor: Executor, range: RangeKey, now: number, deployment: string | null, signal?: AbortSignal) {
  const window = windowOf(range, now);
  const [calls, tokens] = await executor.run(overviewReads(range, window, deployment), signal);
  if (!calls.ok) return { overview: null, problem: calls.problem };
  if (!tokens.ok) return { overview: null, problem: tokens.problem };
  return { overview: shapeOverview(range, window, calls.value as QueryResult, tokens.value as QueryResult), problem: null as Problem | null };
}

/** This month's unpriced call count, or null when the read is refused or fails. */
export async function loadUnpricedMonth(executor: Executor, now: number, signal?: AbortSignal): Promise<number | null> {
  const [read] = await executor.run([unpricedMonthRead(now)], signal);
  return read.ok ? num((read.value as QueryResult).rows[0]?.[0]) : null;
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
export const modelPaths = (deployments: readonly CardTypes.ProviderDeployment[]) => deployments.flatMap((d) => (d.models ?? []).map((model) => `${d.name}/${model}`));

/* ---- Controls: editable rows and their wire form ----------------------------- */

/** One Limits row as the form edits it; blank numbers are no limit. */
export type LimitRow = { id: string; subject: string; target: string; rpm: string; tpm: string; concurrent: string };
/** One Budgets row; `period` is `day` or `month`. */
export type BudgetRow = { id: string; subject: string; period: 'day' | 'month'; amount: string };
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
export function draftOf(governance: CardTypes.GatewayGovernancePolicy, fallback: CardTypes.GatewayFallbackPolicy, capture: CardTypes.GatewayCapturePolicy): Draft {
  return {
    limits: governance.limits.map((limit, i) => ({
      id: `l${i + 1}`,
      subject: subjectKey(limit.subject),
      target: targetKey(limit.target),
      rpm: count(limit.requests_per_minute),
      tpm: count(limit.tokens_per_minute),
      concurrent: count(limit.concurrent_calls)
    })),
    budgets: governance.budgets.map((budget, i) => ({ id: `b${i + 1}`, subject: subjectKey(budget.subject), period: budget.period === 'calendar_day_utc' ? 'day' : 'month', amount: budget.amount })),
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

/** The governance policy `current` with the draft's limits replaced. */
export function withLimits(current: CardTypes.GatewayGovernancePolicy, rows: readonly LimitRow[]): CardTypes.GatewayGovernancePolicy {
  return {
    ...current,
    limits: rows.map((row) => ({
      subject: subjectOf(row.subject) as CardTypes.GatewayLimitSubject,
      target: targetOf(row.target),
      requests_per_minute: limitValue(row.rpm),
      tokens_per_minute: limitValue(row.tpm),
      concurrent_calls: limitValue(row.concurrent)
    }))
  };
}

/** The governance policy `current` with the draft's budgets and unknown-cost admission, all in `currency`. */
export function withBudgets(current: CardTypes.GatewayGovernancePolicy, rows: readonly BudgetRow[], unknown: CardTypes.UnknownCostPolicy, currency: string): CardTypes.GatewayGovernancePolicy {
  return {
    ...current,
    budgets: rows.map((row) => ({ subject: subjectOf(row.subject), period: row.period === 'day' ? 'calendar_day_utc' : 'calendar_month_utc', amount: row.amount.trim(), currency })),
    unknown_cost: unknown
  };
}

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

/**
 * The workspace's one pricing currency: the currency active prices and
 * budgets already share, else the catalog's US dollars. The server enforces
 * the rule; the form uses it to say which currency a new amount is in.
 */
export function currencyOf(governance: CardTypes.GatewayGovernancePolicy): string {
  return governance.pricing.find((entry) => entry.active)?.currency ?? governance.budgets[0]?.currency ?? 'USD';
}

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
