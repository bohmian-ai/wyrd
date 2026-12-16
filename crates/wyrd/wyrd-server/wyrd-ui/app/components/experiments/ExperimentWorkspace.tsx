/**
 * The Experiment workspace: the Experiment's Run table, one Run's own page,
 * or a comparison of two or three Runs, as the URL state names. Only the
 * shown page is mounted, so nothing hidden reads.
 *
 * The workspace owns the Run listing page, the Run identities and the
 * selection for comparison: one batch reads whatever the shown page lacks
 * (the listing page for the table and the Run switcher, and a `run` read for
 * the shown or compared Runs not yet known, as full records only where the
 * page shows registered Cards or hardware), and the Run cache keeps them
 * across pages. The metric cache likewise keeps each loaded metric history,
 * so the overview, comparison and Metrics tab share one read of it. Each new
 * batch aborts the one before it and a superseded answer is discarded, so a
 * late response never replaces the current page. The selection lives here,
 * not in the URL, so it survives paging and filtering the table until the
 * reader compares or clears it.
 */
import { useEffect, useMemo, useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { Problem, TrackingPage } from 'wyrd-ai-ui/contract';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import { experimentPage, latestRequest, RunCache, runQuery, type ExperimentTab } from '~/lib/experiment-host';
import { CompareView } from './CompareView';
import { MetricCache, runName } from './metrics';
import { RunsView } from './RunsView';
import { RunView } from './RunView';
import type { ArtifactHref, ExperimentCard, ExperimentExecutor, ExperimentUrlState, Navigation, ReadState, ViewProps } from './types';
import { requestProblem } from './useReads';
import './experiments.css';

export interface ExperimentWorkspaceProps extends Navigation {
  readonly experiment: ExperimentCard;
  /** The principal the host's reads now answer as. */
  readonly viewer?: string;
  readonly state: ExperimentUrlState;
  readonly executor: ExperimentExecutor;
  readonly artifactHref: ArtifactHref;
  /** Told the Run this page shows once it has loaded, by id and name, and null when none has; the host's Recent admits only a loaded Run. */
  readonly onRunOpened?: (run: { readonly run: string; readonly label: string } | null) => void;
}

/** Run tabs that show what only a full Run record carries: registered Cards and hardware state. */
const RECORDS: readonly ExperimentTab[] = ['overview', 'hardware', 'lineage'];

type Page = TrackingPage<CardTypes.RunSummary>;

/**
 * Each Experiment version, as each viewer, gets its own workspace: its
 * caches, listing, selection, refusals and in-flight reads never carry over
 * to another version or viewer, and an answer still pending for the previous
 * one is aborted and discarded.
 */
export function ExperimentWorkspace(props: ExperimentWorkspaceProps) {
  return <Workspace key={JSON.stringify([props.experiment.uid, props.viewer])} {...props} />;
}

function Workspace(props: ExperimentWorkspaceProps) {
  const { experiment, state, executor, artifactHref } = props;
  const cache = useMemo(() => new RunCache(), []);
  const metrics = useMemo(() => new MetricCache(), []);
  const guard = useMemo(() => latestRequest(), []);
  const [refresh, setRefresh] = useState(0);
  /** Bumped whenever the cache learns a Run, so the render reads it. */
  const [, setLearned] = useState(0);
  const [page, setPage] = useState<{ key: string; value: ReadState<Page> }>();
  const [refused, setRefused] = useState<Readonly<Record<string, Problem>>>({});
  const [selected, setSelected] = useState<readonly string[]>(() => state.cmp);

  const shown = experimentPage(state);
  const query = runQuery(state, experiment);
  const pageKey = `${refresh}:${JSON.stringify(query)}`;
  /** A comparison needs no table page; the table and the Run switcher do. */
  const wantsListing = shown !== 'compare';
  const listing: ReadState<Page> = page?.key === pageKey ? page.value : { state: 'loading' };
  const ids = shown === 'run' && state.run ? [state.run] : shown === 'compare' ? state.cmp : [];
  const records = shown === 'compare' || (shown === 'run' && RECORDS.includes(state.tab));
  /** Summaries arrive with the listing, so a summary-only tab waits for it before reading its Run. */
  const runReads = records || listing.state !== 'loading' || !wantsListing ? cache.missing(ids, records).filter((read) => read.read === 'run' && !refused[read.run_id]) : [];
  const reads: ExperimentRead[] = [...(wantsListing && page?.key !== pageKey ? [{ read: 'runs' as const, query: query as Record<string, unknown> }] : []), ...runReads];
  const plan = JSON.stringify(reads);

  useEffect(() => {
    if (!reads.length) return;
    const batch = reads;
    const key = pageKey;
    guard.run((signal) => executor(batch, signal)).then(
      (result) => {
        if (!result.current) return;
        const problems: Record<string, Problem> = {};
        batch.forEach((read, index) => {
          const answer = result.value[index];
          if (read.read === 'runs') {
            if (answer?.ok) cache.remember((answer.data as Page).items);
            setPage({ key, value: answer?.ok ? { state: 'ready', data: answer.data as Page } : { state: 'error', problem: answer?.problem ?? requestProblem(undefined) } });
          } else if (read.read === 'run') {
            if (answer?.ok) cache.remember([answer.data as CardTypes.RunRecord]);
            else problems[read.run_id] = answer?.problem ?? requestProblem(undefined);
          }
        });
        if (Object.keys(problems).length) setRefused((current) => ({ ...current, ...problems }));
        setLearned((n) => n + 1);
      },
      (cause: unknown) => {
        const problem = requestProblem(cause);
        if (batch.some((read) => read.read === 'runs')) setPage({ key, value: { state: 'error', problem } });
        setRefused((current) => ({ ...current, ...Object.fromEntries(batch.flatMap((read) => (read.read === 'run' ? [[read.run_id, problem]] : []))) }));
      },
    );
    return () => guard.cancel();
    // `plan` is the batch's identity: `reads` changes only with it.
  }, [plan, executor, guard, cache]);

  function onRefresh() {
    cache.clear();
    metrics.clear();
    setRefused({});
    setRefresh((n) => n + 1);
  }

  const view: ViewProps = { href: props.href, go: props.go, experiment, state, executor, refresh };
  const problem = ids.map((id) => refused[id]).find(Boolean);

  /** The shown Run, once read and not refused. */
  const openedRun = shown === 'run' && state.run && !refused[state.run] ? cache.run(state.run) : undefined;
  const openedLabel = openedRun ? runName(openedRun) : undefined;
  const { onRunOpened } = props;
  useEffect(() => {
    onRunOpened?.(openedRun && openedLabel ? { run: openedRun.run_id, label: openedLabel } : null);
    // Leaving the page withdraws the report, so a Run never outlives the workspace that read it.
    return () => onRunOpened?.(null);
  }, [onRunOpened, openedRun?.run_id, openedLabel]);

  let body;
  if (shown === 'table') {
    body = <RunsView href={props.href} go={props.go} state={state} page={listing} selected={selected} onSelect={setSelected} onRefresh={onRefresh} />;
  } else if (shown === 'run' && state.run) {
    const run = records ? cache.record(state.run) : cache.run(state.run);
    const known = cache.run(state.run);
    const listed = listing.state === 'ready' ? listing.data.items : [];
    const options = known && !listed.some((r) => r.run_id === known.run_id) ? [known, ...listed] : listed;
    body = <RunView {...view} runId={state.run} run={run} problem={problem} options={options} metrics={metrics} artifactHref={artifactHref} onRefresh={onRefresh} />;
  } else {
    const loaded = state.cmp.map((id) => cache.record(id));
    const runs = loaded.every(Boolean) ? (loaded as CardTypes.RunRecord[]) : undefined;
    body = <CompareView {...view} runs={runs} problem={problem} metrics={metrics} onRefresh={onRefresh} />;
  }

  return (
    <div className="wx" data-testid="experiment-workspace" data-page={shown}>
      {body}
    </div>
  );
}
