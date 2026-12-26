/**
 * Recorded metric histories, one cache entry per Run and metric, so every view
 * that draws the same curve reuses the pages already read. Curves asked for
 * together are read together: a view costs one request however many it draws.
 */
import { useEffect, useRef, useState } from 'react';
import { useQueries, useQueryClient } from '@tanstack/react-query';
import type { MetricPoint } from '@spa/generated/contracts';
import { getMetricHistory, postMetricHistories } from '@spa/lib/http';
import { SpaHttpError, classifyHttpError, localFailureDisplay, shownProblem, type ShownProblem } from '@spa/lib/problems';
import { queryKeys } from '@spa/lib/queries';
import { CACHE_TIERS } from '@spa/lib/query';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

/** The most curves one request reads, and the most points of each. */
export const MAX_CURVES = 12;
const POINTS_PER_PAGE = 200;

/** One Run's metric as read so far, in step order. */
export interface History {
  readonly points: readonly MetricPoint[];
  /** Absent once the history is fully read. */
  readonly next_cursor?: string;
}

export interface CurveOf {
  readonly runId: string;
  readonly name: string;
}

interface Waiting extends CurveOf {
  readonly tenant: string;
  readonly cursor?: string;
  readonly signal?: AbortSignal;
  readonly resolve: (page: History) => void;
  readonly reject: (cause: unknown) => void;
}

let waiting: Waiting[] = [];

/** The next page of one history. Pages asked for in the same moment share one request, and each still fails alone. */
function readPage(wanted: Omit<Waiting, 'resolve' | 'reject'>): Promise<History> {
  return new Promise((resolve, reject) => {
    if (waiting.push({ ...wanted, resolve, reject }) === 1) setTimeout(readWaiting);
  });
}

function readWaiting() {
  for (const { signal, reject } of waiting) if (signal?.aborted) reject(signal.reason);
  const wanted = waiting.filter(({ signal }) => !signal?.aborted);
  waiting = [];
  for (const tenant of new Set(wanted.map((each) => each.tenant))) {
    const together = wanted.filter((each) => each.tenant === tenant);
    for (let at = 0; at < together.length; at += MAX_CURVES) void readBatch(tenant, together.slice(at, at + MAX_CURVES));
  }
}

async function readBatch(tenant: string, batch: readonly Waiting[]) {
  const controller = new AbortController();
  const abandoned = () => batch.every(({ signal }) => signal?.aborted);
  for (const { signal } of batch) signal?.addEventListener('abort', () => abandoned() && controller.abort());
  try {
    const [only] = batch;
    if (batch.length === 1) {
      const { items, next_cursor } = await getMetricHistory(
        tenant,
        only.runId,
        only.name,
        { order: 'step', direction: 'asc', limit: POINTS_PER_PAGE, cursor: only.cursor },
        controller.signal,
      );
      only.resolve({ points: items, ...(next_cursor && { next_cursor }) });
      return;
    }
    const { series } = await postMetricHistories(
      tenant,
      {
        order: 'step',
        direction: 'asc',
        series: batch.map(({ runId, name, cursor }) => ({ run_id: runId, name, ...(cursor && { cursor }) })),
      },
      controller.signal,
    );
    batch.forEach(({ resolve, reject }, index) => {
      const outcome = series[index];
      if (outcome && 'page' in outcome) {
        const { points, next_cursor } = outcome.page;
        resolve({ points, ...(next_cursor && { next_cursor }) });
      } else if (outcome) {
        const { problem } = outcome;
        reject(new SpaHttpError(problem.status, problem, classifyHttpError(problem.status, problem), problem));
      } else {
        reject(new SpaHttpError(200, localFailureDisplay('malformed'), 'malformed', null));
      }
    });
  } catch (cause) {
    for (const { reject } of batch) reject(cause);
  }
}

export interface LoadedCurve extends CurveOf {
  readonly history?: History;
  readonly problem?: ShownProblem;
}

/** The histories of `wanted`, reading only those not already loaded. */
export function useCurves(wanted: readonly CurveOf[]) {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const key = ({ runId, name }: CurveOf) => queryKeys.runMetric(tenant, principal_id, runId, name);
  const reads = useQueries({
    queries: wanted.map((each) => ({
      queryKey: key(each),
      queryFn: ({ signal }: { signal: AbortSignal }): Promise<History> => readPage({ tenant, ...each, signal }),
      ...CACHE_TIERS.analytical,
    })),
  });
  const [more, setMore] = useState<{ readonly loading: boolean; readonly problem?: ShownProblem }>({ loading: false });
  // Points of curves no longer drawn are not waited for.
  const paging = useRef<AbortController>(undefined);
  const drawn = JSON.stringify(wanted.map(key));
  useEffect(
    () => () => {
      paging.current?.abort();
      setMore({ loading: false });
    },
    [drawn],
  );
  const curves = wanted.map((each, index): LoadedCurve => {
    const { data, error } = reads[index];
    return { ...each, history: data, ...(error && { problem: shownProblem(error) }) };
  });
  const partial = curves.filter(({ history }) => history?.next_cursor);

  async function loadMore() {
    const { signal } = (paging.current = new AbortController());
    setMore({ loading: true });
    const pages = await Promise.allSettled(
      partial.map(async ({ runId, name, history }) => {
        const page = await readPage({ tenant, runId, name, cursor: history?.next_cursor, signal });
        // A refresh meanwhile replaced what this page continues, so it no longer belongs.
        client.setQueryData<History>(key({ runId, name }), (current) =>
          current && current === history ? { ...page, points: [...current.points, ...page.points] } : current,
        );
      }),
    );
    if (signal.aborted) return;
    const refused = pages.find((page) => page.status === 'rejected');
    setMore({ loading: false, ...(refused && { problem: shownProblem(refused.reason) }) });
  }

  return { curves, partial: partial.length > 0, loadMore: () => void loadMore(), more };
}
