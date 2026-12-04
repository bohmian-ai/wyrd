import { useEffect, useRef } from 'react';
import type * as EChartsTypes from 'echarts';

interface EChartProps {
  option: EChartsTypes.EChartsOption;
  height?: number;
  className?: string;
  themeMode: 'dark' | 'light';
}

/** SSR-safe Apache ECharts React wrapper. */
export function EChart({ option, height = 56, className = '', themeMode }: EChartProps) {
  const ref = useRef<HTMLDivElement>(null);
  const instanceRef = useRef<EChartsTypes.ECharts | null>(null);
  // The latest option, so a chart that finishes loading after a prop change never draws a stale one.
  const latest = useRef(option);
  latest.current = option;

  useEffect(() => {
    let disposed = false;
    let ro: ResizeObserver | undefined;
    void import('echarts').then((echarts) => {
      if (disposed || !ref.current) return;
      const chart = echarts.init(ref.current, undefined, { renderer: 'canvas' });
      instanceRef.current = chart;
      chart.setOption(latest.current, true);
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
    if (!instanceRef.current) return;
    instanceRef.current.setOption(option, true);
  }, [option, themeMode]);

  return <div ref={ref} style={{ height }} className={`w-full ${className}`} />;
}
