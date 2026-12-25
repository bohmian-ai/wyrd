/**
 * What the Experiment pages derive from recorded Runs: names, orders, values
 * as text, parameter differences and hardware series. A value nobody recorded
 * stays absent; it is never shown or drawn as zero.
 */
import type {
  CardRef,
  HardwareRecording,
  HardwareSample,
  MetricPoint,
  ParameterValue,
  RunQuery,
  RunSummary,
} from '@spa/generated/contracts';
import { fmtShortId } from './format';
import { MAX_COMPARED, type RunsSearch } from './investigation';

/* ── Runs ──────────────────────────────────────────────────────────────── */

export function runLabel(run: Pick<RunSummary, 'run_id' | 'run_name'>): string {
  return run.run_name ?? fmtShortId(run.run_id);
}

/** The order `sort` spells; the newest start first when absent. */
export function runOrder(sort: string | undefined): NonNullable<RunQuery['sort']> {
  const [direction, by, ...name] = (sort ?? 'desc:started_at').split(':');
  const towards = direction === 'asc' ? 'asc' : 'desc';
  return by === 'metric' ? { by: 'metric', name: name.join(':'), direction: towards } : { by: 'started_at', direction: towards };
}

/** The page of `experiment`'s Runs a link names. The selection and what is open do not change it. */
export function runListQuery(experiment: CardRef, { status, sort, after }: RunsSearch): RunQuery {
  return {
    experiment,
    ...(status && { statuses: [status] }),
    sort: runOrder(sort),
    ...(after && { cursor: after }),
  };
}

/** Selects or removes `run`, keeping the others in the order they were chosen. */
export function toggleRun(selected: readonly string[], run: string): readonly string[] {
  if (selected.includes(run)) return selected.filter((each) => each !== run);
  return selected.length < MAX_COMPARED ? [...selected, run] : selected;
}

/** How long a Run took, or has taken by `now` → "3m 35s". */
export function runDuration({ started_at, ended_at }: Pick<RunSummary, 'started_at' | 'ended_at'>, now = Date.now()): string {
  return fmtElapsed((ended_at ? Date.parse(ended_at) : now) - Date.parse(started_at));
}

/** Milliseconds since a Run started → "850ms", "12.5s", "3m 35s", "2h 5m". */
export function fmtElapsed(ms: number): string {
  if (ms < 0) return `-${fmtElapsed(-ms)}`;
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${Number((ms / 1000).toFixed(1))}s`;
  const seconds = Math.round(ms / 1000);
  const [hours, minutes, rest] = [Math.floor(seconds / 3600), Math.floor((seconds % 3600) / 60), seconds % 60];
  if (hours > 0) return minutes ? `${hours}h ${minutes}m` : `${hours}h`;
  return rest ? `${minutes}m ${rest}s` : `${minutes}m`;
}

/* ── Metrics ───────────────────────────────────────────────────────────── */

const SIGNIFICANT = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 6 });

/** A recorded measurement → "0.946", "1.2e-7"; a measured zero reads "0". */
export function fmtMetric(value: number): string {
  const size = Math.abs(value);
  return size !== 0 && (size < 1e-4 || size >= 1e12) ? String(Number(value.toPrecision(6))) : SIGNIFICANT.format(value);
}

/** The change from a reference measurement → "+0.02", "−0.02", "0". */
export function fmtDelta(value: number, reference: number): string {
  // Subtraction leaves binary noise past the digits either value was recorded with.
  const change = Number((value - reference).toPrecision(12));
  if (change === 0) return '0';
  return `${change > 0 ? '+' : '−'}${fmtMetric(Math.abs(change))}`;
}

export function latestMetric(run: Pick<RunSummary, 'metrics'>, name: string): MetricPoint | undefined {
  return run.metrics.find((point) => point.name === name);
}

/** Every metric `runs` recorded, those most of them share first, then by name. */
export function metricNames(runs: readonly Pick<RunSummary, 'metrics'>[]): string[] {
  const shared = new Map<string, number>();
  for (const { name } of runs.flatMap(({ metrics }) => metrics)) shared.set(name, (shared.get(name) ?? 0) + 1);
  return [...shared].sort(([a, x], [b, y]) => y - x || (a < b ? -1 : 1)).map(([name]) => name);
}

/** The greatest step any metric of a Run reached. Steps are 64-bit integers. */
export function lastStep(run: Pick<RunSummary, 'metrics'>): number | bigint | undefined {
  return run.metrics.map(({ step }) => step as number | bigint).reduce<number | bigint | undefined>((top, step) => (top === undefined || step > top ? step : top), undefined);
}

/** A curve's points against steps, or against milliseconds since `startedAt`. */
export function curvePoints(points: readonly MetricPoint[], axis: 'step' | 'elapsed', startedAt: string) {
  if (axis === 'step') return points.map(({ step, value }) => ({ x: Number(step), y: value }));
  const start = Date.parse(startedAt);
  return points.map(({ timestamp, value }) => ({ x: Date.parse(timestamp) - start, y: value })).sort((a, b) => a.x - b.x);
}

/* ── Parameters ────────────────────────────────────────────────────────── */

/** A recorded parameter's type label, or `'not recorded'` when absent. */
export function parameterType(value: ParameterValue | undefined): string {
  return value?.type ?? 'not recorded';
}

/**
 * JSON text with sorted keys and every digit of a 64-bit integer, so equal
 * recorded values are equal text. `line` starts each member on its own line;
 * pass a newline to indent, or leave it out for one compact line.
 */
export function exactJson(value: unknown, line = ''): string {
  if (typeof value === 'bigint') return String(value);
  if (typeof value !== 'object' || value === null) return JSON.stringify(value);
  const inner = line && `${line}  `;
  const [open, close] = Array.isArray(value) ? '[]' : '{}';
  const members = Array.isArray(value)
    ? value.map((each) => exactJson(each, inner))
    : Object.entries(value)
        .sort(([a], [b]) => (a < b ? -1 : 1))
        .map(([key, member]) => `${JSON.stringify(key)}:${line && ' '}${exactJson(member, inner)}`);
  return members.length ? `${open}${inner}${members.join(`,${inner}`)}${line}${close}` : `${open}${close}`;
}

/**
 * A recorded parameter's value as text; JSON values are compact JSON,
 * boolean `false` and numeric `0` render verbatim, and absent values say so.
 */
export function parameterText(value: ParameterValue | undefined): string {
  if (value === undefined) return 'not recorded';
  return value.type === 'json' ? exactJson(value.value) : String(value.value);
}

/** One parameter across compared Runs; a value is `undefined` where its Run did not record it. */
export interface ParameterRow {
  readonly name: string;
  readonly values: readonly (ParameterValue | undefined)[];
  /** Whether the Runs recorded different types or values, or only some recorded it. */
  readonly differs: boolean;
}

/** Every parameter any of `runs` recorded, by name. */
export function parameterRows(runs: readonly Pick<RunSummary, 'parameters'>[]): ParameterRow[] {
  const names = [...new Set(runs.flatMap(({ parameters }) => Object.keys(parameters)))].sort();
  return names.map((name) => {
    const values = runs.map(({ parameters }) => (Object.hasOwn(parameters, name) ? parameters[name] : undefined));
    return { name, values, differs: new Set(values.map((value) => `${parameterType(value)}:${parameterText(value)}`)).size > 1 };
  });
}

/* ── Hardware ──────────────────────────────────────────────────────────── */

export type HardwareUnit = 'percent' | 'bytes' | 'bytes_per_interval' | null;

/** The producer's measurement families. One per core or interface is its family's name and a qualifier. */
const FAMILIES: Readonly<Record<string, readonly [group: string, unit: HardwareUnit]>> = {
  'cpu.cpu_percent_utilization': ['CPU utilization', 'percent'],
  'cpu.cpu_percent_per_core': ['CPU cores', 'percent'],
  'memory.used_percent_memory': ['Memory', 'percent'],
  'memory.free_memory': ['Memory size', 'bytes'],
  'memory.total_memory': ['Memory size', 'bytes'],
  'memory.used_memory': ['Memory size', 'bytes'],
  'memory.available_memory': ['Memory size', 'bytes'],
  'process.resident_memory': ['Memory size', 'bytes'],
  'network.bytes_recv': ['Network', 'bytes_per_interval'],
  'network.bytes_sent': ['Network', 'bytes_per_interval'],
  'process.disk_read_bytes': ['Disk I/O', 'bytes_per_interval'],
  'process.disk_written_bytes': ['Disk I/O', 'bytes_per_interval'],
};
const OTHER = 'Other measurements';
const GROUPS = ['CPU utilization', 'CPU cores', 'Memory', 'Memory size', 'Network', 'Disk I/O', OTHER];
export const CORES = 'CPU cores';

const inFamily = (name: string, family: string) => name === family || name.startsWith(`${family}.`);
const IN_NUMBER_ORDER = new Intl.Collator('en', { numeric: true });

export interface HardwareSeries {
  readonly name: string;
  /** Milliseconds since the Run started; `null` where the producer reported the sample unavailable. */
  readonly points: readonly { readonly x: number; readonly y: number | null }[];
}

export interface HardwareGroup {
  readonly title: string;
  readonly unit: HardwareUnit;
  readonly series: readonly HardwareSeries[];
}

/** Samples as one chart per resource. Each reported limitation is a gap at its instant in every series it names. */
export function hardwareGroups(
  samples: readonly HardwareSample[],
  recording: HardwareRecording,
  startedAt: string,
): HardwareGroup[] {
  const start = Date.parse(startedAt);
  const series = new Map<string, { x: number; y: number | null }[]>();
  for (const { name, value, observed_at } of samples) {
    const points = series.get(name) ?? [];
    points.push({ x: Date.parse(observed_at) - start, y: value });
    series.set(name, points);
  }
  for (const { measurement, observed_at } of recording.limitations ?? []) {
    const x = Date.parse(observed_at) - start;
    for (const [name, points] of series) {
      if (inFamily(name, measurement) && !points.some((point) => point.x === x)) points.push({ x, y: null });
    }
  }
  const groups = new Map<string, { title: string; unit: HardwareUnit; series: HardwareSeries[] }>();
  for (const [name, points] of series) {
    const family = Object.keys(FAMILIES).find((each) => inFamily(name, each));
    const [title, unit] = family ? FAMILIES[family] : ([OTHER, null] as const);
    const group = groups.get(title) ?? { title, unit, series: [] };
    group.series.push({ name, points: points.sort((a, b) => a.x - b.x) });
    groups.set(title, group);
  }
  for (const group of groups.values()) group.series.sort((a, b) => IN_NUMBER_ORDER.compare(a.name, b.name));
  return [...groups.values()].sort((a, b) => GROUPS.indexOf(a.title) - GROUPS.indexOf(b.title));
}

/** Format an exact Card reference as `name@version`. */
export function cardLabel(ref: Pick<CardRef, 'name' | 'version'>): string {
  return `${ref.name}@${ref.version}`;
}
