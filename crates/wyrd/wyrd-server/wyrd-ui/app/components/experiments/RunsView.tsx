/**
 * Experiment scope: one server page of the Experiment's Runs, in the owner's
 * order under its filter, the selected Run's summary, and the comparison of
 * up to two other Runs with it. A row click or Enter/Space on a focused row
 * selects it; the comparison checkbox and the row's links keep their own
 * actions. Nothing is sorted or filtered here: the status filter, sort and
 * page are URL state the Run owner applies.
 */
import type { KeyboardEvent, MouseEvent } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { TrackingPage } from 'wyrd-ai-ui/contract';
import { cardLabel, parameterText } from 'wyrd-ai-ui/loaders';
import { parameterRows } from '~/lib/experiment-host';
import { LineChart } from './LineChart';
import { historySeries, historySummary, runName, useMetricHistories, type MetricCache } from './metrics';
import { duration, Loading, MoveLink, ProblemState, Ref, Status, utc } from './parts';
import type { ReadState, RunContext, ViewProps } from './types';

export interface RunsViewProps extends ViewProps {
  readonly page: ReadState<TrackingPage<CardTypes.RunSummary>>;
  /** The selected and compared Runs once their records are loaded. */
  readonly context?: RunContext<CardTypes.RunRecord>;
  readonly selectedId?: string;
  /** The workspace's loaded metric histories, shared with the Metrics view. */
  readonly metrics: MetricCache;
}

const STATUSES: readonly CardTypes.RunStatus[] = ['running', 'finished', 'failed', 'killed'];
const ORDERS = [
  ['desc:started_at', 'Newest start first'],
  ['asc:started_at', 'Oldest start first'],
  ['desc:ended_at', 'Latest end first'],
  ['asc:ended_at', 'Earliest end first'],
] as const;

/** The largest recorded step among a Run's latest metrics. */
const lastStep = (metrics: readonly CardTypes.MetricPoint[]) => (metrics.length ? Math.max(...metrics.map((m) => m.step)) : undefined);
const sorted = (values: Iterable<string>) => [...new Set(values)].sort();
/** The metric names a set of Runs recorded, in name order. */
export const metricNames = (runs: readonly { metrics: readonly CardTypes.MetricPoint[] }[]) => sorted(runs.flatMap((run) => run.metrics.map((m) => m.name)));

function elapsed(run: CardTypes.RunSummary): string {
  return run.ended_at ? duration((Date.parse(run.ended_at) - Date.parse(run.started_at)) / 1000) : '—';
}

export function RunsView(props: RunsViewProps) {
  const { page, context, selectedId, state, executor, refresh, metrics } = props;
  const set = context?.set ?? [];
  const metric = state.metric ?? metricNames(context ? [context.run] : [])[0];
  const histories = useMetricHistories(executor, metrics, set, metric, refresh);

  if (page.state === 'loading') return <Loading what="Runs" />;
  if (page.state === 'error') return <ProblemState problem={page.problem} />;
  const runs = page.data.items;
  const keys = sorted(runs.flatMap((run) => Object.keys(run.parameters)));
  const names = metricNames(runs);

  function toggle(id: string, on: boolean) {
    props.go({ cmp: on ? [...state.cmp, id].slice(0, 2) : state.cmp.filter((c) => c !== id) });
  }
  function selectRow(event: MouseEvent<HTMLTableRowElement> | KeyboardEvent<HTMLTableRowElement>, id: string) {
    if ((event.target as Element).closest('a, input, button, select, textarea')) return;
    if (event.type === 'keydown') {
      const key = (event as KeyboardEvent).key;
      if (event.target !== event.currentTarget || (key !== 'Enter' && key !== ' ')) return;
      event.preventDefault();
    }
    props.go({ run: id });
  }

  return (
    <>
      <div className="cols">
        <section className="panel" aria-labelledby="runs-h">
          <header className="panel-bar">
            <h2 id="runs-h" className="ph">
              Runs
            </h2>
            <span className="muted small" data-testid="runs-count">
              {runs.length} on this page · server order
            </span>
            <span className="grow" />
            <label className="small muted check">
              Status
              <select className="vsel" value={state.status ?? ''} data-testid="status-filter" onChange={(event) => props.go({ status: (event.currentTarget.value || undefined) as CardTypes.RunStatus | undefined })}>
                <option value="">all</option>
                {STATUSES.map((status) => (
                  <option key={status} value={status}>
                    {status}
                  </option>
                ))}
              </select>
            </label>
            <label className="small muted check">
              Sort
              <select className="vsel" value={state.sort ?? ''} data-testid="sort" onChange={(event) => props.go({ sort: event.currentTarget.value || undefined })}>
                <option value="">server default</option>
                {ORDERS.map(([value, text]) => (
                  <option key={value} value={value}>
                    {text}
                  </option>
                ))}
                {names.flatMap((name) => [
                  <option key={`d${name}`} value={`desc:metric:${name}`}>
                    {name}, highest first
                  </option>,
                  <option key={`a${name}`} value={`asc:metric:${name}`}>
                    {name}, lowest first
                  </option>,
                ])}
              </select>
            </label>
            <span className="muted small" data-testid="cmp-hint">
              {state.cmp.length ? `Comparing ${state.cmp.length + 1} runs` : 'Tick up to two runs to compare with the selected run'}
            </span>
          </header>
          {runs.length ? (
            <div className="scroll" tabIndex={0} role="region" aria-label="Runs in this Experiment">
              <table className="outs runs" data-testid="runs">
                <thead>
                  <tr>
                    <th scope="col">Compare</th>
                    <th scope="col">Run</th>
                    <th scope="col">Status</th>
                    <th scope="col">Started (UTC)</th>
                    <th scope="col" className="num">
                      Duration
                    </th>
                    <th scope="col" className="num">
                      Step
                    </th>
                    {keys.map((key) => (
                      <th key={`p${key}`} scope="col" className="num">
                        {key}
                      </th>
                    ))}
                    {names.map((name) => (
                      <th key={`m${name}`} scope="col" className="num">
                        {name}
                      </th>
                    ))}
                    <th scope="col">Source</th>
                  </tr>
                </thead>
                <tbody>
                  {runs.map((run) => {
                    const selected = run.run_id === selectedId;
                    const compared = state.cmp.includes(run.run_id);
                    const latest = new Map(run.metrics.map((m) => [m.name, m.value]));
                    return (
                      <tr key={run.run_id} tabIndex={0} aria-selected={selected} data-run={run.run_id} onClick={(event) => selectRow(event, run.run_id)} onKeyDown={(event) => selectRow(event, run.run_id)}>
                        <td>
                          {selected ? (
                            <span className="tag">selected</span>
                          ) : (
                            <input type="checkbox" checked={compared} disabled={!compared && state.cmp.length >= 2} aria-label={`Compare ${runName(run)} with the selected run`} onChange={(event) => toggle(run.run_id, event.currentTarget.checked)} />
                          )}
                        </td>
                        <td>
                          <span className="cellbox">
                            <MoveLink nav={props} patch={{ run: run.run_id }} aria-current={selected ? 'true' : undefined}>
                              {runName(run)}
                            </MoveLink>
                            <span className="sub">{run.run_id}</span>
                          </span>
                        </td>
                        <td>
                          <Status status={run.status} />
                        </td>
                        <td>{utc(run.started_at).slice(5, 16)}</td>
                        <td className="num">{elapsed(run)}</td>
                        <td className="num">{lastStep(run.metrics) ?? '—'}</td>
                        {keys.map((key) => (
                          <td key={`p${key}`} className="num">
                            {run.parameters[key] ? parameterText(run.parameters[key]) : '—'}
                          </td>
                        ))}
                        {names.map((name) => (
                          <td key={`m${name}`} className="num">
                            {latest.has(name) ? latest.get(name) : '—'}
                          </td>
                        ))}
                        <td>
                          {run.source?.commit ? (
                            <>
                              <MoveLink nav={props} patch={{ tab: 'lineage', run: run.run_id }} title="Opens this run's source provenance">
                                {run.source.commit.slice(0, 12)}
                              </MoveLink>
                              {run.source.dirty && <span className="tag">! dirty</span>}
                            </>
                          ) : (
                            <span className="muted">not recorded</span>
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          ) : (
            <p className="note box pad-m" role="status" data-testid="runs-empty">
              {state.status ? `No ${state.status} run is recorded under this Experiment.` : 'No run is recorded under this Experiment yet.'}
            </p>
          )}
          <nav className="foot pager" aria-label="Run pages">
            {state.cursor && (
              <MoveLink nav={props} patch={{ cursor: undefined }} className="btn btn-sm" data-testid="runs-first">
                First page
              </MoveLink>
            )}
            {page.data.next_cursor ? (
              <MoveLink nav={props} patch={{ cursor: page.data.next_cursor }} className="btn btn-sm" data-testid="runs-next">
                Next page
              </MoveLink>
            ) : (
              <span className="muted small">Last page</span>
            )}
            <span className="muted small">Metric columns show the latest recorded value per run. Sorting is a viewer’s lens; the Experiment declares no objective.</span>
          </nav>
        </section>
        <SelectedRun {...props} metric={metric} histories={histories.state} />
      </div>
      {state.cmp.length > 0 && context && <Comparison {...props} context={context} metric={metric} histories={histories.state} />}
    </>
  );
}

type Histories = ReturnType<typeof useMetricHistories>['state'];

function SelectedRun({ context, metric, histories, ...nav }: RunsViewProps & { metric?: string; histories: Histories }) {
  if (!context) return <aside className="panel" aria-label="Selected run" data-testid="selected-run"><Loading what="the selected run" /></aside>;
  const run = context.run;
  const models = run.cards.filter(({ card }) => card.kind === 'Model');
  return (
    <aside className="panel" aria-labelledby="sel-h" data-testid="selected-run">
      <header className="panel-bar">
        <h2 id="sel-h" className="ph">
          Selected run
        </h2>
        <span className="grow" />
        <Status status={run.status} />
      </header>
      <div className="pad stack">
        <div>
          <b>{runName(run)}</b> <span className="sub">{run.run_id}</span>
        </div>
        {run.description && <p className="note">{run.description}</p>}
        <dl className="dkv">
          <dt>Started</dt>
          <dd>{utc(run.started_at)} UTC</dd>
          <dt>Ended</dt>
          <dd>{run.ended_at ? `${utc(run.ended_at)} UTC` : 'still running'}</dd>
          <dt>Output</dt>
          <dd>{models.length ? models.map(({ card }) => <Ref key={cardLabel(card)} card={card} />) : 'no Model recorded'}</dd>
          <dt>Hardware</dt>
          <dd>{run.hardware.enabled ? 'recorded' : 'not enabled'}</dd>
        </dl>
        {metric && (
          <figure className="fig small-fig">
            {histories.state === 'ready' && histories.data[0] ? (
              <LineChart series={historySeries([histories.data[0]], 'step')} xLabel="Step" yLabel={metric} label={historySummary([histories.data[0]], metric, 'step')} height={170} />
            ) : histories.state === 'error' ? (
              <ProblemState problem={histories.problem} />
            ) : (
              <Loading what={metric} />
            )}
          </figure>
        )}
        <div className="xactions">
          <MoveLink nav={nav} patch={{ tab: 'metrics' }} className={run.status === 'running' ? 'btn btn-sm btn-primary' : 'btn btn-sm'}>
            Metrics
          </MoveLink>
          <MoveLink nav={nav} patch={{ tab: 'artifacts' }} className="btn btn-sm">
            Artifacts
          </MoveLink>
          <MoveLink nav={nav} patch={{ tab: 'lineage' }} className="btn btn-sm">
            Lineage
          </MoveLink>
        </div>
      </div>
    </aside>
  );
}

/** Identity rows of a comparison: each exact Card reference kind and name, and the source commit, per Run. */
function identityRows(set: readonly CardTypes.RunRecord[]): [string, string[]][] {
  const names = sorted(set.flatMap((run) => run.cards.map(({ card }) => `${card.kind} ${card.name}`)));
  return [
    ['Experiment', set.map((run) => cardLabel(run.experiment_ref))],
    ...names.map((name): [string, string[]] => [name, set.map((run) => run.cards.filter(({ card }) => `${card.kind} ${card.name}` === name).map(({ card }) => card.version).join(', ') || 'not recorded')]),
    ['Source commit', set.map((run) => (run.source?.commit ? `${run.source.commit.slice(0, 12)}${run.source.dirty ? ' (dirty)' : ''}` : 'not recorded'))],
  ];
}

function Comparison({ context, metric, histories, ...nav }: RunsViewProps & { context: RunContext<CardTypes.RunRecord>; metric?: string; histories: Histories }) {
  const { set } = context;
  const differing = parameterRows(set, true);
  const all = parameterRows(set, false);
  return (
    <section className="panel" aria-labelledby="cmp-h" data-testid="comparison">
      <header className="panel-bar">
        <h2 id="cmp-h" className="ph">
          Comparison
        </h2>
        <span className="muted small">selected run + {set.length - 1} · aligned by recorded step; a shorter run ends where its recording ended</span>
        <span className="grow" />
        <MoveLink nav={nav} patch={{ cmp: [] }} className="btn btn-sm">
          Clear comparison
        </MoveLink>
      </header>
      <div className="cmp-grid">
        <div>
          <div className="toolbar pad-s">
            <label className="small muted" htmlFor="cmp-metric">
              Metric
            </label>
            <select id="cmp-metric" className="vsel" value={metric ?? ''} onChange={(event) => nav.go({ metric: event.currentTarget.value })}>
              {metricNames(set).map((name) => (
                <option key={name} value={name}>
                  {name}
                </option>
              ))}
            </select>
            <MoveLink nav={nav} patch={{ tab: 'metrics' }} className="small">
              Open in Metrics
            </MoveLink>
          </div>
          <figure className="fig">
            {!metric ? (
              <p className="note box">These runs recorded no metric.</p>
            ) : histories.state === 'ready' ? (
              <LineChart series={historySeries(histories.data, 'step')} xLabel="Step" yLabel={metric} label={historySummary(histories.data, metric, 'step')} />
            ) : histories.state === 'error' ? (
              <ProblemState problem={histories.problem} />
            ) : (
              <Loading what={metric} />
            )}
          </figure>
        </div>
        <div className="stack pad">
          <h3 className="h">
            Parameter differences · {differing.length} of {all.length}
          </h3>
          {differing.length ? (
            <div className="outs-wrap">
              <table className="outs" data-testid="cmp-params">
                <thead>
                  <tr>
                    <th scope="col">Key</th>
                    {set.map((run) => (
                      <th key={run.run_id} scope="col">
                        {runName(run)}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {differing.map((row) => (
                    <tr key={row.name}>
                      <td>{row.name}</td>
                      {row.values.map((value, index) => (
                        <td key={index}>{parameterText(value)}</td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          ) : (
            <p className="note box">These runs recorded identical parameters.</p>
          )}
          <MoveLink nav={nav} patch={{ tab: 'parameters' }} className="small">
            All parameters
          </MoveLink>
          <h3 className="h">Input and output identity</h3>
          <div className="outs-wrap">
            <table className="outs" data-testid="cmp-identity">
              <thead>
                <tr>
                  <th scope="col">Identity</th>
                  {set.map((run) => (
                    <th key={run.run_id} scope="col">
                      {runName(run)}
                    </th>
                  ))}
                  <th scope="col">Across runs</th>
                </tr>
              </thead>
              <tbody>
                {identityRows(set).map(([name, values]) => (
                  <tr key={name}>
                    <td>{name}</td>
                    {values.map((value, index) => (
                      <td key={index}>{value}</td>
                    ))}
                    <td>
                      <span className="tag">{new Set(values).size === 1 ? '= same' : '≠ differs'}</span>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          <p className="note">Identical inputs make the metric curves comparable; they do not make one run’s evidence apply to another run’s Model.</p>
        </div>
      </div>
    </section>
  );
}
