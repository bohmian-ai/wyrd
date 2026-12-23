// Sample telemetry for the tenant Observe Overview. One row per Service Card version and environment, with a root-span
// rate, error share, latency and error-log rate; a signal a service does not send is `false`, so its figures are
// unknown (null), never zero. Every figure on the page (stats, charts, table) sums the same per-bucket samples, the way
// the server would aggregate one population. Latency over several services is a request-weighted mean of their
// buckets, standing in for the server's pooled quantile.
import { seeded } from '../admin/format.js';
import { href } from '../admin/state.svelte.js';

export const NOW = Date.UTC(2026, 10, 25, 14, 30);
const MIN = 60_000;
const HOUR = 60 * MIN;

export const RANGES = {
  '1h': { label: '1 hour', step: 5 * MIN, n: 12, per: '5 minutes' },
  '6h': { label: '6 hours', step: 15 * MIN, n: 24, per: '15 minutes' },
  '24h': { label: '24 hours', step: HOUR, n: 24, per: 'hour' },
  '7d': { label: '7 days', step: 6 * HOUR, n: 28, per: '6 hours' },
};
export const DEFAULT_RANGE = '24h';
export const ENVIRONMENTS = ['production', 'staging'];

/** In the partial preview, traces arrive late: nothing after this instant has been received yet. */
export const TRACE_CUT = NOW - 38 * MIN;
/** In the partial preview, retrieval-api in staging stopped sending anything at this instant. */
export const STOPPED_AT = NOW - 3 * HOUR;

const ALL = { traces: true, logs: true, metrics: true };
export const SERVICES = [
  { name: 'support-desk', version: 'v2.3.0', what: 'Support agent', env: 'production', rate: 5200, err: 0.011, p50: 2.1, p95: 7.8, logs: 22, signals: ALL },
  { name: 'support-desk', version: 'v2.4.0-rc.1', what: 'Support agent', env: 'staging', rate: 240, err: 0.034, p50: 2.4, p95: 9.6, logs: 4, signals: ALL },
  { name: 'claims-triage', version: 'v1.8.4', what: 'Claims classifier', env: 'production', rate: 9800, err: 0.006, p50: 0.42, p95: 1.9, logs: 30, signals: ALL, incident: true },
  { name: 'claims-triage', version: 'v1.9.0', what: 'Claims classifier', env: 'staging', rate: 300, err: 0.008, p50: 0.45, p95: 1.6, logs: 2, signals: ALL },
  { name: 'retrieval-api', version: 'v2.0.1', what: 'Retrieval for support-desk', env: 'production', rate: 14800, err: 0.002, p50: 0.09, p95: 0.31, logs: 6, signals: ALL },
  { name: 'retrieval-api', version: 'v2.1.0', what: 'Retrieval for support-desk', env: 'staging', rate: 600, err: 0.004, p50: 0.1, p95: 0.38, logs: 1, signals: ALL, stops: true },
  { name: 'fraud-scorer', version: 'v5.1.0', what: 'Fraud model', env: 'production', rate: 22000, err: 0.0008, p50: 0.018, p95: 0.061, logs: 0, signals: { traces: true, logs: false, metrics: true } },
  { name: 'doc-summarizer', version: 'v0.9.3', what: 'Document summarizer', env: 'production', rate: 1400, err: 0.007, p50: 3.2, p95: 11.5, logs: 5, signals: ALL },
  { name: 'ocr-extract', version: 'v2.4.0', what: 'OCR pipeline', env: 'production', rate: 0, err: 0, p50: 0, p95: 0, logs: 9, signals: { traces: false, logs: true, metrics: true } },
  { name: 'embed-backfill', version: 'v1.2.0', what: 'Embedding batch job', env: 'staging', rate: 0, err: 0, p50: 0, p95: 0, logs: 0, signals: { traces: false, logs: false, metrics: true } },
];

/** Recent failed root spans: minutes ago, service, environment, operation, status message, duration, trace id. */
const FAILURES = [
  [3, 'support-desk', 'production', 'chat.reply', 'Tool call search_orders timed out after 30 s', 31.2, '4bf92f3577b34da6a3ce929d0e0e4736'],
  [11, 'claims-triage', 'production', 'POST /v1/classify', 'Upstream model returned 503', 2.4, '9a1c0e77f2b84f05b6d1c2a3e4f50617'],
  [26, 'doc-summarizer', 'production', 'summarize.document', 'Context length exceeded (131,072 tokens)', 0.8, 'c3d4e5f60718293a4b5c6d7e8f901a2b'],
  [52, 'support-desk', 'staging', 'chat.reply', 'Output failed JSON schema: missing "ticket_id"', 6.1, '0e4d8a51c39b7f60a1b2c3d4e5f60718'],
  [134, 'claims-triage', 'production', 'POST /v1/classify', 'Feature store lookup failed: connection reset', 1.1, '7f6e5d4c3b2a19087f6e5d4c3b2a1908'],
  [171, 'claims-triage', 'production', 'POST /v1/classify', 'Upstream model returned 503', 2.2, '1a2b3c4d5e6f708192a3b4c5d6e7f809'],
  [265, 'retrieval-api', 'production', 'GET /v1/search', 'Index shard 3 unavailable', 0.4, 'aa01bb02cc03dd04ee05ff0611223344'],
  [640, 'fraud-scorer', 'production', 'score.transaction', 'Model input missing feature merchant_age_days', 0.02, '55667788990011aabbccddeeff001122'],
  [1900, 'support-desk', 'production', 'chat.reply', 'Rate limited by provider (429)', 12.9, 'deadbeefcafe0123456789abcdef0123'],
  [5200, 'doc-summarizer', 'production', 'summarize.document', 'Provider returned an empty completion', 4.4, '0123456789abcdef0fedcba987654321'],
];

const sumOrNull = (values) => (values.some((v) => v !== null) ? values.reduce((a, v) => a + (v ?? 0), 0) : null);
/** Request-weighted mean of `pick` over buckets; null when no bucket has requests. */
function weighted(buckets, pick) {
  let w = 0;
  let s = 0;
  for (const b of buckets) if (b.requests) { w += b.requests; s += b.requests * pick(b); }
  return w ? s / w : null;
}

/** One row's samples per bucket. A bucket the row did not report has null figures. */
function buckets(row, index, rangeKey, partial) {
  const { step, n } = RANGES[rangeKey];
  const rnd = seeded(index * 97 + rangeKey.length * 13 + n);
  return Array.from({ length: n }, (_, i) => {
    const start = NOW - (n - i) * step;
    const end = start + step;
    const hours = step / HOUR;
    const hourOfDay = (start / HOUR) % 24;
    const diurnal = 1 + 0.35 * Math.sin((2 * Math.PI * (hourOfDay - 8)) / 24);
    const spike = row.incident && end > NOW - 5 * HOUR && start < NOW - 3 * HOUR ? 4 : 1;
    const stopped = partial && row.stops && end > STOPPED_AT;
    const traced = row.signals.traces && !stopped && !(partial && end > TRACE_CUT);
    const requests = traced ? Math.round(row.rate * hours * diurnal * (0.9 + 0.2 * rnd())) : null;
    return {
      requests,
      errors: traced ? Math.round(requests * row.err * spike * (0.8 + 0.4 * rnd())) : null,
      p50: traced ? row.p50 * (0.92 + 0.16 * rnd()) * (spike > 1 ? 1.3 : 1) : null,
      p95: traced ? row.p95 * (0.9 + 0.2 * rnd()) * (spike > 1 ? 1.7 : 1) : null,
      errorLogs: row.signals.logs && !stopped ? Math.round(row.logs * hours * diurnal * spike * (0.7 + 0.6 * rnd())) : null,
    };
  });
}

/**
 * The Overview for a range and filters: `rows` (one per service version and environment, ordered by error spans, then
 * name), the timeline `x`, per-environment request series, error-rate and latency series, totals, and coverage.
 */
export function overview(rangeKey, environment, service, partial) {
  const { step, n } = RANGES[rangeKey];
  const x = Array.from({ length: n }, (_, i) => NOW - (n - i) * step);
  const picked = SERVICES.map((row, index) => ({ row, index })).filter(({ row }) => (environment === 'all' || row.env === environment) && (service === 'all' || row.name === service));
  const rows = picked.map(({ row, index }) => {
    const b = buckets(row, index, rangeKey, partial);
    const requests = sumOrNull(b.map((v) => v.requests));
    const errors = sumOrNull(b.map((v) => v.errors));
    const stopped = partial && row.stops;
    return {
      ...row, buckets: b, requests, errors,
      errorRate: requests ? errors / requests : null,
      p95Range: weighted(b, (v) => v.p95),
      errorLogs: sumOrNull(b.map((v) => v.errorLogs)),
      lastSeen: stopped ? STOPPED_AT : NOW,
      stopped,
    };
  }).sort((a, b) => (b.errors ?? -1) - (a.errors ?? -1) || a.name.localeCompare(b.name));

  const traced = rows.filter((r) => r.signals.traces);
  const at = (i, list = traced) => list.map((r) => r.buckets[i]);
  const envs = environment === 'all' ? ENVIRONMENTS : [environment];
  const requestsBy = envs.map((e) => ({ label: e, values: x.map((_, i) => sumOrNull(at(i, traced.filter((r) => r.env === e)).map((v) => v.requests))) }))
    .filter((s) => s.values.some((v) => v !== null));
  const total = (k) => sumOrNull(rows.map((r) => r[k]));
  const requests = total('requests');
  const errors = total('errors');
  const allBuckets = traced.flatMap((r) => r.buckets);
  const latest = (signal, fresh) => (rows.some((r) => r.signals[signal] && !r.stopped) ? fresh : rows.some((r) => r.signals[signal]) ? STOPPED_AT : null);

  return {
    x, rows,
    requestsBy,
    errorRate: [{ label: 'Error rate', values: x.map((_, i) => { const b = at(i); const q = sumOrNull(b.map((v) => v.requests)); return q ? (100 * sumOrNull(b.map((v) => v.errors))) / q : null; }) }],
    latency: [
      { label: 'p50', values: x.map((_, i) => weighted(at(i), (v) => v.p50)) },
      { label: 'p95', values: x.map((_, i) => weighted(at(i), (v) => v.p95)) },
    ],
    totals: {
      requests, errors,
      errorRate: requests ? errors / requests : null,
      p95: weighted(allBuckets, (v) => v.p95),
      errorLogs: total('errorLogs'),
      services: new Set(rows.map((r) => r.name)).size,
      tracedServices: new Set(traced.map((r) => r.name)).size,
      loggedServices: new Set(rows.filter((r) => r.signals.logs).map((r) => r.name)).size,
    },
    coverage: ['traces', 'logs', 'metrics'].map((signal) => ({
      signal,
      reporting: rows.filter((r) => r.signals[signal] && !r.stopped).length,
      silent: rows.filter((r) => !r.signals[signal] || r.stopped),
      latest: latest(signal, signal === 'traces' && partial ? TRACE_CUT : signal === 'metrics' ? NOW - MIN : NOW),
      delayed: signal === 'traces' && partial,
    })),
    failures: FAILURES
      .map(([ago, name, env, operation, message, duration, trace]) => ({ at: NOW - ago * MIN, name, env, operation, message, duration, trace }))
      .filter((f) => f.at > NOW - n * step && (environment === 'all' || f.env === environment) && (service === 'all' || f.name === service) && !(partial && f.at > TRACE_CUT))
      .slice(0, 6),
  };
}

export const SERVICE_NAMES = [...new Set(SERVICES.map((s) => s.name))].sort();

export const SIGNALS = { traces: 'Traces', logs: 'Logs', metrics: 'Metrics' };
/** The sample Service page reproduces support-desk v2.3.0; every other Service Card opens a reference page. */
export const serviceHref = (row) => (row.name === 'support-desk' && row.version === 'v2.3.0' ? '#/service' : href('cards/service', { name: row.name, version: row.version, environment: row.env }));
export const signalHref = (signal, params) => href(`observe/${signal}`, params);

const CARRIED = { range: 'range', environment: 'deployment_environment', service: 'service_name', status: 'status_code', trace: 'trace' };
/** The reference page for a destination this preview does not reproduce: `observe/<signal>`, `observe/setup` or `cards/service`. */
export function reference(route, params) {
  const carried = Object.entries(CARRIED).filter(([k]) => params[k]).map(([k, field]) => `${field} = ${params[k]}`).join(', ');
  const back = ['#/observe', 'Back to Overview'];
  const overviewBack = [href('observe', { range: params.range, environment: params.environment, service: params.service }), 'Back to Overview'];
  if (route === 'cards/service') {
    return { title: `${params.name ?? 'Service'} ${params.version ?? ''}`.trim(), where: `Service Card · ${params.environment ?? ''}`, back: overviewBack,
      note: `Not part of this preview. This opens the ${params.name} Service Card at ${params.version}: its declaration, bindings, Verify results and runtime links. The preview reproduces one Service page, support-desk v2.3.0.` };
  }
  if (route === 'observe/setup') {
    return { title: 'Send telemetry to Wyrd', where: 'Documentation', back,
      note: 'Not part of this preview. The OpenTelemetry guide shows how a service exports traces, logs and metrics to a workspace with its service.name and deployment.environment.' };
  }
  const label = SIGNALS[route.slice('observe/'.length)] ?? 'Observe';
  return { title: label, where: 'Observe', back: overviewBack,
    note: `Not part of this preview. Observe ${label} is built in the product; the Overview opens it ${carried ? `with ${carried}` : 'with the same range'}.` };
}
