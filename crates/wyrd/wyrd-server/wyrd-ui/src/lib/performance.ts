/**
 * Platform Performance: the sections, ranges and registered panels the page
 * reads, the wire shapes of `/platform/telemetry/*`, and the presentation of
 * a panel's served series on the page's shared sample times. The server owns
 * every query, sum, quantile and in-range total; this only places served
 * points on the time axis and reads the latest one.
 */
import type { SpanRows } from 'wyrd-ai-ui/loaders';
import type { WyrdProblem } from '$lib/server/problem';

export const SECTIONS = [
  ['overview', 'Overview'],
  ['memory', 'Memory'],
  ['verification', 'Verification'],
  ['bifrost', 'Bifrost'],
  ['gateway', 'Gateway']
] as const;
export type Section = (typeof SECTIONS)[number][0];

/** The page's ranges and the resolution each asks for; the server raises a step to fit. */
export const RANGES = {
  '1h': { label: '1 hour', seconds: 3_600, step: 120 },
  '6h': { label: '6 hours', seconds: 21_600, step: 600 },
  '24h': { label: '24 hours', seconds: 86_400, step: 1_800 },
  '7d': { label: '7 days', seconds: 604_800, step: 14_400 }
} as const;
export type Range = keyof typeof RANGES;
export const DEFAULT_RANGE: Range = '6h';

/** The registered panels, as `MetricPanel` serializes them. */
export type Panel =
  | 'fleet_replicas'
  | 'managed_memory'
  | 'managed_memory_capacity'
  | 'memory_pressure'
  | 'memory_pools'
  | 'memory_pool_peaks'
  | 'process_memory'
  | 'process_cpu'
  | 'verification_work'
  | 'verification_duration'
  | 'verification_attempts'
  | 'verification_failures'
  | 'bifrost_requests'
  | 'bifrost_requests_by_replica'
  | 'bifrost_duration'
  | 'bifrost_publication'
  | 'bifrost_maintenance'
  | 'bifrost_refusals'
  | 'gateway_requests'
  | 'gateway_requests_by_replica'
  | 'gateway_duration'
  | 'gateway_failures';

/** `PanelRead`: one registered panel, over every replica or one. */
export type PanelWire = { panel: Panel; replica?: string };

/** `MetricsQueryResponse`: the served window and each panel read's series or problem, in request order. */
export type MetricsBatch = {
  from: string;
  to: string;
  step_seconds: number;
  panels: (PanelWire & { outcome: { series: Omit<MetricsResponse, 'panel' | 'from' | 'to' | 'step_seconds'> } | { problem: WyrdProblem } })[];
};

/** One panel's served series on the batch's window, as the page draws it. */
export type MetricsResponse = {
  panel: Panel;
  unit: 'bytes' | 'seconds' | 'per_second' | 'count' | 'cores' | 'up';
  from: string;
  to: string;
  step_seconds: number;
  freshness: 'live' | 'stale' | 'no_data';
  latest_sample: string | null;
  series: { labels: Record<string, string>; points: { t: number; v: number }[] }[];
  truncated: boolean;
};

/** `TelemetryStatus`. */
export type TelemetryStatus = {
  metrics: 'unconfigured' | 'available' | 'unavailable';
  traces: { state: 'unconfigured' | 'available' | 'unavailable'; sample_ratio: number; retention_days: number; staged: number; dropped: number };
  scrape_interval_seconds: number;
};

/** `ServerTraceSummary`. */
export type TraceSummary = {
  trace_id: string;
  operation: string;
  subsystem: string;
  replica: string;
  start_time: string;
  duration_ns: number;
  outcome: 'ok' | 'error';
};

/** `ServerSpan`. */
export type ServerSpan = {
  trace_id: string;
  span_id: string;
  parent_span_id?: string | null;
  operation: string;
  subsystem: string;
  start_time: string;
  end_time: string;
  duration_ns: number;
  outcome: 'ok' | 'error';
  error_code?: string | null;
  http_method?: string | null;
  http_status_code?: number | null;
  replica: string;
  role: string;
  version: string;
};

/** `ServerTraceDetail`. */
export type ServerTraceDetail = {
  trace_id: string;
  spans: ServerSpan[];
  coverage: { missing_parents: number; paged: boolean };
  next_cursor?: string | null;
};

/** One read the page shows: its answer, or the safe problem in its place. */
export type Read<T> = { ok: true; data: T } | { ok: false; problem: WyrdProblem };

/** One panel read: `scoped` reads only the selected replica, otherwise every replica. */
export type PanelRead = { panel: Panel; scoped: boolean };

/**
 * The panel reads of `section`. Fleet availability names the replicas and the
 * freshness on every section; the Overview table reads every replica at once,
 * whatever the selection, and its charts read the selection.
 */
export function panelReads(section: Section, replica: string | null): PanelRead[] {
  const all = (panel: Panel): PanelRead => ({ panel, scoped: false });
  const chosen = (panel: Panel): PanelRead => ({ panel, scoped: replica !== null });
  const reads: Record<Section, PanelRead[]> = {
    overview: [
      all('fleet_replicas'),
      all('managed_memory'),
      all('managed_memory_capacity'),
      all('verification_work'),
      all('bifrost_requests_by_replica'),
      all('gateway_requests_by_replica'),
      chosen('managed_memory'),
      chosen('verification_work'),
      chosen('bifrost_requests'),
      chosen('gateway_requests')
    ],
    memory: [
      all('fleet_replicas'),
      all('managed_memory_capacity'),
      chosen('managed_memory'),
      chosen('memory_pressure'),
      chosen('memory_pools'),
      chosen('memory_pool_peaks'),
      chosen('process_memory'),
      chosen('process_cpu')
    ],
    verification: [all('fleet_replicas'), chosen('verification_work'), chosen('verification_duration'), chosen('verification_attempts'), chosen('verification_failures')],
    bifrost: [all('fleet_replicas'), chosen('bifrost_requests'), chosen('bifrost_duration'), chosen('bifrost_publication'), chosen('bifrost_maintenance'), chosen('bifrost_refusals')],
    gateway: [all('fleet_replicas'), chosen('gateway_requests'), chosen('gateway_duration'), chosen('gateway_failures')]
  };
  const seen = new Set<string>();
  return reads[section].filter((read) => {
    const key = panelKey(read.panel, read.scoped);
    return !seen.has(key) && seen.add(key);
  });
}

/** The key of one panel read in page data. */
export const panelKey = (panel: Panel, scoped: boolean) => `${panel}${scoped ? ':replica' : ''}`;

/** The trace subsystem a section's slowest traces come from: every subsystem for Memory, none on Overview. */
export const TRACE_SUBSYSTEM: Record<Section, string | null | undefined> = {
  overview: undefined,
  memory: null,
  verification: 'verification',
  bifrost: 'bifrost',
  gateway: 'gateway'
};

/** The sample times of `response`, in milliseconds: every step from its start to its end. */
export function sampleTimes(response: MetricsResponse): number[] {
  const from = Date.parse(response.from) / 1000;
  const to = Date.parse(response.to) / 1000;
  const times: number[] = [];
  for (let t = from; t <= to; t += response.step_seconds) times.push(t * 1000);
  return times;
}

/** One served series on `times`: a served point where there is one, `null` (no sample) elsewhere. */
export function onTimes(series: MetricsResponse['series'][number], times: readonly number[]): (number | null)[] {
  const at = new Map(series.points.map((point) => [point.t * 1000, point.v]));
  return times.map((time) => at.get(time) ?? null);
}

/** The newest served value of `series`, or `null` when it has none. */
export const latestValue = (series: MetricsResponse['series'][number] | undefined) => series?.points.at(-1)?.v ?? null;

const int = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
const one = new Intl.NumberFormat('en-US', { maximumFractionDigits: 1 });
const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const pad = (n: number) => String(n).padStart(2, '0');

/** Display formatting for the page's figures and axes; times are UTC. */
export const fmt = {
  int: (n: number) => int.format(n),
  /** Binary gibibytes: 1 GiB = 1,073,741,824 bytes. */
  gib: (n: number) => `${one.format(n / 2 ** 30)} GiB`,
  /** A GiB axis or table figure without its unit: whole from 10 GiB up. */
  gibValue: (n: number) => (n / 2 ** 30).toFixed(n >= 10 * 2 ** 30 ? 0 : 1),
  /** Compact counts: 1,400 → 1.4k, 2,300,000 → 2.3M. */
  compact(n: number): string {
    const abs = Math.abs(n);
    if (abs >= 1e9) return `${one.format(n / 1e9)}B`;
    if (abs >= 1e6) return `${one.format(n / 1e6)}M`;
    if (abs >= 1e4) return `${one.format(n / 1e3)}k`;
    return abs < 10 && n % 1 ? one.format(n) : int.format(n);
  },
  rate: (n: number) => fmt.compact(Math.round(n * 10) / 10),
  /** Seconds below one as milliseconds, else seconds to one place. */
  seconds: (s: number) => (s < 1 ? `${int.format(s * 1000)} ms` : `${one.format(s)} s`),
  cores: (n: number) => one.format(n),
  clock: (ms: number) => {
    const d = new Date(ms);
    return `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
  },
  day: (ms: number) => {
    const d = new Date(ms);
    return `${d.getUTCDate()} ${months[d.getUTCMonth()]}`;
  }
};

const SPAN_COLUMNS = ['span_id', 'parent_span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code'] as const;
/** OTLP's error status code, which the waterfall marks. */
const STATUS_ERROR = 2;

/** A platform trace page as the shared waterfall's span rows: the operation is the span name and the replica its service. */
export function spanRows(detail: ServerTraceDetail): SpanRows {
  return {
    columns: SPAN_COLUMNS.map((name) => ({ name, data_type: 'Utf8', nullable: true })),
    rows: detail.spans.map((span) => [
      span.span_id,
      span.parent_span_id ?? null,
      span.operation,
      span.replica,
      span.start_time,
      span.duration_ns,
      span.outcome === 'error' ? STATUS_ERROR : 0
    ])
  };
}
