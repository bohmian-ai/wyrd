/**
 * Observe workbench: overview, logs, traces, spans, metrics, and Browser RUM
 * for one window.
 *
 * Every panel reads its own requests, so one failure leaves the rest usable.
 * Controls that need discovery (selectors, attributes, group keys) read nothing
 * until they are opened.
 */
import { useEffect, useMemo, useState, type ReactNode } from 'react';
import { useIsFetching, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { ChevronDown, Filter, Layers, RefreshCw, Server } from 'lucide-react';
import {
  FacetRail,
  PhaseNotice,
  PredicateBar,
  ReadState,
  type FacetRailField,
  type FacetRailProps,
} from '@spa/components/FacetRail';
import { InvestigationBar, InvestigationLinks, ResetZoomButton } from '@spa/components/InvestigationBar';
import {
  Button,
  Checkbox,
  Chip,
  Drawer,
  Dropdown,
  Input,
  PageHeader,
  ProblemNotice,
  cn,
} from '@spa/components/ui/core';
import type {
  ObserveLogRow,
  ObserveLogsSearchRequest,
  ObserveLogsSearchResponse,
  ObserveMetricPointRow,
  ObserveShortLinkState,
  ObserveSignalKind,
  ObserveSpanRow,
  ObserveTraceRow,
  ObserveTracesSearchRequest,
  ShortLinkTargetObserve,
} from '@spa/generated/contracts';
import {
  LOG_FACETS,
  OBSERVE_DEFAULT_RANGE_MS,
  TRACE_FACETS,
  observeFilters,
  observeSearchFromLink,
  parseObserveSearch,
  useInvestigationLifecycle,
  useSettled,
  withDefaultRange,
  type InvestigationLifecycle,
  type InvestigationReads,
  type ObserveFacet,
  type ObserveSearch,
  type ObserveSelectionKey,
  type ObserveTab,
} from '@spa/lib/investigation';
import {
  facetFieldQueryOptions,
  observeAttributeKeysQueryOptions,
  observeLogsSearchQueryOptions,
  observeLogsTimelineQueryOptions,
  observeMetricPointsQueryOptions,
  observeOverviewSelectorsQueryOptions,
  observeSpansSearchQueryOptions,
  observeTracesSearchQueryOptions,
  observeTracesSummaryQueryOptions,
  rumExplorerQueryOptions,
  type FacetKeyInput,
} from '@spa/lib/queries';
import {
  readTimeZoneMode,
  writeTimeZoneMode,
  type TimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';
import { SidebarExtra, TopBarActions, useSidebarVisible, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { SpanStatusMark, spanKind, spanStatus } from '@spa/features/trace/SpanInspector';
import { BrowserRumView, rumRequest } from './BrowserRumView';
import { LogsView, SeverityMark } from './LogsView';
import { MetricsView, plotQueries, pointsRequest } from './MetricsView';
import { OVERVIEW_SECTIONS, OverviewView, overviewSectionOptions } from './OverviewView';
import { TracesExplorerView } from './TracesExplorerView';
import type { PageRead } from './shared';

type AppliedObserveSearch = ObserveSearch & UtcRange;
/** One row of whichever live list is on screen; each view knows its own. */
type ObserveRow = ObserveLogRow | ObserveTraceRow | ObserveSpanRow | ObserveMetricPointRow;
type ObserveInvestigation = InvestigationLifecycle<AppliedObserveSearch, ObserveRow>;

function rowIdentity(row: ObserveRow): string {
  if ('row_id' in row) return row.row_id;
  return 'span_id' in row ? `${row.trace_id}:${row.span_id}` : row.trace_id;
}

/** What every panel needs to read its own data and change the investigation. */
export interface PanelProps {
  readonly tenant: string;
  readonly viewer: string;
  readonly base: string;
  readonly timeZone: TimeZoneMode;
  readonly investigation: ObserveInvestigation;
}

export type LogsPanelProps = PanelProps & { readonly query: PageRead<ObserveLogsSearchResponse> };

interface Facet extends Pick<FacetRailField<ObserveFacet>, 'valueLabel' | 'renderValue'> {
  readonly title: string;
  readonly key: ObserveSelectionKey;
}

const FACETS: Readonly<Record<ObserveFacet, Facet>> = {
  service_name: { title: 'Service', key: 'service' },
  severity_text: { title: 'Severity', key: 'severity', renderValue: (value) => <SeverityMark severity={value} /> },
  deployment_environment: { title: 'Environment', key: 'env' },
  status_code: {
    title: 'Span status',
    key: 'status',
    valueLabel: (value) => spanStatus({ status_code: Number(value) }),
    renderValue: (value) => <SpanStatusMark span={{ status_code: Number(value) }} />,
  },
  kind: { title: 'Kind', key: 'kind', valueLabel: (value) => spanKind({ kind: Number(value) }) },
  gen_ai_request_model: { title: 'GenAI Model', key: 'model' },
  http_request_method: { title: 'HTTP Method', key: 'method' },
};

const LOG_FACET_ORDER: readonly (typeof LOG_FACETS)[number][] = ['severity_text', 'service_name', 'deployment_environment'];
const TRACE_FACET_ORDER: readonly (typeof TRACE_FACETS)[number][] = [
  'status_code',
  'service_name',
  'kind',
  'gen_ai_request_model',
  'http_request_method',
  'deployment_environment',
];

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

type FacetTab = 'logs' | 'traces' | 'spans';

function expandedFacets(search: AppliedObserveSearch, tab: FacetTab): readonly ObserveFacet[] {
  return search.facets ?? (tab === 'logs' ? ['service_name', 'severity_text'] : ['service_name', 'status_code']);
}

function facetInput(search: AppliedObserveSearch, tab: FacetTab, field: ObserveFacet): FacetKeyInput {
  return {
    domain: 'observe',
    // Traces are counted by their spans, so both tabs share one read.
    signal: tab === 'traces' ? 'spans' : tab,
    field,
    ...windowRequest(search, tab),
    search: '',
    limit: 10,
    cursor: null,
  };
}

/** What one search reads. Facets are part of it only while they are on screen. */
function pageReads(
  client: QueryClient,
  tenant: string,
  viewer: string,
  search: AppliedObserveSearch,
  facetsShown: boolean,
): InvestigationReads {
  const tab = search.tab ?? 'overview';
  const facets = (signal: FacetTab) =>
    facetsShown
      ? expandedFacets(search, signal).map((field) =>
          facetFieldQueryOptions(tenant, viewer, facetInput(search, signal, field)),
        )
      : [];
  switch (tab) {
    case 'overview':
      return {
        population: null,
        support: OVERVIEW_SECTIONS.map((section) => overviewSectionOptions(tenant, viewer, search, section)),
      };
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
        support: plotQueries(client, tenant, viewer, search),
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

/** The SQL a list ran, for the Query page. */
interface ExecutedSql {
  readonly executed_sql?: string | null;
  readonly executed_params?: ObserveLogsSearchResponse['executed_params'];
}

function openInQuery(executed: ExecutedSql | undefined) {
  return executed?.executed_sql ? { sql: executed.executed_sql, params: executed.executed_params } : undefined;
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
  const queryClient = useQueryClient();
  /** Without the sidebar, an explorer's filters open in a drawer of their own. */
  const sidebar = useSidebarVisible();
  const [drawerOpen, setDrawerOpen] = useState(false);
  const investigation = useInvestigationLifecycle<AppliedObserveSearch, ObserveRow>({
    applied,
    path: `${base}/observe`,
    parse: parseSearch,
    reads: (search) =>
      pageReads(queryClient, tenant, viewer, search, sidebar ? search.facetOpen !== 0 : drawerOpen),
    rowIdentity,
  });
  const { view, hold } = investigation;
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
  const rumQuery = useQuery({
    ...rumExplorerQueryOptions(tenant, viewer, rumRequest(view)),
    enabled: tab === 'rum',
  });

  // An open record is being read, so live rows behind it stay where they are.
  const detailOpen = tab === 'logs' && view.log !== undefined;
  useEffect(() => {
    hold('detail', detailOpen);
    // `hold` acts on the latest state; only opening and closing the record matters here.
  }, [detailOpen]);

  const panel: PanelProps = { tenant, viewer, base, timeZone, investigation };
  const filters = { sidebar, drawerOpen, onDrawerOpen: setDrawerOpen };
  function changeTimeZone(next: TimeZoneMode) {
    setTimeZone(next);
    writeTimeZoneMode(next);
  }

  if (tab === 'overview') return <OverviewPanel {...panel} onTimeZoneChange={changeTimeZone} />;
  if (tab === 'logs') {
    return (
      <ExplorerPanel {...panel} {...filters} tab={tab} query={logsQuery} onTimeZoneChange={changeTimeZone}>
        <LogsView {...panel} query={logsQuery} />
      </ExplorerPanel>
    );
  }
  if (tab === 'traces' || tab === 'spans') {
    return (
      <ExplorerPanel
        {...panel}
        {...filters}
        tab={tab}
        query={tab === 'traces' ? tracesQuery : spansQuery}
        onTimeZoneChange={changeTimeZone}
      >
        <TracesExplorerView {...panel} tab={tab} traces={tracesQuery} spans={spansQuery} />
      </ExplorerPanel>
    );
  }
  if (tab === 'metrics') {
    return (
      <div className="flex h-full flex-col">
        <PageLinks {...panel} executed={pointsQuery.data}>
          <RefreshButton {...panel} refreshing={pointsQuery.isFetching} />
        </PageLinks>
        <SearchToolbar
          {...panel}
          signal={tab}
          onTimeZoneChange={changeTimeZone}
          scope={(field) => <OverviewScope {...panel} field={field} />}
        />
        <MetricsView {...panel} query={pointsQuery} />
      </div>
    );
  }
  return (
    <>
      <PageLinks
        {...panel}
        shareDisabledReason={
          view.rumPage ? 'A short link cannot carry the page filter. Copy the page address instead.' : undefined
        }
      />
      <BrowserRumView
        {...panel}
        query={rumQuery}
        onTimeZoneChange={changeTimeZone}
        refresh={<RefreshButton {...panel} refreshing={rumQuery.isFetching} />}
      />
    </>
  );
}

/** Attribute discovery. It reads only while open, and a predicate can always be typed without it. */
function AttributePicker(props: PanelProps & { readonly signal: ObserveSignalKind }) {
  return (
    <Dropdown
      panelLabel="Attributes"
      trigger="Attributes…"
      triggerVariant="ghost"
      triggerClassName="px-2 text-[13px]"
      align="end"
      className="w-[320px] p-2"
    >
      {(close) => <AttributeKeys {...props} onPicked={close} />}
    </Dropdown>
  );
}

function AttributeKeys({
  tenant,
  viewer,
  investigation,
  signal,
  onPicked,
}: PanelProps & { readonly signal: ObserveSignalKind; readonly onPicked: () => void }) {
  const [text, setText] = useState('');
  const search = useSettled(text.trim());
  const { view, draft, setDraft } = investigation;
  const query = useQuery(
    observeAttributeKeysQueryOptions(tenant, viewer, {
      signal,
      from: view.from,
      to: view.to,
      limit: 50,
      ...(search ? { search } : {}),
    }),
  );
  return (
    <div className="grid gap-2">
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
                      onPicked();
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
  );
}

/** One signal's facets: what is selected, what is open, and the first page each field reads. */
function facetRailProps({ tenant, viewer, investigation }: PanelProps, tab: FacetTab): FacetRailProps<ObserveFacet> {
  const { view, apply, show } = investigation;
  const expanded = expandedFacets(view, tab);
  return {
    tenantKey: tenant,
    viewerId: viewer,
    open: view.facetOpen !== 0,
    onToggleOpen: () => show({ facetOpen: view.facetOpen === 0 ? undefined : 0 }),
    fields: (tab === 'logs' ? LOG_FACET_ORDER : TRACE_FACET_ORDER).map((id) => ({
      id,
      title: FACETS[id].title,
      selected: view[FACETS[id].key] ?? [],
      valueLabel: FACETS[id].valueLabel,
      renderValue: FACETS[id].renderValue,
    })),
    expandedFields: expanded,
    onToggleField: (id) => show({ facets: toggled(expanded, id) }),
    onToggleValue: (id, value) => apply(selectionPatch(view, FACETS[id].key, value)),
    facetInput: (id) => facetInput(view, tab, id),
  };
}

const SCOPES = [
  { field: 'service_name', Icon: Server, plural: 'services' },
  { field: 'deployment_environment', Icon: Layers, plural: 'environments' },
] as const;

type ScopeField = (typeof SCOPES)[number]['field'];

/** Service and Environment as toolbar menus. A menu's `values` mount, and so read, only while it is open. */
function ScopeMenus({
  investigation,
  values,
}: Pick<PanelProps, 'investigation'> & { readonly values: (field: ScopeField) => ReactNode }) {
  return SCOPES.map(({ field, Icon, plural }) => {
    const { title, key } = FACETS[field];
    const selected = investigation.view[key] ?? [];
    const only = selected.length === 1 ? selected[0] || '(empty)' : undefined;
    const label = only ?? `${selected.length === 0 ? 'All' : selected.length} ${plural}`;
    return (
      <Dropdown
        key={field}
        panelLabel={title}
        triggerLabel={`${title} ${label}`}
        triggerClassName="px-2.5 text-[13px]"
        className="max-h-[360px] w-[240px] overflow-y-auto"
        trigger={
          <>
            <Icon size={15} aria-hidden="true" />
            <span title={selected.join(', ') || undefined} className="max-w-[160px] truncate">
              {label}
            </span>
            <ChevronDown size={13} aria-hidden="true" className="text-[var(--muted)]" />
          </>
        }
      >
        {() => values(field)}
      </Dropdown>
    );
  });
}

/** Read the window on screen again: its results, its charts, and every open facet. */
function RefreshButton({
  tenant,
  viewer,
  investigation: { view },
  refreshing,
  className,
}: PanelProps & { readonly refreshing: boolean; readonly className?: string }) {
  const queryClient = useQueryClient();
  function refresh() {
    // Facets out of sight are marked stale too; only what is on screen reads again.
    const { population, support } = pageReads(queryClient, tenant, viewer, view, true);
    for (const read of population ? [population, ...support] : support) {
      void queryClient.invalidateQueries({ queryKey: read.queryKey, exact: true });
    }
  }
  return (
    <Button
      type="button"
      size="xs"
      variant="ghost"
      title="Refresh"
      disabled={refreshing}
      onClick={refresh}
      className={cn('text-[var(--text)]', className)}
    >
      <RefreshCw size={14} aria-hidden="true" />
      <span className="max-[900px]:sr-only">Refresh</span>
    </Button>
  );
}

/** The page's own actions in the shell's top bar. */
function PageLinks({
  tenant,
  timeZone,
  investigation: { view },
  executed,
  shareDisabledReason,
  children,
}: PanelProps & {
  readonly executed?: ExecutedSql;
  readonly shareDisabledReason?: string;
  readonly children?: ReactNode;
}) {
  return (
    <TopBarActions>
      <InvestigationLinks
        placement="topbar"
        tenantKey={tenant}
        range={view}
        timeZone={timeZone}
        shareTarget={() => shareTarget(view)}
        shareDisabledReason={shareDisabledReason}
        openInQuery={openInQuery(executed)}
      />
      {children}
    </TopBarActions>
  );
}

/* ── Overview ──────────────────────────────────────────────────────────── */

function OverviewPanel(props: PanelProps & { readonly onTimeZoneChange: (next: TimeZoneMode) => void }) {
  const { tenant, viewer, timeZone, investigation, onTimeZoneChange } = props;
  const { view, apply } = investigation;
  const refreshing = useIsFetching({ queryKey: ['tenant', tenant, viewer, 'observe', 'overview'] }) > 0;
  return (
    <div className="flex min-h-full flex-col">
      <h1 className="sr-only">Observe overview</h1>
      <PageLinks {...props} />
      {/* Raised so its menus open over the results below. */}
      <div className="relative z-10 shrink-0 border-b border-[var(--border)] bg-[var(--bg)] px-5 py-2.5 max-[900px]:px-3">
        <div className="flex flex-wrap items-center gap-2">
          <ScopeMenus investigation={investigation} values={(field) => <OverviewScope {...props} field={field} />} />
          <InvestigationBar
            variant="toolbar"
            tenantKey={tenant}
            range={view}
            onRangeChange={({ from, to }) => apply({ from, to })}
            timeZone={timeZone}
            onTimeZoneChange={onTimeZoneChange}
          />
          <ResetZoomButton investigation={investigation} />
          <RefreshButton {...props} refreshing={refreshing} className="ml-auto" />
        </div>
        <div className="mt-2 empty:hidden">
          <PhaseNotice phase={investigation.phase} />
        </div>
      </div>
      <OverviewView {...props} />
    </div>
  );
}

/** Every service or environment the window reported. Both menus share one read. */
function OverviewScope({ tenant, viewer, investigation, field }: PanelProps & { readonly field: ScopeField }) {
  const { view, apply } = investigation;
  const { key } = FACETS[field];
  const query = useQuery(observeOverviewSelectorsQueryOptions(tenant, viewer, { from: view.from, to: view.to }));
  return (
    <ReadState query={query} loading="Loading…">
      {(data) => {
        // A selection stays removable even when this window no longer reports it.
        const values = [
          ...new Set([...(view[key] ?? []), ...(field === 'service_name' ? data.services : data.environments)]),
        ];
        return values.length === 0 ? (
          <p className="m-0 p-2 text-[12px] text-[var(--muted)]">None in this window.</p>
        ) : (
          values.map((value) => (
            <Checkbox
              key={value}
              checked={view[key]?.includes(value) ?? false}
              onChange={() => apply(selectionPatch(view, key, value))}
              label={
                <span title={value} className="truncate">
                  {value || '(empty)'}
                </span>
              }
              className="flex h-[30px] w-full min-w-0 cursor-pointer rounded-md px-2 text-[13px] hover:bg-[var(--declare-soft)] [&>input]:shrink-0"
            />
          ))
        );
      }}
    </ReadState>
  );
}

/* ── Logs, traces, spans and metrics ───────────────────────────────────── */

/** One signal's scope, range, Live and WHERE over its results. */
function SearchToolbar({
  signal,
  onTimeZoneChange,
  scope,
  chips,
  children,
  ...panel
}: PanelProps & {
  readonly signal: ObserveSignalKind;
  readonly onTimeZoneChange: (next: TimeZoneMode) => void;
  /** The values one scope menu offers. */
  readonly scope: (field: ScopeField) => ReactNode;
  /** Selections no menu shows. */
  readonly chips?: ReactNode;
  readonly children?: ReactNode;
}) {
  const { tenant, timeZone, investigation } = panel;
  const { view, live, apply } = investigation;
  return (
    <PredicateBar
      variant="toolbar"
      ariaLabel="Observe WHERE filter"
      placeholder="service_name = 'api' AND attributes ->> 'http.method' = 'POST'"
      phase={investigation.phase}
      committed={view.where}
      draft={investigation.draft}
      onDraft={investigation.setDraft}
      onApply={investigation.applyDraft}
    >
      <ScopeMenus investigation={investigation} values={scope} />
      <InvestigationBar
        variant="toolbar"
        tenantKey={tenant}
        range={view}
        onRangeChange={({ from, to }) => apply({ from, to })}
        timeZone={timeZone}
        onTimeZoneChange={onTimeZoneChange}
        live={live.status !== 'paused'}
        onLiveToggle={investigation.setLive}
        liveHeld={live.status === 'held'}
        liveArrivals={live.status === 'held' ? live.arrivals.size : 0}
        onLiveResume={investigation.resume}
      >
        <div className="flex min-w-0 flex-1 flex-wrap justify-end gap-1.5 max-[900px]:order-last max-[900px]:basis-full max-[900px]:justify-start max-[900px]:empty:hidden">
          {chips}
        </div>
        {/* On a narrow screen the panel starts at the toolbar's left edge, so it fits wherever the button wraps. */}
        <div className="max-[900px]:[&>div]:static">
          <AttributePicker {...panel} signal={signal} />
        </div>
        {children}
      </InvestigationBar>
    </PredicateBar>
  );
}

/** An explorer in the shell's own chrome: links in the top bar, facets in the sidebar, and one toolbar over the results. */
function ExplorerPanel({
  tab,
  query,
  sidebar,
  drawerOpen,
  onDrawerOpen,
  onTimeZoneChange,
  children,
  ...panel
}: PanelProps & {
  readonly tab: FacetTab;
  readonly query: PageRead<ExecutedSql>;
  /** Whether the shell shows its sidebar, which then holds the filters instead of the drawer. */
  readonly sidebar: boolean;
  readonly drawerOpen: boolean;
  readonly onDrawerOpen: (open: boolean) => void;
  readonly onTimeZoneChange: (next: TimeZoneMode) => void;
  readonly children: ReactNode;
}) {
  const { view, apply } = panel.investigation;
  const facetRail = facetRailProps(panel, tab);

  // Service and Environment already show their selection on their own menus.
  const chips = facetRail.fields
    .filter(({ id }) => id !== 'service_name' && id !== 'deployment_environment')
    .flatMap(({ id, title, selected, valueLabel }) =>
      selected.map((value) => {
        const label = valueLabel?.(value) ?? value;
        return (
          <Chip
            key={`${id}:${value}`}
            onRemove={() => apply(selectionPatch(view, FACETS[id].key, value))}
            removeLabel={`Remove ${title.toLowerCase()} filter ${label}`}
            className="h-7 max-w-[280px]"
          >
            {title} <b className="font-semibold">{label}</b>
          </Chip>
        );
      }),
    );

  return (
    <div className="flex h-full flex-col">
      <PageLinks {...panel} executed={query.data}>
        <RefreshButton {...panel} refreshing={query.isFetching} />
      </PageLinks>
      <SidebarExtra>
        <FacetRail {...facetRail} variant="sidebar" />
      </SidebarExtra>
      <Drawer open={drawerOpen && !sidebar} onOpenChange={onDrawerOpen} title="Filters" className="w-[320px]">
        <FacetRail {...facetRail} open variant="drawer" />
      </Drawer>

      <SearchToolbar
        {...panel}
        signal={tab}
        onTimeZoneChange={onTimeZoneChange}
        scope={(field) => (
          // The rail's own field, so a menu opens from the cache the rail filled.
          <FacetRail
            {...facetRail}
            variant="menu"
            open
            fields={facetRail.fields.filter(({ id }) => id === field)}
            expandedFields={[field]}
          />
        )}
        chips={chips}
      >
        <Button
          type="button"
          variant="ghost"
          aria-expanded={sidebar ? view.facetOpen !== 0 : drawerOpen}
          onClick={sidebar ? facetRail.onToggleOpen : () => onDrawerOpen(true)}
          className="px-2 text-[13px]"
        >
          <Filter size={14} aria-hidden="true" />
          Filters
        </Button>
      </SearchToolbar>

      {children}
    </div>
  );
}
