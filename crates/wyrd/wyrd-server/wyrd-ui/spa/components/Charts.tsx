/**
 * Time plots, sparklines and authored visualizations.
 *
 * Every plotted value carries its quantity, so one formatter decides how it
 * reads. A null sample is a gap: it is never bridged and never drawn as zero.
 */
import { useId, useMemo, useState, type PointerEvent as ReactPointerEvent } from 'react';
import { EmptyState, MetricCard, Notice, ProblemNotice, cn } from '@spa/components/ui/core';
import type { ChartDefinition, ExecutionOutcome, ResolvedRange, Visualization } from '@spa/generated/contracts';
import { fmtNumber, parseInstant } from '@spa/lib/format';
import { MAX_SERIES, SERIES_COLORS, barRows, columnIndex, numeric } from '@spa/lib/plot';
import { fmtTimestamp, readTimeZoneMode, type TimeZoneMode } from '@spa/lib/time';

/** What a plotted number means. */
export type Quantity =
  | { readonly kind: 'count' }
  | { readonly kind: 'fraction' }
  | { readonly kind: 'percentage_points' }
  | { readonly kind: 'milliseconds' }
  | { readonly kind: 'metric'; readonly unit: string | null };

export interface PlotPoint {
  readonly at: string;
  readonly value: number | null;
}

export interface PlotSeries {
  readonly id: string;
  readonly label: string;
  readonly quantity: Quantity;
  readonly points: readonly PlotPoint[];
}

/** Series over `[from, to)`. `intervalMs` is the server's bucket width, or null when it is not known. */
export interface TimePlot {
  readonly from: string;
  readonly to: string;
  readonly intervalMs: number | null;
  readonly series: readonly PlotSeries[];
  readonly mark: 'line' | 'bar';
  readonly stacked?: boolean;
}

/** One executed result, positional by column. */
export interface PlotTable {
  readonly columns: readonly { readonly name: string }[];
  readonly rows: readonly (readonly unknown[])[];
  readonly truncated: boolean;
}

const INTEGER = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
const PERCENT = new Intl.NumberFormat('en-US', { maximumFractionDigits: 2 });

/** A value as its quantity reads. Only a fraction is scaled to a percentage. */
export function formatQuantity(value: number, quantity: Quantity): string {
  switch (quantity.kind) {
    case 'count':
      return INTEGER.format(value);
    case 'fraction':
      return `${PERCENT.format(value * 100)}%`;
    case 'percentage_points':
      return `${PERCENT.format(value)}%`;
    case 'milliseconds':
      return `${fmtNumber(value)}ms`;
    case 'metric': {
      // The shared formatter keeps three decimals, which would show a small sample as zero.
      const text = value !== 0 && Math.abs(value) < 0.001 ? value.toPrecision(3) : fmtNumber(value);
      return quantity.unit ? `${text} ${quantity.unit}` : text;
    }
    default: {
      const unhandled: never = quantity;
      return unhandled;
    }
  }
}

/** Read an executed result, or null when its columns or any row's width are malformed. */
export function extractPlotTable(result: unknown): PlotTable | null {
  if (typeof result !== 'object' || result === null) return null;
  if (!('columns' in result) || !('rows' in result)) return null;
  const { columns, rows } = result;
  if (!Array.isArray(columns) || !Array.isArray(rows)) return null;
  const names: { name: string }[] = [];
  for (const column of columns as readonly unknown[]) {
    if (typeof column !== 'object' || column === null) return null;
    if (!('name' in column) || typeof column.name !== 'string') return null;
    names.push({ name: column.name });
  }
  const cells: (readonly unknown[])[] = [];
  for (const row of rows as readonly unknown[]) {
    if (!Array.isArray(row) || row.length !== names.length) return null;
    cells.push(row);
  }
  return { columns: names, rows: cells, truncated: 'truncated' in result && result.truncated === true };
}

/* ── Time plots ────────────────────────────────────────────────────────── */

const WIDTH = 600;
const PAD_X = 8;
const PAD_Y = 12;
const INNER_W = WIDTH - PAD_X * 2;
/** Pointer travel, in plot units, below which a drag is a click. */
const MIN_DRAG = 4;
/** Widest bar drawn when no bucket width is known. */
const MAX_UNSIZED_BAR = 12;

const DASHES = ['', '4 2', '2 2', '6 2 2 2', '1 2'] as const;
const TIMELINE_COLORS = ['var(--declare)', 'var(--danger)', ...SERIES_COLORS.slice(1)] as const;

type BrushHandler = (from: string, to: string) => void;

/**
 * The half-open UTC range between two plot positions, clamped to the plot, or
 * null when it is empty. An edge at the extent keeps the plot's exact bound.
 */
function brushedRange(plot: TimePlot, startX: number, endX: number): readonly [string, string] | null {
  const [left, right] = startX < endX ? [startX, endX] : [endX, startX];
  if (right - left < MIN_DRAG) return null;
  const minMs = Date.parse(plot.from);
  const maxMs = Date.parse(plot.to);
  const instant = (x: number): string => {
    const ms = Math.round(minMs + ((x - PAD_X) / INNER_W) * (maxMs - minMs));
    if (ms <= minMs) return plot.from;
    if (ms >= maxMs) return plot.to;
    return new Date(ms).toISOString();
  };
  const [from, to] = [instant(left), instant(right)];
  return Date.parse(from) < Date.parse(to) ? [from, to] : null;
}

/** Pointer brushing over a plot: the drag in progress, and the handlers that commit it. */
function useBrush(plot: TimePlot, onBrush: BrushHandler | undefined) {
  const [drag, setDrag] = useState<{ readonly startX: number; readonly currentX: number } | null>(null);

  function plotX(event: ReactPointerEvent<SVGSVGElement>): number {
    const rect = event.currentTarget.getBoundingClientRect();
    if (rect.width <= 0) return PAD_X;
    const x = ((event.clientX - rect.left) / rect.width) * WIDTH;
    return Math.max(PAD_X, Math.min(WIDTH - PAD_X, x));
  }

  return {
    drag,
    plotX,
    cancel: () => setDrag(null),
    start(event: ReactPointerEvent<SVGSVGElement>) {
      if (!onBrush || event.button !== 0) return;
      event.currentTarget.setPointerCapture(event.pointerId);
      const x = plotX(event);
      setDrag({ startX: x, currentX: x });
    },
    move(event: ReactPointerEvent<SVGSVGElement>) {
      if (drag) setDrag({ startX: drag.startX, currentX: plotX(event) });
    },
    finish(event: ReactPointerEvent<SVGSVGElement>) {
      if (!drag || !onBrush) return;
      setDrag(null);
      const range = brushedRange(plot, drag.startX, plotX(event));
      if (range) onBrush(range[0], range[1]);
    },
  };
}

interface DrawnPoint {
  readonly at: string;
  readonly atMs: number;
  readonly value: number | null;
}

/** Points inside the plot in time order; a value that is not finite is a gap. */
function drawnPoints(series: PlotSeries, plot: TimePlot): DrawnPoint[] {
  const minMs = Date.parse(plot.from);
  const maxMs = Date.parse(plot.to);
  return series.points
    .map((point) => ({
      at: point.at,
      atMs: Date.parse(point.at),
      value: point.value !== null && Number.isFinite(point.value) ? point.value : null,
    }))
    .filter(({ atMs }) => {
      // The first bucket may be aligned to start before the range it covers.
      const endMs = plot.intervalMs === null ? atMs : atMs + plot.intervalMs;
      return atMs < maxMs && (atMs >= minMs || endMs > minMs);
    })
    .sort((a, b) => a.atMs - b.atMs);
}

/** SVG path data per unbroken run of values; a null sample ends the run. */
function linePaths(points: readonly DrawnPoint[], x: (point: DrawnPoint) => number, y: (value: number) => number): string {
  let path = '';
  let open = false;
  for (const point of points) {
    if (point.value === null) {
      open = false;
      continue;
    }
    path += `${open ? 'L' : 'M'}${x(point).toFixed(1)},${y(point.value).toFixed(1)}`;
    open = true;
  }
  return path;
}

/** The marks, axis and brush every time plot shares. */
function PlotSurface({
  plot,
  colors,
  height,
  ariaLabel,
  onBrush,
  onHover,
}: {
  readonly plot: TimePlot;
  readonly colors: readonly string[];
  readonly height: number;
  readonly ariaLabel?: string;
  readonly onBrush?: BrushHandler;
  readonly onHover?: (atMs: number | null) => void;
}) {
  const brush = useBrush(plot, onBrush);
  const minMs = Date.parse(plot.from);
  const spanMs = Math.max(1, Date.parse(plot.to) - minMs);
  const innerH = height - PAD_Y * 2;
  const lines = plot.series.map((series) => ({ series, points: drawnPoints(series, plot) }));
  const times = [...new Set(lines.flatMap(({ points }) => points.map((point) => point.atMs)))].sort((a, b) => a - b);

  const clampX = (x: number) => Math.max(PAD_X, Math.min(WIDTH - PAD_X, x));
  const xOf = (ms: number) => clampX(PAD_X + ((ms - minMs) / spanMs) * INNER_W);
  const pointX = (point: DrawnPoint) => xOf(point.atMs + (plot.intervalMs ?? 0) / 2);

  // Stacks grow away from zero on each side, so a negative sample never hides a positive one.
  const stackTops = new Map<string, number>();
  const bars: { series: number; point: DrawnPoint; value: number; base: number }[] = [];
  lines.forEach(({ points }, series) => {
    for (const point of points) {
      if (point.value === null) continue;
      const side = `${point.atMs}:${point.value < 0 ? '-' : '+'}`;
      const base = plot.mark === 'bar' && plot.stacked ? (stackTops.get(side) ?? 0) : 0;
      stackTops.set(side, base + point.value);
      bars.push({ series, point, value: point.value, base });
    }
  });
  const extents = bars.map(({ base, value }) => base + value);
  const minY = extents.reduce((low, value) => Math.min(low, value), 0);
  const maxY = extents.reduce((high, value) => Math.max(high, value), 0);
  const spanY = maxY - minY || 1;
  const yOf = (value: number) => PAD_Y + innerH - ((value - minY) / spanY) * innerH;

  // Without a bucket width, bars are only as wide as their nearest neighbours leave room for.
  const unsizedWidth = times.reduce(
    (narrowest, ms, index) => (index === 0 ? narrowest : Math.min(narrowest, xOf(ms) - xOf(times[index - 1]))),
    MAX_UNSIZED_BAR,
  );
  const lanes = plot.stacked ? 1 : Math.max(1, lines.length);

  function hover(event: ReactPointerEvent<SVGSVGElement>) {
    brush.move(event);
    if (!onHover || times.length === 0) return;
    const x = brush.plotX(event);
    const centre = (ms: number) => xOf(ms + (plot.intervalMs ?? 0) / 2);
    onHover(times.reduce((best, ms) => (Math.abs(centre(ms) - x) < Math.abs(centre(best) - x) ? ms : best)));
  }

  return (
    <svg
      role="img"
      aria-label={ariaLabel}
      viewBox={`0 0 ${WIDTH} ${height}`}
      preserveAspectRatio="none"
      onPointerDown={brush.start}
      onPointerMove={hover}
      onPointerUp={brush.finish}
      onPointerCancel={brush.cancel}
      onPointerLeave={() => onHover?.(null)}
      className={cn('block w-full', onBrush && 'cursor-crosshair touch-none')}
      style={{ height }}
    >
      <line x1={PAD_X} y1={yOf(0)} x2={WIDTH - PAD_X} y2={yOf(0)} stroke="var(--border)" strokeWidth="1" />
      {lines.map(({ series, points }, index) => {
        const color = colors[index % colors.length];
        return (
          <g key={series.id} data-series-key={series.id}>
            {plot.mark === 'bar' ? (
              bars
                .filter((bar) => bar.series === index)
                .map(({ point, value, base }) => {
                  const left = xOf(point.atMs);
                  const room =
                    plot.intervalMs === null ? unsizedWidth : xOf(point.atMs + plot.intervalMs) - left;
                  const width = Math.max(1, (room * 0.9) / lanes);
                  const top = Math.min(yOf(base), yOf(base + value));
                  return (
                    <rect
                      key={point.at}
                      data-at={point.at}
                      data-value={value}
                      x={left + (plot.stacked ? 0 : width * index)}
                      y={top}
                      width={width}
                      height={Math.abs(yOf(base) - yOf(base + value))}
                      fill={color}
                      opacity={0.85}
                    />
                  );
                })
            ) : (
              <>
                <path
                  d={linePaths(points, pointX, yOf)}
                  fill="none"
                  stroke={color}
                  strokeWidth="2"
                  strokeDasharray={DASHES[index % DASHES.length] || undefined}
                />
                {points.map((point, position) =>
                  point.value === null ? null : (
                    <circle
                      key={`${point.at}:${position}`}
                      data-at={point.at}
                      data-value={point.value}
                      cx={pointX(point)}
                      cy={yOf(point.value)}
                      r={2}
                      fill={color}
                    />
                  ),
                )}
              </>
            )}
          </g>
        );
      })}
      {brush.drag && (
        <rect
          x={Math.min(brush.drag.startX, brush.drag.currentX)}
          y={PAD_Y}
          width={Math.abs(brush.drag.currentX - brush.drag.startX)}
          height={innerH}
          fill="var(--declare)"
          opacity={0.18}
          stroke="var(--declare)"
          strokeWidth="1"
        />
      )}
    </svg>
  );
}

function hasSamples(plot: TimePlot): boolean {
  return plot.series.some((series) => series.points.some((point) => point.value !== null));
}

function PlotEmpty({ height }: { readonly height: number }) {
  return (
    <div className="flex items-center justify-center text-[12px] text-[var(--muted)]" style={{ height }}>
      No data in window
    </div>
  );
}

function Swatch({ color }: { readonly color: string }) {
  return <span className="inline-block h-2 w-2 shrink-0 rounded-[1px]" style={{ backgroundColor: color }} />;
}

/** Every series at one instant, each in its own quantity; an absent sample reads as a dash. */
function Readout({
  plot,
  atMs,
  timeZone,
}: {
  readonly plot: TimePlot;
  readonly atMs: number;
  readonly timeZone: TimeZoneMode;
}) {
  const values = plot.series.map((series) => {
    const value = series.points.find((point) => Date.parse(point.at) === atMs)?.value ?? null;
    return `${series.label} ${value === null ? '—' : formatQuantity(value, series.quantity)}`;
  });
  return (
    <span data-plot-readout className="font-mono text-[11px] text-[var(--text)]">
      {fmtTimestamp(atMs, timeZone)} · {values.join(' · ')}
    </span>
  );
}

export interface TimePlotProps {
  readonly plot: TimePlot;
  readonly onBrush?: BrushHandler;
  readonly height?: number;
  readonly ariaLabel?: string;
  readonly timeZone?: TimeZoneMode;
}

/** A compact timeline of a few fixed measurements: the second series reads as failure. */
export function TimelineChart({ plot, onBrush, height = 128, ariaLabel, timeZone }: TimePlotProps) {
  const [hovered, setHovered] = useState<number | null>(null);
  if (!hasSamples(plot)) return <PlotEmpty height={height} />;
  return (
    <div className="select-none">
      <div className="mb-1 flex min-h-4 flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--muted)]">
        <span className="inline-flex flex-wrap items-center gap-3">
          {plot.series.map((series, index) => (
            <span key={series.id} data-legend-series={series.id} className="inline-flex items-center gap-1">
              <Swatch color={TIMELINE_COLORS[index % TIMELINE_COLORS.length]} />
              {series.label}
            </span>
          ))}
        </span>
        {hovered !== null && <Readout plot={plot} atMs={hovered} timeZone={timeZone ?? readTimeZoneMode()} />}
      </div>
      <PlotSurface
        plot={plot}
        colors={TIMELINE_COLORS}
        height={height}
        ariaLabel={ariaLabel}
        onBrush={onBrush}
        onHover={setHovered}
      />
    </div>
  );
}

/** Many comparable series, with the full extent and a legend that says when some are not drawn. */
export function MultiSeriesChart({ plot, onBrush, height = 132, ariaLabel, timeZone }: TimePlotProps) {
  const [hovered, setHovered] = useState<number | null>(null);
  if (!hasSamples(plot)) return <PlotEmpty height={height} />;
  const zone = timeZone ?? readTimeZoneMode();
  const drawn: TimePlot = { ...plot, series: plot.series.slice(0, MAX_SERIES) };
  return (
    <div className="grid gap-1.5 select-none">
      <PlotSurface
        plot={drawn}
        colors={SERIES_COLORS}
        height={height}
        ariaLabel={ariaLabel}
        onBrush={onBrush}
        onHover={setHovered}
      />
      <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--muted)]">
        <div className="flex flex-wrap gap-2">
          {drawn.series.map((series, index) => (
            <span key={series.id} data-legend-series={series.id} className="inline-flex items-center gap-1">
              <Swatch color={SERIES_COLORS[index % SERIES_COLORS.length]} />
              {series.label}
            </span>
          ))}
          {plot.series.length > MAX_SERIES && (
            <span>
              Showing {MAX_SERIES} of {plot.series.length} series
            </span>
          )}
        </div>
        {hovered !== null ? (
          <Readout plot={drawn} atMs={hovered} timeZone={zone} />
        ) : (
          <span className="font-mono text-[10.5px]">
            {fmtTimestamp(plot.from, zone)} → {fmtTimestamp(plot.to, zone)}
          </span>
        )}
      </div>
    </div>
  );
}

/** A plot small enough for a table cell, without legend or interaction. */
export function Sparkline({ plot, ariaLabel }: { readonly plot: TimePlot; readonly ariaLabel: string }) {
  return (
    <div className="w-[140px]">
      <PlotSurface plot={plot} colors={SERIES_COLORS} height={40} ariaLabel={ariaLabel} />
    </div>
  );
}

/* ── Authored visualizations ───────────────────────────────────────────── */

/** Columns the visualization draws that the result does not have. */
function missingColumns(table: PlotTable, visualization: Visualization): readonly string[] {
  const wanted =
    visualization.type === 'timeseries'
      ? [visualization.x, ...visualization.y, ...(visualization.series ? [visualization.series] : [])]
      : visualization.type === 'bar'
        ? [visualization.x, ...visualization.y]
        : visualization.type === 'stat' && visualization.y
          ? [visualization.y]
          : [];
  return wanted.filter((name) => columnIndex(table, name) < 0);
}

/** One series per `y`, or per typed `series` value and `y`, keeping null samples as gaps. */
function authoredPlot(
  table: PlotTable,
  visualization: Extract<Visualization, { type: 'timeseries' }>,
  quantity: Quantity,
  range: ResolvedRange,
): TimePlot | null {
  const xIndex = columnIndex(table, visualization.x);
  const groupIndex = visualization.series ? columnIndex(table, visualization.series) : -1;
  const lines = new Map<string, { id: string; label: string; points: PlotPoint[] }>();
  const rangeFromMs = Date.parse(range.from);
  const rangeToMs = Date.parse(range.to);
  const hasExplicitRange = Number.isFinite(rangeFromMs) && Number.isFinite(rangeToMs) && rangeToMs > rangeFromMs;
  let fromMs = hasExplicitRange ? rangeFromMs : Number.POSITIVE_INFINITY;
  let toMs = hasExplicitRange ? rangeToMs : Number.NEGATIVE_INFINITY;
  let from = range.from;
  let to = range.to;
  for (const row of table.rows) {
    const atMs = parseInstant(row[xIndex]);
    if (!Number.isFinite(atMs)) return null;
    if (hasExplicitRange && (atMs < rangeFromMs || atMs >= rangeToMs)) continue;
    const at = new Date(atMs).toISOString();
    if (!hasExplicitRange) {
      if (atMs < fromMs) [fromMs, from] = [atMs, at];
      if (atMs >= toMs) [toMs, to] = [atMs + 1, new Date(atMs + 1).toISOString()];
    }
    for (const y of visualization.y) {
      const group = groupIndex < 0 ? undefined : row[groupIndex];
      const id = groupIndex < 0 ? y : JSON.stringify([group ?? null, y]);
      const name = group === null ? '∅' : String(group);
      const label = groupIndex < 0 ? y : visualization.y.length > 1 ? `${name} ${y}` : name;
      const line = lines.get(id) ?? { id, label, points: [] };
      const cell = row[columnIndex(table, y)];
      line.points.push({ at, value: cell === null || cell === undefined ? null : numeric(cell) });
      lines.set(id, line);
    }
  }
  const mark = visualization.mark === 'bar' ? 'bar' : 'line';
  return {
    from,
    to,
    intervalMs: null,
    mark,
    stacked: mark === 'bar',
    series: [...lines.values()].map((line) => ({ ...line, quantity })),
  };
}

const MAX_BAR_ROWS = 50;

/** Horizontal bars: every requested column for each category. */
function CategoryBars({
  table,
  visualization,
  quantity,
}: {
  readonly table: PlotTable;
  readonly visualization: Extract<Visualization, { type: 'bar' }>;
  readonly quantity: Quantity;
}) {
  const rows = barRows(table, visualization.x, visualization.y);
  const drawn = rows.slice(0, MAX_BAR_ROWS);
  const largest = drawn.reduce(
    (high, row) => row.values.reduce<number>((top, value) => Math.max(top, Math.abs(value ?? 0)), high),
    0,
  );
  return (
    <div className="grid gap-2">
      {visualization.y.length > 1 && (
        <div className="flex flex-wrap gap-2 text-[11px] text-[var(--muted)]">
          {visualization.y.map((name, index) => (
            <span key={name} data-legend-series={name} className="inline-flex items-center gap-1">
              <Swatch color={SERIES_COLORS[index % SERIES_COLORS.length]} />
              {name}
            </span>
          ))}
        </div>
      )}
      {drawn.map((row, position) => (
        <div
          key={`${row.label}:${position}`}
          className="grid grid-cols-[minmax(80px,30%)_1fr] items-center gap-2 text-[12px]"
        >
          <span className="truncate font-mono text-[11.5px]" title={row.label}>
            {row.label}
          </span>
          <div className="grid gap-0.5">
            {visualization.y.map((name, index) => {
              const value = row.values[index];
              return (
                <div
                  key={name}
                  data-series-key={name}
                  data-value={value ?? ''}
                  className="grid grid-cols-[1fr_auto] items-center gap-2"
                >
                  <div className="h-2.5 rounded-[1px] bg-[var(--surface-2)]">
                    {value !== null && largest > 0 && (
                      <div
                        className="h-full rounded-[1px]"
                        style={{
                          width: `${(Math.abs(value) / largest) * 100}%`,
                          backgroundColor: SERIES_COLORS[index % SERIES_COLORS.length],
                        }}
                      />
                    )}
                  </div>
                  <span className="font-mono text-[11.5px] tabular-nums">
                    {value === null ? '—' : formatQuantity(value, quantity)}
                  </span>
                </div>
              );
            })}
          </div>
        </div>
      ))}
      {rows.length > MAX_BAR_ROWS && (
        <p className="m-0 text-[11px] text-[var(--muted)]">
          Showing {MAX_BAR_ROWS} of {rows.length} categories
        </p>
      )}
    </div>
  );
}

function cellText(cell: unknown): string {
  if (cell === null || cell === undefined) return 'null';
  return typeof cell === 'object' ? JSON.stringify(cell) : String(cell);
}

function ResultTable({ table }: { readonly table: PlotTable }) {
  return (
    <div className="max-h-[420px] overflow-auto">
      <table className="w-full border-collapse text-left text-[12px]">
        <thead>
          <tr className="border-b border-[var(--border-soft)] text-[11px] uppercase text-[var(--muted)]">
            {table.columns.map((column, index) => (
              <th key={index} className="px-3 py-2 font-medium">
                {column.name}
              </th>
            ))}
          </tr>
        </thead>
        <tbody className="divide-y divide-[var(--border-soft)]">
          {table.rows.map((row, rowIndex) => (
            <tr key={rowIndex}>
              {row.map((cell, cellIndex) => (
                <td key={cellIndex} className="px-3 py-1.5 font-mono text-[11.5px]">
                  {cellText(cell)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function ProjectionError({ detail }: { readonly detail: string }) {
  return <Notice tone="warn" title="Result cannot be drawn" detail={detail} />;
}

export interface OutcomeViewProps {
  readonly title: string;
  readonly outcome: ExecutionOutcome;
  /** The chart that ran; without one the result is a table. */
  readonly chart?: ChartDefinition | null;
  readonly range: ResolvedRange;
  readonly timeZone: TimeZoneMode;
  readonly onBrush?: BrushHandler;
}

/** One executed query or chart, drawn as authored, or the reason it is not. */
export function OutcomeView({ title, outcome, chart, range, timeZone, onBrush }: OutcomeViewProps) {
  const detailsId = useId();
  const table = useMemo(
    () => (outcome.state === 'populated' ? extractPlotTable(outcome.result) : null),
    [outcome],
  );
  if (outcome.state === 'failed' || outcome.state === 'denied') {
    return <ProblemNotice problem={outcome.problem} />;
  }
  if (outcome.state === 'schema_mismatch') {
    return <Notice tone="warn" title="Schema mismatch" detail={outcome.problems.join('; ')} />;
  }
  if (!table) return <ProjectionError detail="The result's columns and rows do not agree." />;

  const visualization: Visualization = chart?.visualization ?? { type: 'table' };
  const missing = missingColumns(table, visualization);
  if (missing.length > 0) {
    return <ProjectionError detail={`The result has no column named ${missing.join(', ')}.`} />;
  }
  if (table.rows.length === 0) {
    return <EmptyState title="No data" description="The query returned no rows." className="py-5" />;
  }

  const quantity: Quantity = { kind: 'metric', unit: chart?.unit ?? null };
  const truncated = table.truncated ? (
    <p className="m-0 mt-1 text-[11px] text-[var(--warn-text)]">
      Result truncated: only the returned rows are shown.
    </p>
  ) : null;

  if (visualization.type === 'table') {
    return (
      <>
        <ResultTable table={table} />
        {truncated}
      </>
    );
  }

  if (visualization.type === 'stat') {
    if (!visualization.y && table.columns.length !== 1) {
      return <ProjectionError detail="A stat without a column needs a one-column result." />;
    }
    const cell = table.rows[0][visualization.y ? columnIndex(table, visualization.y) : 0];
    const value = cell === null || cell === undefined ? null : numeric(cell);
    if (value !== null && !Number.isFinite(value)) {
      return <ProjectionError detail="The stat's value is not a number." />;
    }
    return (
      <>
        <MetricCard
          label={title}
          value={value === null ? '—' : formatQuantity(value, quantity)}
          className="border-0 p-0"
        />
        {truncated}
      </>
    );
  }

  const textual = visualization.y.find((name) => {
    const index = columnIndex(table, name);
    return table.rows.some((row) => row[index] !== null && !Number.isFinite(numeric(row[index])));
  });
  if (textual !== undefined) {
    return <ProjectionError detail={`Column ${textual} is not numeric.`} />;
  }

  const plot = visualization.type === 'timeseries' ? authoredPlot(table, visualization, quantity, range) : null;
  if (visualization.type === 'timeseries' && !plot) {
    return <ProjectionError detail={`Column ${visualization.x} is not a time.`} />;
  }
  return (
    <>
      {plot ? (
        <MultiSeriesChart plot={plot} ariaLabel={title} timeZone={timeZone} onBrush={onBrush} height={120} />
      ) : (
        visualization.type === 'bar' && (
          <CategoryBars table={table} visualization={visualization} quantity={quantity} />
        )
      )}
      {truncated}
      <details className="mt-2 text-[12px]" aria-labelledby={detailsId}>
        <summary id={detailsId} className="cursor-pointer text-[var(--muted)]">
          Result table ({table.rows.length} rows)
        </summary>
        <ResultTable table={table} />
      </details>
    </>
  );
}
