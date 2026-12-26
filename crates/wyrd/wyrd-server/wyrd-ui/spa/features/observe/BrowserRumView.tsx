/**
 * Browser RUM: one application's web vitals, sessions and errors over one
 * ingestion window.
 *
 * Each tab is one explorer read, which also carries the open session's timeline
 * or the open error group's occurrences. Switching rankings reads nothing;
 * opening one occurrence reads its stack.
 */
import { useEffect, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery, type UseQueryResult } from '@tanstack/react-query';
import {
  Activity,
  AppWindow,
  ArrowLeft,
  ArrowRight,
  ArrowUpRight,
  ChevronDown,
  CircleX,
  Clock,
  PanelBottom,
  PanelLeft,
  PanelRight,
  Waypoints,
  X,
  Zap,
  type LucideIcon,
} from 'lucide-react';
import { TimelineChart, type Quantity } from '@spa/components/Charts';
import { DockSplitter } from '@spa/components/DockSplitter';
import { PhaseNotice, ReadState } from '@spa/components/FacetRail';
import { InvestigationBar, ResetZoomButton } from '@spa/components/InvestigationBar';
import { useDock, type Dock } from '@spa/components/dock';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import {
  Chip,
  Dropdown,
  EmptyState,
  FOCUS,
  LINK,
  MENU_ROW,
  MENU_ROW_ACTIVE,
  ProblemNotice,
  TableHead,
  TableRow,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type {
  RumErrorDetail,
  RumEvent,
  RumExplorer,
  RumExplorerQuery,
  RumExplorerSection,
  RumExplorerTab,
  RumMappingStatus,
  RumPageSummary,
  RumPerformance,
  RumResourceSummary,
  RumSampling,
  RumStackFrame,
  RumVitalName,
  RumVitalPoint,
} from '@spa/generated/contracts';
import { fmtCode, fmtNumber, fmtShortId } from '@spa/lib/format';
import { RUM_TABS, pageRange, type ObserveSearch } from '@spa/lib/investigation';
import { rumExplorerQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, rowClock, type TimeZoneMode, type UtcRange } from '@spa/lib/time';
import { fmtSpanTime } from '@spa/features/trace/SpanInspector';
import type { PanelProps } from './ObservePage';
import { IconButton, Meter, traceTarget, type PageRead } from './shared';

/* ── Request ───────────────────────────────────────────────────────────── */

type Search = ObserveSearch & UtcRange;

/** The tab a link opens: the one it names, else the one holding what it selects, else Performance. */
export function rumTabOf(search: ObserveSearch): RumExplorerTab {
  if (search.rumTab) return search.rumTab;
  if (search.rumError !== undefined) return 'errors';
  return search.rumSession !== undefined || search.rumCursor !== undefined ? 'sessions' : 'performance';
}

export function rumRequest(search: Search): RumExplorerQuery {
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
    page: search.rumPage ?? null,
    session: search.rumSession ?? null,
    tab: rumTabOf(search),
    to: search.to,
  };
}

const NO_RUM_SELECTION = {
  rumPage: undefined,
  rumSession: undefined,
  rumError: undefined,
  rumErrorType: undefined,
  rumCursor: undefined,
  rumEventCursor: undefined,
  rumOccurrenceCursor: undefined,
} as const satisfies Partial<ObserveSearch>;

/* ── Shared pieces ─────────────────────────────────────────────────────── */

type Go = (patch: Partial<ObserveSearch>) => void;

/** One recorded error opened from its group or from a session. */
interface Occurrence {
  readonly eventId: string;
  readonly type: string;
  readonly message: string;
}

/** What each tab needs to draw its section and move within it. */
interface TabProps extends PanelProps {
  readonly data: RumExplorer;
  /** `data` is the previous answer while the one asked for is read. */
  readonly updating: boolean;
  /** The search `data` answers, which is the previous one while updating. */
  readonly answered: Search;
  readonly go: Go;
  readonly dock: Dock;
  readonly onFlipDock: () => void;
  readonly onOpenError: (occurrence: Occurrence) => void;
}

const HEAD_ROW = 'flex min-h-11 shrink-0 flex-wrap items-center gap-x-4 gap-y-1 border-b border-[var(--border)] px-5 max-[740px]:px-3';
const TITLE = 'm-0 text-[14px] font-semibold text-[var(--text)]';
const NOTE = 'text-[12px] text-[var(--muted)]';

/** Cells of a table that scrolls sideways; on a phone its first column stays put. */
const STICKY = 'max-[740px]:first:sticky max-[740px]:first:left-0 max-[740px]:first:z-[1]';
const TH = cn('px-3 text-right text-[12px] whitespace-nowrap first:pl-5 first:text-left last:pr-5 max-[740px]:first:bg-[var(--surface-2)] max-[740px]:first:pl-3', STICKY);
const TD = cn(
  'px-3 py-0 text-right text-[13px] whitespace-nowrap text-[var(--text)] tabular-nums first:pl-5 first:text-left last:pr-5 max-[740px]:first:bg-[var(--bg)] max-[740px]:first:pl-3',
  STICKY,
  'max-[740px]:[tr[aria-selected=true]>&]:first:bg-[var(--declare-soft)]',
);

function Grid({
  label,
  columns,
  className,
  children,
}: {
  readonly label: string;
  readonly columns: readonly string[];
  readonly className?: string;
  readonly children: ReactNode;
}) {
  return (
    <div className="min-h-0 flex-1 overflow-auto">
      <table aria-label={label} className={cn('w-full border-collapse', className)}>
        <TableHead className="border-b-0 shadow-[inset_0_-1px_0_var(--border)]">
          <tr>
            {columns.map((column) => (
              <th key={column} scope="col" className={TH}>
                {column}
              </th>
            ))}
          </tr>
        </TableHead>
        <tbody>{children}</tbody>
      </table>
    </div>
  );
}

/** A row that opens its record beside the list. */
function OpenRow({
  selected,
  onOpen,
  children,
}: {
  readonly selected: boolean;
  readonly onOpen: () => void;
  readonly children: ReactNode;
}) {
  return (
    <TableRow
      tabIndex={0}
      selected={selected}
      onClick={() => {
        // Selecting text to copy is not opening the row.
        if (!window.getSelection()?.toString()) onOpen();
      }}
      onKeyDown={(event) => {
        if (event.key === 'Enter' && event.target === event.currentTarget) onOpen();
      }}
      className={cn(
        'cursor-pointer border-[var(--border-soft)]',
        selected && 'bg-[var(--declare-soft)] hover:bg-[var(--declare-soft)] [&>:first-child]:shadow-[inset_3px_0_0_var(--declare)]',
        FOCUS,
        'focus-visible:-outline-offset-2',
      )}
    >
      {children}
    </TableRow>
  );
}

/** How many pages come before `current`, given the cursors already followed; unknown when a link opened partway through. */
export function pagesBefore(trail: readonly string[], current: string | undefined): number | undefined {
  if (current === undefined) return 0;
  const at = trail.indexOf(current);
  return at < 0 ? undefined : at + 1;
}

/** Turns the pages of one list. A page reached by link can only go back to the first. */
function Pager({
  shown,
  current,
  next,
  updating,
  onPage,
}: {
  readonly shown: number;
  /** The cursor the rows shown were read with. */
  readonly current: string | undefined;
  readonly next: string | null | undefined;
  /** Another answer is being read, so the rows shown are about to be replaced. */
  readonly updating: boolean;
  readonly onPage: (cursor: string | undefined) => void;
}) {
  const [trail, setTrail] = useState<readonly string[]>([]);
  const before = pagesBefore(trail, current);
  return (
    <span className="flex shrink-0 items-center gap-1 text-[13px]">
      <span className="px-1.5 text-[var(--text)] tabular-nums">{pageRange(shown, before)}</span>
      <IconButton
        label={before === undefined ? 'First page' : 'Previous page'}
        disabled={updating || current === undefined}
        onClick={() => onPage(before === undefined ? undefined : trail[before - 2])}
      >
        <ArrowLeft size={16} aria-hidden="true" />
      </IconButton>
      <IconButton
        label="Next page"
        disabled={updating || !next}
        onClick={() => {
          if (!next) return;
          if (before !== undefined) setTrail([...trail.slice(0, before), next]);
          onPage(next);
        }}
      >
        <ArrowRight size={16} aria-hidden="true" />
      </IconButton>
    </span>
  );
}

/** Why one section is missing: still being read, refused, or nothing when it was not asked for. */
function SectionProblem({
  data,
  updating,
  section,
}: Pick<TabProps, 'data' | 'updating'> & { readonly section: RumExplorerSection }) {
  if (updating) {
    return (
      <p role="status" className="m-0 p-4 text-[12.5px] text-[var(--muted)]">
        Loading…
      </p>
    );
  }
  const problem = data.problems.find((each) => each.section === section)?.problem;
  return (
    problem && (
      <div className="p-4">
        <ProblemNotice problem={problem} title={`${fmtCode(section)} unavailable`} />
      </div>
    )
  );
}

/** A list with its open record docked beside or below it, on the side every Wyrd inspector shares. */
function Docked({
  label,
  title,
  meta,
  open,
  dock,
  onFlipDock,
  onClose,
  list,
  children,
}: {
  readonly label: string;
  readonly title: ReactNode;
  readonly meta?: ReactNode;
  readonly open: boolean;
  readonly dock: Dock;
  readonly onFlipDock: () => void;
  readonly onClose: () => void;
  readonly list: ReactNode;
  readonly children: ReactNode;
}) {
  /** Percent of the work area each dock side takes. */
  const [shares, setShares] = useState<Readonly<Record<Dock, number>>>({ right: 38, bottom: 46 });
  const work = useRef<HTMLDivElement>(null);
  const below = dock === 'bottom';
  const DockIcon = below ? PanelRight : PanelBottom;

  /** The record's row takes focus back when the reader closed it from the keyboard. */
  function close(byKeyboard: boolean) {
    if (byKeyboard) work.current?.querySelector<HTMLElement>('tr[aria-selected="true"]')?.focus({ preventScroll: true });
    onClose();
  }

  // Escape closes the record from the results, or from the page when nothing holds focus; menus keep their own.
  const closeRef = useRef(close);
  closeRef.current = close;
  useEffect(() => {
    if (!open) return;
    function onKeyDown(event: KeyboardEvent) {
      if (event.key !== 'Escape' || event.defaultPrevented) return;
      if (event.target === document.body || work.current?.contains(event.target as Node)) closeRef.current(true);
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [open]);

  return (
    <div
      ref={work}
      className={cn('flex min-h-[420px] flex-1 max-[900px]:flex-col', below && 'flex-col', open && 'max-[900px]:flex-none')}
    >
      <div className={cn('flex min-h-0 min-w-0 flex-1 flex-col', open && 'max-[900px]:h-[280px] max-[900px]:flex-none')}>{list}</div>
      {open && (
        <>
          <DockSplitter
            dock={dock}
            label={`Resize ${label.toLowerCase()}`}
            work={work}
            share={shares[dock]}
            min={28}
            max={68}
            onResize={(share) => setShares((now) => ({ ...now, [dock]: share }))}
            className="max-[900px]:hidden"
          />
          <aside
            aria-label={label}
            style={{ '--dock': `${shares[dock]}%` } as CSSProperties}
            className={cn(
              'min-w-0 shrink-0 grow-0 basis-[var(--dock)] overflow-x-hidden overflow-y-auto bg-[var(--bg)] max-[900px]:basis-auto max-[900px]:border-t max-[900px]:border-[var(--border)]',
              below ? 'min-h-[200px]' : 'min-[900px]:min-w-[350px]',
            )}
          >
            <div className="sticky top-0 z-[2] bg-[var(--bg)]">
              <div className="flex h-11 items-center gap-2 border-b border-[var(--border)] px-[18px]">
                <h2 className={cn(TITLE, 'min-w-0 flex-1 truncate')}>{title}</h2>
                <IconButton label={below ? 'Dock right' : 'Dock below'} onClick={onFlipDock}>
                  <DockIcon size={16} aria-hidden="true" />
                </IconButton>
                <IconButton label="Close inspector" onClick={(event) => close(event.detail === 0)}>
                  <X size={16} aria-hidden="true" />
                </IconButton>
              </div>
              {meta && (
                <div className="flex flex-wrap items-center gap-x-4 gap-y-1 border-b border-[var(--border)] bg-[var(--surface-2)] px-[18px] py-2 text-[12px] text-[var(--muted)]">
                  {meta}
                </div>
              )}
            </div>
            {children}
          </aside>
        </>
      )}
    </div>
  );
}

const sampledShare = (rate: number) => `${fmtNumber(rate * 100)}%`;

function samplingLabel({ min_sample_rate: min, max_sample_rate: max }: RumSampling): string | null {
  if (typeof min !== 'number' || typeof max !== 'number') return null;
  return `${min === max ? '' : `${fmtNumber(min * 100)}–`}${sampledShare(max)} of sessions sampled`;
}

/* ── View ──────────────────────────────────────────────────────────────── */

const TAB_LABELS: Readonly<Record<RumExplorerTab, string>> = { performance: 'Performance', sessions: 'Sessions', errors: 'Errors' };

export function BrowserRumView({
  query,
  refresh,
  onTimeZoneChange,
  ...panel
}: PanelProps & {
  readonly query: PageRead<RumExplorer> & Pick<UseQueryResult, 'isPlaceholderData'>;
  /** The page's Refresh control. */
  readonly refresh: ReactNode;
  readonly onTimeZoneChange: (next: TimeZoneMode) => void;
}) {
  const { tenant, timeZone, investigation } = panel;
  const { view, apply } = investigation;
  const { data, isPlaceholderData: updating } = query;
  const tab = rumTabOf(view);
  const [dock, flipDock] = useDock();
  const [occurrence, setOccurrence] = useState<Occurrence>();

  // Neither the window nor the open error group is named in an answer, so remember the search it was for.
  const [answered, setAnswered] = useState<Search>(view);
  if (data && !updating && JSON.stringify(answered) !== JSON.stringify(view)) setAnswered(view);

  // Every move names its tab, so clearing a selection never falls back to the default one.
  const go: Go = (patch) => apply({ rumTab: tab, ...patch });
  function openError(next: Occurrence) {
    setOccurrence(next);
    if (tab !== 'errors') go({ ...NO_RUM_SELECTION, rumTab: 'errors', rumError: next.message, rumErrorType: next.type });
  }

  const sampling = data?.performance?.sampling && samplingLabel(data.performance.sampling);
  // While the next answer is read the lists stay, but no record shows under another one's heading.
  const sameGroup = answered.rumError === view.rumError && answered.rumErrorType === view.rumErrorType;
  const shown =
    data && updating
      ? {
          ...data,
          timeline: data.timeline?.session_id === view.rumSession ? data.timeline : null,
          occurrences: sameGroup ? data.occurrences : null,
        }
      : data;
  const tabProps = shown && {
    ...panel,
    data: shown,
    updating,
    answered: updating ? answered : view,
    go,
    dock,
    onFlipDock: flipDock,
    onOpenError: openError,
  };
  return (
    <div className="flex h-full flex-col">
      <h1 className="sr-only">Browser RUM</h1>
      {/* Raised so its menus open over the results below. */}
      <div className="relative z-10 shrink-0 border-b border-[var(--border)] bg-[var(--bg)] px-5 py-2.5 max-[900px]:px-3">
        <div className="flex flex-wrap items-center gap-2">
          <ApplicationMenu data={data} selected={view.rumApp} onSelect={(rumApp) => go({ ...NO_RUM_SELECTION, rumApp })} />
          <InvestigationBar
            variant="toolbar"
            tenantKey={tenant}
            range={view}
            onRangeChange={({ from, to }) => go({ ...NO_RUM_SELECTION, from, to })}
            timeZone={timeZone}
            onTimeZoneChange={onTimeZoneChange}
          />
          <span title="Ingestion time" className={cn(NOTE, 'pl-1 tabular-nums max-[1050px]:hidden')}>
            {fmtTimestamp(view.from, timeZone)} – {fmtTimestamp(view.to, timeZone)}
          </span>
          {/* Only Performance is brushed, and it holds no selection an older window would invalidate. */}
          {tab === 'performance' && <ResetZoomButton investigation={investigation} />}
          <span className="ml-auto">{refresh}</span>
        </div>
        <div className="mt-2 empty:hidden">
          <PhaseNotice phase={investigation.phase} />
        </div>
      </div>

      <div className={HEAD_ROW}>
        <Tabs
          aria-label="Browser RUM sections"
          value={tab}
          onChange={(rumTab) => go({ ...NO_RUM_SELECTION, rumTab })}
          tabs={RUM_TABS.map((id) => ({ id, label: TAB_LABELS[id] }))}
          className="mr-auto border-b-0 [&>button]:h-11"
        />
        {updating && (
          <span role="status" className={NOTE}>
            Updating…
          </span>
        )}
        {sampling && <span className="rounded-[5px] bg-[var(--surface-2)] px-2 py-0.5 text-[12px] text-[var(--muted)]">{sampling}</span>}
      </div>

      <ReadState query={query} loading="Loading Browser RUM…">
        {(loaded) => {
          if (!loaded.application) {
            return loaded.problems.length > 0 ? (
              <div className="grid gap-3 p-4">
                {loaded.problems.map(({ section, problem }) => (
                  <ProblemNotice key={section} problem={problem} />
                ))}
              </div>
            ) : (
              <EmptyState
                icon={<AppWindow size={20} />}
                title="No Browser RUM applications"
                description="Register a RUM application to inspect real-user sessions, errors, and Core Web Vitals."
              />
            );
          }
          if (!tabProps) return null;
          if (tab === 'performance') return <PerformanceTab {...tabProps} />;
          if (tab === 'sessions') return <SessionsTab {...tabProps} />;
          return <ErrorsTab {...tabProps} occurrence={occurrence} onSelect={setOccurrence} />;
        }}
      </ReadState>
    </div>
  );
}

function ApplicationMenu({
  data,
  selected,
  onSelect,
}: {
  readonly data: RumExplorer | undefined;
  readonly selected: string | undefined;
  readonly onSelect: (name: string) => void;
}) {
  // The server reads the first application when a link names none.
  const current = selected ?? data?.application?.name;
  const names = [...new Set([...(current ? [current] : []), ...(data?.applications?.applications ?? []).map(({ name }) => name)])].sort();
  return (
    <Dropdown
      panelLabel="Application"
      triggerLabel={`Application ${current ?? 'none'}`}
      triggerClassName="px-2.5 text-[13px]"
      className="max-h-[360px] w-[260px] overflow-y-auto"
      trigger={
        <>
          <AppWindow size={15} aria-hidden="true" />
          <span className="max-w-[180px] truncate">{current ?? 'Application'}</span>
          <ChevronDown size={13} aria-hidden="true" className="text-[var(--muted)]" />
        </>
      }
    >
      {(close) => (
        <>
          {names.length === 0 && <p className="m-0 p-2 text-[12px] text-[var(--muted)]">No applications</p>}
          {names.map((name) => (
            <button
              key={name}
              type="button"
              aria-current={name === current ? 'true' : undefined}
              onClick={() => {
                close();
                if (name !== current) onSelect(name);
              }}
              className={cn(MENU_ROW, name === current && MENU_ROW_ACTIVE)}
            >
              <span className="truncate">{name}</span>
            </button>
          ))}
          {data?.applications?.next_after && (
            <p className="m-0 border-t border-[var(--border)] p-2 text-[12px] text-[var(--muted)]">More applications exist than are listed.</p>
          )}
        </>
      )}
    </Dropdown>
  );
}

/* ── Performance ───────────────────────────────────────────────────────── */

interface VitalStyle {
  readonly name: RumVitalName;
  readonly meaning: string;
  readonly trend: 'lcp_trend' | 'inp_trend' | 'cls_trend';
  readonly color: string;
  readonly quantity: Quantity;
  readonly text: (value: number) => string;
}

const unitless = (value: number) => value.toFixed(3);

const VITALS: readonly VitalStyle[] = [
  {
    name: 'LCP',
    meaning: 'Largest Contentful Paint',
    trend: 'lcp_trend',
    color: 'var(--level-info)',
    quantity: { kind: 'milliseconds' },
    text: fmtSpanTime,
  },
  {
    name: 'INP',
    meaning: 'Interaction to Next Paint',
    trend: 'inp_trend',
    color: 'var(--service-2)',
    quantity: { kind: 'milliseconds' },
    text: fmtSpanTime,
  },
  {
    name: 'CLS',
    meaning: 'Cumulative Layout Shift',
    trend: 'cls_trend',
    color: 'var(--service-1)',
    quantity: { kind: 'metric', unit: null },
    text: unitless,
  },
];

/** Widths in seconds of `BUCKETS` in `wyrd-spec/src/analytics.rs`, finest first. */
const BUCKET_SECONDS = [60, 300, 900, 3_600, 21_600, 86_400] as const;

/**
 * The bucket width the server's `ResolvedRange::bucket` picks for a window: the
 * finest that divides it into at most 200 whole buckets. The answer does not name it.
 */
export function trendIntervalMs({ from, to }: UtcRange): number {
  const span = Math.trunc((Date.parse(to) - Date.parse(from)) / 1000);
  return (BUCKET_SECONDS.find((width) => Math.trunc(span / width) <= 200) ?? 86_400) * 1000;
}

/**
 * Trend points with a null wherever a bucket was not measured, so no line
 * bridges it. The server leaves those buckets out; every bucket starts a whole
 * number of widths after `from`.
 */
export function trendPoints(points: readonly RumVitalPoint[], range: UtcRange) {
  const start = Date.parse(range.from);
  const step = trendIntervalMs(range);
  const values = new Map(points.map(({ at, p75 }) => [Date.parse(at) - start, p75 ?? null]));
  const last = Math.max(...values.keys());
  for (let at = 0; at < last; at += step) if (!values.has(at)) values.set(at, null);
  return [...values].sort(([a], [b]) => a - b).map(([at, value]) => ({ at: new Date(start + at).toISOString(), value }));
}

type Ranking = 'pages' | 'resources';

function PerformanceTab({ data, updating, answered, timeZone, investigation: { brush }, go }: TabProps) {
  const [ranking, setRanking] = useState<Ranking>('pages');
  const { performance } = data;
  if (!performance) return <SectionProblem data={data} updating={updating} section="performance" />;
  return (
    <>
      <section
        aria-label="Core Web Vitals"
        className="grid shrink-0 gap-3.5 border-b border-[var(--border)] px-5 pt-4 pb-2.5 max-[740px]:px-3"
      >
        <PerformanceProblem performance={performance} section="vitals" />
        {VITALS.map((vital, index) => {
          const { name, meaning, trend, color, quantity, text } = vital;
          const summary = performance.vitals?.find((each) => each.name === name);
          const points = performance[trend];
          return (
            <div
              key={name}
              className="grid grid-cols-[205px_minmax(0,1fr)] items-start gap-[18px] max-[740px]:grid-cols-[136px_minmax(0,1fr)] max-[740px]:gap-3"
            >
              <div className="grid gap-px leading-[1.34]">
                <span title={meaning} className="text-[13px] font-semibold text-[var(--text)]">
                  {name} <span className="text-[12px] font-normal text-[var(--muted)]">p75</span>
                </span>
                <strong className="text-[20px] font-bold tracking-[-0.025em] text-[var(--text)] tabular-nums max-[740px]:text-[17px]">
                  {typeof summary?.p75 === 'number' ? text(summary.p75) : '—'}
                </strong>
                {summary && <span className={NOTE}>{fmtNumber(summary.measured_views)} measured views</span>}
              </div>
              <div className="min-w-0">
                {points ? (
                  <TimelineChart
                    ariaLabel={`${name} p75`}
                    syncKey="observe-rum-vitals"
                    timeZone={timeZone}
                    onBrush={brush}
                    height={60}
                    colors={[color]}
                    timeAxis={index === VITALS.length - 1}
                    legend={false}
                    plot={{
                      from: answered.from,
                      to: answered.to,
                      intervalMs: trendIntervalMs(answered),
                      mark: 'line',
                      area: true,
                      series: [{ id: name, label: `${name} p75`, quantity, points: trendPoints(points, answered) }],
                    }}
                  />
                ) : (
                  <PerformanceProblem performance={performance} section={trend} />
                )}
              </div>
            </div>
          );
        })}
      </section>

      <div className={HEAD_ROW}>
        <Tabs
          aria-label="Rankings"
          value={ranking}
          onChange={setRanking}
          tabs={[
            { id: 'pages', label: 'Slowest pages' },
            { id: 'resources', label: 'Slowest requests' },
          ]}
          className="mr-auto gap-4 border-b-0 [&>button]:h-11 [&>button]:text-[13px]"
        />
        <span className={cn(NOTE, 'max-[740px]:hidden')}>
          {ranking === 'pages' ? 'Top 10 by LCP · counts show measured views' : 'Top 10 by p75 duration'}
        </span>
      </div>
      {/* The page scrolls past the trends, so the ranking keeps a usable height of its own. */}
      <div className="flex min-h-[255px] flex-1 flex-col">
        {!performance[ranking] ? (
          <div className="p-4">
            <PerformanceProblem performance={performance} section={ranking} />
          </div>
        ) : ranking === 'pages' ? (
          <PagesTable
            pages={performance.pages ?? []}
            onOpen={(rumPage) => go({ ...NO_RUM_SELECTION, rumTab: 'sessions', rumPage })}
          />
        ) : (
          <RequestsTable resources={performance.resources ?? []} />
        )}
      </div>
    </>
  );
}

function PerformanceProblem({
  performance,
  section,
}: {
  readonly performance: RumPerformance;
  readonly section: RumPerformance['problems'][number]['section'];
}) {
  const problem = performance.problems.find((each) => each.section === section)?.problem;
  return problem && <ProblemNotice problem={problem} title={`${section.replaceAll('_', ' ')} unavailable`} />;
}

/** A value drawn against the largest listed; on a phone only the number remains. */
function Ranked({ value, longest, children }: { readonly value: number; readonly longest: number; readonly children: ReactNode }) {
  return (
    <span className="flex items-center justify-end gap-2">
      <Meter share={longest > 0 ? value / longest : 0} color="var(--level-info)" className="w-[clamp(48px,8vw,125px)] max-[740px]:hidden" />
      {children}
    </span>
  );
}

/** A page's p75 with the views that measured it. */
function Reading({ value, views, text }: { readonly value: number | null | undefined; readonly views: number; readonly text: VitalStyle['text'] }) {
  if (typeof value !== 'number') return '—';
  return (
    <span className="whitespace-nowrap">
      {text(value)} <span className={NOTE}>· {fmtNumber(views)}</span>
    </span>
  );
}

const largest = (values: readonly (number | null | undefined)[]) => Math.max(0, ...values.map((value) => value ?? 0));

function PagesTable({ pages, onOpen }: { readonly pages: readonly RumPageSummary[]; readonly onOpen: (page: string) => void }) {
  if (pages.length === 0) return <EmptyState title="No page views in this window" />;
  const longest = largest(pages.map((page) => page.lcp_p75_ms));
  return (
    <Grid label="Slowest pages" columns={['Page', 'Views', 'LCP p75 ↓', 'INP p75', 'CLS p75']} className="min-w-[640px]">
      {pages.map((page) => (
        <TableRow key={page.page} className="border-[var(--border-soft)]">
          <td className={TD}>
            <button
              type="button"
              title={`Show sessions for ${page.page}`}
              onClick={() => onOpen(page.page)}
              className={cn(LINK, 'inline-flex max-w-[420px] items-center gap-1.5 max-[740px]:max-w-[150px]')}
            >
              <code className="truncate text-[12px]">{page.page}</code>
              <ArrowUpRight size={13} aria-hidden="true" className="shrink-0" />
            </button>
          </td>
          <td className={TD}>{fmtNumber(page.views)}</td>
          <td className={cn(TD, 'font-semibold')}>
            <Ranked value={page.lcp_p75_ms ?? 0} longest={longest}>
              <Reading value={page.lcp_p75_ms} views={page.lcp_views} text={fmtSpanTime} />
            </Ranked>
          </td>
          <td className={TD}>
            <Reading value={page.inp_p75_ms} views={page.inp_views} text={fmtSpanTime} />
          </td>
          <td className={TD}>
            <Reading value={page.cls_p75} views={page.cls_views} text={unitless} />
          </td>
        </TableRow>
      ))}
    </Grid>
  );
}

function RequestsTable({ resources }: { readonly resources: readonly RumResourceSummary[] }) {
  if (resources.length === 0) return <EmptyState title="No requests in this window" />;
  const longest = largest(resources.map((resource) => resource.p75_ms));
  return (
    <Grid label="Slowest requests" columns={['Request', 'Count', 'Duration p75 ↓', 'Errors']} className="min-w-[560px]">
      {resources.map(({ method, url, requests, failures, failure_percent, p75_ms }) => (
        <TableRow key={`${method} ${url}`} className="border-[var(--border-soft)]">
          <td className={TD}>
            <code title={`${method} ${url}`} className="block max-w-[520px] truncate text-[12px] max-[740px]:max-w-[170px]">
              {method} {url}
            </code>
          </td>
          <td className={TD}>{fmtNumber(requests)}</td>
          <td className={cn(TD, 'font-semibold')}>
            <Ranked value={p75_ms ?? 0} longest={longest}>
              {typeof p75_ms === 'number' ? fmtSpanTime(p75_ms) : '—'}
            </Ranked>
          </td>
          <td className={cn(TD, failures > 0 && 'text-[var(--danger-text)]')}>
            {fmtNumber(failures)}
            {failures > 0 && ` · ${failure_percent.toFixed(2)}%`}
          </td>
        </TableRow>
      ))}
    </Grid>
  );
}

/* ── Sessions ──────────────────────────────────────────────────────────── */

const EVENT_ICONS: Readonly<Record<RumEvent['kind'], LucideIcon>> = {
  view: PanelLeft,
  resource: Waypoints,
  error: CircleX,
  action: Zap,
  long_task: Clock,
  vital: Activity,
};

/** What an event was and what it recorded. */
function eventText(event: RumEvent): readonly [title: string, detail: string] {
  switch (event.kind) {
    case 'view':
      return ['View', event.view.name];
    case 'resource':
      return [event.resource.method, `${event.resource.url} · ${event.resource.status_code ?? event.resource.outcome}`];
    case 'error':
      return [event.error.type, event.error.message];
    case 'action':
      return ['Action', event.action.name];
    case 'long_task':
      return ['Long task', fmtSpanTime(event.long_task.duration_ms)];
    case 'vital':
      return [event.vital.name, event.vital.unit === 'ms' ? fmtSpanTime(event.vital.value) : unitless(event.vital.value)];
  }
}

function SessionsTab({ data, updating, answered, base, timeZone, investigation: { view }, go, dock, onFlipDock, onOpenError }: TabProps) {
  const { sessions, timeline } = data;
  const open = view.rumSession !== undefined;
  const clock = rowClock(answered, timeZone);
  const at = (iso: string) => <code className="text-[12px] text-[var(--muted)]">{clock.format(new Date(iso))}</code>;
  const listed = sessions?.sessions.find((each) => each.session_id === view.rumSession);
  const context = listed ?? timeline?.events[0];
  // Beside the list there is room only for what tells sessions apart.
  const compact = open && dock === 'right';

  const list = !sessions ? (
    <SectionProblem data={data} updating={updating} section="sessions" />
  ) : (
    <>
      <div className={HEAD_ROW}>
        <h2 className={TITLE}>Sessions</h2>
        {view.rumPage && (
          <Chip onRemove={() => go(NO_RUM_SELECTION)} removeLabel={`Remove page filter ${view.rumPage}`}>
            Viewed <b className="font-semibold">{view.rumPage}</b>
          </Chip>
        )}
        <span className="ml-auto" />
        <Pager
          shown={sessions.sessions.length}
          current={answered.rumCursor}
          next={sessions.next_cursor}
          updating={updating}
          onPage={(rumCursor) => go({ rumCursor, rumSession: undefined, rumEventCursor: undefined })}
        />
      </div>
      {sessions.sessions.length === 0 ? (
        <EmptyState title="No sessions in this window" description="No browser events were received for this application in the window." />
      ) : (
        <Grid
          label="Sessions"
          columns={['Session', 'Last seen', 'Observed', 'Views', 'Events', 'Errors', ...(compact ? [] : ['Release', 'Environment', 'Sampled at'])]}
          className={compact ? 'min-w-[520px]' : 'min-w-[820px]'}
        >
          {sessions.sessions.map((session) => (
            <OpenRow
              key={session.session_id}
              selected={session.session_id === view.rumSession}
              onOpen={() => go({ rumSession: session.session_id, rumEventCursor: undefined })}
            >
              <td className={TD}>
                <code title={session.session_id} className="text-[12px] font-medium text-[var(--declare)]">
                  {fmtShortId(session.session_id)}
                </code>
              </td>
              <td className={TD}>{at(session.last_seen)}</td>
              <td title="Time between this session's first and last events in the window" className={TD}>
                {fmtSpanTime(Date.parse(session.last_seen) - Date.parse(session.first_seen))}
              </td>
              <td className={TD}>{fmtNumber(session.views)}</td>
              <td className={TD}>{fmtNumber(session.events)}</td>
              <td className={TD}>
                {session.errors > 0 ? (
                  <span className="inline-flex items-center gap-1 text-[var(--danger-text)]">
                    <CircleX size={13} aria-hidden="true" />
                    {fmtNumber(session.errors)}
                  </span>
                ) : (
                  '0'
                )}
              </td>
              {!compact && (
                <>
                  <td className={TD}>{session.release}</td>
                  <td className={TD}>{session.environment}</td>
                  <td className={TD}>{sampledShare(session.sample_rate)}</td>
                </>
              )}
            </OpenRow>
          ))}
        </Grid>
      )}
    </>
  );

  return (
    <Docked
      label="Session timeline"
      title="Session timeline"
      open={open}
      dock={dock}
      onFlipDock={onFlipDock}
      onClose={() => go({ rumSession: undefined, rumEventCursor: undefined })}
      list={list}
      meta={
        <>
          <code title={view.rumSession}>{fmtShortId(view.rumSession ?? '')}</code>
          {context && (
            <>
              <span>{context.release}</span>
              <span>{context.environment}</span>
              <span>{sampledShare(context.sample_rate)} sampled</span>
            </>
          )}
          {timeline && (
            <span className="ml-auto">
              <Pager
                key={timeline.session_id}
                shown={timeline.events.length}
                current={answered.rumEventCursor}
                next={timeline.next_cursor}
                updating={updating}
                onPage={(rumEventCursor) => go({ rumEventCursor })}
              />
            </span>
          )}
        </>
      }
    >
      {!timeline && <SectionProblem data={data} updating={updating} section="timeline" />}
      {timeline?.events.length === 0 && <EmptyState title="No events for this session in this window" />}
      <ol aria-label="Events" className="m-0 list-none px-[18px] pb-4">
        {timeline?.events.map(({ event }) => {
          const Icon = EVENT_ICONS[event.kind];
          const [title, detail] = eventText(event);
          const failed = event.kind === 'error';
          return (
            <li
              key={event.event_id}
              className="flex min-h-11 items-center gap-2.5 border-b border-[var(--border-soft)] py-1.5 text-[13px] text-[var(--text)]"
            >
              {at(event.client_time)}
              <Icon size={15} aria-hidden="true" className={cn('shrink-0 text-[var(--level-info)]', failed && 'text-[var(--danger-text)]')} />
              <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
                <b className={cn('mr-1 font-medium', failed && 'text-[var(--danger-text)]')}>{title}</b> {detail}
              </span>
              {event.kind === 'resource' && event.resource.trace_id && (
                <Link {...traceTarget(base, event.resource.trace_id, event.resource.span_id)} className={cn(LINK, OPEN)}>
                  Open trace
                  <ArrowUpRight size={13} aria-hidden="true" />
                </Link>
              )}
              {event.kind === 'error' && (
                <button
                  type="button"
                  onClick={() => onOpenError({ eventId: event.event_id, type: event.error.type, message: event.error.message })}
                  className={cn(LINK, OPEN)}
                >
                  Inspect error
                  <ArrowUpRight size={13} aria-hidden="true" />
                </button>
              )}
            </li>
          );
        })}
      </ol>
    </Docked>
  );
}

const OPEN = 'inline-flex shrink-0 items-center gap-1 text-[12px]';

/* ── Errors ────────────────────────────────────────────────────────────── */

function ErrorsTab({
  data,
  updating,
  answered,
  tenant,
  viewer,
  timeZone,
  investigation: { view },
  go,
  dock,
  onFlipDock,
  occurrence,
  onSelect,
}: TabProps & { readonly occurrence: Occurrence | undefined; readonly onSelect: (next: Occurrence | undefined) => void }) {
  const { errors, occurrences } = data;
  const { rumError: message, rumErrorType: type } = view;
  const open = message !== undefined && type !== undefined;
  const clock = rowClock(answered, timeZone);
  const at = (iso: string) => <code className="text-[12px] text-[var(--muted)]">{clock.format(new Date(iso))}</code>;
  // An occurrence belongs to one group; Back to another group leaves it behind.
  const shown = occurrence && occurrence.type === type && occurrence.message === message ? occurrence : undefined;

  const list = !errors ? (
    <SectionProblem data={data} updating={updating} section="errors" />
  ) : (
    <>
      <div className={HEAD_ROW}>
        <h2 className={cn(TITLE, 'mr-auto')}>Error groups</h2>
        <span className={cn(NOTE, 'max-[740px]:hidden')}>Grouped by exact type and message</span>
        <Pager
          shown={errors.groups.length}
          current={answered.rumCursor}
          next={errors.next_cursor}
          updating={updating}
          onPage={(rumCursor) => go({ ...NO_RUM_SELECTION, rumCursor })}
        />
      </div>
      {errors.groups.length === 0 ? (
        <EmptyState title="No errors in this window" description="No browser errors were received for this application in the window." />
      ) : (
        <Grid label="Error groups" columns={['Error', 'Occurrences ↓', 'Sessions (est.)', 'Last received']} className="min-w-[600px]">
          {errors.groups.map((group) => (
            <OpenRow
              key={JSON.stringify([group.type, group.message])}
              selected={group.message === message && group.type === type}
              onOpen={() => {
                onSelect(undefined);
                go({ rumError: group.message, rumErrorType: group.type, rumOccurrenceCursor: undefined });
              }}
            >
              <td className={cn(TD, 'w-full max-w-0 min-w-[240px] max-[740px]:min-w-[180px]')}>
                <span title={`${group.type}: ${group.message}`} className="flex min-w-0 items-center gap-2">
                  <CircleX size={15} aria-hidden="true" className="shrink-0 text-[var(--danger-text)]" />
                  <span className="truncate">
                    <b className="font-medium text-[var(--declare)]">{group.type}</b> {group.message}
                  </span>
                </span>
              </td>
              <td className={TD}>{fmtNumber(group.occurrences)}</td>
              <td className={TD}>~{fmtNumber(group.sessions_estimate)}</td>
              <td className={TD}>{at(group.last_seen)}</td>
            </OpenRow>
          ))}
        </Grid>
      )}
    </>
  );

  return (
    <Docked
      label="Error occurrences"
      title={<span className="text-[var(--danger-text)]">{type || 'Error'}</span>}
      open={open}
      dock={dock}
      onFlipDock={onFlipDock}
      onClose={() => go({ rumError: undefined, rumErrorType: undefined, rumOccurrenceCursor: undefined })}
      list={list}
      meta={<code className="[overflow-wrap:anywhere]">{message || '(no message)'}</code>}
    >
      {!occurrences && <SectionProblem data={data} updating={updating} section="occurrences" />}
      {occurrences && (
        <>
          <div className="flex min-h-11 items-center gap-2 px-[18px]">
            <h3 className={cn(TITLE, 'mr-auto text-[13px]')}>Occurrences</h3>
            <Pager
              key={JSON.stringify([type, message])}
              shown={occurrences.occurrences.length}
              current={answered.rumOccurrenceCursor}
              next={occurrences.next_cursor}
              updating={updating}
              onPage={(rumOccurrenceCursor) => go({ rumOccurrenceCursor })}
            />
          </div>
          {occurrences.occurrences.length === 0 ? (
            <EmptyState title="No occurrences in this window" className="py-6" />
          ) : (
            <div className="flex max-h-[230px] flex-col border-y border-[var(--border)]">
              <Grid label="Occurrences" columns={['Received', 'Session', 'Release', 'Environment']}>
                {occurrences.occurrences.map((each) => (
                  <OpenRow
                    key={each.event_id}
                    selected={each.event_id === shown?.eventId}
                    onOpen={() => onSelect({ eventId: each.event_id, type: type ?? '', message: message ?? '' })}
                  >
                    <td className={TD}>{at(each.ingested_at)}</td>
                    <td className={TD}>
                      <button
                        type="button"
                        title={`Open session ${each.session_id}`}
                        onClick={(event) => {
                          event.stopPropagation();
                          go({ ...NO_RUM_SELECTION, rumTab: 'sessions', rumSession: each.session_id });
                        }}
                        className={cn(LINK, 'font-mono text-[12px]')}
                      >
                        {fmtShortId(each.session_id)}
                      </button>
                    </td>
                    <td className={TD}>{each.release}</td>
                    <td className={TD}>{each.environment}</td>
                  </OpenRow>
                ))}
              </Grid>
            </div>
          )}
        </>
      )}
      {shown ? (
        <OccurrenceDetail
          key={shown.eventId}
          tenant={tenant}
          viewer={viewer}
          timeZone={timeZone}
          range={view}
          app={data.application?.name ?? null}
          eventId={shown.eventId}
        />
      ) : (
        (occurrences?.occurrences.length ?? 0) > 0 && (
          <p className="m-0 px-[18px] py-4 text-[13px] text-[var(--muted)]">Select an occurrence to read its stack.</p>
        )
      )}
    </Docked>
  );
}

const MAPPING: Readonly<Record<RumMappingStatus, { readonly label: string; readonly ink: string; readonly detail?: string }>> = {
  resolved: { label: 'Resolved', ink: 'text-[var(--ok-text)]' },
  unmatched: {
    label: 'Unmatched',
    ink: 'text-[var(--warn-text)]',
    detail: 'No uploaded source map matches this release and file yet.',
  },
  pending: { label: 'Pending', ink: 'text-[var(--warn-text)]', detail: 'The source map is still being processed.' },
  unavailable: { label: 'Unavailable', ink: 'text-[var(--muted)]', detail: 'The source map could not be read.' },
  not_applicable: { label: 'Not applicable', ink: 'text-[var(--muted)]', detail: 'This error recorded no stack to resolve.' },
};

/** One occurrence with its stack, read once it is selected. */
function OccurrenceDetail({
  tenant,
  viewer,
  timeZone,
  range,
  app,
  eventId,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly timeZone: TimeZoneMode;
  readonly range: UtcRange;
  readonly app: string | null;
  readonly eventId: string;
}) {
  const query = useQuery(
    rumExplorerQueryOptions(tenant, viewer, {
      app,
      applications: false,
      cursor: null,
      error: eventId,
      error_type: null,
      event_cursor: null,
      from: range.from,
      message: null,
      occurrence_cursor: null,
      page: null,
      session: null,
      tab: null,
      to: range.to,
    }),
  );
  return (
    <ReadState query={query} loading="Loading occurrence…">
      {(data) => (
        <>
          {data.problems.map(({ section, problem }) => (
            <div key={section} className="p-4">
              <ProblemNotice problem={problem} title="Occurrence unavailable" />
            </div>
          ))}
          {data.error && <OccurrenceStack detail={data.error} timeZone={timeZone} />}
        </>
      )}
    </ReadState>
  );
}

function OccurrenceStack({ detail: { event: stored, mapping }, timeZone }: { readonly detail: RumErrorDetail; readonly timeZone: TimeZoneMode }) {
  const { label, ink, detail } = MAPPING[mapping.status];
  const { event } = stored;
  const frames = mapping.frames ?? [];
  const stack = event.kind === 'error' ? event.error.stack : null;
  return (
    <div className="grid gap-3 px-[18px] py-4">
      <p className={cn('m-0', NOTE)}>
        Browser time {fmtTimestamp(event.client_time, timeZone)} · {stored.release} · {stored.environment} · {sampledShare(stored.sample_rate)} sampled
      </p>
      <section aria-label="Stack trace">
        <div className="flex min-h-9 items-center border-b border-[var(--border)]">
          <h3 className={cn(TITLE, 'mr-auto text-[13px]')}>Stack trace</h3>
          <span className={cn('text-[12px] font-medium', ink)}>{label}</span>
        </div>
        {!mapping.source_access && mapping.status === 'resolved' ? (
          <p className={cn('m-0 py-2.5', NOTE)}>Reading original source locations needs the rum_source:read permission.</p>
        ) : (
          detail && <p className={cn('m-0 py-2.5', NOTE)}>{detail}</p>
        )}
        {frames.length > 0 ? (
          <ol className="m-0 list-none p-0">
            {frames.map(({ minified, original }, index) => (
              <li key={index} className="border-b border-[var(--border)] py-2.5 text-[13px]">
                <FrameLine frame={original ?? minified} className={original ? 'text-[var(--ok-text)]' : 'text-[var(--warn-text)]'} />
                <span className="mt-1 block text-[12px] text-[var(--muted)]">
                  {original ? <code className="[overflow-wrap:anywhere]">{location(minified)}</code> : 'Unmapped frame'}
                </span>
              </li>
            ))}
          </ol>
        ) : (
          stack && <CodeBlock code={stack} label="Stack as received" copyable maxHeight="max-h-[220px]" />
        )}
      </section>
      <CodeBlock code={JSON.stringify(stored, null, 2)} language="json" label="Raw occurrence" copyable />
    </div>
  );
}

const location = ({ file, line, column }: RumStackFrame) => `${file}:${line}:${column}`;

function FrameLine({ frame, className }: { readonly frame: RumStackFrame; readonly className: string }) {
  return (
    <span className={cn('flex flex-wrap items-baseline gap-x-2', className)}>
      <b className="font-medium">{frame.function || '(anonymous)'}</b>
      <code className="text-[12px] [overflow-wrap:anywhere]">{location(frame)}</code>
    </span>
  );
}
