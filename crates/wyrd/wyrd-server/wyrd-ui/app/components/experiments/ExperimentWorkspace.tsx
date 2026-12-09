/**
 * The Experiment workspace: two labelled tab groups (the Experiment's Runs,
 * then the selected Run's Metrics, Parameters, Artifacts, Plots, Hardware and
 * Lineage), the scope line saying which one the page describes, and the
 * active view. Only the active view is mounted, so a hidden tab never reads.
 *
 * The workspace owns the Run listing page and the Run identities: one batch
 * reads whatever the current tab lacks (the listing page, and a `run` read
 * for the selected or compared Runs not yet known, as full records only for
 * the tabs that show registered Cards or hardware), and the Run cache keeps
 * them across tab switches. The metric cache likewise keeps each loaded
 * metric history, so the Runs and Metrics views share one read of it. Each
 * new batch aborts the one before it and a
 * superseded answer is discarded, so a late response never replaces the
 * current selection.
 */
import { useEffect, useMemo, useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { Problem, TrackingPage } from 'wyrd-ai-ui/contract';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import { latestRequest, RunCache, runQuery, type ExperimentTab } from '~/lib/experiment-host';
import { ArtifactsView } from './ArtifactsView';
import { HardwareView } from './HardwareView';
import { LineageView } from './LineageView';
import { MetricsView } from './MetricsView';
import { MetricCache, runName } from './metrics';
import { ParametersView } from './ParametersView';
import { Loading, MoveLink, ProblemState, Ref, Status } from './parts';
import { PlotsView } from './PlotsView';
import { RunsView } from './RunsView';
import type { ArtifactHref, ExperimentCard, ExperimentExecutor, ExperimentUrlState, Navigation, ReadState, RunContext, ViewProps } from './types';
import { requestProblem } from './useReads';
import './experiments.css';

export interface ExperimentWorkspaceProps extends Navigation {
  readonly experiment: ExperimentCard;
  readonly description?: string;
  readonly state: ExperimentUrlState;
  readonly executor: ExperimentExecutor;
  readonly artifactHref: ArtifactHref;
  /** Draw the Experiment's own title; off when the host page already shows it. */
  readonly title?: boolean;
}

const RUN_TABS: readonly (readonly [ExperimentTab, string])[] = [
  ['metrics', 'Metrics'],
  ['parameters', 'Parameters'],
  ['artifacts', 'Artifacts'],
  ['plots', 'Plots'],
  ['hardware', 'Hardware'],
  ['lineage', 'Lineage'],
];
/** Tabs whose content includes the compared Runs. */
const COMPARABLE: readonly ExperimentTab[] = ['runs', 'metrics', 'parameters'];
/** Tabs that show what only a full Run record carries: registered Cards and hardware state. */
const RECORDS: readonly ExperimentTab[] = ['runs', 'hardware', 'lineage'];

type Page = TrackingPage<CardTypes.RunSummary>;

const lastStep = (run: CardTypes.RunSummary) => (run.metrics.length ? Math.max(...run.metrics.map((m) => m.step)) : undefined);

export function ExperimentWorkspace(props: ExperimentWorkspaceProps) {
  const { experiment, description, state, executor, artifactHref, title = true } = props;
  const nav: Navigation = { href: props.href, go: props.go };
  const cache = useMemo(() => new RunCache(), [experiment.uid]);
  const metrics = useMemo(() => new MetricCache(), [experiment.uid]);
  const guard = useMemo(() => latestRequest(), []);
  const [refresh, setRefresh] = useState(0);
  /** Bumped whenever the cache learns a Run, so the render reads it. */
  const [, setLearned] = useState(0);
  const [page, setPage] = useState<{ key: string; value: ReadState<Page> }>();
  const [refused, setRefused] = useState<Readonly<Record<string, Problem>>>({});

  const query = runQuery(state, experiment);
  const pageKey = `${refresh}:${JSON.stringify(query)}`;
  const listing: ReadState<Page> = page?.key === pageKey ? page.value : { state: 'loading' };
  const selectedId = state.run ?? (listing.state === 'ready' ? listing.data.items[0]?.run_id : undefined);
  const records = RECORDS.includes(state.tab);
  const ids = selectedId ? [selectedId, ...(COMPARABLE.includes(state.tab) ? state.cmp : [])] : [];
  /** Summaries arrive with the listing, so a summary-only tab waits for it before reading any Run. */
  const runReads = records || listing.state !== 'loading' ? cache.missing(ids, records).filter((read) => read.read === 'run' && !refused[read.run_id]) : [];
  const reads: ExperimentRead[] = [...(page?.key === pageKey ? [] : [{ read: 'runs' as const, query: query as Record<string, unknown> }]), ...runReads];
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

  const pick = (id: string) => (records ? cache.record(id) : cache.run(id));
  const selected = selectedId ? pick(selectedId) : undefined;
  const compared = ids.slice(1).map(pick);
  const problem = ids.map((id) => refused[id]).find(Boolean);
  const context: RunContext | undefined = selected && compared.every(Boolean) ? { run: selected, set: [selected, ...(compared as CardTypes.RunSummary[])] } : undefined;
  const known = selectedId ? cache.run(selectedId) : undefined;
  const view: ViewProps = { ...nav, experiment, state, executor, refresh };
  const runs = listing.state === 'ready' ? listing.data.items : [];
  const options = known && !runs.some((run) => run.run_id === known.run_id) ? [known, ...runs] : runs;
  const live = runs.find((run) => run.status === 'running');

  return (
    <div className="wx" data-testid="experiment-workspace">
      {title && (
        <header className="xhead">
          <div className="xtitle">
            <div className="xname">
              <h1>{experiment.name}</h1>
              <span className="kt">Experiment</span>
              <span className="mono small" data-testid="exp-version">
                {experiment.name}@{experiment.version}
              </span>
            </div>
            {description && <p className="desc">{description}</p>}
          </div>
        </header>
      )}
      <dl className="facts" data-testid="facts">
        <div>
          <dt>Exact version</dt>
          <dd>
            <span className="mono">{experiment.version}</span>
            <span className="why mono">{experiment.uid}</span>
          </dd>
        </div>
        <div>
          <dt>Runs</dt>
          <dd>
            <span data-testid="run-count">{listing.state === 'ready' ? `${runs.length}${listing.data.next_cursor ? '+' : ''}` : '…'}</span>
            <span className="why">{listing.state === 'ready' && listing.data.next_cursor ? 'on this page; more pages follow' : 'in this listing'}</span>
          </dd>
        </div>
        <div>
          <dt>Current run</dt>
          <dd>
            {live ? (
              <>
                <MoveLink nav={nav} patch={{ tab: 'metrics', run: live.run_id }} data-testid="current-run">
                  {runName(live)}
                </MoveLink>
                <span className="why mono">step {lastStep(live) ?? '—'}</span>
              </>
            ) : (
              <span className="muted">None running on this page</span>
            )}
          </dd>
        </div>
      </dl>

      <nav className="scopes" aria-label="Experiment views">
        <div className="scope-group">
          <span className="h">Experiment · all runs</span>
          <div className="tabs">
            <MoveLink nav={nav} patch={{ tab: 'runs' }} className="tab" data-tab="runs" aria-current={state.tab === 'runs' ? 'page' : undefined}>
              Runs
            </MoveLink>
          </div>
        </div>
        <div className="scope-group run">
          <label className="h" htmlFor="run-pick">
            Selected run
            <select id="run-pick" className="vsel" data-testid="run-pick" value={selectedId ?? ''} disabled={!options.length} onChange={(event) => props.go({ run: event.currentTarget.value })}>
              {options.map((run) => (
                <option key={run.run_id} value={run.run_id}>
                  {runName(run)} · {run.status}
                </option>
              ))}
            </select>
          </label>
          <div className="tabs">
            {RUN_TABS.map(([tab, text]) => (
              <MoveLink key={tab} nav={nav} patch={{ tab }} className="tab" data-tab={tab} aria-current={state.tab === tab ? 'page' : undefined}>
                {text}
              </MoveLink>
            ))}
          </div>
        </div>
      </nav>

      <p className="scope-line" data-testid="scope">
        {state.tab === 'runs' ? (
          <>
            <b>Experiment scope.</b> Every run recorded under <span className="mono small">{experiment.name}@{experiment.version}</span>. Choosing a run sets the selected run that the run tabs describe.
          </>
        ) : known ? (
          <>
            <b>Run scope.</b> {runName(known)} <span className="mono small muted">{known.run_id}</span> <Status status={known.status} />
            <span className="mono small">step {lastStep(known) ?? '—'}</span>
            {state.cmp.length > 0 && !COMPARABLE.includes(state.tab) && <span className="muted small">Comparison ({state.cmp.length}) applies to Runs, Metrics and Parameters.</span>}
          </>
        ) : (
          <b>Run scope.</b>
        )}
        {state.cmp.length > 0 && COMPARABLE.includes(state.tab) && (
          <>
            <span className="muted small">compared with</span>
            {state.cmp.map((id) => {
              const run = cache.run(id);
              const name = run ? runName(run) : id;
              return (
                <span key={id} className="chip" data-cmp={id}>
                  {name}
                  <MoveLink nav={nav} patch={{ cmp: state.cmp.filter((c) => c !== id) }} aria-label={`Remove ${name} from comparison`}>
                    ✕
                  </MoveLink>
                </span>
              );
            })}
          </>
        )}
        {known?.status === 'running' && (
          <button type="button" className="btn btn-sm" data-testid="refresh-run" onClick={onRefresh}>
            Refresh
          </button>
        )}
      </p>

      {state.tab === 'runs' ? (
        <RunsView {...view} page={listing} context={context as RunContext<CardTypes.RunRecord> | undefined} selectedId={selectedId} metrics={metrics} />
      ) : problem ? (
        <ProblemState problem={problem} />
      ) : !selectedId ? (
        listing.state === 'loading' ? (
          <Loading what="Runs" />
        ) : listing.state === 'error' ? (
          <ProblemState problem={listing.problem} />
        ) : (
          <div className="state" role="status" data-state="no-runs">
            <b>No run recorded</b>
            <p>
              Nothing is recorded under <Ref card={experiment} /> yet, so there is no run to describe.
            </p>
          </div>
        )
      ) : !context ? (
        <Loading what="the selected run" />
      ) : (
        <RunTab tab={state.tab} view={view} context={context} artifactHref={artifactHref} metrics={metrics} onRefresh={onRefresh} />
      )}
    </div>
  );
}

function RunTab({ tab, view, context, artifactHref, metrics, onRefresh }: { tab: ExperimentTab; view: ViewProps; context: RunContext; artifactHref: ArtifactHref; metrics: MetricCache; onRefresh: () => void }) {
  switch (tab) {
    case 'metrics':
      return <MetricsView {...view} context={context} metrics={metrics} onRefresh={onRefresh} />;
    case 'parameters':
      return <ParametersView context={context} />;
    case 'artifacts':
      return <ArtifactsView key={context.run.run_id} {...view} context={context} artifactHref={artifactHref} />;
    case 'plots':
      return <PlotsView key={context.run.run_id} {...view} context={context} artifactHref={artifactHref} />;
    case 'hardware':
      return <HardwareView key={context.run.run_id} {...view} context={context as RunContext<CardTypes.RunRecord>} />;
    default:
      return <LineageView key={context.run.run_id} {...view} context={context as RunContext<CardTypes.RunRecord>} />;
  }
}
