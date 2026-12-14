/**
 * The comparison page of two or three Runs, addressable by their ids: what
 * differs among them, their training curves on one step or elapsed-time
 * axis, each metric's latest value with its difference from the first Run,
 * their parameters, and the exact Cards and source each Run recorded. The
 * curves are the first history page of the leading metrics, read in one
 * bounded batch; nothing is interpolated or aligned beyond recorded points.
 */
import { useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/contract';
import { cardLabel, parameterText } from 'wyrd-ai-ui/loaders';
import { MAX_COMPARED, MIN_COMPARED, parameterRows } from '~/lib/experiment-host';
import { LineChart } from './LineChart';
import { historySeries, historySummary, runName, useMetricCurves, type MetricCache } from './metrics';
import { duration, Loading, MoveLink, Num, ProblemState, Status } from './parts';
import { metricNames } from './RunsView';
import type { ViewProps } from './types';

export interface CompareViewProps extends ViewProps {
  /** The compared Runs' full records once every one is loaded. */
  readonly runs?: readonly CardTypes.RunRecord[];
  /** The refused read of a compared Run, when one failed. */
  readonly problem?: Problem;
  readonly metrics: MetricCache;
  readonly onRefresh: () => void;
}

/** Identity rows of a comparison: each exact Card reference kind and name, and the source commit, per Run. */
function identityRows(set: readonly CardTypes.RunRecord[]): [string, string[]][] {
  const names = [...new Set(set.flatMap((run) => run.cards.map(({ card }) => `${card.kind} ${card.name}`)))].sort();
  return [
    ['Experiment', set.map((run) => cardLabel(run.experiment_ref))],
    ...names.map((name): [string, string[]] => [name, set.map((run) => run.cards.filter(({ card }) => `${card.kind} ${card.name}` === name).map(({ card }) => card.version).join(', ') || 'Not recorded')]),
    ['Source commit', set.map((run) => (run.source?.commit ? `${run.source.commit.slice(0, 12)}${run.source.dirty ? ' (dirty)' : ''}` : 'Not recorded'))],
  ];
}

export function CompareView(props: CompareViewProps) {
  const { runs, problem, state, metrics, onRefresh } = props;
  const back = (
    <MoveLink nav={props} patch={{ cmp: [] }} className="back" data-testid="back-to-runs">
      <span aria-hidden="true">←</span> All Runs
    </MoveLink>
  );
  if (state.cmp.length < MIN_COMPARED)
    return (
      <article className="run-page" data-testid="compare-page">
        {back}
        <div className="state" role="status" data-state="compare-invalid">
          <b>Choose two or three Runs to compare</b>
          <p>Select them in the Run table, then choose Compare.</p>
        </div>
      </article>
    );
  return (
    <article className="run-page" data-testid="compare-page">
      {back}
      <header className="page-head">
        <div className="page-title">
          <h1>Compare Runs</h1>
          <p className="page-meta">
            <span>
              {state.cmp.length} of at most {MAX_COMPARED} Runs
            </span>
          </p>
        </div>
        {runs?.some((run) => run.status === 'running') && (
          <div className="head-actions">
            <button type="button" className="btn" data-testid="refresh-compare" onClick={onRefresh}>
              Refresh
            </button>
          </div>
        )}
      </header>
      {problem ? <ProblemState problem={problem} /> : !runs ? <Loading what="the compared Runs" /> : <Comparison {...props} runs={runs} metrics={metrics} />}
    </article>
  );
}

function Comparison(props: CompareViewProps & { runs: readonly CardTypes.RunRecord[] }) {
  const { runs, state, executor, refresh, metrics } = props;
  const [allParams, setAllParams] = useState(false);
  const names = metricNames(runs);
  const curves = useMetricCurves(executor, metrics, runs, names, refresh);
  const params = parameterRows(runs, false);
  const differing = params.filter((row) => row.differs);
  const identity = identityRows(runs);
  const changed = identity.filter(([, values]) => new Set(values).size > 1);
  const [base] = runs;
  const latest = runs.map((run) => new Map(run.metrics.map((m) => [m.name, m.value])));
  const shownParams = allParams ? params : differing;

  return (
    <>
      <ul className="run-legend" aria-label="Compared Runs" data-testid="compared">
        {runs.map((run) => (
          <li key={run.run_id} data-cmp={run.run_id}>
            <MoveLink nav={props} patch={{ run: run.run_id, cmp: [] }} className="run-chip">
              <span className="row-title">{runName(run)}</span>
              <Status status={run.status} />
            </MoveLink>
          </li>
        ))}
      </ul>

      <dl className="changes panel" aria-label="What differs between these Runs" data-testid="differs">
        <div>
          <dt>Differs</dt>
          <dd>
            {differing.map((row) => (
              <span key={row.name} className="tag mono">
                {row.name}
              </span>
            ))}
            {changed.map(([name]) => (
              <span key={name} className="tag">
                {name}
              </span>
            ))}
            {!differing.length && !changed.length && <span className="muted">No parameter, linked Card or source differs.</span>}
          </dd>
        </div>
        {params.length > differing.length && (
          <div>
            <dt>Shared</dt>
            <dd className="muted">
              {params.length - differing.length} of {params.length} parameters
            </dd>
          </div>
        )}
      </dl>

      {names.length > 0 && (
        <section className="section" aria-labelledby="cmp-curves-h">
          <div className="section-head">
            <h2 id="cmp-curves-h">Metrics over training</h2>
            <div className="segs" role="group" aria-label="X axis">
              <MoveLink nav={props} patch={{ x: 'step' }} className="seg" aria-current={state.x === 'step' ? 'page' : undefined}>
                Step
              </MoveLink>
              <MoveLink nav={props} patch={{ x: 'time' }} className="seg" aria-current={state.x === 'time' ? 'page' : undefined}>
                Elapsed time
              </MoveLink>
            </div>
            {curves.names.length < names.length && (
              <span className="muted section-note">
                Curves for the first {curves.names.length} of {names.length} metrics; every latest value is below.
              </span>
            )}
          </div>
          {curves.state.state === 'error' ? (
            <ProblemState problem={curves.state.problem} />
          ) : (
            <div className="chart-grid" data-testid="compare-curves">
              {curves.names.map((name) => {
                const histories = curves.state.state === 'ready' ? curves.state.data[name] : undefined;
                return (
                  <article key={name} className="chart-card" data-metric={name}>
                    <header className="chart-head">
                      <h3 className="mono">{name}</h3>
                    </header>
                    {!histories ? (
                      <Loading what={name} />
                    ) : (
                      <>
                        {histories.map((history) => history.problem && <ProblemState key={history.run.run_id} problem={history.problem} />)}
                        <LineChart
                          series={historySeries(histories, state.x)}
                          xLabel={state.x === 'time' ? 'Minutes since each Run started' : 'Step'}
                          yLabel={name}
                          label={historySummary(histories, name, state.x)}
                          xText={(x) => (state.x === 'time' ? `Elapsed ${duration(x * 60)}` : `Step ${x}`)}
                          height={220}
                        />
                        {histories.some((history) => history.cursor) && <p className="note">First page of each Run’s history; a Run’s Metrics tab reads the rest.</p>}
                      </>
                    )}
                  </article>
                );
              })}
            </div>
          )}
        </section>
      )}

      <div className="compare-grid">
        <section className="section" aria-labelledby="cmp-latest-h">
          <div className="section-head">
            <h2 id="cmp-latest-h">Latest metric values</h2>
            <span className="muted section-note">Δ is the difference from {runName(base)}</span>
          </div>
          <div className="panel">
            <div className="scroll" tabIndex={0} role="region" aria-label="Latest metric values">
              <table className="outs" data-testid="cmp-metrics">
                <thead>
                  <tr>
                    <th scope="col">Metric</th>
                    {runs.map((run) => (
                      <th key={run.run_id} scope="col" className="num">
                        {runName(run)}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {names.map((name) => (
                    <tr key={name}>
                      <th scope="row" className="mono">
                        {name}
                      </th>
                      {runs.map((run, index) => {
                        const value = latest[index].get(name);
                        const from = latest[0].get(name);
                        const delta = index > 0 && value !== undefined && from !== undefined ? value - from : undefined;
                        return (
                          <td key={run.run_id} className="num">
                            <Num value={value} />
                            {delta !== undefined && (
                              <span className="delta" title={`Difference from ${runName(base)}: ${delta}`}>
                                Δ {delta === 0 ? '0' : `${delta > 0 ? '+' : '−'}${Number(Math.abs(delta).toPrecision(4))}`}
                              </span>
                            )}
                          </td>
                        );
                      })}
                    </tr>
                  ))}
                  {!names.length && (
                    <tr>
                      <td colSpan={runs.length + 1} className="empty-cell">
                        These Runs recorded no metric.
                      </td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
          </div>
        </section>

        <section className="section" aria-labelledby="cmp-params-h">
          <div className="section-head">
            <h2 id="cmp-params-h">Parameters</h2>
            <div className="segs" role="group" aria-label="Parameters shown">
              <button type="button" className="seg" aria-pressed={!allParams} data-testid="params-diff" onClick={() => setAllParams(false)}>
                Differences · {differing.length}
              </button>
              <button type="button" className="seg" aria-pressed={allParams} data-testid="params-all" onClick={() => setAllParams(true)}>
                All · {params.length}
              </button>
            </div>
          </div>
          <div className="panel">
            <div className="scroll" tabIndex={0} role="region" aria-label="Parameters">
              <table className="outs" data-testid="cmp-params">
                <thead>
                  <tr>
                    <th scope="col">Parameter</th>
                    {runs.map((run) => (
                      <th key={run.run_id} scope="col" className="num">
                        {runName(run)}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {shownParams.map((row) => (
                    <tr key={row.name} data-differs={row.differs}>
                      <th scope="row">
                        <span className="mono">{row.name}</span>
                        {allParams && row.differs && <span className="tag">differs</span>}
                      </th>
                      {row.values.map((value, index) => (
                        <td key={index} className="num">
                          {parameterText(value)}
                        </td>
                      ))}
                    </tr>
                  ))}
                  {!shownParams.length && (
                    <tr>
                      <td colSpan={runs.length + 1} className="empty-cell">
                        {params.length ? 'These Runs share every parameter value.' : 'These Runs recorded no parameters.'}
                      </td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
          </div>
        </section>
      </div>

      <section className="section" aria-labelledby="cmp-identity-h">
        <h2 id="cmp-identity-h">Inputs, outputs and source</h2>
        <div className="panel">
          <div className="scroll" tabIndex={0} role="region" aria-label="Inputs, outputs and source">
            <table className="outs" data-testid="cmp-identity">
              <thead>
                <tr>
                  <th scope="col">Identity</th>
                  {runs.map((run) => (
                    <th key={run.run_id} scope="col">
                      {runName(run)}
                    </th>
                  ))}
                  <th scope="col">Across Runs</th>
                </tr>
              </thead>
              <tbody>
                {identity.map(([name, values]) => (
                  <tr key={name}>
                    <th scope="row">{name}</th>
                    {values.map((value, index) => (
                      <td key={index} className="mono">
                        {value}
                      </td>
                    ))}
                    <td>
                      <span className="tag">{new Set(values).size === 1 ? '= same' : '≠ differs'}</span>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
        <p className="note">Identical inputs make the metric curves comparable; they do not make one Run’s evidence apply to another Run’s Model.</p>
      </section>
    </>
  );
}
