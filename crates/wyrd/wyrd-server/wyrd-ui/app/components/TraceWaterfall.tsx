import { useMemo, useRef, useState, type ReactNode } from 'react';
import { spanTree, type RecordDetailProps, type TraceWaterfallProps } from 'wyrd-ai-ui/loaders';
import { fmtDuration } from 'wyrd-ai-ui/format';
import { Search } from 'lucide-react';
import { SERIES_CSS_VARS } from '~/lib/chartTheme';
import { cn } from './ui/primitives';
import { LiveRecordDetail, type AncestorHop } from './RecordDetail';

interface LiveTraceWaterfallProps {
  waterfall: TraceWaterfallProps;
  /** The selected span's record; absent while its first read is in flight. */
  record?: RecordDetailProps;
  /** The shown record belongs to the previously selected span. */
  pending?: boolean;
  selectedSpanId?: string;
  onSelectSpan: (spanId: string) => void;
  /** Clear the selected span; given, the toolbar offers it while a span is selected. */
  onClearSpan?: () => void;
  onFilterAction?: (action: 'include' | 'exclude' | 'logs' | 'trace', value: string) => void;
  /** The detail pane of a host whose spans have no record to read; it replaces the record. */
  detail?: ReactNode;
  /** Select the first span when none is chosen; a host that shows the trace's own facts instead passes false. */
  selectFirst?: boolean;
}

type Span = ReturnType<typeof spanTree>[number];

const INDENT = 14;
// The last column is room for the duration that follows a bar ending at the right edge.
const COLUMNS = 'minmax(180px, 40%) minmax(140px, 1fr) 52px';
const GRID = 'grid items-center gap-2 px-3';
const TOOL = 'h-[26px] rounded-[2px] border px-2 text-[11.5px] cursor-pointer';
const LINE = 'absolute bg-[var(--border)]';

const axisText = (ms: number) => (ms > 0 && ms < 1000 ? `${Math.round(ms)}ms` : `${Number((ms / 1000).toFixed(2))}s`);

/**
 * For each row of a pre-order list, whether a later sibling exists at each depth level:
 * `guides[i][l]` is true when a row at depth `l + 1` follows row `i` before any row at depth `l` or
 * shallower. A level draws its vertical guide only while that holds, so a guide stops at the last sibling.
 */
export function siblingGuides(depths: readonly number[]): boolean[][] {
  const guides: boolean[][] = new Array(depths.length);
  const open: boolean[] = [];
  for (let i = depths.length - 1; i >= 0; i--) {
    const depth = depths[i];
    guides[i] = Array.from({ length: depth }, (_, level) => open[level + 1] === true);
    open.length = depth + 1;
    open[depth] = true;
  }
  return guides;
}

/** A row's tree connectors: continuing verticals at ancestor levels, then `├─` or `└─` at its own. */
function Connectors({ guides }: { guides: readonly boolean[] }) {
  return (
    <>
      {guides.map((continues, level) => {
        const own = level === guides.length - 1;
        return (
          <span key={level} aria-hidden="true" className="relative flex-none self-stretch" style={{ width: INDENT }}>
            {own ? (
              <>
                <i className={cn(LINE, 'top-0 left-[6px] w-px', continues ? 'h-full' : 'h-1/2')} />
                <i className={cn(LINE, 'top-1/2 left-[6px] h-px w-[7px]')} />
              </>
            ) : (
              continues && <i className={cn(LINE, 'top-0 left-[6px] h-full w-px')} />
            )}
          </span>
        );
      })}
    </>
  );
}

/**
 * A trace as two panes under one toolbar: its spans as a waterfall or a tree, and the selected
 * span's record. Each pane has one scroller; the panes are divided by a single draggable rule.
 */
export function LiveTraceWaterfall({
  waterfall,
  record,
  pending = false,
  selectedSpanId,
  onSelectSpan,
  onClearSpan,
  onFilterAction,
  detail,
  selectFirst = true,
}: LiveTraceWaterfallProps) {
  const spans = useMemo(
    () => (waterfall.result.state === 'populated' ? spanTree(waterfall.result.data) : []),
    [waterfall]
  );
  const total = useMemo(() => Math.max(0, ...spans.map((s) => s.startMs + s.durationMs)), [spans]);
  const services = useMemo(() => [...new Set(spans.map((s) => s.service ?? null))], [spans]);
  const serviceColor = (svc: string | null | undefined) =>
    SERIES_CSS_VARS[services.indexOf(svc ?? null) % SERIES_CSS_VARS.length];

  const [opened, setOpened] = useState<ReadonlySet<string> | undefined>(undefined);
  const [errorsOnly, setErrorsOnly] = useState(false);
  const [spanQuery, setSpanQuery] = useState('');
  const [viewMode, setViewMode] = useState<'waterfall' | 'tree'>('waterfall');
  /** The span detail pane's width in CSS px; the rule between the panes drags it. */
  const [paneWidth, setPaneWidth] = useState(384);
  const timeline = useRef<HTMLSpanElement>(null);
  const crosshair = useRef<HTMLElement>(null);
  const crossLabel = useRef<HTMLSpanElement>(null);

  // The host's selection is the only one: the span a trace was first read with never returns once cleared.
  const activeSpanId = selectedSpanId ?? (selectFirst ? spans[0]?.spanId : undefined);
  /** Each span's service, so a row names its service only where it changes from its parent's. */
  const serviceOf = useMemo(() => new Map(spans.map((s) => [s.spanId, s.service])), [spans]);

  const { selectedAncestors, ancestorHops } = useMemo(() => {
    const byId = new Map(spans.map((s) => [s.spanId, s]));
    const set = new Set<string>();
    const hops: AncestorHop[] = [];
    let cur = byId.get(activeSpanId ?? '')?.parentId;
    while (cur && !set.has(cur)) {
      set.add(cur);
      const node = byId.get(cur);
      if (node) hops.unshift({ spanId: node.spanId, name: node.name });
      cur = node?.depth === 0 ? null : node?.parentId;
    }
    return { selectedAncestors: set, ancestorHops: hops };
  }, [spans, activeSpanId]);

  const isOpen = (span: Span) =>
    opened ? opened.has(span.spanId) : span.depth === 0 || selectedAncestors.has(span.spanId);
  const allOpen = spans.every((s) => s.children === 0 || isOpen(s));

  const erring = useMemo(() => {
    const parents = new Map(spans.map((s) => [s.spanId, s.depth === 0 ? null : s.parentId]));
    const keep = new Set<string>();
    for (const s of spans.filter((x) => x.error)) {
      for (let id: string | null | undefined = s.spanId; id && !keep.has(id); id = parents.get(id)) keep.add(id);
    }
    return keep;
  }, [spans]);

  const query = spanQuery.trim().toLowerCase();
  const visible = useMemo(() => {
    if (query) return spans.filter((s) => s.name.toLowerCase().includes(query) || (s.service ?? '').toLowerCase().includes(query));
    const shown: Span[] = [];
    let closedAt = Infinity;
    for (const s of spans) {
      if (!errorsOnly && s.depth > closedAt) continue;
      closedAt = isOpen(s) ? Infinity : s.depth;
      if (!errorsOnly || erring.has(s.spanId)) shown.push(s);
    }
    return shown;
  }, [spans, opened, errorsOnly, selectedAncestors, erring, query]);
  // A search result is a flat list of matches: it has no siblings to connect.
  const guides = useMemo(() => (query ? visible.map(() => []) : siblingGuides(visible.map((s) => s.depth))), [visible, query]);

  const toggle = (spanId: string) => {
    const next = new Set(opened ?? spans.filter(isOpen).map((s) => s.spanId));
    if (!next.delete(spanId)) next.add(spanId);
    setOpened(next);
  };

  const ticks = useMemo(() => {
    if (total <= 0) return [];
    const rough = total / 4;
    const power = 10 ** Math.floor(Math.log10(Math.max(1, rough)));
    const step = ([1, 2, 5, 10].find((m) => m * power >= rough) ?? 10) * power;
    const marks: number[] = [];
    for (let at = 0; at < total * 0.9; at += step) marks.push(at);
    return [...marks, total];
  }, [total]);
  const pct = (ms: number) => (total > 0 ? (ms / total) * 100 : 0);

  // The crosshair follows the pointer through refs, so a move never re-renders the rows.
  const moveCrosshair = (event: React.PointerEvent) => {
    const rect = timeline.current?.getBoundingClientRect();
    if (!rect || !crosshair.current || !crossLabel.current) return;
    const at = rect.width > 0 ? (event.clientX - rect.left) / rect.width : -1;
    const inside = at >= 0 && at <= 1;
    crosshair.current.style.display = crossLabel.current.style.display = inside ? 'block' : 'none';
    if (!inside) return;
    crosshair.current.style.left = crossLabel.current.style.left = `${at * 100}%`;
    crossLabel.current.textContent = axisText(at * total);
  };
  const hideCrosshair = () => {
    if (crosshair.current) crosshair.current.style.display = 'none';
    if (crossLabel.current) crossLabel.current.style.display = 'none';
  };

  const startSplitDrag = (e: React.PointerEvent<HTMLDivElement>) => {
    const rect = e.currentTarget.parentElement?.getBoundingClientRect();
    if (!rect) return;
    const onMove = (ev: PointerEvent) => setPaneWidth(Math.max(300, Math.min(Math.round(rect.width * 0.64), Math.round(rect.right - ev.clientX))));
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
  };

  if (waterfall.result.state !== 'populated') {
    return (
      <div className="px-4 py-8 text-center font-mono text-[12px] text-[var(--muted)]">
        {waterfall.result.state === 'empty'
          ? waterfall.result.reason
          : waterfall.result.state === 'loading'
            ? `Loading trace ${waterfall.input.traceId}…`
            : waterfall.result.problem.title}
      </div>
    );
  }

  const lead = (span: Span, index: number) => {
    const open = isOpen(span);
    return (
      <>
        <Connectors guides={guides[index]} />
        {span.children > 0 && !query ? (
          <button
            type="button"
            aria-expanded={open}
            aria-label={`${open ? 'Collapse' : 'Expand'} ${span.name}`}
            onClick={(event) => {
              event.stopPropagation();
              toggle(span.spanId);
            }}
            className={cn(
              'mr-1.5 inline-flex h-[16px] flex-none items-center rounded-[2px] border px-1 font-mono text-[10px] leading-none cursor-pointer',
              erring.has(span.spanId)
                ? 'border-[var(--danger)]/50 bg-[var(--danger-soft)] text-[var(--danger-text)]'
                : 'border-[var(--border)] bg-[var(--surface-2)] text-[var(--muted)] hover:text-[var(--text)]'
            )}
          >
            {open ? `▾ ${span.children}` : `▸ ${span.children}`}
          </button>
        ) : (
          <span
            aria-hidden="true"
            className="mr-1.5 inline-block h-2 w-2 flex-none rounded-full"
            style={{ background: span.error ? 'var(--danger)' : serviceColor(span.service) }}
          />
        )}
      </>
    );
  };
  const rowTone = (selected: boolean) =>
    cn(
      'border-l-2 cursor-pointer',
      selected ? 'border-l-[var(--declare)] bg-[var(--declare-soft)]' : 'border-l-transparent hover:bg-[var(--surface-hover)]'
    );
  const rowProps = (span: Span) => ({
    role: 'treeitem' as const,
    'aria-selected': span.spanId === activeSpanId,
    tabIndex: 0,
    onClick: () => onSelectSpan(span.spanId),
    onKeyDown: (event: React.KeyboardEvent) => event.key === 'Enter' && onSelectSpan(span.spanId),
  });

  return (
    <>
      {/* Toolbar band */}
      <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-[var(--border)] px-4 py-2">
        <div className="flex h-[26px] w-[220px] items-center gap-1.5 rounded-[2px] border border-[var(--border)] px-2">
          <Search className="h-3 w-3 shrink-0 text-[var(--muted)]" />
          <input
            value={spanQuery}
            onChange={(e) => setSpanQuery(e.target.value)}
            placeholder="Filter spans…"
            aria-label="Filter spans"
            className="min-w-0 flex-1 border-0 bg-transparent text-[12px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
          />
        </div>
        <span className="inline-flex" role="group" aria-label="View">
          {(['waterfall', 'tree'] as const).map((mode) => (
            <button
              key={mode}
              type="button"
              aria-pressed={viewMode === mode}
              onClick={() => setViewMode(mode)}
              className={cn(
                TOOL,
                'capitalize not-first:-ml-px',
                viewMode === mode
                  ? 'z-10 border-[var(--selected-border)] bg-[var(--selected)] font-medium text-[var(--text)]'
                  : 'border-[var(--border)] bg-[var(--surface)] text-[var(--muted)]'
              )}
            >
              {mode}
            </button>
          ))}
        </span>
        {onClearSpan && selectedSpanId && (
          <button
            type="button"
            onClick={onClearSpan}
            className={cn(TOOL, 'border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]')}
          >
            Clear selection
          </button>
        )}
        <button
          type="button"
          aria-pressed={allOpen}
          onClick={() => setOpened(allOpen ? new Set() : new Set(spans.map((s) => s.spanId)))}
          className={cn(TOOL, 'border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]')}
        >
          {allOpen ? 'Collapse all' : 'Expand all'}
        </button>
        <button
          type="button"
          aria-pressed={errorsOnly}
          disabled={erring.size === 0}
          onClick={() => setErrorsOnly((e) => !e)}
          className={cn(
            TOOL,
            'disabled:cursor-default disabled:opacity-45',
            errorsOnly
              ? 'border-[var(--danger)] bg-[var(--danger-soft)] text-[var(--danger-text)]'
              : 'border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]'
          )}
        >
          Errors only
        </button>
        <span className="font-mono text-[11px] text-[var(--muted)]">
          {visible.length}/{spans.length} spans
        </span>
        <ul className="m-0 ml-auto flex list-none flex-wrap gap-x-3 gap-y-1 p-0 font-mono text-[11px] text-[var(--muted)]">
          {services.map((svc) => (
            <li key={svc ?? '∅'} className="inline-flex items-center">
              <i className="mr-1.5 inline-block h-2 w-2 rounded-full" style={{ background: serviceColor(svc) }} />
              {svc ?? '∅'}
            </li>
          ))}
        </ul>
      </div>

      {/* Split band */}
      <div className="flex min-h-0 flex-1 flex-col lg:flex-row">
        <div className="min-h-0 min-w-0 flex-1 overflow-auto">
          {viewMode === 'waterfall' ? (
            <div
              className="relative min-w-[620px] font-mono text-[12px]"
              onPointerMove={moveCrosshair}
              onPointerLeave={hideCrosshair}
            >
              {/* Sticky time axis */}
              <div
                className={cn(GRID, 'sticky top-0 z-20 h-7 border-b border-[var(--border)] bg-[var(--surface)] text-[10.5px] uppercase tracking-[0.06em] text-[var(--muted)]')}
                style={{ gridTemplateColumns: COLUMNS }}
              >
                <span>Name</span>
                <span className="relative h-full normal-case tracking-normal">
                  {ticks.map((at, idx) => (
                    <span
                      key={idx}
                      className={cn(
                        'absolute top-1.5 whitespace-nowrap',
                        idx === 0 ? '' : idx === ticks.length - 1 ? '-translate-x-full' : '-translate-x-1/2'
                      )}
                      style={{ left: `${pct(at)}%` }}
                    >
                      {axisText(at)}
                    </span>
                  ))}
                  <span
                    ref={crossLabel}
                    className="absolute top-1 hidden -translate-x-1/2 rounded-[2px] bg-[var(--declare-fill)] px-1 text-[10px] text-[var(--declare-ink)]"
                  />
                </span>
                <span />
              </div>

              {/* Gridlines and crosshair: one layer on the row grid, under the bars */}
              <div aria-hidden="true" className={cn(GRID, 'pointer-events-none absolute inset-0 z-[1]')} style={{ gridTemplateColumns: COLUMNS }}>
                <span ref={timeline} className="relative col-start-2 h-full">
                  {ticks.map((at, idx) => (
                    <i key={idx} className="absolute top-0 bottom-0 w-px bg-[var(--border-soft)]" style={{ left: `${pct(at)}%` }} />
                  ))}
                  <i ref={crosshair} className="absolute top-0 bottom-0 hidden w-px bg-[var(--declare)]" />
                </span>
              </div>

              <ol role="tree" aria-label="Spans" className="m-0 list-none p-0">
                {visible.map((span, index) => {
                  const selected = span.spanId === activeSpanId;
                  const color = span.error ? 'var(--danger)' : serviceColor(span.service);
                  const bar = { left: `${pct(span.startMs)}%`, width: `${Math.max(0, pct(span.durationMs))}%` };
                  const parentService = span.depth === 0 || !span.parentId ? undefined : serviceOf.get(span.parentId);
                  const named = span.service && (span.depth === 0 || parentService !== span.service);
                  return (
                    <li
                      key={span.spanId}
                      {...rowProps(span)}
                      className={cn(GRID, 'h-[26px]', rowTone(selected))}
                      style={{ gridTemplateColumns: COLUMNS }}
                    >
                      <span className="flex h-full min-w-0 items-center whitespace-nowrap">
                        {lead(span, index)}
                        <span
                          title={span.name}
                          className={cn('min-w-0 truncate', span.error && 'text-[var(--danger-text)]', selected && 'font-semibold')}
                        >
                          {span.name}
                        </span>
                        {named && (
                          <span className="ml-1.5 min-w-0 flex-none truncate font-sans text-[11px] text-[var(--muted)]" title={span.service ?? undefined}>
                            {span.service}
                          </span>
                        )}
                      </span>
                      <span className="relative z-[2] h-full">
                        <span className="absolute top-1/2 flex -translate-y-1/2 items-center" style={bar}>
                          {span.children > 0 && isOpen(span) && !query ? (
                            /* An open parent: end-capped |———| */
                            <span className="flex h-[10px] w-full min-w-[5px] items-center">
                              <i className="h-full w-[2px] flex-none" style={{ background: color }} />
                              <i className="h-[3px] flex-1" style={{ background: color }} />
                              <i className="h-full w-[2px] flex-none" style={{ background: color }} />
                            </span>
                          ) : (
                            <span
                              className={cn('w-full min-w-[2px] rounded-[1px]', span.children === 0 ? 'h-[12px]' : 'h-[9px]')}
                              style={{ background: color }}
                            />
                          )}
                          <span
                            className={cn(
                              'absolute left-full ml-1.5 text-[11px] whitespace-nowrap tabular-nums',
                              span.error ? 'text-[var(--danger-text)]' : 'text-[var(--muted)]'
                            )}
                          >
                            {fmtDuration(Math.round(span.durationMs))}
                          </span>
                        </span>
                      </span>
                      <span />
                    </li>
                  );
                })}
              </ol>
            </div>
          ) : (
            <ol role="tree" aria-label="Spans" className="m-0 list-none p-0">
              {visible.map((span, index) => {
                const selected = span.spanId === activeSpanId;
                return (
                  <li key={span.spanId} {...rowProps(span)} className={cn('flex h-11 items-center px-3', rowTone(selected))}>
                    {lead(span, index)}
                    <span className="flex min-w-0 flex-1 flex-col justify-center gap-0.5">
                      <span className="flex min-w-0 items-center gap-2">
                        <span
                          title={span.name}
                          className={cn('min-w-0 truncate font-mono text-[12.5px]', span.error && 'text-[var(--danger-text)]', selected && 'font-semibold')}
                        >
                          {span.name}
                        </span>
                        {span.error && (
                          <span className="flex-none rounded-[2px] border border-[var(--danger)]/50 bg-[var(--danger-soft)] px-1 font-mono text-[10px] text-[var(--danger-text)]">
                            ERROR
                          </span>
                        )}
                      </span>
                      <span className="truncate font-mono text-[11px] text-[var(--muted)]">
                        {fmtDuration(Math.round(span.durationMs))}
                        {span.service ? ` · ${span.service}` : ''}
                        {span.children > 0 ? ` · ${span.children} ${span.children === 1 ? 'child' : 'children'}` : ''}
                      </span>
                    </span>
                  </li>
                );
              })}
            </ol>
          )}
        </div>

        {/* One rule divides the panes; its wider hit area drags the split. */}
        <div
          role="separator"
          aria-orientation="vertical"
          aria-label="Resize waterfall and span detail"
          onPointerDown={startSplitDrag}
          className="relative h-px w-full flex-none bg-[var(--border)] lg:h-auto lg:w-px lg:cursor-col-resize lg:after:absolute lg:after:inset-y-0 lg:after:-inset-x-[3px] lg:after:content-['']"
        />

        <div
          className={cn('min-h-0 min-w-0 flex-none overflow-y-auto bg-[var(--nav-surface)] transition-opacity max-lg:w-full!', pending && 'opacity-60')}
          style={{ width: paneWidth }}
          aria-busy={pending || undefined}
        >
          {detail !== undefined ? (
            detail
          ) : record ? (
            <LiveRecordDetail record={record} ancestors={ancestorHops} onSelectSpan={onSelectSpan} onFilterAction={onFilterAction} />
          ) : (
            <p className="m-0 px-4 py-8 text-center font-mono text-[12px] text-[var(--muted)]">
              {pending ? 'Loading span…' : 'Select a span to inspect.'}
            </p>
          )}
        </div>
      </div>
    </>
  );
}
