/**
 * Stacked bars per period slot. Each series has a colour and a fill pattern (solid, hatched, dotted, ruled),
 * repeated in its legend button; pressing a legend button hides or shows that series, and the last shown series
 * stays. A slot whose values are all `null` (not counted yet) draws no bar, never a zero-height bar; the `partial`
 * slot carries a dashed outline and its label. Pass `hidden` with `onhidden` to keep the selection across the
 * chart's unmount.
 */
import { Fragment, useCallback, useId, useState } from 'react';
import './StackedBars.css';

/** Colour and pattern pairs, so series never differ by hue alone. */
const FILLS = [
  { color: '--declare', pattern: 'solid' },
  { color: '--observe', pattern: 'hatch' },
  { color: '--series-3', pattern: 'dots' },
  { color: '--series-5', pattern: 'rule' },
  { color: '--series-4', pattern: 'hatch' },
  { color: '--declare', pattern: 'dots' },
  { color: '--observe', pattern: 'rule' },
  { color: '--series-5', pattern: 'solid' }
] as const;

/** A round axis top at or above `max`, divisible into four round steps. */
export function niceTop(max: number): number {
  if (!(max > 0)) return 1;
  const step = 10 ** Math.floor(Math.log10(max / 4));
  const unit = [1, 2, 2.5, 5, 10].map((m) => m * step).find((s) => s * 4 >= max) ?? step * 10;
  return unit * 4;
}

/** One stacked series: one value per slot, `null` where the slot is not counted yet. */
export type StackedSeries = { key: string; label: string; values: readonly (number | null)[] };

interface Props {
  label: string;
  /** Slot starts, epoch milliseconds. */
  slots: readonly number[];
  series: readonly StackedSeries[];
  xFormat: (ms: number) => string;
  yFormat: (value: number) => string;
  unit: string;
  partial?: number;
  height?: number;
  /** Keys of the series the legend hides. */
  hidden?: ReadonlySet<string>;
  /** Receives each new hidden set; with `hidden`, the host owns the selection. */
  onhidden?: (hidden: Set<string>) => void;
}

export default function StackedBars({ label, slots, series, xFormat, yFormat, unit, partial = -1, height = 200, hidden: held, onhidden }: Props) {
  // Pattern ids are unique per instance and stable across server and client; only id-safe characters are kept for `url(#…)`.
  const id = `sb${useId().replace(/[^A-Za-z0-9_-]/g, '')}`;
  const [width, setWidth] = useState(0);
  const [own, setOwn] = useState<ReadonlySet<string>>(() => new Set());
  const hidden = held ?? own;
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
  const toggle = (key: string) => {
    const next = new Set(hidden);
    if (next.has(key)) next.delete(key);
    else if (series.length - next.size > 1) next.add(key);
    setOwn(next);
    onhidden?.(next);
  };
  const W = width > 120 ? width : 560;
  const P = { l: 64, r: 8, t: 18, b: 24 };
  const visible = series.map((s, i) => ({ ...s, ...FILLS[i % FILLS.length], i })).filter((s) => !hidden.has(s.key));
  const totals = slots.map((_, d) => visible.reduce((sum, s) => sum + (s.values[d] ?? 0), 0));
  const counted = (d: number) => series.some((s) => s.values[d] !== null && s.values[d] !== undefined);
  const top = niceTop(Math.max(...totals, 0));
  const slot = (W - P.l - P.r) / Math.max(1, slots.length);
  const bw = Math.max(2, slot * 0.72);
  const sy = (v: number) => P.t + (1 - v / top) * (height - P.t - P.b);
  const step = W < 520 ? 10 : 5;
  const last = slots.length - 1;
  const xTicks = slots.map((_, i) => i).filter((i) => i === 0 || i === last || ((i + 1) % step === 0 && last - i >= Math.ceil(step / 2)));

  return (
    <figure className="wyrd-stacked-bars" ref={measure}>
      <svg className="wyrd-stacked-bars-svg" width={W} height={height} role="img" aria-label={`${label}, ${unit} per day. Exact values are in the table view.`}>
        <defs>
          {FILLS.map((f, i) => (
            <pattern key={i} id={`${id}-${i}`} width="6" height="6" patternUnits="userSpaceOnUse">
              <rect width="6" height="6" style={{ fill: `var(${f.color})` }} />
              {f.pattern === 'hatch' ? (
                <path d="M-1,1 l2,-2 M0,6 l6,-6 M5,7 l2,-2" className="wyrd-stacked-bars-ink" />
              ) : f.pattern === 'dots' ? (
                <circle cx="3" cy="3" r="1.1" className="wyrd-stacked-bars-dot" />
              ) : f.pattern === 'rule' ? (
                <path d="M0,3 h6" className="wyrd-stacked-bars-ink" />
              ) : null}
            </pattern>
          ))}
        </defs>
        <text className="wyrd-stacked-bars-tick" x={P.l - 8} y="10" textAnchor="end">
          {unit}
        </text>
        {[0, 1, 2, 3, 4].map((k) => (
          <Fragment key={k}>
            <line className="wyrd-stacked-bars-grid" x1={P.l} x2={W - P.r} y1={sy((top * k) / 4)} y2={sy((top * k) / 4)} />
            <text className="wyrd-stacked-bars-tick" x={P.l - 8} y={sy((top * k) / 4) + 3.5} textAnchor="end">
              {yFormat((top * k) / 4)}
            </text>
          </Fragment>
        ))}
        {slots.map((start, d) => {
          if (!counted(d)) return null;
          const x0 = P.l + d * slot + (slot - bw) / 2;
          return (
            <g key={start}>
              <title>{`${xFormat(start)}${d === partial ? ' (so far)' : ''}: ${visible.map((s) => `${s.label} ${yFormat(s.values[d] ?? 0)}`).join(', ')}`}</title>
              {visible.map((s, k) => {
                const below = visible.slice(0, k).reduce((sum, o) => sum + (o.values[d] ?? 0), 0);
                const value = s.values[d] ?? 0;
                return value ? (
                  <rect key={s.key} x={x0} width={bw} y={sy(below + value)} height={Math.max(0, sy(below) - sy(below + value))} fill={`url(#${id}-${s.i})`} className="wyrd-stacked-bars-seg" />
                ) : null;
              })}
              {d === partial && <rect className="wyrd-stacked-bars-partial" x={x0 - 1.5} width={bw + 3} y={sy(totals[d]) - 1.5} height={sy(0) - sy(totals[d]) + 1.5} />}
            </g>
          );
        })}
        {xTicks.map((i) => (
          <text className="wyrd-stacked-bars-tick" key={i} x={P.l + i * slot + slot / 2} y={height - 6} textAnchor="middle">
            {xFormat(slots[i])}
          </text>
        ))}
      </svg>
      <figcaption className="wyrd-stacked-bars-legend">
        {series.map((s, i) => (
          <button type="button" key={s.key} className="wyrd-stacked-bars-legendbtn" aria-pressed={!hidden.has(s.key)} onClick={() => toggle(s.key)}>
            <svg className="wyrd-stacked-bars-svg" width="14" height="14" aria-hidden="true">
              <rect x=".5" y=".5" width="13" height="13" fill={`url(#${id}-${i % FILLS.length})`} className="wyrd-stacked-bars-seg" />
            </svg>
            {s.label}
          </button>
        ))}
        {partial >= 0 && (
          <span className="wyrd-stacked-bars-partialkey">
            <svg className="wyrd-stacked-bars-svg" width="14" height="14" aria-hidden="true">
              <rect className="wyrd-stacked-bars-partial" x="1" y="1" width="12" height="12" />
            </svg>
            Today so far
          </span>
        )}
      </figcaption>
    </figure>
  );
}
