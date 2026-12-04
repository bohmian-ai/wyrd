import { useState, useMemo } from 'react';
import { spanTree, type TraceWaterfallProps, type RecordDetailProps } from 'wyrd-ai-ui/loaders';
import { fmtDuration } from 'wyrd-ai-ui/format';
import { Search } from 'lucide-react';
import { SERIES_CSS_VARS } from '~/lib/chartTheme';
import { cn } from './ui/primitives';
import { LiveRecordDetail, type AncestorHop } from './RecordDetail';

interface LiveTraceWaterfallProps {
  waterfall: TraceWaterfallProps;
  record?: RecordDetailProps;
  selectedSpanId?: string;
  onSelectSpan: (spanId: string) => void;
  onFilterAction?: (action: 'include' | 'exclude' | 'logs' | 'trace', value: string) => void;
}

const axisText = (ms: number) => (ms > 0 && ms < 1000 ? `${Math.round(ms)}ms` : `${Number((ms / 1000).toFixed(2))}s`);

/**
 * Researched Logfire + Langfuse + OpsML horizontal-split Trace Waterfall & Span Detail:
 * - Desktop: Left Waterfall (resizable, default 56%) | 6px draggable splitter | Right Span Detail (44%)
 * - End-capped parent bars (`|———|`), solid leaf bars (`min-width: 2px`), child-count toggle badges (`▾ 5` / `▸ 5`, red if error in subtree)
 * - Vertical hover crosshair tracking pointer across timeline + faint time-tick gridlines
 * - View mode toggle (`Waterfall` | `Tree` compact mode) + inline search + `Errors only` + `Expand all`
 */
export function LiveTraceWaterfall({
  waterfall,
  record,
  selectedSpanId,
  onSelectSpan,
  onFilterAction,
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
  const [splitPct, setSplitPct] = useState<number>(56);
  const [hoverPct, setHoverPct] = useState<number | null>(null);

  const activeSpanId = selectedSpanId ?? waterfall.input.spanId ?? spans[0]?.spanId;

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

  const isOpen = (span: (typeof spans)[number]) =>
    opened ? opened.has(span.spanId) : span.depth === 0 || selectedAncestors.has(span.spanId);

  const allOpen = spans.every((s) => s.children === 0 || isOpen(s));

  const erring = useMemo(() => {
    const parents = new Map(spans.map((s) => [s.spanId, s.depth === 0 ? null : s.parentId]));
    const keep = new Set<string>();
    for (const s of spans.filter((x) => x.error)) {
      for (let id: string | null | undefined = s.spanId; id && !keep.has(id); id = parents.get(id)) {
        keep.add(id);
      }
    }
    return keep;
  }, [spans]);

  const slowestChildId = useMemo(() => {
    let best: (typeof spans)[number] | undefined;
    for (const s of spans) {
      if (s.depth > 0 && (!best || s.durationMs > best.durationMs)) best = s;
    }
    return best?.spanId;
  }, [spans]);

  const visible = useMemo(() => {
    const q = spanQuery.trim().toLowerCase();
    if (q) {
      return spans.filter((s) => s.name.toLowerCase().includes(q) || (s.service ?? '').toLowerCase().includes(q));
    }
    const shown: typeof spans = [];
    let closedAt = Infinity;
    for (const s of spans) {
      if (!errorsOnly && s.depth > closedAt) continue;
      closedAt = isOpen(s) ? Infinity : s.depth;
      if (!errorsOnly || erring.has(s.spanId)) shown.push(s);
    }
    return shown;
  }, [spans, opened, errorsOnly, selectedAncestors, erring, spanQuery]);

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

  const startSplitDrag = (e: React.PointerEvent<HTMLDivElement>) => {
    const container = e.currentTarget.parentElement;
    if (!container) return;
    const rect = container.getBoundingClientRect();
    const onMove = (ev: PointerEvent) => {
      const pct = ((ev.clientX - rect.left) / rect.width) * 100;
      setSplitPct(Math.max(36, Math.min(72, Math.round(pct))));
    };
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
  };

  if (waterfall.result.state !== 'populated') {
    return (
      <div className="py-8 text-center font-mono text-[12px] text-[var(--muted)]">
        {waterfall.result.state === 'empty'
          ? waterfall.result.reason
          : waterfall.result.state === 'loading'
            ? `Loading trace ${waterfall.input.traceId}…`
            : waterfall.result.problem.title}
      </div>
    );
  }

  return (
    <div className="flex h-full min-h-[540px] min-w-0 flex-col gap-3 lg:flex-row lg:gap-0">
      {/* Left Pane: Waterfall / Tree */}
      <div
        className="flex min-w-0 flex-col lg:pr-3"
        style={{ flex: `0 0 ${splitPct}%` }}
      >
        {/* Toolbar */}
        <div className="flex flex-wrap items-center gap-1.5 border-b border-[var(--border-soft)] pb-2">
          <div className="flex h-[26px] min-w-[140px] flex-1 items-center gap-1.5 rounded-[2px] border border-[var(--border)] bg-[var(--bg)] px-2">
            <Search className="h-3 w-3 shrink-0 text-[var(--muted)]" />
            <input
              value={spanQuery}
              onChange={(e) => setSpanQuery(e.target.value)}
              placeholder="Filter spans…"
              className="min-w-0 flex-1 border-0 bg-transparent text-[12px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
            />
          </div>
          <span className="inline-flex">
            {(['waterfall', 'tree'] as const).map((m) => (
              <button
                key={m}
                type="button"
                onClick={() => setViewMode(m)}
                className={cn(
                  'h-[26px] border px-2 text-[11.5px] capitalize cursor-pointer first:rounded-l-[2px] last:rounded-r-[2px] last:-ml-px',
                  viewMode === m
                    ? 'z-10 border-[var(--selected-border)] bg-[var(--selected)] font-medium text-[var(--text)]'
                    : 'border-[var(--border)] bg-[var(--surface)] text-[var(--muted)]'
                )}
              >
                {m}
              </button>
            ))}
          </span>
          <button
            type="button"
            aria-pressed={allOpen}
            onClick={() => setOpened(allOpen ? new Set() : new Set(spans.map((s) => s.spanId)))}
            className={cn(
              'h-[26px] rounded-[2px] border px-2 text-[11.5px] cursor-pointer',
              allOpen
                ? 'border-[var(--declare)] text-[var(--declare)] bg-[var(--surface)]'
                : 'border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]'
            )}
          >
            {allOpen ? 'Collapse' : 'Expand all'}
          </button>
          <button
            type="button"
            aria-pressed={errorsOnly}
            disabled={erring.size === 0}
            onClick={() => setErrorsOnly((e) => !e)}
            className={cn(
              'h-[26px] rounded-[2px] border px-2 text-[11.5px] cursor-pointer disabled:opacity-45 disabled:cursor-default',
              errorsOnly
                ? 'border-[var(--danger)] bg-[var(--danger-soft)] text-[var(--danger)]'
                : 'border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]'
            )}
          >
            Errors only
          </button>
        </div>

        {/* Services key */}
        <ul className="m-0 flex flex-wrap gap-x-3 gap-y-1 py-1.5 list-none font-mono text-[11px] text-[var(--muted)]">
          {services.map((svc) => (
            <li key={svc ?? '∅'} className="inline-flex items-center">
              <i className="mr-1.5 inline-block h-2 w-2 rounded-[1px]" style={{ background: serviceColor(svc) }} />
              {svc ?? '∅'}
            </li>
          ))}
          {spans.some((s) => s.error) && (
            <li className="inline-flex items-center text-[var(--danger)]">
              <i className="mr-1.5 inline-block h-2 w-2 rounded-[1px] bg-[var(--danger)]" />
              ✕ error
            </li>
          )}
        </ul>

        {/* Waterfall / Tree Table */}
        <div className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--bg)]">
          {/* Axis Header */}
          <div
            aria-hidden="true"
            className="grid h-6 shrink-0 items-center gap-2 border-b border-[var(--border)] bg-[var(--surface-2)]/50 px-2 font-mono text-[10.5px] text-[var(--muted)]"
            style={{
              gridTemplateColumns:
                viewMode === 'waterfall' ? 'minmax(170px, 44%) minmax(90px, 1fr) 56px' : 'minmax(0, 1fr) 72px',
            }}
          >
            <span>SPAN ({visible.length}/{spans.length})</span>
            {viewMode === 'waterfall' && (
              <span className="relative h-full">
                {ticks.map((at, idx) => (
                  <span
                    key={idx}
                    className={cn(
                      'absolute top-1 whitespace-nowrap',
                      idx === 0 ? '' : idx === ticks.length - 1 ? '-translate-x-full' : '-translate-x-1/2'
                    )}
                    style={{ left: `${total > 0 ? (at / total) * 100 : 0}%` }}
                  >
                    {axisText(at)}
                  </span>
                ))}
                {hoverPct !== null && (
                  <span
                    className="absolute top-0.5 -translate-x-1/2 rounded-[2px] bg-[var(--declare)] px-1 font-mono text-[9.5px] text-[var(--declare-ink)]"
                    style={{ left: `${hoverPct}%` }}
                  >
                    {axisText((hoverPct / 100) * total)}
                  </span>
                )}
              </span>
            )}
            <span className="text-right">DUR</span>
          </div>

          {/* Span Rows */}
          <ol role="tree" className="m-0 min-h-0 flex-1 list-none overflow-y-auto p-0">
            {visible.map((span) => {
              const open = isOpen(span);
              const selected = span.spanId === activeSpanId;
              const subtreeErr = erring.has(span.spanId);
              const color = span.error ? 'var(--danger)' : serviceColor(span.service);
              const leftPct = total > 0 ? (span.startMs / total) * 100 : 0;
              const widthPct = total > 0 ? Math.max(0.8, (span.durationMs / total) * 100) : 100;
              const isExpandedParent = span.children > 0 && open && !spanQuery;

              return (
                <li
                  key={span.spanId}
                  role="treeitem"
                  aria-selected={selected}
                  className={cn(
                    'grid h-[28px] items-center gap-2 border-b border-[var(--border-soft)]/60 border-l-2 px-2 font-mono text-[12px] transition-colors last:border-b-0',
                    selected
                      ? 'border-l-[var(--declare)] bg-[var(--declare-soft)]'
                      : 'border-l-transparent hover:bg-[var(--surface-hover)]'
                  )}
                  style={{
                    gridTemplateColumns:
                      viewMode === 'waterfall' ? 'minmax(170px, 44%) minmax(90px, 1fr) 56px' : 'minmax(0, 1fr) 72px',
                  }}
                >
                  {/* Tree Cell */}
                  <span className="flex h-full min-w-0 items-center whitespace-nowrap">
                    {Array.from({ length: span.depth }).map((_, lvl) => (
                      <span key={lvl} className="w-[12px] flex-none self-stretch border-l border-[var(--border)]/60" />
                    ))}
                    {span.children > 0 && !spanQuery ? (
                      <button
                        type="button"
                        onClick={() => toggle(span.spanId)}
                        className={cn(
                          'mr-1.5 inline-flex h-[16px] flex-none items-center rounded-[2px] border px-1 font-mono text-[10px] leading-none cursor-pointer',
                          subtreeErr
                            ? 'border-[var(--danger)]/50 bg-[var(--danger-soft)] text-[var(--danger)]'
                            : 'border-[var(--border)] bg-[var(--surface-2)] text-[var(--muted)] hover:text-[var(--text)]'
                        )}
                      >
                        {open ? `▾ ${span.children}` : `▸ ${span.children}`}
                      </button>
                    ) : (
                      <span
                        aria-hidden="true"
                        className="mr-1.5 inline-block h-1.5 w-1.5 flex-none rotate-45"
                        style={{ background: color }}
                      />
                    )}
                    <button
                      type="button"
                      title={`${span.name} (${span.service ?? '∅'})`}
                      onClick={() => onSelectSpan(span.spanId)}
                      className={cn(
                        'min-w-0 truncate border-0 bg-transparent p-0 text-left font-mono text-[12px] cursor-pointer',
                        span.error ? 'text-[var(--danger)]' : 'text-[var(--text)]',
                        selected && 'font-semibold'
                      )}
                    >
                      {span.error && <span className="mr-1">✕</span>}
                      {span.name}
                    </button>
                    {span.spanId === slowestChildId && !span.error && (
                      <span title="Longest child span" className="ml-1 flex-none text-[10px] text-[var(--warn)]">
                        ▲
                      </span>
                    )}
                  </span>

                  {/* Timeline Cell (Logfire end-capped parent bars |———| + OpsML vertical hover crosshair) */}
                  {viewMode === 'waterfall' && (
                    <span
                      className="relative flex h-full items-center"
                      onPointerMove={(e) => {
                        const rect = e.currentTarget.getBoundingClientRect();
                        if (rect.width > 0) setHoverPct(Math.max(0, Math.min(100, ((e.clientX - rect.left) / rect.width) * 100)));
                      }}
                      onPointerLeave={() => setHoverPct(null)}
                    >
                      {ticks.map((at, idx) => (
                        <span
                          key={idx}
                          aria-hidden="true"
                          className="pointer-events-none absolute top-0 bottom-0 border-l border-[var(--border-soft)]/70"
                          style={{ left: `${total > 0 ? (at / total) * 100 : 0}%` }}
                        />
                      ))}
                      {hoverPct !== null && (
                        <span
                          aria-hidden="true"
                          className="pointer-events-none absolute top-0 bottom-0 z-10 border-l border-[var(--declare)]/50"
                          style={{ left: `${hoverPct}%` }}
                        />
                      )}
                      {isExpandedParent ? (
                        /* End-capped parent bracket |———| */
                        <span
                          className="relative flex h-[10px] items-center"
                          style={{ left: `${leftPct}%`, width: `${widthPct}%` }}
                        >
                          <span className="h-[10px] w-[2px] shrink-0" style={{ background: color }} />
                          <span className="h-[3px] flex-1" style={{ background: color }} />
                          <span className="h-[10px] w-[2px] shrink-0" style={{ background: color }} />
                        </span>
                      ) : (
                        /* Solid leaf / collapsed span bar */
                        <span
                          className="relative h-[9px] min-w-[2px] rounded-[1px]"
                          style={{ left: `${leftPct}%`, width: `${widthPct}%`, background: color }}
                        />
                      )}
                    </span>
                  )}

                  {/* Duration */}
                  <span
                    className={cn(
                      'text-right font-mono text-[11px] tabular-nums',
                      span.error ? 'text-[var(--danger)]' : 'text-[var(--muted)]'
                    )}
                  >
                    {fmtDuration(Math.round(span.durationMs))}
                  </span>
                </li>
              );
            })}
          </ol>
        </div>
      </div>

      {/* Draggable Vertical Splitter (Desktop) */}
      <div
        role="separator"
        aria-orientation="vertical"
        aria-label="Resize waterfall and span detail"
        onPointerDown={startSplitDrag}
        className="hidden w-[6px] shrink-0 cursor-col-resize items-center justify-center hover:bg-[var(--declare)]/25 lg:flex"
      >
        <span className="h-8 w-[2px] rounded bg-[var(--border)]" />
      </div>

      {/* Right Pane: Span Detail */}
      <div className="min-w-0 flex-1 overflow-hidden border-t border-[var(--border)] pt-3 lg:border-t-0 lg:border-l lg:border-[var(--border)] lg:pt-0 lg:pl-3">
        {record ? (
          <LiveRecordDetail
            record={record}
            ancestors={ancestorHops}
            onSelectSpan={onSelectSpan}
            onFilterAction={onFilterAction}
          />
        ) : (
          <p className="py-8 text-center font-mono text-[12px] text-[var(--muted)]">Select a span to inspect.</p>
        )}
      </div>
    </div>
  );
}
