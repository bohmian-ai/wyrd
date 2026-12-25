/**
 * Workspace Home (`/t/$tenantKey/`).
 *
 * Four independent sections, so one that is slow, denied or failed never
 * holds back another: the newest failed verifications, the busiest observed
 * Services, the selected dashboard or the built-in starters, and registered
 * Cards. A shared Home shows exactly the dashboard and range it names.
 */
import { useState, type FormEvent, type ReactNode } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  BookOpen,
  ChevronDown,
  ChevronRight,
  CircleCheck,
  CircleDashed,
  CircleX,
  ExternalLink,
  LayoutDashboard,
  RotateCcw,
  SlidersHorizontal,
  TriangleAlert,
  X,
} from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { OutcomeCard, Sparkline, fmtClock, type TimePlot } from '@spa/components/Charts';
import { ShareDialog } from '@spa/components/ShareDialog';
import {
  Button,
  CONTROL,
  EmptyState,
  FOCUS,
  Input,
  LINK,
  Modal,
  Notice,
  ProblemNotice,
  Section,
  SelectMenu,
  cn,
} from '@spa/components/ui/core';
import type {
  AnalyticsAsset,
  DashboardDefinition,
  DashboardExecution,
  HomeServicesResponse,
  HomeShortLinkState,
  PanelExecution,
  VerifyExecutionRow,
  VerifySearchRequest,
} from '@spa/generated/contracts';
import { fmtAgo, fmtNumber, fmtShortId } from '@spa/lib/format';
import {
  deleteAnalyticsHome,
  postCreateAnalyticsAsset,
  putAnalyticsHome,
  putUpdateAnalyticsAsset,
} from '@spa/lib/http';
import { SpaHttpError, localFailureDisplay, problemGuidance, shownProblem, type ShownProblem } from '@spa/lib/problems';
import {
  analyticsAssetQueryOptions,
  analyticsAssetsQueryOptions,
  cardInventoryQueryOptions,
  dashboardDefinitionExecutionQueryOptions,
  dashboardExecQueryOptions,
  executionStateQueryOptions,
  homeSelectionQueryOptions,
  homeServicesQueryOptions,
  publishSavedAsset,
  queryKeys,
  verifySearchQueryOptions,
} from '@spa/lib/queries';
import {
  TIME_PRESETS,
  fmtTimestamp,
  presetRange,
  readTimeZoneMode,
  validateUtcRange,
  type TimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';
import { TopBarActions, useRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';

const HOME_RANGE_MS = 6 * 60 * 60_000;
const FAILURE_LIMIT = 10;
const RECENT_CARDS = 5;
const EMPTY_DASHBOARD: DashboardDefinition = { default_range: { last: '6h' }, variables: [], panels: [] };

const ACTION_LINK = cn(
  'inline-flex items-center gap-1 rounded-sm text-[12px] font-medium whitespace-nowrap text-[var(--declare)] no-underline hover:underline',
  FOCUS,
);
const LOADING = 'm-0 p-4 text-[13px] text-[var(--muted)]';
/** Top bar buttons show only their icon until the bar has room for words. */
const BAR_BUTTON = 'w-7 px-0 min-[1400px]:w-auto min-[1400px]:px-2';
const BAR_LABEL = 'sr-only min-[1400px]:not-sr-only';

/** Getting started, reopened at the guide this tab last showed. */
function useGuidesHref(): string {
  const { tenant } = useTenantSession();
  const open = useRecent().find((entry) => entry.key === 'getting-started');
  return open?.href ?? `/t/${encodeURIComponent(tenant)}/getting-started`;
}

/** The one dashboard shown on Home, resolved before anything about it runs. */
type HomeView =
  | { readonly state: 'loading' }
  | { readonly state: 'refused'; readonly problem: ShownProblem; readonly retry: () => void }
  | { readonly state: 'starters' }
  | { readonly state: 'dashboard'; readonly asset: AnalyticsAsset };

/** Editing Home. Once `selecting`, the dashboard exists and only its selection remains to be made. */
type HomeEdit =
  | { readonly state: 'closed' }
  | { readonly state: 'editing'; readonly base: AnalyticsAsset | null; readonly definition: DashboardDefinition }
  | { readonly state: 'selecting'; readonly saved: AnalyticsAsset };

interface HomeRouteSearch {
  readonly from?: string;
  readonly to?: string;
  readonly dashboard?: string;
  readonly revision?: string | number;
}

function Refusal({ error, onRetry }: { readonly error: unknown; readonly onRetry: () => void }) {
  return (
    <div className="grid justify-items-start gap-2">
      <ProblemNotice problem={shownProblem(error)} />
      <Button type="button" size="xs" onClick={onRetry}>
        Retry
      </Button>
    </div>
  );
}

/** A section whose own read failed or was denied, with its own retry. */
function Unavailable({
  what,
  effect,
  query,
}: {
  readonly what: string;
  /** What the reader cannot see because of it. */
  readonly effect: string;
  readonly query: { readonly error: unknown; readonly isFetching: boolean; readonly refetch: () => unknown };
}) {
  const problem = shownProblem(query.error);
  return (
    <div role="alert" className="flex min-h-[180px] flex-col items-center justify-center gap-2 px-4 py-6 text-center text-[13px] text-[var(--muted)]">
      <TriangleAlert size={18} aria-hidden="true" className="text-[var(--warn-text)]" />
      <p className="m-0 font-semibold">{problem.status === 403 ? `No access to ${what}` : `Couldn’t load ${what}`}</p>
      <p className="m-0">{effect}</p>
      <p className="m-0 max-w-[460px] text-[12px] [overflow-wrap:anywhere]">
        {problemGuidance(problem) || problem.title}
        {problem.code && <code className="ml-1.5 font-mono text-[11px]">{problem.code}</code>}
      </p>
      <Button type="button" disabled={query.isFetching} onClick={() => void query.refetch()}>
        {query.isFetching ? 'Retrying…' : `Retry ${what}`}
      </Button>
    </div>
  );
}

/** One Home section: a tinted title row with a short scope note, over an edge-to-edge body. */
function Panel({
  label,
  title,
  note,
  actions,
  children,
}: {
  readonly label: string;
  readonly title: string;
  readonly note: string;
  readonly actions?: ReactNode;
  readonly children: ReactNode;
}) {
  return (
    <Section
      aria-label={label}
      padded={false}
      className="min-w-0 rounded-lg [&>header]:bg-[var(--surface-2)]"
      title={
        <span className="flex min-w-0 items-baseline gap-2">
          <span className="shrink-0">{title}</span>
          <span className="hidden truncate text-[12px] font-normal text-[var(--muted)] @min-[600px]:inline">{note}</span>
        </span>
      }
      actions={actions}
    >
      {children}
    </Section>
  );
}

export default function HomePage({
  shortLinkOverride,
}: {
  readonly shortLinkOverride?: HomeShortLinkState;
} = {}) {
  const session = useTenantSession();
  const client = useQueryClient();
  const navigate = useNavigate();
  const [tenant, viewer] = [session.tenant, session.principal_id];
  const base = `/t/${encodeURIComponent(tenant)}`;
  const search = useSearch({ strict: false }) as HomeRouteSearch;

  const [timeZone] = useState(() => readTimeZoneMode());
  const [defaultRange] = useState(() => presetRange(HOME_RANGE_MS));
  const [picking, setPicking] = useState(false);
  const [edit, setEdit] = useState<HomeEdit>({ state: 'closed' });

  const from = (shortLinkOverride ? shortLinkOverride.from : search.from) ?? undefined;
  const to = (shortLinkOverride ? shortLinkOverride.to : search.to) ?? undefined;
  const linked = validateUtcRange(from, to, HOME_RANGE_MS);
  const range = from === undefined && to === undefined ? defaultRange : linked.ok ? linked.range : null;

  const namedId = (shortLinkOverride ? shortLinkOverride.dashboard_id : search.dashboard) ?? null;
  const namedRevision = shortLinkOverride
    ? (shortLinkOverride.revision ?? null)
    : search.revision === undefined
      ? null
      : Number(search.revision);
  /** Whether this is the viewer's own Home, which only then can be changed. */
  const own = !shortLinkOverride && namedId === null;

  const selectionQuery = useQuery({ ...homeSelectionQueryOptions(tenant, viewer), enabled: own });
  const namedQuery = useQuery({
    ...analyticsAssetQueryOptions(tenant, viewer, namedId ?? '', namedRevision),
    enabled: namedId !== null,
    retry: false,
  });

  function resolve(): HomeView {
    if (!own && namedId === null) return { state: 'starters' };
    const query = own ? selectionQuery : namedQuery;
    if (query.isError) {
      return { state: 'refused', problem: shownProblem(query.error), retry: () => void query.refetch() };
    }
    if (!query.data) return { state: 'loading' };
    const asset = own ? (selectionQuery.data?.dashboard ?? null) : (namedQuery.data ?? null);
    return asset ? { state: 'dashboard', asset } : { state: 'starters' };
  }
  const view = resolve();

  const reset = useMutation({
    mutationFn: async () => {
      await deleteAnalyticsHome(tenant);
      await client.invalidateQueries({ queryKey: queryKeys.homeSelection(tenant, viewer) });
    },
    retry: false,
  });

  /** Open the editor on `definition`; nothing changes until the viewer saves it. */
  function editHome(definition: DashboardDefinition) {
    const asset = view.state === 'dashboard' ? view.asset : null;
    // Without edit access the change is saved as the viewer's own copy.
    setEdit({ state: 'editing', base: asset?.summary.access.edit ? asset : null, definition });
  }

  function customize() {
    if (view.state !== 'dashboard') editHome(EMPTY_DASHBOARD);
    else if (view.asset.definition.kind === 'dashboard') editHome(view.asset.definition.spec);
  }

  const guides = useGuidesHref();
  const shareReason = !range
    ? 'This link has no valid range.'
    : view.state === 'dashboard' || view.state === 'starters'
      ? null
      : 'Home is not ready to share.';

  return (
    <>
      <TopBarActions>
        <div className="flex items-center gap-1 sm:gap-2">
          {range && <CheckedAt range={range} timeZone={timeZone} />}
          {own && (
            <>
              <Link to={guides as never} title="Getting started" className={cn(CONTROL, 'h-7 gap-1.5 text-[13px]', BAR_BUTTON, 'justify-center')}>
                <BookOpen size={14} aria-hidden="true" />
                <span className={BAR_LABEL}>Getting started</span>
              </Link>
              <Button type="button" size="xs" title="Select dashboard" className={BAR_BUTTON} onClick={() => setPicking(true)}>
                <LayoutDashboard size={14} aria-hidden="true" />
                <span className={BAR_LABEL}>Select dashboard</span>
              </Button>
              <Button
                type="button"
                size="xs"
                title="Customize home"
                className={BAR_BUTTON}
                disabled={view.state === 'loading' || view.state === 'refused'}
                onClick={customize}
              >
                <SlidersHorizontal size={14} aria-hidden="true" />
                <span className={BAR_LABEL}>Customize home</span>
              </Button>
            </>
          )}
          {/* The share trigger takes the same compact shape; its name and reason stay available to assistive tech. */}
          <div className="contents [&>button]:h-7 [&>span]:sr-only max-[1400px]:[&>button]:w-7 max-[1400px]:[&>button]:gap-0 max-[1400px]:[&>button]:px-0 max-[1400px]:[&>button]:text-[0px]">
            <ShareDialog
              tenantKey={tenant}
              disabledReason={shareReason}
              rangeSummary={
                range ? `${fmtTimestamp(range.from, timeZone)} → ${fmtTimestamp(range.to, timeZone)}` : undefined
              }
              buildTarget={() =>
                shareReason || !range
                  ? null
                  : {
                      route_kind: 'home',
                      from: range.from,
                      to: range.to,
                      ...(view.state === 'dashboard'
                        ? { dashboard_id: view.asset.summary.id, revision: view.asset.revision }
                        : {}),
                    }
              }
            />
          </div>
          {!shortLinkOverride && (
            <RangeSelect
              range={range}
              onChange={(next) => void navigate({ to: base as never, search: { ...search, ...next } as never })}
            />
          )}
        </div>
      </TopBarActions>

      <div className="@container">
        <div className="grid gap-4 px-3 pb-4 @min-[830px]:px-[22px] @min-[830px]:pb-[22px]">
          {range && <Summary range={range} />}
          {reset.isError && <ProblemNotice problem={shownProblem(reset.error)} />}
          {!range && !linked.ok && (
            <div className="pt-4">
              <ProblemNotice problem={linked.problem} />
            </div>
          )}

          {range && (
            <div className="grid gap-4 @min-[1040px]:grid-cols-[minmax(0,0.9fr)_minmax(0,1.14fr)]">
              <FailedVerifications range={range} timeZone={timeZone} />
              <ObservedServices range={range} />
            </div>
          )}

          <Panel
            label="Charts"
            title="Charts"
            note={
              view.state === 'dashboard'
                ? `Saved layout · ${view.asset.title}`
                : view.state === 'starters'
                  ? 'Starters'
                  : 'Home dashboard'
            }
            actions={
              <>
                {view.state === 'dashboard' && (
                  <Link
                    to={`${base}/dashboards/${encodeURIComponent(view.asset.summary.id)}` as never}
                    className={ACTION_LINK}
                  >
                    Open dashboard
                  </Link>
                )}
                {own && (view.state === 'dashboard' || view.state === 'refused') && (
                  <Button type="button" size="xs" disabled={reset.isPending} onClick={() => reset.mutate()}>
                    <RotateCcw size={13} aria-hidden="true" />
                    Reset to starters
                  </Button>
                )}
                <span className="hidden text-[12px] text-[var(--muted)] @min-[600px]:inline">
                  {timeZone === 'utc' ? 'UTC' : 'Local time'}
                </span>
              </>
            }
          >
            {view.state === 'loading' ? (
              <p role="status" className={LOADING}>
                Loading Home dashboard…
              </p>
            ) : view.state === 'refused' ? (
              <div className="grid justify-items-start gap-2 p-4">
                <ProblemNotice problem={view.problem} />
                <Button type="button" size="xs" onClick={view.retry}>
                  Retry
                </Button>
              </div>
            ) : !range ? null : view.state === 'starters' ? (
              <StarterPanels range={range} timeZone={timeZone} onEdit={own ? editHome : undefined} />
            ) : (
              <SavedPanels asset={view.asset} range={range} timeZone={timeZone} onEdit={own ? editHome : undefined} />
            )}
          </Panel>

          <RegisteredCards timeZone={timeZone} />
        </div>
      </div>

      {picking && <DashboardPicker onClose={() => setPicking(false)} />}
      {edit.state !== 'closed' && (
        <HomeEditor edit={edit} onChange={setEdit} onClose={() => setEdit({ state: 'closed' })} />
      )}
    </>
  );
}

/* ── Top bar and summary ───────────────────────────────────────────────── */

/** One failures read: the summary line and its section observe the same key, so it is requested once. */
function useFailuresOptions(range: UtcRange) {
  const session = useTenantSession();
  return verifySearchQueryOptions(session.tenant, session.principal_id, {
    from: range.from,
    to: range.to,
    filters: { verdicts: ['failed'] },
    sort: 'recorded_at',
    direction: 'desc',
    limit: FAILURE_LIMIT,
    include_labels: true,
  } satisfies VerifySearchRequest);
}

/** One Services read, shared the same way. */
function useServicesOptions(range: UtcRange) {
  const session = useTenantSession();
  return homeServicesQueryOptions(session.tenant, session.principal_id, { from: range.from, to: range.to });
}

/** When the failures shown were read. Observes that read without starting one. */
function CheckedAt({ range, timeZone }: { readonly range: UtcRange; readonly timeZone: TimeZoneMode }) {
  const { dataUpdatedAt } = useQuery({ ...useFailuresOptions(range), enabled: false });
  if (dataUpdatedAt === 0) return null;
  return (
    <span className="hidden text-[12px] font-normal whitespace-nowrap text-[var(--muted)] lg:inline">
      Checked at {fmtClock(dataUpdatedAt, timeZone)}
    </span>
  );
}

function RangeSelect({ range, onChange }: { readonly range: UtcRange | null; readonly onChange: (next: UtcRange) => void }) {
  const durationMs = range ? Date.parse(range.to) - Date.parse(range.from) : null;
  const shown = TIME_PRESETS.find((preset) => preset.durationMs === durationMs)?.id ?? '';
  return (
    <SelectMenu
      ariaLabel="Time range"
      placeholder="Custom"
      align="end"
      value={shown}
      options={TIME_PRESETS.map(({ id, label }) => ({ value: id, label }))}
      onChange={(id) => {
        const preset = TIME_PRESETS.find((each) => each.id === id);
        if (preset) onChange(presetRange(preset.durationMs));
      }}
      triggerClassName="h-7 px-2 text-[13px]"
    />
  );
}

/** One line answering whether anything failed; a read that did not answer never reads as "none". */
function Summary({ range }: { readonly range: UtcRange }) {
  const failures = useQuery(useFailuresOptions(range));
  const services = useQuery(useServicesOptions(range));

  let headline: { readonly icon: ReactNode; readonly text: string };
  if (failures.data) {
    const count = failures.data.items.length;
    headline =
      count === 0
        ? { icon: <CircleCheck size={19} className="text-[var(--ok-text)]" />, text: 'No failed verifications' }
        : {
            icon: <CircleX size={19} className="text-[var(--danger-text)]" />,
            text: `${count === FAILURE_LIMIT ? 'Latest ' : ''}${count} failed verification${count === 1 ? '' : 's'}`,
          };
  } else if (failures.isError) {
    headline = {
      icon: <TriangleAlert size={19} className="text-[var(--warn-text)]" />,
      text: 'Failed verifications unavailable',
    };
  } else {
    headline = { icon: <CircleDashed size={19} className="text-[var(--muted)]" />, text: 'Checking verifications…' };
  }

  const shown = services.data?.services;
  const erroring = shown?.filter((service) => service.errors > 0).length ?? 0;
  const detail = shown
    ? shown.length === 0
      ? 'No Services observed'
      : erroring === 0
        ? `None of ${shown.length} Service${shown.length === 1 ? '' : 's'} shown ${shown.length === 1 ? 'has' : 'have'} errors`
        : `${erroring} of ${shown.length} Service${shown.length === 1 ? '' : 's'} shown ${erroring === 1 ? 'has' : 'have'} errors`
    : services.isError
      ? 'Service summary unavailable'
      : 'Checking Services…';

  return (
    <div className="-mb-4 flex min-h-[62px] flex-wrap items-center gap-x-3.5 gap-y-2 py-3.5">
      <h1 className="m-0 flex items-center gap-2 text-[18px] font-semibold tracking-[-0.03em] text-[var(--text)]">
        <span aria-hidden="true" className="inline-flex shrink-0">
          {headline.icon}
        </span>
        {headline.text}
      </h1>
      <p className="m-0 text-[13px] text-[var(--muted)] @min-[600px]:border-l @min-[600px]:border-[var(--border)] @min-[600px]:pl-3.5">
        {detail}
      </p>
    </div>
  );
}

/* ── Dashboard panels ──────────────────────────────────────────────────── */

type EditHome = (definition: DashboardDefinition) => void;

const STARTER_TITLES: Readonly<Record<string, string>> = {
  operations: 'Service operations',
  outcomes: 'Verification completions',
};
const STARTER_SERIES = { operations: 'All named Services' } as const;

const UNIT_MS: Readonly<Record<string, number>> = {
  second: 1000,
  minute: 60_000,
  hour: 60 * 60_000,
  day: 24 * 60 * 60_000,
};

/** The server's bucket label, such as `5 minutes`, in milliseconds; null when it is not one. */
function bucketMs(bucket: string): number | null {
  const [, count, unit] = /^(\d+) (second|minute|hour|day)s?$/.exec(bucket) ?? [];
  return count && unit ? Number(count) * UNIT_MS[unit] : null;
}

/** A starter as Home shows it: counts per bucket always read as bars. */
function starterPanel(panel: PanelExecution): PanelExecution {
  const { chart } = panel;
  return {
    ...panel,
    title: STARTER_TITLES[panel.id] ?? panel.title,
    chart:
      chart?.visualization.type === 'timeseries'
        ? { ...chart, visualization: { ...chart.visualization, mark: 'bar' } }
        : chart,
  };
}

function StarterPanels({
  range,
  timeZone,
  onEdit,
}: {
  readonly range: UtcRange;
  readonly timeZone: TimeZoneMode;
  readonly onEdit?: EditHome;
}) {
  const session = useTenantSession();
  const query = useQuery(
    dashboardDefinitionExecutionQueryOptions(session.tenant, session.principal_id, {
      preset: 'home_starters',
      selections: { range: { from: range.from, to: range.to } },
    }),
  );
  const starters = query.data?.panels.map(starterPanel) ?? [];

  /** Starters are not saved anywhere, so removing one starts a dashboard from the others. */
  function removeStarter(id: string) {
    onEdit?.({
      ...EMPTY_DASHBOARD,
      panels: starters.flatMap((panel) =>
        panel.id === id || !panel.chart ? [] : [{ id: panel.id, title: panel.title, chart: { inline: panel.chart } }],
      ).map((panel, index) => ({
        ...panel,
        layout: { x: (index % 2) * 6, y: Math.floor(index / 2) * 6, w: 6, h: 6 },
      })),
    });
  }

  return (
    <PanelGrid
      query={{
        data: query.data && { ...query.data, panels: starters },
        error: query.error,
        refetch: query.refetch,
      }}
      panels={starters.map((panel) => ({ id: panel.id, title: panel.title ?? panel.id }))}
      timeZone={timeZone}
      intervalMs={query.data ? bucketMs(query.data.bucket) : null}
      // A starter whose chart was withheld cannot be carried over, so it must not be dropped unseen.
      onRemove={onEdit && starters.every((panel) => panel.chart) ? removeStarter : undefined}
    />
  );
}

function SavedPanels({
  asset,
  range,
  timeZone,
  onEdit,
}: {
  readonly asset: AnalyticsAsset;
  readonly range: UtcRange;
  readonly timeZone: TimeZoneMode;
  readonly onEdit?: EditHome;
}) {
  const session = useTenantSession();
  const definition = asset.definition.kind === 'dashboard' ? asset.definition.spec : null;
  const panels = definition?.panels ?? [];
  const query = useQuery({
    ...dashboardExecQueryOptions(
      session.tenant,
      session.principal_id,
      {
        dashboardId: asset.summary.id,
        panels,
        variables: definition?.variables,
        selections: { range: { from: range.from, to: range.to } },
        variableText: {},
      },
      asset.revision,
    ),
    enabled: panels.length > 0,
  });
  if (!definition) {
    return (
      <div className="p-4">
        <ProblemNotice problem={localFailureDisplay('malformed')} />
      </div>
    );
  }
  if (panels.length === 0) {
    return (
      <p className="m-0 p-5 text-[13px] text-[var(--muted)]">
        {onEdit ? 'Your saved layout is empty.' : 'This saved layout is empty.'}
      </p>
    );
  }
  return (
    <PanelGrid
      query={query}
      panels={panels.map((panel) => ({ id: panel.id, title: panel.title ?? panel.id }))}
      timeZone={timeZone}
      onRemove={onEdit && ((id) => onEdit({ ...definition, panels: panels.filter((panel) => panel.id !== id) }))}
    />
  );
}

function PanelGrid({
  query,
  panels,
  timeZone,
  intervalMs,
  onRemove,
}: {
  readonly query: {
    readonly data: DashboardExecution | undefined;
    readonly error: Error | null;
    readonly refetch: () => unknown;
  };
  readonly panels: readonly { readonly id: string; readonly title: string }[];
  readonly timeZone: TimeZoneMode;
  readonly intervalMs?: number | null;
  /** Open the editor with this panel left out. */
  readonly onRemove?: (id: string) => void;
}) {
  const execution = query.data;
  if (query.error) {
    return (
      <div className="p-4">
        <Refusal error={query.error} onRetry={() => void query.refetch()} />
      </div>
    );
  }
  if (!execution) {
    return (
      <p role="status" className={cn(LOADING, 'min-h-[176px]')}>
        Loading overview panels…
      </p>
    );
  }
  return (
    <div className="grid overflow-hidden @min-[830px]:grid-cols-2">
      {panels.map(({ id, title }) => {
        const result = execution.panels.find((panel) => panel.id === id);
        return (
          // Each cell draws its right and bottom rule; the outermost ones fall outside the clipped grid.
          <div key={id} className="-mr-px -mb-px min-w-0 border-r border-b border-[var(--border)] px-4 pb-3.5 only:col-span-full">
            {result ? (
              <OutcomeCard
                title={title}
                outcome={result.outcome}
                chart={result.chart}
                range={execution.range}
                timeZone={timeZone}
                intervalMs={intervalMs}
                labels={STARTER_SERIES}
                action={
                  onRemove && (
                    <Button
                      type="button"
                      variant="ghost"
                      size="xs"
                      className="h-6 w-6 shrink-0 px-0"
                      aria-label={`Remove ${title}`}
                      title={`Remove ${title}`}
                      onClick={() => onRemove(id)}
                    >
                      <X size={14} aria-hidden="true" />
                    </Button>
                  )
                }
              />
            ) : (
              <div className="pt-4">
                <ProblemNotice title={title} problem={localFailureDisplay('malformed')} />
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}

/* ── Independent sections ──────────────────────────────────────────────── */

/**
 * Failures of one Verifier version against one subject and Service, newest
 * first and ordered by their newest. A row naming no Verifier stands alone.
 */
function groupFailures(rows: readonly VerifyExecutionRow[]): readonly (readonly [VerifyExecutionRow, ...VerifyExecutionRow[]])[] {
  const groups = new Map<string, [VerifyExecutionRow, ...VerifyExecutionRow[]]>();
  for (const row of rows) {
    const verifier = row.verifier_card_uid ?? row.verifier_name;
    const key = verifier
      ? JSON.stringify([verifier, row.verifier_version, row.subject_card_uid ?? [row.subject_kind, row.subject_name], row.service_name])
      : `${row.execution_id}:${row.result_id ?? ''}`;
    const group = groups.get(key);
    if (group) group.push(row);
    else groups.set(key, [row]);
  }
  return [...groups.values()];
}

function ExecutionLink({
  row,
  className,
  children,
}: {
  readonly row: VerifyExecutionRow;
  readonly className: string;
  readonly children: ReactNode;
}) {
  const session = useTenantSession();
  const client = useQueryClient();
  return (
    <Link
      to={`/t/${encodeURIComponent(session.tenant)}/verify/executions/${encodeURIComponent(row.execution_id)}` as never}
      search={(row.result_id ? { result_id: row.result_id } : {}) as never}
      onMouseEnter={() => {
        void client.prefetchQuery(
          executionStateQueryOptions(session.tenant, session.principal_id, row.execution_id, row.result_id ?? null),
        );
      }}
      className={cn('no-underline', FOCUS, 'focus-visible:-outline-offset-2', className)}
    >
      {children}
    </Link>
  );
}

function Age({ row, timeZone }: { readonly row: VerifyExecutionRow; readonly timeZone: TimeZoneMode }) {
  return (
    <time
      dateTime={row.recorded_at}
      title={fmtTimestamp(row.recorded_at, timeZone)}
      className="shrink-0 text-[12px] whitespace-nowrap text-[var(--muted)]"
    >
      {fmtAgo(Date.parse(row.recorded_at))}
    </time>
  );
}

/** One group: its newest failure, and a count that opens every failure in it. */
function FailureRow({
  group,
  timeZone,
}: {
  readonly group: readonly [VerifyExecutionRow, ...VerifyExecutionRow[]];
  readonly timeZone: TimeZoneMode;
}) {
  const [open, setOpen] = useState(false);
  const [newest] = group;
  const name = newest.verifier_name ?? 'Verifier name unavailable';
  const subject = newest.subject_name
    ? `${newest.subject_kind ? `${newest.subject_kind}/` : ''}${newest.subject_name}`
    : null;
  const context =
    [newest.service_name, subject, newest.verifier_name ? null : `Execution ${fmtShortId(newest.execution_id)}`]
      .filter(Boolean)
      .join(' · ') || '—';
  return (
    <li className="border-b border-[var(--border)] last:border-b-0">
      <div className="flex min-h-[60px] items-center gap-2 pr-[15px] hover:bg-[var(--surface-hover)]">
        <ExecutionLink row={newest} className="flex min-w-0 flex-1 items-center gap-2 self-stretch pl-[15px] text-[var(--text)]">
          <CircleX size={16} aria-hidden="true" className="shrink-0 text-[var(--danger-text)]" />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-[13px]" title={newest.verifier_version ? `${name}@${newest.verifier_version}` : name}>
              <b className="font-semibold">{name}</b>
              {newest.verifier_version && <span className="text-[12px] text-[var(--muted)]"> @{newest.verifier_version}</span>}
            </span>
            <span className="mt-0.5 block truncate font-mono text-[11.5px] text-[var(--muted)]" title={context}>
              {context}
            </span>
          </span>
          <Age row={newest} timeZone={timeZone} />
        </ExecutionLink>
        {group.length > 1 && (
          <button
            type="button"
            aria-expanded={open}
            aria-label={`${group.length}× failed, show each`}
            onClick={() => setOpen((shown) => !shown)}
            className={cn(
              'inline-flex shrink-0 cursor-pointer items-center gap-0.5 rounded border-0 bg-[var(--declare-soft)] px-1.5 py-[3px] text-[12px] text-[var(--declare)]',
              FOCUS,
            )}
          >
            {group.length}×
            <ChevronDown size={14} aria-hidden="true" className={cn('transition-transform motion-reduce:transition-none', open && 'rotate-180')} />
          </button>
        )}
      </div>
      {open && (
        <ul className="m-0 list-none border-t border-[var(--border-soft)] p-0 py-1">
          {group.map((row) => (
            <li key={`${row.execution_id}:${row.result_id ?? ''}`}>
              <ExecutionLink
                row={row}
                className="flex h-8 items-center gap-2 pr-[15px] pl-[39px] text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]"
              >
                <span className="min-w-0 flex-1 truncate font-mono text-[11.5px]" title={row.execution_id}>
                  {fmtShortId(row.execution_id)}
                </span>
                <Age row={row} timeZone={timeZone} />
                <ChevronRight size={14} aria-hidden="true" className="shrink-0" />
              </ExecutionLink>
            </li>
          ))}
        </ul>
      )}
    </li>
  );
}

function FailedVerifications({ range, timeZone }: { readonly range: UtcRange; readonly timeZone: TimeZoneMode }) {
  const session = useTenantSession();
  const base = `/t/${encodeURIComponent(session.tenant)}`;
  const query = useQuery(useFailuresOptions(range));

  let body: ReactNode;
  if (query.isError) {
    body = <Unavailable what="failed verifications" effect="Failures in this range are unknown." query={query} />;
  } else if (query.isPending) {
    body = <p className={LOADING}>Loading recent failures…</p>;
  } else if (query.data.items.length === 0) {
    body = (
      <EmptyState
        icon={<CircleCheck size={18} />}
        title="No failed verifications"
        description="Nothing failed in this range."
      />
    );
  } else {
    body = (
      <ul className="m-0 list-none p-0">
        {groupFailures(query.data.items).map((group) => (
          <FailureRow key={`${group[0].execution_id}:${group[0].result_id ?? ''}`} group={group} timeZone={timeZone} />
        ))}
      </ul>
    );
  }

  return (
    <Panel
      label="Failed verifications"
      title="Failed verifications"
      note={`Up to ${FAILURE_LIMIT}`}
      actions={
        <>
          {query.data?.executed_sql && (
            <Link
              to={`${base}/query` as never}
              search={
                {
                  sql: query.data.executed_sql,
                  params: JSON.stringify(query.data.executed_params ?? []),
                } as never
              }
              className={cn(ACTION_LINK, 'mr-2')}
            >
              <ExternalLink size={12} aria-hidden="true" />
              Query
            </Link>
          )}
          <Link to={`${base}/verify` as never} className={ACTION_LINK}>
            Verify
            <ChevronRight size={14} aria-hidden="true" />
          </Link>
        </>
      }
    >
      {body}
    </Panel>
  );
}

/** One Service's operations over the server's buckets, or null when it has no trend. */
function trendPlot(response: HomeServicesResponse, serviceName: string, range: UtcRange): TimePlot | null {
  const trend = response.trends.find((each) => each.service_name === serviceName);
  if (!trend) return null;
  return {
    from: range.from,
    to: range.to,
    intervalMs: response.interval_ms,
    mark: 'line',
    series: [
      {
        id: serviceName,
        label: serviceName,
        quantity: { kind: 'count' },
        points: response.bucket_starts.map((at, index) => ({ at, value: trend.counts[index] ?? null })),
      },
    ],
  };
}

/** Whole milliseconds, keeping two digits of a latency too small for them. */
function fmtLatency(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return '—';
  return `${fmtNumber(ms < 10 ? Number(ms.toPrecision(2)) : Math.round(ms))} ms`;
}

const SERVICE_TH = 'h-[35px] px-2 text-right text-[12px] font-normal whitespace-nowrap last:pr-[15px]';
const SERVICE_TD = 'h-[41px] px-2 text-right text-[12.5px] whitespace-nowrap tabular-nums text-[var(--text)] last:pr-[15px]';
/** Trend and error rate give way first when the section is narrow. */
const WIDE_ONLY = 'hidden @min-[600px]:table-cell';

function ObservedServices({ range }: { readonly range: UtcRange }) {
  const session = useTenantSession();
  const base = `/t/${encodeURIComponent(session.tenant)}`;
  const query = useQuery(useServicesOptions(range));

  let body: ReactNode;
  if (query.isError) {
    body = <Unavailable what="Services" effect="Operations, errors and latency are unavailable." query={query} />;
  } else if (query.isPending) {
    body = <p className={LOADING}>Loading observed services…</p>;
  } else if (query.data.services.length === 0) {
    body = <EmptyState title="No observed Services" description="No trace activity in this range." />;
  } else {
    const response = query.data;
    body = (
      <>
        {response.trends_problem && (
          <div className="grid justify-items-start gap-2 border-b border-[var(--border)] p-3">
            <ProblemNotice title="Service trends unavailable" problem={response.trends_problem} />
            <Button type="button" size="xs" disabled={query.isFetching} onClick={() => void query.refetch()}>
              Retry
            </Button>
          </div>
        )}
        <div className="overflow-x-auto">
          <table className="w-full border-collapse">
            <thead>
              <tr className="border-b border-[var(--border)]">
                <th scope="col" className={cn(SERVICE_TH, 'pl-[15px] text-left')}>
                  Service
                </th>
                <th scope="col" className={SERVICE_TH}>
                  Operations
                </th>
                <th scope="col" className={cn(SERVICE_TH, WIDE_ONLY)}>
                  Trend
                </th>
                <th scope="col" className={SERVICE_TH}>
                  Errors
                </th>
                <th scope="col" className={cn(SERVICE_TH, WIDE_ONLY)}>
                  Error rate
                </th>
                <th scope="col" className={SERVICE_TH}>
                  p95
                </th>
              </tr>
            </thead>
            <tbody>
              {response.services.map((service) => {
                const trend = response.trends_problem ? null : trendPlot(response, service.service_name, range);
                return (
                  <tr
                    key={service.service_name}
                    className="border-b border-[var(--border)] last:border-b-0 hover:bg-[var(--surface-hover)]"
                  >
                    {/* max-w-0 lets the name truncate instead of widening the table. */}
                    <td className={cn(SERVICE_TD, 'w-[30%] max-w-0 truncate pl-[15px] text-left')}>
                      <Link
                        to={`${base}/verify` as never}
                        search={{ service: [service.service_name] } as never}
                        title={service.service_name}
                        className={cn(
                          'rounded-sm font-semibold text-[var(--text)] no-underline hover:text-[var(--declare)] hover:underline',
                          FOCUS,
                          'focus-visible:-outline-offset-2',
                        )}
                      >
                        {service.service_name}
                      </Link>
                    </td>
                    <td className={SERVICE_TD}>{fmtNumber(service.operations)}</td>
                    <td className={cn(SERVICE_TD, WIDE_ONLY)}>
                      {trend ? <Sparkline plot={trend} ariaLabel={`${service.service_name} spans over time`} /> : '—'}
                    </td>
                    <td className={cn(SERVICE_TD, service.errors > 0 && 'text-[var(--danger-text)]')}>
                      {fmtNumber(service.errors)}
                    </td>
                    <td className={cn(SERVICE_TD, WIDE_ONLY)}>{service.error_percent.toFixed(2)}%</td>
                    <td className={SERVICE_TD}>{fmtLatency(service.p95_ms)}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </>
    );
  }

  return (
    <Panel
      label="Observed services"
      title="Observed Services"
      note="Up to 12"
      actions={
        <Link to={`${base}/observe` as never} className={ACTION_LINK}>
          Observe
          <ChevronRight size={14} aria-hidden="true" />
        </Link>
      }
    >
      {body}
    </Panel>
  );
}

function RegisteredCards({ timeZone }: { readonly timeZone: TimeZoneMode }) {
  const session = useTenantSession();
  const registry = `/t/${encodeURIComponent(session.tenant)}/cards`;
  const query = useQuery(cardInventoryQueryOptions(session.tenant, session.principal_id));
  const guides = useGuidesHref();

  let body: ReactNode;
  if (query.isError) {
    body = <Unavailable what="Cards" effect="Registered versions are unavailable." query={query} />;
  } else if (query.isPending) {
    body = <p className={LOADING}>Loading registered Cards…</p>;
  } else if (query.data.counts.length === 0) {
    body = (
      <EmptyState
        title="No registered Cards"
        description="Registered versions you can read appear here."
        action={
          <Link to={guides as never} className={LINK}>
            Getting started
          </Link>
        }
      />
    );
  } else {
    const { counts, recent } = query.data;
    body = (
      <div className={cn('grid', recent.length > 0 && '@min-[830px]:grid-cols-[minmax(0,1.35fr)_minmax(0,1fr)]')}>
        <ul className="m-0 grid list-none grid-cols-2 content-start gap-x-3.5 px-2 py-2.5">
          {counts.map((entry) => (
            <li key={entry.kind} className="min-w-0">
              <Link
                to={registry as never}
                search={{ kind: entry.kind, prerelease: 1 } as never}
                className={cn(
                  'flex h-[27px] items-center justify-between gap-2 rounded px-2 text-[12.5px] text-[var(--text)] no-underline hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]',
                  FOCUS,
                  'focus-visible:-outline-offset-2',
                )}
              >
                <span className="truncate">{entry.kind}</span>
                <b className="font-semibold tabular-nums">{fmtNumber(entry.count)}</b>
              </Link>
            </li>
          ))}
        </ul>
        {recent.length > 0 && (
          <div className="min-w-0 border-t border-[var(--border)] px-4 py-2.5 @min-[830px]:border-t-0 @min-[830px]:border-l">
            <h3 className="m-0 text-[12.5px] leading-[27px] font-semibold text-[var(--text)]">Recently registered</h3>
            <ul className="m-0 list-none p-0">
              {recent.slice(0, RECENT_CARDS).map((card) => (
                <li
                  key={card.card_uid}
                  title={`${card.kind}/${card.name}@${card.version} · ${fmtTimestamp(card.created_at, timeZone)}`}
                  className="flex h-[27px] items-center justify-between gap-3 text-[12.5px]"
                >
                  <CardLink
                    card={{ ...card, uid: card.card_uid }}
                    className="font-normal text-[var(--text)] hover:text-[var(--declare)]"
                  >
                    {card.name}
                  </CardLink>
                  <span className="shrink-0 text-[12px] text-[var(--muted)]">
                    {card.kind} · {card.version}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>
    );
  }

  return (
    <Panel
      label="Cards by kind"
      title="Cards"
      note="All time · Includes prereleases"
      actions={
        <Link to={registry as never} className={ACTION_LINK}>
          Registry
          <ChevronRight size={14} aria-hidden="true" />
        </Link>
      }
    >
      {body}
    </Panel>
  );
}

/* ── Choosing and editing Home ─────────────────────────────────────────── */

/** Make a saved dashboard the viewer's Home. */
function useSelectHome() {
  const session = useTenantSession();
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (dashboardId: string) => {
      await putAnalyticsHome(session.tenant, { dashboard_id: dashboardId });
      await client.invalidateQueries({
        queryKey: queryKeys.homeSelection(session.tenant, session.principal_id),
      });
    },
    retry: false,
  });
}

function DashboardPicker({ onClose }: { readonly onClose: () => void }) {
  const session = useTenantSession();
  const [picked, setPicked] = useState('');
  const dashboards = useQuery(analyticsAssetsQueryOptions(session.tenant, session.principal_id, 'dashboard'));
  const select = useSelectHome();
  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open && !select.isPending) onClose();
      }}
      title="Select Home dashboard"
      footer={
        <>
          <Button type="button" disabled={select.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button
            type="button"
            variant="primary"
            disabled={!picked || select.isPending}
            onClick={() => select.mutate(picked, { onSuccess: onClose })}
          >
            {select.isPending ? 'Saving…' : 'Set as Home'}
          </Button>
        </>
      }
    >
      <div className="grid gap-3">
        {select.isError && <ProblemNotice problem={shownProblem(select.error)} />}
        {dashboards.isError ? (
          <Refusal error={dashboards.error} onRetry={() => void dashboards.refetch()} />
        ) : dashboards.isPending ? (
          <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading dashboards…</p>
        ) : (
          <SelectMenu
            ariaLabel="Saved dashboard"
            placeholder="Choose a dashboard…"
            value={picked}
            options={dashboards.data.assets.map(({ id, title }) => ({ value: id, label: title }))}
            onChange={setPicked}
            triggerClassName="w-full justify-between"
          />
        )}
      </div>
    </Modal>
  );
}

function HomeEditor({
  edit,
  onChange,
  onClose,
}: {
  readonly edit: Exclude<HomeEdit, { state: 'closed' }>;
  readonly onChange: (next: HomeEdit) => void;
  readonly onClose: () => void;
}) {
  const session = useTenantSession();
  const client = useQueryClient();
  const base = edit.state === 'editing' ? edit.base : null;
  const [title, setTitle] = useState(base?.title ?? 'Workspace Home');
  const [description, setDescription] = useState(base?.description ?? '');
  const select = useSelectHome();
  const save = useMutation({
    mutationFn: async (input: Extract<HomeEdit, { state: 'editing' }>): Promise<AnalyticsAsset> => {
      const body = {
        title: title.trim(),
        description: description.trim() || null,
        definition: { kind: 'dashboard', spec: input.definition },
      } as const;
      const saved = input.base
        ? await putUpdateAnalyticsAsset(session.tenant, input.base.summary.id, {
            ...body,
            base_revision: input.base.revision,
          })
        : await postCreateAnalyticsAsset(session.tenant, body);
      publishSavedAsset(client, session.tenant, session.principal_id, saved);
      return saved;
    },
    retry: false,
  });
  const busy = save.isPending || select.isPending;
  const conflict = base !== null && save.error instanceof SpaHttpError && save.error.status === 409;

  function submit(event: FormEvent) {
    event.preventDefault();
    if (busy) return;
    if (edit.state === 'selecting') {
      select.mutate(edit.saved.summary.id, { onSuccess: onClose });
      return;
    }
    if (!title.trim()) return;
    save.mutate(edit, {
      onSuccess: (saved) => {
        // An updated dashboard is already the viewer's Home; a new one still has to be selected.
        if (edit.base) {
          onClose();
          return;
        }
        onChange({ state: 'selecting', saved });
        select.mutate(saved.summary.id, { onSuccess: onClose });
      },
    });
  }

  function reloadLatest() {
    void client.invalidateQueries({ queryKey: queryKeys.homeSelection(session.tenant, session.principal_id) });
    onClose();
  }

  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open && !busy) onClose();
      }}
      title={base ? 'Customize Home dashboard' : 'Create & select Home dashboard'}
      footer={
        <>
          {conflict && (
            <Button type="button" onClick={reloadLatest}>
              Reload latest and discard edits
            </Button>
          )}
          <Button type="button" disabled={busy} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" form="home-editor" variant="primary" disabled={busy}>
            {busy ? 'Saving…' : edit.state === 'selecting' ? 'Retry selection' : base ? 'Save' : 'Save & select'}
          </Button>
        </>
      }
    >
      <form id="home-editor" onSubmit={submit} className="grid gap-3">
        {save.isError && <ProblemNotice problem={shownProblem(save.error)} />}
        {select.isError && <ProblemNotice problem={shownProblem(select.error)} />}
        {edit.state === 'selecting' ? (
          <Notice
            tone="info"
            title={select.isError ? 'Dashboard created, not yet your Home' : 'Selecting your new dashboard'}
            detail="The dashboard is saved. Retrying only selects it and never creates another."
          />
        ) : (
          <>
            <label className="grid gap-1 text-[12.5px] font-medium">
              Name
              <Input required value={title} onChange={(event) => setTitle(event.currentTarget.value)} />
            </label>
            <label className="grid gap-1 text-[12.5px] font-medium">
              Description
              <Input value={description} onChange={(event) => setDescription(event.currentTarget.value)} />
            </label>
            {edit.definition.panels.length > 0 && (
              <PanelEditor
                definition={edit.definition}
                onChange={(definition) => onChange({ ...edit, definition })}
              />
            )}
          </>
        )}
      </form>
    </Modal>
  );
}

/** Rename or remove panels; charts, variables, range and layout are carried unchanged. */
function PanelEditor({
  definition,
  onChange,
}: {
  readonly definition: DashboardDefinition;
  readonly onChange: (next: DashboardDefinition) => void;
}) {
  const { panels } = definition;
  return (
    <fieldset className="m-0 grid gap-2 border-0 p-0">
      <legend className="mb-1 p-0 text-[12.5px] font-medium">Panels</legend>
      {panels.map((panel) => (
        <div key={panel.id} className="flex items-center gap-2">
          <Input
            aria-label={`Title of panel ${panel.id}`}
            value={panel.title ?? ''}
            placeholder={panel.id}
            onChange={(event) => {
              const title = event.currentTarget.value || null;
              onChange({
                ...definition,
                panels: panels.map((each) => (each.id === panel.id ? { ...each, title } : each)),
              });
            }}
          />
          <Button
            type="button"
            size="xs"
            variant="ghost"
            aria-label={`Remove panel ${panel.id}`}
            onClick={() => onChange({ ...definition, panels: panels.filter((each) => each.id !== panel.id) })}
          >
            Remove
          </Button>
        </div>
      ))}
    </fieldset>
  );
}
