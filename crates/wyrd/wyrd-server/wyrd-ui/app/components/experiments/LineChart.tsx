/**
 * The one line chart of the Experiment workspace: Runs summary and comparison,
 * Metrics and Hardware all draw through it. Lines are straight segments
 * between recorded points; a `null` value is a gap, never a zero, and nothing
 * is smoothed or interpolated. The pointer, or the keyboard on the focused
 * plot, selects the nearest recorded x; the tooltip lists each series' value
 * there, and `—` for a series with no sample at that x.
 */
import { useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from 'react';
import { SERIES_COLORS } from 'wyrd-ai-ui/plot';

/** One recorded point: x, and its value or `null` for a missing sample. */
export type ChartPoint = readonly [number, number | null];

/** One drawn series, in recorded x order. */
export interface ChartSeries {
  readonly label: string;
  readonly points: readonly ChartPoint[];
}

export interface LineChartProps {
  readonly series: readonly ChartSeries[];
  readonly xLabel: string;
  readonly yLabel: string;
  /** The plot's accessible summary. */
  readonly label: string;
  /** Start the y axis at zero, for quantities that are never negative. */
  readonly zero?: boolean;
  readonly height?: number;
  /** Decimal places of a value in the tooltip and legend. */
  readonly dp?: number;
  readonly unit?: string;
  /** How the tooltip names an x. */
  readonly xText?: (x: number) => string;
}

/** Series identity never rests on colour alone: colour and dash cycle by five, marker by four. */
const MARKERS = ['square', 'circle', 'triangle', 'diamond'] as const;
const DASHES = ['', '6 3', '2 3', '8 2 2 2', '1 4'];
/** Series of at most this many recorded points draw a marker at each. */
const MARKER_LIMIT = 60;
const [L, R, T, B] = [58, 14, 12, 40];
/** The width drawn before layout measures the box. */
const FALLBACK_WIDTH = 560;

/** Rounded axis bounds and ticks covering `[lo, hi]` in about `n` steps. */
export function niceScale(lo: number, hi: number, n = 5): { lo: number; hi: number; ticks: number[] } {
  if (lo === hi) [lo, hi] = [lo - 1, hi + 1];
  const raw = (hi - lo) / n;
  const mag = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * mag).find((s) => s >= raw * 0.999) ?? 10 * mag;
  lo = Math.floor(lo / step + 1e-9) * step;
  hi = Math.ceil(hi / step - 1e-9) * step;
  const ticks: number[] = [];
  for (let v = lo; v <= hi + step / 2; v += step) ticks.push(+v.toFixed(10));
  return { lo, hi, ticks };
}

function marker(kind: (typeof MARKERS)[number], x: number, y: number): string {
  if (kind === 'square') return `M${x - 3},${y - 3}h6v6h-6z`;
  if (kind === 'circle') return `M${x - 3},${y}a3,3 0 1,0 6,0a3,3 0 1,0 -6,0`;
  if (kind === 'triangle') return `M${x},${y - 4}l4,7h-8z`;
  return `M${x},${y - 4}l4,4l-4,4l-4,-4z`;
}

const tick = (v: number) => String(+v.toFixed(6));

export function LineChart({ series, xLabel, yLabel, label, zero = false, height: h = 280, dp = 4, unit = '', xText = (x) => `${xLabel} ${x}` }: LineChartProps) {
  const box = useRef<HTMLDivElement>(null);
  const tip = useRef<HTMLParagraphElement>(null);
  const [boxWidth, setBoxWidth] = useState(0);
  const [tipWidth, setTipWidth] = useState(0);
  /** The cursor as an index into `xs`; undefined while the tooltip is closed. */
  const [focused, setFocused] = useState<number>();
  const W = boxWidth > 64 ? boxWidth : FALLBACK_WIDTH;

  useLayoutEffect(() => {
    const element = box.current;
    if (!element || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(([entry]) => setBoxWidth(entry.contentRect.width));
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const lines = useMemo(
    () =>
      series.map((s, i) => {
        const runs: [number, number][][] = [[]];
        for (const [x, y] of s.points) {
          if (y === null) runs.push([]);
          else runs[runs.length - 1].push([x, y]);
        }
        const real = runs.flat();
        return {
          label: s.label,
          stroke: SERIES_COLORS[i % SERIES_COLORS.length],
          kind: MARKERS[i % MARKERS.length],
          dash: DASHES[i % DASHES.length],
          real,
          runs: runs.filter((run) => run.length > 1),
          at: new Map(real),
        };
      }),
    [series],
  );
  const all = useMemo(() => lines.flatMap((line) => line.real), [lines]);
  /** Every x holding at least one recorded sample, ascending. */
  const xs = useMemo(() => [...new Set(all.map(([x]) => x))].sort((a, b) => a - b), [all]);

  const at = focused === undefined || !xs.length ? undefined : xs[Math.min(focused, xs.length - 1)];
  useLayoutEffect(() => {
    if (at !== undefined && tip.current) setTipWidth(tip.current.offsetWidth);
  }, [at]);

  if (!all.length)
    return (
      <p className="note box" role="status">
        No points recorded yet.
      </p>
    );

  const X = niceScale(xs[0], xs[xs.length - 1], Math.max(2, Math.min(8, Math.floor((W - L - R) / 56))));
  const ys = all.map(([, y]) => y);
  const Y = niceScale(zero ? Math.min(0, ...ys) : Math.min(...ys), Math.max(...ys), 5);
  const sx = (v: number) => L + ((v - X.lo) / (X.hi - X.lo)) * (W - L - R);
  const sy = (v: number) => h - B - ((v - Y.lo) / (Y.hi - Y.lo)) * (h - T - B);
  const value = (y: number) => `${y.toFixed(dp)}${unit ? ` ${unit}` : ''}`;

  function nearest(event: PointerEvent<SVGSVGElement>): number {
    const rect = event.currentTarget.getBoundingClientRect();
    const x = rect.width > 0 ? ((event.clientX - rect.left) / rect.width) * W : 0;
    let best = 0;
    xs.forEach((v, i) => {
      if (Math.abs(sx(v) - x) < Math.abs(sx(xs[best]) - x)) best = i;
    });
    return best;
  }
  function onKeyDown(event: KeyboardEvent<SVGSVGElement>) {
    const last = xs.length - 1;
    const steps: Record<string, number> = { ArrowLeft: (focused ?? last) - 1, ArrowRight: (focused ?? last) + 1, Home: 0, End: last };
    if (!(event.key in steps)) return;
    event.preventDefault();
    setFocused(Math.max(0, Math.min(last, steps[event.key])));
  }
  /** Beside the cursor, flipped left when the right has no room, never outside the plot box. */
  const tipLeft = at === undefined ? 0 : Math.max(0, sx(at) + 8 + tipWidth <= W ? sx(at) + 8 : Math.min(sx(at) - 8 - tipWidth, W - tipWidth));

  return (
    <>
      <div className="chart-box" style={{ height: h }} ref={box}>
        <svg
          className="chart"
          viewBox={`0 0 ${W} ${h}`}
          role="application"
          aria-roledescription="chart"
          tabIndex={0}
          aria-label={label}
          data-testid="chart-plot"
          data-hover-x={at}
          onFocus={() => setFocused((index) => index ?? xs.length - 1)}
          onBlur={() => setFocused(undefined)}
          onKeyDown={onKeyDown}
          onPointerMove={(event) => setFocused(nearest(event))}
          onPointerLeave={() => setFocused(undefined)}
        >
          {Y.ticks.map((t) => (
            <g key={`y${t}`}>
              <line className="grid" x1={L} x2={W - R} y1={sy(t)} y2={sy(t)} />
              <text x={L - 8} y={sy(t) + 4} textAnchor="end">
                {tick(t)}
              </text>
            </g>
          ))}
          {X.ticks.map((t) => (
            <g key={`x${t}`}>
              <line className="axis" x1={sx(t)} x2={sx(t)} y1={h - B} y2={h - B + 5} />
              <text x={sx(t)} y={h - B + 18} textAnchor="middle">
                {tick(t)}
              </text>
            </g>
          ))}
          <line className="axis" x1={L} x2={W - R} y1={h - B} y2={h - B} />
          <line className="axis" x1={L} x2={L} y1={T} y2={h - B} />
          <text x={(L + W - R) / 2} y={h - 6} textAnchor="middle">
            {xLabel}
          </text>
          <text transform={`translate(13 ${(T + h - B) / 2}) rotate(-90)`} textAnchor="middle">
            {yLabel}
          </text>
          {lines.map((line, index) => (
            <g key={index} data-line={line.label}>
              {line.runs.map((run, i) => (
                <polyline key={i} points={run.map(([x, y]) => `${sx(x)},${sy(y)}`).join(' ')} stroke={line.stroke} strokeDasharray={line.dash || undefined} />
              ))}
              {line.real.length <= MARKER_LIMIT && line.real.map(([x, y], i) => <path key={i} className="marker" d={marker(line.kind, sx(x), sy(y))} fill={line.stroke} />)}
            </g>
          ))}
          {at !== undefined && (
            <>
              <line className="cursor" x1={sx(at)} x2={sx(at)} y1={T} y2={h - B} />
              {lines.map((line, index) => {
                const y = line.at.get(at);
                return y === undefined ? null : <path key={index} className="hit" d={marker(line.kind, sx(at), sy(y))} fill={line.stroke} />;
              })}
            </>
          )}
        </svg>
        {at !== undefined && (
          <p className="tooltip" role="status" data-testid="chart-tooltip" data-x={at} ref={tip} style={{ left: tipLeft }}>
            <b>{xText(at)}</b>
            {lines.map((line, index) => {
              const y = line.at.get(at);
              return (
                <span key={index} data-series={line.label} data-value={y}>
                  {line.label}: {y === undefined ? '—' : value(y)}
                </span>
              );
            })}
          </p>
        )}
      </div>
      <ul className="chart-legend">
        {lines.map((line, index) => {
          const latest = line.real[line.real.length - 1];
          return (
            <li key={index}>
              <svg width="34" height="12" aria-hidden="true">
                <line x1="0" x2="34" y1="6" y2="6" stroke={line.stroke} strokeWidth="1.6" strokeDasharray={line.dash || undefined} />
                <path d={marker(line.kind, 17, 6)} fill={line.stroke} />
              </svg>
              <span>{line.label}</span>
              <span className="mono muted">latest {latest ? value(latest[1]) : 'none'}</span>
            </li>
          );
        })}
      </ul>
    </>
  );
}
