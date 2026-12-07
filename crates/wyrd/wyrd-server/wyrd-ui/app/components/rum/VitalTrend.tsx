import { useMemo } from 'react';
import type { EChartsOption } from 'echarts';
import { EChart } from '~/components/EChart';
import { getChartPalette, useThemeMode } from '~/lib/chartTheme';

/**
 * One vital's p75 per bucket over the window. `values` holds one slot per
 * bucket at `x`; a bucket nothing was measured in is `null` and draws as a
 * gap at its own time, never a zero.
 */
export function VitalTrend({ label, x, values, format }: { label: string; x: readonly number[]; values: readonly (number | null)[]; format: (value: number | null) => string }) {
  const themeMode = useThemeMode();
  const option = useMemo<EChartsOption>(() => {
    const palette = getChartPalette(themeMode);
    const axisLabel = { color: palette.muted, fontSize: 10, fontFamily: 'JetBrains Mono, monospace' };
    return {
      animationDuration: 150,
      grid: { top: 14, right: 10, bottom: 22, left: 48 },
      tooltip: {
        trigger: 'axis',
        confine: true,
        backgroundColor: palette.tooltipBg,
        borderColor: palette.tooltipBorder,
        textStyle: { color: palette.text, fontSize: 11, fontFamily: 'JetBrains Mono, monospace' },
        valueFormatter: (value) => format(typeof value === 'number' ? value : null),
      },
      xAxis: { type: 'time', min: x[0], max: x[x.length - 1], axisLine: { lineStyle: { color: palette.grid } }, axisTick: { show: false }, axisLabel },
      yAxis: { type: 'value', splitNumber: 2, splitLine: { lineStyle: { color: palette.grid } }, axisLabel: { ...axisLabel, formatter: (value: number) => format(value) } },
      series: [{ name: label, type: 'line', showSymbol: true, symbolSize: 4, connectNulls: false, lineStyle: { color: palette.declare, width: 1.75 }, itemStyle: { color: palette.declare }, data: x.map((at, index) => [at, values[index]]) }],
    };
  }, [label, x, values, format, themeMode]);
  return <EChart option={option} height={140} themeMode={themeMode} />;
}
