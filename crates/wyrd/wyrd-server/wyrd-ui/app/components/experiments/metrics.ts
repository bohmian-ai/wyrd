/**
 * Recorded metric histories for the selected and compared Runs, read in
 * bounded pages of the Run owner's step order. "Load more" continues each Run
 * from its own cursor and appends; nothing is fabricated, resampled or
 * interpolated, and a Run without a point at some x simply has none there.
 * Loaded pages live in the workspace's `MetricCache`, so switching between
 * views of the same Runs and metric reads nothing again.
 */
import { useEffect, useMemo, useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/contract';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import { latestRequest } from '~/lib/experiment-host';
import type { ChartSeries } from './LineChart';
import type { ExperimentExecutor, ReadState } from './types';
import { requestProblem } from './useReads';

/** Points one metric page reads: the owner's most. */
export const METRIC_PAGE = 200;

interface Page {
  readonly items: readonly CardTypes.MetricPoint[];
  readonly next_cursor?: string;
}

const metricRead = (runId: string, name: string, cursor?: string): ExperimentRead => ({
  read: 'metric',
  run_id: runId,
  name,
  query: { order: 'step', direction: 'asc', limit: METRIC_PAGE, ...(cursor ? { cursor } : {}) },
});

/** One Run's history of one metric as read so far: every loaded page's points, in order, and the owner's continuation after them. */
export interface LoadedHistory {
  readonly points: readonly CardTypes.MetricPoint[];
  /** Absent when the history is fully read. */
  readonly cursor?: string;
}

/**
 * The metric histories the workspace has read, per Run and metric name, so
 * every view that charts the same Run and metric (Runs, Metrics) reuses the
 * loaded pages instead of reading them again. "Load more" extends an entry;
 * a refresh clears every entry, so the next read is fresh.
 */
export class MetricCache {
  readonly #loaded = new Map<string, LoadedHistory>();

  static #key(runId: string, name: string): string {
    return JSON.stringify([runId, name]);
  }

  /** The loaded history of `name` for Run `runId`, when any page has been read. */
  get(runId: string, name: string): LoadedHistory | undefined {
    return this.#loaded.get(MetricCache.#key(runId, name));
  }

  /**
   * Remember a page read for Run `runId`. A first page (no `after`) starts the
   * entry; a later page appends only when `after` is still the entry's
   * continuation, so a page read before a refresh never lands on a fresh entry.
   */
  append(runId: string, name: string, page: Page, after?: string): void {
    const key = MetricCache.#key(runId, name);
    const loaded = this.#loaded.get(key);
    if (after !== undefined && loaded?.cursor !== after) return;
    const points = after === undefined ? page.items : [...(loaded?.points ?? []), ...page.items];
    this.#loaded.set(key, { points, ...(page.next_cursor ? { cursor: page.next_cursor } : {}) });
  }

  /** Forget every loaded history. */
  clear(): void {
    this.#loaded.clear();
  }
}

/** One Run's loaded history. */
export interface RunHistory extends LoadedHistory {
  readonly run: CardTypes.RunSummary;
  readonly problem?: Problem;
}

export interface MetricHistories {
  readonly state: ReadState<readonly RunHistory[]>;
  /** Read each Run's next page; absent when every Run is fully read. */
  readonly loadMore?: () => void;
  readonly loadingMore: boolean;
  readonly moreProblem?: Problem;
}

/** What the reads for one metric, Run set and refresh have refused, and the request failure that answered none of them. */
interface Refusals {
  readonly key: string;
  readonly problems: Readonly<Record<string, Problem>>;
  readonly failure?: Problem;
}

/**
 * The recorded history of metric `name` for each of `runs`, read lazily; no
 * read while `name` is undefined. Only the Runs whose history `cache` lacks
 * are read, so a view opened over an already-charted Run and metric issues no
 * read. A refused Run is not read again until the refresh, metric or Run set
 * changes.
 */
export function useMetricHistories(executor: ExperimentExecutor, cache: MetricCache, runs: readonly CardTypes.RunSummary[], name: string | undefined, refresh: number): MetricHistories {
  const key = JSON.stringify([refresh, name ?? null, runs.map((run) => run.run_id)]);
  const guard = useMemo(() => latestRequest(), []);
  const moreGuard = useMemo(() => latestRequest(), []);
  /** Bumped whenever `cache` learns a page, so the render reads it. */
  const [, setLearned] = useState(0);
  const [refusals, setRefusals] = useState<Refusals>();
  const refused = refusals?.key === key ? refusals : { key, problems: {} };
  const [more, setMore] = useState<{ key: string; loading: boolean; problem?: Problem }>();
  const moreState = more?.key === key ? more : { key, loading: false };

  const missing = name ? runs.map((run) => run.run_id).filter((id) => !cache.get(id, name) && !refused.problems[id]) : [];
  const plan = refused.failure ? '' : JSON.stringify(missing);

  useEffect(() => {
    if (!name || !missing.length || refused.failure) return;
    const batch = missing;
    const failed = (problems: Record<string, Problem>, failure?: Problem) =>
      setRefusals((current) => ({ key, problems: { ...(current?.key === key ? current.problems : {}), ...problems }, ...(failure ? { failure } : {}) }));
    guard.run((signal) => executor(batch.map((id) => metricRead(id, name)), signal)).then(
      (result) => {
        if (!result.current) return;
        const problems: Record<string, Problem> = {};
        batch.forEach((id, index) => {
          const answer = result.value[index];
          if (answer?.ok) cache.append(id, name, answer.data as Page);
          else problems[id] = answer?.problem ?? requestProblem(undefined);
        });
        if (Object.keys(problems).length) failed(problems);
        setLearned((n) => n + 1);
      },
      (cause: unknown) => failed({}, requestProblem(cause)),
    );
    return () => guard.cancel();
    // `key` and `plan` are the batch's identity: `missing` changes only with them.
  }, [key, plan, executor, guard, cache]);
  /** A later page in flight belongs to the metric, Run set and refresh that asked for it. */
  useEffect(() => () => moreGuard.cancel(), [key, moreGuard]);

  let state: ReadState<readonly RunHistory[]>;
  if (!name || !runs.length) state = { state: 'loading' };
  else if (refused.failure) state = { state: 'error', problem: refused.failure };
  else if (missing.length) state = { state: 'loading' };
  else
    state = {
      state: 'ready',
      data: runs.map((run): RunHistory => {
        const loaded = cache.get(run.run_id, name);
        return loaded ? { run, ...loaded } : { run, points: [], problem: refused.problems[run.run_id] };
      }),
    };

  const pending = name && state.state === 'ready' ? state.data.filter((history): history is RunHistory & { cursor: string } => !!history.cursor) : [];
  const loadMore =
    name && pending.length
      ? () => {
          setMore({ key, loading: true });
          moreGuard.run((signal) => executor(pending.map((history) => metricRead(history.run.run_id, name, history.cursor)), signal)).then(
            (result) => {
              if (!result.current) return;
              let problem: Problem | undefined;
              result.value.forEach((answer, index) => {
                if (answer.ok) cache.append(pending[index].run.run_id, name, answer.data as Page, pending[index].cursor);
                else problem = answer.problem;
              });
              setMore({ key, loading: false, problem });
            },
            (cause: unknown) => setMore({ key, loading: false, problem: requestProblem(cause) }),
          );
        }
      : undefined;
  return { state, loadMore, loadingMore: moreState.loading, moreProblem: moreState.problem };
}

/** Minutes between a Run's start and an observation. */
const minutes = (run: CardTypes.RunSummary, at: string) => (Date.parse(at) - Date.parse(run.started_at)) / 60_000;

/** A Run's display name: its recorded name, else its id. */
export const runName = (run: { run_id: string; run_name?: string }) => run.run_name || run.run_id;

/** Each Run's recorded points as one chart series, by step or by minutes since that Run started. */
export function historySeries(histories: readonly RunHistory[], x: 'step' | 'time'): ChartSeries[] {
  return histories.map(({ run, points }) => ({
    label: runName(run),
    points: points.map((point) => [x === 'time' ? +minutes(run, point.timestamp).toFixed(4) : point.step, point.value] as const),
  }));
}

/** A chart's accessible summary: the metric, the Runs and each one's latest recorded value. */
export function historySummary(histories: readonly RunHistory[], name: string, x: 'step' | 'time'): string {
  const latest = histories.map(({ run, points }) => `${runName(run)}: ${points.length ? `latest ${points[points.length - 1].value} at step ${points[points.length - 1].step}` : 'no points'}`);
  return `${name} by ${x === 'time' ? 'elapsed time' : 'step'}. ${latest.join('; ')}`;
}
