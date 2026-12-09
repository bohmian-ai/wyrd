/**
 * One view's batch of workspace reads. Each new batch (or refresh) supersedes
 * the last: the earlier request is aborted and its late answer is discarded,
 * so a delayed response never replaces the current selection. Leaving the
 * view aborts what it was reading.
 */
import { useEffect, useMemo, useState } from 'react';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import type { Problem } from 'wyrd-ai-ui/contract';
import { latestRequest } from '~/lib/experiment-host';
import type { ExperimentExecutor, ExperimentReadResult, ReadState } from './types';

/** The problem a request that never produced per-read answers stands for. */
export function requestProblem(cause: unknown): Problem {
  if (cause && typeof cause === 'object' && 'code' in cause && 'title' in cause) return cause as Problem;
  return { code: 'WYRD_UI_503_UNAVAILABLE', title: 'The Experiment workspace could not be read', remediation: 'Check the connection and refresh.' };
}

/** One read's answer as a view state. */
export function outcome<T>(result: ExperimentReadResult | undefined): ReadState<T> {
  if (!result) return { state: 'loading' };
  return result.ok ? { state: 'ready', data: result.data as T } : { state: 'error', problem: result.problem };
}

/**
 * The answers to `reads`, read once per distinct batch and `refresh`; no
 * request while `reads` is undefined or empty.
 */
export function useReads(executor: ExperimentExecutor, reads: readonly ExperimentRead[] | undefined, refresh = 0): ReadState<readonly ExperimentReadResult[]> {
  const key = reads?.length ? `${refresh}:${JSON.stringify(reads)}` : '';
  const guard = useMemo(() => latestRequest(), []);
  const [answer, setAnswer] = useState<{ key: string; value: ReadState<readonly ExperimentReadResult[]> }>();
  useEffect(() => {
    if (!key || !reads) return;
    const batch = [...reads];
    guard.run((signal) => executor(batch, signal)).then(
      (result) => result.current && setAnswer({ key, value: { state: 'ready', data: result.value } }),
      (cause: unknown) => setAnswer({ key, value: { state: 'error', problem: requestProblem(cause) } }),
    );
    return () => guard.cancel();
    // `key` is the batch's identity: `reads` changes only with it.
  }, [key, executor, guard]);
  return answer?.key === key ? answer.value : { state: 'loading' };
}
