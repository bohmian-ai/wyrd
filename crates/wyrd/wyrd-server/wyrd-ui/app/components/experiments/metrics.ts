/**
 * Recorded metric histories for the selected and compared Runs, read in
 * bounded pages of the Run owner's step order. "Load more" continues each Run
 * from its own cursor and appends; nothing is fabricated, resampled or
 * interpolated, and a Run without a point at some x simply has none there.
 */
import { useMemo, useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/contract';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import { latestRequest } from '~/lib/experiment-host';
import type { ChartSeries } from './LineChart';
import type { ExperimentExecutor, ReadState } from './types';
import { requestProblem, useReads } from './useReads';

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

/** One Run's loaded history. */
export interface RunHistory {
  readonly run: CardTypes.RunSummary;
  readonly points: readonly CardTypes.MetricPoint[];
  /** The owner's continuation after these points; absent when the history is fully read. */
  readonly cursor?: string;
  readonly problem?: Problem;
}

export interface MetricHistories {
  readonly state: ReadState<readonly RunHistory[]>;
  /** Read each Run's next page; absent when every Run is fully read. */
  readonly loadMore?: () => void;
  readonly loadingMore: boolean;
  readonly moreProblem?: Problem;
}

/** The recorded history of metric `name` for each of `runs`, read lazily; no read while `name` is undefined. */
export function useMetricHistories(executor: ExperimentExecutor, runs: readonly CardTypes.RunSummary[], name: string | undefined, refresh: number): MetricHistories {
  const reads = useMemo(() => (name ? runs.map((run) => metricRead(run.run_id, name)) : undefined), [runs, name]);
  const first = useReads(executor, reads, refresh);
  const key = `${refresh}:${JSON.stringify(reads ?? [])}`;
  const guard = useMemo(() => latestRequest(), []);
  /** Pages read after each Run's first, for the batch `key` only. */
  const [extra, setExtra] = useState<{ key: string; pages: Readonly<Record<string, readonly Page[]>>; loading: boolean; problem?: Problem }>();
  const more = extra?.key === key ? extra : { key, pages: {}, loading: false };

  const state = useMemo((): ReadState<readonly RunHistory[]> => {
    if (first.state !== 'ready') return first;
    return {
      state: 'ready',
      data: runs.map((run, index): RunHistory => {
        const result = first.data[index];
        if (!result?.ok) return { run, points: [], problem: result?.problem };
        const chain = [result.data as Page, ...(more.pages[run.run_id] ?? [])];
        return { run, points: chain.flatMap((page) => page.items), cursor: chain[chain.length - 1].next_cursor };
      }),
    };
  }, [first, runs, more.pages]);

  const pending = name && state.state === 'ready' ? state.data.filter((history): history is RunHistory & { cursor: string } => !!history.cursor) : [];
  const loadMore =
    name && pending.length
      ? () => {
          setExtra({ ...more, loading: true, problem: undefined });
          guard.run((signal) => executor(pending.map((history) => metricRead(history.run.run_id, name, history.cursor)), signal)).then(
            (result) => {
              if (!result.current) return;
              const pages = { ...more.pages };
              let problem: Problem | undefined;
              result.value.forEach((answer, index) => {
                const id = pending[index].run.run_id;
                if (answer.ok) pages[id] = [...(pages[id] ?? []), answer.data as Page];
                else problem = answer.problem;
              });
              setExtra({ key, pages, loading: false, problem });
            },
            (cause: unknown) => setExtra({ ...more, loading: false, problem: requestProblem(cause) }),
          );
        }
      : undefined;
  return { state, loadMore, loadingMore: more.loading, moreProblem: more.problem };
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
