import { useEffect, useRef } from 'react';
import type * as EChartsTypes from 'echarts';

interface EChartProps {
  option: EChartsTypes.EChartsOption;
  height?: number;
  className?: string;
  themeMode: 'dark' | 'light';
  /** Set to let the reader drag across the plot: called once per drag with the x-axis values it spanned, low then high. */
  onRangeSelect?: (from: number, to: number) => void;
}

/** SSR-safe Apache ECharts React wrapper. */
export function EChart({ option, height = 56, className = '', themeMode, onRangeSelect }: EChartProps) {
  const ref = useRef<HTMLDivElement>(null);
  const instanceRef = useRef<EChartsTypes.ECharts | null>(null);
  // The latest option and handler, so a chart that finishes loading after a prop change never uses a stale one.
  const latest = useRef(option);
  latest.current = option;
  const select = useRef(onRangeSelect);
  select.current = onRangeSelect;

  /** Draw the latest option. With a range handler it arms a horizontal brush, which every full `setOption` disarms. */
  const draw = (chart: EChartsTypes.ECharts) => {
    if (!select.current) return chart.setOption(latest.current, true);
    // The brush only marks the span: no toolbox buttons, no recolouring of the series outside it.
    chart.setOption({ ...latest.current, toolbox: { show: false }, brush: { xAxisIndex: 0, seriesIndex: [], transformable: false } }, true);
    chart.dispatchAction({ type: 'takeGlobalCursor', key: 'brush', brushOption: { brushType: 'lineX', brushMode: 'single' } });
  };

  useEffect(() => {
    let disposed = false;
    let ro: ResizeObserver | undefined;
    void import('echarts').then((echarts) => {
      if (disposed || !ref.current) return;
      const fontFamily = getComputedStyle(ref.current).fontFamily;
      const chart = echarts.init(ref.current, { textStyle: { fontFamily } }, { renderer: 'canvas' });
      instanceRef.current = chart;
      chart.on('brushEnd', (event) => {
        const range = (event as { areas?: { coordRange?: number[] }[] }).areas?.[0]?.coordRange;
        if (!range) return;
        chart.dispatchAction({ type: 'brush', areas: [] });
        const [from, to] = range;
        // A click without a drag spans nothing.
        if (to > from) select.current?.(from, to);
      });
      draw(chart);
      ro = new ResizeObserver(() => chart.resize());
      ro.observe(ref.current);
    });
    return () => {
      disposed = true;
      ro?.disconnect();
      instanceRef.current?.dispose();
      instanceRef.current = null;
    };
  }, []);

  useEffect(() => {
    if (instanceRef.current) draw(instanceRef.current);
    // Whether a handler is set, not which: gaining or losing one arms or disarms the brush, a new one is read from the ref.
  }, [option, themeMode, onRangeSelect !== undefined]);

  return <div ref={ref} style={{ height }} className={`w-full ${className}`} />;
}
