/**
 * What every Experiment workspace page shares: the held reads, the URL state
 * and its navigation, and the Runs the workspace already answered.
 */
import { untrack } from 'svelte';
import type { Tone } from 'wyrd-ai-ui';
import type { ExperimentRead, Loaded } from 'wyrd-ai-ui/loaders';
import type { CardRef, CardTypes } from 'wyrd-ai';
import { ExperimentData, type ExperimentState, type TrackingPage } from '$lib/experiment-host.svelte';

/** One workspace, as each page reads it. */
export interface Workspace {
  readonly data: ExperimentData;
  readonly experiment: CardRef & { readonly uid: string };
  /** The tenant's URL base. */
  readonly base: string;
  readonly state: ExperimentState;
  /** The listed Run page. */
  readonly listed: Loaded<TrackingPage<CardTypes.RunSummary>>;
  readonly selected?: CardTypes.RunSummary;
  readonly compared: readonly CardTypes.RunSummary[];
  /** The URL of the current state with `patch` applied. */
  href(patch: Partial<ExperimentState>): string;
  go(patch: Partial<ExperimentState>): Promise<void>;
}

/**
 * Hold `reads` while the calling page shows them: load the ones not yet
 * answered, and abort that work when the reads change or the page leaves,
 * so a superseded selection never writes. Reads are held by identity, not
 * object: a recomputed but equal read keeps its work, so an answer that
 * changes what a read is derived from never cancels and resends it. Call
 * from a component's setup.
 */
export function holdReads(data: () => ExperimentData, reads: () => readonly (ExperimentRead | undefined)[]): void {
  const wanted = $derived(reads().filter((read): read is ExperimentRead => read !== undefined));
  const identity = $derived(wanted.map(ExperimentData.key).join('\n'));
  $effect(() => {
    if (!identity) return;
    const held = data();
    const controller = new AbortController();
    untrack(() => void held.load(wanted, controller.signal));
    return () => controller.abort();
  });
}

/** A Run's display name: its recorded name, else its id. */
export const runLabel = (run: Pick<CardTypes.RunSummary, 'run_id' | 'run_name'>) => run.run_name ?? run.run_id;

/** The status badge tone of a Run status. */
export function runTone(status: CardTypes.RunStatus): Tone {
  return status === 'running' ? 'running' : status === 'finished' ? 'ok' : status === 'failed' ? 'danger' : 'neutral';
}

/** A recorded instant as UTC `YYYY-MM-DD HH:MM:SS`. */
export const utc = (instant: string) => instant.replace('T', ' ').replace(/(\.\d+)?(Z|[+-]\d\d:\d\d)$/, '');

/** Whole seconds between two instants as `1h 02m`, `3m 04s` or `5s`. */
export function span(from: string, to: string | number = Date.now()): string {
  const seconds = Math.max(0, Math.round(((typeof to === 'number' ? to : Date.parse(to)) - Date.parse(from)) / 1000));
  const [h, m, s] = [Math.floor(seconds / 3600), Math.floor((seconds % 3600) / 60), seconds % 60];
  return h ? `${h}h ${String(m).padStart(2, '0')}m` : m ? `${m}m ${String(s).padStart(2, '0')}s` : `${s}s`;
}

/** The latest recorded point of each metric name of `run`, by name. */
export const latestMetrics = (run: CardTypes.RunSummary) => new Map(run.metrics.map((point) => [point.name, point]));
