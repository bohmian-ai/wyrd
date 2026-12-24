/**
 * Metrics results: the metric picker, one metric's plot, and below it the
 * plotted series or the recorded points.
 *
 * The page's chrome (filters, range, Share) belongs to `ObservePage`. The
 * Series table and the legend use the plot already read; group keys are read
 * only once their menu opens.
 */
import { useState, type ReactNode } from 'react';
import { useQueries, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { ArrowLeft, ArrowRight, ChevronDown, Search } from 'lucide-react';
import { Sparkline, TimelineChart, formatQuantity, type PlotSeries, type Quantity } from '@spa/components/Charts';
import { HoldRegion, ReadState } from '@spa/components/FacetRail';
import {
  Checkbox,
  Dropdown,
  EmptyState,
  FOCUS,
  Input,
  Notice,
  Select,
  TableHead,
  TableRow,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type {
  ObserveMetricAggregation,
  ObserveMetricIdentity,
  ObserveMetricNamesRequest,
  ObserveMetricPointRow,
  ObserveMetricPointsRequest,
  ObserveMetricPointsResponse,
  ObserveMetricSeries,
  ObserveMetricSeriesRequest,
  ObserveMetricSeriesResponse,
} from '@spa/generated/contracts';
import { fmtCount, fmtNumber } from '@spa/lib/format';
import { METRIC_AGGREGATIONS, observeFilters, useSettled, type ObserveSearch } from '@spa/lib/investigation';
import {
  observeMetricGroupKeysQueryOptions,
  observeMetricNamesQueryOptions,
  observeMetricSeriesQueryOptions,
} from '@spa/lib/queries';
import { fmtTimestamp, type UtcRange } from '@spa/lib/time';
import { SidebarExtra } from '@spa/routes/tenant/TenantLayout';
import type { PanelProps } from './ObservePage';
import { IconButton, ResetZoom, fmtInterval, pageRange, type PageRead } from './shared';

/* ── Requests ──────────────────────────────────────────────────────────── */

type Search = ObserveSearch & UtcRange;

function windowRequest(search: Search) {
  return { from: search.from, to: search.to, filters: observeFilters(search, 'metrics') };
}

export function pointsRequest(search: Search): ObserveMetricPointsRequest {
  return {
    ...windowRequest(search),
    ...(search.metric ? { metric_name: search.metric } : {}),
    ...(search.identity ? { identity: search.identity } : {}),
    limit: 50,
    ...(search.cursor ? { cursor: search.cursor } : {}),
  };
}

export function seriesRequest(search: Search, metric: string): ObserveMetricSeriesRequest {
  return {
    ...windowRequest(search),
    metric_name: metric,
    ...(search.identity ? { identity: search.identity } : {}),
    ...(search.agg ? { aggregation: search.agg } : {}),
    ...(search.groupBy ? { group_by: search.groupBy } : {}),
  };
}

/** A histogram's `Percentiles` view, in drawing order. */
const PERCENTILES = ['p95', 'p50', 'p99', 'avg'] as const satisfies readonly ObserveMetricAggregation[];

/**
 * The series reads that draw the chosen metric. A histogram without a chosen
 * aggregation draws every percentile measure, or p95 alone once it is grouped.
 */
export function plotRequests(search: Search, metric: string, metricType: string | undefined): ObserveMetricSeriesRequest[] {
  if (metricType !== 'histogram' || search.agg) return [seriesRequest(search, metric)];
  if (search.groupBy) return [seriesRequest({ ...search, agg: 'p95' }, metric)];
  // The mean is the server's default. Left unnamed, it is the read a link without an identity already made.
  return PERCENTILES.map((agg) => seriesRequest({ ...search, agg: agg === 'avg' ? undefined : agg }, metric));
}

/** `plotRequests` as queries. A metric linked by name alone has the type an earlier plot of it answered. */
export function plotQueries(client: QueryClient, tenant: string, viewer: string, search: Search) {
  const { metric, identity } = search;
  if (metric === undefined) return [];
  const metricType =
    identity?.metric_type ??
    client
      .getQueriesData<ObserveMetricSeriesResponse>({ queryKey: ['tenant', tenant, viewer, 'observe', 'metrics', 'series'] })
      .find(([, plot]) => plot?.metric_name === metric && plot.metric_type)?.[1]?.metric_type;
  return plotRequests(search, metric, metricType).map((request) => observeMetricSeriesQueryOptions(tenant, viewer, request));
}

function namesRequest(search: Search, text: string): ObserveMetricNamesRequest {
  return { ...windowRequest(search), limit: 100, ...(text ? { search: text } : {}) };
}

/* ── Metric facts ──────────────────────────────────────────────────────── */

/** One metric's identity: the same name with another type, unit, or temporality is another metric. */
function identityOf(entry: ObserveMetricIdentity): ObserveMetricIdentity {
  const { metric_name, metric_type, unit, temporality, is_monotonic } = entry;
  return { metric_name, metric_type, unit, temporality, is_monotonic };
}

function identityKey(entry: ObserveMetricIdentity): string {
  return JSON.stringify([
    entry.metric_name,
    entry.metric_type,
    entry.unit ?? null,
    entry.temporality ?? null,
    entry.is_monotonic ?? null,
  ]);
}

type Instrument = Pick<ObserveMetricIdentity, 'metric_type' | 'unit' | 'temporality' | 'is_monotonic'>;

/** What was recorded → "Exponential histogram · s". */
function instrumentLabel({ metric_type, unit }: Instrument): string {
  const type = metric_type.replaceAll('_', ' ');
  return [type.charAt(0).toUpperCase() + type.slice(1), unit].filter(Boolean).join(' · ');
}

/** Everything that tells two metrics of one name apart. */
function identityDetail(entry: Instrument): string {
  return [
    instrumentLabel(entry),
    entry.temporality,
    typeof entry.is_monotonic === 'boolean' && (entry.is_monotonic ? 'monotonic' : 'non-monotonic'),
  ]
    .filter(Boolean)
    .join(' · ');
}

const AGGREGATION_LABELS: Readonly<Record<ObserveMetricAggregation, string>> = {
  avg: 'Mean',
  sum: 'Sum',
  min: 'Min',
  max: 'Max',
  p50: 'p50',
  p95: 'p95',
  p99: 'p99',
};

/** The aggregations an instrument supports: a histogram's buckets do not record its smallest or largest value. */
export function aggregationsFor(metricType: string | undefined): readonly ObserveMetricAggregation[] {
  return metricType === 'histogram' ? [...PERCENTILES, 'sum'] : METRIC_AGGREGATIONS;
}

/** Selecting a metric starts it from its own defaults. */
function selectMetric(entry: ObserveMetricIdentity) {
  return { metric: entry.metric_name, identity: identityOf(entry), agg: undefined, groupBy: undefined };
}

/** Absent and textual group values read differently, so `null` never looks like a recorded string. */
function seriesLabel(series: ObserveMetricSeries, aggregation: ObserveMetricAggregation): string {
  const groups = Object.entries(series.group_values);
  if (groups.length === 0) return AGGREGATION_LABELS[aggregation];
  return groups.map(([key, value]) => `${key}: ${value === null ? '∅ (null)' : String(value)}`).join(' · ');
}

/** The newest, smallest and largest plotted values; intervals without samples do not count. */
export function seriesSummary(points: ObserveMetricSeries['points']) {
  const values = points.flatMap(({ value }) => (typeof value === 'number' ? [value] : []));
  const latest = values.at(-1);
  return latest === undefined ? null : { latest, min: Math.min(...values), max: Math.max(...values) };
}

function pointValue(point: ObserveMetricPointRow): string {
  if (typeof point.int_value === 'string') return point.int_value;
  const value = point.double_value ?? point.value;
  if (typeof value === 'number') return fmtNumber(value);
  if (typeof point.histogram_count !== 'number') return '—';
  const sum = typeof point.histogram_sum === 'number' ? ` · sum ${fmtNumber(point.histogram_sum)}` : '';
  return `${fmtCount(point.histogram_count)} samples${sum}`;
}

/* ── View ──────────────────────────────────────────────────────────────── */

const COLORS = [
  'var(--service-0)',
  'var(--service-2)',
  'var(--service-1)',
  'var(--service-3)',
  'var(--series-4)',
  'var(--series-5)',
] as const;

/** One returned series as the plot, legend and table draw it. */
interface DrawnSeries {
  readonly plot: PlotSeries;
  readonly color: string;
  readonly hidden: boolean;
  readonly summary: ReturnType<typeof seriesSummary>;
}

type ResultTab = 'series' | 'points';

/** Every read behind one plot, as one: its first answer, its first problem, and a retry of what failed. */
type PlotRead = Pick<PageRead<ObserveMetricSeriesResponse>, 'data' | 'error' | 'isFetching'> & { readonly refetch: () => void };

export function MetricsView(props: PanelProps & { readonly query: PageRead<ObserveMetricPointsResponse> }) {
  const { tenant, viewer, investigation, query } = props;
  const { view } = investigation;
  const { metric } = view;
  const [picked, setPicked] = useState<ResultTab>('series');
  const reads = useQueries({ queries: plotQueries(useQueryClient(), tenant, viewer, view) });
  const percentiles = reads.length > 1;
  // Drawn together once every read has answered, so lines and axes do not shift. A refused measure leaves the others.
  const answered = reads.every((read) => read.data || read.error) ? reads.flatMap((read) => read.data ?? []) : [];
  const data = answered.at(0);
  const plotRead: PlotRead = {
    data,
    error: reads.find((read) => read.error)?.error ?? null,
    isFetching: reads.some((read) => read.isFetching),
    refetch: () => reads.filter((read) => read.error).forEach((read) => void read.refetch()),
  };

  // Hidden series belong to one metric and grouping; choosing another starts with every line shown.
  const scope = JSON.stringify([metric, view.identity, view.groupBy]);
  const [hiding, setHiding] = useState<{ readonly scope: string; readonly ids: readonly string[] }>({ scope, ids: [] });
  const hidden = hiding.scope === scope ? hiding.ids : [];
  const toggle = (id: string) =>
    setHiding({ scope, ids: hidden.includes(id) ? hidden.filter((each) => each !== id) : [...hidden, id] });

  const drawn: readonly DrawnSeries[] = answered.flatMap(({ series, effective_aggregation, unit }) => {
    const quantity: Quantity = { kind: 'metric', unit: unit ?? null };
    return series.map((each, group) => {
      const id = JSON.stringify(percentiles ? effective_aggregation : each.group_values);
      // A measure keeps its color when another one could not be read.
      const place = percentiles ? PERCENTILES.findIndex((measure) => measure === effective_aggregation) : group;
      return {
        plot: {
          id,
          label: seriesLabel(each, effective_aggregation),
          quantity,
          points: each.points.map((point) => ({ at: point.bucket_start, value: point.value ?? null })),
          dash: percentiles ? 0 : group,
        },
        color: COLORS[place % COLORS.length],
        hidden: hidden.includes(id),
        summary: seriesSummary(each.points),
      };
    });
  });

  // Without a metric there is nothing to plot, but every metric's points are still listed.
  const tab: ResultTab = metric === undefined ? 'points' : picked;
  const held = investigation.live.status === 'held' ? investigation.live.rows : undefined;
  const points = (held as readonly ObserveMetricPointRow[] | undefined) ?? query.data?.items ?? [];

  return (
    <>
      <h1 className="sr-only">Metrics</h1>
      <SidebarExtra>
        <h2 className="m-0 mx-[9px] mt-1 mb-1.5 text-[13px] font-semibold text-[var(--muted)]">Metrics</h2>
        <MetricPicker {...props} />
      </SidebarExtra>

      <Queryline {...props} data={data} />

      {metric === undefined ? (
        <EmptyState
          title="No metric selected"
          description="Choose a metric from the selector above or sidebar to plot it"
          className="shrink-0 border-b border-[var(--border)]"
        />
      ) : (
        <MetricPlot {...props} metric={metric} query={plotRead} percentiles={percentiles} drawn={drawn} onToggle={toggle} />
      )}

      <div className="flex min-h-[45px] shrink-0 flex-wrap items-center gap-x-2 border-b border-[var(--border)] px-5 text-[13px] max-[740px]:px-3">
        <Tabs
          aria-label="Results"
          value={tab}
          onChange={setPicked}
          tabs={[
            {
              id: 'series',
              disabled: metric === undefined,
              label: (
                <>
                  Series{' '}
                  {data && (
                    <span className="rounded-sm bg-[var(--surface-2)] px-[5px] py-px text-[12px] font-medium tabular-nums">
                      {fmtNumber(drawn.length)}
                    </span>
                  )}
                </>
              ),
            },
            { id: 'points', label: 'Recorded points' },
          ]}
          className="mr-auto gap-[15px] self-stretch border-b-0 [&>button]:h-[45px]"
        />
        {tab === 'series' ? (
          <span className="text-[12px] text-[var(--muted)] max-[740px]:hidden">Across displayed intervals</span>
        ) : (
          query.data && (
            <span className="flex items-center gap-1">
              <span className="px-1.5 text-[var(--text)] tabular-nums">{pageRange(points.length, investigation.pagesBefore)}</span>
              <IconButton label="Newer" title="Previous page" disabled={!investigation.canGoNewer} onClick={investigation.newer}>
                <ArrowLeft size={16} aria-hidden="true" />
              </IconButton>
              <IconButton
                label="Older"
                title="Next page"
                disabled={!query.data.next_cursor}
                onClick={() => query.data?.next_cursor && investigation.older(query.data.next_cursor)}
              >
                <ArrowRight size={16} aria-hidden="true" />
              </IconButton>
            </span>
          )
        )}
      </div>

      <div className="flex min-h-[210px] flex-1 flex-col">
        {tab === 'series' ? (
          // A failed or empty plot already says so above.
          drawn.length > 0 && <SeriesTable range={view} intervalMs={data?.interval_ms ?? null} drawn={drawn} onToggle={toggle} />
        ) : (
          <ReadState query={query} loading="Loading points…">
            {() =>
              points.length === 0 ? (
                <EmptyState title="No points in window" description="No points matched the active window and filters." className="flex-1" />
              ) : (
                <HoldRegion live={investigation.live.status} onHold={investigation.hold} className="max-h-none min-h-0 flex-1">
                  <PointsTable
                    {...props}
                    points={points}
                    onSelect={metric === undefined ? (point) => investigation.apply(selectMetric(point)) : undefined}
                  />
                </HoldRegion>
              )
            }
          </ReadState>
        )}
      </div>
    </>
  );
}

/* ── Picker ────────────────────────────────────────────────────────────── */

/** Discovered metrics by name. The sidebar and the title's menu both read it, from one cache. */
function MetricPicker({
  tenant,
  viewer,
  investigation: { view, apply },
  onPicked,
}: PanelProps & { readonly onPicked?: () => void }) {
  const [text, setText] = useState('');
  const query = useQuery(observeMetricNamesQueryOptions(tenant, viewer, namesRequest(view, useSettled(text.trim()))));
  const selected = (entry: ObserveMetricIdentity) =>
    view.identity ? identityKey(view.identity) === identityKey(entry) : view.metric === entry.metric_name;
  return (
    <div className="grid min-w-0 gap-1">
      <div className="relative mb-1">
        <Search
          size={14}
          aria-hidden="true"
          className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-[var(--muted)]"
        />
        <Input
          type="search"
          autoFocus={onPicked !== undefined}
          aria-label="Search metrics"
          placeholder="Find a metric…"
          value={text}
          onChange={(event) => setText(event.currentTarget.value)}
          className="pl-8 text-[13px]"
        />
      </div>
      <ReadState query={query} loading="Loading metrics…">
        {({ items }) => (
          <>
            {view.metric && !items.some(selected) && (
              <p className="m-0 rounded-md bg-[var(--declare-soft)] px-[7px] py-1.5 text-[12px] text-[var(--declare)]">
                <span className="font-medium [overflow-wrap:anywhere]">{view.metric}</span>
                <span className="block text-[var(--muted)]">Selected; not in this list</span>
              </p>
            )}
            {items.length === 0 ? (
              <p className="m-0 px-[7px] py-1.5 text-[12px] text-[var(--muted)]">No metrics in this window</p>
            ) : (
              <ul className="m-0 grid list-none gap-[3px] p-0">
                {items.map((entry) => {
                  const active = selected(entry);
                  const shared = items.filter((each) => each.metric_name === entry.metric_name).length > 1;
                  return (
                    <li key={identityKey(entry)}>
                      <button
                        type="button"
                        aria-pressed={active}
                        title={identityDetail(entry)}
                        onClick={() => {
                          apply(selectMetric(entry));
                          onPicked?.();
                        }}
                        className={cn(
                          'grid w-full cursor-pointer gap-0.5 rounded-md border-0 bg-transparent px-[7px] py-1.5 text-left text-[12px] text-[var(--text)] hover:bg-[var(--declare-soft)] hover:text-[var(--declare)]',
                          active && 'bg-[var(--declare-soft)] text-[var(--declare)]',
                          FOCUS,
                          'focus-visible:-outline-offset-2',
                        )}
                      >
                        <span className="leading-[1.35] font-medium tracking-[-0.015em] [overflow-wrap:anywhere]">{entry.metric_name}</span>
                        <span className="text-[var(--muted)]">{shared ? identityDetail(entry) : instrumentLabel(entry)}</span>
                      </button>
                    </li>
                  );
                })}
              </ul>
            )}
          </>
        )}
      </ReadState>
    </div>
  );
}

/* ── Queryline ─────────────────────────────────────────────────────────── */

const FIELD = 'relative inline-flex h-8 items-center gap-1.5 rounded-md border border-[var(--border)] pl-2.5 text-[13px] text-[var(--muted)]';
const FIELD_SELECT = 'h-full w-auto appearance-none rounded-l-none border-0 bg-transparent pr-7 pl-0 text-[13px] font-medium';

/** Which metric is plotted, and how its points are combined. */
function Queryline(props: PanelProps & { readonly data: ObserveMetricSeriesResponse | undefined }) {
  const { tenant, viewer, investigation, data } = props;
  const { view, apply } = investigation;
  // The picker's own first page, so finding a name's other identities costs no read of its own.
  const names = useQuery(observeMetricNamesQueryOptions(tenant, viewer, namesRequest(view, '')));
  const identities = (names.data?.items ?? []).filter((each) => each.metric_name === view.metric);
  const instrument: Instrument | undefined = view.identity ?? data ?? (identities.length === 1 ? identities[0] : undefined);
  const aggregations = aggregationsFor(instrument?.metric_type);
  const histogram = instrument?.metric_type === 'histogram';
  const percentiles = histogram && !view.groupBy;
  const aggregation = view.agg ?? (histogram ? 'p95' : (data?.effective_aggregation ?? 'avg'));
  return (
    // Raised so its menus open over the results below.
    <div className="relative z-[6] flex shrink-0 flex-wrap items-center gap-2.5 border-b border-[var(--border)] px-5 py-3.5 max-[740px]:px-3 max-[740px]:py-2.5">
      <Dropdown
        panelLabel="Choose a metric"
        triggerVariant="ghost"
        triggerClassName="-ml-1.5 h-auto min-h-8 max-w-[min(620px,calc(100vw-30px))] px-1.5 text-left text-[16px] leading-[1.3] font-semibold tracking-[-0.02em] whitespace-normal text-[var(--text)]"
        className="max-h-[60vh] w-[min(415px,calc(100vw-24px))] overflow-y-auto p-2"
        trigger={
          <>
            <span className="[overflow-wrap:anywhere]">{view.metric ?? 'Select a metric'}</span>
            <ChevronDown size={15} aria-hidden="true" className="shrink-0" />
          </>
        }
      >
        {(close) => <MetricPicker {...props} onPicked={close} />}
      </Dropdown>
      {view.metric && (
        <>
          {identities.length > 1 ? (
            <Select
              aria-label="Metric identity"
              value={view.identity ? identityKey(view.identity) : ''}
              onChange={(event) => {
                const next = identities.find((each) => identityKey(each) === event.currentTarget.value);
                if (next) apply({ identity: identityOf(next), agg: undefined, groupBy: undefined });
              }}
              className="w-auto text-[12px]"
            >
              {!identities.some((each) => view.identity && identityKey(view.identity) === identityKey(each)) && (
                <option value={view.identity ? identityKey(view.identity) : ''}>
                  {view.identity ? identityDetail(view.identity) : 'Choose an instrument'}
                </option>
              )}
              {identities.map((each) => (
                <option key={identityKey(each)} value={identityKey(each)}>
                  {identityDetail(each)}
                </option>
              ))}
            </Select>
          ) : (
            instrument?.metric_type && <span className="text-[12px] text-[var(--muted)]">{instrumentLabel(instrument)}</span>
          )}
          <div className="ml-auto flex flex-wrap items-center gap-2 max-[740px]:ml-0">
            <label className={FIELD}>
              {histogram && view.groupBy ? 'Measure' : 'View'}
              <Select
                aria-label="Metric aggregation"
                value={percentiles && !view.agg ? 'percentiles' : aggregation}
                onChange={(event) => apply({ agg: METRIC_AGGREGATIONS.find((each) => each === event.currentTarget.value) })}
                className={FIELD_SELECT}
              >
                {percentiles && <option value="percentiles">Percentiles</option>}
                {/* A linked aggregation this metric does not support stays named beside the refusal it caused. */}
                {(aggregations.includes(aggregation) ? aggregations : [aggregation, ...aggregations]).map((each) => (
                  <option key={each} value={each}>
                    {AGGREGATION_LABELS[each]}
                  </option>
                ))}
              </Select>
              <ChevronDown size={13} aria-hidden="true" className="pointer-events-none absolute right-2.5" />
            </label>
            <Dropdown
              align="end"
              panelLabel="Group metric series by"
              triggerLabel={`Group by ${view.groupBy?.join(', ') ?? 'None'}`}
              triggerClassName="gap-1.5 px-2.5 text-[13px]"
              className="max-h-[360px] w-[260px] overflow-y-auto max-[740px]:right-auto max-[740px]:left-0"
              trigger={
                <>
                  <span className="font-normal text-[var(--muted)]">Group by</span>
                  <span title={view.groupBy?.join(', ')} className="max-w-[200px] truncate">
                    {view.groupBy?.join(', ') ?? 'None'}
                  </span>
                  <ChevronDown size={13} aria-hidden="true" className="text-[var(--muted)]" />
                </>
              }
            >
              {() => <GroupKeys {...props} metric={view.metric ?? ''} />}
            </Dropdown>
          </div>
        </>
      )}
    </div>
  );
}

/** Keys the metric can be split by, in the order chosen. Mounted, and so read, only while the menu is open. */
function GroupKeys({ tenant, viewer, investigation: { view, apply }, metric }: PanelProps & { readonly metric: string }) {
  const query = useQuery(
    observeMetricGroupKeysQueryOptions(tenant, viewer, {
      ...windowRequest(view),
      metric_name: metric,
      ...(view.identity ? { identity: view.identity } : {}),
    }),
  );
  const groups = view.groupBy ?? [];
  const row = 'flex h-[30px] w-full min-w-0 cursor-pointer items-center rounded-md px-2 text-[13px] hover:bg-[var(--declare-soft)]';
  return (
    <>
      <button
        type="button"
        onClick={() => apply({ groupBy: undefined })}
        className={cn(row, 'border-0 bg-transparent text-left text-[var(--text)]', FOCUS, 'focus-visible:-outline-offset-2')}
      >
        None
      </button>
      <ReadState query={query} loading="Loading keys…">
        {({ keys }) =>
          // A chosen key stays removable even when this window no longer reports it.
          [...new Set([...groups, ...keys])].map((key) => (
            <Checkbox
              key={key}
              checked={groups.includes(key)}
              onChange={() => {
                const next = groups.includes(key) ? groups.filter((each) => each !== key) : [...groups, key];
                apply({ groupBy: next.length > 0 ? next : undefined });
              }}
              label={
                <span title={key} className="truncate">
                  {key}
                </span>
              }
              className={cn(row, '[&>input]:shrink-0')}
            />
          ))
        }
      </ReadState>
    </>
  );
}

/* ── Plot ──────────────────────────────────────────────────────────────── */

const PLOT_HEIGHT = 220;

/** A colored mark and its series name; pressing it hides or shows the line. */
function SeriesToggle({
  series: { plot, color, hidden },
  onToggle,
  className,
  children,
  ...data
}: {
  readonly series: DrawnSeries;
  readonly onToggle: (id: string) => void;
  readonly className?: string;
  readonly children?: ReactNode;
  readonly 'data-legend-series'?: string;
}) {
  return (
    <button
      {...data}
      type="button"
      aria-pressed={!hidden}
      title={`${hidden ? 'Show' : 'Hide'} ${plot.label}`}
      onClick={() => onToggle(plot.id)}
      className={cn(
        'inline-flex max-w-full cursor-pointer items-center gap-2 rounded-sm border-0 bg-transparent p-0 text-left text-[13px] font-medium text-[var(--text)] hover:text-[var(--declare)]',
        hidden && 'line-through opacity-45',
        FOCUS,
        className,
      )}
    >
      <span aria-hidden="true" className="h-[3px] w-[15px] shrink-0 rounded-[2px]" style={{ backgroundColor: color }} />
      <span className="truncate">{plot.label}</span>
    </button>
  );
}

function MetricPlot({
  timeZone,
  investigation,
  metric,
  query,
  percentiles,
  drawn,
  onToggle,
}: Pick<PanelProps, 'timeZone' | 'investigation'> & {
  readonly metric: string;
  readonly query: PlotRead;
  readonly percentiles: boolean;
  readonly drawn: readonly DrawnSeries[];
  readonly onToggle: (id: string) => void;
}) {
  const { view, brush } = investigation;
  const shown = drawn.filter((each) => !each.hidden);
  return (
    <section
      aria-label="Metric plot"
      className="shrink-0 border-b border-[var(--border)] px-5 pt-4 pb-3 max-[740px]:px-3 max-[740px]:pt-3"
    >
      <ReadState query={query} loading="Loading series…">
        {(data) => {
          const aggregation = data.effective_aggregation;
          return (
            <>
              <div className="mb-2 flex min-h-6 flex-wrap items-center gap-x-3 gap-y-1 text-[12px] text-[var(--muted)]">
                <b className="text-[13px] font-medium text-[var(--text)]">
                  {[percentiles ? 'Percentiles' : AGGREGATION_LABELS[aggregation], data.unit].filter(Boolean).join(' · ')}
                </b>
                <span className="ml-auto" />
                <ResetZoom investigation={investigation} />
                <span>{fmtInterval(data.interval_ms)} intervals</span>
              </div>
              {data.truncated && (
                <Notice
                  tone="info"
                  title="Not every series is shown"
                  detail="More groups matched than can be plotted; the most active are shown."
                  className="mb-2"
                />
              )}
              {drawn.length === 0 ? (
                <EmptyState title="No series points" description="This metric has no points in the active window and filters." />
              ) : shown.length === 0 ? (
                <div className="flex items-center justify-center text-[12px] text-[var(--muted)]" style={{ height: PLOT_HEIGHT }}>
                  Every series is hidden
                </div>
              ) : (
                <TimelineChart
                  ariaLabel={`Metric ${metric}`}
                  timeZone={timeZone}
                  onBrush={brush}
                  height={PLOT_HEIGHT}
                  legend={false}
                  colors={shown.map(({ color }) => color)}
                  plot={{
                    from: view.from,
                    to: view.to,
                    intervalMs: data.interval_ms,
                    mark: 'line',
                    series: shown.map(({ plot }) => plot),
                  }}
                />
              )}
              <div className="mt-2.5 flex flex-wrap items-center gap-x-[19px] gap-y-1.5">
                {drawn.map((series) => (
                  <SeriesToggle key={series.plot.id} data-legend-series={series.plot.id} series={series} onToggle={onToggle} />
                ))}
                {data.metric_type === 'histogram' && (percentiles || aggregation.startsWith('p')) && (
                  <span className="ml-auto text-[12px] text-[var(--muted)] max-[1100px]:hidden">
                    Percentiles estimated from histogram buckets
                  </span>
                )}
              </div>
            </>
          );
        }}
      </ReadState>
    </section>
  );
}

/* ── Tables ────────────────────────────────────────────────────────────── */

const HEAD = 'border-b-0 shadow-[inset_0_-1px_0_var(--border)]';
const TH = 'px-3 text-[12px] whitespace-nowrap first:pl-5 last:pr-5 max-[740px]:px-2 max-[740px]:first:pl-3 max-[740px]:last:pr-3';
const TD =
  'px-3 py-0 text-[13px] text-[var(--text)] tabular-nums first:pl-5 last:pr-5 max-[740px]:px-2 max-[740px]:text-[12px] max-[740px]:first:pl-3 max-[740px]:last:pr-3';

function SeriesTable({
  range,
  intervalMs,
  drawn,
  onToggle,
}: {
  readonly range: UtcRange;
  readonly intervalMs: number | null;
  readonly drawn: readonly DrawnSeries[];
  readonly onToggle: (id: string) => void;
}) {
  return (
    <table aria-label="Series" className="w-full border-collapse text-left">
      <TableHead className={HEAD}>
        <tr>
          <th scope="col" className={TH}>
            Measure
          </th>
          <th scope="col" className={cn(TH, 'max-[740px]:hidden')}>
            Trend
          </th>
          {['Latest', 'Min', 'Max'].map((label) => (
            <th key={label} scope="col" className={cn(TH, 'text-right')}>
              {label}
            </th>
          ))}
        </tr>
      </TableHead>
      <tbody>
        {drawn.map((series) => {
          const { plot, color, summary } = series;
          return (
            <TableRow key={plot.id} className="border-[var(--border-soft)]">
              <td className={cn(TD, 'h-[38px] max-w-[420px]')}>
                <SeriesToggle series={series} onToggle={onToggle} />
              </td>
              <td className={cn(TD, 'max-[740px]:hidden')}>
                <Sparkline
                  ariaLabel={`${plot.label} over time`}
                  colors={[color]}
                  className="w-[135px]"
                  plot={{ from: range.from, to: range.to, intervalMs, mark: 'line', series: [plot] }}
                />
              </td>
              {(['latest', 'min', 'max'] as const).map((key) => (
                <td key={key} className={cn(TD, 'text-right whitespace-nowrap')}>
                  {summary ? formatQuantity(summary[key], plot.quantity) : '—'}
                </td>
              ))}
            </TableRow>
          );
        })}
      </tbody>
    </table>
  );
}

function PointsTable({
  timeZone,
  points,
  onSelect,
}: Pick<PanelProps, 'timeZone'> & {
  readonly points: readonly ObserveMetricPointRow[];
  /** Plots a row's metric; absent while one is plotted, since every row is then that metric. */
  readonly onSelect?: (point: ObserveMetricPointRow) => void;
}) {
  return (
    <table aria-label="Recorded points" className="w-full min-w-[640px] border-collapse text-left">
      <TableHead className={HEAD}>
        <tr>
          {['Timestamp', 'Metric', 'Service'].map((label) => (
            <th key={label} scope="col" className={TH}>
              {label}
            </th>
          ))}
          <th scope="col" className={cn(TH, 'text-right')}>
            Value
          </th>
          <th scope="col" className={TH}>
            Unit
          </th>
        </tr>
      </TableHead>
      <tbody>
        {points.map((point) => (
          <TableRow key={point.row_id} className="border-[var(--border-soft)]">
            <td className={cn(TD, 'font-mono text-[12px] whitespace-nowrap text-[var(--muted)]')}>{fmtTimestamp(point.timestamp, timeZone)}</td>
            <td className={cn(TD, '[overflow-wrap:anywhere]')}>
              {onSelect ? (
                <button
                  type="button"
                  title={`Plot ${point.metric_name}`}
                  onClick={() => onSelect(point)}
                  className={cn(
                    'cursor-pointer rounded-sm border-0 bg-transparent p-0 text-left font-medium text-[var(--declare)] hover:underline',
                    FOCUS,
                  )}
                >
                  {point.metric_name}
                </button>
              ) : (
                point.metric_name
              )}
            </td>
            <td className={TD}>{point.service_name ?? '—'}</td>
            <td className={cn(TD, 'text-right whitespace-nowrap')}>{pointValue(point)}</td>
            <td className={TD}>{point.unit || '—'}</td>
          </TableRow>
        ))}
      </tbody>
    </table>
  );
}
