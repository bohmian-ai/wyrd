/**
 * The dashboard grid: each panel at its saved layout on the 12-column grid of
 * `wyrd-ai-ui/layout`, drawn from the one execution the page read. Editing
 * moves and resizes panels by whole cells; the page owns the draft.
 */
import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { Link } from 'react-router';
import type { ChartProps } from 'wyrd-ai-ui/loaders';
import { fmtNumber } from 'wyrd-ai-ui/format';
import { GAP, NARROW, ROW, place, readingOrder } from 'wyrd-ai-ui/layout';
import { useLayoutEdit } from 'wyrd-ai-ui/layout-edit';
import { columnIndex, numeric } from 'wyrd-ai-ui/plot';
import { panelInput, panelProps, type Panel, type PanelRun } from '$lib/dashboards-host';
import { WyrdChart } from '~/components/CompactChart';
import { BarPlot } from '~/components/query/ChartBuilder';
import { LiveRecordTable } from '~/components/RecordTable';
import { cn } from '~/components/ui/primitives';
import { useThemeMode } from '~/lib/chartTheme';

type Layout = Panel['layout'];

/** The panel header and its plot's vertical padding, in CSS px: what a panel's box loses to chrome. */
const CHROME = 44;

/** The height a source note takes from a panel's plot, in CSS px. */
const NOTE = 20;

/** The frame one `PanelChart` sits in: a hairline surface that stacks its header over its plot. */
export const PANEL = 'relative flex min-h-0 min-w-0 flex-col overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)]';
const HEAD = 'flex items-baseline gap-2 px-3 pt-2 pb-1';
const TITLE = 'm-0 truncate font-mono text-[11px] font-normal uppercase tracking-[0.06em] text-[var(--muted)]';
const PLOT = 'min-h-0 flex-1 overflow-auto px-3 pb-2';
/** What a panel says in place of a plot. */
const SAID = 'm-0 grid h-full min-h-14 place-items-center text-center font-mono text-[11px] text-[var(--muted)]';
const GRIP = 'touch-none border-0 bg-transparent p-0 focus-visible:outline-2 focus-visible:outline-[var(--declare)]';

/**
 * One chart of any type, framed and titled, from props alone; `queryHref`
 * builds its Open in Query link. A timeseries of several series names each
 * under the plot in its colour; `colors` fixes a colour token per series
 * label, and `note` names the chart's source under a drawn plot. `onBrush`
 * receives a range dragged across a timeseries.
 */
export function PanelChart({
  chart,
  height: box,
  queryHref,
  colors,
  note,
  onBrush,
  children,
}: {
  chart: ChartProps;
  height: number;
  queryHref?: (sql: string, params: readonly unknown[]) => string;
  onBrush?: (range: { from: string; to: string }) => void;
  colors?: Readonly<Record<string, string>>;
  note?: string;
  children?: ReactNode;
}) {
  const themeMode = useThemeMode();
  const { input, result, executed } = chart;
  const unit = input.unit ?? '';
  const sourced = note && result.state === 'populated';
  const height = sourced ? Math.max(56, box - NOTE) : box;
  let plot: ReactNode;
  if (result.state === 'loading') plot = <p className={SAID}>Loading…</p>;
  else if (result.state === 'empty') plot = <p className={SAID}>{result.reason || 'No data in range'}</p>;
  else if (result.state !== 'populated')
    plot = (
      <p className={cn(SAID, 'text-[var(--danger-text)]')} data-state={result.state} role="alert">
        {result.state === 'denied' ? '⊘' : '✕'} {result.problem.title} · {result.problem.code}
      </p>
    );
  else if (input.type === 'timeseries') plot = <WyrdChart chart={chart} bare full legend colors={colors} height={height} themeMode={themeMode} onRangeSelect={onBrush} />;
  else if (input.type === 'bar') plot = <BarPlot result={result.data} x={input.x} y={input.y} unit={unit} height={height} />;
  else if (input.type === 'stat') {
    const column = input.y?.[0];
    const cell = result.data.rows[0]?.[column ? columnIndex(result.data, column) : 0];
    // SQL NULL is no value, not zero.
    const value = cell === null || cell === undefined ? NaN : numeric(cell);
    plot = (
      <p className={cn(SAID, 'font-sans text-[28px] leading-[1.1] font-semibold tabular-nums text-[var(--text)]')}>
        <span>
          {Number.isFinite(value) ? fmtNumber(value) : '—'}
          {unit && <small className="text-[12px] font-normal text-[var(--muted)]"> {unit}</small>}
        </span>
      </p>
    );
  } else plot = <LiveRecordTable table={{ input: { sql: input.sql }, result: { state: 'populated', data: { rows: result.data } } }} />;
  return (
    <>
      <header className={HEAD}>
        {children}
        <h3 className={TITLE}>{input.title}</h3>
        {executed && queryHref && (
          <Link to={queryHref(executed.sql, executed.params)} className="ml-auto font-mono text-[11px] whitespace-nowrap text-[var(--declare)] no-underline hover:underline">
            Open in Query
          </Link>
        )}
      </header>
      <div className={PLOT}>{plot}</div>
      {sourced && <p className="m-0 px-3 pb-1.5 font-mono text-[11px] leading-[14px] text-[var(--muted)]">{note}</p>}
    </>
  );
}

/**
 * Every panel of `panels` at its layout. `runs` is the execution's panels; a
 * panel without one is a draft's addition and says so. `onLayout` set makes
 * the grid editable through the shared view-grid editing: the handle drags to
 * move and the corner to resize; arrows move, Shift+arrows resize, Enter or
 * leaving the handle keeps the edit and Escape cancels it, and only a kept
 * edit reaches `onLayout`. `onBrush` receives a range dragged across a
 * timeseries panel while not editing. Under 720px panels stack in reading order and
 * editing stops.
 */
export function DashboardGrid({ panels, runs, pending, queryHref, onBrush, onLayout }: { panels: readonly Panel[]; runs: readonly PanelRun[]; pending: boolean; queryHref: (sql: string, params: readonly unknown[]) => string; onBrush?: (range: { from: string; to: string }) => void; onLayout?: (id: string, layout: Layout) => void }) {
  const grid = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const element = grid.current;
    if (!element) return;
    setWidth(element.clientWidth);
    const observer = new ResizeObserver(() => setWidth(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const narrow = width > 0 && width < NARROW;
  const editable = Boolean(onLayout) && !narrow;
  const byId = new Map(runs.map((run) => [run.id, run]));
  const saved = place(panels.map((panel) => panel.layout));
  const { draft, key, drag, commit, cancel } = useLayoutEdit((id) => saved[panels.findIndex((panel) => panel.id === id)], width, (id, layout) => onLayout?.(id, layout));
  useLayoutEffect(() => {
    if (!editable) cancel();
  }, [editable]);
  const placed = place(panels.map((panel) => (draft?.id === panel.id ? draft.layout : panel.layout)));
  const order = narrow ? readingOrder(placed) : panels.map((_, at) => at);

  return (
    <div ref={grid} className={cn('grid gap-3', narrow ? 'grid-cols-1' : 'auto-rows-[40px] grid-cols-12')}>
      {/* The 12 columns, 40px rows and 12px gap are COLUMNS, ROW and GAP of `wyrd-ai-ui/layout`; keep them in step. */}
      {order.map((at) => {
        const panel = panels[at];
        const run = byId.get(panel.id);
        const box = placed[at];
        const chart: ChartProps | undefined = run && (pending ? { input: panelInput(run), result: { state: 'loading' } } : panelProps(run));
        const title = chart?.input.title ?? panel.title ?? `${panel.id} (unsaved)`;
        const editing = draft?.id === panel.id;
        const handle = editable && (
          <button
            type="button"
            className={cn(GRIP, 'cursor-grab px-1 font-mono text-[12px] leading-4 text-[var(--muted)] hover:text-[var(--text)]')}
            aria-label={`Move ${title}`}
            title="Drag to move. Arrows move, Shift+arrows resize, Enter keeps, Escape cancels."
            onPointerDown={(event) => drag(panel.id, false, event)}
            onKeyDown={(event) => key(panel.id, event)}
            onBlur={commit}
          >
            ⠿
          </button>
        );
        const height = Math.max(56, box.h * (ROW + GAP) - GAP - CHROME);
        return (
          <article
            key={panel.id}
            className={cn(PANEL, editing && 'outline-1 outline-offset-2 outline-[var(--declare)] outline-dashed')}
            data-testid={`panel-${panel.id}`}
            data-dragging={editing ? '' : undefined}
            style={narrow ? undefined : { gridColumn: `${box.x + 1} / span ${box.w}`, gridRow: `${box.y + 1} / span ${box.h}` }}
          >
            {chart ? (
              <PanelChart chart={chart} height={height} queryHref={queryHref} onBrush={editable ? undefined : onBrush}>
                {handle}
              </PanelChart>
            ) : (
              <>
                <header className={HEAD}>
                  {handle}
                  <h3 className={TITLE}>{title}</h3>
                </header>
                <div className={PLOT}>
                  <p className={SAID}>Save the dashboard to run this panel.</p>
                </div>
              </>
            )}
            {editable && (
              <span
                role="presentation"
                title="Drag to resize"
                className={cn(GRIP, 'absolute right-0.5 bottom-0.5 h-3 w-3 cursor-nwse-resize border-r-2 border-b-2 border-[var(--muted)]')}
                onPointerDown={(event) => drag(panel.id, true, event)}
              />
            )}
          </article>
        );
      })}
    </div>
  );
}
