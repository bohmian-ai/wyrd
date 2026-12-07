/**
 * The dashboard grid: each panel at its saved layout on the 12-column grid of
 * `wyrd-ai-ui/layout`, drawn from the one execution the page read. Editing
 * moves and resizes panels by whole cells; the page owns the draft.
 */
import { useRef, useState, type KeyboardEvent, type PointerEvent, type ReactNode } from 'react';
import { Link } from 'react-router';
import type { ChartProps } from 'wyrd-ai-ui/loaders';
import { fmtNumber } from 'wyrd-ai-ui/format';
import { COLUMNS, GAP, ROW, edit, place } from 'wyrd-ai-ui/layout';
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
const GRIP = 'touch-none border-0 bg-transparent p-0 focus-visible:outline-2 focus-visible:outline-[var(--declare)] @max-[719px]:hidden';

/**
 * One chart of any type, framed and titled, from props alone; `queryHref`
 * builds its Open in Query link. A timeseries of several series names each
 * under the plot in its colour; `colors` fixes a colour token per series
 * label, and `note` names the chart's source under a drawn plot.
 */
export function PanelChart({
  chart,
  height: box,
  queryHref,
  colors,
  note,
  children,
}: {
  chart: ChartProps;
  height: number;
  queryHref?: (sql: string, params: readonly unknown[]) => string;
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
      <p className={cn(SAID, 'text-[var(--danger)]')} data-state={result.state} role="alert">
        {result.state === 'denied' ? '⊘' : '✕'} {result.problem.title} · {result.problem.code}
      </p>
    );
  else if (input.type === 'timeseries') plot = <WyrdChart chart={chart} bare full legend colors={colors} height={height} themeMode={themeMode} />;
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
 * the grid editable: the handle moves, the corner resizes, arrow keys move and
 * Shift+arrows resize, each by whole cells.
 */
export function DashboardGrid({ panels, runs, pending, queryHref, onLayout }: { panels: readonly Panel[]; runs: readonly PanelRun[]; pending: boolean; queryHref: (sql: string, params: readonly unknown[]) => string; onLayout?: (id: string, layout: Layout) => void }) {
  const grid = useRef<HTMLDivElement>(null);
  /** The drag under way: its panel, where it began, and the layout it would commit. */
  const [drag, setDrag] = useState<{ id: string; x: number; y: number; from: Layout; resize: boolean; to: Layout }>();
  const byId = new Map(runs.map((run) => [run.id, run]));
  const layouts = panels.map((panel) => (drag?.id === panel.id ? drag.to : panel.layout));
  const placed = place(layouts);

  const begin = (panel: Panel, resize: boolean) => (event: PointerEvent<HTMLButtonElement>) => {
    event.currentTarget.setPointerCapture(event.pointerId);
    setDrag({ id: panel.id, x: event.clientX, y: event.clientY, from: panel.layout, resize, to: panel.layout });
  };
  const move = (event: PointerEvent<HTMLButtonElement>) => {
    if (!drag || !grid.current) return;
    const cell = (grid.current.clientWidth + GAP) / COLUMNS;
    setDrag({ ...drag, to: edit(drag.from, Math.round((event.clientX - drag.x) / cell), Math.round((event.clientY - drag.y) / (ROW + GAP)), drag.resize) });
  };
  const end = () => {
    if (drag) onLayout?.(drag.id, drag.to);
    setDrag(undefined);
  };
  const keys = (panel: Panel) => (event: KeyboardEvent<HTMLButtonElement>) => {
    const step = ({ ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] } as Record<string, [number, number]>)[event.key];
    if (!step) return;
    event.preventDefault();
    onLayout?.(panel.id, edit(panel.layout, step[0], step[1], event.shiftKey));
  };

  return (
    <div className="@container">
      {/* The 12 columns, 40px rows and 12px gap are COLUMNS, ROW and GAP of `wyrd-ai-ui/layout`; keep them in step. Under 720px panels stack at their own height. */}
      <div ref={grid} className="grid auto-rows-[40px] grid-cols-12 gap-3 @max-[719px]:auto-rows-auto">
        {panels.map((panel, at) => {
          const run = byId.get(panel.id);
          const box = placed[at];
          const chart: ChartProps | undefined = run && (pending ? { input: panelInput(run), result: { state: 'loading' } } : panelProps(run));
          const title = chart?.input.title ?? panel.title ?? `${panel.id} (unsaved)`;
          const handle = onLayout && (
            <button
              type="button"
              className={cn(GRIP, 'cursor-grab px-1 font-mono text-[12px] leading-4 text-[var(--muted)] hover:text-[var(--text)]')}
              aria-label={`Move ${title}; arrow keys move, Shift and arrow keys resize`}
              onPointerDown={begin(panel, false)}
              onPointerMove={move}
              onPointerUp={end}
              onPointerCancel={() => setDrag(undefined)}
              onKeyDown={keys(panel)}
            >
              ⠿
            </button>
          );
          return (
            <article
              key={panel.id}
              className={cn(PANEL, '@max-[719px]:col-span-full! @max-[719px]:row-auto!', drag?.id === panel.id && 'outline-1 outline-offset-2 outline-[var(--declare)] outline-dashed')}
              data-testid={`panel-${panel.id}`}
              data-dragging={drag?.id === panel.id ? '' : undefined}
              style={{ gridColumn: `${box.x + 1} / span ${box.w}`, gridRow: `${box.y + 1} / span ${box.h}` }}
            >
              {chart ? (
                <PanelChart chart={chart} height={Math.max(56, box.h * (ROW + GAP) - GAP - CHROME)} queryHref={queryHref}>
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
              {onLayout && (
                <button
                  type="button"
                  className={cn(GRIP, 'absolute right-0.5 bottom-0.5 h-3 w-3 cursor-nwse-resize border-r-2 border-b-2 border-[var(--muted)]')}
                  tabIndex={-1}
                  aria-label={`Resize ${title}`}
                  onPointerDown={begin(panel, true)}
                  onPointerMove={move}
                  onPointerUp={end}
                  onPointerCancel={() => setDrag(undefined)}
                />
              )}
            </article>
          );
        })}
      </div>
    </div>
  );
}
