import { useMemo } from 'react';
import type { EChartsOption } from 'echarts';
import { EChart } from '~/components/EChart';
import { getChartPalette, useThemeMode } from '~/lib/chartTheme';

/** One named series; a `null` value is a gap (no sample), never a zero. */
export type Series = { label: string; values: readonly (number | null | undefined)[] };

const DASHES = ['solid', 'dashed', 'dotted', [9, 3, 2, 3], [1, 3]] as const;
const SYMBOLS = ['circle', 'rect', 'triangle', 'diamond', 'pin'] as const;

/**
 * A small timeseries for the settings pages: lines, or bars stacked per
 * sample when `bars` is set. Each series keeps the brand order of colour,
 * and a line its own dash and marker, mirrored in the legend, so no line is
 * told apart by colour alone. A legend entry hides or shows its series.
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
}) {
  const themeMode = useThemeMode();
  const option = useMemo<EChartsOption>(() => {
    const palette = getChartPalette(themeMode);
    const colors = [palette.declare, palette.observe, palette.series3, palette.series4, palette.series5, palette.warn, palette.muted];
    const mono = 'JetBrains Mono, monospace';
    const axisLabel = { color: palette.muted, fontSize: 10, fontFamily: mono };
    return {
      animationDuration: 150,
      color: colors,
      grid: { top: 26, right: 14, bottom: 48, left: 56 },
      legend: { bottom: 0, left: 0, icon: bars ? 'rect' : undefined, itemWidth: bars ? 10 : 26, itemHeight: 10, textStyle: { color: palette.text, fontSize: 12, fontFamily: 'Inter, sans-serif' } },
      tooltip: {
        trigger: 'axis',
        confine: true,
        axisPointer: { type: bars ? 'shadow' : 'line' },
        backgroundColor: palette.tooltipBg,
        borderColor: palette.tooltipBorder,
        textStyle: { color: palette.text, fontSize: 11, fontFamily: mono },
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
                label: { formatter: threshold.label, position: 'insideEndTop' as const, color: palette.muted, fontSize: 10, fontFamily: mono },
                data: [{ yAxis: threshold.value }],
              }
            : undefined;
        return bars
          ? { name: one.label, type: 'bar' as const, stack: 'total', barMaxWidth: 18, markLine, data }
          : { name: one.label, type: 'line' as const, connectNulls: false, symbol: SYMBOLS[index % SYMBOLS.length], symbolSize: 5, lineStyle: { width: 1.6, type: DASHES[index % DASHES.length] as 'solid' }, markLine, data };
      }),
    };
  }, [x, series, xFormat, yFormat, unit, bars, threshold, themeMode]);
  return (
    <figure className="m-0" role="img" aria-label={`${label}, ${unit}`}>
      <EChart option={option} height={height} themeMode={themeMode} />
    </figure>
  );
}
