import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent, type ReactNode } from 'react';
import { spanTree, type RecordDetailProps, type TraceWaterfallProps, type WaterfallSpan } from 'wyrd-ai-ui/loaders';
import { fmtDuration } from 'wyrd-ai-ui/format';
import { PanelBottom, PanelRight, Search } from 'lucide-react';
import { SERIES_CSS_VARS } from '~/lib/chartTheme';
import { cn } from './ui/primitives';
import { LiveRecordDetail, type AncestorHop, type ThreadLinks } from './RecordDetail';
import { TraceGraph } from './trace/TraceGraph';

export type { ThreadLinks } from './RecordDetail';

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
  /** The host's destinations for the record's recorded relationships; without them the record shows no Thread. */
  links?: ThreadLinks;
  /** The host's view, when it keeps one; without it the component keeps its own, starting at the waterfall. */
  view?: TraceView;
  /** Told the view the reader switched to, so the host can keep it and name that view's own shortcuts. */
  onViewChange?: (view: TraceView) => void;
}

/** How the spans are drawn; each view has its own keyboard shortcuts. */
export type TraceView = (typeof VIEWS)[number];

type Span = WaterfallSpan;
/** One visible row: a span, or a run of repeated sibling calls shown as one. */
type Row =
  | { readonly kind: 'span'; readonly key: string; readonly depth: number; readonly span: Span; readonly run?: number }
  | { readonly kind: 'group'; readonly key: string; readonly depth: number; readonly members: readonly Span[] };

/** A row's height in CSS px; connectors meet at its middle. */
const ROW = 26;
const INDENT = 14;
/** Consecutive siblings with one name and Service that collapse into a single row. */
const GROUP_MIN = 5;
/** The smallest inspector, and the smallest span pane beside it, in CSS px. */
const MIN_PANE = 240;
const STEP = 16;
const COLUMNS = 'minmax(180px, 40%) minmax(140px, 1fr)';
const GRID = 'grid items-center gap-2 pl-3 pr-14';
const TOOL = 'h-[26px] rounded-[2px] border px-2 text-[11.5px] cursor-pointer';
const LINE = 'absolute bg-[var(--border)]';
const VIEWS = ['waterfall', 'tree', 'graph'] as const;

const axisText = (ms: number) => (ms > 0 && ms < 1000 ? `${Math.round(ms)}ms` : `${Number((ms / 1000).toFixed(2))}s`);
/** A recorded time as stored, to the nanosecond; never rounded to the visible window. */
const exactMs = (ms: number) => `${Number(ms.toFixed(6))}ms`;
const clamp = (value: number, low: number, high: number) => Math.min(Math.max(value, low), Math.max(low, high));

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
function Connectors({ guides, mid }: { guides: readonly boolean[]; mid: number }) {
  return (
    <>
      {guides.map((continues, level) => {
        const own = level === guides.length - 1;
        return (
          <span key={level} aria-hidden="true" className="relative flex-none self-stretch" style={{ width: INDENT }}>
            {own ? (
              <>
                <i className={cn(LINE, 'top-0 left-[6px] w-px')} style={{ height: continues ? '100%' : mid }} />
                <i data-elbow className={cn(LINE, 'left-[6px] h-px w-[7px]')} style={{ top: mid }} />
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

/** The name with each case-insensitive occurrence of the search marked. */
function Marked({ text, query }: { text: string; query: string }) {
  if (!query) return <>{text}</>;
  const parts: ReactNode[] = [];
  const lower = text.toLowerCase();
  let from = 0;
  for (let at = lower.indexOf(query); at >= 0; at = lower.indexOf(query, from)) {
    parts.push(text.slice(from, at), <mark key={at} className="rounded-[1px] bg-[var(--declare-soft)] text-inherit">{text.slice(at, at + query.length)}</mark>);
    from = at + query.length;
  }
  parts.push(text.slice(from));
  return <>{parts}</>;
}

/**
 * A trace as two panes under one toolbar: its spans as a waterfall, a tree or a graph, and the
 * inspector. The inspector docks right or below and keeps its size across selections; one rule
 * between the panes resizes it by pointer or keyboard.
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
  links,
  view,
  onViewChange,
}: LiveTraceWaterfallProps) {
  const spans = useMemo(
    () => (waterfall.result.state === 'populated' ? spanTree(waterfall.result.data) : []),
    [waterfall]
  );
  const total = useMemo(() => Math.max(0, ...spans.map((s) => s.startMs + s.durationMs)), [spans]);
  const services = useMemo(() => [...new Set(spans.map((s) => s.service ?? null))], [spans]);
  const serviceColor = useCallback(
    (svc: string | null | undefined) => SERIES_CSS_VARS[services.indexOf(svc ?? null) % SERIES_CSS_VARS.length],
    [services]
  );

  const [opened, setOpened] = useState<ReadonlySet<string> | undefined>(undefined);
  /** Repeated-call runs the reader expanded, by their first member. */
  const [groupsOpen, setGroupsOpen] = useState<ReadonlySet<string>>(new Set());
  const [errorsOnly, setErrorsOnly] = useState(false);
  const [spanQuery, setSpanQuery] = useState('');
  const [ownView, setViewMode] = useState<TraceView>('waterfall');
  const viewMode = view ?? ownView;
  /** The reader's dock; until they choose, the inspector docks below when the two panes cannot sit side by side. */
  const [dockChoice, setDock] = useState<'right' | 'below'>();
  /** The inspector's requested width when docked right and height when docked below, in CSS px; shown clamped to the split's live size. */
  const [paneSize, setPaneSize] = useState({ width: 384, height: 320 });
  /** The split band's live size; absent until measured, or where layout reports none. */
  const [room, setRoom] = useState<{ width: number; height: number }>();
  /** The waterfall's visible interval, in ms from the trace start; absent shows the whole trace. */
  const [zoom, setZoom] = useState<{ from: number; to: number } | undefined>(undefined);
  const [brush, setBrush] = useState<{ from: number; to: number } | undefined>(undefined);
  const [hovered, setHovered] = useState<string | undefined>(undefined);
  const [focusKey, setFocusKey] = useState<string | undefined>(undefined);
  const split = useRef<HTMLDivElement>(null);
  const timeline = useRef<HTMLSpanElement>(null);
  const crosshair = useRef<HTMLElement>(null);
  const crossLabel = useRef<HTMLSpanElement>(null);
  const rowElements = useRef(new Map<string, HTMLElement>());
  const focusNext = useRef<string | undefined>(undefined);

  // The host's selection is the only one: the span a trace was first read with never returns once cleared.
  const activeSpanId = selectedSpanId ?? (selectFirst ? spans[0]?.spanId : undefined);

  const { byId, kids } = useMemo(() => {
    const kids = new Map<string | null, Span[]>();
    for (const s of spans) {
      const key = s.depth === 0 ? null : s.parentId;
      kids.set(key, [...(kids.get(key) ?? []), s]);
    }
    return { byId: new Map(spans.map((s) => [s.spanId, s])), kids };
  }, [spans]);
  const parentOf = (s: Span) => (s.depth === 0 ? undefined : byId.get(s.parentId ?? ''));
  const childCount = (s: Span) => kids.get(s.spanId)?.length ?? 0;

  /** The ancestors of each span in `ids`, walked once per span and stopped at any span already seen. */
  const ancestorsOf = (ids: Iterable<string>) => {
    const found = new Set<string>();
    for (const id of ids) {
      for (let at = byId.get(id); at; ) {
        const up = parentOf(at);
        if (!up || found.has(up.spanId)) break;
        found.add(up.spanId);
        at = up;
      }
    }
    return found;
  };

  const { selectedAncestors, ancestorHops } = useMemo(() => {
    const set = ancestorsOf(activeSpanId ? [activeSpanId] : []);
    const hops: AncestorHop[] = [];
    for (let at = byId.get(activeSpanId ?? ''); at; at = parentOf(at)) {
      const up = parentOf(at);
      if (!up || hops.some((h) => h.spanId === up.spanId)) break;
      hops.unshift({ spanId: up.spanId, name: up.name });
    }
    return { selectedAncestors: set, ancestorHops: hops };
  }, [byId, activeSpanId]);
  /** A newly selected span, from any view, opens its path; every other fold stays as the reader left it. */
  const [revealed, setRevealed] = useState(activeSpanId);
  if (revealed !== activeSpanId) {
    setRevealed(activeSpanId);
    if (opened && [...selectedAncestors].some((id) => !opened.has(id))) setOpened(new Set([...opened, ...selectedAncestors]));
  }

  const query = spanQuery.trim().toLowerCase();
  const { matches, matchAncestors } = useMemo(() => {
    const matches = new Set(
      query ? spans.filter((s) => s.name.toLowerCase().includes(query) || (s.service ?? '').toLowerCase().includes(query)).map((s) => s.spanId) : []
    );
    return { matches, matchAncestors: ancestorsOf(matches) };
  }, [spans, query, byId]);

  const erring = useMemo(() => ancestorsOf(spans.filter((s) => s.error).map((s) => s.spanId)), [spans, byId]);
  const isErring = (s: Span) => s.error || erring.has(s.spanId);
  /** Errors only keeps erring spans, and the selected span with its path, so a selection made in any view stays visible. */
  const keptByErrors = (s: Span) => isErring(s) || s.spanId === activeSpanId || selectedAncestors.has(s.spanId);

  /** Open as the reader left it; a search only opens the path to its matches until it is cleared. */
  const manuallyOpen = (s: Span) => (opened ? opened.has(s.spanId) : s.depth === 0 || selectedAncestors.has(s.spanId));
  const isOpen = (s: Span) => matchAncestors.has(s.spanId) || manuallyOpen(s);
  const runOpen = (run: readonly Span[]) =>
    groupsOpen.has(run[0].spanId) ||
    run.some((m) => matches.has(m.spanId) || matchAncestors.has(m.spanId) || m.spanId === activeSpanId || selectedAncestors.has(m.spanId));

  const rows = useMemo(() => {
    const out: Row[] = [];
    const walk = (key: string | null, depth: number) => {
      const list = kids.get(key) ?? [];
      for (let i = 0; i < list.length; ) {
        let end = i + 1;
        // Roots share one list, so orphans group only under the same recorded parent.
        while (end < list.length && list[end].name === list[i].name && list[end].service === list[i].service && list[end].parentId === list[i].parentId) end++;
        const run = list.slice(i, end);
        i = end;
        if (run.length >= GROUP_MIN && !runOpen(run)) {
          if (!errorsOnly || run.some(isErring)) out.push({ kind: 'group', key: `group:${run[0].spanId}`, depth, members: run });
          continue;
        }
        // The first member of a run the reader expanded carries the control that folds it again.
        const folds = run.length >= GROUP_MIN && groupsOpen.has(run[0].spanId) ? run.length : undefined;
        for (const span of run) {
          if (errorsOnly && !keptByErrors(span)) continue;
          out.push({ kind: 'span', key: span.spanId, depth, span, run: span === run[0] ? folds : undefined });
          if (errorsOnly || isOpen(span)) walk(span.spanId, depth + 1);
        }
      }
    };
    walk(null, 0);
    return out;
  }, [kids, opened, groupsOpen, errorsOnly, selectedAncestors, matches, matchAncestors, erring, activeSpanId]);
  const guides = useMemo(() => siblingGuides(rows.map((r) => r.depth)), [rows]);
  const allOpen = spans.every((s) => childCount(s) === 0 || isOpen(s));

  const toggle = (span: Span) => {
    const next = new Set(opened ?? spans.filter(manuallyOpen).map((s) => s.spanId));
    if (!next.delete(span.spanId)) next.add(span.spanId);
    setOpened(next);
  };
  const toggleGroup = (first: string) =>
    setGroupsOpen((now) => {
      const next = new Set(now);
      if (!next.delete(first)) next.add(first);
      return next;
    });

  /* The visible interval: the whole trace, or the minimap's brush. */
  const from = zoom?.from ?? 0;
  const to = zoom?.to ?? total;
  const span = to - from;
  const ticks = useMemo(() => {
    if (span <= 0) return [];
    const rough = span / 4;
    const power = 10 ** Math.floor(Math.log10(Math.max(1, rough)));
    const step = ([1, 2, 5, 10].find((m) => m * power >= rough) ?? 10) * power;
    const marks: number[] = [];
    for (let at = 0; at < span * 0.9; at += step) marks.push(from + at);
    return [...marks, to];
  }, [from, to, span]);
  const pct = (ms: number) => (span > 0 ? ((ms - from) / span) * 100 : 0);
  /** A span's bar within the visible interval, or undefined when it lies outside; a span with duration that only touches an edge lies outside. */
  const clip = (s: Span) => {
    const end = s.startMs + s.durationMs;
    if (s.durationMs > 0 ? end <= from || s.startMs >= to : end < from || s.startMs > to) return undefined;
    const left = pct(Math.max(s.startMs, from));
    return { left, right: pct(Math.min(end, to)) };
  };
  /** A clipped bar's position; its 2px minimum grows away from the nearer edge, so it never leaves the plot. */
  const place = (at: { left: number; right: number }) => ({
    ...(at.left > 50 ? { right: `${100 - at.right}%` } : { left: `${at.left}%` }),
    width: `${at.right - at.left}%`,
    minWidth: 2,
  });

  // The crosshair follows the pointer through refs, so a move never re-renders the rows.
  const moveCrosshair = (event: PointerEvent) => {
    const rect = timeline.current?.getBoundingClientRect();
    if (!rect || !crosshair.current || !crossLabel.current) return;
    const at = rect.width > 0 ? (event.clientX - rect.left) / rect.width : -1;
    const inside = at >= 0 && at <= 1;
    crosshair.current.style.display = crossLabel.current.style.display = inside ? 'block' : 'none';
    if (!inside) return;
    crosshair.current.style.left = crossLabel.current.style.left = `${at * 100}%`;
    crossLabel.current.textContent = axisText(from + at * span);
  };
  const hideCrosshair = () => {
    if (crosshair.current) crosshair.current.style.display = 'none';
    if (crossLabel.current) crossLabel.current.style.display = 'none';
  };

  /* The minimap always shows the whole trace; dragging across it zooms the waterfall to that interval. */
  const minimapAt = (event: PointerEvent<HTMLDivElement>) => {
    const rect = event.currentTarget.getBoundingClientRect();
    return rect.width > 0 ? clamp((event.clientX - rect.left) / rect.width, 0, 1) * total : 0;
  };
  const brushStart = (event: PointerEvent<HTMLDivElement>) => {
    event.currentTarget.setPointerCapture?.(event.pointerId);
    const at = minimapAt(event);
    setBrush({ from: at, to: at });
  };
  const brushMove = (event: PointerEvent<HTMLDivElement>) => {
    const at = minimapAt(event);
    setBrush((now) => now && { ...now, to: at });
  };
  const brushEnd = (event: PointerEvent<HTMLDivElement>) => {
    if (!brush) return;
    const at = minimapAt(event);
    const [low, high] = [Math.min(brush.from, at), Math.max(brush.from, at)];
    setBrush(undefined);
    if (high - low > total / 1000) setZoom({ from: low, to: high });
  };

  /* The split's live size: measured on mount and whenever it changes, so a narrow window never hands the inspector the whole band. */
  const populated = waterfall.result.state === 'populated';
  useLayoutEffect(() => {
    const element = split.current;
    if (!element) return;
    const measure = () => {
      const { width, height } = element.getBoundingClientRect();
      setRoom((now) => (width > 0 && height > 0 ? (now?.width === width && now.height === height ? now : { width, height }) : undefined));
    };
    measure();
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, [populated]);
  const dock = dockChoice ?? (room && room.width < MIN_PANE * 2 ? 'below' : 'right');

  /* The inspector's size on the axis it is docked along, clamped to the live band so the span pane keeps its minimum, or half the band when it is narrower. */
  const axis = dock === 'right' ? 'width' : 'height';
  const fit = (next: number) => {
    const length = room?.[axis];
    return Math.round(length ? clamp(next, Math.min(MIN_PANE, length / 2), length - MIN_PANE) : Math.max(next, MIN_PANE));
  };
  const size = fit(paneSize[axis]);
  const resize = (next: number) => setPaneSize((now) => ({ ...now, [axis]: fit(next) }));
  const startSplitDrag = (event: PointerEvent<HTMLDivElement>) => {
    const rect = split.current?.getBoundingClientRect();
    if (!rect) return;
    const onMove = (ev: globalThis.PointerEvent) => resize(axis === 'width' ? rect.right - ev.clientX : rect.bottom - ev.clientY);
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    event.preventDefault();
  };
  const splitKey = (event: KeyboardEvent) => {
    const grow = axis === 'width' ? { ArrowLeft: STEP, ArrowRight: -STEP } : { ArrowUp: STEP, ArrowDown: -STEP };
    const delta = grow[event.key as keyof typeof grow];
    if (delta === undefined) return;
    event.preventDefault();
    resize(size + delta);
  };

  /* Roving focus: one row is tabbable; arrow keys move it in visible order, Enter selects. */
  const focused = rows.some((r) => r.key === focusKey) ? focusKey : (rows.find((r) => r.key === activeSpanId) ?? rows[0])?.key;
  useEffect(() => {
    if (focusNext.current === undefined) return;
    rowElements.current.get(focusNext.current)?.focus();
    focusNext.current = undefined;
  });
  const moveFocus = (key: string | undefined) => {
    if (key === undefined) return;
    focusNext.current = key;
    setFocusKey(key);
  };
  /** Expand a folded run and move focus to its first member, which takes the run's place. */
  const expandGroup = (members: readonly Span[]) => {
    toggleGroup(members[0].spanId);
    moveFocus(members[0].spanId);
  };
  const rowKey = (event: KeyboardEvent, index: number) => {
    const current = rows[index];
    const next = rows[index + 1];
    const enters = next !== undefined && next.depth > current.depth;
    const parent = () => rows.slice(0, index).findLast((r) => r.depth < current.depth)?.key;
    const act: Record<string, () => void> = {
      ArrowDown: () => moveFocus(next?.key),
      ArrowUp: () => moveFocus(rows[index - 1]?.key),
      ArrowRight: () => {
        if (current.kind === 'group') expandGroup(current.members);
        else if (childCount(current.span) > 0 && !isOpen(current.span)) toggle(current.span);
        else if (enters) moveFocus(next.key);
      },
      ArrowLeft: () => {
        if (current.kind === 'span' && enters && manuallyOpen(current.span)) toggle(current.span);
        else moveFocus(parent());
      },
      Enter: () => (current.kind === 'span' ? onSelectSpan(current.span.spanId) : expandGroup(current.members)),
    };
    if (!act[event.key]) return;
    event.preventDefault();
    act[event.key]();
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

  const parentService = (s: Span) => parentOf(s)?.service;
  const named = (s: Span) => Boolean(s.service) && (s.depth === 0 || parentService(s) !== s.service);
  const counter = (label: string, open: boolean, count: ReactNode, onToggle: () => void, danger = false) => (
    <button
      type="button"
      tabIndex={-1}
      aria-label={label}
      onClick={(event) => {
        event.stopPropagation();
        onToggle();
      }}
      className={cn(
        'mr-1.5 inline-flex h-[16px] flex-none items-center rounded-[2px] border px-1 font-mono text-[10px] leading-none cursor-pointer',
        danger
          ? 'border-[var(--danger)]/50 bg-[var(--danger-soft)] text-[var(--danger-text)]'
          : 'border-[var(--border)] bg-[var(--surface-2)] text-[var(--muted)] hover:text-[var(--text)]'
      )}
    >
      {open ? '▾' : '▸'} {count}
    </button>
  );
  /** A row's connectors and its fold control or Service dot; `mid` is the row's vertical middle in px. */
  const lead = (item: Row, index: number, mid: number) => {
    if (item.kind === 'group') {
      const first = item.members[0];
      return (
        <>
          <Connectors guides={guides[index]} mid={mid} />
          {counter(`Expand ${item.members.length} ${first.name}`, false, `×${item.members.length}`, () => toggleGroup(first.spanId), item.members.some(isErring))}
        </>
      );
    }
    const s = item.span;
    const open = isOpen(s);
    return (
      <>
        <Connectors guides={guides[index]} mid={mid} />
        {item.run !== undefined && counter(`Collapse ${item.run} ${s.name}`, true, `×${item.run}`, () => toggleGroup(s.spanId))}
        {childCount(s) > 0 ? (
          counter(`${open ? 'Collapse' : 'Expand'} ${s.name}`, open, childCount(s), () => toggle(s), erring.has(s.spanId))
        ) : (
          <span
            aria-hidden="true"
            className="mr-1.5 inline-block h-2 w-2 flex-none rounded-full"
            style={{ background: s.error ? 'var(--danger)' : serviceColor(s.service) }}
          />
        )}
      </>
    );
  };
  const rowProps = (item: Row, index: number) => {
    const s = item.kind === 'span' ? item.span : undefined;
    return {
      role: 'treeitem' as const,
      ref: (el: HTMLElement | null) => void (el ? rowElements.current.set(item.key, el) : rowElements.current.delete(item.key)),
      'aria-level': item.depth + 1,
      'aria-selected': s ? s.spanId === activeSpanId : false,
      'aria-expanded': item.kind === 'group' ? false : s && childCount(s) > 0 ? isOpen(s) : undefined,
      'data-span': s?.spanId,
      'data-group': item.kind === 'group' ? '' : undefined,
      'data-members': item.kind === 'group' ? item.members.map((m) => m.spanId).join(' ') : undefined,
      'data-match': s && matches.has(s.spanId) ? '' : undefined,
      tabIndex: item.key === focused ? 0 : -1,
      onClick: () => {
        setFocusKey(item.key);
        if (item.kind === 'span') onSelectSpan(item.span.spanId);
        else toggleGroup(item.members[0].spanId);
      },
      onKeyDown: (event: KeyboardEvent) => rowKey(event, index),
    };
  };
  const rowTone = (selected: boolean) =>
    cn(
      'border-l-2 cursor-pointer outline-none focus-visible:bg-[var(--surface-hover)] focus-visible:shadow-[inset_0_0_0_1px_var(--declare)]',
      selected ? 'border-l-[var(--declare)] bg-[var(--declare-soft)]' : 'border-l-transparent hover:bg-[var(--surface-hover)]'
    );
  /** A row's name, and its Service where it changes or where only the Service matched the search, marked where it matches. */
  const nameOf = (item: Row, selected: boolean) => {
    const s = item.kind === 'span' ? item.span : item.members[0];
    const serviceMatched = matches.has(s.spanId) && !s.name.toLowerCase().includes(query);
    return (
      <>
        <span title={s.name} className={cn('min-w-0 truncate', s.error && 'text-[var(--danger-text)]', selected && 'font-semibold')}>
          <Marked text={s.name} query={query} />
        </span>
        {s.service && (named(s) || serviceMatched) && (
          <span data-service className="ml-1.5 min-w-0 flex-none truncate font-sans text-[11px] text-[var(--muted)]" title={s.service}>
            <Marked text={s.service} query={query} />
          </span>
        )}
      </>
    );
  };

  const barOf = (s: Span, color: string, parent: boolean) => {
    const at = clip(s);
    if (!at) return null;
    const style = place(at);
    /** The tooltip follows the drawn bar, never the empty timeline around it. */
    const hover = { onPointerEnter: () => setHovered(s.spanId), onPointerLeave: () => setHovered(undefined) };
    const inward = at.right > 88;
    return (
      <>
        {parent ? (
          /* An open parent: end-capped |———| */
          <span data-bar {...hover} className="absolute top-1/2 flex h-[10px] -translate-y-1/2 items-center" style={style}>
            <i className="h-full w-[2px] flex-none" style={{ background: color }} />
            <i className="h-[3px] flex-1" style={{ background: color }} />
            <i className="h-full w-[2px] flex-none" style={{ background: color }} />
          </span>
        ) : (
          <span
            data-bar
            {...hover}
            className="absolute top-1/2 -translate-y-1/2 rounded-[1px]"
            style={{ ...style, height: childCount(s) === 0 ? 12 : 9, background: color }}
          />
        )}
        {/* Near the right edge the label sits inside the bar's end on an opaque surface, above the bar, so the bar never strikes through it; the bar beneath keeps its hover. */}
        <span
          data-duration
          data-flip={inward ? 'inward' : 'outward'}
          className={cn(
            'absolute text-[11px] whitespace-nowrap tabular-nums',
            inward ? 'pointer-events-none top-1/2 z-[1] -translate-y-1/2 rounded-[2px] bg-[var(--surface)] px-1 leading-[16px]' : 'top-0',
            s.error ? 'text-[var(--danger-text)]' : 'text-[var(--muted)]'
          )}
          style={inward ? { right: `${100 - at.right}%`, marginRight: 4 } : { lineHeight: `${ROW}px`, left: `${at.right}%`, marginLeft: 6 }}
        >
          {fmtDuration(Math.round(s.durationMs))}
        </span>
        {hovered === s.spanId && (
          <span
            role="tooltip"
            className="absolute bottom-full z-30 mb-0.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] whitespace-nowrap text-[var(--text)]"
            style={{ left: `${Math.min(at.left, 70)}%` }}
          >
            {s.name} · start {exactMs(s.startMs)} · end {exactMs(s.startMs + s.durationMs)} · {exactMs(s.durationMs)}
          </span>
        )}
      </>
    );
  };

  const interval = brush ?? zoom;
  const brushed = interval && { low: Math.min(interval.from, interval.to), high: Math.max(interval.from, interval.to) };
  const waterfallView = (
    <div
      role="region"
      aria-label="Waterfall"
      className="relative min-w-[620px] font-mono text-[12px]"
      onPointerMove={moveCrosshair}
      onPointerLeave={hideCrosshair}
    >
      {/* Minimap: the whole trace, and the brushed interval */}
      <div className={cn(GRID, 'h-[34px] border-b border-[var(--border-soft)]')} style={{ gridTemplateColumns: COLUMNS }}>
        <span className="flex items-center gap-2 font-sans text-[11px] text-[var(--muted)]">
          {zoom && (
            <button
              type="button"
              onClick={() => setZoom(undefined)}
              className={cn(TOOL, 'h-[22px] border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]')}
            >
              Reset zoom
            </button>
          )}
        </span>
        <div
          aria-label="Trace overview"
          title="Drag to zoom"
          className="relative h-full cursor-crosshair touch-none border-l border-[var(--border-soft)]"
          onPointerDown={brushStart}
          onPointerMove={brushMove}
          onPointerUp={brushEnd}
        >
          {spans.map((s, i) => (
            <s
              key={s.spanId}
              data-mini
              aria-hidden="true"
              className="absolute h-[2px] rounded-[1px]"
              style={{
                left: `${total > 0 ? (s.startMs / total) * 100 : 0}%`,
                width: `${total > 0 ? (s.durationMs / total) * 100 : 0}%`,
                minWidth: 1,
                top: 3 + (i * 26) / Math.max(1, spans.length),
                background: s.error ? 'var(--danger)' : serviceColor(s.service),
              }}
            />
          ))}
          {brushed && total > 0 && (
            <i
              aria-hidden="true"
              className="absolute top-0.5 bottom-0.5 rounded-[2px] border border-[var(--declare)] bg-[var(--declare-soft)]/40"
              style={{ left: `${(brushed.low / total) * 100}%`, width: `${((brushed.high - brushed.low) / total) * 100}%` }}
            />
          )}
        </div>
      </div>

      {/* Sticky time axis */}
      <div
        data-axis
        className={cn(GRID, 'sticky top-0 z-20 h-7 border-b border-[var(--border)] bg-[var(--surface)] text-[10.5px] text-[var(--muted)]')}
        style={{ gridTemplateColumns: COLUMNS }}
      >
        <span className="font-sans text-[11.5px]">Name</span>
        <span className="relative h-full">
          {ticks.map((at, idx) => (
            <span
              key={idx}
              data-tick
              className={cn('absolute top-1.5 whitespace-nowrap', idx === 0 ? '' : idx === ticks.length - 1 ? '-translate-x-full' : '-translate-x-1/2')}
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
        {rows.map((item, index) => {
          const s = item.kind === 'span' ? item.span : undefined;
          const selected = s !== undefined && s.spanId === activeSpanId;
          return (
            <li key={item.key} {...rowProps(item, index)} className={cn(GRID, rowTone(selected))} style={{ gridTemplateColumns: COLUMNS, height: ROW }}>
              <span className="flex h-full min-w-0 items-center whitespace-nowrap">
                {lead(item, index, ROW / 2)}
                {nameOf(item, selected)}
              </span>
              <span data-extent className="relative z-[2] h-full">
                {s
                  ? barOf(s, s.error ? 'var(--danger)' : serviceColor(s.service), childCount(s) > 0 && isOpen(s))
                  : item.kind === 'group' &&
                    item.members.map((m) => {
                      const at = clip(m);
                      return (
                        at && (
                          <span
                            key={m.spanId}
                            data-segment={m.spanId}
                            className="absolute top-1/2 h-[12px] -translate-y-1/2 rounded-[1px]"
                            style={{ ...place(at), background: isErring(m) ? 'var(--danger)' : serviceColor(m.service) }}
                          />
                        )
                      );
                    })}
              </span>
            </li>
          );
        })}
      </ol>
    </div>
  );

  const treeView = (
    <ol role="tree" aria-label="Spans" className="m-0 list-none p-0">
      {rows.map((item, index) => {
        const s = item.kind === 'span' ? item.span : item.members[0];
        const selected = item.kind === 'span' && s.spanId === activeSpanId;
        return (
          <li key={item.key} {...rowProps(item, index)} className={cn('flex h-11 items-center px-3', rowTone(selected))}>
            {lead(item, index, 22)}
            <span className="flex min-w-0 flex-1 flex-col justify-center gap-0.5">
              <span className="flex min-w-0 items-center gap-2 font-mono text-[12.5px]">
                {nameOf(item, selected)}
                {s.error && (
                  <span className="flex-none rounded-[2px] border border-[var(--danger)]/50 bg-[var(--danger-soft)] px-1 font-mono text-[10px] text-[var(--danger-text)]">
                    ERROR
                  </span>
                )}
              </span>
              <span className="truncate font-mono text-[11px] text-[var(--muted)]">
                {item.kind === 'group'
                  ? `${item.members.length} repeated calls`
                  : `${fmtDuration(Math.round(s.durationMs))}${childCount(s) > 0 ? ` · ${childCount(s)} ${childCount(s) === 1 ? 'child' : 'children'}` : ''}`}
              </span>
            </span>
          </li>
        );
      })}
    </ol>
  );

  return (
    <>
      {/* Toolbar band */}
      <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-[var(--border)] px-4 py-2">
        {viewMode !== 'graph' && (
          <div className="flex h-[26px] w-[180px] items-center gap-1.5 rounded-[2px] border border-[var(--border)] px-2">
            <Search className="h-3 w-3 shrink-0 text-[var(--muted)]" />
            <input
              value={spanQuery}
              onChange={(e) => setSpanQuery(e.target.value)}
              placeholder="Filter"
              aria-label="Filter spans"
              className="min-w-0 flex-1 border-0 bg-transparent text-[12px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
            />
          </div>
        )}
        <span className="inline-flex" role="group" aria-label="View">
          {VIEWS.map((mode) => (
            <button
              key={mode}
              type="button"
              aria-pressed={viewMode === mode}
              onClick={() => {
                setViewMode(mode);
                onViewChange?.(mode);
              }}
              className={cn(
                'h-[26px] cursor-pointer border-0 bg-transparent px-2 text-[12.5px]',
                viewMode === mode ? 'font-medium text-[var(--text)] shadow-[inset_0_-1.5px_0_var(--text)]' : 'text-[var(--muted)] hover:text-[var(--text)]'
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
            className={cn(TOOL, 'border-transparent bg-transparent text-[var(--text)] hover:bg-[var(--surface-hover)]')}
          >
            Clear selection
          </button>
        )}
        {viewMode !== 'graph' && (
          <>
            <button
              type="button"
              disabled={allOpen}
              onClick={() => setOpened(new Set(spans.map((s) => s.spanId)))}
              className={cn(TOOL, 'border-transparent bg-transparent text-[var(--text)] hover:bg-[var(--surface-hover)] disabled:cursor-default disabled:opacity-45')}
            >
              Expand all
            </button>
            <button
              type="button"
              onClick={() => setOpened(new Set())}
              className={cn(TOOL, 'border-transparent bg-transparent text-[var(--text)] hover:bg-[var(--surface-hover)]')}
            >
              Collapse all
            </button>
            <button
              type="button"
              aria-pressed={errorsOnly}
              disabled={erring.size === 0 && !spans.some((s) => s.error)}
              onClick={() => setErrorsOnly((e) => !e)}
              className={cn(
                TOOL,
                'disabled:cursor-default disabled:opacity-45',
                errorsOnly
                  ? 'border-[var(--danger)] bg-[var(--danger-soft)] text-[var(--danger-text)]'
                  : 'border-transparent bg-transparent text-[var(--text)] hover:bg-[var(--surface-hover)]'
              )}
            >
              Errors only
            </button>
            <span className="font-mono text-[11px] text-[var(--muted)]">{query ? `${matches.size} matching` : `${rows.length} rows`}</span>
          </>
        )}
        <ul className="m-0 ml-auto flex list-none flex-wrap gap-x-3 gap-y-1 p-0 text-[11.5px] text-[var(--muted)]">
          {services.map((svc) => (
            <li key={svc ?? '∅'} className="inline-flex items-center">
              <i className="mr-1.5 inline-block h-2 w-2 rounded-[1px]" style={{ background: serviceColor(svc) }} />
              {svc ?? '∅'}
            </li>
          ))}
        </ul>
        <button
          type="button"
          aria-label={dock === 'right' ? 'Dock inspector below' : 'Dock inspector right'}
          title={dock === 'right' ? 'Dock inspector below' : 'Dock inspector right'}
          onClick={() => setDock(dock === 'right' ? 'below' : 'right')}
          className={cn(TOOL, 'inline-flex w-[26px] items-center justify-center border-transparent bg-transparent p-0 text-[var(--muted)] hover:text-[var(--text)]')}
        >
          {dock === 'right' ? <PanelBottom className="h-3.5 w-3.5" /> : <PanelRight className="h-3.5 w-3.5" />}
        </button>
      </div>

      {/* Split band */}
      <div ref={split} className={cn('flex min-h-0 flex-1', dock === 'right' ? 'flex-row' : 'flex-col')}>
        <div className="min-h-0 min-w-0 flex-1 overflow-auto">
          {viewMode === 'graph' ? (
            <TraceGraph spans={spans} selected={activeSpanId} onSelect={onSelectSpan} color={serviceColor} />
          ) : viewMode === 'waterfall' ? (
            waterfallView
          ) : (
            treeView
          )}
        </div>

        {/* One rule divides the panes; its wider hit area drags the split, and arrow keys step it. */}
        <div
          role="separator"
          tabIndex={0}
          aria-orientation={dock === 'right' ? 'vertical' : 'horizontal'}
          aria-label="Resize inspector"
          aria-valuenow={size}
          aria-valuemin={MIN_PANE}
          onPointerDown={startSplitDrag}
          onKeyDown={splitKey}
          className={cn(
            "relative flex-none bg-[var(--border)] outline-none after:absolute after:content-[''] focus-visible:bg-[var(--declare)]",
            dock === 'right' ? 'w-px cursor-col-resize after:inset-y-0 after:-inset-x-[3px]' : 'h-px cursor-row-resize after:inset-x-0 after:-inset-y-[3px]'
          )}
        />

        <section
          aria-label="Inspector"
          className={cn('min-h-0 min-w-0 flex-none overflow-y-auto bg-[var(--nav-surface)] transition-opacity', pending && 'opacity-60')}
          style={dock === 'right' ? { width: size } : { height: size }}
          aria-busy={pending || undefined}
        >
          {detail !== undefined ? (
            detail
          ) : record ? (
            <LiveRecordDetail record={record} ancestors={ancestorHops} onSelectSpan={onSelectSpan} onFilterAction={onFilterAction} links={links} />
          ) : (
            <p className="m-0 px-4 py-8 text-center font-mono text-[12px] text-[var(--muted)]">
              {pending ? 'Loading span…' : 'Select a span to inspect.'}
            </p>
          )}
        </section>
      </div>
    </>
  );
}
