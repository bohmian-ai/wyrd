/**
 * The selected Run's metrics: the latest value of each recorded name, and one
 * name's history by step or elapsed time, as a chart or a table, overlaid with
 * the compared Runs. A Run still running gains points only when the reader
 * refreshes; nothing here invents a point or a completeness status.
 */
import { useState } from 'react';
import { LineChart } from './LineChart';
import { historySeries, historySummary, runName, useMetricHistories, type MetricCache, type RunHistory } from './metrics';
import { duration, Loading, MoveLink, ProblemState, utc } from './parts';
import { metricNames } from './RunsView';
import type { RunContext, ViewProps } from './types';

/** History table rows one table page shows. */
const TABLE_ROWS = 12;

/** Display precision: four significant digits, or four fraction digits when that keeps more of the value. */
const SHORT = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 4, maximumFractionDigits: 4, roundingPriority: 'morePrecision' });

/** A recorded value at readable precision; the tooltip and screen readers get the value exactly as recorded. */
function Value({ value }: { value: number }) {
  const full = String(value);
  const short = SHORT.format(value);
  if (short === full) return <>{full}</>;
  return (
    <span title={full}>
      <span aria-hidden="true">{short}</span>
      <span className="sr-only">{full}</span>
    </span>
  );
}

export interface MetricsViewProps extends ViewProps {
  readonly context: RunContext;
  /** The workspace's loaded metric histories, shared with the Runs view. */
  readonly metrics: MetricCache;
  /** Ask for fresh reads of the Run and its history. */
  readonly onRefresh: () => void;
}

export function MetricsView(props: MetricsViewProps) {
  const { context, state, executor, refresh, metrics, onRefresh } = props;
  const { run, set } = context;
  const names = metricNames([run]);
  const metric = state.metric ?? names[0];
  const histories = useMetricHistories(executor, metrics, set, metric, refresh);
  const loaded = histories.state;
  const running = set.filter((r) => r.status === 'running');
  const latest = new Map(run.metrics.map((m) => [m.name, m]));
  return (
    <div className="cols left">
      <section className="panel" aria-labelledby="ml-h">
        <header className="panel-bar">
          <h2 id="ml-h" className="ph">
            Metrics
          </h2>
          <span className="muted small">latest per name · {runName(run)}</span>
        </header>
        {names.length ? (
          <div className="scroll" tabIndex={0} role="region" aria-label="Latest metric values">
            <table className="outs" data-testid="metric-list">
              <thead>
                <tr>
                  <th scope="col">Name</th>
                  <th scope="col" className="num">
                    Latest
                  </th>
                  <th scope="col" className="num">
                    Step
                  </th>
                </tr>
              </thead>
              <tbody>
                {names.map((name) => {
                  const point = latest.get(name);
                  return (
                    <tr key={name} aria-selected={name === metric}>
                      <td>
                        <MoveLink nav={props} patch={{ metric: name }} aria-current={name === metric ? 'true' : undefined} className="block max-w-[9rem] truncate" title={name}>
                          {name}
                        </MoveLink>
                      </td>
                      <td className="num">{point && <Value value={point.value} />}</td>
                      <td className="num">{point?.step}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        ) : (
          <p className="note box pad-m" role="status" data-testid="metrics-empty">
            {runName(run)} has recorded no metric{run.status === 'running' ? ' yet' : ''}.
          </p>
        )}
        <p className="foot muted small">While a run is active its history is incremental: refresh to read points recorded since.</p>
      </section>

      <section className="panel" aria-labelledby="mf-h">
        <header className="panel-bar">
          <h2 id="mf-h" className="ph mono min-w-0 truncate" title={metric}>
            {metric ?? 'No metric'}
          </h2>
          <div className="segs" role="group" aria-label="X axis">
            <MoveLink nav={props} patch={{ x: 'step' }} className="seg" aria-current={state.x === 'step' ? 'page' : undefined}>
              Step
            </MoveLink>
            <MoveLink nav={props} patch={{ x: 'time' }} className="seg" aria-current={state.x === 'time' ? 'page' : undefined}>
              Elapsed time
            </MoveLink>
          </div>
          <div className="segs" role="group" aria-label="View">
            <MoveLink nav={props} patch={{ mv: 'chart' }} className="seg" aria-current={state.mv === 'chart' ? 'page' : undefined}>
              Chart
            </MoveLink>
            <MoveLink nav={props} patch={{ mv: 'table' }} className="seg" aria-current={state.mv === 'table' ? 'page' : undefined}>
              Table
            </MoveLink>
          </div>
          <span className="grow" />
          {running.length ? (
            <>
              <span className="muted small" data-testid="live-status">
                {running.map(runName).join(', ')} still running
              </span>
              <button type="button" className="btn btn-sm" data-testid="refresh" onClick={onRefresh}>
                Refresh
              </button>
            </>
          ) : (
            <span className="muted small" data-testid="live-status">
              No running run in view · history is final
            </span>
          )}
        </header>
        {!metric ? null : loaded.state === 'loading' ? (
          <Loading what={metric} />
        ) : loaded.state === 'error' ? (
          <ProblemState problem={loaded.problem} />
        ) : (
          <>
            {loaded.data.map((history) => history.problem && <ProblemState key={history.run.run_id} problem={history.problem} />)}
            {state.mv === 'table' ? (
              <HistoryTable histories={loaded.data} metric={metric} />
            ) : (
              <figure className="fig" data-testid="metric-chart">
                <LineChart
                  series={historySeries(loaded.data, state.x)}
                  xLabel={state.x === 'time' ? 'Minutes since each run started' : 'Step'}
                  yLabel={metric}
                  label={historySummary(loaded.data, metric, state.x)}
                  xText={(x) => (state.x === 'time' ? `Elapsed ${duration(x * 60)}` : `Step ${x}`)}
                />
              </figure>
            )}
            {(histories.loadMore || histories.moreProblem) && (
              <div className="foot pager">
                {histories.loadMore && (
                  <button type="button" className="btn btn-sm" data-testid="metric-more" disabled={histories.loadingMore} onClick={histories.loadMore}>
                    {histories.loadingMore ? 'Reading…' : 'Load more points'}
                  </button>
                )}
                <span className="muted small">Each run’s history is read in pages in step order; later points are not shown until read.</span>
                {histories.moreProblem && <ProblemState problem={histories.moreProblem} />}
              </div>
            )}
          </>
        )}
      </section>
    </div>
  );
}

/** The loaded history, newest step first, paged in place; a Run with no point at a step reads "not recorded". */
function HistoryTable({ histories, metric }: { histories: readonly RunHistory[]; metric: string }) {
  const [page, setPage] = useState(0);
  const [selected] = histories;
  const steps = [...new Set(histories.flatMap((h) => h.points.map((p) => p.step)))].sort((a, b) => b - a);
  const pages = Math.max(1, Math.ceil(steps.length / TABLE_ROWS));
  const at = Math.min(page, pages - 1);
  const values = histories.map((h) => new Map(h.points.map((p) => [p.step, p])));
  return (
    <>
      <div className="scroll" tabIndex={0} role="region" aria-label={`${metric} history table`}>
        <table className="outs" data-testid="metric-table">
          <thead>
            <tr>
              <th scope="col" className="num">
                Step
              </th>
              <th scope="col">Observed (UTC) · {runName(selected.run)}</th>
              {histories.map((h) => (
                <th key={h.run.run_id} scope="col" className="num">
                  {runName(h.run)}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {steps.slice(at * TABLE_ROWS, (at + 1) * TABLE_ROWS).map((step) => (
              <tr key={step}>
                <td className="num">{step}</td>
                <td>{values[0].has(step) ? utc(values[0].get(step)!.timestamp) : 'not recorded'}</td>
                {values.map((byStep, index) => (
                  <td key={index} className="num">
                    {byStep.has(step) ? <Value value={byStep.get(step)!.value} /> : 'not recorded'}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <nav className="foot pager" aria-label="Metric history pages">
        <button type="button" className="btn btn-sm" disabled={at === 0} onClick={() => setPage(at - 1)}>
          Newer
        </button>
        <span className="muted small">
          {at + 1} of {pages}
        </span>
        <button type="button" className="btn btn-sm" disabled={at >= pages - 1} onClick={() => setPage(at + 1)}>
          Older
        </button>
      </nav>
    </>
  );
}
