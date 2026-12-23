/**
 * Trace detail: every loaded span of one trace as a waterfall, tree, or graph,
 * beside the selected span's record and its correlated logs.
 *
 * Views share one set of spans, so switching between them reads nothing. The
 * search a trace was opened from travels with it as `origin`: it decides which
 * spans are marked as matches and where the return link goes.
 */
import { useEffect, useMemo, useRef, useState, type PointerEvent as ReactPointerEvent } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { useVirtualizer } from '@tanstack/react-virtual';
import { Activity, Bot, Database, Globe } from 'lucide-react';
import { ReadState, readProblem } from '@spa/components/FacetRail';
import { ShareDialog } from '@spa/components/ShareDialog';
import {
  Badge,
  Button,
  EmptyState,
  KeyValueList,
  PageHeader,
  ProblemNotice,
  Section,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type { TraceShortLinkState, TraceSpanSummary } from '@spa/generated/contracts';
import { fmtDuration, fmtShortId } from '@spa/lib/format';
import {
  observeSearchFromOrigin,
  traceSearchFromLink,
  type TraceSearch,
  type TraceSelection,
} from '@spa/lib/investigation';
import {
  observeLogDetailQueryOptions,
  observeLogsSearchQueryOptions,
  traceSpanDetailQueryOptions,
  traceSpansInfiniteQueryOptions,
} from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode, unixNanoRange, type TimeZoneMode, type UtcRange } from '@spa/lib/time';
import { useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';

const ROW_HEIGHT = 26;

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

/** What a span is, from its recorded attributes and kind only; its name proves nothing. */
function SpanSemanticIcon({ span }: { readonly span: TraceSpanSummary }) {
  if (span.gen_ai_operation_name || span.gen_ai_request_model) {
    return <Bot size={12} aria-label="GenAI span" className="shrink-0 text-[var(--declare)]" />;
  }
  if (span.db_system) {
    return <Database size={12} aria-label="Database span" className="shrink-0 text-[var(--observe)]" />;
  }
  if (span.http_method) {
    return <Globe size={12} aria-label="HTTP span" className="shrink-0 text-[var(--muted)]" />;
  }
  const kind = ['Unspecified', 'Internal', 'Server', 'Client', 'Producer', 'Consumer'][span.kind] ?? 'Unspecified';
  const Icon = span.kind === 2 || span.kind === 3 ? Globe : Activity;
  return <Icon size={12} aria-label={`${kind} span`} className="shrink-0 text-[var(--muted)]" />;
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
  const selectedSpanId = selection.span ?? null;

  const [timeZone] = useState(readTimeZoneMode);
  const [dockMode, setDockMode] = useState<'right' | 'bottom'>('right');
  const [dockSize, setDockSize] = useState(380);
  const scrollParentRef = useRef<HTMLDivElement>(null);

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
  // A linked span is read beside the first page: it may be on a page that is never loaded.
  const spanDetailQuery = useQuery({
    ...traceSpanDetailQueryOptions(tenant, viewer, traceId, selectedSpanId ?? ''),
    enabled: selectedSpanId !== null,
  });

  const allSpans = useMemo(() => spansQuery.data?.pages.flatMap((page) => page.items) ?? [], [spansQuery.data]);
  const allPagesLoaded = !spansQuery.hasNextPage;
  const { ordered, edges } = useMemo(() => buildSpanHierarchy(allSpans), [allSpans]);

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
  const bounds = traceStart && traceEnd ? { start: BigInt(traceStart), end: BigInt(traceEnd) } : null;
  const totalNs = bounds ? Math.max(1, Number(bounds.end - bounds.start)) : null;

  const virtualizer = useVirtualizer({
    count: ordered.length,
    getScrollElement: () => scrollParentRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 20,
  });

  function update(patch: Partial<TraceSearch>) {
    const { traceId: _path, ...search } = { ...selection, ...patch };
    void navigate({
      to: `${base}/observe/traces/${encodeURIComponent(traceId)}` as never,
      search: Object.fromEntries(Object.entries(search).filter(([, value]) => value !== undefined)) as never,
    });
  }

  function selectSpan(span: string | undefined) {
    update({
      span,
      log: undefined,
      ...(span === undefined && selection.logScope === 'span' ? { logScope: 'trace' as const } : {}),
    });
  }

  function startDockResize(event: ReactPointerEvent<HTMLDivElement>) {
    event.preventDefault();
    const startPos = dockMode === 'right' ? event.clientX : event.clientY;
    const startSize = dockSize;
    const onMove = (e: PointerEvent) => {
      const delta = startPos - (dockMode === 'right' ? e.clientX : e.clientY);
      setDockSize(Math.max(220, Math.min(720, startSize + delta)));
    };
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
  }

  // ponytail: the graph draws every loaded span; window it if traces past a few thousand spans need it.
  const graphLayout = useMemo(() => {
    const colStep = 280;
    const rowStep = 58;
    const positions = new Map<string, { x: number; y: number }>();
    let maxCol = 0;
    ordered.forEach((item, index) => {
      const col = Math.min(item.depth, 6);
      maxCol = Math.max(maxCol, col);
      positions.set(item.span.span_id, { x: 16 + col * colStep, y: 16 + index * rowStep });
    });
    return {
      nodeW: 240,
      nodeH: 44,
      width: Math.max(520, (maxCol + 1) * colStep + 48),
      height: Math.max(180, ordered.length * rowStep + 32),
      positions,
    };
  }, [ordered]);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <PageHeader
        eyebrow={`trace · ${traceId}`}
        title={fmtShortId(traceId)}
        description={
          allSpans.length > 0
            ? `${allSpans.length} spans loaded${spansQuery.hasNextPage ? ' (more available)' : ''}${totalNs === null ? '' : ` · ${fmtDuration(Math.round(totalNs / 1_000_000))}`}`
            : undefined
        }
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Link
              to={`${base}/observe` as never}
              search={(origin ? observeSearchFromOrigin(origin) : { tab: 'traces' }) as never}
              className="text-[12.5px] font-medium text-[var(--declare)] no-underline hover:underline"
            >
              {origin?.tab === 'spans' ? 'Back to Spans' : 'Back to Traces'}
            </Link>
            <ShareDialog
              tenantKey={tenant}
              buildTarget={() => ({
                route_kind: 'trace',
                trace_id: traceId,
                span_id: selection.span,
                view: selection.view,
                origin,
                log_scope: selection.logScope,
                log: selection.log,
              })}
            />
            <Button
              type="button"
              size="xs"
              onClick={() => setDockMode((m) => (m === 'right' ? 'bottom' : 'right'))}
            >
              Dock: {dockMode}
            </Button>
            {spansQuery.hasNextPage && (
              <Button
                type="button"
                size="xs"
                variant="primary"
                disabled={spansQuery.isFetchingNextPage}
                onClick={() => void spansQuery.fetchNextPage()}
              >
                {spansQuery.isFetchingNextPage ? 'Loading…' : 'Load more spans'}
              </Button>
            )}
          </div>
        }
      />

      <Tabs
        aria-label="Trace views"
        value={view}
        onChange={(next) => update({ view: next === 'waterfall' ? undefined : next })}
        className="px-6"
        tabs={[
          { id: 'waterfall', label: 'Waterfall' },
          { id: 'tree', label: 'Tree' },
          { id: 'graph', label: 'Graph' },
        ]}
      />

      <div
        className={cn(
          'flex min-h-0 flex-1',
          dockMode === 'bottom' ? 'flex-col' : 'flex-col lg:flex-row',
        )}
      >
        {/* Main trace visualization area */}
        <div className="min-h-0 min-w-0 flex-1 space-y-3 overflow-auto p-4">
          {spansQuery.error && allSpans.length > 0 && (
            <div className="grid gap-2">
              <ProblemNotice problem={readProblem(spansQuery.error)} />
              <div>
                <Button
                  type="button"
                  size="xs"
                  variant="primary"
                  disabled={spansQuery.isFetchingNextPage}
                  onClick={() => void spansQuery.fetchNextPage()}
                >
                  Retry load more
                </Button>
              </div>
            </div>
          )}

          {spansQuery.error && allSpans.length === 0 ? (
            <div className="grid gap-2">
              <ProblemNotice problem={readProblem(spansQuery.error)} />
              <div>
                <Button type="button" size="xs" onClick={() => void spansQuery.refetch()}>
                  Retry
                </Button>
              </div>
            </div>
          ) : spansQuery.isPending ? (
            <p role="status" className="m-0 text-[12.5px] text-[var(--muted)]">
              Loading trace spans…
            </p>
          ) : ordered.length === 0 ? (
            <EmptyState title="Trace not found" description="No spans recorded for this trace ID." />
          ) : view === 'graph' ? (
            <Section title={`Span graph (${ordered.length} nodes · ${edges.length} directed links)`}>
              <div className="overflow-auto">
                <div
                  className="relative"
                  style={{ width: graphLayout.width, height: graphLayout.height }}
                >
                  <svg
                    role="img"
                    aria-label="Directed span dependency graph"
                    width={graphLayout.width}
                    height={graphLayout.height}
                    className="pointer-events-none absolute inset-0"
                  >
                    <defs>
                      <marker
                        id="trace-arrow"
                        viewBox="0 0 10 10"
                        refX="8"
                        refY="5"
                        markerWidth="6"
                        markerHeight="6"
                        orient="auto-start-reverse"
                      >
                        <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--border)" />
                      </marker>
                      <marker
                        id="trace-arrow-cycle"
                        viewBox="0 0 10 10"
                        refX="8"
                        refY="5"
                        markerWidth="6"
                        markerHeight="6"
                        orient="auto-start-reverse"
                      >
                        <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--danger)" />
                      </marker>
                    </defs>
                    {edges.map((edge) => {
                      const src = graphLayout.positions.get(edge.source);
                      const dst = graphLayout.positions.get(edge.target);
                      if (!src || !dst) return null;
                      const x1 = src.x + graphLayout.nodeW;
                      const y1 = src.y + graphLayout.nodeH / 2;
                      const x2 = dst.x;
                      const y2 = dst.y + graphLayout.nodeH / 2;
                      const midX = (x1 + x2) / 2;
                      const d =
                        x2 >= x1
                          ? `M ${x1} ${y1} C ${midX} ${y1}, ${midX} ${y2}, ${x2} ${y2}`
                          : `M ${src.x + 12} ${y1} C ${src.x - 24} ${y1}, ${dst.x - 24} ${y2}, ${dst.x} ${y2}`;
                      return (
                        <path
                          key={`${edge.source}->${edge.target}`}
                          data-edge-source={edge.source}
                          data-edge-target={edge.target}
                          data-edge-cycle={edge.isCycle ? 'true' : 'false'}
                          d={d}
                          fill="none"
                          stroke={edge.isCycle ? 'var(--danger)' : 'var(--border)'}
                          strokeWidth={edge.isCycle ? 2 : 1.5}
                          strokeDasharray={edge.isCycle ? '4 2' : undefined}
                          markerEnd={edge.isCycle ? 'url(#trace-arrow-cycle)' : 'url(#trace-arrow)'}
                        />
                      );
                    })}
                  </svg>
                  {ordered.map((item) => {
                    const sp = item.span;
                    const pos = graphLayout.positions.get(sp.span_id);
                    if (!pos) return null;
                    const active = selectedSpanId === sp.span_id;
                    return (
                      <button
                        key={sp.span_id}
                        type="button"
                        data-span-id={sp.span_id}
                        data-matched={sp.matched ? 'true' : 'false'}
                        onClick={() => selectSpan(sp.span_id)}
                        style={{
                          position: 'absolute',
                          left: pos.x,
                          top: pos.y,
                          width: graphLayout.nodeW,
                          height: graphLayout.nodeH,
                        }}
                        className={cn(
                          'flex cursor-pointer items-center justify-between gap-2 rounded-[2px] border px-2.5 text-left text-[12px]',
                          active
                            ? 'border-[var(--declare)] bg-[var(--declare-soft)]'
                            : sp.matched
                              ? 'border-[var(--observe)] bg-[var(--surface)]'
                              : 'border-[var(--border)] bg-[var(--surface)] hover:bg-[var(--surface-hover)]',
                        )}
                      >
                        <span className="flex min-w-0 items-center gap-1.5 font-mono">
                          <SpanSemanticIcon span={sp} />
                          <span className="truncate font-semibold">{sp.name}</span>
                          {allPagesLoaded && item.hasMissingParent && <Badge tone="warn">orphan</Badge>}
                          {item.inCycle && <Badge tone="danger">cycle</Badge>}
                        </span>
                        <span className="shrink-0 font-mono text-[11px] text-[var(--muted)]">
                          {fmtDuration(Math.round(sp.duration_ms))}
                        </span>
                      </button>
                    );
                  })}
                </div>
              </div>
            </Section>
          ) : (
            <div
              ref={scrollParentRef}
              aria-label="Trace spans list"
              className="h-full max-h-[600px] overflow-auto rounded-[2px] border border-[var(--border)] bg-[var(--surface)]"
            >
              <div
                style={{
                  height: `${virtualizer.getTotalSize()}px`,
                  position: 'relative',
                  width: '100%',
                }}
              >
                {virtualizer.getVirtualItems().map((vRow) => {
                  const item = ordered[vRow.index];
                  const sp = item.span;
                  const active = selectedSpanId === sp.span_id;
                  const leftPct =
                    bounds && totalNs
                      ? Math.max(0, Math.min(99.5, (Number(BigInt(sp.start_time_unix_nano) - bounds.start) / totalNs) * 100))
                      : 0;
                  const widthPct = totalNs
                    ? Math.max(0.5, Math.min(100 - leftPct, (sp.duration_nano / totalNs) * 100))
                    : 0;
                  return (
                    <button
                      key={sp.span_id}
                      type="button"
                      data-span-id={sp.span_id}
                      data-matched={sp.matched ? 'true' : 'false'}
                      onClick={() => selectSpan(sp.span_id)}
                      style={{
                        position: 'absolute',
                        top: 0,
                        left: 0,
                        width: '100%',
                        height: `${vRow.size}px`,
                        transform: `translateY(${vRow.start}px)`,
                      }}
                      className={cn(
                        'grid cursor-pointer grid-cols-[minmax(200px,42%)_1fr_76px] items-center gap-2 border-0 border-b border-[var(--border-soft)] bg-transparent px-2 text-left text-[12px]',
                        active
                          ? 'bg-[var(--selected)]'
                          : sp.matched
                            ? 'bg-[var(--declare-soft)]/40 hover:bg-[var(--surface-hover)]'
                            : 'hover:bg-[var(--surface-hover)]',
                      )}
                    >
                      <span
                        className="flex min-w-0 items-center gap-1.5 truncate"
                        style={{ paddingLeft: `${Math.min(item.depth, 10) * 14}px` }}
                      >
                        <SpanSemanticIcon span={sp} />
                        <span
                          className={cn(
                            'h-2 w-2 shrink-0 rounded-full',
                            sp.status_code === 2 ? 'bg-[var(--danger)]' : 'bg-[var(--declare)]',
                          )}
                        />
                        <span className="truncate font-mono text-[11.5px] font-medium text-[var(--text)]">
                          {sp.name}
                        </span>
                        <span className="truncate text-[11px] text-[var(--muted)]">
                          {sp.service_name}
                        </span>
                        {allPagesLoaded && item.hasMissingParent && <Badge tone="warn">orphan</Badge>}
                        {item.inCycle && <Badge tone="danger">cycle</Badge>}
                      </span>
                      {view === 'waterfall' ? (
                        <span className="relative block h-3 w-full bg-[var(--bg)]">
                          <span
                            style={{ left: `${leftPct}%`, width: `${widthPct}%` }}
                            className={cn(
                              'absolute top-0.5 bottom-0.5 rounded-[1px]',
                              sp.status_code === 2 ? 'bg-[var(--danger)]' : 'bg-[var(--declare)]',
                            )}
                          />
                        </span>
                      ) : (
                        <span className="truncate font-mono text-[11px] text-[var(--muted)]">
                          parent: {sp.parent_span_id ? sp.parent_span_id.slice(-8) : 'root'}
                        </span>
                      )}
                      <span className="text-right font-mono text-[11px] tabular-nums text-[var(--muted)]">
                        {fmtDuration(Math.round(sp.duration_ms))}
                      </span>
                    </button>
                  );
                })}
              </div>
            </div>
          )}
        </div>

        {/* Resizable handle for inspector dock */}
        <div
          role="separator"
          tabIndex={0}
          aria-label="Resize span inspector"
          aria-orientation={dockMode === 'right' ? 'vertical' : 'horizontal'}
          aria-valuenow={dockSize}
          aria-valuemin={220}
          aria-valuemax={720}
          onPointerDown={startDockResize}
          onKeyDown={(e) => {
            if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
              e.preventDefault();
              setDockSize((s) => Math.min(720, s + 24));
            } else if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
              e.preventDefault();
              setDockSize((s) => Math.max(220, s - 24));
            }
          }}
          className={cn(
            'shrink-0 bg-[var(--border)] transition-colors hover:bg-[var(--declare)] focus-visible:bg-[var(--declare)]',
            dockMode === 'bottom' ? 'h-1.5 w-full cursor-row-resize' : 'hidden w-1.5 cursor-col-resize lg:block',
          )}
        />

        {/* Inspector dock (selected span detail + correlated trace/span logs) */}
        <aside
          aria-label="Span inspector"
          style={dockMode === 'bottom' ? { height: `${dockSize}px` } : { width: `${dockSize}px` }}
          className={cn(
            'shrink-0 overflow-y-auto border-[var(--border)] bg-[var(--surface)] p-4',
            dockMode === 'bottom' ? 'border-t' : 'w-full border-t lg:border-t-0 lg:border-l',
          )}
        >
          <div className="mb-3 flex items-center justify-between gap-2">
            <Tabs
              aria-label="Inspector tabs"
              value={selection.logScope ? 'logs' : 'span'}
              onChange={(next) =>
                update({
                  logScope: next === 'span' ? undefined : selectedSpanId ? 'span' : 'trace',
                  log: undefined,
                })
              }
              tabs={[
                { id: 'span', label: 'Span detail' },
                { id: 'logs', label: 'Correlated logs' },
              ]}
            />
            {selectedSpanId && (
              <Button type="button" size="xs" variant="ghost" onClick={() => selectSpan(undefined)}>
                Clear
              </Button>
            )}
          </div>

          {selection.logScope ? (
            <CorrelatedLogs
              tenant={tenant}
              viewer={viewer}
              timeZone={timeZone}
              selection={selection}
              traceRange={traceStart && traceEnd ? unixNanoRange(traceStart, traceEnd) : null}
              onUpdate={update}
            />
          ) : !selectedSpanId ? (
            <p className="m-0 text-[12.5px] text-[var(--muted)]">
              Select any span to inspect its exact attributes, events, and links.
            </p>
          ) : (
            <ReadState query={spanDetailQuery} loading="Loading span detail…">
              {({ summary, attributes, events, links }) => (
                <div className="grid gap-3">
                  <KeyValueList
                    items={[
                      { label: 'Name', value: summary.name },
                      { label: 'Span ID', value: summary.span_id, mono: true },
                      { label: 'Parent ID', value: summary.parent_span_id ?? 'root', mono: true },
                      { label: 'Service', value: summary.service_name ?? '—' },
                      {
                        label: 'Status',
                        value: summary.status_code === 2 ? 'ERROR' : summary.status_code === 1 ? 'OK' : 'UNSET',
                      },
                      { label: 'Duration', value: fmtDuration(Math.round(summary.duration_ms)), mono: true },
                      { label: 'Start', value: fmtTimestamp(summary.start_time, timeZone), mono: true },
                    ]}
                  />
                  <JsonBlock title="Attributes" value={attributes} />
                  <JsonBlock title="Events" value={events} />
                  <JsonBlock title="Links" value={links} />
                </div>
              )}
            </ReadState>
          )}
        </aside>
      </div>
    </div>
  );
}

function JsonBlock({ title, value }: { readonly title: string; readonly value: unknown }) {
  return (
    <div>
      <h3 className="m-0 mb-1 text-[11.5px] font-semibold uppercase text-[var(--muted)]">{title}</h3>
      <pre className="m-0 max-h-[220px] overflow-auto rounded-[2px] border border-[var(--border-soft)] bg-[var(--bg)] p-2 font-mono text-[11.5px]">
        {JSON.stringify(value ?? null, null, 2)}
      </pre>
    </div>
  );
}

/** Logs recorded inside the exact bounds of the selected span or the whole trace. Nothing is read until those are known. */
function CorrelatedLogs({
  tenant,
  viewer,
  timeZone,
  selection,
  traceRange,
  onUpdate,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly timeZone: TimeZoneMode;
  readonly selection: TraceSelection;
  readonly traceRange: UtcRange | null;
  readonly onUpdate: (patch: Partial<TraceSearch>) => void;
}) {
  const { traceId, span, log } = selection;
  const bySpan = selection.logScope === 'span' && span !== undefined;
  const spanDetail = useQuery({
    ...traceSpanDetailQueryOptions(tenant, viewer, traceId, span ?? ''),
    enabled: bySpan,
  });
  const summary = spanDetail.data?.summary;
  const range = bySpan
    ? summary
      ? unixNanoRange(summary.start_time_unix_nano, summary.end_time_unix_nano)
      : null
    : traceRange;
  const logs = useQuery({
    ...observeLogsSearchQueryOptions(tenant, viewer, {
      from: range?.from ?? '',
      to: range?.to ?? '',
      filters: { trace_id: traceId, ...(bySpan ? { span_id: span } : {}) },
      limit: 50,
    }),
    enabled: range !== null,
  });
  const detail = useQuery({
    ...observeLogDetailQueryOptions(tenant, viewer, log ?? { row_id: '', timestamp: '' }),
    enabled: log !== undefined,
  });

  return (
    <div className="grid gap-3">
      {span !== undefined && (
        <div className="flex items-center gap-1.5 text-[11.5px]">
          <Button
            type="button"
            size="xs"
            variant={bySpan ? 'primary' : 'default'}
            onClick={() => onUpdate({ logScope: 'span', log: undefined })}
          >
            Selected span
          </Button>
          <Button
            type="button"
            size="xs"
            variant={bySpan ? 'default' : 'primary'}
            onClick={() => onUpdate({ logScope: 'trace', log: undefined })}
          >
            Whole trace
          </Button>
        </div>
      )}
      {bySpan && spanDetail.error ? (
        <ProblemNotice problem={readProblem(spanDetail.error)} />
      ) : (
        <ReadState query={logs} loading="Loading correlated logs…">
          {(page) =>
            page.items.length === 0 ? (
              <EmptyState title="No correlated logs" className="py-6" />
            ) : (
              <>
                {page.next_cursor && (
                  <p className="m-0 text-[11.5px] text-[var(--muted)]">
                    Showing the first {page.items.length} logs.
                  </p>
                )}
                <ul className="m-0 grid list-none gap-2 p-0">
                  {page.items.map((row) => (
                    <li key={row.row_id}>
                      <button
                        type="button"
                        aria-pressed={log?.row_id === row.row_id}
                        onClick={() =>
                          onUpdate({
                            log: log?.row_id === row.row_id ? undefined : { row_id: row.row_id, timestamp: row.timestamp },
                          })
                        }
                        className={cn(
                          'block w-full cursor-pointer rounded-[2px] border border-[var(--border-soft)] p-2 text-left text-[12px] text-[var(--text)]',
                          log?.row_id === row.row_id ? 'bg-[var(--selected)]' : 'bg-[var(--bg)]',
                        )}
                      >
                        <span className="flex items-center justify-between gap-2">
                          <Badge tone={row.severity_text === 'ERROR' ? 'danger' : 'neutral'}>
                            {row.severity_text ?? 'UNSET'}
                          </Badge>
                          <span className="font-mono text-[11px] text-[var(--muted)]">
                            {fmtTimestamp(row.timestamp, timeZone)}
                          </span>
                        </span>
                        <span className="mt-1 block font-mono text-[11.5px] break-all">{row.body ?? '—'}</span>
                      </button>
                    </li>
                  ))}
                </ul>
              </>
            )
          }
        </ReadState>
      )}
      {log && (
        <ReadState query={detail} loading="Loading full record…">
          {(record) => (
            <>
              <JsonBlock title="Log attributes" value={record.attributes} />
              <JsonBlock title="Resource attributes" value={record.resource_attributes} />
            </>
          )}
        </ReadState>
      )}
    </div>
  );
}
