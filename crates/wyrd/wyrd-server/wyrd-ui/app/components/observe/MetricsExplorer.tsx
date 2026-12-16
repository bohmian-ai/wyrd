/**
 * Observe → Metrics: the metric rail beside the selected metric's one chart.
 * Every choice is the Observe URL's own state, so the page loader reads the
 * selected series and, only while the inspector is open, the recorded points.
 * Everything else is read here from `observe/metrics`, each on its own: the
 * rail's names when the population, the resolved range or the search changes, a Service or Card
 * choice's values when the reader opens it, the group keys when the reader
 * opens the picker, and a cumulative timeline's measured cadence, which
 * refines the chart once. None of those reads the series again. Every read
 * is keyed by the tenant and the selection it answers and ends when the
 * explorer unmounts, so a late answer never reaches another workspace.
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { Link } from 'react-router';
import {
  HISTOGRAM_VIEWS,
  MAX_GROUP_KEYS,
  METRIC_AGGREGATIONS,
  METRIC_GROUP_KEYS,
  METRIC_NAMES,
  familyOf,
  metricResolution,
  type AbsoluteRange,
  type FacetRailProps,
  type Loaded,
  type MetricProps,
  type QueryParam,
  type QueryResult,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { fmtNumber } from 'wyrd-ai-ui/format';
import { MAX_SERIES, columnIndex, identityKey, numeric, recordedSeries } from 'wyrd-ai-ui/plot';
import { closed, population, selectedMetric, writeState, zoomed, type HostFilter, type ObserveState, type SelectedMetric } from '$lib/observe-host';
import { WyrdChart } from '~/components/CompactChart';
import { BarPlot } from '~/components/query/ChartBuilder';
import { LiveRecordTable } from '~/components/RecordTable';
import { Button, Checkbox, Drawer, EmptyState, Input, Notice, Select, cn } from '~/components/ui/primitives';
import { SERIES_CSS_VARS, useThemeMode } from '~/lib/chartTheme';
import { Seg } from './Console';

/** The columns one selected meaning sets; choosing a rail row replaces every one of them. */
const MEANING = ['metric_name', 'metric_type', 'unit', 'aggregation_temporality', 'is_monotonic'];
const CHOICES = [
  ['service_name', 'Service'],
  ['subject_card_uid', 'Card'],
] as const;
const VIEW_LABELS = { percentiles: 'Percentiles', rate: 'Observation rate', distribution: 'Distribution' } as const;
const PLOT_HEIGHT = 300;
const ZOOM_NOTE = 'Drag across the chart to zoom every Observe view to that window.';
const PERCENTILE_NOTE =
  "Mean is the recorded sums over the recorded counts; percentiles are estimated from the recorded buckets, and ≥ marks one in the unbounded top bucket, at least that bucket's lower bound.";

const CARD = 'rounded-[2px] border border-[var(--border)] bg-[var(--surface)] shadow-[var(--card-shadow)]';
const LABEL = 'font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]';
const TH = 'h-8 px-3 text-right font-mono text-[10.5px] font-normal uppercase tracking-[0.06em] whitespace-nowrap text-[var(--muted)]';
const TD = 'h-8 border-t border-[var(--border-soft)] px-3 text-right font-mono text-[12px] tabular-nums whitespace-nowrap text-[var(--text)]';

/** What a sum's or histogram's temporality and monotonicity make it, as the rail and heading name it. */
function meaningOf(row: SelectedMetric): string {
  return [
    row.type,
    row.type === 'sum' && row.temporality === 2 ? (row.monotonic ? 'counter' : 'non-monotonic') : '',
    row.temporality === 1 ? 'delta' : row.temporality === 2 && row.type === 'histogram' ? 'cumulative' : '',
    row.unit,
  ]
    .filter(Boolean)
    .join(' · ');
}

const meaningKey = (row: SelectedMetric) => JSON.stringify([row.metric, row.type, row.unit, row.temporality, row.monotonic]);

/** A refused or failed read, or one with nothing in range. */
function Unread({ read, empty }: { read: Exclude<Loaded<unknown>, { state: 'populated' }>; empty: string }) {
  if (read.state === 'error' || read.state === 'denied')
    return <Notice tone={read.state === 'denied' ? 'warn' : 'danger'} title={read.problem.title} detail={read.problem.detail} code={read.problem.code} remediation={read.problem.remediation} />;
  return <EmptyState title={read.state === 'loading' ? 'Reading…' : empty} description={read.state === 'empty' ? read.reason : undefined} />;
}

export function MetricsExplorer({
  base,
  state,
  range,
  series,
  points,
  href,
  go,
  queryHref,
}: {
  base: string;
  /** The Observe state the URL holds. */
  state: ObserveState;
  /** The absolute range the page loader read `series` over. */
  range: AbsoluteRange;
  /** The selected metric's chart as the page loader read it; absent with no metric selected. */
  series?: MetricProps;
  /** The recorded points, read only while their inspector is open. */
  points?: RecordTableProps;
  /** The Observe URL of `next`. */
  href: (next: ObserveState) => string;
  go: (next: ObserveState) => void;
  /** Open in Query on the exact SQL and binds that read the chart or the recorded points. */
  queryHref?: (sql: string, params: readonly QueryParam[]) => string;
}) {
  const themeMode = useThemeMode();
  const metric = selectedMetric(state);
  // The explorer's lifetime: the reads the reader asks for (a choice's values, the group keys) end with it.
  const life = useRef<AbortController>(undefined);
  useEffect(() => {
    const controller = new AbortController();
    life.current = controller;
    return () => controller.abort();
  }, []);

  /** One `observe/metrics` read of `of` over the loader's range; `undefined` when the request itself failed or was abandoned. */
  const read = async (of: ObserveState, mode: Record<string, string>, signal?: AbortSignal) => {
    const params = writeState(of);
    params.set('from', range.from);
    params.set('to', range.to);
    for (const [name, value] of Object.entries(mode)) params.set(name, value);
    const response = await fetch(`${base}/observe/metrics?${params}`, { signal }).catch(() => undefined);
    if (!response) return undefined;
    return { ok: response.ok, body: (await response.json().catch(() => undefined)) as unknown };
  };

  // The rail: its names are read for the population and the search, never with the chart.
  // The resolved range is part of the key, so reapplying or refreshing a relative preset reads them again.
  const populationKey = `${base}\n${writeState(population(state))}\n${range.from}\n${range.to}`;
  const [find, setFind] = useState('');
  const q = find.trim();
  const namesKey = `${populationKey}\n${q}`;
  const [names, setNames] = useState<{ for: string; read: Loaded<QueryResult> }>();
  useEffect(() => {
    const abort = new AbortController();
    // A search waits a moment after the reader stops typing; a newer one cancels it.
    const timer = setTimeout(
      async () => {
        const answer = await read(population(state), q ? { q } : {}, abort.signal);
        if (!answer || abort.signal.aborted) return;
        setNames({ for: namesKey, read: (answer.ok ? answer.body : { state: 'error', problem: answer.body }) as Loaded<QueryResult> });
      },
      q ? 200 : 0,
    );
    return () => {
      clearTimeout(timer);
      abort.abort();
    };
  }, [namesKey]);
  const listed = names?.read.state === 'populated' ? names.read.data.rows : [];
  const rows = listed.slice(0, METRIC_NAMES).map(
    ([name, type, unit, temporality, monotonic]): SelectedMetric => ({
      metric: String(name),
      type: String(type ?? ''),
      unit: String(unit ?? ''),
      ...(temporality === null || temporality === undefined ? {} : { temporality: Number(temporality) }),
      ...(typeof monotonic === 'boolean' ? { monotonic } : {}),
    }),
  );

  /** Select `row`: one `=` clause per column of its meaning, and its own default calculation. */
  const choose = (row: SelectedMetric): ObserveState => ({
    ...closed(state),
    agg: undefined,
    by: undefined,
    apart: undefined,
    view: undefined,
    where: [
      ...state.where.filter((each) => each.not || !MEANING.includes(each.column)),
      { column: 'metric_name', value: row.metric },
      { column: 'metric_type', value: row.type },
      { column: 'unit', value: row.unit },
      ...(row.temporality === undefined ? [] : [{ column: 'aggregation_temporality', value: row.temporality }]),
      ...(row.monotonic === undefined ? [] : [{ column: 'is_monotonic', value: row.monotonic }]),
    ],
  });

  // A Service or Card choice's values: read when the reader first opens it, once per population and resolved range.
  const [choices, setChoices] = useState<{ for: string; values: Readonly<Record<string, readonly unknown[]>> }>({ for: '', values: {} });
  const offeredValues = choices.for === populationKey ? choices.values : {};
  const openChoice = async (column: string) => {
    if (column in offeredValues) return;
    setChoices({ for: populationKey, values: { ...offeredValues, [column]: [] } });
    const signal = life.current?.signal;
    const answer = await read(population(state), { facet: column }, signal);
    if (signal?.aborted) return;
    const counted = answer?.ok ? (answer.body as FacetRailProps).result : undefined;
    setChoices((now) => {
      if (now.for !== populationKey) return now;
      // A read that did not answer values drops its pending entry, so opening the choice again retries.
      if (counted?.state !== 'populated') return { for: populationKey, values: Object.fromEntries(Object.entries(now.values).filter(([name]) => name !== column)) };
      const values = counted.data.facets.find((facet) => facet.column === column)?.values.rows.map(([value]) => value) ?? [];
      return { for: populationKey, values: { ...now.values, [column]: values } };
    });
  };
  const appliedValue = (column: string) => {
    const clause = state.where.find((each) => each.column === column && !each.not);
    return clause ? JSON.stringify(clause.value) : '';
  };
  /** The state with `column`'s clauses replaced by one `= value`, or removed when `value` is undefined. */
  const only = (column: string, value?: HostFilter['value']): ObserveState => ({
    ...closed(state),
    where: [...state.where.filter((each) => each.column !== column), ...(value === undefined ? [] : [{ column, value }])],
  });

  /**
   * The fallback-resolution chart refined by its measured export cadence: at
   * most two probes, then one chart read only when the cadence changes its
   * step or window. The loader's chart stays until that settles; a newer
   * series or range cancels both.
   */
  const seriesKey = series ? JSON.stringify(series.input) : '';
  const refineKey = `${base} ${seriesKey} ${range.from} ${range.to}`;
  const [refined, setRefined] = useState<{ for: string; series: MetricProps }>();
  useEffect(() => {
    const resolution = series?.resolution;
    if (!resolution?.refinable) return;
    const abort = new AbortController();
    void (async () => {
      const measured = await read(state, { cadence: '' }, abort.signal);
      const cadence = measured?.ok ? (measured.body as { cadence?: unknown } | undefined)?.cadence : undefined;
      if (typeof cadence !== 'number' || abort.signal.aborted) return;
      const next = metricResolution(range, cadence);
      if (next.step === resolution.step && next.window === resolution.window) return;
      const chart = await read(state, { chart: String(cadence) }, abort.signal);
      if (chart?.ok && chart.body && !abort.signal.aborted) setRefined({ for: refineKey, series: chart.body as MetricProps });
    })();
    return () => abort.abort();
  }, [refineKey]);
  const shown = refined?.for === refineKey ? refined.series : series;

  // The group keys the metric's series record: read once per series and range, when the reader first opens the picker.
  const [offered, setOffered] = useState<{ for: string; keys: readonly string[] }>();
  const offerKeys = async () => {
    if (!seriesKey || offered?.for === refineKey) return;
    setOffered({ for: refineKey, keys: METRIC_GROUP_KEYS });
    const signal = life.current?.signal;
    const answer = await read(state, { keys: '' }, signal);
    if (signal?.aborted) return;
    const keys = answer?.ok ? answer.body : undefined;
    if (Array.isArray(keys)) setOffered((now) => (now?.for === refineKey ? { for: refineKey, keys: keys as string[] } : now));
  };

  // The plotted lines, keyed by their typed identity, and the reader's visible ones per series view.
  const chart = shown?.chart;
  const lines = useMemo(
    () => (chart?.result.state === 'populated' && chart.input.type === 'timeseries' ? recordedSeries(chart.result.data, chart.input.x, chart.input.y[0], shown?.identity ?? []) : []),
    [shown],
  );
  const [picks, setPicks] = useState<Readonly<Record<string, ReadonlySet<string>>>>({});
  const visible = picks[seriesKey] ?? new Set(lines.slice(0, MAX_SERIES).map((line) => line.key));
  /** Each line's Latest, Max and Mean as the chart statement computed them, by series key. */
  const exact = useMemo(() => {
    const summary = shown?.summary;
    if (summary?.state !== 'populated' || !shown) return undefined;
    const at = ['latest', 'max', 'mean'].map((name) => columnIndex(summary.data, name));
    return new Map(summary.data.rows.map((row) => [identityKey(summary.data, row, shown.identity), at.map((index) => (row[index] === null || row[index] === undefined ? NaN : numeric(row[index])))]));
  }, [shown]);

  const unit = chart?.input.unit ?? '';
  const figure = (value: number) => (Number.isFinite(value) ? `${fmtNumber(value)}${unit ? ` ${unit}` : ''}` : '—');
  const histogram = metric?.type === 'histogram';
  const by = state.by ?? [];
  const pendingNames = names?.for !== namesKey;
  const page = points?.result.state === 'populated' ? points.result.data.page : undefined;

  return (
    <>
      <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[280px_minmax(0,1fr)]">
        <aside aria-label="Metrics" data-panel="metrics" className={cn(CARD, 'flex flex-col gap-3 p-3')}>
          <Input type="search" value={find} onChange={(event) => setFind(event.currentTarget.value)} placeholder="find a metric…" aria-label="Find a metric" maxLength={256} className="font-mono text-[12px]" />
          {CHOICES.map(([column, label]) => {
            const applied = appliedValue(column);
            const values = offeredValues[column] ?? [];
            return (
              <label key={column} className={cn(LABEL, 'grid gap-1')}>
                {label}
                <Select
                  value={applied}
                  onFocus={() => void openChoice(column)}
                  onPointerDown={() => void openChoice(column)}
                  onChange={(event) => go(only(column, event.currentTarget.value ? (JSON.parse(event.currentTarget.value) as HostFilter['value']) : undefined))}
                  className="font-mono text-[12px] normal-case tracking-normal"
                >
                  <option value="">any</option>
                  {applied && !values.some((value) => JSON.stringify(value) === applied) && <option value={applied}>{applied === 'null' ? 'not set' : String(JSON.parse(applied))}</option>}
                  {values.map((value) => (
                    <option key={JSON.stringify(value)} value={JSON.stringify(value)}>
                      {value === null ? 'not set' : String(value)}
                    </option>
                  ))}
                </Select>
              </label>
            );
          })}
          {!names ? (
            <EmptyState title="Reading metrics…" className="py-6" />
          ) : names.read.state !== 'populated' ? (
            <Unread read={names.read} empty={q ? `No metric matches “${q}”` : 'No metrics in this range'} />
          ) : (
            <div aria-busy={pendingNames || undefined} className={cn(pendingNames && 'opacity-60')}>
              <ul aria-label="Metric names" className="m-0 flex max-h-[520px] list-none flex-col gap-px overflow-y-auto p-0">
                {rows.map((row) => {
                  const current = !!metric && meaningKey(row) === meaningKey(metric);
                  return (
                    <li key={meaningKey(row)}>
                      <Link
                        to={href(choose(row))}
                        preventScrollReset
                        aria-current={current ? 'true' : undefined}
                        className={cn(
                          'grid gap-0.5 rounded-[2px] border-l-2 px-2 py-1.5 no-underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]',
                          current ? 'border-[var(--declare)] bg-[var(--selected)]' : 'border-transparent hover:bg-[var(--surface-hover)]',
                        )}
                      >
                        <span className="font-mono text-[12px] text-[var(--text)] [overflow-wrap:anywhere]">{row.metric}</span>
                        <span className="font-mono text-[10.5px] text-[var(--muted)]">{meaningOf(row)}</span>
                      </Link>
                    </li>
                  );
                })}
              </ul>
              {listed.length > METRIC_NAMES && <p className="m-0 mt-2 font-mono text-[11px] text-[var(--muted)]">More than {METRIC_NAMES} match — type to narrow</p>}
            </div>
          )}
          <Link
            to={href({ ...closed(state), points: true })}
            preventScrollReset
            className="border-t border-[var(--border-soft)] pt-3 font-mono text-[12px] text-[var(--declare)] no-underline hover:underline"
          >
            Recorded points
          </Link>
        </aside>

        <div className="flex min-w-0 flex-col gap-4" data-panel="series">
          {metric && !familyOf(metric) ? (
            <div className={CARD}>
              <EmptyState title="Inspect under Recorded points" description={`${metric.metric} records ${metric.type} points, which Observe lists under Recorded points rather than plots.`} />
            </div>
          ) : metric && shown && chart ? (
            <>
              <section aria-label={metric.metric} className={CARD}>
                <header className="flex flex-wrap items-start gap-x-4 gap-y-2.5 border-b border-[var(--border)] px-4 py-3">
                  <div className="min-w-0 flex-1 basis-[260px]">
                    <h2 className="m-0 font-mono text-[14px] font-semibold text-[var(--text)] [overflow-wrap:anywhere]">{metric.metric}</h2>
                    {/* The chart title's calculation and precision caveat stay visible under the metric name. */}
                    <p className="m-0 mt-1 font-mono text-[11px] text-[var(--muted)]">
                      {meaningOf(metric)} · {chart.input.title?.replace(`${metric.metric} · `, '')}
                    </p>
                  </div>
                  {queryHref && chart.executed && (
                    <Link to={queryHref(chart.executed.sql, chart.executed.params)} className="font-mono text-[12px] whitespace-nowrap text-[var(--declare)] no-underline hover:underline">
                      Open in Query ↗
                    </Link>
                  )}
                  <div className="flex flex-wrap items-center gap-2">
                    {histogram && (
                      <Seg
                        label="View"
                        items={HISTOGRAM_VIEWS.map((each) => ({
                          key: each,
                          label: VIEW_LABELS[each],
                          current: (state.view ?? 'percentiles') === each,
                          to: href({ ...closed(state), view: each === 'percentiles' ? undefined : each }),
                        }))}
                      />
                    )}
                    <Seg
                      label="Calculation"
                      items={[
                        {
                          key: 'default',
                          label: 'default',
                          current: !state.apart && (histogram || !state.agg),
                          title: histogram ? 'Compatible series merge their buckets' : 'Sums add up and gauges average across series',
                          to: href({ ...closed(state), agg: undefined, apart: undefined }),
                        },
                        ...(histogram
                          ? []
                          : METRIC_AGGREGATIONS.map((aggregation) => ({
                              key: aggregation,
                              label: aggregation,
                              current: state.agg === aggregation && !state.apart,
                              to: href({ ...closed(state), agg: aggregation, apart: undefined }),
                            }))),
                        {
                          key: 'apart',
                          label: 'every series',
                          current: !!state.apart,
                          title: histogram ? 'The series that counted most, each apart' : 'The largest series, each apart',
                          to: href({ ...closed(state), agg: undefined, by: undefined, apart: true }),
                        },
                      ]}
                    />
                    {!state.apart && (
                      // Up to three group keys: a promoted column, or one attributes., resource. or scope. key read on its own.
                      <span role="group" aria-label="Group series by" className="inline-flex flex-wrap items-center gap-1.5 font-mono text-[12px] text-[var(--muted)]">
                        by
                        {by.length ? (
                          by.map((key) => (
                            <button
                              key={key}
                              type="button"
                              aria-label={`Stop grouping by ${key}`}
                              onClick={() => go({ ...closed(state), by: by.filter((each) => each !== key) })}
                              className="inline-flex h-7 cursor-pointer items-center gap-1 rounded-[2px] border border-[var(--selected-border)] bg-[var(--declare-soft)] px-2 font-mono text-[12px] text-[var(--text)]"
                            >
                              {key} ✕
                            </button>
                          ))
                        ) : (
                          <span>all series</span>
                        )}
                        {by.length < MAX_GROUP_KEYS && (
                          <form
                            onSubmit={(event) => {
                              event.preventDefault();
                              const key = new FormData(event.currentTarget).get('key')?.toString().trim();
                              event.currentTarget.reset();
                              if (key && !by.includes(key)) go({ ...closed(state), by: [...by, key] });
                            }}
                          >
                            <Input
                              name="key"
                              list="metric-group-keys"
                              placeholder="attributes.http.route"
                              aria-label="Add a group key"
                              autoComplete="off"
                              onFocus={() => void offerKeys()}
                              className="h-7 w-[200px] font-mono text-[12px]"
                            />
                          </form>
                        )}
                        <datalist id="metric-group-keys">
                          {(offered?.for === refineKey ? offered.keys : METRIC_GROUP_KEYS).map((key) => (
                            <option key={key} value={key} />
                          ))}
                        </datalist>
                      </span>
                    )}
                  </div>
                </header>
                <div className="px-4 py-3">
                  {chart.result.state !== 'populated' ? (
                    <Unread read={chart.result} empty="No data in range" />
                  ) : chart.input.type === 'bar' ? (
                    <BarPlot result={chart.result.data} x={chart.input.x} y={chart.input.y} unit={unit} height={PLOT_HEIGHT} />
                  ) : lines.length ? (
                    <WyrdChart
                      chart={chart}
                      identity={shown.identity}
                      shown={visible}
                      bare
                      full
                      height={PLOT_HEIGHT}
                      themeMode={themeMode}
                      onRangeSelect={({ from, to }) => go(zoomed(state, Date.parse(from), Date.parse(to)))}
                    />
                  ) : (
                    <EmptyState title="No data in range" />
                  )}
                  {chart.result.state === 'populated' && chart.input.type === 'timeseries' && (
                    <p className="m-0 mt-2 text-[12px] text-[var(--muted)]">
                      {histogram && (state.view ?? 'percentiles') === 'percentiles' ? `${PERCENTILE_NOTE} ` : ''}
                      {ZOOM_NOTE}
                    </p>
                  )}
                </div>
              </section>

              {lines.length > 0 && (
                <section aria-label="Series" className={cn(CARD, 'overflow-x-auto')}>
                  <p className={cn(LABEL, 'm-0 px-3 py-2')}>
                    {lines.length} series
                    {visible.size < lines.length ? ` · ${lines.filter((line) => visible.has(line.key)).length} shown` : ''}
                    {exact ? ' · exact Latest, Max and Mean' : ''}
                  </p>
                  <table className="w-full border-collapse">
                    <thead>
                      <tr>
                        <th scope="col" className={cn(TH, 'w-8 text-left')}>
                          <span className="sr-only">Shown</span>
                        </th>
                        <th scope="col" className={cn(TH, 'text-left')}>
                          Series
                        </th>
                        <th scope="col" className={TH}>
                          Latest
                        </th>
                        <th scope="col" className={TH}>
                          Max
                        </th>
                        <th scope="col" className={TH}>
                          Mean
                        </th>
                      </tr>
                    </thead>
                    <tbody>
                      {lines.map((line, index) => {
                        const ys = line.points.map((point) => point.y);
                        const [latest, max, mean] = exact?.get(line.key) ?? [ys[ys.length - 1], Math.max(...ys), ys.reduce((sum, y) => sum + y, 0) / ys.length];
                        return (
                          <tr key={line.key}>
                            <td className={cn(TD, 'text-left')}>
                              <Checkbox
                                checked={visible.has(line.key)}
                                aria-label={`Show ${line.label}`}
                                onChange={(event) => {
                                  const next = new Set(visible);
                                  if (event.currentTarget.checked) next.add(line.key);
                                  else next.delete(line.key);
                                  setPicks({ ...picks, [seriesKey]: next });
                                }}
                              />
                            </td>
                            <td className={cn(TD, 'text-left whitespace-normal [overflow-wrap:anywhere]')}>
                              <span className="inline-flex items-center gap-2">
                                <i aria-hidden="true" className="inline-block h-[2px] w-3 shrink-0" style={{ background: SERIES_CSS_VARS[index % SERIES_CSS_VARS.length] }} />
                                {line.label}
                              </span>
                            </td>
                            <td className={TD}>{figure(latest)}</td>
                            <td className={TD}>{figure(max)}</td>
                            <td className={TD}>{figure(mean)}</td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </section>
              )}
            </>
          ) : (
            <div className={CARD}>
              <EmptyState title="Choose a metric" description="Pick a metric on the left to plot its recorded series." />
            </div>
          )}
        </div>
      </div>

      {/* Recorded points open only on request: the same bounded list read, under the same range and filters. */}
      {state.points && points && (
        <Drawer open onOpenChange={(open) => !open && go({ ...closed(state), points: false })} title="Recorded points" className="w-[884px]">
          <div data-panel="list">
            <LiveRecordTable table={points} queryHref={queryHref} onSort={(sort) => go({ ...closed(state), sort, page: undefined })} onColumns={(columns) => go({ ...closed(state), columns })} />
            {page && (page.newer || page.older) && (
              <nav aria-label="Recorded points pages" className="mt-3 flex justify-end gap-2">
                <Button disabled={!page.newer} onClick={() => page.newer && go({ ...closed(state), page: { before: page.newer } })}>
                  ‹ Previous
                </Button>
                <Button disabled={!page.older} onClick={() => page.older && go({ ...closed(state), page: { after: page.older } })}>
                  Next ›
                </Button>
              </nav>
            )}
          </div>
        </Drawer>
      )}
    </>
  );
}
