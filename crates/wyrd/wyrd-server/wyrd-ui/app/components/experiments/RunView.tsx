/**
 * One Run's own page: a back link to the Run table, the Run's name, status
 * and times, a switcher to another listed Run on the same tab, then the
 * Overview, Metrics, Parameters, Artifacts, Plots, Hardware and Lineage tabs.
 * Only the active tab is mounted, so a hidden tab never reads. The overview
 * charts the first history page of the leading metrics in one bounded batch;
 * the Metrics tab reuses those pages and reads further ones.
 */
import type { CardTypes } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/contract';
import { cardLabel, parameterText } from 'wyrd-ai-ui/loaders';
import type { ExperimentTab, KnownRun } from '~/lib/experiment-host';
import { ArtifactsView } from './ArtifactsView';
import { HardwareView } from './HardwareView';
import { LineageView } from './LineageView';
import { LineChart } from './LineChart';
import { MetricsView } from './MetricsView';
import { historySeries, historySummary, runName, useMetricCurves, type MetricCache } from './metrics';
import { Loading, MoveLink, Num, ProblemState, Ref, Status, utc } from './parts';
import { ParametersView } from './ParametersView';
import { PlotsView } from './PlotsView';
import { elapsed, lastStep, metricNames } from './RunsView';
import type { ArtifactHref, RunContext, ViewProps } from './types';

export const RUN_TABS: readonly (readonly [ExperimentTab, string])[] = [
  ['overview', 'Overview'],
  ['metrics', 'Metrics'],
  ['parameters', 'Parameters'],
  ['artifacts', 'Artifacts'],
  ['plots', 'Plots'],
  ['hardware', 'Hardware'],
  ['lineage', 'Lineage'],
];

export interface RunViewProps extends ViewProps {
  readonly runId: string;
  /** The Run as loaded: its full record on tabs that show registered Cards or hardware, else its summary. */
  readonly run?: KnownRun;
  /** The refused read of this Run, when its read failed. */
  readonly problem?: Problem;
  /** Runs the switcher offers: the current table page, with this Run first when it is not on it. */
  readonly options: readonly CardTypes.RunSummary[];
  readonly metrics: MetricCache;
  readonly artifactHref: ArtifactHref;
  readonly onRefresh: () => void;
}

export function RunView(props: RunViewProps) {
  const { runId, run, problem, options, state, metrics, artifactHref, onRefresh } = props;
  const view: ViewProps = { href: props.href, go: props.go, experiment: props.experiment, state, executor: props.executor, refresh: props.refresh };
  const context: RunContext | undefined = run ? { run, set: [run] } : undefined;
  return (
    <article className="run-page" data-testid="run-page" data-run={runId}>
      <MoveLink nav={props} patch={{ run: undefined }} className="back" data-testid="back-to-runs">
        <span aria-hidden="true">←</span> All Runs
      </MoveLink>
      <header className="page-head">
        <div className="page-title">
          <h1>
            {run ? runName(run) : runId}
            {run && <Status status={run.status} />}
          </h1>
          {run && (
            <p className="page-meta">
              <span className="mono">{run.run_id}</span>
              <span>
                Started <span className="mono">{utc(run.started_at)}</span> UTC
              </span>
              <span>
                Duration <span className="num">{elapsed(run)}</span>
              </span>
            </p>
          )}
        </div>
        <div className="head-actions">
          {run?.status === 'running' && (
            <button type="button" className="btn" data-testid="refresh-run" onClick={onRefresh}>
              Refresh
            </button>
          )}
          {options.length > 1 && (
            <label className="field">
              Switch Run
              <select className="vsel" data-testid="run-pick" value={runId} onChange={(event) => props.go({ run: event.currentTarget.value })}>
                {options.map((option) => (
                  <option key={option.run_id} value={option.run_id}>
                    {runName(option)} · {option.status}
                  </option>
                ))}
              </select>
            </label>
          )}
        </div>
      </header>
      <nav className="tabs" aria-label="Run sections">
        {RUN_TABS.map(([tab, text]) => (
          <MoveLink key={tab} nav={props} patch={{ tab }} className="tab" data-tab={tab} aria-current={state.tab === tab ? 'page' : undefined}>
            {text}
          </MoveLink>
        ))}
      </nav>
      {problem ? (
        <ProblemState problem={problem} />
      ) : !context ? (
        <Loading what="the Run" />
      ) : (
        <RunTab tab={state.tab} view={view} context={context} artifactHref={artifactHref} metrics={metrics} onRefresh={onRefresh} />
      )}
    </article>
  );
}

function RunTab({ tab, view, context, artifactHref, metrics, onRefresh }: { tab: ExperimentTab; view: ViewProps; context: RunContext; artifactHref: ArtifactHref; metrics: MetricCache; onRefresh: () => void }) {
  switch (tab) {
    case 'overview':
      return <Overview key={context.run.run_id} view={view} run={context.run as CardTypes.RunRecord} metrics={metrics} />;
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

/** The Run at a glance: its training curves, latest metrics, parameters, linked Cards and provenance. */
function Overview({ view, run, metrics }: { view: ViewProps; run: CardTypes.RunRecord; metrics: MetricCache }) {
  const names = metricNames([run]);
  const curves = useMetricCurves(view.executor, metrics, [run], names, view.refresh);
  const latest = new Map(run.metrics.map((m) => [m.name, m]));
  const rest = names.filter((name) => !curves.names.includes(name));
  const parameters = Object.entries(run.parameters).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  return (
    <>
      <section className="section" aria-labelledby="results-h">
        <div className="section-head">
          <h2 id="results-h">Results</h2>
          {names.length > 0 && (
            <MoveLink nav={view} patch={{ tab: 'metrics' }}>
              Metric history
            </MoveLink>
          )}
        </div>
        {!names.length ? (
          <p className="note box" role="status" data-testid="overview-no-metrics">
            {runName(run)} has recorded no metric{run.status === 'running' ? ' yet' : ''}.
          </p>
        ) : curves.state.state === 'error' ? (
          <ProblemState problem={curves.state.problem} />
        ) : (
          <div className="chart-grid" data-testid="overview-curves">
            {curves.names.map((name) => {
              const history = curves.state.state === 'ready' ? curves.state.data[name]?.[0] : undefined;
              return (
                <article key={name} className="chart-card" data-metric={name}>
                  <header className="chart-head">
                    <h3 className="mono">{name}</h3>
                    <span className="result-value">
                      <Num value={latest.get(name)?.value} />
                    </span>
                    <span className="muted">step {latest.get(name)?.step ?? '—'}</span>
                  </header>
                  {!history ? (
                    <Loading what={name} />
                  ) : history.problem ? (
                    <ProblemState problem={history.problem} />
                  ) : (
                    <>
                      <LineChart series={historySeries([history], 'step')} xLabel="Step" yLabel={name} label={historySummary([history], name, 'step')} height={190} />
                      {history.cursor && <p className="note">First {history.points.length} points; the Metrics tab reads the rest.</p>}
                    </>
                  )}
                </article>
              );
            })}
          </div>
        )}
        {rest.length > 0 && (
          <dl className="kv panel" aria-label="Other latest metrics" data-testid="overview-more-metrics">
            {rest.map((name) => (
              <div key={name}>
                <dt className="mono">{name}</dt>
                <dd>
                  <Num value={latest.get(name)?.value} />
                </dd>
              </div>
            ))}
          </dl>
        )}
      </section>

      <div className="overview-grid">
        <section className="section" aria-labelledby="ov-params-h">
          <div className="section-head">
            <h2 id="ov-params-h">
              Parameters <span className="muted num">{parameters.length}</span>
            </h2>
            {parameters.length > 0 && (
              <MoveLink nav={view} patch={{ tab: 'parameters' }}>
                Search
              </MoveLink>
            )}
          </div>
          <dl className="kv panel" data-testid="overview-params">
            {parameters.map(([name, value]) => (
              <div key={name}>
                <dt className="mono">{name}</dt>
                <dd className="mono">{parameterText(value)}</dd>
              </div>
            ))}
            {!parameters.length && <p className="muted kv-empty">None recorded.</p>}
          </dl>
        </section>

        <section className="section" aria-labelledby="ov-cards-h">
          <div className="section-head">
            <h2 id="ov-cards-h">Linked Cards</h2>
            <MoveLink nav={view} patch={{ tab: 'lineage' }}>
              Lineage
            </MoveLink>
          </div>
          <ul className="link-list panel" data-testid="overview-cards">
            {run.cards.map(({ card }) => (
              <li key={cardLabel(card)}>
                <Ref card={card} />
              </li>
            ))}
            {!run.cards.length && <li className="muted">No Card linked.</li>}
          </ul>
        </section>

        <section className="section" aria-labelledby="ov-run-h">
          <h2 id="ov-run-h">Run</h2>
          <dl className="kv panel" data-testid="overview-run">
            <div>
              <dt>Run ID</dt>
              <dd className="mono">{run.run_id}</dd>
            </div>
            <div>
              <dt>Ended</dt>
              <dd className="mono">{run.ended_at ? `${utc(run.ended_at)} UTC` : 'Still running'}</dd>
            </div>
            <div>
              <dt>Last step</dt>
              <dd className="num">{lastStep(run) ?? '—'}</dd>
            </div>
            <div>
              <dt>Source</dt>
              <dd className="mono">{run.source?.commit ? `${run.source.commit.slice(0, 12)}${run.source.dirty ? ' (dirty)' : ''}` : 'Not recorded'}</dd>
            </div>
            <div>
              <dt>Hardware</dt>
              <dd>{run.hardware.enabled ? 'Recorded' : 'Not enabled'}</dd>
            </div>
            {run.description && (
              <div>
                <dt>Description</dt>
                <dd>{run.description}</dd>
              </div>
            )}
          </dl>
        </section>
      </div>
    </>
  );
}
