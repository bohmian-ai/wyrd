/**
 * The Experiment workspace's host state and data shaping: the URL state every
 * tab, selection and page round-trips through, the browser's batch reader for
 * the workspace resource route, the guard that keeps a superseded response
 * from replacing the current selection, the Run identities loaded so far, and
 * the pure transforms from recorded rows to what the views draw. Recorded
 * values are never invented: a missing sample stays missing.
 */
import type { CardRef, CardTypes } from 'wyrd-ai';
import { wyrdProblem, type ExperimentRead, type Problem } from 'wyrd-ai-ui/loaders';

/** A single Run page's tabs, in display order; `overview` is the default. */
export const EXPERIMENT_TABS = ['overview', 'metrics', 'parameters', 'artifacts', 'plots', 'hardware', 'lineage'] as const;
/** One Run page tab. */
export type ExperimentTab = (typeof EXPERIMENT_TABS)[number];
/** The Run statuses a listing may filter by. */
export const RUN_STATUSES: readonly CardTypes.RunStatus[] = ['running', 'finished', 'failed', 'killed'];
/** The fewest and most Runs one comparison shows. */
export const MIN_COMPARED = 2;
export const MAX_COMPARED = 3;

/**
 * Everything a link or reload must reproduce. The page is the Experiment's
 * Run table, one Run (`run`, on `tab`), or a comparison of the `cmp` Runs;
 * `run` and `cmp` never coexist. `metric`, `x` and `mv` are the Metrics view;
 * `path` and `p` the selected file and its preview page; `q` the file path
 * search; `status`, `sort` and `cursor` the Run table; `fcursor` the file
 * listing.
 */
export interface ExperimentUrlState {
  readonly tab: ExperimentTab;
  readonly run?: string;
  readonly cmp: readonly string[];
  readonly metric?: string;
  readonly x: 'step' | 'time';
  readonly mv: 'chart' | 'table';
  readonly path?: string;
  readonly p?: number;
  readonly q?: string;
  readonly status?: CardTypes.RunStatus;
  /** A Run order as `parseSort` reads it. */
  readonly sort?: string;
  readonly cursor?: string;
  readonly fcursor?: string;
}

/** Every URL parameter the workspace owns; any other parameter (the Card reference) is left alone. */
const OWNED = ['tab', 'run', 'cmp', 'metric', 'x', 'mv', 'path', 'p', 'q', 'status', 'sort', 'cursor', 'fcursor'] as const;

/**
 * A Run order from its URL text: `<asc|desc>:started_at`, `<asc|desc>:ended_at`
 * or `<asc|desc>:metric:<name>`, where the metric name is everything after the
 * second colon. Anything else is no order, so the server's default applies.
 */
export function parseSort(text: string | undefined): CardTypes.RunSort | undefined {
  const match = /^(asc|desc):(started_at|ended_at|metric)(?::(.+))?$/s.exec(text ?? '');
  if (!match) return undefined;
  const [, direction, by, name] = match as unknown as [string, CardTypes.SortDirection, 'started_at' | 'ended_at' | 'metric', string | undefined];
  if (by === 'metric') return name ? { by, direction, name } : undefined;
  return name === undefined ? { by, direction } : undefined;
}

/** The URL text of a Run order; `parseSort` reads it back unchanged. */
export function writeSort(sort: CardTypes.RunSort): string {
  return sort.by === 'metric' ? `${sort.direction}:metric:${sort.name}` : `${sort.direction}:${sort.by}`;
}

/** Which page `state` names: the Run table, one Run, or a comparison. */
export function experimentPage(state: ExperimentUrlState): 'table' | 'run' | 'compare' {
  return state.run ? 'run' : state.cmp.length ? 'compare' : 'table';
}

/**
 * The state a URL names. Unknown or malformed values read as their defaults;
 * a named Run drops any comparison, and compared Runs drop repeats and keep
 * at most three. Every read built from the state is validated again by the
 * server.
 */
export function readExperimentState(params: URLSearchParams): ExperimentUrlState {
  const get = (name: string) => params.get(name) || undefined;
  const tab = get('tab');
  const run = get('run');
  const status = get('status');
  const page = Number(get('p'));
  return {
    tab: (EXPERIMENT_TABS as readonly string[]).includes(tab ?? '') ? (tab as ExperimentTab) : 'overview',
    run,
    cmp: run ? [] : [...new Set(params.getAll('cmp').filter(Boolean))].slice(0, MAX_COMPARED),
    metric: get('metric'),
    x: get('x') === 'time' ? 'time' : 'step',
    mv: get('mv') === 'table' ? 'table' : 'chart',
    path: get('path'),
    p: Number.isSafeInteger(page) && page > 1 ? page : undefined,
    q: get('q'),
    status: (RUN_STATUSES as readonly string[]).includes(status ?? '') ? (status as CardTypes.RunStatus) : undefined,
    sort: parseSort(get('sort')) ? get('sort') : undefined,
    cursor: get('cursor'),
    fcursor: get('fcursor')
  };
}

/**
 * The URL search (with its leading `?`) for `state`, keeping every parameter
 * of `base` the workspace does not own, such as the Card reference. Defaults
 * are omitted, so the default view has the shortest link.
 */
export function writeExperimentState(state: ExperimentUrlState, base: URLSearchParams = new URLSearchParams()): string {
  const params = new URLSearchParams(base);
  for (const name of OWNED) params.delete(name);
  if (state.tab !== 'overview') params.set('tab', state.tab);
  if (state.run) params.set('run', state.run);
  for (const id of state.cmp) params.append('cmp', id);
  if (state.metric) params.set('metric', state.metric);
  if (state.x !== 'step') params.set('x', state.x);
  if (state.mv !== 'chart') params.set('mv', state.mv);
  if (state.path) params.set('path', state.path);
  if (state.p && state.p > 1) params.set('p', String(state.p));
  if (state.q) params.set('q', state.q);
  if (state.status) params.set('status', state.status);
  if (state.sort) params.set('sort', state.sort);
  if (state.cursor) params.set('cursor', state.cursor);
  if (state.fcursor) params.set('fcursor', state.fcursor);
  const search = params.toString();
  return search ? `?${search}` : '';
}

/**
 * `state` with `patch` applied and every choice that depended on a changed
 * value reset: another Run starts at its first file page with no file
 * selected, a new path search at its first page, a new status or order at
 * the first Run page, and another file at its first preview page. Leaving a
 * Run for the table or a comparison also leaves its tab, metric, view and
 * file search, so the next Run opens on its overview.
 */
export function nextExperimentState(state: ExperimentUrlState, patch: Partial<ExperimentUrlState>): ExperimentUrlState {
  const next: { -readonly [K in keyof ExperimentUrlState]: ExperimentUrlState[K] } = { ...state, ...patch };
  const changed = (name: keyof ExperimentUrlState) => name in patch && patch[name] !== state[name];
  if (changed('run')) {
    if (!('path' in patch)) next.path = undefined;
    if (!('fcursor' in patch)) next.fcursor = undefined;
    if (!next.run) {
      next.tab = 'overview';
      for (const name of ['metric', 'q'] as const) if (!(name in patch)) next[name] = undefined;
      next.mv = 'chart';
    }
  }
  if (changed('q') && !('fcursor' in patch)) next.fcursor = undefined;
  if ((changed('status') || changed('sort')) && !('cursor' in patch)) next.cursor = undefined;
  if (next.path !== state.path && !('p' in patch)) next.p = undefined;
  return readExperimentState(new URLSearchParams(writeExperimentState(next)));
}

/** The Run listing `state` names within one exact Experiment version. */
export function runQuery(state: ExperimentUrlState, experiment: CardRef): CardTypes.RunQuery {
  const sort = parseSort(state.sort);
  return {
    experiment,
    ...(state.status ? { statuses: [state.status] } : {}),
    ...(sort ? { sort } : {}),
    ...(state.cursor ? { cursor: state.cursor } : {})
  };
}

/** The selected Run's file listing `state` names. */
export function filesQuery(state: ExperimentUrlState): CardTypes.RunFilesQuery {
  return { ...(state.q ? { search: state.q } : {}), ...(state.fcursor ? { cursor: state.fcursor } : {}) };
}

/** One workspace read's outcome: its data, or the stable problem that refused it. */
export type ExperimentReadResult = { readonly ok: true; readonly data: unknown } | { readonly ok: false; readonly problem: Problem };
/** Runs a batch of workspace reads; outcomes are positional with `reads`. */
export type ExperimentExecutor = (reads: readonly ExperimentRead[], signal?: AbortSignal) => Promise<ExperimentReadResult[]>;

/** Whether `body` is a stable problem a refusal carries. */
function isProblem(body: unknown): body is Problem {
  return typeof body === 'object' && body !== null && typeof (body as { code?: unknown }).code === 'string';
}

/**
 * The browser's reader for one tenant's workspace resource route: one POST
 * per batch, aborted with `signal`. A batch the route refuses whole (no
 * session, a malformed read) answers every read with that problem, so callers
 * handle one outcome shape. `onViewer` is told the principal an answered
 * batch was read as, before its outcomes are returned.
 */
export function experimentExecutor(tenantKey: string, onViewer?: (viewer: string) => void, fetcher: typeof fetch = (input, init) => fetch(input, init)): ExperimentExecutor {
  const url = `/t/${encodeURIComponent(tenantKey)}/cards/experiment`;
  return async (reads, signal) => {
    const response = await fetcher(url, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ reads }), signal });
    const body: unknown = await response.json().catch(() => null);
    if (response.ok && Array.isArray((body as { results?: unknown } | null)?.results)) {
      const { viewer, results } = body as { viewer?: unknown; results: ExperimentReadResult[] };
      if (typeof viewer === 'string' && viewer) onViewer?.(viewer);
      return results;
    }
    const problem = isProblem(body) ? body : wyrdProblem('upstream', `The workspace reads answered ${response.status}`);
    return reads.map(() => ({ ok: false, problem }));
  };
}

/** A guarded request's outcome: its value when it is still the latest, else nothing. */
export type Latest<T> = { readonly current: true; readonly value: T } | { readonly current: false };

/**
 * One selection's request slot. Each `run` aborts the request before it, and
 * only the latest request's answer is `current`, so a delayed response for an
 * earlier choice can never replace the one on screen. `cancel` abandons the
 * active request, as leaving the view does.
 */
export function latestRequest() {
  let active: AbortController | undefined;
  return {
    async run<T>(work: (signal: AbortSignal) => Promise<T>): Promise<Latest<T>> {
      active?.abort();
      const controller = new AbortController();
      active = controller;
      const current = () => active === controller && !controller.signal.aborted;
      try {
        const value = await work(controller.signal);
        return current() ? { current: true, value } : { current: false };
      } catch (error) {
        if (!current()) return { current: false };
        throw error;
      }
    },
    cancel() {
      active?.abort();
      active = undefined;
    }
  };
}

/** A Run as any workspace read returned it: a listing summary or the full record. */
export type KnownRun = CardTypes.RunSummary | CardTypes.RunRecord;

/** Whether `run` is a full record, carrying registered Cards and hardware state. */
function isRecord(run: KnownRun): run is CardTypes.RunRecord {
  return 'cards' in run && 'hardware' in run;
}

/**
 * The Runs the workspace has loaded, so switching tabs reuses a Run's identity
 * and recorded values instead of reading them again. A full record is read
 * only for pages that need it (a Run's overview, Hardware and Lineage, and a
 * comparison's linked Cards) and kept beside its summary;
 * a refresh remembers the newer copy, and a newer summary updates the record. `retain` keeps only the Runs on screen.
 */
export class RunCache {
  readonly #summaries = new Map<string, CardTypes.RunSummary>();
  readonly #records = new Map<string, CardTypes.RunRecord>();

  /**
   * Remember each Run's latest copy. A newer summary of a Run whose record is
   * loaded replaces every summary field of that record (status, end time,
   * metrics, parameters, labels, ...) and keeps only the record's Cards and
   * hardware state, so the selected Run never shows an older status than the
   * listing beside it.
   */
  remember(runs: readonly KnownRun[]): void {
    for (const run of runs) {
      if (isRecord(run)) {
        this.#records.set(run.run_id, run);
        continue;
      }
      this.#summaries.set(run.run_id, run);
      const record = this.#records.get(run.run_id);
      if (record) this.#records.set(run.run_id, { ...run, cards: record.cards, hardware: record.hardware });
    }
  }

  /** The Run's identity and recorded values, from its record when loaded, else its summary. */
  run(id: string): KnownRun | undefined {
    return this.#records.get(id) ?? this.#summaries.get(id);
  }

  /** The Run's full record, when loaded. */
  record(id: string): CardTypes.RunRecord | undefined {
    return this.#records.get(id);
  }

  /** The `run` reads that would load each of `ids` not yet known at all, or not as a record when `records` is set. */
  missing(ids: readonly string[], records = false): ExperimentRead[] {
    return [...new Set(ids)].filter((id) => (records ? !this.#records.has(id) : !this.run(id))).map((run_id) => ({ read: 'run', run_id }));
  }

  /** Forget every Run not in `ids`. */
  retain(ids: Iterable<string>): void {
    const kept = new Set(ids);
    for (const map of [this.#summaries, this.#records]) for (const id of map.keys()) if (!kept.has(id)) map.delete(id);
  }

  /** Forget every Run. */
  clear(): void {
    this.#summaries.clear();
    this.#records.clear();
  }
}

/** What a hardware measurement describes: its group, where it was measured and its unit. */
export interface HardwareKind {
  readonly group: 'cpu' | 'memory' | 'network' | 'disk' | 'other';
  readonly scope: 'host' | 'process' | 'unknown';
  readonly unit: 'percent' | 'bytes' | 'bytes per interval' | '';
}

/** The portable sampler's measurement families; a per-core or per-interface series is its family name plus a qualifier. */
const MEASUREMENTS: Readonly<Record<string, HardwareKind>> = {
  'cpu.cpu_percent_utilization': { group: 'cpu', scope: 'host', unit: 'percent' },
  'cpu.cpu_percent_per_core': { group: 'cpu', scope: 'host', unit: 'percent' },
  'memory.used_percent_memory': { group: 'memory', scope: 'host', unit: 'percent' },
  'memory.free_memory': { group: 'memory', scope: 'host', unit: 'bytes' },
  'memory.total_memory': { group: 'memory', scope: 'host', unit: 'bytes' },
  'memory.used_memory': { group: 'memory', scope: 'host', unit: 'bytes' },
  'memory.available_memory': { group: 'memory', scope: 'host', unit: 'bytes' },
  'network.bytes_recv': { group: 'network', scope: 'host', unit: 'bytes per interval' },
  'network.bytes_sent': { group: 'network', scope: 'host', unit: 'bytes per interval' },
  'process.resident_memory': { group: 'memory', scope: 'process', unit: 'bytes' },
  'process.disk_read_bytes': { group: 'disk', scope: 'process', unit: 'bytes per interval' },
  'process.disk_written_bytes': { group: 'disk', scope: 'process', unit: 'bytes per interval' }
};
const GROUPS: readonly HardwareKind['group'][] = ['cpu', 'memory', 'network', 'disk', 'other'];

/** Whether series `name` belongs to measurement family `family`. */
const inFamily = (name: string, family: string) => name === family || name.startsWith(`${family}.`);

/** The kind of measurement `name` records; a name outside the sampler's families keeps no invented unit. */
export function hardwareKind(name: string): HardwareKind {
  const family = Object.keys(MEASUREMENTS).find((known) => inFamily(name, known));
  return family ? MEASUREMENTS[family] : { group: 'other', scope: 'unknown', unit: '' };
}

/** One hardware series as a chart draws it: recorded points in time order, `null` where the producer reported the sample unavailable. */
export interface HardwareSeries extends HardwareKind {
  readonly name: string;
  readonly points: readonly { readonly at: number; readonly value: number | null }[];
}

/**
 * A Run's hardware charts from its sample rows (`name, value, observed_at,
 * ...`, every page so far) and its recorded hardware state. Each limitation
 * becomes a gap at its instant in every series of its measurement family, so
 * an interval measurement's first sample without a baseline is a gap, never a
 * zero. A Run recorded without hardware has no series, and says so.
 */
export function hardwareSeries(rows: readonly (readonly unknown[])[], recording: CardTypes.HardwareRecording) {
  const points = new Map<string, { at: number; value: number | null }[]>();
  for (const [name, value, observed] of rows) {
    const series = points.get(String(name)) ?? [];
    series.push({ at: Date.parse(String(observed)), value: Number(value) });
    points.set(String(name), series);
  }
  for (const limitation of recording.limitations ?? []) {
    const at = Date.parse(limitation.observed_at);
    for (const [name, series] of points) if (inFamily(name, limitation.measurement) && !series.some((point) => point.at === at)) series.push({ at, value: null });
  }
  const series: HardwareSeries[] = [...points].map(([name, recorded]) => ({ name, ...hardwareKind(name), points: recorded.sort((a, b) => a.at - b.at) }));
  series.sort((a, b) => GROUPS.indexOf(a.group) - GROUPS.indexOf(b.group) || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  return { enabled: recording.enabled, limitations: recording.limitations ?? [], series };
}

/** One Run's metric history for comparison. */
export interface RunMetric {
  readonly run_id: string;
  readonly started_at: string;
  readonly points: readonly CardTypes.MetricPoint[];
}

/**
 * Compared Runs' histories on one shared x axis: the recorded step, or the
 * milliseconds since each Run's server start. Each Run's value at an x it did
 * not record is `null`, never interpolated; when a Run recorded one x more
 * than once, the last point in history order is its value there.
 */
export function alignMetrics(runs: readonly RunMetric[], x: 'step' | 'time') {
  const byRun = runs.map((run) => {
    const origin = Date.parse(run.started_at);
    return new Map(run.points.map((point) => [x === 'step' ? point.step : Date.parse(point.timestamp) - origin, point.value] as const));
  });
  const xs = [...new Set(byRun.flatMap((values) => [...values.keys()]))].sort((a, b) => a - b);
  const values: Record<string, (number | null)[]> = {};
  runs.forEach((run, index) => {
    values[run.run_id] = xs.map((at) => byRun[index].get(at) ?? null);
  });
  return { xs, values };
}

/** A file in the Artifacts tree. */
export interface FileNode {
  readonly kind: 'file';
  readonly name: string;
  readonly path: string;
  readonly file: CardTypes.RunFile;
}
/** A directory in the Artifacts tree: subdirectories first, then files, each in name order. */
export interface DirNode {
  readonly kind: 'dir';
  readonly name: string;
  readonly path: string;
  readonly children: readonly (DirNode | FileNode)[];
}

/** The directory tree of the listed files' Run-relative paths, rooted at the Run. */
export function fileTree(files: readonly CardTypes.RunFile[]): DirNode {
  type Building = { name: string; path: string; dirs: Map<string, Building>; files: FileNode[] };
  const root: Building = { name: '', path: '', dirs: new Map(), files: [] };
  for (const file of files) {
    const segments = file.path.split('/').filter(Boolean);
    let dir = root;
    for (const segment of segments.slice(0, -1)) {
      const path = dir.path ? `${dir.path}/${segment}` : segment;
      let child = dir.dirs.get(segment);
      if (!child) dir.dirs.set(segment, (child = { name: segment, path, dirs: new Map(), files: [] }));
      dir = child;
    }
    dir.files.push({ kind: 'file', name: segments.at(-1) ?? file.path, path: file.path, file });
  }
  const byName = (a: { name: string }, b: { name: string }) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
  const built = (dir: Building): DirNode => ({
    kind: 'dir',
    name: dir.name,
    path: dir.path,
    children: [...[...dir.dirs.values()].sort(byName).map(built), ...dir.files.sort(byName)]
  });
  return built(root);
}

/** JSON text with object keys in order, so equal recorded values compare equal however they were keyed. */
function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(',')}]`;
  if (typeof value === 'object' && value !== null)
    return `{${Object.keys(value)
      .sort()
      .map((key) => `${JSON.stringify(key)}:${canonical((value as Record<string, unknown>)[key])}`)
      .join(',')}}`;
  return JSON.stringify(value);
}

/** One parameter across the compared Runs. */
export interface ParameterRow {
  readonly name: string;
  /** Each Run's recorded value, positional with the Runs; `undefined` where a Run did not record it. */
  readonly values: readonly (CardTypes.ParameterValue | undefined)[];
  /** Whether the Runs recorded different types or values, or only some recorded it. */
  readonly differs: boolean;
}

/** Every parameter any of `runs` recorded, in name order; `onlyDifferences` keeps those that differ. */
export function parameterRows(runs: readonly { readonly parameters: Readonly<Record<string, CardTypes.ParameterValue>> }[], onlyDifferences = false): ParameterRow[] {
  const names = [...new Set(runs.flatMap((run) => Object.keys(run.parameters)))].sort();
  const rows = names.map((name) => {
    const values = runs.map((run) => (Object.hasOwn(run.parameters, name) ? run.parameters[name] : undefined));
    const keys = new Set(values.map((value) => (value === undefined ? '' : `${value.type}:${canonical(value.value)}`)));
    return { name, values, differs: keys.size > 1 };
  });
  return onlyDifferences ? rows.filter((row) => row.differs) : rows;
}
