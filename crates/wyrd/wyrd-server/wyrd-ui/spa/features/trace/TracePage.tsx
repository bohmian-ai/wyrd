/**
 * Trace detail: every loaded span of one trace as a waterfall, tree, or graph,
 * beside the selected span's record and its correlated logs.
 *
 * Views share one set of spans, so switching between them reads nothing. The
 * search a trace was opened from travels with it as `origin`: it decides which
 * spans are marked as matches and where the return link goes.
 */
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type CSSProperties,
  type KeyboardEvent,
  type PointerEvent,
  type RefObject,
} from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useInfiniteQuery } from '@tanstack/react-query';
import { useVirtualizer } from '@tanstack/react-virtual';
import { ArrowLeft, ChevronDown, ChevronRight, Link2, Search } from 'lucide-react';
import { DockSplitter } from '@spa/components/DockSplitter';
import { readProblem } from '@spa/components/FacetRail';
import { ShareDialog } from '@spa/components/ShareDialog';
import { useDock, type Dock } from '@spa/components/dock';
import {
  Badge,
  Button,
  CONTROL,
  CopyButton,
  EmptyState,
  Input,
  LINK,
  PageHeader,
  ProblemNotice,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type { TraceShortLinkState, TraceSpanSummary } from '@spa/generated/contracts';
import { fmtNumber, fmtShortId } from '@spa/lib/format';
import {
  observeSearchFromOrigin,
  traceSearchFromLink,
  type TraceSearch,
  type TraceSelection,
} from '@spa/lib/investigation';
import { traceSpansInfiniteQueryOptions } from '@spa/lib/queries';
import { readTimeZoneMode, unixNanoRange, type TimeZoneMode } from '@spa/lib/time';
import { TopBarActions, useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import {
  SpanInspector,
  Swatch,
  clockTime,
  fmtSpanTime,
  isError,
  serviceLabel,
  spanKind,
  spanStatus,
  spanSymbol,
} from './SpanInspector';

const ROW_HEIGHT = 26;
/** The waterfall's minimap row and elapsed-time axis, which stay above the spans. */
const SCALE_HEIGHT = 34 + 29;
/** Indentation stops here, so a deeply nested name stays readable. */
const MAX_INDENT = 14;

export interface PositionedSpan {
  readonly span: TraceSpanSummary;
  readonly depth: number;
  readonly hasMissingParent: boolean;
  readonly inCycle: boolean;
}

export interface GraphEdge {
  readonly source: string;
  readonly target: string;
  readonly isCycle: boolean;
}

/** Spans on a parent cycle itself, never those merely descended from one. */
function cycleMembers(byId: ReadonlyMap<string, TraceSpanSummary>): Set<string> {
  const members = new Set<string>();
  const settled = new Set<string>();
  for (const start of byId.keys()) {
    const path: string[] = [];
    const onPath = new Set<string>();
    let current: string | null | undefined = start;
    while (current && byId.has(current) && !settled.has(current) && !onPath.has(current)) {
      path.push(current);
      onPath.add(current);
      current = byId.get(current)?.parent_span_id;
    }
    if (current && onPath.has(current)) {
      for (const id of path.slice(path.indexOf(current))) members.add(id);
    }
    for (const id of path) settled.add(id);
  }
  return members;
}

/**
 * Order spans parent-first, one row per recorded span. A span whose parent was
 * not recorded is shown at the top level and marked; no parent is invented.
 */
export function buildSpanHierarchy(spans: readonly TraceSpanSummary[]): {
  ordered: PositionedSpan[];
  edges: GraphEdge[];
} {
  const byId = new Map(spans.map((span) => [span.span_id, span]));
  const cyclic = cycleMembers(byId);
  const children = new Map<string, TraceSpanSummary[]>();
  const roots: TraceSpanSummary[] = [];
  const edges: GraphEdge[] = [];
  for (const span of byId.values()) {
    const parent = span.parent_span_id;
    if (!parent || !byId.has(parent)) {
      roots.push(span);
      continue;
    }
    edges.push({ source: parent, target: span.span_id, isCycle: cyclic.has(span.span_id) });
    const siblings = children.get(parent);
    if (siblings) siblings.push(span);
    else children.set(parent, [span]);
  }

  const ordered: PositionedSpan[] = [];
  const placed = new Set<string>();
  const place = (root: TraceSpanSummary) => {
    const stack = [{ span: root, depth: 0 }];
    for (let next = stack.pop(); next; next = stack.pop()) {
      const { span, depth } = next;
      if (placed.has(span.span_id)) continue;
      placed.add(span.span_id);
      ordered.push({
        span,
        depth,
        hasMissingParent: Boolean(span.parent_span_id) && !byId.has(span.parent_span_id ?? ''),
        inCycle: cyclic.has(span.span_id),
      });
      for (const child of (children.get(span.span_id) ?? []).toReversed()) stack.push({ span: child, depth: depth + 1 });
    }
  };
  for (const root of roots) place(root);
  // A cycle has no root; its first span stands in for one and carries its descendants.
  for (const id of cyclic) {
    const span = byId.get(id);
    if (span && !placed.has(id)) place(span);
  }
  return { ordered, edges };
}

/** A placed span with the row it is drawn under and how many rows sit directly beneath it. */
interface SpanRow extends PositionedSpan {
  readonly parent: SpanRow | undefined;
  childCount: number;
}

function spanRows(ordered: readonly PositionedSpan[]): SpanRow[] {
  const path: SpanRow[] = [];
  return ordered.map((item) => {
    path.length = item.depth;
    const row: SpanRow = { ...item, parent: path.at(-1), childCount: 0 };
    if (row.parent) row.parent.childCount += 1;
    path.push(row);
    return row;
  });
}

/**
 * The span a trace opens on when its link names none: the first match of the
 * search it was opened from, else the first error, else the first root.
 */
export function defaultSpanId(spans: readonly TraceSpanSummary[]): string | undefined {
  const ordered = buildSpanHierarchy(spans).ordered.map(({ span }) => span);
  // As in the plot, a search that matches every span singles out none of them.
  const match = ordered.every((span) => span.matched) ? undefined : ordered.find((span) => span.matched);
  return (match ?? ordered.find(isError) ?? ordered[0])?.span_id;
}

/** Rows whose ancestors are all expanded. */
function expandedRows(rows: readonly SpanRow[], collapsed: ReadonlySet<string>): readonly SpanRow[] {
  if (collapsed.size === 0) return rows;
  let closedAt = Number.POSITIVE_INFINITY;
  return rows.filter((row) => {
    if (row.depth > closedAt) return false;
    closedAt = collapsed.has(row.span.span_id) ? row.depth : Number.POSITIVE_INFINITY;
    return true;
  });
}

const SERVICE_COLORS = [
  'var(--service-0)',
  'var(--service-1)',
  'var(--service-2)',
  'var(--service-3)',
  'var(--series-4)',
  'var(--series-5)',
] as const;

type ColorOf = (service: string | null | undefined) => string;

const NARROW = '(max-width: 850px)';

function subscribeNarrow(listener: () => void): () => void {
  if (typeof window.matchMedia !== 'function') return () => {};
  const query = window.matchMedia(NARROW);
  query.addEventListener('change', listener);
  return () => query.removeEventListener('change', listener);
}

const readNarrow = () => typeof window.matchMedia === 'function' && window.matchMedia(NARROW).matches;

const plural = (count: number, noun: string) => `${fmtNumber(count)} ${noun}${count === 1 ? '' : 's'}`;

export default function TracePage({
  selection,
  shortLinkOverride,
}: {
  readonly selection?: TraceSelection;
  readonly shortLinkOverride?: TraceShortLinkState;
}) {
  const session = useTenantSession();
  const linked = useMemo(
    () => (shortLinkOverride ? traceSearchFromLink(shortLinkOverride) : null),
    [shortLinkOverride],
  );
  if (linked && !linked.ok) {
    return (
      <>
        <PageHeader title="Trace" />
        <div className="max-w-[640px] p-6">
          <ProblemNotice problem={linked.problem} />
        </div>
      </>
    );
  }
  const shown = linked?.value ?? selection;
  if (!shown) return null;
  return (
    <TraceInspector
      key={`${session.tenant}:${session.principal_id}:${shown.traceId}`}
      tenant={session.tenant}
      viewer={session.principal_id}
      selection={shown}
    />
  );
}

function TraceInspector({
  tenant,
  viewer,
  selection,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly selection: TraceSelection;
}) {
  const recordRecent = useRecordRecent();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(tenant)}`;
  const { traceId, origin } = selection;
  const view = selection.view ?? 'waterfall';

  const [timeZone] = useState(readTimeZoneMode);
  const [dock, flipDock] = useDock();
  const narrow = useSyncExternalStore(subscribeNarrow, readNarrow, () => false);
  const layout: Dock | 'stacked' = narrow ? 'stacked' : dock;
  const [shares, setShares] = useState<Readonly<Record<Dock, number>>>({ right: 38, bottom: 38 });
  const [term, setTerm] = useState('');
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(new Set());
  const [zoom, setZoom] = useState(WHOLE);
  const work = useRef<HTMLDivElement>(null);

  const spansQuery = useInfiniteQuery(
    traceSpansInfiniteQueryOptions(
      tenant,
      viewer,
      traceId,
      origin
        ? { highlight_from: origin.from, highlight_to: origin.to, highlight_filters: origin.filters }
        : {},
    ),
  );

  const allSpans = useMemo(() => spansQuery.data?.pages.flatMap((page) => page.items) ?? [], [spansQuery.data]);
  const allPagesLoaded = !spansQuery.hasNextPage;
  const { rows, edges } = useMemo(() => {
    const { ordered, edges } = buildSpanHierarchy(allSpans);
    return { rows: spanRows(ordered), edges };
  }, [allSpans]);
  // Spans arrive in start order, so a later page never recolors a service.
  const services = useMemo(() => [...new Set(allSpans.map((span) => span.service_name ?? ''))], [allSpans]);
  const colorOf = useMemo<ColorOf>(() => {
    const colors = new Map(services.map((name, index) => [name, SERVICE_COLORS[index % SERVICE_COLORS.length]]));
    return (service) => colors.get(service ?? '') ?? 'var(--muted)';
  }, [services]);
  const errors = useMemo(() => allSpans.filter(isError).length, [allSpans]);

  const hasSpans = allSpans.length > 0;
  useEffect(() => {
    if (!hasSpans) return;
    recordRecent({
      key: `trace:${tenant}:${traceId}`,
      href: `${base}/observe/traces/${encodeURIComponent(traceId)}`,
      label: `Trace ${fmtShortId(traceId)}`,
    });
  }, [base, hasSpans, recordRecent, tenant, traceId]);

  // The server reports the whole trace's bounds with the first page, however few spans are loaded.
  const first = spansQuery.data?.pages[0];
  const traceStart = first?.trace_start_time_unix_nano;
  const traceEnd = first?.trace_end_time_unix_nano;
  const bounds = useMemo<TraceBounds | null>(
    () =>
      traceStart && traceEnd
        ? { start: BigInt(traceStart), length: Math.max(1, Number(BigInt(traceEnd) - BigInt(traceStart))) }
        : null,
    [traceStart, traceEnd],
  );

  // Chosen from the first page alone, so loading more spans never moves the reader to another one.
  const openingSpan = useMemo(() => first && defaultSpanId(first.items), [first]);
  const spanId = selection.span ?? openingSpan;
  // Opening a span another way (the graph, a link, Back) expands the rows that hide it.
  const selectedRow = useMemo(() => rows.find((row) => row.span.span_id === spanId), [rows, spanId]);
  const selectedId = selectedRow?.span.span_id;
  const [revealed, setRevealed] = useState<string>();
  if (revealed !== selectedId) {
    setRevealed(selectedId);
    const open = new Set(collapsed);
    for (let row = selectedRow?.parent; row; row = row.parent) open.delete(row.span.span_id);
    if (open.size !== collapsed.size) setCollapsed(open);
  }

  const needle = term.trim().toLowerCase();
  const found = useMemo<ReadonlySet<string>>(() => {
    const matches = needle
      ? allSpans.filter((span) =>
          `${span.name} ${span.service_name ?? ''} ${spanSymbol(span)[1]} ${spanKind(span)}`.toLowerCase().includes(needle),
        )
      : allSpans.filter((span) => span.matched);
    // Marking every span tells the reader nothing.
    return new Set(!needle && matches.length === allSpans.length ? [] : matches.map((span) => span.span_id));
  }, [allSpans, needle]);
  // A search looks inside collapsed spans too.
  const visible = useMemo(() => (needle ? rows : expandedRows(rows, collapsed)), [rows, collapsed, needle]);

  function update(patch: Partial<TraceSearch>) {
    const { traceId: _path, ...search } = { ...selection, ...patch };
    void navigate({
      to: `${base}/observe/traces/${encodeURIComponent(traceId)}` as never,
      search: Object.fromEntries(Object.entries(search).filter(([, value]) => value !== undefined)) as never,
      resetScroll: false,
    });
  }

  function selectSpan(span: string) {
    update({ span, log: undefined });
  }

  function selectNextMatch() {
    const at = rows.findIndex((row) => row.span.span_id === spanId);
    const next = [...rows.slice(at + 1), ...rows.slice(0, at + 1)].find((row) => found.has(row.span.span_id));
    if (next) selectSpan(next.span.span_id);
  }

  function toggle(spanId: string) {
    setCollapsed((now) => {
      const next = new Set(now);
      if (!next.delete(spanId)) next.add(spanId);
      return next;
    });
  }

  const root = allSpans.find((span) => !span.parent_span_id) ?? allSpans[0];
  const plot = { rows: visible, found, colorOf, selectedId, orphansKnown: allPagesLoaded, stacked: narrow, onSelect: selectSpan };

  return (
    <div className={cn('flex flex-col', narrow ? 'min-h-full' : 'h-full min-h-0')}>
      <TopBarActions>
        {origin && (
          <Link
            to={`${base}/observe` as never}
            search={observeSearchFromOrigin(origin) as never}
            aria-label="Back to results"
            title="Back to results"
            className={cn(CONTROL, 'border-transparent bg-transparent px-2 text-[13px]')}
          >
            <ArrowLeft size={16} aria-hidden="true" />
            <span className="max-[900px]:hidden">Back to results</span>
          </Link>
        )}
        <span className="relative inline-flex">
          <Link2 size={16} aria-hidden="true" className="pointer-events-none absolute top-2 left-2" />
          <CopyButton
            text={() => window.location.href}
            label="Copy link"
            className={cn(
              CONTROL,
              'border-transparent bg-transparent pr-2 pl-[30px] text-[13px] max-[521px]:w-8 max-[521px]:pr-0 max-[521px]:text-[0px]',
            )}
          />
        </span>
        <ShareDialog
          tenantKey={tenant}
          buildTarget={() => ({
            route_kind: 'trace',
            trace_id: traceId,
            span_id: spanId,
            view: selection.view,
            origin,
            log_scope: selection.logScope,
            log: selection.log,
          })}
        />
      </TopBarActions>

      <header
        className={cn(
          'flex shrink-0 items-center text-[13px] whitespace-nowrap text-[var(--muted)] tabular-nums',
          narrow ? 'flex-wrap gap-x-3 gap-y-2 px-3 py-2.5' : 'gap-5 px-[21px]',
          !narrow && (dock === 'bottom' ? 'py-[11px]' : 'pt-[17px] pb-[11px]'),
        )}
      >
        <h1
          title={root?.name}
          className={cn(
            'm-0 min-w-0 truncate font-semibold tracking-[-0.025em] text-[var(--text)]',
            narrow ? 'w-full text-[18px]' : 'text-[21px]',
          )}
        >
          {root?.name ?? `Trace ${fmtShortId(traceId)}`}
        </h1>
        {hasSpans && (
          <>
            {bounds && <span>{fmtSpanTime(bounds.length / 1_000_000)}</span>}
            <span>{allPagesLoaded ? plural(allSpans.length, 'span') : `${allSpans.length} spans loaded (more available)`}</span>
            <span>{plural(services.length, 'service')}</span>
            <span className={cn(errors > 0 && 'font-medium text-[var(--danger-text)]')}>{plural(errors, 'error')}</span>
            {spansQuery.hasNextPage && (
              <Button
                type="button"
                size="xs"
                disabled={spansQuery.isFetchingNextPage}
                onClick={() => void spansQuery.fetchNextPage()}
              >
                {spansQuery.isFetchingNextPage ? 'Loading…' : 'Load more spans'}
              </Button>
            )}
            {!narrow && first?.trace_start_time && traceStart && (
              <time dateTime={first.trace_start_time} title={first.trace_start_time} className="ml-auto">
                {clockTime(traceStart, timeZone).slice(0, 8)} {timeZone === 'utc' ? 'UTC' : 'Local'}
              </time>
            )}
          </>
        )}
      </header>

      <div
        className={cn(
          'flex shrink-0 items-center gap-x-3 border-b border-[var(--border)]',
          narrow ? 'flex-wrap px-3 pb-2.5' : 'px-5',
        )}
      >
        <Tabs
          aria-label="Trace views"
          value={view}
          onChange={(next) => update({ view: next === 'waterfall' ? undefined : next })}
          className="gap-[22px] border-b-0 [&>button]:h-[43px]"
          tabs={[
            { id: 'waterfall', label: 'Waterfall' },
            { id: 'tree', label: 'Tree' },
            { id: 'graph', label: 'Graph' },
          ]}
        />
        <span role="status" className="ml-auto text-[12px] text-[var(--muted)] tabular-nums">
          {needle && `${fmtNumber(found.size)} found`}
        </span>
        <label className={cn('relative flex items-center text-[var(--muted)]', narrow ? 'mt-1 w-full' : 'w-[180px]')}>
          <Search size={14} aria-hidden="true" className="pointer-events-none absolute left-2.5" />
          <Input
            type="search"
            aria-label="Find spans"
            placeholder="Find spans…"
            value={term}
            onChange={(event) => setTerm(event.currentTarget.value)}
            onKeyDown={(event) => {
              if (event.key === 'Enter' && needle) selectNextMatch();
            }}
            className="h-[30px] pl-[30px] text-[13px]"
          />
        </label>
      </div>

      <div
        ref={work}
        className={cn(layout !== 'stacked' && 'flex min-h-0 flex-1', layout === 'bottom' && 'flex-col')}
      >
        <section aria-label="Trace plot" className="flex min-h-0 min-w-0 flex-1 flex-col">
          {spansQuery.error && (
            <div className="grid shrink-0 gap-2 p-4">
              <ProblemNotice problem={readProblem(spansQuery.error)} />
              <div>
                {hasSpans ? (
                  <Button
                    type="button"
                    size="xs"
                    variant="primary"
                    disabled={spansQuery.isFetchingNextPage}
                    onClick={() => void spansQuery.fetchNextPage()}
                  >
                    Retry load more
                  </Button>
                ) : (
                  <Button type="button" size="xs" onClick={() => void spansQuery.refetch()}>
                    Retry
                  </Button>
                )}
              </div>
            </div>
          )}
          {spansQuery.isPending ? (
            <p role="status" className="m-0 p-4 text-[13px] text-[var(--muted)]">
              Loading trace spans…
            </p>
          ) : !hasSpans ? (
            !spansQuery.error && <EmptyState title="Trace not found" description="No spans recorded for this trace ID." />
          ) : view === 'graph' ? (
            <SpanGraph {...plot} rows={rows} edges={edges} />
          ) : (
            <SpanLanes
              {...plot}
              key={view}
              tree={view === 'tree'}
              spans={allSpans}
              bounds={bounds}
              names={layout === 'bottom' ? '35%' : '49%'}
              timeZone={timeZone}
              needle={needle}
              collapsed={collapsed}
              onToggle={toggle}
              zoom={zoom}
              onZoom={setZoom}
            />
          )}
        </section>

        {spanId && layout !== 'stacked' && (
          <DockSplitter
            dock={layout}
            label="Resize span inspector"
            work={work}
            share={shares[layout]}
            min={30}
            max={58}
            onResize={(share) => setShares((now) => ({ ...now, [layout]: share }))}
          />
        )}
        {spanId && (
          <SpanInspector
            tenant={tenant}
            viewer={viewer}
            base={base}
            timeZone={timeZone}
            selection={{ ...selection, span: spanId }}
            listed={selectedRow?.span}
            traceRange={traceStart && traceEnd ? unixNanoRange(traceStart, traceEnd) : null}
            colorOf={colorOf}
            layout={layout}
            share={shares[dock]}
            onFlipDock={flipDock}
            // A link to a span's logs has to name the span, even one the reader never picked.
            onUpdate={(patch) => update({ span: spanId, ...patch })}
          />
        )}
      </div>

      {hasSpans && (
        <ul
          aria-label="Services"
          className="m-0 mt-auto flex min-h-6 shrink-0 list-none flex-wrap items-center justify-end gap-x-3 gap-y-0.5 border-t border-[var(--border)] bg-[var(--nav-surface)] px-3.5 py-0.5 text-[12px] text-[var(--muted)]"
        >
          {services.map((name) => (
            <li key={name} className="inline-flex min-w-0 items-center gap-1.5">
              <Swatch color={colorOf(name)} />
              <span className="truncate">{serviceLabel(name)}</span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/* ── Waterfall and tree ────────────────────────────────────────────────── */

interface TraceBounds {
  readonly start: bigint;
  /** Nanoseconds, at least one. */
  readonly length: number;
}

/** The part of the trace on screen, as fractions of its whole length. */
interface Zoom {
  readonly lo: number;
  readonly hi: number;
}

const WHOLE: Zoom = { lo: 0, hi: 1 };

interface PlotProps {
  readonly rows: readonly SpanRow[];
  /** Spans matching the search on this page, or else the one the trace was opened from. */
  readonly found: ReadonlySet<string>;
  readonly colorOf: ColorOf;
  readonly selectedId: string | undefined;
  /** Whether a missing parent is really missing rather than on a page not loaded yet. */
  readonly orphansKnown: boolean;
  readonly stacked: boolean;
  readonly onSelect: (spanId: string) => void;
}

function placement(span: TraceSpanSummary, bounds: TraceBounds): Zoom {
  const lo = Number(BigInt(span.start_time_unix_nano) - bounds.start) / bounds.length;
  return { lo, hi: lo + span.duration_nano / bounds.length };
}

const paintOf = (span: TraceSpanSummary, colorOf: ColorOf) => (isError(span) ? 'var(--danger)' : colorOf(span.service_name));

function HierarchyBadges({ row, orphansKnown }: { readonly row: SpanRow; readonly orphansKnown: boolean }) {
  return (
    <>
      {orphansKnown && row.hasMissingParent && (
        <Badge tone="warn" className="px-1.5 py-0 text-[11px]">
          orphan
        </Badge>
      )}
      {row.inCycle && (
        <Badge tone="danger" className="px-1.5 py-0 text-[11px]">
          cycle
        </Badge>
      )}
    </>
  );
}

/** Flat rows, mounted only near the viewport, on a shared time axis or beside each span's facts. */
function SpanLanes({
  rows,
  found,
  colorOf,
  selectedId,
  orphansKnown,
  stacked,
  onSelect,
  tree,
  spans,
  bounds,
  names,
  timeZone,
  needle,
  collapsed,
  onToggle,
  zoom,
  onZoom,
}: PlotProps & {
  readonly zoom: Zoom;
  readonly onZoom: (zoom: Zoom) => void;
  readonly tree: boolean;
  readonly spans: readonly TraceSpanSummary[];
  readonly bounds: TraceBounds | null;
  /** Width of the operation column. */
  readonly names: string;
  readonly timeZone: TimeZoneMode;
  readonly needle: string;
  readonly collapsed: ReadonlySet<string>;
  readonly onToggle: (spanId: string) => void;
}) {
  const scroller = useRef<HTMLDivElement>(null);
  const track = useRef<HTMLDivElement>(null);
  const crosshair = useRef<HTMLDivElement>(null);
  const headed = !tree && bounds !== null;
  const top = headed ? SCALE_HEIGHT : 0;

  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scroller.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 20,
    scrollMargin: top,
    scrollPaddingStart: top,
  });

  // Keep the selected span, or the first one a search finds, in the list. A row already in view does not move.
  const target = useRef({ rows, found, virtualizer });
  target.current = { rows, found, virtualizer };
  const reveal = useCallback((test: (row: SpanRow) => boolean) => {
    const index = target.current.rows.findIndex(test);
    if (index >= 0) target.current.virtualizer.scrollToIndex(index, { align: 'auto' });
  }, []);
  useEffect(() => {
    if (selectedId) reveal((row) => row.span.span_id === selectedId);
  }, [selectedId, names, reveal]);
  useEffect(() => {
    if (needle) reveal((row) => target.current.found.has(row.span.span_id));
  }, [needle, reveal]);

  function focusRow(index: number) {
    const next = Math.max(0, Math.min(rows.length - 1, index));
    virtualizer.scrollToIndex(next, { align: 'auto' });
    scroller.current?.querySelector<HTMLElement>(`[data-row="${next}"]`)?.focus({ preventScroll: true });
  }

  function onRowKey(event: KeyboardEvent, row: SpanRow, index: number) {
    const open = !collapsed.has(row.span.span_id);
    if (event.key === 'ArrowUp') focusRow(index - 1);
    else if (event.key === 'ArrowDown') focusRow(index + 1);
    else if (event.key === 'ArrowRight' && row.childCount > 0) open ? focusRow(index + 1) : onToggle(row.span.span_id);
    else if (event.key === 'ArrowLeft' && row.childCount > 0 && open && !needle) onToggle(row.span.span_id);
    else if (event.key === 'ArrowLeft' && row.parent) focusRow(rows.indexOf(row.parent));
    else return;
    event.preventDefault();
  }

  function moveCrosshair(event: PointerEvent<HTMLDivElement>) {
    const line = crosshair.current;
    const box = track.current?.getBoundingClientRect();
    if (!line || !box) return;
    const inside = event.clientX >= box.left && event.clientX <= box.right;
    line.style.display = inside ? 'block' : 'none';
    line.style.left = `${event.clientX - event.currentTarget.getBoundingClientRect().left}px`;
  }

  function hideCrosshair() {
    if (crosshair.current) crosshair.current.style.display = 'none';
  }

  const columns = 'grid grid-cols-[var(--names)_minmax(0,1fr)] pr-[64px]';
  return (
    <div
      ref={scroller}
      aria-label="Trace spans list"
      style={{ '--names': names } as CSSProperties}
      className={cn('min-h-0 flex-1 overflow-auto [--step:15px] max-[1320px]:[--step:12px]', stacked && 'max-h-[47vh]')}
    >
      <div className={stacked ? 'min-w-[595px]' : 'min-w-[510px]'}>
        {headed && (
          <div className="sticky top-0 z-[2] bg-[var(--surface-2)] text-[12px] text-[var(--muted)]">
            <div className={cn(columns, 'h-[34px] border-b border-[var(--border-soft)]')}>
              <div className="flex items-center justify-between px-3.5">
                <span>Operation</span>
                <span className="tabular-nums">{plural(spans.length, 'span')}</span>
              </div>
              <Minimap track={track} spans={spans} bounds={bounds} colorOf={colorOf} zoom={zoom} onZoom={onZoom} />
            </div>
            <div className={cn(columns, 'h-[29px] border-b border-[var(--border-soft)]')}>
              <div className="flex items-center px-3.5">
                {zoom === WHOLE ? (
                  'Elapsed time'
                ) : (
                  <button type="button" onClick={() => onZoom(WHOLE)} className={cn(LINK, 'text-[12px]')}>
                    Reset zoom
                  </button>
                )}
              </div>
              <Axis zoom={zoom} length={bounds.length} />
            </div>
          </div>
        )}
        <div
          className="relative"
          style={{ height: virtualizer.getTotalSize() }}
          onPointerMove={headed ? moveCrosshair : undefined}
          onPointerLeave={hideCrosshair}
        >
          {virtualizer.getVirtualItems().map(({ index, start }) => {
            const row = rows[index];
            const { span } = row;
            const active = span.span_id === selectedId;
            const failed = isError(span);
            const open = Boolean(needle) || !collapsed.has(span.span_id);
            const [Icon, symbol] = spanSymbol(span);
            const indent = `var(--step) * ${Math.min(row.depth, MAX_INDENT)}`;
            // The toggle sits over the row's button rather than inside it, so its width is set from its digits.
            const toggleWidth = 16 + 7 * String(row.childCount).length;
            return (
              <div
                key={span.span_id}
                className="group absolute inset-x-0 top-0"
                style={{ height: ROW_HEIGHT, transform: `translateY(${start - top}px)` }}
              >
                <button
                  type="button"
                  data-row={index}
                  data-span-id={span.span_id}
                  data-matched={span.matched ? 'true' : 'false'}
                  aria-current={active ? 'true' : undefined}
                  onClick={() => onSelect(span.span_id)}
                  onKeyDown={(event) => onRowKey(event, row, index)}
                  className={cn(
                    'h-full w-full cursor-pointer border-0 border-b border-[var(--border-soft)] bg-transparent p-0 text-left text-[13px] text-[var(--text)] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]',
                    tree ? 'grid grid-cols-[minmax(0,1fr)_auto] pr-5' : columns,
                    active
                      ? 'bg-[var(--declare-soft)] shadow-[inset_3px_0_0_var(--declare)]'
                      : 'group-hover:bg-[var(--surface-2)]',
                  )}
                >
                  <span
                    className="relative flex min-w-0 items-center gap-[5px] overflow-hidden pr-1.5"
                    style={{ paddingLeft: `calc(11px + ${indent})` }}
                  >
                    {row.depth > 0 && (
                      <span
                        aria-hidden="true"
                        className="absolute top-0 h-[52%] w-2 border-b border-l border-[var(--border)]"
                        style={{ left: `calc(1px + ${indent})` }}
                      />
                    )}
                    {row.childCount > 0 && <span className="shrink-0" style={{ width: toggleWidth }} />}
                    <Icon
                      size={14}
                      aria-label={`${symbol} span`}
                      className="shrink-0"
                      style={{ color: failed ? 'var(--danger-text)' : colorOf(span.service_name) }}
                    />
                    <span
                      title={span.name}
                      className={cn(
                        'truncate font-medium',
                        found.has(span.span_id) && 'bg-[var(--observe-soft)]',
                        failed && 'text-[var(--danger-text)]',
                      )}
                    >
                      {span.name}
                    </span>
                    {(!row.parent || row.parent.span.service_name !== span.service_name) && (
                      <span className="inline-flex max-w-[45%] shrink-0 items-center gap-[5px] text-[12px] text-[var(--muted)]">
                        <Swatch color={colorOf(span.service_name)} />
                        <span className="truncate">{serviceLabel(span.service_name)}</span>
                      </span>
                    )}
                    <HierarchyBadges row={row} orphansKnown={orphansKnown} />
                  </span>
                  {tree ? (
                    <span className="flex items-center text-right text-[var(--muted)] tabular-nums">
                      <span className="w-[82px]">{spanKind(span)}</span>
                      <span className={cn('w-[72px]', failed && 'text-[var(--danger-text)]')}>{fmtSpanTime(span.duration_ms)}</span>
                      <span className={cn('w-[54px]', failed && 'text-[var(--danger-text)]')}>{spanStatus(span)}</span>
                    </span>
                  ) : (
                    <SpanTrack
                      span={span}
                      bounds={bounds}
                      zoom={zoom}
                      paint={paintOf(span, colorOf)}
                      capped={row.childCount > 0 && open}
                      active={active}
                      timeZone={timeZone}
                    />
                  )}
                </button>
                {row.childCount > 0 && (
                  <button
                    type="button"
                    aria-label={`Toggle children of ${span.name}`}
                    aria-expanded={open}
                    onClick={() => onToggle(span.span_id)}
                    className="absolute top-[3px] z-[1] inline-flex h-5 cursor-pointer items-center justify-center rounded-sm border-0 bg-transparent p-0 text-[11px] text-[var(--muted)] tabular-nums hover:bg-[var(--surface-hover)] hover:text-[var(--declare)] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]"
                    style={{ left: `calc(11px + ${indent})`, width: toggleWidth }}
                  >
                    {open ? <ChevronDown size={12} aria-hidden="true" /> : <ChevronRight size={12} aria-hidden="true" />}
                    {row.childCount}
                  </button>
                )}
              </div>
            );
          })}
          <div
            ref={crosshair}
            aria-hidden="true"
            className="pointer-events-none absolute inset-y-0 z-[1] hidden w-px bg-[var(--muted)]"
          />
        </div>
      </div>
    </div>
  );
}

/** One span on the time axis: a capped line over the spans drawn beneath it, or else a solid bar. */
function SpanTrack({
  span,
  bounds,
  zoom,
  paint,
  capped,
  active,
  timeZone,
}: {
  readonly span: TraceSpanSummary;
  readonly bounds: TraceBounds | null;
  readonly zoom: Zoom;
  readonly paint: string;
  readonly capped: boolean;
  readonly active: boolean;
  readonly timeZone: TimeZoneMode;
}) {
  const duration = fmtSpanTime(span.duration_ms);
  const at = bounds && placement(span, bounds);
  const shown = at !== null && at.hi >= zoom.lo && at.lo <= zoom.hi;
  const percent = (fraction: number) => Math.max(0, Math.min(100, ((fraction - zoom.lo) / (zoom.hi - zoom.lo)) * 100));
  const left = at ? percent(at.lo) : 0;
  const right = at ? percent(at.hi) : 0;
  return (
    <span
      title={`${clockTime(span.start_time_unix_nano, timeZone)} – ${clockTime(span.end_time_unix_nano, timeZone)} · ${duration}`}
      className="relative border-r border-[var(--border)] bg-[linear-gradient(to_right,var(--border)_1px,transparent_1px)] bg-[length:25%_100%]"
    >
      {shown && (
        <>
          <span
            className={cn(
              'absolute top-1/2 min-w-0.5 -translate-y-1/2',
              capped
                ? 'h-2 border-x-2 border-[var(--paint)] bg-[linear-gradient(var(--paint),var(--paint))] bg-[length:100%_2px] bg-center bg-no-repeat'
                : 'h-3 rounded-[2px] bg-[var(--paint)]',
            )}
            style={{ '--paint': paint, left: `${left}%`, width: `${right - left}%` } as CSSProperties}
          />
          <span
            className={cn(
              'absolute top-1/2 ml-[5px] -translate-y-1/2 rounded-[2px] px-px text-[12px] leading-[15px] tracking-[-0.01em] whitespace-nowrap tabular-nums',
              active ? 'bg-[var(--declare-soft)]' : 'bg-[var(--bg)] group-hover:bg-[var(--surface-2)]',
              isError(span) && 'text-[var(--danger-text)]',
            )}
            style={{ left: `${right}%` }}
          >
            {duration}
          </span>
        </>
      )}
    </span>
  );
}

/** Five evenly spaced elapsed times, in milliseconds. */
function Axis({ zoom, length }: { readonly zoom: Zoom; readonly length: number }) {
  const span = ((zoom.hi - zoom.lo) * length) / 1_000_000;
  const digits = span >= 10 ? 0 : 2;
  return (
    <div className="relative tabular-nums">
      {[0, 25, 50, 75, 100].map((at) => (
        <span
          key={at}
          style={{ left: `${at}%` }}
          className={cn('absolute top-1/2 -translate-y-1/2 whitespace-nowrap', at > 0 && '-translate-x-1/2')}
        >
          {fmtNumber(Number(((zoom.lo * length) / 1_000_000 + (span * at) / 100).toFixed(digits)))}
          {at === 100 && ' ms'}
        </span>
      ))}
    </div>
  );
}

/** The whole trace in miniature. Dragging across it zooms the waterfall to that part. */
function Minimap({
  track,
  spans,
  bounds,
  colorOf,
  zoom,
  onZoom,
}: {
  readonly track: RefObject<HTMLDivElement | null>;
  readonly spans: readonly TraceSpanSummary[];
  readonly bounds: TraceBounds;
  readonly colorOf: ColorOf;
  readonly zoom: Zoom;
  readonly onZoom: (zoom: Zoom) => void;
}) {
  const [drag, setDrag] = useState<{ readonly from: number; readonly to: number } | null>(null);
  // One path per color, so a trace of ten thousand spans is still a handful of elements.
  const paths = useMemo(() => {
    const step = Math.min(2, 28 / spans.length);
    const byColor = new Map<string, string>();
    spans.forEach((span, index) => {
      const { lo, hi } = placement(span, bounds);
      const paint = paintOf(span, colorOf);
      const x = Math.min(996, lo * 1000);
      const width = Math.max(4, Math.min(1000 - x, (hi - lo) * 1000));
      byColor.set(paint, `${byColor.get(paint) ?? ''}M${x.toFixed(1)} ${(3 + index * step).toFixed(1)}h${width.toFixed(1)}`);
    });
    return [...byColor];
  }, [spans, bounds, colorOf]);

  function fractionAt(event: PointerEvent<HTMLDivElement>) {
    const box = event.currentTarget.getBoundingClientRect();
    return Math.max(0, Math.min(1, (event.clientX - box.left) / box.width));
  }

  function release() {
    if (!drag) return;
    setDrag(null);
    const [lo, hi] = [Math.min(drag.from, drag.to), Math.max(drag.from, drag.to)];
    // A click, or a drag too short to read, is not a zoom.
    if (hi - lo > 0.01) onZoom({ lo, hi });
  }

  const brush = drag ? { lo: Math.min(drag.from, drag.to), hi: Math.max(drag.from, drag.to) } : zoom;
  return (
    <div
      ref={track}
      title="Drag to zoom this trace"
      data-minimap=""
      onPointerDown={(event) => {
        event.currentTarget.setPointerCapture(event.pointerId);
        const at = fractionAt(event);
        setDrag({ from: at, to: at });
      }}
      onPointerMove={(event) => {
        if (drag) setDrag({ from: drag.from, to: fractionAt(event) });
      }}
      onPointerUp={release}
      onPointerCancel={() => setDrag(null)}
      className="relative cursor-crosshair touch-none select-none"
    >
      <svg aria-hidden="true" viewBox="0 0 1000 33" preserveAspectRatio="none" className="absolute inset-0 h-full w-full">
        {paths.map(([paint, d]) => (
          <path key={paint} d={d} stroke={paint} strokeWidth={2} />
        ))}
      </svg>
      <div
        className="pointer-events-none absolute inset-y-0 border border-[var(--service-0)] bg-[color-mix(in_srgb,var(--service-0)_8%,transparent)]"
        style={{ left: `${brush.lo * 100}%`, width: `${(brush.hi - brush.lo) * 100}%` }}
      />
    </div>
  );
}

/* ── Graph ─────────────────────────────────────────────────────────────── */

const NODE = { width: 184, height: 42 } as const;
const nodeX = (row: SpanRow) => 18 + row.depth * 209;
const nodeY = (index: number) => 14 + index * 55;

/** Recorded parents to the left of their children. Missing parents stay disconnected. */
// ponytail: the graph draws every loaded span; window it if traces past a few thousand spans need it.
function SpanGraph({
  rows,
  found,
  colorOf,
  selectedId,
  orphansKnown,
  stacked,
  onSelect,
  edges,
}: PlotProps & { readonly edges: readonly GraphEdge[] }) {
  const scroller = useRef<HTMLDivElement>(null);
  const [room, setRoom] = useState(0);
  const { places, width, height } = useMemo(() => {
    const deepest = rows.reduce((most, row) => Math.max(most, nodeX(row)), 0);
    return {
      places: new Map(rows.map((row, index) => [row.span.span_id, { x: nodeX(row), y: nodeY(index) }])),
      width: deepest + NODE.width + 26,
      height: rows.length * 55 + 30,
    };
  }, [rows]);

  useEffect(() => {
    const element = scroller.current;
    if (!element) return;
    const observer = new ResizeObserver(() => setRoom(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  // Scrolls the canvas alone; `scrollIntoView` would also move the page.
  useEffect(() => {
    const element = scroller.current;
    const node = selectedId && element?.querySelector(`[data-span-id="${selectedId}"]`);
    if (!element || !node || room === 0) return;
    const [box, at] = [element.getBoundingClientRect(), node.getBoundingClientRect()];
    const shift = (start: number, end: number, from: number, to: number) =>
      start < from ? start - from - 12 : end > to ? end - to + 12 : 0;
    element.scrollBy(shift(at.left, at.right, box.left, box.right), shift(at.top, at.bottom, box.top, box.bottom));
  }, [selectedId, room]);

  return (
    <div
      ref={scroller}
      aria-label="Trace span graph"
      className={cn('wyrd-graph-canvas min-h-0 min-w-0 flex-1 overflow-auto', stacked && 'max-h-[47vh]')}
    >
      <div className="relative" style={{ width, height, zoom: room === 0 ? 1 : Math.max(0.72, Math.min(1, room / width)) }}>
        <svg
          role="img"
          aria-label="Directed span dependency graph"
          width={width}
          height={height}
          className="pointer-events-none absolute inset-0"
        >
          {edges.map(({ source, target, isCycle }) => {
            const from = places.get(source);
            const to = places.get(target);
            if (!from || !to) return null;
            const [x, y, endY] = [from.x + NODE.width, from.y + NODE.height / 2, to.y + NODE.height / 2];
            // An edge back to an earlier column passes above its target instead of through the nodes between.
            const d =
              to.x > from.x
                ? `M${x} ${y}h12V${endY}H${to.x}`
                : `M${x} ${y}h12V${to.y - 7}H${to.x - 9}V${endY}H${to.x}`;
            return (
              <path
                key={`${source}->${target}`}
                data-edge-source={source}
                data-edge-target={target}
                data-edge-cycle={isCycle ? 'true' : 'false'}
                d={d}
                fill="none"
                stroke={isCycle ? 'var(--danger)' : 'var(--muted)'}
                strokeWidth={1}
                strokeDasharray={isCycle ? '4 3' : undefined}
              />
            );
          })}
        </svg>
        {rows.map((row, index) => {
          const { span } = row;
          const active = span.span_id === selectedId;
          return (
            <button
              key={span.span_id}
              type="button"
              data-span-id={span.span_id}
              data-matched={span.matched ? 'true' : 'false'}
              aria-current={active ? 'true' : undefined}
              title={span.name}
              onClick={() => onSelect(span.span_id)}
              style={{ left: nodeX(row), top: nodeY(index), ...NODE, borderLeftColor: paintOf(span, colorOf) }}
              className={cn(
                'absolute grid cursor-pointer content-center gap-px rounded-[3px] border border-l-[3px] border-[var(--border)] px-2 py-[3px] text-left text-[13px] text-[var(--text)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]',
                active
                  ? 'bg-[var(--declare-soft)] shadow-[inset_3px_0_0_var(--declare)]'
                  : 'bg-[var(--bg)] hover:bg-[var(--surface-2)]',
              )}
            >
              <span className="flex min-w-0 items-center gap-1.5 leading-[17px]">
                <b
                  className={cn(
                    'truncate font-medium',
                    found.has(span.span_id) && 'bg-[var(--observe-soft)]',
                    isError(span) && 'text-[var(--danger-text)]',
                  )}
                >
                  {span.name}
                </b>
                <HierarchyBadges row={row} orphansKnown={orphansKnown} />
              </span>
              <span className="flex min-w-0 items-center gap-[5px] text-[12px] leading-[16px] text-[var(--muted)]">
                <Swatch color={colorOf(span.service_name)} />
                {/* The padding keeps the clip edge off the last letter when the canvas is scaled down. */}
                <span className="truncate pr-1">{serviceLabel(span.service_name)}</span>
                <span className="ml-[3px] shrink-0 tabular-nums">{fmtSpanTime(span.duration_ms)}</span>
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
