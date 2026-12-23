/**
 * Verify investigation workbench: the executions of one window and filter, with
 * their timeline, verdict totals, busiest Verifiers, and facets.
 *
 * The list, the summary, and each facet are read on their own, so rows never
 * wait for charts and one failure hides nothing else. Paging, sorting, and
 * grouping reload only the list.
 */
import { useMemo, useState, type CSSProperties, type ReactNode } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useQuery, useQueryClient, type UseQueryResult } from '@tanstack/react-query';
import {
  ArrowDown,
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  ChevronDown,
  ChevronUp,
  ChevronsUpDown,
  CircleAlert,
  CircleCheck,
  CircleDashed,
  CircleX,
  Columns2,
  Filter,
  type LucideIcon,
} from 'lucide-react';
import { TimelineChart } from '@spa/components/Charts';
import {
  FacetRail,
  HoldRegion,
  PredicateBar,
  ReadState,
  type FacetRailProps,
} from '@spa/components/FacetRail';
import { InvestigationBar, InvestigationLinks } from '@spa/components/InvestigationBar';
import {
  Button,
  Checkbox,
  Chip,
  Drawer,
  Dropdown,
  EmptyState,
  FOCUS,
  ProblemNotice,
  Select,
  TableHead,
  TableRow,
  cn,
} from '@spa/components/ui/core';
import type {
  ShortLinkTargetVerify,
  VerifyExecutionRow,
  VerifyFacetField,
  VerifyGroupBy,
  VerifySearchRequest,
  VerifyShortLinkState,
  VerifySortField,
  VerifySummaryRequest,
  VerifySummaryResponse,
} from '@spa/generated/contracts';
import { fmtDuration, fmtNumber, fmtShortId } from '@spa/lib/format';
import {
  VERIFY_DEFAULT_RANGE_MS,
  VERIFY_FACETS,
  VERIFY_GROUPS,
  parseVerifySearch,
  useInvestigationLifecycle,
  verifyFilters,
  verifySearchFromLink,
  withDefaultRange,
  type InvestigationReads,
  type VerifySearch,
  type VerifySelectionKey,
} from '@spa/lib/investigation';
import {
  executionStateQueryOptions,
  facetFieldQueryOptions,
  verifySearchQueryOptions,
  verifySummaryQueryOptions,
  type FacetKeyInput,
} from '@spa/lib/queries';
import {
  fmtTimestamp,
  readTimeZoneMode,
  writeTimeZoneMode,
  type TimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';
import { SidebarExtra, TopBarActions, useTenantSession } from '@spa/routes/tenant/TenantLayout';

type AppliedVerifySearch = VerifySearch & UtcRange;

const FACETS: Readonly<Record<VerifyFacetField, { readonly title: string; readonly key: VerifySelectionKey }>> = {
  verdict: { title: 'Verdict', key: 'verdict' },
  status: { title: 'Status', key: 'status' },
  verifier_card_uid: { title: 'Verifier', key: 'verifier' },
  service_name: { title: 'Service', key: 'service' },
  subject_name: { title: 'Subject', key: 'subject' },
  repository: { title: 'Repository', key: 'repository' },
  run_id: { title: 'Run', key: 'run' },
  group_id: { title: 'Group', key: 'group' },
  pull_request: { title: 'Pull Request', key: 'pr' },
};

const DEFAULT_FACETS: readonly VerifyFacetField[] = ['verdict'];

const GROUPS: Readonly<Record<VerifyGroupBy, { readonly label: string; readonly missing: string }>> = {
  subject_name: { label: 'Subject', missing: 'No subject' },
  service_name: { label: 'Service', missing: 'No service' },
  run_id: { label: 'Run', missing: 'No run' },
  group_id: { label: 'Group', missing: 'No group' },
  pull_request: { label: 'Pull Request', missing: 'No PR' },
};

const PAGE_SIZE = 50;

const parseSearch = (raw: object) =>
  withDefaultRange(parseVerifySearch({ ...raw }), VERIFY_DEFAULT_RANGE_MS);

function searchRequest(search: AppliedVerifySearch): VerifySearchRequest {
  return {
    from: search.from,
    to: search.to,
    filters: verifyFilters(search),
    sort: search.sort ?? 'recorded_at',
    direction: search.dir ?? 'desc',
    ...(search.groupBy ? { group_by: search.groupBy } : {}),
    limit: PAGE_SIZE,
    ...(search.cursor ? { cursor: search.cursor } : {}),
    include_labels: true,
  };
}

function summaryRequest(search: AppliedVerifySearch): VerifySummaryRequest {
  return {
    from: search.from,
    to: search.to,
    filters: verifyFilters(search),
    series: ['timeline', 'verdicts', 'top_verifiers'],
  };
}

function facetInput(search: AppliedVerifySearch, field: VerifyFacetField): FacetKeyInput {
  return {
    domain: 'verify',
    field,
    from: search.from,
    to: search.to,
    filters: verifyFilters(search),
    search: '',
    limit: 10,
    cursor: null,
  };
}

function pageReads(tenant: string, viewer: string, search: AppliedVerifySearch): InvestigationReads {
  const facets = search.facetOpen === 0 ? [] : (search.facets ?? DEFAULT_FACETS);
  return {
    population: verifySearchQueryOptions(tenant, viewer, searchRequest(search)),
    support: [
      verifySummaryQueryOptions(tenant, viewer, summaryRequest(search)),
      ...facets.map((field) => facetFieldQueryOptions(tenant, viewer, facetInput(search, field))),
    ],
  };
}

function shareTarget(search: AppliedVerifySearch): ShortLinkTargetVerify {
  return {
    route_kind: 'verify',
    from: search.from,
    to: search.to,
    where_sql: search.where,
    service: search.service?.[0],
    statuses: search.status,
    verdicts: search.verdict,
    verifiers: search.verifier,
    repositories: search.repository,
    subjects: search.subject,
    runs: search.run,
    groups: search.group,
    pull_requests: search.pr,
    sort: search.sort,
    dir: search.dir,
    group_by: search.groupBy,
    facets: search.facets,
    facet_open: search.facetOpen === 0 ? false : undefined,
  };
}

function toggled(values: readonly string[] | undefined, value: string): string[] | undefined {
  const next = values?.includes(value) ? values.filter((each) => each !== value) : [...(values ?? []), value];
  return next.length > 0 ? next : undefined;
}

/** The wire spelling of a missing verdict in filters and facet values. */
const NO_VERDICT = '__null__';

interface VerdictStyle {
  readonly value: string;
  readonly label: string;
  readonly Icon: LucideIcon;
  readonly ink: string;
  /** Bar color when the chart shows only this verdict. */
  readonly color: string;
}

const VERDICTS: readonly VerdictStyle[] = [
  { value: 'passed', label: 'Passed', Icon: CircleCheck, ink: 'text-[var(--ok-text)]', color: 'var(--ok)' },
  { value: 'failed', label: 'Failed', Icon: CircleX, ink: 'text-[var(--danger-text)]', color: 'var(--failure)' },
  { value: 'inconclusive', label: 'Inconclusive', Icon: CircleAlert, ink: 'text-[var(--warn-text)]', color: 'var(--warn)' },
  { value: NO_VERDICT, label: 'No verdict', Icon: CircleDashed, ink: 'text-[var(--muted)]', color: 'var(--muted)' },
];

/** A stored code as a word → "Timed out". */
function titled(code: string): string {
  const words = code.replaceAll('_', ' ');
  return `${words.charAt(0).toUpperCase()}${words.slice(1)}`;
}

function verdictStyle(verdict: string | null | undefined): VerdictStyle {
  const value = verdict ?? NO_VERDICT;
  return (
    VERDICTS.find((each) => each.value === value) ?? {
      value,
      label: titled(value),
      Icon: CircleDashed,
      ink: 'text-[var(--muted)]',
      color: 'var(--muted)',
    }
  );
}

/** Columns that give way at 520px and below, leaving verdict, Verifier and time. `max-[521px]` compiles to `width < 521px`. */
const WIDE_ONLY = 'max-[521px]:hidden';

type ColumnId = 'verdict' | 'verifier' | 'card' | 'time' | 'duration' | 'status' | 'run' | 'service' | 'execution';

interface Column {
  readonly id: ColumnId;
  readonly label: string;
  /** Starting width in pixels; readers resize from here. */
  readonly width: number;
  readonly sort?: VerifySortField;
  /** The heading itself sorts; other columns only show an order chosen by the link. */
  readonly sortable?: true;
  /** Always shown, on phones too, so absent from the Columns menu. */
  readonly fixed?: true;
  /** Width at 520px and below, or how the column leaves. */
  readonly narrow: string;
}

const COLUMNS: readonly Column[] = [
  { id: 'verdict', label: 'Verdict', width: 132, sort: 'verdict', fixed: true, narrow: 'max-[521px]:w-[113px]' },
  { id: 'verifier', label: 'Verifier', width: 194, fixed: true, narrow: 'max-[521px]:w-auto' },
  { id: 'card', label: 'Card', width: 175, sort: 'subject_name', narrow: WIDE_ONLY },
  { id: 'time', label: 'Time', width: 160, sort: 'recorded_at', sortable: true, fixed: true, narrow: 'max-[521px]:w-[124px]' },
  { id: 'duration', label: 'Duration', width: 105, sort: 'duration_ms', sortable: true, narrow: WIDE_ONLY },
  { id: 'status', label: 'Status', width: 112, sort: 'status', narrow: WIDE_ONLY },
  { id: 'run', label: 'Run', width: 130, narrow: WIDE_ONLY },
  { id: 'service', label: 'Service', width: 140, sort: 'service_name', narrow: WIDE_ONLY },
  { id: 'execution', label: 'Execution', width: 130, narrow: WIDE_ONLY },
];
const MIN_WIDTH = 90;
const MAX_WIDTH = 410;

const PAD = 'px-3 max-[1320px]:px-2 max-[521px]:px-[5px]';
const FIRST_PAD = 'pl-[21px] max-[1320px]:pl-[15px] max-[900px]:pl-3';
const CELL = 'h-9 truncate py-0 text-[14px] max-[521px]:h-[42px]';
const ID_LINK =
  'rounded-sm font-mono text-[13px] tracking-[-0.035em] text-[var(--declare)] no-underline hover:underline focus-visible:-outline-offset-2';

/** The search contract has no `subject_version` yet; the Card column shows it once the server sends it. */
type ExecutionRow = VerifyExecutionRow & { readonly subject_version?: string | null };

/** Row times in the viewer's zone: the clock alone while the window stays within one day, otherwise dated. */
function rowClock(range: UtcRange, timeZone: TimeZoneMode): (iso: string) => string {
  const zone = timeZone === 'utc' ? 'UTC' : undefined;
  const day = new Intl.DateTimeFormat('en-US', { dateStyle: 'short', timeZone: zone });
  const oneDay = day.format(new Date(range.from)) === day.format(new Date(range.to));
  const clock = new Intl.DateTimeFormat('en-US', {
    ...(!oneDay && { month: 'short', day: 'numeric' }),
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hourCycle: 'h23',
    timeZone: zone,
  });
  return (iso) => clock.format(new Date(iso));
}

/** Where the page sits in the results → "51–81 of 81"; a page linked partway through has no known position. */
function pageRange(shown: number, pagesBefore: number | undefined, total: number | null | undefined): string {
  let range = `${shown} rows`;
  if (shown === 0) range = '0';
  else if (pagesBefore !== undefined) {
    const before = pagesBefore * PAGE_SIZE;
    range = `${fmtNumber(before + 1)}–${fmtNumber(before + shown)}`;
  }
  return typeof total === 'number' ? `${range} of ${fmtNumber(total)}` : range;
}

export default function VerifyPage({
  search,
  shortLinkOverride,
}: {
  readonly search?: VerifySearch;
  readonly shortLinkOverride?: VerifyShortLinkState;
}) {
  const session = useTenantSession();
  const applied = useMemo(
    () =>
      shortLinkOverride
        ? withDefaultRange(verifySearchFromLink(shortLinkOverride), VERIFY_DEFAULT_RANGE_MS)
        : parseSearch(search ?? {}),
    [search, shortLinkOverride],
  );
  if (!applied.ok) {
    return (
      <div className="max-w-[640px] p-6">
        <h1 className="sr-only">Verify</h1>
        <ProblemNotice problem={applied.problem} />
      </div>
    );
  }
  return (
    <VerifyInvestigation
      key={`${session.tenant}:${session.principal_id}`}
      tenant={session.tenant}
      viewer={session.principal_id}
      applied={applied.value}
    />
  );
}

function VerifyInvestigation({
  tenant,
  viewer,
  applied,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly applied: AppliedVerifySearch;
}) {
  const queryClient = useQueryClient();
  const base = `/t/${encodeURIComponent(tenant)}`;
  const [timeZone, setTimeZone] = useState<TimeZoneMode>(readTimeZoneMode);
  /** Mounted only while the shell shows its sidebar; otherwise filters open in a drawer. */
  const [sidebar, setSidebar] = useState<HTMLDivElement | null>(null);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [hidden, setHidden] = useState<readonly ColumnId[]>(['service', 'execution']);
  const investigation = useInvestigationLifecycle<AppliedVerifySearch, VerifyExecutionRow>({
    applied,
    path: `${base}/verify`,
    parse: parseSearch,
    reads: (search) => pageReads(tenant, viewer, search),
    rowIdentity: (row) => row.execution_id,
  });
  const { view, live, apply, show, brush } = investigation;

  const listQuery = useQuery(verifySearchQueryOptions(tenant, viewer, searchRequest(view)));
  const summaryQuery = useQuery(verifySummaryQueryOptions(tenant, viewer, summaryRequest(view)));

  const expandedFacets = view.facets ?? DEFAULT_FACETS;
  const services = view.service ?? [];
  const sort = view.sort ?? 'recorded_at';
  const dir = view.dir ?? 'desc';
  const { groupBy } = view;
  const summary = summaryQuery.data;
  const total = summary?.total_executions;
  const clock = rowClock(view, timeZone);
  const columns = COLUMNS.filter(({ id }) => !hidden.includes(id));
  const page = listQuery.data;
  const rows: readonly ExecutionRow[] = live.status === 'held' ? live.rows : (page?.items ?? []);

  function toggleColumn({ id, sort: field }: Column) {
    const hiding = !hidden.includes(id);
    setHidden(hiding ? [...hidden, id] : hidden.filter((each) => each !== id));
    // Rows never stay in an order whose heading is gone.
    if (hiding && field === sort) apply({ sort: undefined, dir: undefined });
  }

  const verifierNames = new Map(
    [...(summary?.top_verifiers ?? []), ...(listQuery.data?.items ?? [])].flatMap((each) =>
      each.verifier_card_uid && each.verifier_name
        ? [[each.verifier_card_uid, `${each.verifier_name}@${each.verifier_version ?? ''}`] as const]
        : [],
    ),
  );

  function valueLabel(field: VerifyFacetField, value: string): string | undefined {
    if (field === 'verdict') return verdictStyle(value).label;
    if (field === 'status') return titled(value);
    return field === 'verifier_card_uid' ? verifierNames.get(value) : undefined;
  }

  function toggleValue(field: VerifyFacetField, value: string) {
    const { key } = FACETS[field];
    const patch: Partial<VerifySearch> = {};
    patch[key] = toggled(view[key], value);
    apply(patch);
  }

  const facetRail: FacetRailProps<VerifyFacetField> = {
    tenantKey: tenant,
    viewerId: viewer,
    open: view.facetOpen !== 0,
    onToggleOpen: () => show({ facetOpen: view.facetOpen === 0 ? undefined : 0 }),
    fields: VERIFY_FACETS.map((id) => ({
      id,
      title: FACETS[id].title,
      selected: view[FACETS[id].key] ?? [],
      valueLabel: (value) => valueLabel(id, value),
    })),
    expandedFields: expandedFacets,
    onToggleField: (id) => show({ facets: toggledFacet(expandedFacets, id) }),
    onToggleValue: toggleValue,
    facetInput: (id) => facetInput(view, id),
  };

  const chips = VERIFY_FACETS.flatMap((field) =>
    (view[FACETS[field].key] ?? []).map((value) => {
      const { title } = FACETS[field];
      const label = valueLabel(field, value) ?? (field === 'verifier_card_uid' ? fmtShortId(value) : value);
      return (
        <Chip
          key={`${field}:${value}`}
          onRemove={() => toggleValue(field, value)}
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
      <TopBarActions>
        <InvestigationLinks
          placement="topbar"
          tenantKey={tenant}
          range={view}
          timeZone={timeZone}
          shareTarget={() => (services.length > 1 ? null : shareTarget(view))}
          shareDisabledReason={
            services.length > 1 ? 'A shared Verify link holds one service. Select one to share.' : null
          }
          openInQuery={
            listQuery.data?.executed_sql
              ? { sql: listQuery.data.executed_sql, params: listQuery.data.executed_params }
              : undefined
          }
        />
      </TopBarActions>
      <SidebarExtra>
        <div ref={setSidebar}>
          <FacetRail {...facetRail} variant="sidebar" />
        </div>
      </SidebarExtra>
      <Drawer open={drawerOpen && !sidebar} onOpenChange={setDrawerOpen} title="Filters" className="w-[320px]">
        <FacetRail {...facetRail} open variant="drawer" />
      </Drawer>

      <PredicateBar
        variant="toolbar"
        ariaLabel="Verify WHERE filter"
        placeholder="subject_name = 'alpha-prompt' AND verdict = 'failed'"
        phase={investigation.phase}
        committed={view.where}
        draft={investigation.draft}
        onDraft={investigation.setDraft}
        onApply={investigation.applyDraft}
      >
        <InvestigationBar
          variant="toolbar"
          tenantKey={tenant}
          range={view}
          onRangeChange={({ from, to }) => apply({ from, to })}
          timeZone={timeZone}
          onTimeZoneChange={(next) => {
            setTimeZone(next);
            writeTimeZoneMode(next);
          }}
          live={live.status !== 'paused'}
          onLiveToggle={investigation.setLive}
          liveHeld={live.status === 'held'}
          liveArrivals={live.status === 'held' ? live.arrivals.size : 0}
          onLiveResume={investigation.resume}
        >
          <div className="flex min-w-0 flex-1 flex-wrap justify-end gap-1.5 max-[900px]:order-last max-[900px]:basis-full max-[900px]:justify-start max-[900px]:empty:hidden">
            {chips}
          </div>
          <Button
            type="button"
            variant="ghost"
            aria-expanded={sidebar ? view.facetOpen !== 0 : drawerOpen}
            onClick={sidebar ? facetRail.onToggleOpen : () => setDrawerOpen(true)}
            className="px-2 text-[13px]"
          >
            <Filter size={14} aria-hidden="true" />
            Filters
          </Button>
        </InvestigationBar>
      </PredicateBar>

      <SummaryBand
        query={summaryQuery}
        view={view}
        timeZone={timeZone}
        onBrush={brush}
        onResetZoom={investigation.canResetZoom ? investigation.resetZoom : undefined}
        onToggleVerifier={(uid) => toggleValue('verifier_card_uid', uid)}
      />

      {/* Raised so the Columns menu opens over the sticky heading. */}
      <div className="relative z-[5] flex min-h-[43px] shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-y border-[var(--border)] px-[22px] py-1.5 max-[900px]:px-3">
        <h2 className="m-0 mr-auto text-[14px] font-semibold text-[var(--text)]">
          Executions
          {typeof total === 'number' && (
            <span className={cn('ml-2 font-normal text-[var(--muted)]', WIDE_ONLY)}>{fmtNumber(total)}</span>
          )}
        </h2>
        <Select
          aria-label="Group executions by"
          value={groupBy ?? ''}
          onChange={(event) => apply({ groupBy: VERIFY_GROUPS.find((each) => each === event.currentTarget.value) })}
          className={cn(
            'h-7 w-auto border-transparent bg-transparent px-1.5 text-[13px] text-[var(--muted)]',
            // A linked grouping can still be cleared on a phone.
            !groupBy && WIDE_ONLY,
          )}
        >
          <option value="">No grouping</option>
          {VERIFY_GROUPS.map((group) => (
            <option key={group} value={group}>
              Group by {GROUPS[group].label}
            </option>
          ))}
        </Select>
        <div className={WIDE_ONLY}>
          <Dropdown
            align="end"
            panelLabel="Visible columns"
            triggerVariant="ghost"
            triggerClassName="h-7 px-2 text-[13px] text-[var(--text)]"
            trigger={
              <>
                <Columns2 size={15} aria-hidden="true" />
                Columns
              </>
            }
          >
            {() =>
              COLUMNS.filter(({ fixed }) => !fixed).map((column) => (
                <Checkbox
                  key={column.id}
                  label={column.label}
                  checked={!hidden.includes(column.id)}
                  onChange={() => toggleColumn(column)}
                  className="flex h-8 w-full cursor-pointer rounded-md px-2.5 text-[13px] hover:bg-[var(--surface-hover)]"
                />
              ))
            }
          </Dropdown>
        </div>
        {page && (
          <>
            <span aria-hidden="true" className={cn('mx-1 h-[17px] w-px bg-[var(--border)]', WIDE_ONLY)} />
            <span className="px-1.5 text-[13px] text-[var(--muted)] tabular-nums max-[900px]:text-[12px]">
              {pageRange(rows.length, investigation.pagesBefore, total)}
            </span>
            <Button
              type="button"
              size="xs"
              variant="ghost"
              aria-label="Newer"
              title="Previous page"
              disabled={!investigation.canGoNewer}
              onClick={investigation.newer}
              className="w-7 px-0"
            >
              <ArrowLeft size={16} aria-hidden="true" />
            </Button>
            <Button
              type="button"
              size="xs"
              variant="ghost"
              aria-label="Older"
              title="Next page"
              disabled={!page.next_cursor}
              onClick={() => page.next_cursor && investigation.older(page.next_cursor)}
              className="w-7 px-0"
            >
              <ArrowRight size={16} aria-hidden="true" />
            </Button>
          </>
        )}
      </div>

      <div className="flex min-h-[340px] flex-1 flex-col">
        <ReadState query={listQuery} loading="Loading executions…">
          {() =>
            rows.length === 0 ? (
              <EmptyState
                title="No executions found"
                description="No executions matched the active window and filters."
                className="flex-1"
              />
            ) : (
              <HoldRegion live={live.status} onHold={investigation.hold} className="max-h-none min-h-0 flex-1">
                <ExecutionsTable
                  columns={columns}
                  rows={rows}
                  groupBy={groupBy}
                  sort={sort}
                  dir={dir}
                  onSort={(field) => apply({ sort: field, dir: field === sort && dir === 'desc' ? 'asc' : 'desc' })}
                  base={base}
                  timeZone={timeZone}
                  clock={clock}
                  onPrefetch={(row) =>
                    void queryClient.prefetchQuery(
                      executionStateQueryOptions(tenant, viewer, row.execution_id, row.result_id ?? null),
                    )
                  }
                />
              </HoldRegion>
            )
          }
        </ReadState>
      </div>
    </div>
  );
}

/* ── Summary ───────────────────────────────────────────────────────────── */

const MAX_RANKED = 5;

/** The window at a glance: total, verdicts, timeline lanes and the busiest Verifiers, all from one summary read. */
function SummaryBand({
  query,
  view,
  timeZone,
  onBrush,
  onResetZoom,
  onToggleVerifier,
}: {
  readonly query: Pick<UseQueryResult<VerifySummaryResponse, Error>, 'data' | 'error' | 'isFetching' | 'refetch'>;
  readonly view: AppliedVerifySearch;
  readonly timeZone: TimeZoneMode;
  readonly onBrush: (from: string, to: string) => void;
  readonly onResetZoom?: () => void;
  readonly onToggleVerifier: (uid: string) => void;
}) {
  const [open, setOpen] = useState(true);
  const summary = query.data;
  const total = summary?.total_executions;
  const toggleLabel = open ? 'Hide charts' : 'Show charts';
  return (
    <section aria-label="Execution summary" className="shrink-0 px-[22px] py-3.5 max-[900px]:px-3 max-[900px]:py-2.5">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
        <h1 className="m-0 text-[20px] font-bold tracking-[-0.035em] text-[var(--text)] max-[900px]:text-[17px]">
          {typeof total === 'number' ? `${fmtNumber(total)} executions` : 'Executions'}
        </h1>
        {summary && (
          <span className="text-[12px] text-[var(--muted)]">
            {summary.interval} · {timeZone === 'utc' ? 'UTC' : 'Local'}
          </span>
        )}
        <span className="flex-1" />
        {onResetZoom && (
          <Button
            type="button"
            size="xs"
            variant="ghost"
            onClick={onResetZoom}
            className="h-6 bg-[var(--declare-soft)] text-[12px] text-[var(--declare)]"
          >
            <ArrowLeft size={13} aria-hidden="true" />
            Reset zoom
          </Button>
        )}
        {summary && !summary.verdicts_problem && (
          <ul
            aria-label="Verdicts"
            className="m-0 flex list-none flex-wrap items-center gap-x-5 gap-y-1 p-0 text-[13px] max-[1170px]:order-last max-[1170px]:w-full max-[1170px]:gap-x-3"
          >
            {VERDICTS.map(({ value, label, Icon, ink }) => (
              <li key={value} className="inline-flex items-center gap-1.5">
                <Icon size={15} aria-hidden="true" className={ink} />
                {label}
                <b className="font-semibold tabular-nums">
                  {fmtNumber(summary.verdicts.find((each) => (each.verdict ?? NO_VERDICT) === value)?.count ?? 0)}
                </b>
              </li>
            ))}
          </ul>
        )}
        <Button
          type="button"
          size="xs"
          variant="ghost"
          aria-label={toggleLabel}
          title={toggleLabel}
          aria-expanded={open}
          onClick={() => setOpen(!open)}
          className="w-7 px-0"
        >
          {open ? <ChevronUp size={15} aria-hidden="true" /> : <ChevronDown size={15} aria-hidden="true" />}
        </Button>
      </div>
      {summary?.verdicts_problem && (
        <div className="mt-2">
          <ProblemNotice title="Verdict totals unavailable" problem={summary.verdicts_problem} />
        </div>
      )}
      {open && (
        <div className="mt-3 min-h-[190px]">
          <ReadState query={query} loading="Loading timeline…">
            {(data) => (
              <div className="grid gap-[26px] min-[1170px]:grid-cols-[minmax(0,1fr)_28%]">
                <div className="min-w-0">
                  {data.buckets_problem ? (
                    <ProblemNotice problem={data.buckets_problem} />
                  ) : (
                    <Lanes summary={data} view={view} timeZone={timeZone} onBrush={onBrush} />
                  )}
                </div>
                <RankedVerifiers summary={data} selected={view.verifier} onToggle={onToggleVerifier} />
              </div>
            )}
          </ReadState>
        </div>
      )}
    </section>
  );
}

/**
 * Execution counts over failed counts on one shared time axis. One selected
 * verdict draws a single lane: a second would repeat it or stay empty.
 */
function Lanes({
  summary,
  view,
  timeZone,
  onBrush,
}: {
  readonly summary: VerifySummaryResponse;
  readonly view: AppliedVerifySearch;
  readonly timeZone: TimeZoneMode;
  readonly onBrush: (from: string, to: string) => void;
}) {
  const only = view.verdict?.length === 1 ? verdictStyle(view.verdict[0]) : undefined;
  const lanes: readonly {
    readonly count: 'total' | 'failed';
    readonly label: string;
    readonly ink: string;
    readonly color: string;
    readonly height: number;
  }[] = only
    ? [{ count: 'total', label: `${only.label} executions`, ink: only.ink, color: only.color, height: 142 }]
    : [
        { count: 'total', label: 'All executions', ink: 'text-[var(--declare)]', color: 'var(--series-3)', height: 82 },
        {
          count: 'failed',
          label: 'Failed executions',
          ink: 'text-[var(--danger-text)]',
          color: 'var(--failure)',
          height: 54,
        },
      ];
  return (
    // The shared left margin fits the widest count, so part of it hangs into the page gutter.
    <div className="-ml-5 max-[900px]:-ml-3">
      {lanes.map(({ count, label, ink, color, height }, index) => (
        // The lane's title takes its series' ink instead of the muted legend color.
        <div key={count} className={cn('[&>div>div]:text-inherit [&_[data-legend-series]]:text-[12px] [&_[data-legend-series]]:font-medium', ink)}>
          <TimelineChart
            ariaLabel={count === 'total' ? 'Verify executions timeline' : 'Verify failed executions timeline'}
            timeZone={timeZone}
            syncKey="verify-lanes"
            onBrush={onBrush}
            height={height}
            colors={[color]}
            timeAxis={index === lanes.length - 1}
            plot={{
              from: view.from,
              to: view.to,
              intervalMs: summary.interval_ms,
              mark: 'bar',
              series: [
                {
                  id: count,
                  label,
                  quantity: { kind: 'count' },
                  points: summary.buckets.map((bucket) => ({ at: bucket.bucket_start, value: bucket[count] })),
                },
              ],
            }}
          />
        </div>
      ))}
    </div>
  );
}

/** The busiest Verifiers of this window; choosing one filters by it, choosing it again clears it. */
function RankedVerifiers({
  summary,
  selected,
  onToggle,
}: {
  readonly summary: VerifySummaryResponse;
  readonly selected: readonly string[] | undefined;
  readonly onToggle: (uid: string) => void;
}) {
  const ranked = summary.top_verifiers.slice(0, MAX_RANKED);
  const whole = summary.total_executions ?? ranked.reduce((sum, each) => sum + each.total, 0);
  return (
    <section
      aria-label="By Verifier"
      className="hidden min-w-0 border-l border-[var(--border)] pl-[22px] min-[1170px]:block"
    >
      <h2 className="m-0 mb-1.5 text-[13px] font-semibold text-[var(--text)]">By Verifier</h2>
      {summary.top_verifiers_problem ? (
        <ProblemNotice problem={summary.top_verifiers_problem} />
      ) : ranked.length === 0 ? (
        <p className="m-0 text-[13px] text-[var(--muted)]">No Verifiers in this window</p>
      ) : (
        <ul className="m-0 list-none p-0">
          {ranked.map((each) => {
            const name = each.verifier_name ?? fmtShortId(each.verifier_card_uid);
            const active = selected?.includes(each.verifier_card_uid) ?? false;
            return (
              <li key={each.verifier_card_uid}>
                <button
                  type="button"
                  aria-pressed={active}
                  title={each.verifier_version ? `${name}@${each.verifier_version}` : name}
                  onClick={() => onToggle(each.verifier_card_uid)}
                  className={cn(
                    '-mx-1.5 grid h-[30px] w-[calc(100%+12px)] cursor-pointer grid-cols-[minmax(0,1.3fr)_minmax(0,1fr)_auto] items-center gap-3 rounded-md border-0 bg-transparent px-1.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
                    active && 'bg-[var(--selected)] font-semibold',
                    FOCUS,
                    'focus-visible:-outline-offset-2',
                  )}
                >
                  <span className="truncate">
                    {name}
                    {each.verifier_version && (
                      <span className="ml-1.5 text-[12px] font-normal text-[var(--muted)]">v{each.verifier_version}</span>
                    )}
                  </span>
                  <span aria-hidden="true" className="h-1.5 overflow-hidden rounded-[2px] bg-[var(--border)]">
                    <span
                      className="block h-full bg-[var(--series-3)]"
                      style={{ width: `${whole > 0 ? (each.total / whole) * 100 : 0}%` }}
                    />
                  </span>
                  <span className="min-w-9 text-right tabular-nums">{fmtNumber(each.total)}</span>
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}

/* ── Results ───────────────────────────────────────────────────────────── */

function toggledFacet(expanded: readonly VerifyFacetField[], field: VerifyFacetField): VerifyFacetField[] {
  return expanded.includes(field) ? expanded.filter((each) => each !== field) : [...expanded, field];
}

function groupRows(
  rows: readonly ExecutionRow[],
  groupBy: VerifyGroupBy | undefined,
): Map<string | undefined, ExecutionRow[]> {
  const groups = new Map<string | undefined, ExecutionRow[]>();
  for (const row of rows) {
    const label = groupBy ? (row[groupBy] ?? GROUPS[groupBy].missing) : undefined;
    const members = groups.get(label);
    if (members) members.push(row);
    else groups.set(label, [row]);
  }
  return groups;
}

interface RowContext {
  readonly columns: readonly Column[];
  readonly base: string;
  readonly timeZone: TimeZoneMode;
  readonly clock: (iso: string) => string;
  readonly onPrefetch: (row: ExecutionRow) => void;
}

/** One page of executions under sticky headings. Column widths stay with this table and are never shared. */
function ExecutionsTable({
  rows,
  groupBy,
  sort,
  dir,
  onSort,
  ...context
}: RowContext & {
  readonly rows: readonly ExecutionRow[];
  readonly groupBy: VerifyGroupBy | undefined;
  readonly sort: VerifySortField;
  readonly dir: 'asc' | 'desc';
  readonly onSort: (field: VerifySortField) => void;
}) {
  const { columns, timeZone } = context;
  const [widths, setWidths] = useState<Partial<Record<ColumnId, number>>>({});
  const widthOf = ({ id, width }: Column) => widths[id] ?? width;
  const resize = (column: Column, by: number) =>
    setWidths((now) => ({
      ...now,
      [column.id]: Math.max(MIN_WIDTH, Math.min(MAX_WIDTH, (now[column.id] ?? column.width) + by)),
    }));
  const Arrow = dir === 'desc' ? ArrowDown : ArrowUp;

  return (
    <table
      aria-label="Verification executions"
      style={{ '--table-min': `${columns.reduce((sum, each) => sum + widthOf(each), 0)}px` } as CSSProperties}
      className="w-full min-w-[var(--table-min)] table-fixed border-collapse text-left max-[521px]:min-w-0"
    >
      <colgroup>
        {columns.map((column) => (
          <col
            key={column.id}
            style={{ '--column': `${widthOf(column)}px` } as CSSProperties}
            className={cn('w-[var(--column)]', column.narrow)}
          />
        ))}
      </colgroup>
      {/* A collapsed border scrolls away from a sticky heading; an inset shadow does not. */}
      <TableHead className="border-b-0 shadow-[inset_0_-1px_0_var(--border)]">
        <tr>
          {columns.map((column, index) => {
            const { id, label, sort: field, sortable } = column;
            const sorted = field === sort;
            const Icon = sorted ? Arrow : ChevronsUpDown;
            const content = (
              <>
                {label}
                {id === 'time' && <span className={WIDE_ONLY}>{timeZone === 'utc' ? '(UTC)' : '(Local)'}</span>}
                {(sorted || sortable) && <Icon size={14} aria-hidden="true" className="shrink-0" />}
              </>
            );
            return (
              <th
                key={id}
                scope="col"
                aria-sort={sorted ? (dir === 'desc' ? 'descending' : 'ascending') : undefined}
                className={cn(
                  'relative h-[34px] text-[13px] font-medium whitespace-nowrap text-[var(--muted)]',
                  PAD,
                  index === 0 && FIRST_PAD,
                  id === 'duration' && 'text-right',
                  !column.fixed && WIDE_ONLY,
                  sorted && 'font-semibold text-[var(--declare)]',
                )}
              >
                {sortable && field ? (
                  <button
                    type="button"
                    onClick={() => onSort(field)}
                    className={cn(
                      'inline-flex h-[26px] cursor-pointer items-center gap-1 rounded-sm border-0 bg-transparent p-0 text-inherit [font-weight:inherit] hover:text-[var(--declare)]',
                      FOCUS,
                    )}
                  >
                    {content}
                  </button>
                ) : (
                  <span className="inline-flex items-center gap-1">{content}</span>
                )}
                <span
                  role="separator"
                  tabIndex={0}
                  aria-orientation="vertical"
                  aria-label={`Resize ${label}`}
                  aria-valuemin={MIN_WIDTH}
                  aria-valuemax={MAX_WIDTH}
                  aria-valuenow={widthOf(column)}
                  onPointerDown={(event) => event.currentTarget.setPointerCapture(event.pointerId)}
                  onPointerMove={(event) => {
                    if (event.currentTarget.hasPointerCapture(event.pointerId)) resize(column, event.movementX);
                  }}
                  onKeyDown={(event) => {
                    if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
                    event.preventDefault();
                    resize(column, event.key === 'ArrowRight' ? 12 : -12);
                  }}
                  className={cn(
                    'group absolute inset-y-0 right-0 flex w-2 cursor-col-resize touch-none justify-end py-[9px] select-none',
                    WIDE_ONLY,
                    FOCUS,
                    'focus-visible:-outline-offset-2',
                  )}
                >
                  <span className="border-r border-[var(--border-soft)] group-hover:border-[var(--declare)]" />
                </span>
              </th>
            );
          })}
        </tr>
      </TableHead>
      <tbody>
        {[...groupRows(rows, groupBy)].map(([label, members]) => (
          <GroupBlock key={label ?? ''} groupLabel={label} rows={members} {...context} />
        ))}
      </tbody>
    </table>
  );
}

/** A name with its exact version, which stays whole while a long name truncates; below it on a phone. */
function Versioned({ version, children }: { readonly version?: string | null; readonly children: ReactNode }) {
  return (
    <div className="flex items-baseline gap-1.5 max-[1320px]:gap-1 max-[521px]:block max-[521px]:leading-[16px]">
      {children}
      {version && (
        <span className="shrink-0 text-[12px] tracking-[-0.02em] text-[var(--muted)] max-[521px]:block max-[521px]:text-[11px]">
          v{version}
        </span>
      )}
    </div>
  );
}

function GroupBlock({
  groupLabel,
  rows,
  ...context
}: RowContext & { readonly groupLabel?: string; readonly rows: readonly ExecutionRow[] }) {
  const { columns } = context;
  return (
    <>
      {groupLabel && (
        <tr className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]">
          {/* Three columns are always there; spanning more on a phone would add empty ones. */}
          <td colSpan={3} className={cn('h-8 truncate text-[13px] font-semibold text-[var(--text)]', FIRST_PAD)}>
            {groupLabel} ({rows.length})
          </td>
          {columns.length > 3 && <td colSpan={columns.length - 3} className={WIDE_ONLY} />}
        </tr>
      )}
      {rows.map((row) => (
        <ExecutionTableRow key={row.execution_id} row={row} {...context} />
      ))}
    </>
  );
}

function ExecutionTableRow({
  row,
  columns,
  base,
  timeZone,
  clock,
  onPrefetch,
}: RowContext & { readonly row: ExecutionRow }) {
  const navigate = useNavigate();
  const failed = row.verdict === 'failed';
  const target = {
    to: `${base}/verify/executions/${encodeURIComponent(row.execution_id)}` as never,
    search: (row.result_id ? { result_id: row.result_id } : {}) as never,
  };
  const idLink = (id: string) => (
    <Link {...target} onMouseEnter={() => onPrefetch(row)} title={id} className={cn(ID_LINK, FOCUS)}>
      {fmtShortId(id)}
    </Link>
  );

  function cell(id: ColumnId): ReactNode {
    switch (id) {
      case 'verdict': {
        const { label, Icon, ink } = verdictStyle(row.verdict);
        return (
          <td key={id} className={cn(CELL, PAD, FIRST_PAD, 'text-[13px] max-[521px]:text-[12px]')}>
            <span
              className={cn(
                'inline-flex items-center gap-[7px] align-middle font-medium max-[521px]:gap-1',
                failed && 'font-semibold',
                ink,
              )}
            >
              <Icon size={16} aria-hidden="true" className="shrink-0 max-[521px]:w-[13px]" />
              {label}
            </span>
          </td>
        );
      }
      case 'verifier': {
        const name =
          row.verifier_name ?? (row.verifier_card_uid ? fmtShortId(row.verifier_card_uid) : 'Unknown Verifier');
        return (
          <td key={id} className={cn(CELL, PAD)}>
            <Versioned version={row.verifier_version}>
              <Link
                {...target}
                onMouseEnter={() => onPrefetch(row)}
                title={row.verifier_version ? `${name}@${row.verifier_version}` : name}
                className={cn(
                  'truncate rounded-sm font-medium text-[var(--text)] no-underline hover:text-[var(--declare)] hover:underline max-[521px]:block max-[521px]:text-[13px]',
                  failed && 'font-bold',
                  FOCUS,
                  'focus-visible:-outline-offset-2',
                )}
              >
                {name}
              </Link>
            </Versioned>
          </td>
        );
      }
      case 'card': {
        const version = row.subject_version ? `@${row.subject_version}` : '';
        return (
          <td
            key={id}
            title={row.subject_kind && row.subject_name ? `${row.subject_kind}/${row.subject_name}${version}` : undefined}
            className={cn(CELL, PAD, WIDE_ONLY)}
          >
            <Versioned version={row.subject_name ? row.subject_version : undefined}>
              <span className="truncate">{row.subject_name ?? '—'}</span>
            </Versioned>
          </td>
        );
      }
      case 'time':
        return (
          <td
            key={id}
            title={fmtTimestamp(row.recorded_at, timeZone)}
            className={cn(
              CELL,
              PAD,
              'font-mono text-[13px] tracking-[-0.03em] text-[var(--muted)] tabular-nums max-[521px]:text-[12px] max-[521px]:leading-[16px]',
            )}
          >
            {clock(row.recorded_at)}
          </td>
        );
      case 'duration':
        return (
          <td key={id} className={cn(CELL, PAD, WIDE_ONLY, 'text-right text-[13px] tabular-nums')}>
            {row.duration_ms !== null && row.duration_ms !== undefined ? fmtDuration(Math.round(row.duration_ms)) : '—'}
          </td>
        );
      case 'status':
        return (
          <td key={id} title={titled(row.status)} className={cn(CELL, PAD, WIDE_ONLY, 'text-[13px] text-[var(--muted)]')}>
            {titled(row.status)}
          </td>
        );
      case 'run':
        return (
          <td key={id} className={cn(CELL, PAD, WIDE_ONLY)}>
            {idLink(row.run_id ?? row.execution_id)}
          </td>
        );
      case 'service':
        return (
          <td key={id} title={row.service_name ?? undefined} className={cn(CELL, PAD, WIDE_ONLY)}>
            {row.service_name ?? '—'}
          </td>
        );
      case 'execution':
        return (
          <td key={id} className={cn(CELL, PAD, WIDE_ONLY)}>
            {idLink(row.execution_id)}
          </td>
        );
    }
  }

  return (
    <TableRow
      data-execution-id={row.execution_id}
      failed={failed}
      onClick={(event) => {
        // Links keep their own behavior, and selecting text is not opening the row.
        if ((event.target as Element).closest('a') || window.getSelection()?.toString()) return;
        void navigate(target);
      }}
      className="cursor-pointer border-[var(--border-soft)] has-[:focus-visible]:bg-[var(--declare-soft)]"
    >
      {columns.map(({ id }) => cell(id))}
    </TableRow>
  );
}
