/**
 * A small timeseries over shared sample times. Each series keeps the brand order of colour, dash and marker,
 * mirrored in the legend with its latest value, so no series is told apart by colour alone. A `null` value is a
 * gap (no sample), never a zero. An optional `threshold` is an existing configured value drawn as a labelled
 * dashed rule.
 */
import { Fragment, useCallback, useState } from 'react';
import './LineChart.css';

/** Colour, dash and marker per series position. */
const STYLES = [
  { color: '--declare', dash: '', marker: 'circle' },
  { color: '--observe', dash: '6 4', marker: 'square' },
  { color: '--series-3', dash: '2 3', marker: 'triangle' },
  { color: '--series-4', dash: '9 3 2 3', marker: 'diamond' },
  { color: '--series-5', dash: '1 3', marker: 'cross' }
] as const;

/** A round axis top at or above `max`, divisible into four round steps. */
function niceTop(max: number): number {
  if (!(max > 0)) return 1;
  const step = 10 ** Math.floor(Math.log10(max / 4));
  const unit = [1, 2, 2.5, 5, 10].map((m) => m * step).find((s) => s * 4 >= max) ?? step * 10;
  return unit * 4;
}

/** One line: a value per sample time, `null` where there is no sample. */
export type LineSeries = { readonly label: string; readonly values: readonly (number | null)[] };

/** One series marker at (`cx`, `cy`), filled or stroked with the `color` token. */
function mark(shape: string, cx: number, cy: number, color: string) {
  const fill = { fill: `var(${color})` };
  if (shape === 'circle') return <circle cx={cx} cy={cy} r="2.6" style={fill} />;
  if (shape === 'square') return <rect x={cx - 2.4} y={cy - 2.4} width="4.8" height="4.8" style={fill} />;
  if (shape === 'triangle') return <path d={`M${cx},${cy - 3.2}L${cx + 3},${cy + 2.4}L${cx - 3},${cy + 2.4}Z`} style={fill} />;
  if (shape === 'diamond') return <path d={`M${cx},${cy - 3.2}L${cx + 3.2},${cy}L${cx},${cy + 3.2}L${cx - 3.2},${cy}Z`} style={fill} />;
  return (
    <path
      d={`M${cx - 2.6},${cy - 2.6}L${cx + 2.6},${cy + 2.6}M${cx + 2.6},${cy - 2.6}L${cx - 2.6},${cy + 2.6}`}
      style={{ stroke: `var(${color})` }}
      strokeWidth="1.6"
    />
  );
}

const latest = (vs: readonly (number | null)[]) => [...vs].reverse().find((v): v is number => v !== null && v !== undefined);

interface Props {
  label: string;
  x: readonly number[];
  series: readonly LineSeries[];
  xFormat: (ms: number) => string;
  yFormat: (value: number) => string;
  unit: string;
  height?: number;
  threshold?: { readonly value: number; readonly label: string } | null;
}

export default function LineChart({ label, x, series, xFormat, yFormat, unit, height = 168, threshold = null }: Props) {
  const [width, setWidth] = useState(0);
  /** Tracks the figure's rendered width, so the plot draws in CSS pixels. */
  const measure = useCallback((element: HTMLElement | null) => {
    if (!element) return undefined;
    const read = () => setWidth(element.clientWidth);
    read();
    if (typeof ResizeObserver === 'undefined') return undefined;
    const observer = new ResizeObserver(read);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const W = width > 120 ? width : 560;
  const P = { l: 56, r: 14, t: 18, b: 24 };
  const styled = series.map((s, i) => ({ ...STYLES[i % STYLES.length], ...s }));
  const values = styled.flatMap((s) => s.values).filter((v): v is number => v !== null && v !== undefined);
  const top = niceTop(Math.max(threshold?.value ?? 0, ...values, 0));
  const sx = (i: number) => P.l + (x.length < 2 ? 0 : (i * (W - P.l - P.r)) / (x.length - 1));
  const sy = (v: number) => P.t + (1 - v / top) * (height - P.t - P.b);
  const yTicks = [0, 1, 2, 3, 4].map((k) => (top * k) / 4);
  const n = Math.max(2, Math.min(6, Math.floor(W / 110)));
  const xTicks = x.length === 0 ? [] : [...new Set(Array.from({ length: n }, (_, k) => Math.round((k * (x.length - 1)) / (n - 1))))];
  const every = Math.max(1, Math.ceil(x.length / 14));
  function path(vs: readonly (number | null)[]) {
    let d = '';
    let pen = false;
    vs.forEach((v, i) => {
      if (v === null || v === undefined) {
        pen = false;
        return;
      }
      d += `${pen ? 'L' : 'M'}${sx(i).toFixed(1)},${sy(v).toFixed(1)}`;
      pen = true;
    });
    return d;
  }

  return (
    <figure className="wyrd-line-chart" ref={measure}>
      <svg
        className="wyrd-line-chart-svg"
        width={W}
        height={height}
        role="img"
        aria-label={`${label}, ${unit}. ${styled
          .map((s) => {
            const last = latest(s.values);
            return `${s.label}: latest ${last === undefined ? 'no sample' : yFormat(last)}`;
          })
          .join('; ')}`}
      >
        <text className="wyrd-line-chart-unit" x={P.l - 8} y="10" textAnchor="end">
          {unit}
        </text>
        {yTicks.map((t) => (
          <Fragment key={t}>
            <line className="wyrd-line-chart-grid" x1={P.l} x2={W - P.r} y1={sy(t)} y2={sy(t)} />
            <text className="wyrd-line-chart-tick" x={P.l - 8} y={sy(t) + 3.5} textAnchor="end">
              {yFormat(t)}
            </text>
          </Fragment>
        ))}
        {xTicks.map((i) => (
          <text className="wyrd-line-chart-tick" key={i} x={sx(i)} y={height - 6} textAnchor={i === 0 ? 'start' : i === x.length - 1 ? 'end' : 'middle'}>
            {xFormat(x[i])}
          </text>
        ))}
        {threshold && (
          <>
            <line className="wyrd-line-chart-threshold" x1={P.l} x2={W - P.r} y1={sy(threshold.value)} y2={sy(threshold.value)} />
            <line className="wyrd-line-chart-thresholdtick" x1={W - P.r} x2={W - P.r} y1={sy(threshold.value) - 4} y2={sy(threshold.value) + 4} />
            <text className="wyrd-line-chart-tick" x={W - P.r - 4} y={sy(threshold.value) - 5} textAnchor="end">
              {threshold.label}
            </text>
          </>
        )}
        {styled.map((s) => (
          <Fragment key={s.label}>
            <path d={path(s.values)} fill="none" style={{ stroke: `var(${s.color})` }} strokeWidth="1.6" strokeDasharray={s.dash || undefined} />
            {s.values.map((v, i) =>
              v !== null && v !== undefined && (i % every === 0 || i === x.length - 1) ? (
                <g key={i}>
                  <title>{`${s.label} · ${xFormat(x[i])} · ${yFormat(v)}`}</title>
                  {mark(s.marker, sx(i), sy(v), s.color)}
                </g>
              ) : null
            )}
          </Fragment>
        ))}
      </svg>
      <figcaption>
        <ul className="wyrd-line-chart-legend">
          {styled.map((s) => {
            const last = latest(s.values);
            return (
              <li key={s.label} data-series={s.label} data-latest={last ?? ''}>
                <svg className="wyrd-line-chart-svg" width="26" height="10" aria-hidden="true">
                  <line x1="1" x2="25" y1="5" y2="5" style={{ stroke: `var(${s.color})` }} strokeWidth="1.6" strokeDasharray={s.dash || undefined} />
                  {mark(s.marker, 13, 5, s.color)}
                </svg>
                <span>{s.label}</span>
                <span className="wyrd-line-chart-v">{last === undefined ? 'no sample' : yFormat(last)}</span>
              </li>
            );
          })}
          {threshold && (
            <li>
              <svg className="wyrd-line-chart-svg" width="26" height="10" aria-hidden="true">
                <line className="wyrd-line-chart-threshold" x1="1" x2="25" y1="5" y2="5" />
              </svg>
              <span>{threshold.label}</span>
            </li>
          )}
        </ul>
      </figcaption>
    </figure>
  );
}
