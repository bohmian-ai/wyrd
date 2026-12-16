import { useMemo } from 'react';
import type { EChartsOption } from 'echarts';
import { EChart } from '~/components/EChart';
import { SERIES_CSS_VARS, getChartPalette, resolveColorToken, useThemeMode } from '~/lib/chartTheme';

/** One named series; a `null` value is a gap (no sample), never a zero. */
export type Series = { label: string; values: readonly (number | null | undefined)[] };

/** The series colours in brand order, as theme tokens: the legend paints them directly, so server and browser render the same markup. */
const COLORS = [...SERIES_CSS_VARS, 'var(--warn)', 'var(--muted)'] as const;
const DASHES = ['solid', 'dashed', 'dotted', [9, 3, 2, 3], [1, 3]] as const;
const SYMBOLS = ['circle', 'rect', 'triangle', 'diamond', 'pin'] as const;
/** Each dash as an SVG `stroke-dasharray`, in the order of `DASHES`. */
const DASH_ARRAYS = [undefined, '5 3', '1.5 2', '9 3 2 3', '1 3'] as const;
/** Each marker drawn at (13, 5) in a 26×10 legend glyph, in the order of `SYMBOLS`. */
const MARKS = ['M10.5 5a2.5 2.5 0 1 0 5 0a2.5 2.5 0 1 0 -5 0', 'M10.5 2.5h5v5h-5z', 'M13 2l3 5.5h-6z', 'M13 1.5l3 3.5l-3 3.5l-3 -3.5z', 'M13 9l-2.5 -4a2.5 2.5 0 1 1 5 0z'] as const;

/** A legend entry's glyph: a bar's swatch, or a line's own dash and marker, so no series is told apart by colour alone. `color` is a theme token. */
function LegendGlyph({ index, color, bars }: { index: number; color: string; bars: boolean }) {
  if (bars) return <span aria-hidden="true" className="inline-block h-2.5 w-2.5 rounded-[2px]" style={{ background: color }} />;
  return (
    <svg aria-hidden="true" width="26" height="10" viewBox="0 0 26 10">
      <line x1="0" y1="5" x2="26" y2="5" style={{ stroke: color }} strokeWidth="1.6" strokeDasharray={DASH_ARRAYS[index % DASH_ARRAYS.length]} />
      <path d={MARKS[index % MARKS.length]} style={{ fill: color }} />
    </svg>
  );
}

/**
 * A small timeseries for the settings pages: lines, or bars stacked per
 * sample when `bars` is set. Each series keeps the brand order of colour,
 * and a line its own dash and marker, mirrored in the legend, so no line is
 * told apart by colour alone. A legend entry hides or shows its series.
 * Given `hidden` and `onToggle`, the caller owns that selection, so it
 * survives the chart leaving the page, and the legend is a row of buttons
 * whose pressed state names each shown series.
 * Callers pass stable formatters, or the chart is rebuilt on every render.
 */
export function SeriesChart({
  label,
  x,
  series,
  xFormat,
  yFormat,
  unit,
  bars = false,
  height = 220,
  threshold = null,
  hidden,
  onToggle,
}: {
  label: string;
  /** Sample instants in epoch milliseconds. */
  x: readonly number[];
  series: readonly Series[];
  xFormat: (ms: number) => string;
  yFormat: (value: number) => string;
  unit: string;
  bars?: boolean;
  height?: number;
  /** A labelled level drawn across the plot, such as a configured capacity; the value axis always reaches it. */
  threshold?: { value: number; label: string } | null;
  /** The labels of the series the caller hides; with `onToggle`, the caller owns the legend. */
  hidden?: ReadonlySet<string>;
  /** Hide or show the series named by `label`. */
  onToggle?: (label: string) => void;
}) {
  const themeMode = useThemeMode();
  const colors = useMemo(() => {
    const palette = getChartPalette(themeMode);
    return COLORS.map((token) => resolveColorToken(token, palette));
  }, [themeMode]);
  const option = useMemo<EChartsOption>(() => {
    const palette = getChartPalette(themeMode);
    const axisLabel = { color: palette.muted, fontSize: 10, fontFamily: palette.mono };
    return {
      animationDuration: 150,
      color: colors,
      grid: { top: 26, right: 14, bottom: 48, left: 56 },
      legend: { show: !onToggle, selected: hidden && Object.fromEntries(series.map((one) => [one.label, !hidden.has(one.label)])), bottom: 0, left: 0, icon: bars ? 'rect' : undefined, itemWidth: bars ? 10 : 26, itemHeight: 10, textStyle: { color: palette.text, fontSize: 12 } },
      tooltip: {
        trigger: 'axis',
        confine: true,
        axisPointer: { type: bars ? 'shadow' : 'line' },
        backgroundColor: palette.tooltipBg,
        borderColor: palette.tooltipBorder,
        textStyle: { color: palette.text, fontSize: 11, fontFamily: palette.sans },
        valueFormatter: (value) => (typeof value === 'number' ? `${yFormat(value)} ${unit}` : 'no sample'),
      },
      xAxis: { type: 'category', data: x.map(xFormat), boundaryGap: bars, axisLine: { lineStyle: { color: palette.grid } }, axisTick: { show: false }, axisLabel },
      yAxis: {
        type: 'value',
        name: unit,
        nameTextStyle: { ...axisLabel, align: 'right' },
        splitNumber: 4,
        max: threshold ? (extent: { max: number }) => Math.max(extent.max, threshold.value) : undefined,
        splitLine: { lineStyle: { color: palette.grid } },
        axisLabel: { ...axisLabel, formatter: (value: number) => yFormat(value) },
      },
      series: series.map((one, index) => {
        const data = one.values.map((value) => value ?? null);
        const markLine =
          threshold && index === 0
            ? {
                silent: true,
                symbol: 'none',
                lineStyle: { color: palette.warn, type: 'dashed' as const, width: 1 },
                label: { formatter: threshold.label, position: 'insideEndTop' as const, color: palette.muted, fontSize: 10, fontFamily: palette.sans },
                data: [{ yAxis: threshold.value }],
              }
            : undefined;
        return bars
          ? { name: one.label, type: 'bar' as const, stack: 'total', barMaxWidth: 18, markLine, data }
          : { name: one.label, type: 'line' as const, connectNulls: false, symbol: SYMBOLS[index % SYMBOLS.length], symbolSize: 5, lineStyle: { width: 1.6, type: DASHES[index % DASHES.length] as 'solid' }, markLine, data };
      }),
    };
  }, [x, series, xFormat, yFormat, unit, bars, threshold, themeMode, colors, hidden, onToggle !== undefined]);
  const chart = (
    <figure className="m-0" role="img" aria-label={`${label}, ${unit}`}>
      <EChart option={option} height={onToggle ? height - 28 : height} themeMode={themeMode} />
    </figure>
  );
  if (!onToggle) return chart;
  return (
    <div>
      {chart}
      <div role="group" aria-label={`${label} legend`} className="flex flex-wrap gap-x-3 gap-y-1 pt-2">
        {series.map((one, index) => (
          <button
            key={one.label}
            type="button"
            aria-pressed={!hidden?.has(one.label)}
            onClick={() => onToggle(one.label)}
            className="inline-flex cursor-pointer items-center gap-1.5 border-0 bg-transparent p-0 text-[12px] text-[var(--text)] aria-[pressed=false]:text-[var(--muted)] aria-[pressed=false]:line-through"
          >
            <LegendGlyph index={index} color={COLORS[index % COLORS.length]} bars={bars} />
            {one.label}
          </button>
        ))}
      </div>
    </div>
  );
}
