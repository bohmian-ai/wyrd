// Sample platform telemetry. Every value comes from one per-replica timeseries per metric: charts plot those
// series, all-replica counters are their sum, and every "latest" and "in range" figure is read from the same series
// (the last non-null sample, or the sum over the range). Labels are bounded (replica, mode, outcome, pool, op,
// adapter, reason); no metric carries a workspace or tenant id. Percentiles stay per replica, because percentiles
// from different replicas cannot be averaged into a fleet percentile.
import { seeded } from './format.js';

export const NOW = Date.UTC(2026, 10, 24, 12, 4);
const MIN = 60_000;
export const REPLICAS = ['wyrd-0', 'wyrd-1', 'wyrd-2'];
export const RANGES = {
  '1h': { label: '1 hour', points: 30, step: 2 * MIN },
  '6h': { label: '6 hours', points: 36, step: 10 * MIN },
  '24h': { label: '24 hours', points: 48, step: 30 * MIN },
  '7d': { label: '7 days', points: 42, step: 240 * MIN },
};
export const SECTIONS = [
  ['overview', 'Overview'], ['memory', 'Memory'], ['verification', 'Verification'], ['bifrost', 'Bifrost'], ['gateway', 'Gateway'],
];
/** Minutes since the last sample when the backend is stale. */
export const STALE_MINUTES = 38;
/** `wyrd_process_resource_plan{resource="managed_memory_bytes"}`, the same on each replica. */
export const MEMORY_PLAN = 12 * 2 ** 30;
/** `wyrd_gateway_requests_total` outcomes, from wyrd-gateway's `outcome_name`. */
export const GATEWAY_OUTCOMES = ['succeeded', 'failed', 'cancelled', 'timed_out'];

const GiB = 2 ** 30;

/** One sample series: a level with daily swing and noise, the same on every load. */
function wave(seed, n, step, level, swing, noise) {
  const r = seeded(seed);
  return Array.from({ length: n }, (_, i) => {
    const h = ((NOW - (n - 1 - i) * step) / 3_600_000) % 24;
    return Math.max(0, level * (1 + swing * Math.sin(((h - 8) / 24) * 2 * Math.PI) + noise * (r() - 0.5)));
  });
}

/** The last non-null sample of a series. */
export const last = (values) => [...values].reverse().find((v) => v !== null && v !== undefined) ?? null;
/** Elementwise sum of series; a gap in any is a gap in the sum. */
export const sumSeries = (list) => list[0].map((_, i) => (list.some((s) => s[i] === null) ? null : list.reduce((a, s) => a + s[i], 0)));
/** Sum over the range, skipping gaps. */
export const total = (values) => values.reduce((a, v) => a + (v ?? 0), 0);

/**
 * Every metric for one range, per replica: `{ [replica]: number[] }`, with trailing nulls when stale. Gauges that
 * count things (runs, tasks) are whole numbers; `inc` series are per-bucket counter increments, also whole.
 */
export function source(range, stale) {
  const { points: n, step } = RANGES[range];
  const x = Array.from({ length: n }, (_, i) => NOW - (n - 1 - i) * step);
  const cut = stale ? Math.ceil((STALE_MINUTES * MIN) / step) : 0;
  const trim = (vs) => vs.map((v, i) => (i >= n - cut ? null : v));
  const per = (seed, level, swing, noise, whole = false) =>
    Object.fromEntries(REPLICAS.map((rep, i) => [rep, trim(wave(seed + i * 13, n, step, level * (1 + i * 0.08), swing, noise).map((v) => (whole ? Math.round(v) : v)))]));
  // Counter increments per bucket scale with the bucket length, from a per-minute level.
  const inc = (seed, perMinute) => per(seed, (perMinute * step) / MIN, 0.4, 1.2, true);
  return {
    x,
    memory: per(1, 7.4 * GiB, 0.12, 0.08),
    pools: {
      'Active memtable': ['bifrost_scribe_active_memtable_bytes', per(21, 2.1 * GiB, 0.15, 0.2)],
      'Immutable memtable': ['bifrost_scribe_immutable_memtable_bytes', per(22, 1.3 * GiB, 0.2, 0.4)],
      'Staging, live': ['bifrost_scribe_staging_live_bytes', per(23, 0.9 * GiB, 0.2, 0.3)],
      'Bifrost resources': ['bifrost_resource_current_bytes', per(24, 2.6 * GiB, 0.15, 0.3)],
    },
    waited: per(2, 1.1, 0.5, 0.9),
    refusedAcq: per(3, 0.07, 0.4, 1.4),
    // A shared-store gauge every replica reports alike; shown once, never summed.
    queued: trim(wave(4, n, step, 22, 0.6, 0.6).map(Math.round)),
    active: per(5, 6, 0.5, 0.5, true),
    attempts: per(7, 1.4, 0.5, 0.3),
    runP50: per(60, 0.42, 0.15, 0.3),
    runP95: per(61, 2.8, 0.2, 0.4),
    runFailures: Object.fromEntries([['timeout', 0.4], ['error', 0.15], ['lease_lost', 0.04], ['cancelled', 0.12]].map(([o, m], i) => [o, inc(70 + i, m)])),
    writes: per(8, 47, 0.4, 0.3),
    queries: per(9, 12, 0.5, 0.4),
    gateP50: per(100, 0.018, 0.15, 0.3),
    gateP95: per(101, 0.21, 0.2, 0.4),
    pubP50: per(110, 1.4, 0.15, 0.3),
    pubP95: per(111, 4.6, 0.2, 0.4),
    maintenance: per(12, 1.6, 0.3, 0.9, true),
    rejections: { capacity: ['bifrost_gate_rejections_total', inc(80, 0.18)], deadline: ['bifrost_gate_rejections_total', inc(81, 0.04)], 'Maintenance task failures': ['bifrost_forge_task_failures_total', inc(82, 0.015)] },
    gateway: Object.fromEntries([['succeeded', 3.0], ['failed', 0.04], ['cancelled', 0.03], ['timed_out', 0.02]].map(([o, level], i) => [o, per(13 + i, level, 0.6, o === 'succeeded' ? 0.3 : 1.2)])),
    gwP50: per(160, 1.1, 0.15, 0.3),
    gwP95: per(161, 6.4, 0.2, 0.4),
    gwFailures: {
      OpenAI: ['wyrd_gateway_provider_failures_total', inc(90, 0.12)],
      Anthropic: ['wyrd_gateway_provider_failures_total', inc(91, 0.05)],
      'Google Gemini': ['wyrd_gateway_provider_failures_total', inc(92, 0.03)],
      'Credential resolution': ['wyrd_gateway_secret_resolution_failures_total', inc(93, 0.08)],
    },
  };
}

/**
 * The page's view of `source` for a replica choice: series to chart, tables at the latest sample and totals in
 * range. With `replica === 'all'`, gauges and percentiles are one line per replica and counters are summed.
 */
export function telemetry(range, replica, stale) {
  const s = source(range, stale);
  const reps = replica === 'all' ? REPLICAS : [replica];
  const lines = (map, suffix = '') => reps.map((rep) => ({ label: `${rep}${suffix}`, values: map[rep] }));
  const sum = (map) => sumSeries(reps.map((rep) => map[rep]));
  const pct = (p50, p95) => (replica === 'all' ? lines(p95, ' p95') : [{ label: 'p50', values: p50[replica] }, { label: 'p95', values: p95[replica] }]);
  const inRange = (map) => reps.reduce((a, rep) => a + total(map[rep]), 0);
  const gatewayTotal = (rep) => sumSeries(GATEWAY_OUTCOMES.map((o) => s.gateway[o][rep]));
  return {
    x: s.x,
    memory: {
      inUse: lines(s.memory),
      plan: MEMORY_PLAN,
      pools: Object.entries(s.pools).map(([pool, [metric, map]]) => ({ pool, metric, now: last(sum(map)), peak: Math.max(...sum(map).filter((v) => v !== null)) })),
      waits: [{ label: 'Acquisitions waited', values: sum(s.waited) }, { label: 'Acquisitions refused', values: sum(s.refusedAcq) }],
    },
    verification: {
      work: [{ label: 'Queued', values: s.queued }, ...lines(s.active, ' active')],
      latency: pct(s.runP50, s.runP95),
      attempts: { label: 'Attempts', values: sum(s.attempts) },
      failures: Object.entries(s.runFailures).map(([outcome, map]) => ({ outcome, count: inRange(map) })),
    },
    bifrost: {
      requests: [{ label: 'Writes', values: sum(s.writes) }, { label: 'Queries', values: sum(s.queries) }],
      latency: pct(s.gateP50, s.gateP95),
      publication: pct(s.pubP50, s.pubP95),
      maintenance: [{ label: 'Active maintenance tasks', values: sum(s.maintenance) }],
      rejections: Object.entries(s.rejections).map(([reason, [metric, map]]) => ({ reason, metric, count: inRange(map) })),
    },
    gateway: {
      requests: GATEWAY_OUTCOMES.map((o) => ({ label: o, values: sum(s.gateway[o]) })),
      latency: pct(s.gwP50, s.gwP95),
      failures: Object.entries(s.gwFailures).map(([adapter, [metric, map]]) => ({ adapter, metric, count: inRange(map) })),
    },
    // Every replica at its own latest sample, whatever the selection.
    replicas: REPLICAS.map((rep) => ({
      replica: rep,
      memory: last(s.memory[rep]),
      active: last(s.active[rep]),
      bifrost: last(s.writes[rep]) + last(s.queries[rep]),
      gateway: last(gatewayTotal(rep)),
    })),
  };
}

/** Recent slow traces per section; platform spans only, never a workspace's records or payloads. */
export const TRACES = {
  memory: [['a91f03c2e7d84b10', 'scribe.flush', 'wyrd-1', 4.8], ['5c7e19b0aa3f4d22', 'resources.acquire', 'wyrd-2', 2.2]],
  verification: [['0e4d8a51c39b7f60', 'verification.run', 'wyrd-0', 41.2], ['7b22f0e1d4a96c35', 'verification.run', 'wyrd-2', 33.9], ['c3a1e57d09f24b88', 'verification.settle', 'wyrd-1', 6.1]],
  bifrost: [['f08c3b6e21d74a95', 'gate.query', 'wyrd-2', 3.4], ['1d9e4c72b0a85f13', 'forge.compact', 'wyrd-0', 118.0]],
  gateway: [['9a4b7e20c51d38f6', 'gateway.call', 'wyrd-1', 21.7], ['e61c08d3f97b2a40', 'gateway.call', 'wyrd-0', 18.3]],
};
