import { useMemo } from 'react';
import type { EChartsOption } from 'echarts';
import type { ChartProps } from 'wyrd-ai-ui/loaders';
import { fmtNumber } from 'wyrd-ai-ui/format';
import { recordedSeries, timeSeries } from 'wyrd-ai-ui/plot';
import { EChart } from './EChart';
import { getChartPalette, resolveColorToken, SERIES_CSS_VARS } from '~/lib/chartTheme';

interface CompactChartProps {
  chart: ChartProps;
  title?: string;
  bars?: boolean;
  colors?: Readonly<Record<string, string>>;
  headline?: { value: string; detail?: string; tone?: string };
  themeMode: 'dark' | 'light';
  height?: number;
  full?: boolean;
  /** Draw the plot alone: the caller already frames and titles it. */
  bare?: boolean;
  /** Keep the title and headline but draw no border or shadow: the page's hairlines frame it. */
  flat?: boolean;
  /** The series keys to draw; a hidden series keeps its colour. Unset draws every series. */
  shown?: ReadonlySet<string>;
  /** Set to let the reader drag across the plot: called with the absolute instants the drag spanned. */
  onRangeSelect?: (range: { from: string; to: string }) => void;
  /** Name each series under the plot, in its colour token, when there are several; the key takes its height from the plot. */
  legend?: boolean;
  /** Key the series by these typed identity columns, one line per recorded identity, instead of by `input.series`. */
  identity?: readonly string[];
}

/** The height one row of the series key takes from a plot, in CSS px. */
const LEGEND_ROW = 20;

/**
 * Renders a real `wyrd-ai-ui` `ChartProps` payload using Apache ECharts.
 * Uses a real `time` x-axis spanning the full queried `[from, to]` range so sparse
 * bursts render as accurate sharp spikes (never fat category bricks).
 */
export function WyrdChart({
  chart,
  title,
  bars = false,
  colors = {},
  headline,
  themeMode,
  height = 56,
  full = false,
  bare = false,
  flat = false,
  shown,
  onRangeSelect,
  legend = false,
  identity,
}: CompactChartProps) {
  const palette = getChartPalette(themeMode);
  const input = chart.input;
  const stacked = bars || (input.type === 'timeseries' && input.mark === 'bar');

  const { lines, xMin, xMax, labels } = useMemo(() => {
    if (chart.result.state !== 'populated' || input.type !== 'timeseries') {
      return { lines: [], xMin: undefined as number | undefined, xMax: undefined as number | undefined, labels: [] as string[] };
    }
    const ts = identity ? recordedSeries(chart.result.data, input.x, input.y[0], identity) : timeSeries(chart.result.data, input.x, input.y, input.series);
    const allXs = [...new Set(ts.flatMap((l) => l.points.map((p) => p.x)))].sort((a, b) => a - b);

    const range = input.range && 'from' in input.range ? input.range : undefined;
    const r0 = range ? Date.parse(range.from) : NaN;
    const r1 = range ? Date.parse(range.to) : NaN;
    const min = Number.isFinite(r0) ? Math.min(r0, allXs[0] ?? r0) : allXs[0];
    const max = Number.isFinite(r1) ? Math.max(r1, allXs[allXs.length - 1] ?? r1) : allXs[allXs.length - 1];

    const fmt = (ms: number) => new Date(ms).toISOString().slice(11, 16);
    const tickLabels =
      min !== undefined && max !== undefined && max > min
        ? [0, 1, 2, 3].map((i) => fmt(min + (i / 3) * (max - min)))
        : allXs.slice(0, 4).map(fmt);

    return { lines: ts, xMin: min, xMax: max, labels: tickLabels };
  }, [chart, input, identity]);

  const option = useMemo<EChartsOption>(() => {
    const series = lines.flatMap((line, idx) => {
      if (shown && !shown.has(line.key)) return [];
      const token = colors[line.label] ?? SERIES_CSS_VARS[idx % SERIES_CSS_VARS.length];
      const color = resolveColorToken(token, palette);
      const data = line.points.map((p) => ({ value: [p.x, p.y], text: p.text }));
      // A point's own text, such as a histogram's `>= bound`, replaces the bare number in the tooltip; ECharts escapes it.
      const tooltip = line.points.some((p) => p.text !== undefined)
        ? { valueFormatter: (value: unknown, at: number) => line.points[at]?.text ?? fmtNumber(Number(value)) }
        : undefined;
      if (stacked) {
        return {
          name: line.label,
          tooltip,
          type: 'bar' as const,
          stack: 'total',
          barMaxWidth: 6,
          barMinWidth: 3,
          itemStyle:
            token === 'transparent'
              ? { color: 'transparent', borderColor: palette.muted, borderWidth: 1, borderType: 'dashed' as const }
              : { color },
          data,
        };
      }
      return {
        name: line.label,
        tooltip,
        type: 'line' as const,
        showSymbol: line.points.length <= 24,
        symbolSize: 4,
        connectNulls: false,
        lineStyle: { color, width: 1.75, type: idx === 1 ? ('dashed' as const) : ('solid' as const) },
        itemStyle: { color },
        data,
      };
    });

    return {
      animationDuration: 150,
      grid: full ? { top: 14, right: 10, bottom: 22, left: 38 } : { top: 4, right: 2, bottom: 1, left: 2 },
      tooltip: {
        trigger: 'axis',
        confine: true,
        axisPointer: { type: stacked ? 'shadow' : 'line' },
        backgroundColor: palette.tooltipBg,
        borderColor: palette.tooltipBorder,
        textStyle: { color: palette.text, fontSize: 11, fontFamily: palette.sans },
      },
      xAxis: {
        type: 'time',
        min: xMin,
        max: xMax,
        show: full,
        axisLine: { lineStyle: { color: palette.grid } },
        axisLabel: { color: palette.muted, fontSize: 10, fontFamily: palette.mono },
        axisTick: { show: false },
      },
      yAxis: {
        type: 'value',
        show: full,
        splitNumber: 2,
        splitLine: { lineStyle: { color: palette.grid } },
        axisLabel: { color: palette.muted, fontSize: 10, fontFamily: palette.mono },
      },
      series,
    };
  }, [lines, xMin, xMax, colors, stacked, full, palette, shown]);

  const colorEntries = Object.entries(colors);
  const headingTitle = title ?? input.title ?? 'Chart';
  const keyed = legend && lines.length > 1;

  return (
    <div className={bare ? 'min-w-0' : flat ? 'min-w-0 px-4 py-2.5' : 'min-w-0 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3.5 py-3 shadow-[var(--card-shadow)]'}>
      <div className={bare ? 'hidden' : 'mb-1 flex flex-wrap items-baseline gap-x-2.5 gap-y-1'}>
        <h3 className="m-0 font-mono text-[11px] font-normal uppercase tracking-[0.06em] text-[var(--muted)]">
          {headingTitle}
        </h3>
        {headline && (
          <span
            className="font-mono text-[15px] tabular-nums text-[var(--text)]"
            style={headline.tone ? { color: headline.tone } : undefined}
          >
            {headline.value}
          </span>
        )}
        {headline?.detail && <span className="font-mono text-[11px] text-[var(--muted)]">{headline.detail}</span>}
        {!full && colorEntries.length > 1 && (
          <span className="ml-auto flex flex-wrap items-center gap-2.5 font-mono text-[10.5px] text-[var(--muted)]">
            {colorEntries.map(([lbl, col]) => (
              <span key={lbl} className="inline-flex items-center gap-1.5">
                <i
                  className={!stacked ? 'inline-block h-[2px] w-2.5' : 'inline-block h-2 w-2'}
                  style={
                    col === 'transparent'
                      ? { border: '1px dashed var(--muted)', background: 'transparent' }
                      : { background: col }
                  }
                />
                {lbl}
              </span>
            ))}
          </span>
        )}
      </div>

      {chart.result.state === 'populated' && lines.length > 0 ? (
        <>
          <div className={full ? '' : 'border-b border-[var(--border)]'}>
            <EChart
              option={option}
              height={keyed ? Math.max(40, height - LEGEND_ROW) : height}
              themeMode={themeMode}
              onRangeSelect={onRangeSelect && ((from, to) => onRangeSelect({ from: new Date(from).toISOString(), to: new Date(to).toISOString() }))}
            />
          </div>
          {keyed && (
            <ul aria-label="Series" className="m-0 flex list-none flex-wrap gap-x-3 gap-y-0.5 p-0 font-mono text-[10.5px] leading-5 text-[var(--muted)]">
              {lines.map((line, idx) => {
                const token = colors[line.label] ?? SERIES_CSS_VARS[idx % SERIES_CSS_VARS.length];
                return (
                  <li key={line.key} className="inline-flex items-center gap-1.5">
                    <i
                      aria-hidden="true"
                      className={stacked ? 'inline-block h-2 w-2' : 'inline-block h-[2px] w-2.5'}
                      style={token === 'transparent' ? { border: '1px dashed var(--muted)', background: 'transparent' } : { background: token }}
                    />
                    {line.label}
                  </li>
                );
              })}
            </ul>
          )}
          {!full && labels.length > 0 && (
            <div className="mt-1 flex justify-between font-mono text-[10px] text-[var(--muted)]">
              {labels.map((t, i) => (
                <span key={`${t}-${i}`}>{t}</span>
              ))}
            </div>
          )}
        </>
      ) : chart.result.state === 'empty' ? (
        <div className="flex h-[56px] items-center justify-center font-mono text-[11px] text-[var(--muted)]">
          No data in range
        </div>
      ) : chart.result.state === 'error' || chart.result.state === 'denied' ? (
        <div className="flex h-[56px] items-center justify-center font-mono text-[11px] text-[var(--danger-text)]">
          {chart.result.problem.title}
        </div>
      ) : (
        <div className="flex h-[56px] items-center justify-center font-mono text-[11px] text-[var(--muted)]">
          Loading…
        </div>
      )}
    </div>
  );
}
