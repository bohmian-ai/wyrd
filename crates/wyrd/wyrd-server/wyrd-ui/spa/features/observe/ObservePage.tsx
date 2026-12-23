/**
 * Observe workbench: overview, logs, traces, spans, metrics, and Browser RUM
 * for one window.
 *
 * Every panel reads its own requests, so one failure leaves the rest usable.
 * Controls that need discovery (selectors, attributes, group keys) read nothing
 * until they are opened.
 */
import { useEffect, useMemo, useState, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useQueries, useQuery, type UseQueryResult } from '@tanstack/react-query';
import { Download, Filter, WrapText, X } from 'lucide-react';
import { MultiSeriesChart, TimelineChart, formatQuantity, type PlotSeries, type Quantity } from '@spa/components/Charts';
import {
  FacetRail,
  HoldRegion,
  PageControls,
  PhaseNotice,
  PredicateBar,
  ReadState,
} from '@spa/components/FacetRail';
import { InvestigationBar } from '@spa/components/InvestigationBar';
import {
  Badge,
  Button,
  Checkbox,
  Drawer,
  EmptyState,
  Input,
  KeyValueList,
  MetricCard,
  Notice,
  PageHeader,
  ProblemNotice,
  Section,
  Select,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type {
  ObserveLogRow,
  ObserveLogsSearchRequest,
  ObserveLogsSearchResponse,
  ObserveMetricIdentity,
  ObserveMetricNameEntry,
  ObserveMetricPointRow,
  ObserveMetricPointsRequest,
  ObserveMetricPointsResponse,
  ObserveMetricSeries,
  ObserveMetricSeriesRequest,
  ObserveOverviewSectionKind,
  ObserveOverviewSectionResponse,
  ObserveShortLinkState,
  ObserveSignalKind,
  ObserveSpansSearchResponse,
  ObserveTracesSearchRequest,
  ObserveTracesSearchResponse,
  RumEvent,
  RumExplorerQuery,
  ShortLinkTargetObserve,
  TraceOriginState,
} from '@spa/generated/contracts';
import { fmtCount, fmtDuration, fmtNumber, fmtShortId } from '@spa/lib/format';
import {
  LOG_COLUMNS,
  LOG_FACETS,
  METRIC_AGGREGATIONS,
  OBSERVE_DEFAULT_RANGE_MS,
  RUM_TABS,
  TRACE_FACETS,
  TRACE_SORTS,
  observeFilters,
  observeSearchFromLink,
  parseObserveSearch,
  traceOrigin,
  useInvestigationLifecycle,
  useSettled,
  withDefaultRange,
  type InvestigationLifecycle,
  type InvestigationReads,
  type LogColumn,
  type ObserveFacet,
  type ObserveSearch,
  type ObserveSelectionKey,
  type ObserveTab,
} from '@spa/lib/investigation';
import {
  facetFieldQueryOptions,
  observeAttributeKeysQueryOptions,
  observeLogDetailQueryOptions,
  observeLogsSearchQueryOptions,
  observeLogsTimelineQueryOptions,
  observeMetricGroupKeysQueryOptions,
  observeMetricNamesQueryOptions,
  observeMetricPointsQueryOptions,
  observeMetricSeriesQueryOptions,
  observeOverviewSectionQueryOptions,
  observeOverviewSelectorsQueryOptions,
  observeSpansSearchQueryOptions,
  observeTracesSearchQueryOptions,
  observeTracesSummaryQueryOptions,
  rumExplorerQueryOptions,
  type FacetKeyInput,
} from '@spa/lib/queries';
import {
  fmtTimestamp,
  readTimeZoneMode,
  writeTimeZoneMode,
  type TimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

type AppliedObserveSearch = ObserveSearch & UtcRange;
type ObserveInvestigation = InvestigationLifecycle<AppliedObserveSearch, ObserveLogRow>;

/** What every panel needs to read its own data and change the investigation. */
interface PanelProps {
  readonly tenant: string;
  readonly viewer: string;
  readonly base: string;
  readonly timeZone: TimeZoneMode;
  readonly investigation: ObserveInvestigation;
}

type PageRead<T> = Pick<UseQueryResult<T, Error>, 'data' | 'error' | 'isFetching' | 'refetch'>;

const OVERVIEW_SECTIONS: readonly { readonly id: ObserveOverviewSectionKind; readonly title: string }[] = [
  { id: 'trace_totals', title: 'Traces' },
  { id: 'log_totals', title: 'Logs' },
  { id: 'service_count', title: 'Active services' },
  { id: 'requests', title: 'Request volume' },
  { id: 'error_rate', title: 'Error rate' },
  { id: 'latency', title: 'Latency' },
  { id: 'services', title: 'Top services' },
  { id: 'failures', title: 'Recent failures' },
];

const TAB_LABELS: readonly { readonly id: ObserveTab; readonly label: string }[] = [
  { id: 'overview', label: 'Overview' },
  { id: 'logs', label: 'Logs' },
  { id: 'traces', label: 'Traces' },
  { id: 'spans', label: 'Spans' },
  { id: 'metrics', label: 'Metrics' },
  { id: 'rum', label: 'Browser RUM' },
];

const FACETS: Readonly<Record<ObserveFacet, { readonly title: string; readonly key: ObserveSelectionKey }>> = {
  service_name: { title: 'Service', key: 'service' },
  severity_text: { title: 'Severity', key: 'severity' },
  deployment_environment: { title: 'Environment', key: 'env' },
  status_code: { title: 'Status', key: 'status' },
  kind: { title: 'Kind', key: 'kind' },
  gen_ai_request_model: { title: 'GenAI Model', key: 'model' },
  http_request_method: { title: 'HTTP Method', key: 'method' },
};

const COUNT: Quantity = { kind: 'count' };
const TABLE_HEAD = 'border-b border-[var(--border-soft)] text-[11px] uppercase text-[var(--muted)]';
const TRACE_LINK = 'font-mono text-[12px] text-[var(--declare)] no-underline hover:underline';

const parseSearch = (raw: object) =>
  withDefaultRange(parseObserveSearch({ ...raw }), OBSERVE_DEFAULT_RANGE_MS);

/* ── Requests ──────────────────────────────────────────────────────────── */

function logsRequest(search: AppliedObserveSearch): ObserveLogsSearchRequest {
  return {
    from: search.from,
    to: search.to,
    filters: observeFilters(search, 'logs'),
    direction: search.dir ?? 'desc',
    limit: 50,
    ...(search.cursor ? { cursor: search.cursor } : {}),
  };
}

function tracesRequest(search: AppliedObserveSearch, tab: 'traces' | 'spans'): ObserveTracesSearchRequest {
  return {
    from: search.from,
    to: search.to,
    filters: observeFilters(search, tab),
    sort: search.sort ?? 'start_time',
    direction: search.dir ?? 'desc',
    limit: 50,
    ...(search.cursor ? { cursor: search.cursor } : {}),
  };
}

function windowRequest(search: AppliedObserveSearch, tab: ObserveTab) {
  return { from: search.from, to: search.to, filters: observeFilters(search, tab) };
}

function pointsRequest(search: AppliedObserveSearch): ObserveMetricPointsRequest {
  return {
    ...windowRequest(search, 'metrics'),
    ...(search.metric ? { metric_name: search.metric } : {}),
    ...(search.identity ? { identity: search.identity } : {}),
    limit: 50,
    ...(search.cursor ? { cursor: search.cursor } : {}),
  };
}

function seriesRequest(search: AppliedObserveSearch, metric: string): ObserveMetricSeriesRequest {
  return {
    ...windowRequest(search, 'metrics'),
    metric_name: metric,
    ...(search.identity ? { identity: search.identity } : {}),
    ...(search.agg ? { aggregation: search.agg } : {}),
    ...(search.groupBy ? { group_by: search.groupBy } : {}),
  };
}

function namesRequest(search: AppliedObserveSearch, text: string) {
  return { ...windowRequest(search, 'metrics'), limit: 100, ...(text ? { search: text } : {}) };
}

function rumRequest(search: AppliedObserveSearch): RumExplorerQuery {
  return {
    app: search.rumApp ?? null,
    applications: true,
    cursor: search.rumCursor ?? null,
    error: null,
    error_type: search.rumErrorType ?? null,
    event_cursor: search.rumEventCursor ?? null,
    from: search.from,
    message: search.rumError ?? null,
    occurrence_cursor: search.rumOccurrenceCursor ?? null,
    page: null,
    session: search.rumSession ?? null,
    tab: search.rumTab ?? 'sessions',
    to: search.to,
  };
}

type FacetTab = 'logs' | 'traces' | 'spans';

function expandedFacets(search: AppliedObserveSearch, tab: FacetTab): readonly ObserveFacet[] {
  return search.facets ?? (tab === 'logs' ? ['service_name', 'severity_text'] : ['service_name', 'status_code']);
}

function facetInput(search: AppliedObserveSearch, tab: FacetTab, field: ObserveFacet): FacetKeyInput {
  return {
    domain: 'observe',
    signal: tab,
    field,
    ...windowRequest(search, tab),
    search: '',
    limit: 10,
    cursor: null,
  };
}

function pageReads(tenant: string, viewer: string, search: AppliedObserveSearch): InvestigationReads {
  const tab = search.tab ?? 'overview';
  const facets = (signal: FacetTab) =>
    search.facetOpen === 0
      ? []
      : expandedFacets(search, signal).map((field) =>
          facetFieldQueryOptions(tenant, viewer, facetInput(search, signal, field)),
        );
  switch (tab) {
    case 'overview':
      return { population: null, support: [] };
    case 'logs':
      return {
        population: observeLogsSearchQueryOptions(tenant, viewer, logsRequest(search)),
        support: [observeLogsTimelineQueryOptions(tenant, viewer, windowRequest(search, tab)), ...facets(tab)],
      };
    case 'traces':
      return {
        population: observeTracesSearchQueryOptions(tenant, viewer, tracesRequest(search, tab)),
        support: [observeTracesSummaryQueryOptions(tenant, viewer, windowRequest(search, tab)), ...facets(tab)],
      };
    case 'spans':
      return {
        population: observeSpansSearchQueryOptions(tenant, viewer, tracesRequest(search, tab)),
        support: [observeTracesSummaryQueryOptions(tenant, viewer, windowRequest(search, tab)), ...facets(tab)],
      };
    case 'metrics':
      return {
        population: observeMetricPointsQueryOptions(tenant, viewer, pointsRequest(search)),
        support: search.metric
          ? [observeMetricSeriesQueryOptions(tenant, viewer, seriesRequest(search, search.metric))]
          : [],
      };
    case 'rum':
      return { population: rumExplorerQueryOptions(tenant, viewer, rumRequest(search)), support: [] };
  }
}

function shareTarget(search: AppliedObserveSearch): ShortLinkTargetObserve {
  return {
    route_kind: 'observe',
    tab: search.tab ?? 'overview',
    from: search.from,
    to: search.to,
    where_sql: search.where,
    services: search.service,
    environments: search.env,
    severities: search.severity,
    statuses: search.status,
    kinds: search.kind,
    gen_ai_models: search.model,
    http_methods: search.method,
    operations: search.operation,
    trace_id: search.traceId,
    span_id: search.spanId,
    min_duration_ms: search.minMs,
    max_duration_ms: search.maxMs,
    metric: search.metric,
    metric_identity: search.identity,
    aggregation: search.agg,
    group_by: search.groupBy,
    sort: search.sort,
    dir: search.dir,
    cursor: search.cursor,
    facets: search.facets,
    facet_open: search.facetOpen === 0 ? false : undefined,
    cols: search.cols,
    wrap: search.wrap === 1 ? true : undefined,
    log: search.log,
    rum_app: search.rumApp,
    rum_tab: search.rumTab,
    rum_session: search.rumSession,
    rum_error: search.rumError,
    rum_error_type: search.rumErrorType,
    rum_cursor: search.rumCursor,
    rum_event_cursor: search.rumEventCursor,
    rum_occurrence_cursor: search.rumOccurrenceCursor,
  };
}

/* ── Shared pieces ─────────────────────────────────────────────────────── */

function toggled<T extends string>(values: readonly T[] | undefined, value: T): T[] {
  return values?.includes(value) ? values.filter((each) => each !== value) : [...(values ?? []), value];
}

/** Toggle one filter value; an emptied selection is no selection. */
function selectionPatch(
  search: AppliedObserveSearch,
  key: ObserveSelectionKey,
  value: string,
): Partial<ObserveSearch> {
  const next = toggled(search[key], value);
  const patch: Partial<ObserveSearch> = {};
  patch[key] = next.length > 0 ? next : undefined;
  return patch;
}

function countSeries<T extends { readonly bucket_start: string }>(
  id: string,
  label: string,
  buckets: readonly T[],
  value: (bucket: T) => number | null | undefined,
  quantity: Quantity = COUNT,
): PlotSeries {
  return {
    id,
    label,
    quantity,
    points: buckets.map((bucket) => ({ at: bucket.bucket_start, value: value(bucket) ?? null })),
  };
}

function TraceLink({
  base,
  traceId,
  spanId,
  origin,
  children,
}: {
  readonly base: string;
  readonly traceId: string;
  readonly spanId?: string | null;
  readonly origin?: TraceOriginState;
  readonly children: ReactNode;
}) {
  return (
    <Link
      to={`${base}/observe/traces/${encodeURIComponent(traceId)}` as never}
      search={{ ...(spanId ? { span: spanId } : {}), ...(origin ? { origin } : {}) } as never}
      onClick={(event) => event.stopPropagation()}
      className={TRACE_LINK}
    >
      {children}
    </Link>
  );
}

function downloadCsv(filename: string, headers: readonly string[], rows: readonly (readonly string[])[]) {
  const quote = (value: string) => `"${value.replaceAll('"', '""')}"`;
  const lines = [headers, ...rows].map((row) => row.map(quote).join(','));
  const url = URL.createObjectURL(new Blob([lines.join('\n')], { type: 'text/csv;charset=utf-8' }));
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  URL.revokeObjectURL(url);
}

/* ── Page ──────────────────────────────────────────────────────────────── */

export default function ObservePage({
  search,
  shortLinkOverride,
}: {
  readonly search?: ObserveSearch;
  readonly shortLinkOverride?: ObserveShortLinkState;
}) {
  const session = useTenantSession();
  const applied = useMemo(
    () =>
      shortLinkOverride
        ? withDefaultRange(observeSearchFromLink(shortLinkOverride), OBSERVE_DEFAULT_RANGE_MS)
        : parseSearch(search ?? {}),
    [search, shortLinkOverride],
  );
  if (!applied.ok) {
    return (
      <>
        <PageHeader title="Observe" />
        <div className="max-w-[640px] p-6">
          <ProblemNotice problem={applied.problem} />
        </div>
      </>
    );
  }
  return (
    <ObserveWorkbench
      key={`${session.tenant}:${session.principal_id}`}
      tenant={session.tenant}
      viewer={session.principal_id}
      applied={applied.value}
    />
  );
}

function ObserveWorkbench({
  tenant,
  viewer,
  applied,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly applied: AppliedObserveSearch;
}) {
  const base = `/t/${encodeURIComponent(tenant)}`;
  const [timeZone, setTimeZone] = useState<TimeZoneMode>(readTimeZoneMode);
  const investigation = useInvestigationLifecycle<AppliedObserveSearch, ObserveLogRow>({
    applied,
    path: `${base}/observe`,
    parse: parseSearch,
    reads: (search) => pageReads(tenant, viewer, search),
    rowIdentity: (row) => row.row_id,
  });
  const { view, live, hold } = investigation;
  const tab = view.tab ?? 'overview';

  const logsQuery = useQuery({
    ...observeLogsSearchQueryOptions(tenant, viewer, logsRequest(view)),
    enabled: tab === 'logs',
  });
  const tracesQuery = useQuery({
    ...observeTracesSearchQueryOptions(tenant, viewer, tracesRequest(view, 'traces')),
    enabled: tab === 'traces',
  });
  const spansQuery = useQuery({
    ...observeSpansSearchQueryOptions(tenant, viewer, tracesRequest(view, 'spans')),
    enabled: tab === 'spans',
  });
  const pointsQuery = useQuery({
    ...observeMetricPointsQueryOptions(tenant, viewer, pointsRequest(view)),
    enabled: tab === 'metrics',
  });
  const executed = {
    overview: undefined,
    logs: logsQuery.data,
    traces: tracesQuery.data,
    spans: spansQuery.data,
    metrics: pointsQuery.data,
    rum: undefined,
  }[tab];

  // An open record is being read, so live rows behind it stay where they are.
  const detailOpen = tab === 'logs' && view.log !== undefined;
  useEffect(() => {
    hold('detail', detailOpen);
    // `hold` acts on the latest state; only opening and closing the record matters here.
  }, [detailOpen]);

  const panel: PanelProps = { tenant, viewer, base, timeZone, investigation };
  const liveControls =
    tab === 'logs'
      ? {
          live: live.status !== 'paused',
          onLiveToggle: investigation.setLive,
          liveHeld: live.status === 'held',
          liveArrivals: live.status === 'held' ? live.arrivals.size : 0,
          onLiveResume: investigation.resume,
        }
      : {};

  return (
    <div className="flex min-h-full flex-col">
      <PageHeader
        title="Observe"
        eyebrow={`telemetry · ${tenant}`}
        actions={
          <InvestigationBar
            tenantKey={tenant}
            range={view}
            onRangeChange={({ from, to }) => investigation.apply({ from, to })}
            canResetRange={investigation.canResetZoom}
            onResetRange={investigation.resetZoom}
            timeZone={timeZone}
            onTimeZoneChange={(next) => {
              setTimeZone(next);
              writeTimeZoneMode(next);
            }}
            {...liveControls}
            shareTarget={() => shareTarget(view)}
            openInQuery={
              executed?.executed_sql
                ? { sql: executed.executed_sql, params: executed.executed_params }
                : undefined
            }
          />
        }
      />

      <Tabs
        aria-label="Observe signals"
        value={tab}
        onChange={(next) =>
          investigation.visit({
            tab: next,
            sort: undefined,
            facets: undefined,
            log: undefined,
          })
        }
        className="px-6"
        tabs={TAB_LABELS}
      />

      {tab === 'overview' || tab === 'rum' ? (
        <div className="px-6 pt-3 empty:hidden">
          <PhaseNotice phase={investigation.phase} />
        </div>
      ) : (
        <PredicateBar
          ariaLabel="Observe WHERE filter"
          placeholder="WHERE predicate, e.g. service_name = 'api' AND attributes ->> 'http.method' = 'POST'"
          phase={investigation.phase}
          committed={view.where}
          draft={investigation.draft}
          onDraft={investigation.setDraft}
          onApply={investigation.applyDraft}
        >
          <AttributePicker key={tab} {...panel} signal={tab} />
        </PredicateBar>
      )}

      {tab === 'overview' && <OverviewPanel {...panel} />}
      {tab === 'logs' && (
        <FacetedPanel {...panel} tab={tab}>
          <LogsPanel {...panel} query={logsQuery} />
        </FacetedPanel>
      )}
      {(tab === 'traces' || tab === 'spans') && (
        <FacetedPanel {...panel} tab={tab}>
          <TraceActivity {...panel} tab={tab} />
          {tab === 'traces' ? (
            <TracesTable {...panel} query={tracesQuery} />
          ) : (
            <SpansTable {...panel} query={spansQuery} />
          )}
        </FacetedPanel>
      )}
      {tab === 'metrics' && <MetricsPanel {...panel} query={pointsQuery} />}
      {tab === 'rum' && <RumPanel {...panel} />}
    </div>
  );
}

/** Attribute discovery. It reads only while open, and a predicate can always be typed without it. */
function AttributePicker({
  tenant,
  viewer,
  investigation,
  signal,
}: PanelProps & { readonly signal: ObserveSignalKind }) {
  const [open, setOpen] = useState(false);
  const [text, setText] = useState('');
  const search = useSettled(text.trim());
  const { view, draft, setDraft } = investigation;
  const query = useQuery({
    ...observeAttributeKeysQueryOptions(tenant, viewer, {
      signal,
      from: view.from,
      to: view.to,
      limit: 50,
      ...(search ? { search } : {}),
    }),
    enabled: open,
  });
  return (
    <div className="relative">
      <Button type="button" size="sm" aria-expanded={open} onClick={() => setOpen(!open)}>
        Attributes…
      </Button>
      {open && (
        <div className="absolute left-0 top-full z-20 mt-1 grid w-[320px] gap-2 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-2">
          <Input
            type="search"
            aria-label="Search attributes"
            placeholder="Search attributes…"
            value={text}
            onChange={(event) => setText(event.currentTarget.value)}
            className="h-7 text-[12px]"
          />
          <ReadState query={query} loading="Loading attributes…">
            {(data) =>
              data.keys.length === 0 ? (
                <p className="m-0 text-[12px] text-[var(--muted)]">No attributes in this window.</p>
              ) : (
                <ul className="m-0 max-h-[240px] list-none overflow-auto p-0">
                  {data.keys.map(({ column, key }) => (
                    <li key={`${column}:${key}`}>
                      <button
                        type="button"
                        onClick={() => {
                          const term = `${column} ->> '${key.replaceAll("'", "''")}' = ''`;
                          setDraft(draft.trim() ? `${draft} AND ${term}` : term);
                          setOpen(false);
                        }}
                        className="w-full cursor-pointer truncate border-0 bg-transparent px-1.5 py-1 text-left font-mono text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]"
                      >
                        {column}.{key}
                      </button>
                    </li>
                  ))}
                </ul>
              )
            }
          </ReadState>
        </div>
      )}
    </div>
  );
}

function FacetedPanel({
  tenant,
  viewer,
  investigation,
  tab,
  children,
}: PanelProps & { readonly tab: FacetTab; readonly children: ReactNode }) {
  const { view, apply, show } = investigation;
  const expanded = expandedFacets(view, tab);
  const fields: readonly ObserveFacet[] = tab === 'logs' ? LOG_FACETS : TRACE_FACETS;
  return (
    <div className="flex min-h-0 flex-1">
      <FacetRail
        key={tab}
        tenantKey={tenant}
        viewerId={viewer}
        open={view.facetOpen !== 0}
        onToggleOpen={() => show({ facetOpen: view.facetOpen === 0 ? undefined : 0 })}
        fields={fields.map((id) => ({ id, title: FACETS[id].title, selected: view[FACETS[id].key] ?? [] }))}
        expandedFields={expanded}
        onToggleField={(id) => show({ facets: toggled(expanded, id) })}
        onToggleValue={(id, value) => apply(selectionPatch(view, FACETS[id].key, value))}
        facetInput={(id) => facetInput(view, tab, id)}
      />
      <div className="min-w-0 flex-1 space-y-4 p-4">{children}</div>
    </div>
  );
}

/* ── Overview ──────────────────────────────────────────────────────────── */

function OverviewPanel(props: PanelProps) {
  const { tenant, viewer, investigation } = props;
  const { view } = investigation;
  const sections = useQueries({
    queries: OVERVIEW_SECTIONS.map(({ id }) =>
      observeOverviewSectionQueryOptions(tenant, viewer, { ...windowRequest(view, 'overview'), section: id }),
    ),
  });
  return (
    <div className="grid gap-4 p-6">
      <OverviewSelectors {...props} />
      <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-3">
        {OVERVIEW_SECTIONS.map(({ id, title }, index) => (
          <Section key={id} title={title}>
            <ReadState query={sections[index]} loading="Loading…">
              {(data) => <OverviewSection {...props} title={title} data={data} />}
            </ReadState>
          </Section>
        ))}
      </div>
    </div>
  );
}

function OverviewSelectors({ tenant, viewer, investigation }: PanelProps) {
  const [open, setOpen] = useState(false);
  const { view, apply } = investigation;
  const query = useQuery({
    ...observeOverviewSelectorsQueryOptions(tenant, viewer, { from: view.from, to: view.to }),
    enabled: open,
  });
  const active = [...(view.service ?? []), ...(view.env ?? [])];
  const choices = (key: 'service' | 'env', legend: string, options: readonly string[]) => (
    <fieldset className="m-0 min-w-0 border-0 p-0">
      <legend className="mb-1 text-[11.5px] font-semibold text-[var(--muted)]">{legend}</legend>
      <div className="flex max-h-[160px] flex-wrap gap-x-4 gap-y-1 overflow-auto">
        {/* A selection stays removable even when this window no longer reports it. */}
        {[...new Set([...(view[key] ?? []), ...options])].map((value) => (
          <Checkbox
            key={value}
            checked={view[key]?.includes(value) ?? false}
            onChange={() => apply(selectionPatch(view, key, value))}
            label={value}
            className="text-[12px]"
          />
        ))}
      </div>
    </fieldset>
  );
  return (
    <div className="grid gap-3">
      <div>
        <Button type="button" size="xs" aria-expanded={open} onClick={() => setOpen(!open)}>
          <Filter size={12} aria-hidden="true" />
          {open ? 'Hide filters' : 'Filter service / environment'}
          {!open && active.length > 0 && ` (${active.join(' · ')})`}
        </Button>
      </div>
      {open && (
        <ReadState query={query} loading="Loading filters…">
          {(data) => (
            <div className="grid gap-3">
              {choices('service', 'Services', data.services)}
              {choices('env', 'Environments', data.environments)}
            </div>
          )}
        </ReadState>
      )}
    </div>
  );
}

function OverviewSection({
  base,
  timeZone,
  investigation,
  title,
  data,
}: PanelProps & { readonly title: string; readonly data: ObserveOverviewSectionResponse }) {
  const { view, brush } = investigation;
  const chart = (
    intervalMs: number,
    mark: 'line' | 'bar',
    series: readonly PlotSeries[],
  ) => (
    <TimelineChart
      ariaLabel={title}
      timeZone={timeZone}
      onBrush={brush}
      height={104}
      plot={{ from: view.from, to: view.to, intervalMs, mark, stacked: mark === 'bar', series }}
    />
  );
  switch (data.section) {
    case 'requests':
      return chart(data.interval_ms, 'bar', [
        countSeries('succeeded', 'Without errors', data.buckets, (bucket) => bucket.count - bucket.errors),
        countSeries('errors', 'Errors', data.buckets, (bucket) => bucket.errors),
      ]);
    case 'error_rate':
      return chart(data.interval_ms, 'line', [
        countSeries('error_rate', 'Error rate', data.buckets, (bucket) => bucket.error_rate, {
          kind: 'percentage_points',
        }),
      ]);
    case 'latency':
      return chart(data.interval_ms, 'line', [
        countSeries('p50', 'P50', data.buckets, (bucket) => bucket.p50_ms, { kind: 'milliseconds' }),
        countSeries('p95', 'P95', data.buckets, (bucket) => bucket.p95_ms, { kind: 'milliseconds' }),
        countSeries('p99', 'P99', data.buckets, (bucket) => bucket.p99_ms, { kind: 'milliseconds' }),
      ]);
    case 'trace_totals':
      return (
        <MetricCard
          label="Traces"
          value={fmtCount(data.traces)}
          detail={`${fmtCount(data.spans)} spans · ${fmtCount(data.errors)} errors`}
          className="border-0 p-0"
        />
      );
    case 'log_totals':
      return (
        <MetricCard
          label="Logs"
          value={fmtCount(data.logs)}
          detail={`${fmtCount(data.errors)} errors`}
          className="border-0 p-0"
        />
      );
    case 'service_count':
      return <MetricCard label="Services" value={fmtCount(data.services)} className="border-0 p-0" />;
    case 'services':
      return data.services.length === 0 ? (
        <p className="m-0 text-[12px] text-[var(--muted)]">No services in window</p>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-[12px]">
            <thead>
              <tr className={TABLE_HEAD}>
                <th className="py-1 pr-2 font-medium">Service</th>
                <th className="py-1 pr-2 text-right font-medium">Operations</th>
                <th className="py-1 pr-2 text-right font-medium">Errors</th>
                <th className="py-1 pr-2 text-right font-medium">Error %</th>
                <th className="py-1 text-right font-medium">P95</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-soft)] tabular-nums">
              {data.services.map((service) => (
                <tr key={service.service_name}>
                  <td className="max-w-[140px] truncate py-1 pr-2" title={service.service_name}>
                    {service.service_name}
                  </td>
                  <td className="py-1 pr-2 text-right">{fmtCount(service.operations)}</td>
                  <td className="py-1 pr-2 text-right">{fmtCount(service.errors)}</td>
                  <td className="py-1 pr-2 text-right">
                    {formatQuantity(service.error_percent, { kind: 'percentage_points' })}
                  </td>
                  <td className="py-1 text-right">
                    {typeof service.p95_ms === 'number'
                      ? formatQuantity(service.p95_ms, { kind: 'milliseconds' })
                      : '—'}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      );
    case 'failures':
      return data.failures.length === 0 ? (
        <p className="m-0 text-[12px] text-[var(--muted)]">No failures in window</p>
      ) : (
        <ul className="m-0 grid list-none gap-2 p-0">
          {data.failures.map((span) => (
            <li key={`${span.trace_id}:${span.span_id}`} className="min-w-0 text-[12px]">
              <TraceLink
                base={base}
                traceId={span.trace_id}
                spanId={span.span_id}
                origin={traceOrigin({ from: view.from, to: view.to, service: view.service, env: view.env }, 'spans')}
              >
                {span.name}
              </TraceLink>
              <span className="ml-2 text-[var(--muted)]">
                {span.service_name ?? '—'} · {fmtTimestamp(span.start_time, timeZone)}
              </span>
              {span.status_message && (
                <p className="m-0 truncate text-[var(--danger-text)]" title={span.status_message}>
                  {span.status_message}
                </p>
              )}
            </li>
          ))}
        </ul>
      );
    default:
      return data satisfies never;
  }
}

/* ── Logs ──────────────────────────────────────────────────────────────── */

function logCell(log: ObserveLogRow, column: LogColumn): string {
  switch (column) {
    case 'time':
      return log.timestamp;
    case 'severity':
      return log.severity_text ?? '';
    case 'service':
      return log.service_name ?? '';
    case 'body':
      return log.body ?? '';
    case 'trace':
      return log.trace_id ?? '';
  }
}

function LogsPanel(props: PanelProps & { readonly query: PageRead<ObserveLogsSearchResponse> }) {
  const { tenant, viewer, base, timeZone, investigation, query } = props;
  const { view, live, apply, show, brush } = investigation;
  const [colWidths, setColWidths] = useState<Readonly<Record<string, number>>>({});
  const timeline = useQuery(observeLogsTimelineQueryOptions(tenant, viewer, windowRequest(view, 'logs')));
  const columns = view.cols ?? LOG_COLUMNS;
  const wrap = view.wrap === 1;
  const dir = view.dir ?? 'desc';
  const rows = live.status === 'held' ? live.rows : (query.data?.items ?? []);
  const resize = (column: string, by: number) =>
    setColWidths((widths) => ({ ...widths, [column]: Math.max(80, (widths[column] ?? 160) + by) }));
  const open = (log: ObserveLogRow) => show({ log: { row_id: log.row_id, timestamp: log.timestamp } });

  return (
    <>
      <Section title="Logs timeline">
        <ReadState query={timeline} loading="Loading timeline…">
          {(data) => {
            const errors = (bucket: (typeof data.buckets)[number]) =>
              (bucket.by_severity.ERROR ?? 0) + (bucket.by_severity.FATAL ?? 0);
            return (
              <TimelineChart
                ariaLabel="Logs severity timeline"
                timeZone={timeZone}
                onBrush={brush}
                plot={{
                  from: view.from,
                  to: view.to,
                  intervalMs: data.interval_ms,
                  mark: 'bar',
                  stacked: true,
                  series: [
                    countSeries('other', 'Below error', data.buckets, (bucket) => bucket.total - errors(bucket)),
                    countSeries('errors', 'Error / Fatal', data.buckets, errors),
                  ],
                }}
              />
            );
          }}
        </ReadState>
      </Section>

      <Section
        title="Logs"
        padded={false}
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Button type="button" size="xs" onClick={() => show({ wrap: wrap ? undefined : 1 })}>
              <WrapText size={12} aria-hidden="true" />
              {wrap ? 'No wrap' : 'Wrap'}
            </Button>
            <Button type="button" size="xs" onClick={() => show({ cols: [...columns].reverse() })}>
              Flip columns
            </Button>
            <Button
              type="button"
              size="xs"
              onClick={() =>
                downloadCsv('logs.csv', columns, rows.map((log) => columns.map((column) => logCell(log, column))))
              }
            >
              <Download size={12} aria-hidden="true" />
              CSV
            </Button>
            <Button type="button" size="xs" onClick={() => apply({ dir: dir === 'desc' ? 'asc' : 'desc' })}>
              Order: {dir.toUpperCase()}
            </Button>
          </div>
        }
      >
        <ReadState query={query} loading="Loading logs…">
          {(page) => (
            <>
              {rows.length === 0 ? (
                <EmptyState title="No logs in window" />
              ) : (
                <HoldRegion live={live.status} onHold={investigation.hold}>
                  <table className="w-full border-collapse text-left text-[12.5px]">
                    <thead>
                      <tr className={TABLE_HEAD}>
                        {columns.map((column) => (
                          <th
                            key={column}
                            style={colWidths[column] ? { width: `${colWidths[column]}px` } : undefined}
                            tabIndex={0}
                            onKeyDown={(event) => {
                              if (event.key !== 'ArrowRight' && event.key !== 'ArrowLeft') return;
                              event.preventDefault();
                              resize(column, event.key === 'ArrowRight' ? 20 : -20);
                            }}
                            className="px-3 py-2 font-medium"
                          >
                            {column}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-[var(--border-soft)]">
                      {rows.map((log) => (
                        <tr
                          key={log.row_id}
                          data-log-id={`${log.time_unix_nano}:${log.row_id}`}
                          tabIndex={0}
                          onClick={() => open(log)}
                          onKeyDown={(event) => {
                            if (event.key === 'Enter' && event.target === event.currentTarget) open(log);
                          }}
                          className="cursor-pointer hover:bg-[var(--surface-hover)]"
                        >
                          {columns.map((column) => (
                            <td
                              key={column}
                              className={cn(
                                'px-3 py-1.5 font-mono text-[12px]',
                                wrap ? 'whitespace-pre-wrap break-all' : 'max-w-[360px] truncate',
                              )}
                            >
                              {column === 'time' ? (
                                fmtTimestamp(log.timestamp, timeZone)
                              ) : column === 'severity' ? (
                                <SeverityBadge severity={log.severity_text} />
                              ) : column === 'trace' && log.trace_id ? (
                                <TraceLink base={base} traceId={log.trace_id} spanId={log.span_id}>
                                  {fmtShortId(log.trace_id)}
                                </TraceLink>
                              ) : (
                                logCell(log, column) || '—'
                              )}
                            </td>
                          ))}
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </HoldRegion>
              )}
              <PageControls
                summary={`${rows.length} rows`}
                canGoNewer={investigation.canGoNewer}
                onNewer={investigation.newer}
                nextCursor={page.next_cursor}
                onOlder={investigation.older}
              />
            </>
          )}
        </ReadState>
      </Section>

      <LogDrawer {...props} />
    </>
  );
}

function SeverityBadge({ severity }: { readonly severity: string | null | undefined }) {
  const tone =
    severity === 'ERROR' || severity === 'FATAL' ? 'danger' : severity === 'WARN' ? 'warn' : 'neutral';
  return <Badge tone={tone}>{severity ?? 'UNSET'}</Badge>;
}

function LogDrawer({ tenant, viewer, base, timeZone, investigation }: PanelProps) {
  const { log } = investigation.view;
  const query = useQuery({
    ...observeLogDetailQueryOptions(tenant, viewer, log ?? { row_id: '', timestamp: '' }),
    enabled: log !== undefined,
  });
  return (
    <Drawer
      open={log !== undefined}
      onOpenChange={(open) => {
        if (!open) investigation.show({ log: undefined });
      }}
      title="Log record"
      subtitle={log ? fmtTimestamp(log.timestamp, timeZone) : undefined}
      className="w-[520px]"
    >
      <ReadState query={query} loading="Loading full record…">
        {({ row, attributes, resource_attributes }) => (
          <div className="grid gap-4">
            <KeyValueList
              items={[
                { label: 'Severity', value: row.severity_text ?? 'UNSET' },
                { label: 'Service', value: row.service_name ?? '—' },
                {
                  label: 'Trace ID',
                  value: row.trace_id ? (
                    <TraceLink base={base} traceId={row.trace_id} spanId={row.span_id}>
                      {row.trace_id}
                    </TraceLink>
                  ) : (
                    '—'
                  ),
                },
                { label: 'Span ID', value: row.span_id ?? '—', mono: true },
              ]}
            />
            <RecordBlock title="Body">{row.body ?? '—'}</RecordBlock>
            <RecordBlock title="Attributes">{JSON.stringify(attributes ?? {}, null, 2)}</RecordBlock>
            <RecordBlock title="Resource attributes">
              {JSON.stringify(resource_attributes ?? {}, null, 2)}
            </RecordBlock>
          </div>
        )}
      </ReadState>
    </Drawer>
  );
}

function RecordBlock({ title, children }: { readonly title: string; readonly children: string }) {
  return (
    <div>
      <h3 className="m-0 mb-1 text-[12px] font-semibold uppercase text-[var(--muted)]">{title}</h3>
      <pre className="m-0 max-h-[240px] overflow-auto rounded-[2px] border border-[var(--border-soft)] bg-[var(--bg)] p-2.5 font-mono text-[12px]">
        {children}
      </pre>
    </div>
  );
}

/* ── Traces and spans ──────────────────────────────────────────────────── */

function TraceActivity({ tenant, viewer, timeZone, investigation, tab }: PanelProps & { readonly tab: 'traces' | 'spans' }) {
  const { view, brush } = investigation;
  const query = useQuery(observeTracesSummaryQueryOptions(tenant, viewer, windowRequest(view, tab)));
  const { data } = query;
  return (
    <>
      <div className="grid gap-3 sm:grid-cols-4">
        <MetricCard label="Spans / min" value={data ? fmtNumber(data.spans_per_minute) : '—'} />
        <MetricCard label="Distinct traces" value={data ? fmtCount(data.matching_traces) : '—'} />
        <MetricCard label="Matching spans" value={data ? fmtCount(data.matching_spans) : '—'} />
        <MetricCard label="Error spans" tone="danger" value={data ? fmtCount(data.error_spans) : '—'} />
      </div>
      <Section title="Trace activity">
        <ReadState query={query} loading="Loading summary…">
          {(summary) => (
            <TimelineChart
              ariaLabel="Traces summary timeline"
              timeZone={timeZone}
              onBrush={brush}
              plot={{
                from: view.from,
                to: view.to,
                intervalMs: summary.interval_ms,
                mark: 'bar',
                stacked: true,
                series: [
                  countSeries(
                    'other',
                    'Without errors',
                    summary.buckets,
                    (bucket) => bucket.span_count - bucket.error_count,
                  ),
                  countSeries('errors', 'Errors', summary.buckets, (bucket) => bucket.error_count),
                ],
              }}
            />
          )}
        </ReadState>
      </Section>
    </>
  );
}

function TraceOrder({ investigation, label }: { readonly investigation: ObserveInvestigation; readonly label: string }) {
  const { view, apply } = investigation;
  const dir = view.dir ?? 'desc';
  return (
    <div className="flex gap-2">
      <Select
        aria-label={label}
        value={view.sort ?? 'start_time'}
        onChange={(event) => apply({ sort: TRACE_SORTS.find((each) => each === event.currentTarget.value) })}
        className="h-7 w-auto text-[12px]"
      >
        <option value="start_time">Start time</option>
        <option value="duration">Duration</option>
      </Select>
      <Button type="button" size="xs" onClick={() => apply({ dir: dir === 'desc' ? 'asc' : 'desc' })}>
        {dir.toUpperCase()}
      </Button>
    </div>
  );
}

function HeadRow({ titles }: { readonly titles: readonly string[] }) {
  return (
    <thead>
      <tr className={TABLE_HEAD}>
        {titles.map((title) => (
          <th key={title} className="px-3 py-2 font-medium">
            {title}
          </th>
        ))}
      </tr>
    </thead>
  );
}

function TracesTable({
  base,
  timeZone,
  investigation,
  query,
}: PanelProps & { readonly query: PageRead<ObserveTracesSearchResponse> }) {
  const origin = traceOrigin(investigation.view, 'traces');
  return (
    <Section title="Traces" padded={false} actions={<TraceOrder investigation={investigation} label="Sort traces" />}>
      <ReadState query={query} loading="Loading traces…">
        {(page) => (
          <>
            {page.items.length === 0 ? (
              <EmptyState title="No traces in window" />
            ) : (
              <div className="overflow-x-auto">
                <table className="w-full border-collapse text-left text-[12.5px]">
                  <HeadRow titles={['Trace', 'Root / Operation', 'Service', 'Spans', 'Duration', 'Start']} />
                  <tbody className="divide-y divide-[var(--border-soft)]">
                    {page.items.map((trace) => (
                      <tr key={trace.trace_id} data-trace-id={trace.trace_id} className="hover:bg-[var(--surface-hover)]">
                        <td className="px-3 py-1.5">
                          <TraceLink base={base} traceId={trace.trace_id} origin={origin}>
                            {fmtShortId(trace.trace_id)}
                          </TraceLink>
                        </td>
                        <td className="px-3 py-1.5">{trace.root_name || '—'}</td>
                        <td className="px-3 py-1.5">{trace.root_service ?? trace.services[0] ?? '—'}</td>
                        <td className="px-3 py-1.5 font-mono tabular-nums">
                          {trace.span_count}
                          {trace.error_count > 0 && (
                            <Badge tone="danger" className="ml-1.5">
                              {trace.error_count} err
                            </Badge>
                          )}
                        </td>
                        <td className="px-3 py-1.5 font-mono tabular-nums">
                          {fmtDuration(Math.round(trace.duration_ms))}
                        </td>
                        <td className="px-3 py-1.5 font-mono text-[11.5px] text-[var(--muted)]">
                          {fmtTimestamp(trace.start_time, timeZone)}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            <PageControls
              summary={`${page.items.length} traces`}
              canGoNewer={investigation.canGoNewer}
              onNewer={investigation.newer}
              nextCursor={page.next_cursor}
              onOlder={investigation.older}
            />
          </>
        )}
      </ReadState>
    </Section>
  );
}

function SpansTable({
  base,
  timeZone,
  investigation,
  query,
}: PanelProps & { readonly query: PageRead<ObserveSpansSearchResponse> }) {
  const origin = traceOrigin(investigation.view, 'spans');
  return (
    <Section title="Spans" padded={false} actions={<TraceOrder investigation={investigation} label="Sort spans" />}>
      <ReadState query={query} loading="Loading spans…">
        {(page) => (
          <>
            {page.items.length === 0 ? (
              <EmptyState title="No spans in window" />
            ) : (
              <div className="overflow-x-auto">
                <table className="w-full border-collapse text-left text-[12.5px]">
                  <HeadRow titles={['Span', 'Service', 'Status', 'Duration', 'Start']} />
                  <tbody className="divide-y divide-[var(--border-soft)]">
                    {page.items.map((span) => {
                      const key = `${span.trace_id}:${span.span_id}`;
                      return (
                        <tr key={key} data-span-key={key} className="hover:bg-[var(--surface-hover)]">
                          <td className="px-3 py-1.5">
                            <TraceLink base={base} traceId={span.trace_id} spanId={span.span_id} origin={origin}>
                              {span.name}
                            </TraceLink>
                          </td>
                          <td className="px-3 py-1.5">{span.service_name ?? '—'}</td>
                          <td className="px-3 py-1.5">
                            <Badge tone={span.status_code === 2 ? 'danger' : 'neutral'}>
                              {span.status_code === 2 ? 'ERROR' : span.status_code === 1 ? 'OK' : 'UNSET'}
                            </Badge>
                          </td>
                          <td className="px-3 py-1.5 font-mono tabular-nums">
                            {fmtDuration(Math.round(span.duration_ms))}
                          </td>
                          <td className="px-3 py-1.5 font-mono text-[11.5px] text-[var(--muted)]">
                            {fmtTimestamp(span.start_time, timeZone)}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
            <PageControls
              summary={`${page.items.length} spans`}
              canGoNewer={investigation.canGoNewer}
              onNewer={investigation.newer}
              nextCursor={page.next_cursor}
              onOlder={investigation.older}
            />
          </>
        )}
      </ReadState>
    </Section>
  );
}

/* ── Metrics ───────────────────────────────────────────────────────────── */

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

function identityDetail(entry: ObserveMetricIdentity): string {
  return [
    entry.metric_type,
    entry.unit,
    entry.temporality,
    typeof entry.is_monotonic === 'boolean' && (entry.is_monotonic ? 'monotonic' : 'non-monotonic'),
  ]
    .filter(Boolean)
    .join(' · ');
}

/** Absent and textual group values read differently, so `null` never looks like a recorded string. */
function seriesLabel(series: ObserveMetricSeries): string {
  const groups = Object.entries(series.group_values);
  if (groups.length === 0) return series.label;
  return groups.map(([key, value]) => `${key}: ${value === null ? '∅ (null)' : String(value)}`).join(' · ');
}

function pointValue(point: ObserveMetricPointRow): string {
  if (typeof point.int_value === 'string') return point.int_value;
  const value = point.double_value ?? point.value;
  if (typeof value === 'number') return fmtNumber(value);
  if (typeof point.histogram_count !== 'number') return '—';
  const sum = typeof point.histogram_sum === 'number' ? ` · sum ${fmtNumber(point.histogram_sum)}` : '';
  return `${fmtCount(point.histogram_count)} samples${sum}`;
}

function MetricsPanel(props: PanelProps & { readonly query: PageRead<ObserveMetricPointsResponse> }) {
  const { timeZone, investigation, query } = props;
  const { view } = investigation;
  return (
    <div className="grid gap-4 p-6 lg:grid-cols-[260px_minmax(0,1fr)]">
      <MetricList {...props} />
      <div className="grid content-start gap-4">
        {view.metric ? (
          <MetricChart key={`${view.metric}:${view.identity ? identityKey(view.identity) : ''}`} {...props} metric={view.metric} />
        ) : (
          <Section title="Metric chart">
            <p className="m-0 text-[12.5px] text-[var(--muted)]">
              Select a metric from the list to plot its series.
            </p>
          </Section>
        )}
        <Section title="Data points" padded={false}>
          <ReadState query={query} loading="Loading points…">
            {(page) => (
              <>
                {page.items.length === 0 ? (
                  <EmptyState title="No points in window" />
                ) : (
                  <div className="overflow-x-auto">
                    <table className="w-full border-collapse text-left text-[12px]">
                      <HeadRow titles={['Timestamp', 'Metric', 'Service', 'Value', 'Unit']} />
                      <tbody className="divide-y divide-[var(--border-soft)]">
                        {page.items.map((point) => (
                          <tr key={point.row_id}>
                            <td className="px-3 py-1.5 font-mono">{fmtTimestamp(point.timestamp, timeZone)}</td>
                            <td className="px-3 py-1.5 font-mono">{point.metric_name}</td>
                            <td className="px-3 py-1.5">{point.service_name ?? '—'}</td>
                            <td className="px-3 py-1.5 font-mono tabular-nums">{pointValue(point)}</td>
                            <td className="px-3 py-1.5 font-mono">{point.unit ?? '—'}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
                <PageControls
                  summary={`${page.items.length} points`}
                  canGoNewer={investigation.canGoNewer}
                  onNewer={investigation.newer}
                  nextCursor={page.next_cursor}
                  onOlder={investigation.older}
                />
              </>
            )}
          </ReadState>
        </Section>
      </div>
    </div>
  );
}

function MetricList({ tenant, viewer, investigation }: PanelProps) {
  const { view, apply } = investigation;
  const [text, setText] = useState('');
  const search = useSettled(text.trim());
  const query = useQuery(observeMetricNamesQueryOptions(tenant, viewer, namesRequest(view, search)));
  const selected = (entry: ObserveMetricNameEntry) =>
    view.identity ? identityKey(view.identity) === identityKey(entry) : view.metric === entry.metric_name;
  return (
    <Section title="Metrics" padded={false}>
      <div className="border-b border-[var(--border-soft)] p-2">
        <Input
          type="search"
          aria-label="Search metrics"
          placeholder="Search metrics…"
          value={text}
          onChange={(event) => setText(event.currentTarget.value)}
          className="h-7 text-[12px]"
        />
      </div>
      <ReadState query={query} loading="Loading metrics…">
        {({ items }) => (
          <>
            {view.metric && !items.some(selected) && (
              <p className="m-0 border-b border-[var(--border-soft)] bg-[var(--selected)] px-3 py-2 text-[12px]">
                <span className="font-mono font-semibold">{view.metric}</span>
                <span className="block text-[11px] text-[var(--muted)]">Selected; not in this list</span>
              </p>
            )}
            {items.length === 0 ? (
              <EmptyState title="No metrics" className="py-6" />
            ) : (
              <ul className="m-0 grid list-none divide-y divide-[var(--border-soft)] p-0">
                {items.map((entry) => (
                  <li key={identityKey(entry)}>
                    <button
                      type="button"
                      aria-pressed={selected(entry)}
                      onClick={() =>
                        apply({
                          metric: entry.metric_name,
                          identity: identityOf(entry),
                          agg: undefined,
                          groupBy: undefined,
                        })
                      }
                      className={cn(
                        'flex w-full cursor-pointer items-center justify-between gap-2 border-0 bg-transparent px-3 py-2 text-left text-[12.5px] hover:bg-[var(--surface-hover)]',
                        selected(entry) && 'bg-[var(--selected)] font-semibold',
                      )}
                    >
                      <span className="min-w-0">
                        <span className="block truncate font-mono text-[12px]">{entry.metric_name}</span>
                        <span className="block truncate text-[11px] font-normal text-[var(--muted)]">
                          {identityDetail(entry)}
                        </span>
                      </span>
                      <span className="font-mono text-[11px] text-[var(--muted)]">{fmtCount(entry.point_count)}</span>
                    </button>
                  </li>
                ))}
              </ul>
            )}
          </>
        )}
      </ReadState>
    </Section>
  );
}

function MetricChart({
  tenant,
  viewer,
  timeZone,
  investigation,
  metric,
}: PanelProps & { readonly metric: string }) {
  const { view, apply, brush } = investigation;
  const [grouping, setGrouping] = useState(false);
  const query = useQuery(observeMetricSeriesQueryOptions(tenant, viewer, seriesRequest(view, metric)));
  const keysQuery = useQuery({
    ...observeMetricGroupKeysQueryOptions(tenant, viewer, {
      ...windowRequest(view, 'metrics'),
      metric_name: metric,
      ...(view.identity ? { identity: view.identity } : {}),
    }),
    enabled: grouping,
  });
  const groups = view.groupBy ?? [];
  const groupBy = (next: readonly string[]) => apply({ groupBy: next.length > 0 ? [...next] : undefined });

  return (
    <Section
      title={metric}
      actions={
        <div className="flex flex-wrap items-center gap-2">
          <Select
            aria-label="Metric aggregation"
            value={view.agg ?? ''}
            onChange={(event) =>
              apply({ agg: METRIC_AGGREGATIONS.find((each) => each === event.currentTarget.value) })
            }
            className="h-7 w-auto text-[12px]"
          >
            <option value="">
              Default{query.data && !view.agg ? ` (${query.data.effective_aggregation})` : ''}
            </option>
            {METRIC_AGGREGATIONS.map((aggregation) => (
              <option key={aggregation} value={aggregation}>
                {aggregation}
              </option>
            ))}
          </Select>
          {groups.map((key) => (
            <Badge key={key} tone="declare" className="gap-1.5">
              <span>{key}</span>
              <button
                type="button"
                aria-label={`Remove grouping ${key}`}
                onClick={() => groupBy(groups.filter((each) => each !== key))}
                className="inline-flex cursor-pointer items-center border-0 bg-transparent p-0 text-current"
              >
                <X size={12} />
              </button>
            </Badge>
          ))}
          {grouping ? (
            <Select
              aria-label="Group metric series by"
              value={groups.at(-1) ?? ''}
              onChange={(event) => {
                const key = event.currentTarget.value;
                groupBy(key ? [...new Set([...groups, key])] : []);
              }}
              className="h-7 w-auto text-[12px]"
            >
              <option value="">All series</option>
              {[...new Set([...groups, ...(keysQuery.data?.keys ?? [])])].map((key) => (
                <option key={key} value={key}>
                  Group by {key}
                </option>
              ))}
            </Select>
          ) : (
            <Button type="button" size="xs" onClick={() => setGrouping(true)}>
              Group by…
            </Button>
          )}
        </div>
      }
    >
      {keysQuery.error && (
        <ReadState query={keysQuery} loading="">
          {() => null}
        </ReadState>
      )}
      <ReadState query={query} loading="Loading series…">
        {(data) =>
          data.series.length === 0 ? (
            <EmptyState title="No series points" className="py-5" />
          ) : (
            <div className="grid gap-2">
              {data.truncated && (
                <Notice
                  tone="info"
                  title="Not every series is shown"
                  detail="More groups matched than can be plotted; the most active are shown."
                />
              )}
              <MultiSeriesChart
                ariaLabel={`Metric ${metric}`}
                timeZone={timeZone}
                onBrush={brush}
                plot={{
                  from: view.from,
                  to: view.to,
                  intervalMs: data.interval_ms,
                  mark: 'line',
                  series: data.series.map((series) => ({
                    id: JSON.stringify(series.group_values),
                    label: seriesLabel(series),
                    quantity: { kind: 'metric', unit: data.unit ?? null },
                    points: series.points.map((point) => ({ at: point.bucket_start, value: point.value ?? null })),
                  })),
                }}
              />
            </div>
          )
        }
      </ReadState>
    </Section>
  );
}

/* ── Browser RUM ───────────────────────────────────────────────────────── */

const NO_RUM_SELECTION = {
  rumSession: undefined,
  rumError: undefined,
  rumErrorType: undefined,
  rumCursor: undefined,
  rumEventCursor: undefined,
  rumOccurrenceCursor: undefined,
} as const;

function rumEventSummary(event: RumEvent): string {
  switch (event.kind) {
    case 'view':
      return event.view.name;
    case 'resource':
      return `${event.resource.method} ${event.resource.url} · ${event.resource.status_code ?? event.resource.outcome}`;
    case 'error':
      return `${event.error.type}: ${event.error.message}`;
    case 'action':
      return event.action.name;
    case 'long_task':
      return fmtDuration(Math.round(event.long_task.duration_ms));
    case 'vital':
      return `${event.vital.name} ${fmtNumber(event.vital.value)}${event.vital.unit === 'ms' ? ' ms' : ''}`;
  }
}

/** Continue a list from the cursor the server returned, or start it over. */
function RumPages({
  shown,
  current,
  next,
  onPage,
}: {
  readonly shown: string;
  readonly current: string | undefined;
  readonly next: string | null | undefined;
  readonly onPage: (cursor: string | undefined) => void;
}) {
  return (
    <div className="flex items-center justify-between border-t border-[var(--border-soft)] px-4 py-2 text-[12px]">
      <span className="text-[var(--muted)]">{shown}</span>
      <div className="flex gap-2">
        <Button type="button" size="xs" disabled={current === undefined} onClick={() => onPage(undefined)}>
          First page
        </Button>
        <Button type="button" size="xs" disabled={!next} onClick={() => next && onPage(next)}>
          Next page
        </Button>
      </div>
    </div>
  );
}

function RumPanel({ tenant, viewer, base, timeZone, investigation }: PanelProps) {
  const { view, apply } = investigation;
  const query = useQuery(rumExplorerQueryOptions(tenant, viewer, rumRequest(view)));
  const tab = view.rumTab ?? 'sessions';
  return (
    <div className="grid gap-4 p-6">
      <ReadState query={query} loading="Loading Browser RUM…">
        {(data) => {
          const names = new Set((data.applications?.applications ?? []).map((app) => app.name));
          if (view.rumApp) names.add(view.rumApp);
          if (names.size === 0) {
            return data.problems.length > 0 ? (
              data.problems.map(({ section, problem }) => <ProblemNotice key={section} problem={problem} />)
            ) : (
              <EmptyState
                title="No Browser RUM applications"
                description="Register a RUM application to inspect real-user sessions, errors, and Core Web Vitals."
              />
            );
          }
          return (
            <div className="grid gap-4">
              <div className="flex flex-wrap items-center gap-2">
                <Select
                  aria-label="RUM application"
                  value={view.rumApp ?? ''}
                  onChange={(event) => apply({ ...NO_RUM_SELECTION, rumApp: event.currentTarget.value || undefined })}
                  className="h-8 w-auto"
                >
                  <option value="">Choose an application</option>
                  {[...names].map((name) => (
                    <option key={name} value={name}>
                      {name}
                    </option>
                  ))}
                </Select>
                <Tabs
                  aria-label="RUM sections"
                  value={tab}
                  onChange={(next) => apply({ ...NO_RUM_SELECTION, rumTab: next })}
                  tabs={RUM_TABS.map((id) => ({ id, label: `${id[0].toUpperCase()}${id.slice(1)}` }))}
                />
              </div>

              {data.problems.map(({ section, problem }) => (
                <ProblemNotice key={section} problem={problem} title={`${section} unavailable`} />
              ))}

              {data.sessions && (
                <Section title="Sessions" padded={false}>
                  <table className="w-full border-collapse text-left text-[12.5px]">
                    <HeadRow titles={['Session', 'Environment', 'Release', 'Views', 'Errors', 'Last seen']} />
                    <tbody className="divide-y divide-[var(--border-soft)]">
                      {data.sessions.sessions.map((session) => (
                        <tr key={session.session_id} className={cn(view.rumSession === session.session_id && 'bg-[var(--selected)]')}>
                          <td className="px-3 py-1.5">
                            <button
                              type="button"
                              onClick={() => apply({ rumSession: session.session_id, rumEventCursor: undefined })}
                              className={cn(TRACE_LINK, 'cursor-pointer border-0 bg-transparent p-0')}
                            >
                              {fmtShortId(session.session_id)}
                            </button>
                          </td>
                          <td className="px-3 py-1.5">{session.environment}</td>
                          <td className="px-3 py-1.5">{session.release}</td>
                          <td className="px-3 py-1.5 tabular-nums">{fmtCount(session.views)}</td>
                          <td className="px-3 py-1.5 tabular-nums">{fmtCount(session.errors)}</td>
                          <td className="px-3 py-1.5 font-mono">{fmtTimestamp(session.last_seen, timeZone)}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                  <RumPages
                    shown={`${data.sessions.sessions.length} sessions shown`}
                    current={view.rumCursor}
                    next={data.sessions.next_cursor}
                    onPage={(rumCursor) => apply({ rumCursor })}
                  />
                </Section>
              )}

              {data.timeline && (
                <Section title={`Session ${fmtShortId(data.timeline.session_id)}`} padded={false}>
                  <ul className="m-0 grid list-none divide-y divide-[var(--border-soft)] p-0">
                    {data.timeline.events.map(({ event }) => (
                      <li key={event.event_id} className="flex flex-wrap items-center gap-2 px-4 py-1.5 text-[12.5px]">
                        <span className="font-mono text-[11.5px] text-[var(--muted)]">
                          {fmtTimestamp(event.client_time, timeZone)}
                        </span>
                        <Badge tone={event.kind === 'error' ? 'danger' : 'neutral'}>{event.kind}</Badge>
                        <span className="min-w-0 break-all">{rumEventSummary(event)}</span>
                        {event.kind === 'resource' && event.resource.trace_id && (
                          <TraceLink base={base} traceId={event.resource.trace_id} spanId={event.resource.span_id}>
                            Trace
                          </TraceLink>
                        )}
                      </li>
                    ))}
                  </ul>
                  <RumPages
                    shown={`${data.timeline.events.length} events shown`}
                    current={view.rumEventCursor}
                    next={data.timeline.next_cursor}
                    onPage={(rumEventCursor) => apply({ rumEventCursor })}
                  />
                </Section>
              )}

              {data.errors && (
                <Section title="Error groups" padded={false}>
                  <table className="w-full border-collapse text-left text-[12.5px]">
                    <HeadRow titles={['Error', 'Occurrences', 'Sessions (estimate)', 'Last seen']} />
                    <tbody className="divide-y divide-[var(--border-soft)]">
                      {data.errors.groups.map((group) => (
                        <tr
                          key={JSON.stringify([group.type, group.message])}
                          className={cn(
                            view.rumError === group.message &&
                              view.rumErrorType === group.type &&
                              'bg-[var(--selected)]',
                          )}
                        >
                          <td className="px-3 py-1.5">
                            <button
                              type="button"
                              onClick={() =>
                                apply({
                                  rumError: group.message,
                                  rumErrorType: group.type,
                                  rumOccurrenceCursor: undefined,
                                })
                              }
                              className={cn(TRACE_LINK, 'cursor-pointer border-0 bg-transparent p-0 text-left')}
                            >
                              {group.type}: {group.message}
                            </button>
                          </td>
                          <td className="px-3 py-1.5 tabular-nums">{fmtCount(group.occurrences)}</td>
                          <td className="px-3 py-1.5 tabular-nums">{fmtCount(group.sessions_estimate)}</td>
                          <td className="px-3 py-1.5 font-mono">{fmtTimestamp(group.last_seen, timeZone)}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                  <RumPages
                    shown={`${data.errors.groups.length} error groups shown`}
                    current={view.rumCursor}
                    next={data.errors.next_cursor}
                    onPage={(rumCursor) => apply({ rumCursor })}
                  />
                </Section>
              )}

              {data.occurrences && (
                <Section title="Occurrences" padded={false}>
                  <table className="w-full border-collapse text-left text-[12.5px]">
                    <HeadRow titles={['Time', 'Session', 'Environment', 'Release']} />
                    <tbody className="divide-y divide-[var(--border-soft)]">
                      {data.occurrences.occurrences.map((occurrence) => (
                        <tr key={occurrence.event_id}>
                          <td className="px-3 py-1.5 font-mono">{fmtTimestamp(occurrence.client_time, timeZone)}</td>
                          <td className="px-3 py-1.5">
                            <button
                              type="button"
                              onClick={() =>
                                apply({ ...NO_RUM_SELECTION, rumTab: 'sessions', rumSession: occurrence.session_id })
                              }
                              className={cn(TRACE_LINK, 'cursor-pointer border-0 bg-transparent p-0')}
                            >
                              {fmtShortId(occurrence.session_id)}
                            </button>
                          </td>
                          <td className="px-3 py-1.5">{occurrence.environment}</td>
                          <td className="px-3 py-1.5">{occurrence.release}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                  <RumPages
                    shown={`${data.occurrences.occurrences.length} occurrences shown`}
                    current={view.rumOccurrenceCursor}
                    next={data.occurrences.next_cursor}
                    onPage={(rumOccurrenceCursor) => apply({ rumOccurrenceCursor })}
                  />
                </Section>
              )}

              {data.performance && (
                <Section title="Core Web Vitals">
                  <div className="grid gap-3 sm:grid-cols-3">
                    {data.performance.problems.map(({ section, problem }) => (
                      <ProblemNotice key={section} problem={problem} title={`${section} unavailable`} />
                    ))}
                    {(data.performance.vitals ?? []).map((vital) => (
                      <MetricCard
                        key={vital.name}
                        label={vital.name}
                        value={
                          typeof vital.p75 !== 'number'
                            ? '—'
                            : vital.unit === 'ms'
                              ? formatQuantity(vital.p75, { kind: 'milliseconds' })
                              : fmtNumber(vital.p75)
                        }
                        detail={`${fmtCount(vital.measured_views)} views`}
                      />
                    ))}
                  </div>
                </Section>
              )}
            </div>
          );
        }}
      </ReadState>
    </div>
  );
}
