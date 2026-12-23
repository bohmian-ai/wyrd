import React, { useEffect, useMemo, useRef } from 'react';
import * as echarts from 'echarts/core';
import { LineChart } from 'echarts/charts';
import { GridComponent, TooltipComponent } from 'echarts/components';
import { LabelLayout } from 'echarts/features';
import { CanvasRenderer } from 'echarts/renderers';
import { escapeHtml, formatAxis, formatClock, formatNumber, usePrefs } from './lib.jsx';

echarts.use([LineChart, GridComponent, TooltipComponent, LabelLayout, CanvasRenderer]);

// Brand series order. The first three hues are far apart in both modes, and
// each series carries a dash and marker so colour is never alone.
export const SERIES = [
  { color: '--declare', type: 'solid', dash: '', symbol: 'circle' },
  { color: '--trace-secondary', type: [7, 4], dash: '7 4', symbol: 'rect' },
  { color: '--trace-tertiary', type: [2, 3], dash: '2 3', symbol: 'triangle' },
  { color: '--series-4', type: [8, 3, 2, 3], dash: '8 3 2 3', symbol: 'diamond' },
  { color: '--series-5', type: [2, 6], dash: '2 6', symbol: 'roundRect' },
];
const styleOf = (slot) => SERIES[slot % SERIES.length];
const token = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

export function Swatch({ slot }) {
  const s = styleOf(slot);
  return (
    <svg className="swatch" width="28" height="10" viewBox="0 0 28 10" aria-hidden="true">
      <line x1="1" y1="5" x2="27" y2="5" stroke={`var(${s.color})`} strokeWidth="2.5" strokeDasharray={s.dash || undefined} />
    </svg>
  );
}

/**
 * A row-sized trace of one metric. `domain` is `[x0, x1, y0, y1]`, shared by
 * every row so lengths and levels compare down the column.
 */
export function Sparkline({ points, slot, domain, label, width = 76, height = 18 }) {
  const [x0, x1, y0, y1] = domain;
  const sx = (x) => 2 + (x1 === x0 ? 0 : ((x - x0) / (x1 - x0)) * (width - 4));
  const sy = (y) => (y1 === y0 ? height / 2 : height - 2 - ((y - y0) / (y1 - y0)) * (height - 4));
  const last = points.at(-1);
  const color = `var(${styleOf(slot).color})`;
  return (
    <svg className="spark" width={width} height={height} viewBox={`0 0 ${width} ${height}`} role="img" aria-label={label}>
      <title>{label}</title>
      <line x1="2" y1={height - 1} x2={width - 2} y2={height - 1} className="spark-base" />
      <polyline
        points={points.map(([x, y]) => `${sx(x).toFixed(1)},${sy(y).toFixed(1)}`).join(' ')}
        fill="none"
        stroke={color}
        strokeWidth="1.5"
        strokeLinejoin="round"
      />
      {last && <circle cx={sx(last[0])} cy={sy(last[1])} r="2.25" fill={color} />}
    </svg>
  );
}

export function Legend({ items }) {
  return (
    <ul className="legend">
      {items.map((item) => (
        <li key={item.key ?? item.label}>
          <Swatch slot={item.slot} />
          {item.label}
        </li>
      ))}
    </ul>
  );
}

/**
 * Line chart option themed from the live tokens. `x` is `step`, `elapsed`
 * (seconds since the Run started) or `time` (wall clock). Sparse series show
 * markers so a handful of samples never reads as a continuous trace.
 * `endLabels` names each series where its line ends; a series with `dim`
 * recedes so a focused one reads clearly.
 */
export function lineOption({
  series, x = 'step', format, axisFormat = formatAxis, xMax, yMin, yMax, sparse = 40, endLabels = false,
}) {
  const ink = token('--text');
  const muted = token('--muted');
  const rule = token('--border-soft');
  const border = token('--border');
  const surface = token('--surface');
  const time = x === 'time';
  const head = (v) => (time ? formatClock(v, true) : x === 'elapsed' ? `${Number(v).toFixed(3)} s` : `Step ${v}`);
  return {
    animation: false,
    textStyle: { fontFamily: 'Inter, system-ui, sans-serif' },
    grid: { left: 4, right: endLabels ? 64 : 16, top: 12, bottom: 4, containLabel: true },
    tooltip: {
      trigger: 'axis',
      confine: true,
      backgroundColor: surface,
      borderColor: border,
      borderWidth: 1,
      padding: [8, 12],
      textStyle: { color: ink, fontSize: 12 },
      extraCssText: 'box-shadow:none;border-radius:4px;',
      axisPointer: { type: 'line', lineStyle: { color: muted, width: 1 } },
      formatter: (items) => {
        const list = Array.isArray(items) ? items : [items];
        if (!list.length) return '';
        const rows = list
          .map(
            (p) =>
              `<div style="display:flex;justify-content:space-between;gap:16px"><span>${p.marker}${escapeHtml(p.seriesName)}</span>` +
              `<span style="font-family:'JetBrains Mono',monospace">${escapeHtml(format(p.value[1]))}</span></div>`,
          )
          .join('');
        return `<div style="color:${muted};margin-bottom:4px">${escapeHtml(head(list[0].value[0]))}</div>${rows}`;
      },
    },
    xAxis: {
      type: time ? 'time' : 'value',
      min: time ? undefined : x === 'step' ? 'dataMin' : 0,
      max: xMax,
      axisLine: { lineStyle: { color: border } },
      axisTick: { show: false },
      axisLabel: { color: muted, fontSize: 11, hideOverlap: true, formatter: x === 'elapsed' ? (v) => `${v}s` : undefined },
      splitLine: { show: false },
      minInterval: x === 'step' ? 1 : undefined,
    },
    yAxis: {
      type: 'value',
      scale: true,
      boundaryGap: endLabels ? ['12%', '10%'] : [0, 0],
      min: yMin,
      max: yMax,
      axisLabel: { color: muted, fontSize: 11, formatter: axisFormat },
      splitLine: { lineStyle: { color: rule } },
    },
    series: series.map((s) => {
      const st = styleOf(s.slot);
      const color = token(st.color);
      const opacity = s.dim ? 0.22 : 1;
      return {
        name: s.name,
        type: 'line',
        data: s.data,
        z: s.dim ? 1 : 2,
        showSymbol: s.data.length <= sparse,
        symbol: st.symbol,
        symbolSize: 7,
        lineStyle: { width: 2, type: st.type, color, opacity },
        itemStyle: { color, opacity },
        endLabel: endLabels
          ? { show: true, formatter: '{a}', color, opacity, fontSize: 11, fontWeight: 600, distance: 5, textBorderColor: surface, textBorderWidth: 3 }
          : undefined,
        labelLayout: endLabels ? { moveOverlap: 'shiftY' } : undefined,
        emphasis: { disabled: true },
      };
    }),
  };
}

export function Chart({ option, height = 220, label, group }) {
  const el = useRef(null);
  const chart = useRef(null);
  useEffect(() => {
    const instance = echarts.init(el.current);
    chart.current = instance;
    const observer = new ResizeObserver(() => instance.resize());
    observer.observe(el.current);
    return () => {
      observer.disconnect();
      instance.dispose();
      chart.current = null;
    };
  }, []);
  useEffect(() => {
    chart.current.setOption(option, { notMerge: true });
  }, [option]);
  useEffect(() => {
    if (!group) return;
    chart.current.group = group;
    echarts.connect(group);
  }, [group]);
  return <div ref={el} className="chart" style={{ height }} role="img" aria-label={label} />;
}

/** A metric history chart; `series` must be memoized by the caller. */
export function MetricChart({ series, x = 'step', height, xMax, label, group, endLabels }) {
  const { mode, full } = usePrefs();
  const option = useMemo(
    () => lineOption({ series, x, xMax, endLabels, format: (v) => formatNumber(v, full) }),
    // `mode` is a dependency so a theme switch re-reads the token colours.
    [series, x, xMax, endLabels, mode, full],
  );
  return <Chart option={option} height={height} label={label} group={group} />;
}
