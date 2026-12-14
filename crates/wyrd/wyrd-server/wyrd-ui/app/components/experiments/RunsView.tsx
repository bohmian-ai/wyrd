/**
 * The Experiment's Run table: one server page of Runs in the owner's order
 * under its status filter, full width. A row click, or Enter or Space on a
 * focused row, opens that Run's own page; the row's checkbox only selects it
 * for comparison, and two or three selected Runs open one comparison page.
 * Status, sort and page are URL state the Run owner applies; the search box
 * narrows only the Runs already on this page, and says so.
 */
import { useState, type KeyboardEvent, type MouseEvent } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { TrackingPage } from 'wyrd-ai-ui/contract';
import { fmtShortId } from 'wyrd-ai-ui/format';
import { parameterText } from 'wyrd-ai-ui/loaders';
import { MAX_COMPARED, MIN_COMPARED, RUN_STATUSES, parseSort, writeSort } from '~/lib/experiment-host';
import { runName } from './metrics';
import { duration, Loading, MoveLink, Num, ProblemState, Status, utc } from './parts';
import type { Navigation, ReadState, ExperimentUrlState } from './types';

export interface RunsViewProps extends Navigation {
  readonly state: ExperimentUrlState;
  readonly page: ReadState<TrackingPage<CardTypes.RunSummary>>;
  /** The Runs selected for comparison, on this page or another. */
  readonly selected: readonly string[];
  readonly onSelect: (ids: readonly string[]) => void;
  readonly onRefresh: () => void;
}

const sorted = (values: Iterable<string>) => [...new Set(values)].sort();
/** The metric names a set of Runs recorded, in name order. */
export const metricNames = (runs: readonly { metrics: readonly CardTypes.MetricPoint[] }[]) => sorted(runs.flatMap((run) => run.metrics.map((m) => m.name)));

/** A Run's wall time from server start to end, or `—` while it runs. */
export function elapsed(run: CardTypes.RunSummary): string {
  return run.ended_at ? duration((Date.parse(run.ended_at) - Date.parse(run.started_at)) / 1000) : '—';
}

/** The largest recorded step among a Run's latest metrics. */
export const lastStep = (run: CardTypes.RunSummary) => (run.metrics.length ? Math.max(...run.metrics.map((m) => m.step)) : undefined);

/** A UTC instant as `MM-DD HH:MM:SS` for a table cell; the full instant is its tooltip. */
function UtcCell({ instant }: { instant: string }) {
  const full = utc(instant);
  return (
    <td className="mono" title={`${full} UTC`}>
      {full === instant ? instant : full.slice(5)}
    </td>
  );
}

/** Optional column groups; the Run identity, status, start, duration and step always show. */
type Column = { readonly id: string; readonly group: 'Metrics' | 'Parameters' | 'Run'; readonly label: string };

export function RunsView(props: RunsViewProps) {
  const { page, state, selected, onSelect, onRefresh } = props;
  const [find, setFind] = useState('');
  /** Hidden optional columns; Ended, parameters and source start hidden so metrics stay in view. */
  const [hidden, setHidden] = useState<ReadonlySet<string> | undefined>();
  const sort = parseSort(state.sort);

  if (page.state === 'loading') return <Loading what="Runs" />;
  if (page.state === 'error') return <ProblemState problem={page.problem} />;
  const runs = page.data.items;
  const needle = find.trim().toLowerCase();
  const shown = needle ? runs.filter((run) => runName(run).toLowerCase().includes(needle) || run.run_id.toLowerCase().includes(needle)) : runs;
  const params = sorted(runs.flatMap((run) => Object.keys(run.parameters)));
  const metrics = metricNames(runs);
  const columns: Column[] = [
    ...metrics.map((m): Column => ({ id: `m:${m}`, group: 'Metrics', label: m })),
    ...params.map((p): Column => ({ id: `p:${p}`, group: 'Parameters', label: p })),
    { id: 'ended', group: 'Run', label: 'Ended (UTC)' },
    { id: 'source', group: 'Run', label: 'Source' },
  ];
  // An order by end time keeps its sortable Ended header in view until the reader hides it.
  const off = hidden ?? new Set(columns.filter((c) => c.group !== 'Metrics' && !(c.id === 'ended' && sort?.by === 'ended_at')).map((c) => c.id));
  const on = (id: string) => !off.has(id);
  const live = runs.some((run) => run.status === 'running');

  function toggle(id: string, checked: boolean) {
    onSelect(checked ? [...selected, id].slice(0, MAX_COMPARED) : selected.filter((s) => s !== id));
  }
  function open(event: MouseEvent<HTMLTableRowElement> | KeyboardEvent<HTMLTableRowElement>, id: string) {
    if ((event.target as Element).closest('a, input, button, select, textarea, label, .pick')) return;
    if (event.type === 'keydown') {
      const key = (event as KeyboardEvent).key;
      if (event.target !== event.currentTarget || (key !== 'Enter' && key !== ' ')) return;
      event.preventDefault();
    }
    props.go({ run: id });
  }
  /** A sortable header: the active order flips; another starts highest or newest first. */
  function sortHead(by: CardTypes.RunSort, label: string, numeric = false, mono = false) {
    const active = sort && writeSort({ ...sort, direction: by.direction }) === writeSort(by);
    const next: CardTypes.RunSort = active ? { ...by, direction: sort.direction === 'desc' ? 'asc' : 'desc' } : by;
    return (
      <th key={writeSort(by)} scope="col" className={numeric ? 'num' : undefined} aria-sort={active ? (sort.direction === 'asc' ? 'ascending' : 'descending') : undefined}>
        <MoveLink nav={props} patch={{ sort: writeSort(next) }} className={`sort${mono ? ' mono' : ''}`} data-sort={writeSort(by)} title={`Sort by ${label}, ${next.direction === 'desc' ? 'highest or latest' : 'lowest or earliest'} first`}>
          {label}
          {active && <span aria-hidden="true">{sort.direction === 'asc' ? ' ↑' : ' ↓'}</span>}
        </MoveLink>
      </th>
    );
  }

  return (
    <section className="runs-page" aria-label="Runs">
      <div className="toolbar">
        <input className="search" type="search" value={find} placeholder="Search this page" aria-label="Search the Runs on this page by name or ID" data-testid="run-search" onChange={(event) => setFind(event.currentTarget.value)} />
        <label className="field">
          Status
          <select className="vsel" value={state.status ?? ''} data-testid="status-filter" onChange={(event) => props.go({ status: (event.currentTarget.value || undefined) as CardTypes.RunStatus | undefined })}>
            <option value="">All statuses</option>
            {RUN_STATUSES.map((status) => (
              <option key={status} value={status}>
                {status[0].toUpperCase() + status.slice(1)}
              </option>
            ))}
          </select>
        </label>
        <span className="grow" />
        {live && (
          <button type="button" className="btn" data-testid="refresh-runs" onClick={onRefresh}>
            Refresh
          </button>
        )}
        {selected.length > 0 && (
          <>
            <span className="muted" data-testid="selected-count">
              {selected.length} of {MAX_COMPARED} selected
            </span>
            <button type="button" className="btn quiet" onClick={() => onSelect([])}>
              Clear
            </button>
          </>
        )}
        <button
          type="button"
          className="btn btn-primary"
          data-testid="compare"
          disabled={selected.length < MIN_COMPARED}
          title={selected.length < MIN_COMPARED ? 'Select two or three Runs to compare' : undefined}
          onClick={() => props.go({ cmp: selected })}
        >
          {selected.length >= MIN_COMPARED ? `Compare ${selected.length} Runs` : 'Compare'}
        </button>
        {columns.length > 0 && (
          <details className="popover">
            <summary className="btn">
              Columns <span className="muted num">{columns.filter((c) => on(c.id)).length}</span>
            </summary>
            <div className="popover-panel">
              {(['Metrics', 'Parameters', 'Run'] as const).map((group) => {
                const members = columns.filter((c) => c.group === group);
                return (
                  members.length > 0 && (
                    <fieldset key={group}>
                      <legend>{group}</legend>
                      {members.map((c) => (
                        <label className="check" key={c.id}>
                          <input
                            type="checkbox"
                            checked={on(c.id)}
                            onChange={(event) => {
                              const next = new Set(off);
                              if (event.currentTarget.checked) next.delete(c.id);
                              else next.add(c.id);
                              setHidden(next);
                            }}
                          />
                          <span className={group === 'Run' ? undefined : 'mono'}>{c.label}</span>
                        </label>
                      ))}
                    </fieldset>
                  )
                );
              })}
            </div>
          </details>
        )}
      </div>

      <div className="panel">
        {runs.length ? (
          <div className="scroll" tabIndex={0} role="region" aria-label="Runs in this Experiment">
            <table className="outs runs" data-testid="runs">
              <thead>
                <tr>
                  <th scope="col" className="pick">
                    <span className="sr-only">Select to compare</span>
                  </th>
                  <th scope="col">Run</th>
                  <th scope="col">Status</th>
                  {sortHead({ by: 'started_at', direction: 'desc' }, 'Started (UTC)')}
                  {on('ended') && sortHead({ by: 'ended_at', direction: 'desc' }, 'Ended (UTC)')}
                  <th scope="col" className="num">
                    Duration
                  </th>
                  <th scope="col" className="num">
                    Step
                  </th>
                  {metrics.filter((m) => on(`m:${m}`)).map((m) => sortHead({ by: 'metric', name: m, direction: 'desc' }, m, true, true))}
                  {params.filter((p) => on(`p:${p}`)).map((p) => (
                    <th key={p} scope="col" className="num">
                      <span className="mono">{p}</span>
                    </th>
                  ))}
                  {on('source') && <th scope="col">Source</th>}
                </tr>
              </thead>
              <tbody>
                {shown.map((run) => {
                  const picked = selected.includes(run.run_id);
                  const latest = new Map(run.metrics.map((m) => [m.name, m.value]));
                  return (
                    <tr key={run.run_id} tabIndex={0} data-run={run.run_id} aria-selected={picked} onClick={(event) => open(event, run.run_id)} onKeyDown={(event) => open(event, run.run_id)}>
                      <td className="pick">
                        <label className="hit" title={!picked && selected.length >= MAX_COMPARED ? `Compare up to ${MAX_COMPARED} Runs` : undefined}>
                          <input type="checkbox" checked={picked} disabled={!picked && selected.length >= MAX_COMPARED} aria-label={`Select ${runName(run)} to compare`} onChange={(event) => toggle(run.run_id, event.currentTarget.checked)} />
                        </label>
                      </td>
                      <td>
                        <span className="cellbox">
                          <MoveLink nav={props} patch={{ run: run.run_id }} className="row-title">
                            {runName(run)}
                          </MoveLink>
                          <span className="sub mono" title={run.run_id}>
                            {fmtShortId(run.run_id)}
                          </span>
                        </span>
                      </td>
                      <td>
                        <Status status={run.status} />
                      </td>
                      <UtcCell instant={run.started_at} />
                      {on('ended') && (run.ended_at ? <UtcCell instant={run.ended_at} /> : <td className="mono">—</td>)}
                      <td className="num">{elapsed(run)}</td>
                      <td className="num">{lastStep(run) ?? '—'}</td>
                      {metrics.filter((m) => on(`m:${m}`)).map((m) => (
                        <td key={m} className="num">
                          <Num value={latest.get(m)} />
                        </td>
                      ))}
                      {params.filter((p) => on(`p:${p}`)).map((p) => (
                        <td key={p} className="num">
                          {run.parameters[p] ? parameterText(run.parameters[p]) : '—'}
                        </td>
                      ))}
                      {on('source') && (
                        <td>
                          {run.source?.commit ? (
                            <span className="mono">
                              {run.source.commit.slice(0, 12)}
                              {run.source.dirty && <span className="tag">dirty</span>}
                            </span>
                          ) : (
                            <span className="muted">Not recorded</span>
                          )}
                        </td>
                      )}
                    </tr>
                  );
                })}
                {!shown.length && (
                  <tr>
                    <td colSpan={99} className="empty-cell" data-testid="search-empty">
                      No Run on this page matches “{find}”.
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
        ) : (
          <p className="note box pad-m" role="status" data-testid="runs-empty">
            {state.status ? `No ${state.status} Run is recorded under this Experiment.` : 'No Run is recorded under this Experiment yet.'}
          </p>
        )}
        <nav className="foot pager" aria-label="Run pages">
          <span className="muted" data-testid="runs-count">
            {needle ? `${shown.length} of ${runs.length} Runs on this page` : `${runs.length} ${runs.length === 1 ? 'Run' : 'Runs'} on this page`}
          </span>
          <span className="grow" />
          {state.cursor && (
            <MoveLink nav={props} patch={{ cursor: undefined }} className="btn" data-testid="runs-first">
              First page
            </MoveLink>
          )}
          {page.data.next_cursor ? (
            <MoveLink nav={props} patch={{ cursor: page.data.next_cursor }} className="btn" data-testid="runs-next">
              Next page
            </MoveLink>
          ) : (
            <span className="muted">Last page</span>
          )}
        </nav>
      </div>
    </section>
  );
}
