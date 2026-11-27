/**
 * The Experiment workspace's host state: what the URL names and the reads it
 * has answered. Every view, selection, filter, order and page is a URL field,
 * so reload and Back/Forward restore the same view; the Card detail load reads
 * none of them, so changing one never reruns it. Answers are kept by the exact
 * read that produced them, so a tab change reuses what is already held and an
 * answer can only ever show under the read it answers.
 */
import { SvelteMap } from 'svelte/reactivity';
import { failed, MAX_EXPERIMENT_READS, wyrdProblem, type ExperimentRead, type Loaded, type Problem, type WireResult } from 'wyrd-ai-ui/loaders';
import type { CardRef, CardTypes } from 'wyrd-ai';

/** The workspace pages, in the approved order. */
export const VIEWS = ['overview', 'metrics', 'parameters', 'artifacts', 'plots', 'hardware', 'lineage'] as const;
export type View = (typeof VIEWS)[number];
/** The Run pages after Overview, each describing the selected Run. */
export const RUN_VIEWS: readonly { id: Exclude<View, 'overview'>; label: string }[] = [
  { id: 'metrics', label: 'Metrics' },
  { id: 'parameters', label: 'Parameters' },
  { id: 'artifacts', label: 'Artifacts' },
  { id: 'plots', label: 'Plots' },
  { id: 'hardware', label: 'Hardware' },
  { id: 'lineage', label: 'Lineage' }
];
const STATUSES = ['running', 'finished', 'failed', 'killed'] as const;
/** Run rows one page lists, the tracking owner's default page. */
export const RUN_PAGE = 50;
/** Metric points one window reads, the tracking owner's largest page. */
export const METRIC_PAGE = 200;
/** Files one directory or plot page lists. */
export const FILE_PAGE = 50;
/** Refresh interval of a followed workspace, the Observe and Verify boards' Live interval. */
export const LIVE_MS = 10_000;
/** The most Runs compared with the selected one. */
export const MAX_COMPARED = 2;

/** One workspace's URL state; absent fields take their defaults. */
export interface ExperimentState {
  readonly view: View;
  /** The selected Run; absent, the first listed Run. */
  readonly run?: string;
  /** Runs compared with the selected one. */
  readonly cmp: readonly string[];
  /** Run statuses listed; empty lists every status. */
  readonly status: readonly CardTypes.RunStatus[];
  /** `started_at`, `ended_at` or `metric:<name>`, with its direction. */
  readonly sort: string;
  readonly desc: boolean;
  /** The Run page's owner continuation. */
  readonly rc?: string;
  /** The charted metric; absent, the selected Run's first recorded name. */
  readonly metric?: string;
  readonly x: 'step' | 'time';
  readonly mv: 'chart' | 'table';
  /** The selected Run's metric window continuation. */
  readonly mc?: string;
  /** Parameter key/value filter and the only-differences switch. */
  readonly pq: string;
  readonly pd: boolean;
  /** The selected file's Run-relative path. */
  readonly path?: string;
  /** File search and its page continuation. */
  readonly q: string;
  readonly fc?: string;
  /** The selected image page or frame, from 1. */
  readonly p: number;
  /** The selected text or table window's reader continuation. */
  readonly pc?: string;
  /** The selected native output table, by its recorded name. */
  readonly table?: string;
  /** The plot page continuation. */
  readonly plc?: string;
  /** The hardware page continuation: the last read sample's position. */
  readonly ha?: readonly [string, string, string];
  /** The judgment page continuation: the last read execution's instant and id. */
  readonly jc?: readonly [string, string];
  /** Whether visible recorded data refreshes. */
  readonly live: boolean;
}

/** The fields that select one Card, which the workspace never writes. */
const CARD_KEYS = ['kind', 'name', 'version', 'uid', 'tab', 'compare'];

const tuple = <N extends number>(raw: string | null, size: N): string[] | undefined => {
  if (!raw) return undefined;
  try {
    const value = JSON.parse(raw) as unknown;
    return Array.isArray(value) && value.length === size && value.every((each) => typeof each === 'string') ? (value as string[]) : undefined;
  } catch {
    return undefined;
  }
};

/** The workspace state a URL names; unknown values fall back to defaults. */
export function readState(params: URLSearchParams): ExperimentState {
  const get = (key: string) => params.get(key) ?? undefined;
  const view = VIEWS.find((each) => each === params.get('view')) ?? 'overview';
  const run = get('run');
  const page = Number(params.get('p'));
  return {
    view,
    run,
    cmp: (params.get('cmp') ?? '')
      .split(',')
      .filter((id) => id && id !== run)
      .slice(0, MAX_COMPARED),
    status: (params.get('status') ?? '').split(',').filter((each): each is CardTypes.RunStatus => (STATUSES as readonly string[]).includes(each)),
    sort: get('sort') ?? 'started_at',
    desc: params.get('dir') !== 'asc',
    rc: get('rc'),
    metric: get('metric'),
    x: params.get('x') === 'time' ? 'time' : 'step',
    mv: params.get('mv') === 'table' ? 'table' : 'chart',
    mc: get('mc'),
    pq: params.get('pq') ?? '',
    pd: params.get('pd') === '1',
    path: get('path'),
    q: params.get('q') ?? '',
    fc: get('fc'),
    p: Number.isInteger(page) && page > 1 ? page : 1,
    pc: get('pc'),
    table: get('table'),
    plc: get('plc'),
    ha: tuple(params.get('ha'), 3) as ExperimentState['ha'],
    jc: tuple(params.get('jc'), 2) as ExperimentState['jc'],
    live: params.get('live') === '1'
  };
}

/**
 * The URL search for `state` over `current`'s Card fields. Defaults are
 * omitted so links stay short; Card fields are kept as they are.
 */
export function writeState(current: URLSearchParams, state: ExperimentState): string {
  const params = new URLSearchParams();
  for (const key of CARD_KEYS) if (current.has(key)) params.set(key, current.get(key) as string);
  const set = (key: string, value: string | undefined | false) => value && params.set(key, value);
  set('view', state.view !== 'overview' && state.view);
  set('run', state.run);
  set('cmp', state.cmp.join(','));
  set('status', state.status.join(','));
  set('sort', state.sort !== 'started_at' && state.sort);
  set('dir', !state.desc && 'asc');
  set('rc', state.rc);
  set('metric', state.metric);
  set('x', state.x === 'time' && 'time');
  set('mv', state.mv === 'table' && 'table');
  set('mc', state.mc);
  set('pq', state.pq);
  set('pd', state.pd && '1');
  set('path', state.path);
  set('q', state.q);
  set('fc', state.fc);
  set('p', state.p > 1 && String(state.p));
  set('pc', state.pc);
  set('table', state.table);
  set('plc', state.plc);
  set('ha', state.ha && JSON.stringify(state.ha));
  set('jc', state.jc && JSON.stringify(state.jc));
  set('live', state.live && '1');
  return `?${params}`;
}

/**
 * `state` with `patch` applied, dropping every continuation the change
 * invalidates: a new Run population restarts its page, a new Run restarts
 * that Run's pages and file, and a new file or search restarts its window.
 */
export function patchState(state: ExperimentState, patch: Partial<ExperimentState>): ExperimentState {
  const next = { ...state, ...patch };
  const changed = (key: keyof ExperimentState) => key in patch && JSON.stringify(patch[key]) !== JSON.stringify(state[key]);
  if (changed('status') || changed('sort') || changed('desc')) Object.assign(next, { rc: 'rc' in patch ? patch.rc : undefined });
  if (changed('run')) {
    Object.assign(next, { mc: undefined, path: undefined, fc: undefined, p: 1, pc: undefined, table: undefined, plc: undefined, ha: undefined, jc: undefined });
    next.cmp = next.cmp.filter((id) => id !== next.run);
  }
  if (changed('metric')) next.mc = 'mc' in patch ? patch.mc : undefined;
  if (changed('q')) next.fc = 'fc' in patch ? patch.fc : undefined;
  if (changed('path') || changed('table')) Object.assign(next, { p: 'p' in patch ? patch.p : 1, pc: 'pc' in patch ? patch.pc : undefined });
  return next;
}

/** The Runs read for `state`'s page of `experiment`. */
export function runsRead(experiment: CardRef, state: ExperimentState): ExperimentRead {
  const direction = state.desc ? 'desc' : 'asc';
  const sort = state.sort.startsWith('metric:') ? { by: 'metric', name: state.sort.slice('metric:'.length), direction } : { by: state.sort, direction };
  return {
    read: 'runs',
    query: {
      experiment: { kind: experiment.kind, name: experiment.name, version: experiment.version },
      sort,
      limit: RUN_PAGE,
      ...(state.status.length ? { statuses: state.status } : {}),
      ...(state.rc ? { cursor: state.rc } : {})
    }
  };
}

/** The Runs read naming exactly `ids`, for a direct link to Runs the current page does not hold. */
export function namedRunsRead(experiment: CardRef, ids: readonly string[]): ExperimentRead {
  return {
    read: 'runs',
    query: { experiment: { kind: experiment.kind, name: experiment.name, version: experiment.version }, run_ids: [...ids].sort(), limit: RUN_PAGE }
  };
}

/** The read of one metric window: ascending recorded steps from `cursor`. */
export function metricRead(run: string, name: string, cursor?: string): ExperimentRead {
  return { read: 'metric', run_id: run, name, query: { order: 'step', direction: 'asc', limit: METRIC_PAGE, ...(cursor ? { cursor } : {}) } };
}

/** Reads whose answers change while a Run records; previews and native rows are of immutable content. */
const MUTABLE: ReadonlySet<ExperimentRead['read']> = new Set(['runs', 'run', 'metric', 'files', 'hardware', 'judgments']);

/** The page a tracking read answers. */
export type TrackingPage<T> = { readonly items: readonly T[]; readonly next_cursor?: string; readonly recording: CardTypes.Recording };

/**
 * The workspace's answered reads, by the exact read. `load` asks the host
 * for the reads not yet held in one request per bounded batch; aborting its
 * signal drops that batch's pending answers, so an obsolete selection never
 * writes. A newer request for the same read always wins over an older one.
 * While held, a read is watched, and `refresh` rereads every watched read
 * whose answer can still change, keeping the shown answer until the new one
 * arrives: the one refresh owner of a followed workspace.
 */
export class ExperimentData {
  readonly #entries = new SvelteMap<string, Loaded<unknown>>();
  /** The latest request of each read, so an older answer never replaces a newer one. */
  readonly #latest = new Map<string, number>();
  readonly #watched = new Map<string, { read: ExperimentRead; holders: number }>();
  #requests = 0;
  /** Requests sent, for tests and statement accounting. */
  sent = $state(0);

  constructor(
    readonly endpoint: string,
    readonly fetcher: typeof fetch = (input, init) => fetch(input, init)
  ) {}

  /** The read's identity: its JSON, built from fields in one fixed order. */
  static key(read: ExperimentRead): string {
    return JSON.stringify(read);
  }

  /** What is held for `read`; loading until answered. */
  get<T>(read: ExperimentRead): Loaded<T> {
    return (this.#entries.get(ExperimentData.key(read)) ?? { state: 'loading' }) as Loaded<T>;
  }

  /** The populated answer to `read`, if held. */
  value<T>(read: ExperimentRead): T | undefined {
    const held = this.#entries.get(ExperimentData.key(read));
    return held?.state === 'populated' ? (held.data as T) : undefined;
  }

  /** Load every read of `reads` not yet held, and watch them until `signal` aborts. */
  load(reads: readonly ExperimentRead[], signal: AbortSignal): Promise<void> {
    const unique = new Map(reads.map((read) => [ExperimentData.key(read), read]));
    for (const [key, read] of unique) {
      const watch = this.#watched.get(key) ?? { read, holders: 0 };
      watch.holders += 1;
      this.#watched.set(key, watch);
    }
    signal.addEventListener(
      'abort',
      () => {
        for (const key of unique.keys()) {
          const watch = this.#watched.get(key);
          if (watch && --watch.holders === 0) this.#watched.delete(key);
        }
      },
      { once: true }
    );
    return this.#send([...unique].filter(([key]) => !this.#entries.has(key)), signal, false);
  }

  /** Reread every watched read whose answer can change. */
  refresh(signal: AbortSignal): Promise<void> {
    return this.#send(
      [...this.#watched].filter(([, watch]) => MUTABLE.has(watch.read.read)).map(([key, watch]) => [key, watch.read]),
      signal,
      true
    );
  }

  /** Forget a held answer so its next load rereads it, as a retry does. */
  forget(read: ExperimentRead): void {
    this.#entries.delete(ExperimentData.key(read));
  }

  async #send(reads: [string, ExperimentRead][], signal: AbortSignal, refresh: boolean): Promise<void> {
    const batches: [string, ExperimentRead][][] = [];
    for (let index = 0; index < reads.length; index += MAX_EXPERIMENT_READS) batches.push(reads.slice(index, index + MAX_EXPERIMENT_READS));
    await Promise.all(batches.map((batch) => this.#batch(batch, signal, refresh)));
  }

  async #batch(batch: [string, ExperimentRead][], signal: AbortSignal, refresh: boolean): Promise<void> {
    if (!batch.length || signal.aborted) return;
    const request = ++this.#requests;
    for (const [key] of batch) {
      this.#latest.set(key, request);
      if (!refresh || !this.#entries.has(key)) this.#entries.set(key, { state: 'loading' });
    }
    // An abandoned first read leaves nothing behind, so the next view that needs it asks again.
    const abandon = () => {
      for (const [key] of batch) {
        if (this.#latest.get(key) !== request) continue;
        this.#latest.delete(key);
        if (this.#entries.get(key)?.state === 'loading') this.#entries.delete(key);
      }
    };
    signal.addEventListener('abort', abandon, { once: true });
    const write = (key: string, value: Loaded<unknown>) => {
      if (!signal.aborted && this.#latest.get(key) === request) this.#entries.set(key, value);
    };
    this.sent += 1;
    try {
      const response = await this.fetcher(this.endpoint, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ reads: batch.map(([, read]) => read) }),
        signal
      });
      const body = (await response.json()) as { results?: WireResult[] } | Problem;
      if (!response.ok || !('results' in body) || !body.results) {
        for (const [key] of batch) write(key, failed(body as Problem));
        return;
      }
      body.results.forEach((result, index) => write(batch[index][0], result.ok ? { state: 'populated', data: result.value } : failed(result.problem)));
    } catch (error) {
      if (signal.aborted) return;
      for (const [key] of batch) write(key, { state: 'error', problem: wyrdProblem('upstream', `The workspace read failed: ${String(error)}`) });
    } finally {
      signal.removeEventListener('abort', abandon);
    }
  }
}
