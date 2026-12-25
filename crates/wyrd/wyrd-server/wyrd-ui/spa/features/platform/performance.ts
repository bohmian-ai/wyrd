/**
 * What Performance reads and how a served panel becomes a plot. The server owns
 * every query, sum, quantile and in-range total; this picks the panels, places
 * served points on the time axis and takes the latest one.
 */
import { infiniteQueryOptions, keepPreviousData, queryOptions } from '@tanstack/react-query';
import type { PlotSeries, TimePlot } from '@spa/components/Charts';
import type {
  MetricPanel,
  MetricSeries,
  MetricsQueryResponse,
  PanelOutcome,
  PanelRead,
  PanelSeries,
  Subsystem,
} from '@spa/generated/contracts';
import { getServerTrace, getTelemetryStatus, postMetricsQuery, postServerTraceSearch } from '@spa/lib/http';
import { platformKeys } from '@spa/lib/platform';
import { SERIES_COLORS } from '@spa/lib/plot';
import { isWithdrawn } from '@spa/lib/problems';
import { CACHE_TIERS } from '@spa/lib/query';
import { RANGES, type Range, type Section } from './performance-search';

/** A visible page rereads its metrics this often. */
export const REFRESH_MS = 15_000;
/** Slowest traces listed under a subsystem. */
const SLOWEST = 5;

/** Panels read over every replica, whatever the selection: they name the fleet. */
const FLEET: Readonly<Record<Section, readonly MetricPanel[]>> = {
  overview: [
    'fleet_replicas',
    'managed_memory',
    'managed_memory_capacity',
    'verification_work',
    'bifrost_requests_by_replica',
    'gateway_requests_by_replica',
  ],
  memory: ['fleet_replicas'],
  verification: ['fleet_replicas'],
  bifrost: ['fleet_replicas'],
  gateway: ['fleet_replicas'],
};

/** Panels that follow the selected replica. */
const SCOPED: Readonly<Record<Section, readonly MetricPanel[]>> = {
  overview: ['managed_memory', 'verification_work', 'bifrost_requests', 'gateway_requests'],
  memory: ['managed_memory', 'memory_pressure', 'process_memory', 'process_cpu', 'memory_pools', 'memory_pool_peaks'],
  verification: ['verification_work', 'verification_duration', 'verification_attempts', 'verification_failures'],
  bifrost: ['bifrost_requests', 'bifrost_duration', 'bifrost_publication', 'bifrost_maintenance', 'bifrost_refusals'],
  gateway: ['gateway_requests', 'gateway_duration', 'gateway_failures'],
};

/** The one batch a section shows, each panel and replica at most once. */
export function panelReads(section: Section, replica: string | undefined): PanelRead[] {
  const fleet = FLEET[section];
  const scoped = SCOPED[section].filter((panel) => replica !== undefined || !fleet.includes(panel));
  return [...fleet.map((panel) => ({ panel })), ...scoped.map((panel) => (replica === undefined ? { panel } : { panel, replica }))];
}

/** The subsystem a section's slowest traces come from; `null` is every subsystem, and Overview lists none. */
export const TRACE_SUBSYSTEM: Readonly<Record<Section, Subsystem | null | undefined>> = {
  overview: undefined,
  memory: null,
  verification: 'verification',
  bifrost: 'bifrost',
  gateway: 'gateway',
};

const rangeOf = (range: Range) => RANGES.find(({ value }) => value === range) ?? RANGES[1];

/** The range's window ending now. */
function windowOf(range: Range) {
  const to = Date.now();
  return { from: new Date(to - rangeOf(range).seconds * 1000).toISOString(), to: new Date(to).toISOString() };
}

/** Read once for each section and range. While the next one loads, the previous answer keeps the page's controls in place. */
export const telemetryStatusOptions = (section: Section, range: Range) =>
  queryOptions({
    queryKey: [...platformKeys.telemetry, 'status', section, range],
    queryFn: ({ signal }) => getTelemetryStatus(signal),
    placeholderData: keepPreviousData,
    ...CACHE_TIERS.analytical,
  });

/**
 * Every panel of one section, range and replica in one request. Opening or
 * returning to a view reads it again; a visible page then repeats it, never
 * two at once, and a refusal ends the repeats.
 */
export const metricsOptions = (section: Section, range: Range, replica: string | undefined) =>
  queryOptions({
    queryKey: [...platformKeys.telemetry, 'metrics', section, range, replica ?? null],
    queryFn: ({ signal }) =>
      postMetricsQuery({ panels: panelReads(section, replica), ...windowOf(range), step_seconds: rangeOf(range).step }, signal),
    staleTime: 0,
    gcTime: CACHE_TIERS.analytical.gcTime,
    refetchInterval: ({ state }) => (isWithdrawn(state.error) ? false : REFRESH_MS),
    refetchOnWindowFocus: ({ state }) => !isWithdrawn(state.error),
  });

/** The slowest traces of one section and range, over every replica. */
export const slowestTracesOptions = (section: Section, range: Range) => {
  const subsystem = TRACE_SUBSYSTEM[section];
  return queryOptions({
    queryKey: [...platformKeys.telemetry, 'slowest', section, range],
    queryFn: ({ signal }) =>
      postServerTraceSearch({ ...windowOf(range), order: 'slowest', limit: SLOWEST, ...(subsystem && { subsystem }) }, signal),
    ...CACHE_TIERS.analytical,
  });
};

/** One operational trace, a server page of spans at a time. */
export const serverTraceOptions = (traceId: string) =>
  infiniteQueryOptions({
    queryKey: [...platformKeys.telemetry, 'trace', traceId],
    queryFn: ({ pageParam, signal }) => getServerTrace(traceId, pageParam, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.analytical,
  });

/** How one panel read ended, over one replica or every one; absent while it has not been read. */
export function panelOutcome(
  answer: MetricsQueryResponse | undefined,
  panel: MetricPanel,
  replica: string | undefined,
): PanelOutcome | undefined {
  return answer?.panels.find((each) => each.panel === panel && (each.replica ?? undefined) === replica)?.outcome;
}

/** A panel read's series, when it has them. */
export function panelSeries(outcome: PanelOutcome | undefined): PanelSeries | undefined {
  return outcome && 'series' in outcome ? outcome.series : undefined;
}

/** The newest served value of a series, or `null` when it has none. */
export const latestValue = (series: MetricSeries | undefined): number | null => series?.points.at(-1)?.v ?? null;

/** One line of a chart. */
export interface Line {
  readonly label: string;
  readonly series: MetricSeries;
  /** Position in the palette, or the muted color of a line that belongs to no replica. */
  readonly color: number | 'muted';
}

/** Lines on the batch's window. A step without a sample is a gap, never zero. */
export function linePlot(answer: MetricsQueryResponse, lines: readonly Line[], scale = 1): TimePlot {
  const [from, to] = [Date.parse(answer.from) / 1000, Date.parse(answer.to) / 1000];
  return {
    from: answer.from,
    // A plot ends before `to`, and the newest sample is at `to` itself.
    to: new Date(to * 1000 + 1).toISOString(),
    intervalMs: null,
    mark: 'line',
    series: lines.map(({ label, series, color }): PlotSeries => {
      const at = new Map(series.points.map(({ t, v }) => [t, v]));
      const points: { at: string; value: number | null }[] = [];
      for (let t = from; t <= to; t += answer.step_seconds) {
        const value = at.get(t);
        points.push({ at: new Date(t * 1000).toISOString(), value: value === undefined ? null : value / scale });
      }
      // Lines are solid until the palette repeats; then the dash tells them apart.
      return { id: label, label, quantity: { kind: 'metric', unit: null }, points, dash: color === 'muted' ? 0 : Math.floor(color / SERIES_COLORS.length) };
    }),
  };
}
