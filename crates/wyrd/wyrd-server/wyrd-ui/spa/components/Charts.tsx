/**
 * Time plots, sparklines and authored visualizations, drawn by ECharts.
 *
 * Every plotted value carries its quantity, so one formatter decides how it
 * reads. A null sample is a gap: it is never bridged and never drawn as zero.
 */
import {
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
} from 'react';
import { BarChart, LineChart, type BarSeriesOption, type LineSeriesOption } from 'echarts/charts';
import {
  BrushComponent,
  GridComponent,
  ToolboxComponent,
  TooltipComponent,
  type BrushComponentOption,
  type GridComponentOption,
  type ToolboxComponentOption,
  type TooltipComponentOption,
} from 'echarts/components';
import * as echarts from 'echarts/core';
import { CanvasRenderer } from 'echarts/renderers';
import { EmptyState, FOCUS, MetricCard, Notice, ProblemNotice, cn } from '@spa/components/ui/core';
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
  /** Position that picks the line's dash, so a line keeps it while others are hidden; by default its place in the plot. */
  readonly dash?: number;
}

/** Series over `[from, to)`. `intervalMs` is the server's bucket width, or null when it is not known. */
export interface TimePlot {
  readonly from: string;
  readonly to: string;
  readonly intervalMs: number | null;
  readonly series: readonly PlotSeries[];
  readonly mark: 'line' | 'bar';
  readonly stacked?: boolean;
  /** Tints the area under each line. */
  readonly area?: boolean;
}

/** One executed result, positional by column. */
export interface PlotTable {
  readonly columns: readonly { readonly name: string; readonly type?: string }[];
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
  const names: { name: string; type?: string }[] = [];
  for (const column of columns as readonly unknown[]) {
    if (typeof column !== 'object' || column === null) return null;
    if (!('name' in column) || typeof column.name !== 'string') return null;
    const typed = 'data_type' in column && typeof column.data_type === 'string';
    names.push({ name: column.name, ...(typed && { type: String(column.data_type) }) });
  }
  const cells: (readonly unknown[])[] = [];
  for (const row of rows as readonly unknown[]) {
    if (!Array.isArray(row) || row.length !== names.length) return null;
    cells.push(row);
  }
  return { columns: names, rows: cells, truncated: 'truncated' in result && result.truncated === true };
}

/* ── Chart engine ──────────────────────────────────────────────────────── */

echarts.use([BarChart, LineChart, GridComponent, TooltipComponent, BrushComponent, ToolboxComponent, CanvasRenderer]);

type ChartOption = echarts.ComposeOption<
  | BarSeriesOption
  | LineSeriesOption
  | GridComponentOption
  | TooltipComponentOption
  | BrushComponentOption
  | ToolboxComponentOption
>;

/** Resolves a `var(--token)` or `--token` to the value the active theme gives it; canvas cannot read CSS variables. */
type Token = (name: string) => string;

function readTokens(): Token {
  const styles = getComputedStyle(document.documentElement);
  return (name) => styles.getPropertyValue(name.replace(/^var\((.+)\)$/, '$1')).trim();
}

function subscribeTheme(notify: () => void): () => void {
  const observer = new MutationObserver(notify);
  observer.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] });
  return () => observer.disconnect();
}

const themeClass = () => document.documentElement.className;

type BrushHandler = (from: string, to: string) => void;

/** Keyboard inspection: how many stops a chart has and how to show the tooltip at one. */
interface Inspection {
  readonly stops: number;
  readonly show: (chart: echarts.EChartsType, stop: number) => void;
}

function hideTip(chart: echarts.EChartsType | null) {
  chart?.dispatchAction({ type: 'updateAxisPointer', currTrigger: 'leave' });
  chart?.dispatchAction({ type: 'hideTip' });
}

/**
 * One ECharts instance sized to its box. The option is reapplied whenever the
 * caller renders or the theme changes. Where canvas is unavailable the labelled
 * box stays empty.
 */
function ChartCanvas({
  option,
  height,
  ariaLabel,
  inspection,
  syncKey,
  onRange,
}: {
  readonly option: (token: Token, dragging: boolean) => ChartOption;
  readonly height: number;
  readonly ariaLabel?: string;
  readonly inspection?: Inspection;
  readonly syncKey?: string;
  /** Receives the axis range of a completed drag, in epoch milliseconds. Drag is off without it. */
  readonly onRange?: (fromMs: number, toMs: number) => void;
}) {
  useSyncExternalStore(subscribeTheme, themeClass);
  const frame = useRef<HTMLDivElement>(null);
  const host = useRef<HTMLDivElement>(null);
  const chartRef = useRef<echarts.EChartsType | null>(null);
  const cancelDrag = useRef<() => void>(() => {});
  const stop = useRef<number | null>(null);
  const latestRange = useRef(onRange);
  const [dragging, setDragging] = useState(false);
  // The same state for event listeners, which can run before the next render.
  const draggingRef = useRef(false);
  const brushable = onRange !== undefined;
  const inspectable = inspection !== undefined;

  useEffect(() => {
    const element = host.current;
    if (!element || !document.createElement('canvas').getContext('2d')) return;
    const chart = echarts.init(element, null, { renderer: 'canvas' });
    chartRef.current = chart;
    if (syncKey) {
      chart.group = syncKey;
      echarts.connect(syncKey);
    }
    if (brushable) {
      // Connected charts replay each other's brush events; only the chart being dragged reports a range.
      let owned = false;
      const zr = chart.getZr();
      zr.on('mousedown', () => {
        owned = true;
        frame.current?.focus({ preventScroll: true });
        hideTip(chart);
        draggingRef.current = true;
        setDragging(true);
      });
      zr.on('mouseup', () => {
        draggingRef.current = false;
        setDragging(false);
        // The brush ends within this same event.
        queueMicrotask(() => {
          owned = false;
        });
      });
      chart.on('brushEnd', (event) => {
        const { areas } = event as { areas: { coordRange?: number[] }[] };
        if (areas.length === 0) return;
        const range = owned ? areas[0].coordRange : undefined;
        owned = false;
        chart.dispatchAction({ type: 'brush', areas: [] });
        if (range) latestRange.current?.(range[0], range[1]);
      });
      cancelDrag.current = () => {
        owned = false;
        zr.trigger('mouseup', { offsetX: 0, offsetY: 0, event: {} });
      };
    }
    const resize = new ResizeObserver(() => chart.resize());
    resize.observe(element);
    return () => {
      resize.disconnect();
      chart.dispose();
      chartRef.current = null;
      cancelDrag.current = () => {};
    };
  }, [brushable, syncKey]);

  useEffect(() => {
    latestRange.current = onRange;
    const chart = chartRef.current;
    if (!chart) return;
    const fresh = chart.getOption() === undefined;
    // Merging keeps the tooltip and a drag in progress across a refresh.
    chart.setOption({ animation: false, ...option(readTokens(), dragging) }, { replaceMerge: ['series'] });
    if (fresh && brushable) {
      chart.dispatchAction({
        type: 'takeGlobalCursor',
        key: 'brush',
        brushOption: { brushType: 'lineX', brushMode: 'single' },
        escapeConnect: true,
      });
    }
  });

  function clear() {
    stop.current = null;
    if (draggingRef.current) cancelDrag.current();
    hideTip(chartRef.current);
  }

  useEffect(() => {
    if (!inspectable) return;
    // Captured first, so one Escape clears the chart and not the dialog, menu or record around it.
    function onEscape(event: KeyboardEvent) {
      if (event.key !== 'Escape' || !frame.current?.contains(event.target as Node)) return;
      if (stop.current === null && !draggingRef.current) return;
      event.stopPropagation();
      event.preventDefault();
      clear();
    }
    window.addEventListener('keydown', onEscape, true);
    return () => window.removeEventListener('keydown', onEscape, true);
  }, [inspectable]);

  function inspectByKey(event: ReactKeyboardEvent) {
    const chart = chartRef.current;
    if (!inspection || !chart) return;
    if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
      // An editable dashboard panel moves on the same keys.
      event.stopPropagation();
      event.preventDefault();
      const next = stop.current === null ? 0 : stop.current + (event.key === 'ArrowRight' ? 1 : -1);
      stop.current = Math.max(0, Math.min(inspection.stops - 1, next));
      inspection.show(chart, stop.current);
    }
  }

  const canvas = (
    <div ref={host} role="img" aria-label={ariaLabel} className={cn('w-full', brushable && 'touch-none')} style={{ height }} />
  );
  if (!inspection) return canvas;
  return (
    <div
      ref={frame}
      role="group"
      tabIndex={0}
      aria-label={`${ariaLabel ?? 'Chart'}. Left and Right arrow keys inspect samples, Escape clears.`}
      onKeyDown={inspectByKey}
      onBlur={clear}
      className={cn('min-w-0 rounded-sm', FOCUS)}
    >
      {canvas}
    </div>
  );
}

/** Tooltip chrome shared by every chart. */
function tooltipBox(token: Token): TooltipComponentOption {
  return {
    appendToBody: true,
    confine: true,
    transitionDuration: 0,
    hideDelay: 0,
    padding: 0,
    borderWidth: 1,
    borderColor: token('--border'),
    backgroundColor: token('--bg'),
    textStyle: { color: token('--text'), fontFamily: token('--font-sans'), fontSize: 12, lineHeight: 16 },
    extraCssText: 'border-radius:6px;box-shadow:var(--overlay-shadow)',
  };
}

const axisText = (token: Token) => ({ color: token('--muted'), fontFamily: token('--font-sans'), fontSize: 11 });

const { encodeHTML } = echarts.format;

/** A sampled value as its quantity reads; an absent sample is a dash, never zero. */
function readingText(value: number | null, quantity: Quantity): string {
  return value === null ? '—' : formatQuantity(value, quantity);
}

/** Tooltip markup is an HTML string, so every authored label passes through `encodeHTML`. */
function tipRow(label: string, value: string, swatch = '', attributes = ''): string {
  const mark = swatch && `<span class="inline-block h-2 w-2 shrink-0 rounded-[1px]" style="background-color:${swatch}"></span>`;
  return `<div class="flex items-center gap-1.5" ${attributes}>${mark}<span class="min-w-0 flex-1 truncate text-[var(--muted)]">${encodeHTML(label)}</span><span class="pl-3 font-medium">${encodeHTML(value)}</span></div>`;
}

function sampleRow(id: string, label: string, value: number | null, quantity: Quantity, color: string): string {
  return tipRow(label, readingText(value, quantity), color, `data-series-key="${encodeHTML(id)}" data-value="${value ?? ''}"`);
}

/** Names the chart a tooltip belongs to: synchronized charts show theirs together in the document body. */
function plotLabelAttribute(plotLabel?: string): string {
  return plotLabel === undefined ? '' : `data-plot-label="${encodeHTML(plotLabel)}"`;
}

function tipHtml(title: string, rows: string, atMs?: number, plotLabel?: string): string {
  return `<div role="status" data-plot-readout ${plotLabelAttribute(plotLabel)} data-at="${atMs ?? ''}" class="min-w-[180px] max-w-[320px] px-3 py-2 tabular-nums"><div class="mb-1 truncate font-semibold">${encodeHTML(title)}</div>${rows}</div>`;
}

/* ── Time plots ────────────────────────────────────────────────────────── */

/** Height the time axis adds under a plot. */
const TIME_AXIS_HEIGHT = 16;
/** Left margin of synchronized charts, so their time axes line up whatever their labels say. */
const SYNCED_LEFT = 64;

/** Line patterns by position, so lines of like colour stay apart. */
export const DASHES: readonly ('solid' | number[])[] = ['solid', [4, 2], [2, 2], [6, 2, 2, 2], [1, 2]];
const TIMELINE_COLORS = ['var(--declare)', 'var(--danger)', ...SERIES_COLORS.slice(1)] as const;

interface DrawnPoint {
  readonly atMs: number;
  readonly value: number | null;
}

/** Points inside the plot in time order; a value that is not finite is a gap. */
function drawnPoints(series: PlotSeries, plot: TimePlot): DrawnPoint[] {
  const minMs = Date.parse(plot.from);
  const maxMs = Date.parse(plot.to);
  return series.points
    .map((point) => ({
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

const CLOCK = { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' } as const;
const DAY_MS = 24 * 60 * 60_000;

/** The bucket a sample covers, clipped to the plot, or its exact instant when it stands alone → "13:50 – 14:00 UTC". */
function sampleLabel(plot: TimePlot, times: readonly number[], atMs: number, timeZone: TimeZoneMode): string {
  const [minMs, maxMs] = [Date.parse(plot.from), Date.parse(plot.to)];
  const exact = plot.intervalMs === null || times.length === 1;
  const fromMs = exact ? atMs : Math.max(atMs, minMs);
  const toMs = exact ? atMs : Math.min(atMs + (plot.intervalMs ?? 0), maxMs);
  const format = new Intl.DateTimeFormat('en-US', {
    ...CLOCK,
    ...(exact && { year: 'numeric' }),
    ...((exact || maxMs - minMs > DAY_MS) && { month: 'short', day: 'numeric' }),
    ...((exact || fromMs % 60_000 !== 0 || toMs % 60_000 !== 0) && { second: '2-digit' }),
    ...((fromMs % 1000 !== 0 || toMs % 1000 !== 0) && { fractionalSecondDigits: 3 }),
    timeZone: timeZone === 'utc' ? 'UTC' : undefined,
  });
  return `${exact ? format.format(atMs) : format.formatRange(fromMs, toMs)} ${timeZone === 'utc' ? 'UTC' : 'Local'}`;
}

/** Clock time of an instant in the viewer's zone → "14:05" / "14:05 UTC". */
export function fmtClock(ms: number, timeZone: TimeZoneMode): string {
  const text = new Intl.DateTimeFormat('en-US', { ...CLOCK, timeZone: timeZone === 'utc' ? 'UTC' : undefined }).format(ms);
  return timeZone === 'utc' ? `${text} UTC` : text;
}

/** ECharts picks the tick level; each level reads only as finely as it needs. */
const TICK_FORMAT = {
  year: '{yyyy}',
  month: '{MMM} {d}',
  day: '{MMM} {d}',
  hour: '{HH}:{mm}',
  minute: '{HH}:{mm}',
  second: '{HH}:{mm}:{ss}',
  millisecond: '{HH}:{mm}:{ss}.{SSS}',
};

/**
 * Bars share one row per sample time because ECharts stacks a time axis by
 * position. The outer end of each stack is rounded.
 */
function barSeries(
  plot: TimePlot,
  lines: readonly (readonly DrawnPoint[])[],
  times: readonly number[],
  xOf: (atMs: number) => number,
  colors: readonly string[],
): BarSeriesOption[] {
  const values = lines.map((points) => {
    // ponytail: a series repeating one time draws its first sample, as the tooltip reads it.
    const byTime = new Map([...points].reverse().map((point) => [point.atMs, point.value]));
    return times.map((atMs) => byTime.get(atMs) ?? null);
  });
  const outermost = times.map((_, at) => values.reduce((top, row, index) => ((row[at] ?? 0) > 0 ? index : top), -1));
  return plot.series.map((series, index) => ({
    type: 'bar',
    id: series.id,
    name: series.label,
    stack: plot.stacked ? 'total' : undefined,
    barMaxWidth: 18,
    barMinWidth: 4,
    barCategoryGap: '12%',
    itemStyle: { color: colors[index % colors.length], opacity: 0.85 },
    data: times.map((atMs, at) => {
      const value = values[index][at];
      const rounded = value !== null && value > 0 && (!plot.stacked || outermost[at] === index);
      return { value: [xOf(atMs), value], ...(rounded && { itemStyle: { borderRadius: [2, 2, 0, 0] } }) };
    }),
  }));
}

/** Which samples have no neighbour for a line to join. */
function unjoined(values: readonly (number | null)[]): boolean[] {
  const absent = (at: number) => (values[at] ?? null) === null;
  return values.map((_, at) => !absent(at) && absent(at - 1) && absent(at + 1));
}

/** Lines break at a null sample; a sample with no neighbour to join keeps a symbol, or it would not be drawn. */
function lineSeries(
  plot: TimePlot,
  lines: readonly (readonly DrawnPoint[])[],
  xOf: (atMs: number) => number,
  colors: readonly string[],
  compact: boolean,
): LineSeriesOption[] {
  return plot.series.map((series, index) => {
    const points = lines[index];
    const alone = unjoined(points.map(({ value }) => value));
    const symbols = alone.includes(true);
    const color = colors[index % colors.length];
    return {
      type: 'line',
      id: series.id,
      name: series.label,
      showSymbol: symbols,
      symbol: 'circle',
      symbolSize: compact ? 3 : 5,
      connectNulls: false,
      itemStyle: { color },
      lineStyle: { color, width: compact ? 1.5 : 2, type: compact ? 'solid' : DASHES[(series.dash ?? index) % DASHES.length] },
      ...(plot.area && { areaStyle: { color, opacity: 0.08 } }),
      data: points.map(({ atMs, value }, at) => ({
        value: [xOf(atMs), value],
        ...(symbols && !alone[at] && { symbol: 'none' }),
      })),
    };
  });
}

/**
 * The marks, axes, tooltip and brush every time plot shares. `compact` drops
 * the axes for a table cell. `partial` says some series are not drawn, so the
 * sum of the rest is not called the total.
 */
function TimeCanvas({
  plot,
  colors,
  height,
  ariaLabel,
  timeZone,
  partial = false,
  compact = false,
  timeAxis = true,
  syncKey,
  onBrush,
}: {
  readonly plot: TimePlot;
  readonly colors: readonly string[];
  readonly height: number;
  readonly ariaLabel?: string;
  readonly timeZone: TimeZoneMode;
  readonly partial?: boolean;
  readonly compact?: boolean;
  readonly timeAxis?: boolean;
  readonly syncKey?: string;
  readonly onBrush?: BrushHandler;
}) {
  const minMs = Date.parse(plot.from);
  const maxMs = Date.parse(plot.to);
  // The range ends before `to`; a tick there would label the next period and be cut off.
  const axisEndMs = maxMs - 1;
  const lines = plot.series.map((series) => drawnPoints(series, plot));
  const times = [...new Set(lines.flatMap((points) => points.map(({ atMs }) => atMs)))].sort((a, b) => a - b);
  // A bucket is drawn and inspected at its middle.
  const xOf = (atMs: number) => atMs + (plot.intervalMs ?? 0) / 2;
  const values = lines.flatMap((points) => points.flatMap(({ value }) => (value === null ? [] : [value])));
  const { quantity } = plot.series[0];

  function tooltip(params: unknown): string {
    const [sample] = params as { value: [number, number | null] }[];
    const atMs = times.find((ms) => xOf(ms) === sample.value[0]);
    if (atMs === undefined) return '';
    const label = sampleLabel(plot, times, atMs, timeZone);
    const readings = lines.map((points) => points.find((point) => point.atMs === atMs)?.value ?? null);
    if (compact) {
      const text = plot.series.map((series, index) => readingText(readings[index], series.quantity)).join(' ');
      return `<div role="status" data-plot-readout ${plotLabelAttribute(ariaLabel)} class="flex gap-2 px-2 py-0.5 tabular-nums"><span class="text-[var(--muted)]">${encodeHTML(label)}</span><span class="font-medium">${encodeHTML(text)}</span></div>`;
    }
    const rows = plot.series.map((series, index) =>
      sampleRow(series.id, series.label, readings[index], series.quantity, colors[index % colors.length]),
    );
    if (plot.mark === 'bar' && plot.stacked && rows.length > 1) {
      const total = readings.reduce((sum, value) => (value === null ? sum : (sum ?? 0) + value), null);
      const row = tipRow(partial ? 'Total shown' : 'Total', readingText(total, quantity));
      rows.push(`<div class="mt-1 border-t border-[var(--border)] pt-1">${row}</div>`);
    }
    return tipHtml(label, rows.join(''), atMs, ariaLabel);
  }

  function option(token: Token, dragging: boolean): ChartOption {
    const resolved = colors.map(token);
    return {
      useUTC: timeZone === 'utc',
      grid: compact
        ? { left: 1, right: 1, top: 2, bottom: 2, outerBoundsMode: 'none' }
        : {
            left: syncKey ? SYNCED_LEFT : 0,
            right: 8,
            top: 8,
            bottom: syncKey ? (timeAxis ? TIME_AXIS_HEIGHT : 0) + 4 : 0,
            outerBoundsMode: syncKey ? 'none' : 'same',
            outerBoundsContain: 'axisLabel',
          },
      xAxis: {
        type: 'time',
        show: !compact,
        min: minMs,
        max: axisEndMs,
        // By default ECharts widens the axis to fit bar bands, and a lone bar's band is 80% of the plot.
        containShape: false,
        splitNumber: 5,
        axisLine: { lineStyle: { color: token('--border') } },
        axisTick: { show: false },
        splitLine: { show: false },
        axisLabel: { ...axisText(token), show: timeAxis, hideOverlap: true, formatter: TICK_FORMAT },
      },
      yAxis: {
        type: 'value',
        show: !compact,
        min: values.some((value) => value < 0) ? undefined : 0,
        splitNumber: 2,
        minInterval: values.every(Number.isInteger) ? 1 : 0,
        axisLine: { show: false },
        axisTick: { show: false },
        splitLine: { lineStyle: { color: token('--border-soft') } },
        axisLabel: { ...axisText(token), formatter: (value: number) => formatQuantity(value, quantity) },
      },
      tooltip: {
        ...tooltipBox(token),
        // A drag shows only its range.
        show: !dragging,
        trigger: 'axis',
        // Confined to a table cell, the tooltip would cover the line it describes.
        confine: !compact,
        axisPointer: {
          type: 'line',
          snap: true,
          label: { show: false },
          lineStyle: { color: token('--text'), width: 1, type: 'solid' },
        },
        formatter: tooltip,
      },
      ...(onBrush && {
        toolbox: { show: false },
        brush: {
          xAxisIndex: 0,
          brushType: 'lineX',
          brushMode: 'single',
          transformable: false,
          brushStyle: {
            color: echarts.color.modifyAlpha(token('--declare'), 0.18),
            borderColor: token('--declare'),
            borderWidth: 1,
          },
          outOfBrush: {},
        },
      }),
      series: plot.mark === 'bar' ? barSeries(plot, lines, times, xOf, resolved) : lineSeries(plot, lines, xOf, resolved, compact),
    };
  }

  /** An edge at the extent keeps the plot's exact bound. */
  function instant(ms: number): string {
    if (ms <= minMs) return plot.from;
    return ms >= axisEndMs ? plot.to : new Date(Math.round(ms)).toISOString();
  }

  function inspect(chart: echarts.EChartsType, stop: number) {
    const x = chart.convertToPixel({ xAxisIndex: 0 }, Math.max(minMs, Math.min(maxMs, xOf(times[stop]))));
    chart.dispatchAction({ type: 'updateAxisPointer', x, y: height / 2 });
  }

  function brushed(fromMs: number, toMs: number) {
    const [from, to] = [instant(fromMs), instant(toMs)];
    if (Date.parse(from) < Date.parse(to)) onBrush?.(from, to);
  }

  return (
    <ChartCanvas
      option={option}
      height={height}
      ariaLabel={ariaLabel}
      syncKey={syncKey}
      inspection={compact ? undefined : { stops: times.length, show: inspect }}
      onRange={onBrush && brushed}
    />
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

export interface TimePlotProps {
  readonly plot: TimePlot;
  readonly onBrush?: BrushHandler;
  readonly height?: number;
  readonly ariaLabel?: string;
  readonly timeZone?: TimeZoneMode;
  /** Charts with the same key share their cursor and tooltip time. */
  readonly syncKey?: string;
}

/**
 * A compact timeline of a few fixed measurements: by default the second series
 * reads as failure. Of several synchronized lanes only the lowest needs `timeAxis`.
 */
export function TimelineChart({
  plot,
  onBrush,
  height = 128,
  ariaLabel,
  timeZone,
  syncKey,
  colors = TIMELINE_COLORS,
  timeAxis = true,
  legend = true,
  partial,
}: TimePlotProps & {
  /** Series colors as `var(--token)` references. */
  readonly colors?: readonly string[];
  /** Whether the time axis is labelled. */
  readonly timeAxis?: boolean;
  /** Off when the caller names the series beside its own heading. */
  readonly legend?: boolean;
  /** Whether the caller hides some series, so a stack's sum is not called the total. */
  readonly partial?: boolean;
}) {
  if (!hasSamples(plot)) return <PlotEmpty height={height} />;
  return (
    <div className="select-none">
      {legend && (
        <div
          className="mb-1 flex min-h-4 flex-wrap items-center gap-3 text-[11px] text-[var(--muted)]"
          style={syncKey ? { paddingLeft: SYNCED_LEFT } : undefined}
        >
          {plot.series.map((series, index) => (
            <span key={series.id} data-legend-series={series.id} className="inline-flex items-center gap-1">
              <Swatch color={colors[index % colors.length]} />
              {series.label}
            </span>
          ))}
        </div>
      )}
      <TimeCanvas
        plot={plot}
        colors={colors}
        height={height + (timeAxis ? TIME_AXIS_HEIGHT : 0)}
        ariaLabel={ariaLabel}
        timeZone={timeZone ?? readTimeZoneMode()}
        timeAxis={timeAxis}
        partial={partial}
        syncKey={syncKey}
        onBrush={onBrush}
      />
    </div>
  );
}

/** One curve over a numeric axis, such as a step or time since a start. */
export interface Curve {
  readonly id: string;
  readonly label: string;
  /** A `var(--token)` reference. */
  readonly color: string;
  readonly symbol?: 'circle' | 'rect' | 'diamond';
  /** Position that picks the line's dash; solid when absent. */
  readonly dash?: number;
  /** In drawing order, with x never decreasing. A null y is a gap. */
  readonly points: readonly { readonly x: number; readonly y: number | null }[];
}

/** Curves over one numeric axis. The caller names them, because it also says what each last recorded. */
export function CurveChart({
  curves,
  height,
  ariaLabel,
  formatX,
  formatY,
  xRange,
  fromZero = false,
  syncKey,
}: {
  readonly curves: readonly Curve[];
  readonly height: number;
  readonly ariaLabel: string;
  readonly formatX: (x: number) => string;
  readonly formatY: (y: number) => string;
  /** The axis's bounds, so charts one above another line up; the curves' own extent when absent. */
  readonly xRange?: readonly [min: number, max: number];
  readonly fromZero?: boolean;
  /** Charts with the same key share their cursor. */
  readonly syncKey?: string;
}) {
  const stops = [...new Set(curves.flatMap(({ points }) => points.map(({ x }) => x)))].sort((a, b) => a - b);
  if (!curves.some(({ points }) => points.some(({ y }) => y !== null))) {
    return (
      <div className="flex items-center justify-center text-[12px] text-[var(--muted)]" style={{ height }}>
        No recorded points
      </div>
    );
  }

  function tooltip(params: unknown): string {
    const samples = params as { seriesIndex: number; value: [number, number | null] }[];
    // One x recorded more than once reads as its last recording.
    const last = new Map(samples.map(({ seriesIndex, value }) => [seriesIndex, value]));
    const rows = [...last].map(([index, [, y]]) => {
      const { id, label, color } = curves[index];
      const text = y === null ? 'No sample' : formatY(y);
      return tipRow(label, text, color, `data-series-key="${encodeHTML(id)}" data-value="${y ?? ''}"`);
    });
    const [[, [x]]] = last;
    return tipHtml(formatX(x), rows.join(''), x, ariaLabel);
  }

  function option(token: Token): ChartOption {
    return {
      grid: {
        left: syncKey ? SYNCED_LEFT : 0,
        right: 12,
        top: 8,
        bottom: syncKey ? TIME_AXIS_HEIGHT + 4 : 0,
        outerBoundsMode: syncKey ? 'none' : 'same',
        outerBoundsContain: 'axisLabel',
      },
      xAxis: {
        type: 'value',
        min: xRange?.[0] ?? stops[0],
        max: xRange?.[1] ?? stops.at(-1),
        splitNumber: 4,
        axisLine: { onZero: false, lineStyle: { color: token('--border') } },
        axisTick: { show: false },
        splitLine: { show: false },
        axisLabel: { ...axisText(token), hideOverlap: true, formatter: formatX },
      },
      yAxis: {
        type: 'value',
        scale: !fromZero,
        splitNumber: 3,
        axisLine: { show: false },
        axisTick: { show: false },
        splitLine: { lineStyle: { color: token('--border-soft') } },
        axisLabel: { ...axisText(token), formatter: formatY },
      },
      tooltip: {
        ...tooltipBox(token),
        trigger: 'axis',
        axisPointer: {
          type: 'line',
          snap: true,
          label: { show: false },
          lineStyle: { color: token('--text'), width: 1, type: 'solid' },
        },
        formatter: tooltip,
      },
      series: curves.map(({ id, label, color, symbol, dash = 0, points }): LineSeriesOption => {
        const alone = unjoined(points.map(({ y }) => y));
        // The last point carries the curve's symbol, which tells curves apart without color.
        const marked = (at: number) => alone[at] || (symbol !== undefined && at === points.length - 1);
        const ink = token(color);
        return {
          type: 'line',
          id,
          name: label,
          showSymbol: true,
          symbol: symbol ?? 'circle',
          symbolSize: symbol ? 7 : 5,
          connectNulls: false,
          itemStyle: { color: ink },
          lineStyle: { color: ink, width: 2, type: DASHES[dash % DASHES.length] },
          data: points.map(({ x, y }, at) => ({ value: [x, y], ...(!marked(at) && { symbol: 'none' }) })),
        };
      }),
    };
  }

  function inspect(chart: echarts.EChartsType, stop: number) {
    chart.dispatchAction({ type: 'updateAxisPointer', x: chart.convertToPixel({ xAxisIndex: 0 }, stops[stop]), y: height / 2 });
  }

  return (
    <ChartCanvas
      option={option}
      height={height}
      ariaLabel={ariaLabel}
      syncKey={syncKey}
      inspection={{ stops: stops.length, show: inspect }}
    />
  );
}

/** Many comparable series, with the full extent and a legend that says when some are not drawn. */
export function MultiSeriesChart({ plot, onBrush, height = 132, ariaLabel, timeZone, syncKey }: TimePlotProps) {
  if (!hasSamples(plot)) return <PlotEmpty height={height} />;
  const zone = timeZone ?? readTimeZoneMode();
  const drawn: TimePlot = { ...plot, series: plot.series.slice(0, MAX_SERIES) };
  return (
    <div className="grid min-w-0 gap-1.5 select-none">
      <TimeCanvas
        plot={drawn}
        colors={SERIES_COLORS}
        height={height + TIME_AXIS_HEIGHT}
        ariaLabel={ariaLabel}
        timeZone={zone}
        partial={plot.series.length > MAX_SERIES}
        syncKey={syncKey}
        onBrush={onBrush}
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
        <span className="font-mono text-[10.5px]">
          {fmtTimestamp(plot.from, zone)} → {fmtTimestamp(plot.to, zone)}
        </span>
      </div>
    </div>
  );
}

/** One line per series, small enough for a table cell. Pointing at it reads the nearest sample. */
export function Sparkline({
  plot,
  ariaLabel,
  colors = SERIES_COLORS,
  className,
}: {
  readonly plot: TimePlot;
  readonly ariaLabel: string;
  /** Series colors as `var(--token)` references. */
  readonly colors?: readonly string[];
  readonly className?: string;
}) {
  return (
    <div className={cn('inline-block w-[70px] align-middle', className)}>
      {plot.series.length > 0 && (
        <TimeCanvas
          plot={plot}
          colors={colors}
          height={24}
          ariaLabel={ariaLabel}
          timeZone={readTimeZoneMode()}
          compact
        />
      )}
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

/** The first named column holding a value that is not a number. */
function textualColumn(table: PlotTable, names: readonly string[]): string | undefined {
  return names.find((name) => {
    const index = columnIndex(table, name);
    return table.rows.some((row) => row[index] !== null && !Number.isFinite(numeric(row[index])));
  });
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
const CATEGORY_BAR_HEIGHT = 14;
const CATEGORY_GAP = 8;

/** Horizontal bars: every requested column for each category. */
function CategoryBarChart({
  table,
  visualization,
  quantity,
  ariaLabel,
}: {
  readonly table: PlotTable;
  readonly visualization: Extract<Visualization, { type: 'bar' }>;
  readonly quantity: Quantity;
  readonly ariaLabel: string;
}) {
  const rows = barRows(table, visualization.x, visualization.y);
  const drawn = rows.slice(0, MAX_BAR_ROWS);
  const names = visualization.y;
  const signs = drawn.flatMap((row) => row.values.map((value) => Math.sign(value ?? 0)));

  function option(token: Token): ChartOption {
    return {
      grid: { left: 0, right: 0, top: 0, bottom: 0, outerBoundsMode: 'same', outerBoundsContain: 'axisLabel' },
      xAxis: {
        type: 'value',
        // Room for the value written past the end of the longest bar.
        boundaryGap: [signs.includes(-1) ? '15%' : 0, signs.includes(1) ? '15%' : 0],
        axisLabel: { show: false },
        splitLine: { show: false },
      },
      yAxis: {
        type: 'category',
        inverse: true,
        data: drawn.map((row) => row.label),
        axisLine: { show: false, onZero: false },
        axisTick: { show: false },
        axisLabel: { ...axisText(token), color: token('--text'), interval: 0, width: 160, overflow: 'truncate' },
      },
      tooltip: {
        ...tooltipBox(token),
        trigger: 'item',
        formatter(params) {
          const { seriesIndex = 0, dataIndex } = Array.isArray(params) ? params[0] : params;
          const name = names[seriesIndex];
          const row = drawn[dataIndex];
          const color = SERIES_COLORS[seriesIndex % SERIES_COLORS.length];
          return tipHtml(row.label, sampleRow(name, name, row.values[seriesIndex], quantity, color), undefined, ariaLabel);
        },
      },
      series: names.map((name, index) => ({
        type: 'bar',
        name,
        barMaxWidth: 10,
        barGap: '20%',
        itemStyle: { color: token(SERIES_COLORS[index % SERIES_COLORS.length]), opacity: 0.85 },
        data: drawn.map((row) => {
          const value = row.values[index];
          return { value, label: { position: value !== null && value < 0 ? 'left' : 'right' } };
        }),
        label: {
          ...axisText(token),
          show: true,
          formatter: ({ dataIndex }) => readingText(drawn[dataIndex].values[index], quantity),
        },
      })),
    };
  }

  function inspect(chart: echarts.EChartsType, stop: number) {
    chart.dispatchAction({ type: 'showTip', seriesIndex: stop % names.length, dataIndex: Math.floor(stop / names.length) });
  }

  return (
    <div className="grid min-w-0 gap-1">
      {names.length > 1 && (
        <div className="flex flex-wrap gap-2 text-[11px] text-[var(--muted)]">
          {names.map((name, index) => (
            <span key={name} data-legend-series={name} className="inline-flex items-center gap-1">
              <Swatch color={SERIES_COLORS[index % SERIES_COLORS.length]} />
              {name}
            </span>
          ))}
        </div>
      )}
      <ChartCanvas
        option={option}
        height={drawn.length * (names.length * CATEGORY_BAR_HEIGHT + CATEGORY_GAP)}
        ariaLabel={ariaLabel}
        inspection={{ stops: drawn.length * names.length, show: inspect }}
      />
      {rows.length > MAX_BAR_ROWS && (
        <p className="m-0 text-[11px] text-[var(--muted)]">
          Showing {MAX_BAR_ROWS} of {rows.length} categories
        </p>
      )}
    </div>
  );
}

/** One result cell as text; an object or list is its JSON. */
export function cellText(cell: unknown): string {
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

/** The rows behind a drawn chart, closed until asked for. */
function ResultDetails({ table }: { readonly table: PlotTable }) {
  const summaryId = useId();
  return (
    <details className="mt-2 text-[12px]" aria-labelledby={summaryId}>
      <summary id={summaryId} className="cursor-pointer text-[var(--muted)]">
        Result table ({table.rows.length} rows)
      </summary>
      <ResultTable table={table} />
    </details>
  );
}

function TruncatedNote() {
  return (
    <p className="m-0 mt-1 text-[11px] text-[var(--warn-text)]">Result truncated: only the returned rows are shown.</p>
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
  /** Pixels a time plot is tall, without its axis. */
  readonly height?: number;
}

/** One executed query or chart, drawn as authored, or the reason it is not. */
export function OutcomeView({ title, outcome, chart, range, timeZone, onBrush, height = 120 }: OutcomeViewProps) {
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
  const truncated = table.truncated ? <TruncatedNote /> : null;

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

  const textual = textualColumn(table, visualization.y);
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
        <MultiSeriesChart plot={plot} ariaLabel={title} timeZone={timeZone} onBrush={onBrush} height={height} />
      ) : (
        visualization.type === 'bar' && (
          <CategoryBarChart table={table} visualization={visualization} quantity={quantity} ariaLabel={title} />
        )
      )}
      {truncated}
      <ResultDetails table={table} />
    </>
  );
}

/** Verdict series in stacking order, each in its status color. */
const VERDICTS = [
  { value: 'passed', label: 'Passed', color: 'var(--ok)' },
  { value: 'failed', label: 'Failed', color: 'var(--failure)' },
  { value: 'inconclusive', label: 'Inconclusive', color: 'var(--warn)' },
] as const;

/** Series as a card draws them: verdicts by status, a lone series in the bar color, others by palette order. */
function cardSeries(plot: TimePlot, labels: Readonly<Record<string, string>>): { plot: TimePlot; colors: readonly string[] } {
  const verdicts = VERDICTS.flatMap(({ value, label, color }) =>
    plot.series.filter((series) => series.label === value).map((series) => ({ series: { ...series, label }, color })),
  );
  if (verdicts.length === plot.series.length) {
    return { plot: { ...plot, series: verdicts.map(({ series }) => series) }, colors: verdicts.map(({ color }) => color) };
  }
  const series = plot.series.slice(0, MAX_SERIES).map((each) => ({ ...each, label: labels[each.label] ?? each.label }));
  return { plot: { ...plot, series }, colors: series.length === 1 ? ['var(--series-3)'] : SERIES_COLORS };
}

/** The time plot an outcome holds, or null when `OutcomeView` has to draw it or say why it cannot. */
function outcomePlot(outcome: ExecutionOutcome, chart: ChartDefinition | null | undefined, range: ResolvedRange) {
  if (outcome.state !== 'populated' || chart?.visualization.type !== 'timeseries') return null;
  const { visualization } = chart;
  const table = extractPlotTable(outcome.result);
  if (!table || table.rows.length === 0 || missingColumns(table, visualization).length > 0) return null;
  if (textualColumn(table, visualization.y) !== undefined) return null;
  const plot = authoredPlot(table, visualization, { kind: 'metric', unit: chart.unit ?? null }, range);
  return plot && { table, plot };
}

/** Most series named beside the title; more move below the plot. */
const MAX_HEADER_LEGEND = 4;
const CARD_PLOT_HEIGHT = 112;

/**
 * One executed chart under its own title row, with the legend and `action`
 * beside the title. Results without a time axis fall back to `OutcomeView`.
 */
export function OutcomeCard({
  title,
  outcome,
  chart,
  range,
  timeZone,
  intervalMs = null,
  labels = {},
  action,
}: Omit<OutcomeViewProps, 'onBrush' | 'height'> & {
  /** The server's bucket width, when the chart is known to use it. */
  readonly intervalMs?: number | null;
  /** Display names for series, by the name the query returned. */
  readonly labels?: Readonly<Record<string, string>>;
  readonly action?: ReactNode;
}) {
  const drawn = useMemo(() => outcomePlot(outcome, chart, range), [outcome, chart, range]);
  const card = drawn && cardSeries({ ...drawn.plot, intervalMs }, labels);
  const hidden = drawn && card ? drawn.plot.series.length - card.plot.series.length : 0;
  const legend = card && (
    <span className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[12px] text-[var(--muted)]">
      {card.plot.series.map((series, index) => (
        <span key={series.id} data-legend-series={series.id} className="inline-flex items-center gap-1">
          <Swatch color={card.colors[index % card.colors.length]} />
          {series.label}
        </span>
      ))}
      {hidden > 0 && (
        <span>
          Showing {card.plot.series.length} of {card.plot.series.length + hidden} series
        </span>
      )}
    </span>
  );
  const legendInHeader = card !== null && card.plot.series.length <= MAX_HEADER_LEGEND;
  return (
    <article className="min-w-0">
      <header className="flex min-h-[43px] items-center gap-2 py-1.5">
        <div className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-x-3 gap-y-1">
          <h3 className="m-0 min-w-0 truncate text-[13px] font-semibold text-[var(--text)]" title={title}>
            {title}
          </h3>
          {legendInHeader && legend}
        </div>
        {action}
      </header>
      {drawn && card ? (
        <>
          {hasSamples(card.plot) ? (
            <TimeCanvas
              plot={card.plot}
              colors={card.colors}
              height={CARD_PLOT_HEIGHT + TIME_AXIS_HEIGHT}
              ariaLabel={title}
              timeZone={timeZone}
              partial={hidden > 0}
            />
          ) : (
            <PlotEmpty height={CARD_PLOT_HEIGHT} />
          )}
          {!legendInHeader && <div className="mt-2">{legend}</div>}
          {drawn.table.truncated && <TruncatedNote />}
          <ResultDetails table={drawn.table} />
        </>
      ) : (
        <OutcomeView title={title} outcome={outcome} chart={chart} range={range} timeZone={timeZone} />
      )}
    </article>
  );
}
