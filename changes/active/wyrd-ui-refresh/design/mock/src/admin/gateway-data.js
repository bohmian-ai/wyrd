// Sample LLM Gateway values for the preview, shaped after wyrd-spec's gateway contracts: `ProviderDeployment`
// (adapter, credential, model allowlist, Open or Granted access), `GatewayGovernancePolicy` (limits, budgets,
// versioned pricing, unknown-cost admission; one currency), `GatewayFallbackPolicy` and `GatewayCapturePolicy`.
// A caller addresses `<deployment>/<model>`; that is the Gateway's model, not a Card Model. Values are illustrative.
import { seeded } from './format.js';

export const NOW = Date.UTC(2026, 10, 24, 13, 0);
const HOUR = 3_600_000;

export const DEPLOYMENTS = [
  { key: 'support-chat', name: 'Support chat', adapter: 'OpenAI', models: ['gpt-4.1-mini', 'gpt-4.1'], credential: 'openai-prod', access: 'granted', grants: ['Support agents', 'support-bot'], state: 'active' },
  { key: 'summaries', name: 'Summaries', adapter: 'Anthropic', models: ['claude-sonnet-4-5'], credential: 'anthropic-main', access: 'open', grants: [], state: 'active' },
  { key: 'embeddings', name: 'Embeddings', adapter: 'Google Gemini', models: ['gemini-embedding-001'], credential: 'gemini-team', access: 'granted', grants: ['indexer'], state: 'active' },
  { key: 'eval-judge', name: 'Eval judge', adapter: 'OpenAI', models: ['ft:gpt-4.1-mini:acme:judge-v3'], credential: 'openai-prod', access: 'granted', grants: ['Verification runs'], state: 'active' },
  { key: 'vertex-batch', name: 'Vertex batch', adapter: 'Google Vertex', models: ['gemini-2.5-pro'], credential: 'vertex-sa', access: 'open', grants: [], state: 'refusing', reason: 'Its credential was revoked' },
];

/** Every address a caller can use: `<deployment>/<model>`. */
export const MODEL_REFS = DEPLOYMENTS.flatMap((d) => d.models.map((m) => `${d.key}/${m}`));
export const OPERATIONS = [['chat_completions', 'Chat Completions'], ['responses', 'Responses'], ['embeddings', 'Embeddings'], ['batches', 'Batches']];
/** Limit subjects are the workspace or one principal; budgets may also name a role. */
export const PRINCIPALS = ['alice', 'support-bot', 'indexer'];
export const ROLES = ['Support agents', 'Analysts'];
/** The workspace's one pricing currency: active prices and budgets must share it. */
export const CURRENCY = 'USD';
/** Known cost so far in the current UTC day and month, and calls whose cost is unknown this month. */
export const SPEND = { day: 18.42, month: 371.06, unpricedMonth: 7_420 };

/**
 * Usage over the last 30 days per deployment and model. `costs` are known costs, one entry per currency the calls
 * recorded (a summaries price change on 1 Nov moved it from EUR to USD); `unpriced` counts calls with no usable
 * price. Shorter ranges scale these by the range's share.
 */
const USAGE_30D = [
  { deployment: 'support-chat', model: 'gpt-4.1-mini', requests: 182_400, failed: 310, refused: 1_210, p50: 0.82, p95: 2.1, input: 91_200_000, output: 18_400_000, cached: 40_100_000, costs: [{ amount: 61.89, currency: 'USD' }], unpriced: 0 },
  { deployment: 'support-chat', model: 'gpt-4.1', requests: 12_900, failed: 41, refused: 88, p50: 1.9, p95: 5.4, input: 14_800_000, output: 3_100_000, cached: 2_400_000, costs: [{ amount: 52.12, currency: 'USD' }], unpriced: 0 },
  { deployment: 'summaries', model: 'claude-sonnet-4-5', requests: 24_300, failed: 96, refused: 0, p50: 3.1, p95: 8.8, input: 60_400_000, output: 9_800_000, cached: 21_000_000, costs: [{ amount: 214.4, currency: 'USD' }, { amount: 71.9, currency: 'EUR', before: '2026-11-01' }], unpriced: 0 },
  { deployment: 'embeddings', model: 'gemini-embedding-001', requests: 410_000, failed: 220, refused: 0, p50: 0.11, p95: 0.34, input: 205_000_000, output: null, cached: null, costs: [{ amount: 30.75, currency: 'USD' }], unpriced: 0 },
  { deployment: 'eval-judge', model: 'ft:gpt-4.1-mini:acme:judge-v3', requests: 8_800, failed: 12, refused: 0, p50: 1.2, p95: 3.3, input: 26_400_000, output: 1_700_000, cached: 0, costs: [], unpriced: 8_800 },
  { deployment: 'vertex-batch', model: 'gemini-2.5-pro', requests: 2_100, failed: 18, refused: 640, p50: 6.2, p95: 19.5, input: 48_300_000, output: 2_900_000, cached: null, costs: [{ amount: 73.4, currency: 'USD' }], unpriced: 260 },
];

export const RANGES = { '24h': { label: '24 hours', share: 1 / 30, points: 24, step: HOUR }, '7d': { label: '7 days', share: 7 / 30, points: 28, step: 6 * HOUR }, '30d': { label: '30 days', share: 1, points: 30, step: 24 * HOUR } };

export function usage(range) {
  const share = RANGES[range].share;
  const s = (n) => (n === null ? null : Math.round(n * share));
  return USAGE_30D.map((u) => ({
    ...u,
    requests: s(u.requests), failed: s(u.failed), refused: s(u.refused), input: s(u.input), output: s(u.output), cached: s(u.cached), unpriced: s(u.unpriced),
    // A cost recorded under an earlier price version appears only in a range that reaches back before the change.
    costs: u.costs.filter((c) => !c.before || range === '30d').map((c) => ({ ...c, amount: Math.round(c.amount * share * 100) / 100 })),
  }));
}

/** Requests per bucket by outcome, and latency percentiles the server computed over the selected calls. */
export function timeline(range, rows) {
  const { points, step } = RANGES[range];
  const r = seeded(points * 7 + rows.length);
  const x = Array.from({ length: points }, (_, i) => NOW - (points - 1 - i) * step);
  const total = rows.reduce((a, u) => a + u.requests, 0);
  const failed = rows.reduce((a, u) => a + u.failed, 0);
  const refused = rows.reduce((a, u) => a + u.refused, 0);
  const shape = x.map((t) => {
    const h = new Date(t).getUTCHours();
    return range === '24h' ? 0.45 + 0.9 * Math.max(0, Math.sin(((h - 6) / 24) * 2 * Math.PI)) + 0.15 * r() : 0.75 + 0.5 * r();
  });
  const norm = shape.reduce((a, v) => a + v, 0);
  const split = (n) => shape.map((v) => Math.round((n * v) / norm));
  const p95 = Math.max(0, ...rows.map((u) => u.p95));
  const p50 = rows.length ? rows.reduce((a, u) => a + u.p50 * u.requests, 0) / Math.max(1, total) : 0;
  return {
    x,
    requests: [
      { label: 'Succeeded', values: split(total - failed - refused) },
      { label: 'Failed', values: split(failed) },
      { label: 'Refused by policy', values: split(refused) },
    ],
    latency: [
      { label: 'p50', values: x.map(() => +(p50 * (0.85 + 0.3 * r())).toFixed(2)) },
      { label: 'p95', values: x.map(() => +(p95 * (0.8 + 0.35 * r())).toFixed(2)) },
    ],
  };
}

/** The public price catalog snapshot, as the server last fetched it in the background. */
export const CATALOG = {
  source: 'genai-prices',
  current: { revision: '2026-11-24.3', fetched: Date.UTC(2026, 10, 24, 12, 0), attempted: Date.UTC(2026, 10, 24, 12, 0) },
  stale: { revision: '2026-11-21.1', fetched: Date.UTC(2026, 10, 21, 9, 0), attempted: Date.UTC(2026, 10, 24, 12, 0), problem: 'The last 75 hourly fetches failed: the catalog source did not respond.' },
};

/**
 * Prices per deployment model, per million tokens, from the catalog. `versions` lists the immutable price versions
 * calls have recorded, newest first: [version, applies from, source, currency]; `catalog` is the snapshot in use. `conditional` marks a catalog rate with a condition Wyrd does not represent: calls
 * under it are unpriced. `catalog: null` means the catalog has no price for the model.
 */
export const PRICES = [
  { model: 'gpt-4.1-mini', provider: 'OpenAI', catalog: { input: 0.4, output: 1.6, cached: 0.1 }, versions: [['catalog', '14 Apr 2025', 'Catalog', 'USD']] },
  { model: 'gpt-4.1', provider: 'OpenAI', catalog: { input: 2, output: 8, cached: 0.5 }, versions: [['catalog', '14 Apr 2025', 'Catalog', 'USD']] },
  { model: 'claude-sonnet-4-5', provider: 'Anthropic', catalog: { input: 3, output: 15, cached: 0.3 }, versions: [['acme-2026-11', '1 Nov 2026', 'Tenant override', 'USD'], ['acme-2026-eur', '1 Oct 2026', 'Tenant override', 'EUR'], ['catalog', '29 Sep 2025', 'Catalog', 'USD']] },
  { model: 'gemini-embedding-001', provider: 'Google', catalog: { input: 0.15, output: null, cached: null }, versions: [['catalog', '20 May 2025', 'Catalog', 'USD']] },
  { model: 'gemini-2.5-pro', provider: 'Google', catalog: { input: 1.25, output: 10, cached: null }, conditional: 'Prompts over 200k tokens have another rate Wyrd does not represent; those calls are unpriced.', versions: [['catalog', '17 Jun 2025', 'Catalog', 'USD']] },
  { model: 'ft:gpt-4.1-mini:acme:judge-v3', provider: 'OpenAI', catalog: null, versions: [] },
];

/** The tenant's negotiated price in force when the preview opens. */
export const OVERRIDES = { 'claude-sonnet-4-5': { input: '2.55', output: '12.75', cached: '0.26', from: '2026-11-01', note: 'Negotiated, contract 2026' } };
