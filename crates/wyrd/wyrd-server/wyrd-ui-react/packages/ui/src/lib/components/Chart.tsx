/**
 * One chart over read-only SQL: timeseries, bar, stat or table. A non-populated
 * state renders EmptyState in place of the plot and never a value; a degraded
 * terminal draws the plot with its partial notice. The footer names the exact
 * SQL and, when the host handles it, offers Open in Query with the executed
 * binds; without a handler, such as on the Query page itself, there is no link. A timeseries lists its
 * series with their latest, largest and mean plotted values; unticking a series
 * hides its line, and the series keeps its style while hidden.
 *
 * A host may key the series by typed `identity` columns instead: every
 * recorded point stays on its own series, nothing is summed or folded, and the
 * series table shows the exact `summary` rows under the same identity. Past
 * twenty series only the first twenty start shown, and the table says so. A
 * host that passes `shown` owns which series are drawn and hears each change
 * through `onseries`. A `headline` sets its value beside the title with a
 * muted detail, and a `note` reads under the plot. `compact` draws a headline overview tile without the
 * table and footer: a 56px plot with no axis text, its time labels beneath,
 * and a key when the host names several `colors`; `bars` stacks a
 * timeseries' series as bars, as does the input's `mark: 'bar'`, coloured by `colors` when the host names a
 * colour per caption; a `transparent` colour draws a dashed outline, for a
 * series that is counted without being one of the values. Series take the palette's series order by position
 * unless the host names a colour, and every fill is drawn at full strength.
 * `trend` draws an overview trend: a 140px plot with the unit over a gutter
 * of five value gridlines, up to six time labels, a gap where a bucket has no
 * sample, the `note` beside the title, and a key naming each series with its
 * latest value in place of the table and footer; Open in Query and brushing
 * stay. `format` spells the trend's values, ticks and tooltip.
 * A host `heading` replaces the chart's own header and splits it into two
 * cards: the plot under that heading, then the selectable series summary
 * with Show all and Open in Query in place of the SQL footer. A keyed series' caption stays one line; opening
 * it lists every recorded identity cell, and an equal-instant sample keeps its
 * own marker and tooltip value. A keyed result's `text` column, when present,
 * is the tooltip's spelling of each value, so a host-qualified value such as
 * a lower bound reads `≥`.
 */
import { Fragment, useCallback, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent, type ReactNode } from 'react';
import type { ActionProps, Loaded, QueryResult } from '../contract.js';
import { bucketWidth, type ChartProps } from '../loaders.js';
import { fmtInstant, fmtNumber } from '../format.js';
import { MAX_SERIES, SERIES_COLORS, barRows, columnIndex, identityKey, numeric, recordedSeries, timeSeries, type Series } from '../plot.js';
import ActionButton from './ActionButton.js';
import EmptyState from './EmptyState.js';
import StatusPill from './StatusPill.js';
import './Chart.css';

type Props = ChartProps &
  ActionProps & {
    identity?: readonly string[];
    summary?: Loaded<QueryResult>;
    shown?: ReadonlySet<string>;
    onseries?: (shown: ReadonlySet<string>) => void;
    compact?: boolean;
    trend?: boolean;
    format?: (value: number) => string;
    headline?: { value: string; detail?: string; tone?: string };
    note?: string;
    bars?: boolean;
    /** The host's bucket width in milliseconds when its SQL bins differently from the range's default bucket. */
    bucket?: number;
    colors?: Readonly<Record<string, string>>;
    heading?: ReactNode;
  };

const MARKERS = ['square', 'circle', 'triangle', 'diamond', 'cross'] as const;
const DASHES = ['', '6 3', '2 3', '8 2 2 2', '1 4'] as const;
/** A trend's dash and marker per series, in the overview trends' own order: circle, then square under a `6 4` dash, through cross under `1 3`. */
const TREND = [
  { dash: '', marker: 'circle' },
  { dash: '6 4', marker: 'square' },
  { dash: '2 3', marker: 'triangle' },
  { dash: '9 3 2 3', marker: 'diamond' },
  { dash: '1 3', marker: 'cross' }
] as const;
/** Width of one 10px Fragment Mono glyph, for fitting bar text without measuring. */
const GLYPH = 6;
/** Longest category text drawn under a bar; the full name stays in the tooltip and aria-label. */
const MAX_CHARS = 16;
const NO_ACTIONS: NonNullable<ActionProps['actions']> = {};
const NO_COLORS: Readonly<Record<string, string>> = {};

/** The smallest round step × 10ⁿ at or above a positive `value`, so the halfway gridline lands on a round number too. */
function niceCeil(value: number): number {
  const power = 10 ** Math.floor(Math.log10(value));
  return ([1, 2, 3, 4, 5, 6, 8, 10].find((step) => step * power >= value) ?? 10) * power;
}

/** The smallest round step at or above a quarter of `value`, times four, so every trend gridline lands on a round number. */
function quarterCeil(value: number): number {
  const step = 10 ** Math.floor(Math.log10(value / 4));
  return 4 * ([1, 2, 2.5, 5, 10].map((each) => each * step).find((each) => each * 4 >= value) ?? step * 10);
}

function marker(kind: (typeof MARKERS)[number], x: number, y: number): string {
  switch (kind) {
    case 'square':
      return `M${x - 3},${y - 3}h6v6h-6z`;
    case 'circle':
      return `M${x - 3},${y}a3,3 0 1,0 6,0a3,3 0 1,0 -6,0`;
    case 'triangle':
      return `M${x},${y - 4}l4,7h-8z`;
    case 'diamond':
      return `M${x},${y - 4}l4,4l-4,4l-4,-4z`;
    case 'cross':
      return `M${x - 3},${y - 3}l6,6M${x + 3},${y - 3}l-6,6`;
  }
}

/** Latest, largest and mean of the values a series plotted; it has at least one. */
const summary = (points: readonly { y: number }[]) => ({
  latest: points[points.length - 1].y,
  max: Math.max(...points.map((point) => point.y)),
  mean: points.reduce((sum, point) => sum + point.y, 0) / points.length
});

export default function Chart(props: Props) {
  const {
    input,
    executed,
    result,
    actions = NO_ACTIONS,
    onaction,
    identity,
    summary: exact,
    shown,
    onseries,
    compact = false,
    trend = false,
    format,
    headline,
    bars: stackBars = false,
    bucket,
    colors = NO_COLORS,
    heading,
    note
  } = props;
  /** Whether the host supplied its own heading, which splits the chart into two cards. */
  const hosted = heading !== undefined && heading !== null && heading !== false;

  /** Whether a timeseries draws stacked bars: the host's `bars`, or the input's own `mark`. */
  const stacked = stackBars || (input.type === 'timeseries' && input.mark === 'bar');
  /**
   * Rendered plot box. The plot draws in CSS pixels at the box's size, so text
   * keeps its size and a host that widens or heightens the panel gets a larger
   * plot; 560×160 is the fallback before layout.
   */
  const [boxWidth, setBoxWidth] = useState(0);
  const [boxHeight, setBoxHeight] = useState(0);
  const measureBox = useCallback((element: HTMLDivElement | null) => {
    if (!element) return undefined;
    const read = () => {
      setBoxWidth(element.clientWidth);
      setBoxHeight(element.clientHeight);
    };
    read();
    if (typeof ResizeObserver === 'undefined') return undefined;
    const observer = new ResizeObserver(read);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const W = boxWidth > 64 ? boxWidth : 560;
  const H = Math.max(compact ? 56 : trend ? 140 : 160, boxHeight);
  /**
   * Tick labels sit above their gridline at the left; the gutter keeps the
   * first points clear of them. A compact tile draws no axis text, so its
   * plot fills the box and its baseline is the box's bottom edge.
   */
  const PAD = compact ? { left: 0, right: 0, top: 2, bottom: 0 } : trend ? { left: 56, right: 14, top: 18, bottom: 24 } : { left: 32, right: 6, top: 16, bottom: 22 };
  const unitLabel = input.unit ? ` ${input.unit}` : '';
  /** A trend value as the host spells it, else as a plotted number with its unit. */
  const spell = (value: number) => (format ? format(value) : `${fmtNumber(value)}${unitLabel}`);
  /**
   * The style of series `index`. Colour and dash cycle by five and marker by
   * four, so every one of the twenty series pairs a dash with a marker no other
   * series has, and series stay distinct without colour. A trend cycles its
   * own five pairs.
   */
  const style = (index: number, label?: string) => ({
    stroke: (label !== undefined && colors[label]) || SERIES_COLORS[index % SERIES_COLORS.length],
    ...(trend ? TREND[index % TREND.length] : { marker: MARKERS[index % 4], dash: DASHES[index % 5] })
  });

  const data = result.state === 'populated' || result.state === 'empty' ? result.data : undefined;
  const populated = result.state === 'populated';
  const degraded = data?.terminal.outcome === 'degraded';

  const exactData = exact?.state === 'populated' ? exact.data : undefined;
  /** Exact summary rows by series key, in the summary's order. */
  const exactRows = useMemo(
    () => (identity && exactData ? new Map(exactData.rows.map((row) => [identityKey(exactData, row, identity), row])) : undefined),
    [identity, exactData]
  );
  const lines = useMemo((): Series[] => {
    if (!data || input.type !== 'timeseries' || !populated) return [];
    if (!identity) return timeSeries(data, input.x, input.y, input.series);
    const recorded = recordedSeries(data, input.x, input.y[0], identity);
    const order = exactRows ? [...exactRows.keys()] : [];
    const at = (key: string) => (order.includes(key) ? order.indexOf(key) : order.length);
    return recorded.sort((a, b) => at(a.key) - at(b.key));
  }, [data, input, populated, identity, exactRows]);
  const xs = useMemo(() => [...new Set(lines.flatMap((line) => line.points.map((point) => point.x)))].sort((a, b) => a - b), [lines]);
  /** Series the reader chose to draw, by key, when the host does not own the choice; unset draws the first twenty. */
  const [chosen, setChosen] = useState<ReadonlySet<string>>();
  /** The keyed series whose full recorded identity the reader opened. */
  const [inspected, setInspected] = useState<string>();
  const visible = useMemo<ReadonlySet<string>>(() => shown ?? chosen ?? new Set(lines.slice(0, MAX_SERIES).map((line) => line.key)), [shown, chosen, lines]);
  const drawn = useMemo(() => lines.filter((line) => visible.has(line.key)), [lines, visible]);
  /** The exact Latest, Max and Mean text of a keyed series, when the host supplied them. */
  const exactOf = (key: string) => {
    const row = exactRows?.get(key);
    if (!row || !exactData) return undefined;
    const cell = (name: string) => row[columnIndex(exactData, name)];
    return { latest: cell('latest'), max: cell('max'), mean: cell('mean') };
  };
  function choose(next: ReadonlySet<string>) {
    if (onseries) onseries(next);
    else setChosen(next);
  }
  function toggle(key: string) {
    const next = new Set(visible);
    if (!next.delete(key)) next.add(key);
    choose(next);
  }
  /** Stacked bar geometry: per instant, each drawn series' segment from its running base. */
  const columns = useMemo(() => {
    if (!stacked) return [];
    const step = xs.length > 1 ? Math.min(...xs.slice(1).map((x, index) => x - xs[index])) : 0;
    return xs.map((x) => {
      let base = 0;
      const segments = drawn.map((line) => {
        const y = line.points.filter((point) => point.x === x).reduce((sum, point) => sum + point.y, 0);
        const segment = { label: line.label, from: base, to: base + y, index: lines.indexOf(line) };
        base += y;
        return segment;
      });
      return { x, step, segments, total: base };
    });
  }, [stacked, xs, drawn, lines]);
  /**
   * The chart's absolute range and its bucket width: the time axis spans the
   * whole range, so a quiet stretch reads as empty time and a brush maps to
   * real instants even when every point falls in one bucket.
   */
  const queried = (() => {
    const range = input.range && 'from' in input.range ? input.range : undefined;
    const [x0, x1] = range ? [Date.parse(range.from), Date.parse(range.to)] : [NaN, NaN];
    return range && x0 < x1 ? { x0, x1, bucket: bucket ?? bucketWidth(range) } : undefined;
  })();
  const bounds = (() => {
    const ys = stacked ? columns.map((column) => column.total) : drawn.flatMap((line) => line.points.map((point) => point.y));
    const [low, high] = [Math.min(0, ...ys), Math.max(0, ...ys)];
    // Zero always shows; each signed side rounds outward, and an all-zero plot still spans one unit.
    const y0 = low < 0 ? -niceCeil(-low) : 0;
    const [x0, x1] = queried ? [Math.min(queried.x0, xs[0] ?? queried.x0), Math.max(queried.x1, xs[xs.length - 1] ?? queried.x1)] : [xs[0], xs[xs.length - 1]];
    return { x0, x1, y0, y1: high > 0 ? (trend ? quarterCeil(high) : niceCeil(high)) : y0 < 0 ? 0 : 1 };
  })();
  const sx = (x: number) => PAD.left + (bounds.x1 > bounds.x0 ? ((x - bounds.x0) / (bounds.x1 - bounds.x0)) * (W - PAD.left - PAD.right) : 0);
  const sy = (y: number) => H - PAD.bottom - ((y - bounds.y0) / (bounds.y1 - bounds.y0)) * (H - PAD.top - PAD.bottom);
  const ticks = (trend ? [0, 0.25, 0.5, 0.75, 1] : [0, 0.5, 1]).map((share) => bounds.y0 + share * (bounds.y1 - bounds.y0));
  /**
   * Up to four x labels across the axis, or one per 110px up to six in a
   * trend: clock time within a day and a half, else the date, which a trend
   * spells `24 Nov`.
   */
  const xLabels = (() => {
    if (xs.length === 0) return [];
    const short = bounds.x1 - bounds.x0 <= 36 * 3_600_000;
    const day = (at: Date) => `${at.getUTCDate()} ${at.toLocaleString('en-US', { month: 'short', timeZone: 'UTC' })}`;
    const label = (ms: number) => (!short && trend ? day(new Date(ms)) : new Date(ms).toISOString().slice(short ? 11 : 5, short ? 16 : 10));
    const n = trend ? Math.max(2, Math.min(6, Math.floor(W / 110))) : 4;
    const picks = bounds.x1 > bounds.x0 ? Array.from({ length: n }, (_, share) => bounds.x0 + (share / (n - 1)) * (bounds.x1 - bounds.x0)) : [bounds.x0];
    return picks.map((at, position) => {
      const anchor: 'start' | 'middle' | 'end' = position === 0 ? 'start' : position === picks.length - 1 ? 'end' : 'middle';
      return { at, text: label(at), anchor };
    });
  })();
  /** One bar's width: its bucket's share of the axis, else an equal share per instant. */
  const barWidth = (() => {
    const plot = W - PAD.left - PAD.right;
    const step = queried?.bucket ?? columns[0]?.step;
    return Math.max(1, (step && bounds.x1 > bounds.x0 ? (step / (bounds.x1 - bounds.x0)) * plot : plot / Math.max(1, xs.length)) * 0.8);
  })();

  /**
   * A line's drawn runs: one run, except that a trend breaks wherever
   * consecutive points sit more than a bucket apart, so a bucket with no
   * sample reads as a gap rather than a slope.
   */
  function runs(points: readonly { x: number; y: number }[]): (typeof points)[] {
    const step = queried?.bucket;
    if (!trend || !step) return [points];
    const out: { x: number; y: number }[][] = [];
    points.forEach((point, index) => {
      if (index === 0 || point.x - points[index - 1].x > step * 1.5) out.push([]);
      out[out.length - 1].push(point);
    });
    return out;
  }

  /** Keyboard- and pointer-driven tooltip position over `xs`. */
  const [focused, setFocused] = useState<number>();
  /**
   * Brush selection in SVG x units while a pointer is down. The ref is what the
   * pointer handlers read, so a release always sees the last move even when
   * that move has not rendered yet; the state draws it.
   */
  const brushing = useRef<{ from: number; to: number } | undefined>(undefined);
  const [brush, setBrushDrawn] = useState<{ from: number; to: number }>();
  function setBrush(next: { from: number; to: number } | undefined) {
    brushing.current = next;
    setBrushDrawn(next);
  }

  function svgX(event: PointerEvent<SVGSVGElement>): number {
    const box = event.currentTarget.getBoundingClientRect();
    return box.width > 0 ? ((event.clientX - box.left) / box.width) * W : 0;
  }
  function nearest(x: number): number {
    let best = 0;
    xs.forEach((value, index) => {
      if (Math.abs(sx(value) - x) < Math.abs(sx(xs[best]) - x)) best = index;
    });
    return best;
  }
  function onkeydown(event: KeyboardEvent<SVGSVGElement>) {
    const last = xs.length - 1;
    const step: Record<string, number> = { ArrowLeft: (focused ?? last) - 1, ArrowRight: (focused ?? last) + 1, Home: 0, End: last };
    if (!(event.key in step)) return;
    event.preventDefault();
    setFocused(Math.max(0, Math.min(last, step[event.key])));
  }
  function release() {
    const selected = brushing.current;
    setBrush(undefined);
    // Only null values plotted: there is no time domain to brush.
    if (!selected || !onaction || xs.length === 0 || Math.abs(selected.to - selected.from) < 6) return;
    const at = (x: number) => bounds.x0 + ((x - PAD.left) / (W - PAD.left - PAD.right)) * (bounds.x1 - bounds.x0);
    const [from, to] = [at(Math.min(selected.from, selected.to)), at(Math.max(selected.from, selected.to))];
    onaction({ name: 'chart.range', input: { from: new Date(from).toISOString(), to: new Date(to).toISOString() } });
  }

  const bars = useMemo(() => (data && input.type === 'bar' && populated ? barRows(data, input.x, input.y) : []), [data, input, populated]);
  /** The bar value domain, always including zero; an all-zero chart spans one unit. */
  const barDomain = (() => {
    const values = bars.flatMap((row) => row.values.map((value) => value ?? 0));
    const [low, high] = [Math.min(0, ...values), Math.max(0, ...values)];
    return high > low ? { low, high } : { low: 0, high: 1 };
  })();
  /** With negative bars, one value line stays clear below the lowest bar so it never meets the category text. */
  const barFloor = H - PAD.bottom - (barDomain.low < 0 ? 14 : 0);
  const barY = (value: number) => barFloor - ((value - barDomain.low) / (barDomain.high - barDomain.low)) * (barFloor - PAD.top);
  /**
   * One drawn bar per category × `y`, positioned across the plot width and
   * spanning from the zero baseline up for positive values or down for negative ones. Values
   * are drawn only when every value fits its slot, and category text is thinned
   * to every `stride`-th bar and clamped inside the plot, so dense results never
   * overprint.
   */
  const barCells = (() => {
    if (input.type !== 'bar') return [];
    const ys = input.y;
    const cells = bars.flatMap((row) =>
      row.values.map((value, position) => {
        const label = ys.length > 1 ? `${row.label} · ${ys[position]}` : row.label;
        const text = label.length > MAX_CHARS ? `${label.slice(0, MAX_CHARS - 1)}…` : label;
        return { label, text, value, shown: value === null ? '—' : fmtNumber(value) };
      })
    );
    const slot = (W - PAD.left - PAD.right) / Math.max(1, cells.length);
    const width = Math.min(48, slot * 0.7);
    const values = Math.max(...cells.map((cell) => cell.shown.length)) * GLYPH + 4 <= slot;
    const stride = Math.ceil((Math.max(...cells.map((cell) => cell.text.length)) * GLYPH + 8) / slot);
    return cells.map((cell, index) => {
      const value = cell.value ?? 0;
      const [y, bottom] = [barY(Math.max(0, value)), barY(Math.min(0, value))];
      const x = PAD.left + index * slot + (slot - width) / 2;
      const half = (cell.text.length * GLYPH) / 2;
      const labelX = index % stride === 0 ? Math.min(Math.max(x + width / 2, half), W - half) : undefined;
      return { ...cell, x, width, y, height: bottom - y, valueY: value < 0 ? bottom + 12 : y - 4, values, labelX };
    });
  })();

  const stat = (() => {
    if (!data || input.type !== 'stat' || !populated) return undefined;
    const index = input.y ? columnIndex(data, input.y[0]) : 0;
    const value = data.rows[0]?.[index];
    return value === null || value === undefined ? undefined : numeric(value);
  })();

  const openInQuery = () => {
    if (executed) onaction?.({ name: 'chart.open_in_query', input: executed });
  };

  /** A series' key swatch: its line with its marker at the middle. */
  const swatch = (look: ReturnType<typeof style>) => (
    <svg viewBox="0 0 24 8" width="24" height="8" aria-hidden="true">
      <line x1="0" x2="24" y1="4" y2="4" stroke={look.stroke} strokeDasharray={look.dash} />
      <path d={marker(look.marker, 12, 4)} fill={look.stroke} stroke={look.marker === 'cross' ? look.stroke : undefined} strokeWidth={look.marker === 'cross' ? 1.6 : undefined} />
    </svg>
  );

  /** The selectable series summary: every series with its Latest, Max and Mean. */
  const legend = () => (
    <div className="wyrd-chart-series">
      <p className="wyrd-chart-tally">
        {`${lines.length} series${drawn.length < lines.length ? ` · ${drawn.length} shown` : ''}${identity ? ' · exact Latest, Max and Mean' : ''}`}
        <span className="wyrd-chart-actions">
          {drawn.length < lines.length && (
            <button type="button" className="wyrd-chart-show-all" onClick={() => choose(new Set(lines.map((line) => line.key)))}>
              Show all
            </button>
          )}
          {hosted && onaction && <ActionButton label="Open in Query" icon="↗" state={actions['chart.open_in_query']} disabled={!executed} onclick={openInQuery} />}
        </span>
      </p>
      {identity && (exact?.state === 'denied' || exact?.state === 'error') ? (
        <EmptyState state={exact.state} problem={exact.problem} />
      ) : identity && exact?.state === 'loading' ? (
        <EmptyState state="loading" title="Reading the exact summary" />
      ) : null}
      <table className="wyrd-chart-table wyrd-chart-legend">
        <thead>
          <tr>
            <th scope="col">
              <span className="wyrd-chart-quiet">Shown</span>
            </th>
            <th scope="col">{(input.type === 'timeseries' && input.series) || 'series'}</th>
            <th scope="col">Latest</th>
            <th scope="col">Max</th>
            <th scope="col">Mean</th>
          </tr>
        </thead>
        <tbody>
          {lines.map((line, index) => {
            const look = style(index, line.label);
            const values = exactOf(line.key);
            const plotted = summary(line.points);
            return (
              <tr key={line.key} className={visible.has(line.key) ? undefined : 'wyrd-chart-off'}>
                <td>
                  {/* The box shows what is drawn; a host may not accept the change. */}
                  <input type="checkbox" checked={visible.has(line.key)} aria-label={`Show ${line.label}`} onChange={() => toggle(line.key)} />
                </td>
                <th scope="row">
                  <span className="wyrd-chart-who">
                    {swatch(look)}
                    {identity ? (
                      // A bounded caption; opening it lists every recorded identity cell.
                      <button
                        type="button"
                        className="wyrd-chart-caption"
                        title={line.label}
                        aria-expanded={inspected === line.key}
                        onClick={() => setInspected(inspected === line.key ? undefined : line.key)}
                      >
                        {line.label}
                      </button>
                    ) : (
                      <span className="wyrd-chart-caption">{line.label}</span>
                    )}
                  </span>
                  {identity && inspected === line.key && (
                    <dl className="wyrd-chart-dimensions">
                      {(JSON.parse(line.key) as unknown[]).map((cell, at) => (
                        <Fragment key={at}>
                          <dt>{identity[at]}</dt>
                          <dd>{cell === null ? '∅' : String(cell)}</dd>
                        </Fragment>
                      ))}
                    </dl>
                  )}
                </th>
                {identity ? (
                  <>
                    <td>{values ? String(values.latest ?? '∅') : '—'}</td>
                    <td>{values ? String(values.max ?? '∅') : '—'}</td>
                    <td>{values ? String(values.mean ?? '∅') : '—'}</td>
                  </>
                ) : (
                  <>
                    <td>{fmtNumber(plotted.latest)}</td>
                    <td>{fmtNumber(plotted.max)}</td>
                    <td>{fmtNumber(plotted.mean)}</td>
                  </>
                )}
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );

  /** The populated plot of the input's type. */
  const plot = () => {
    if (input.type === 'timeseries') {
      const at = focused === undefined ? undefined : xs[focused];
      return (
        <>
          {/* The plot is keyboard-operable: focus opens the tooltip and arrows walk it. */}
          <div className="wyrd-chart-box" ref={measureBox}>
            <svg
              className="wyrd-chart-plot"
              viewBox={`0 0 ${W} ${H}`}
              role="application"
              aria-roledescription="chart"
              tabIndex={0}
              aria-label={`${input.title ?? 'Time series'}: ${drawn.map((line) => line.label).join(', ')}`}
              onFocus={() => setFocused((current) => current ?? xs.length - 1)}
              onBlur={() => setFocused(undefined)}
              onKeyDown={onkeydown}
              onPointerDown={(event) => {
                const x = svgX(event);
                setBrush(onaction ? { from: x, to: x } : undefined);
                event.currentTarget.setPointerCapture?.(event.pointerId);
              }}
              onPointerMove={(event) => {
                const x = svgX(event);
                const held = brushing.current;
                if (held) setBrush({ ...held, to: x });
                else setFocused(nearest(x));
              }}
              onPointerUp={release}
              onPointerLeave={() => {
                if (!brushing.current) setFocused(undefined);
              }}
            >
              {compact ? (
                <line className="wyrd-chart-baseline" x1="0" x2={W} y1={H - 0.5} y2={H - 0.5} />
              ) : trend ? (
                <>
                  {input.unit && (
                    <text className="wyrd-chart-axis wyrd-chart-unit" x={PAD.left - 8} y="10" textAnchor="end">
                      {input.unit}
                    </text>
                  )}
                  {ticks.map((tick) => (
                    <Fragment key={tick}>
                      <line className="wyrd-chart-grid" x1={PAD.left} x2={W - PAD.right} y1={sy(tick)} y2={sy(tick)} />
                      <text className="wyrd-chart-axis" x={PAD.left - 8} y={sy(tick) + 3.5} textAnchor="end">
                        {(format ?? fmtNumber)(tick)}
                      </text>
                    </Fragment>
                  ))}
                  {xLabels.map((label) => (
                    <text className="wyrd-chart-axis" key={label.at} x={sx(label.at)} y={H - 6} textAnchor={label.anchor}>
                      {label.text}
                    </text>
                  ))}
                </>
              ) : (
                <>
                  {ticks.map((tick) => (
                    <Fragment key={tick}>
                      <line className="wyrd-chart-grid" x1="0" x2={W} y1={sy(tick)} y2={sy(tick)} />
                      <text className="wyrd-chart-axis" x="0" y={sy(tick) - 4}>
                        {fmtNumber(tick)}
                      </text>
                    </Fragment>
                  ))}
                  {xLabels.map((label) => (
                    <text className="wyrd-chart-axis" key={label.at} x={sx(label.at)} y={H - 4} textAnchor={label.anchor}>
                      {label.text}
                    </text>
                  ))}
                </>
              )}
              {columns.map((column) => (
                <Fragment key={column.x}>
                  {column.segments.map((segment) => {
                    if (!(segment.to > segment.from)) return null;
                    const fill = style(segment.index, segment.label).stroke;
                    return (
                      <rect
                        key={segment.label}
                        className={`wyrd-chart-segment${fill === 'transparent' ? ' wyrd-chart-hollow' : ''}`}
                        x={Math.min(sx(column.x), W - PAD.right - barWidth)}
                        y={sy(segment.to)}
                        width={barWidth}
                        height={sy(segment.from) - sy(segment.to)}
                        fill={fill}
                      >
                        <title>{`${segment.label}: ${fmtNumber(segment.to - segment.from)}${unitLabel}`}</title>
                      </rect>
                    );
                  })}
                </Fragment>
              ))}
              {(stacked ? [] : lines).map((line, index) => {
                const look = style(index, line.label);
                if (!visible.has(line.key)) return null;
                return (
                  <Fragment key={line.key}>
                    {runs(line.points).map((run, part) => (
                      <polyline
                        key={part}
                        className="wyrd-chart-polyline"
                        points={run.map((point) => `${sx(point.x)},${sy(point.y)}`).join(' ')}
                        stroke={look.stroke}
                        strokeDasharray={look.dash}
                      />
                    ))}
                    {(line.points.length <= 60 ? line.points : []).map((point, occurrence) => (
                      <path
                        key={occurrence}
                        className="marker"
                        d={marker(look.marker, sx(point.x), sy(point.y))}
                        fill={look.stroke}
                        stroke={look.marker === 'cross' ? look.stroke : undefined}
                        strokeWidth={look.marker === 'cross' ? 1.6 : undefined}
                      />
                    ))}
                  </Fragment>
                );
              })}
              {at !== undefined && <line className="wyrd-chart-cursor" x1={sx(at)} x2={sx(at)} y1={PAD.top} y2={H - PAD.bottom} />}
              {brush && (
                <rect className="wyrd-chart-brush" x={Math.min(brush.from, brush.to)} y={PAD.top} width={Math.abs(brush.to - brush.from)} height={H - PAD.top - PAD.bottom} />
              )}
            </svg>
            {at !== undefined && (
              // Floats beside the cursor over the plot, so hovering never moves the page.
              <p className={`wyrd-chart-tooltip${sx(at) > W / 2 ? ' wyrd-chart-flip' : ''}`} role="status" style={{ left: `${(sx(at) / W) * 100}%` }}>
                <time dateTime={new Date(at).toISOString()}>{fmtInstant(at)}</time>
                {drawn.map((line) => {
                  const points = line.points.filter((each) => each.x === at);
                  return <span key={line.key}>{`${line.label}: ${points.length ? points.map((point) => point.text ?? spell(point.y)).join(', ') : '—'}`}</span>;
                })}
              </p>
            )}
          </div>
          {compact && (
            <p className="wyrd-chart-times" aria-hidden="true">
              {xLabels.map((label) => (
                <span key={label.at}>{label.text}</span>
              ))}
            </p>
          )}
          {trend ? (
            <ul className="wyrd-chart-latest">
              {drawn.map((line) => {
                const look = style(lines.indexOf(line), line.label);
                const last = line.points[line.points.length - 1].y;
                return (
                  <li key={line.key} data-series={line.label} data-latest={last}>
                    {swatch(look)}
                    <span>{line.label}</span>
                    <span className="wyrd-chart-v">{spell(last)}</span>
                  </li>
                );
              })}
            </ul>
          ) : !compact && !hosted ? (
            legend()
          ) : null}
        </>
      );
    }
    if (input.type === 'bar') {
      return (
        <div className="wyrd-chart-box" ref={measureBox}>
          <svg
            className="wyrd-chart-plot bars"
            viewBox={`0 0 ${W} ${H}`}
            role="img"
            aria-label={`${input.title ?? 'Bar chart'}: ${barCells.map((cell) => `${cell.label} ${cell.value === null ? 'no value' : cell.shown}${unitLabel}`).join(', ')}`}
          >
            <line className="wyrd-chart-grid" x1="0" x2={W} y1={barY(0)} y2={barY(0)} />
            {barCells.map((cell, index) => (
              <Fragment key={index}>
                <rect className="wyrd-chart-bar" x={cell.x} y={cell.y} width={cell.width} height={cell.height}>
                  <title>{`${cell.label}: ${cell.shown}${unitLabel}`}</title>
                </rect>
                {cell.values && (
                  <text className="wyrd-chart-value" x={cell.x + cell.width / 2} y={cell.valueY} textAnchor="middle">
                    {cell.shown}
                  </text>
                )}
                {cell.labelX !== undefined && (
                  <text className="wyrd-chart-axis" x={cell.labelX} y={H - 4} textAnchor="middle">
                    {cell.text}
                  </text>
                )}
              </Fragment>
            ))}
          </svg>
        </div>
      );
    }
    if (input.type === 'stat') {
      return (
        <p className="wyrd-chart-stat">
          {stat === undefined ? '—' : fmtNumber(stat)}
          {input.unit && <span className="wyrd-chart-unit">{input.unit}</span>}
        </p>
      );
    }
    if (!data) return null;
    return (
      // A wide result scrolls; the focusable region lets a keyboard reader pan it.
      <div className="wyrd-chart-scroller" role="region" aria-label={`${input.title ?? 'Result'} table`} tabIndex={0}>
        <table className="wyrd-chart-table">
          <thead>
            <tr>
              {data.columns.map((column, index) => (
                <th key={index} scope="col" title={column.data_type}>
                  {column.name}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {data.rows.map((row, index) => (
              <tr key={index}>
                {row.map((cell, position) => (
                  <td key={position}>{cell === null ? '∅' : typeof cell === 'object' ? JSON.stringify(cell) : String(cell)}</td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    );
  };

  /** The body's content for the result's state. */
  const body = () => {
    if (result.state === 'populated') {
      return (
        <>
          {degraded && data && <p className="wyrd-chart-partial">{`Some sources did not complete: ${data.terminal.warnings.join(', ') || 'see source completion'}.`}</p>}
          {plot()}
        </>
      );
    }
    if (result.state === 'empty') return <EmptyState state="empty" title="No data" detail={result.reason} />;
    if (result.state === 'loading') return <EmptyState state="loading" title="Running query" />;
    return <EmptyState state={result.state} problem={result.problem} />;
  };

  return (
    <section
      className={`wyrd-chart${compact ? ' wyrd-chart-compact' : ''}${trend ? ' wyrd-chart-trend' : ''}${hosted ? ' wyrd-chart-cards' : ''}`}
      aria-label={input.title ?? 'Chart'}
    >
      <div className="wyrd-chart-frame">
        <header className="wyrd-chart-head">
          {hosted ? (
            heading
          ) : (
            <>
              <h3 className="wyrd-chart-title">
                {input.title ?? 'Chart'}
                {input.unit && !compact && !trend && (
                  <>
                    {' '}
                    <span className="wyrd-chart-unit">· {input.unit}</span>
                  </>
                )}
              </h3>
              {trend && note && <span className="wyrd-chart-detail">{note}</span>}
              {headline && (
                <>
                  <span className="wyrd-chart-headline" style={{ color: headline.tone }}>
                    {headline.value}
                  </span>
                  {headline.detail && <span className="wyrd-chart-detail">{headline.detail}</span>}
                </>
              )}
              {compact && Object.keys(colors).length > 1 && (
                <span className="wyrd-chart-key" aria-label="Key">
                  {Object.entries(colors).map(([label, color]) => (
                    <span key={label}>
                      <i className={`${stacked ? '' : 'wyrd-chart-line'}${color === 'transparent' ? ' wyrd-chart-hollow' : ''}`.trim() || undefined} style={{ background: color }}></i>
                      {label}
                    </span>
                  ))}
                </span>
              )}
            </>
          )}
          {degraded && data && (
            <span title={data.terminal.warnings.join(', ')}>
              <StatusPill tone="warn" label="Partial result" />
            </span>
          )}
          {!compact && !hosted && onaction && (
            <span className="wyrd-chart-open">
              <ActionButton variant="link" label="Open in Query" icon="↗" state={actions['chart.open_in_query']} disabled={!executed} onclick={openInQuery} />
            </span>
          )}
        </header>

        <div className={`wyrd-chart-body${input.type === 'stat' && populated ? ' wyrd-chart-centered' : ''}`}>
          {body()}
          {note && !trend && populated && <p className="wyrd-chart-note">{note}</p>}
        </div>

        {!compact && !hosted && !trend && (
          <footer className="wyrd-chart-foot">
            <span>source</span>
            <code title={input.sql}>{input.sql}</code>
          </footer>
        )}
      </div>
      {hosted && input.type === 'timeseries' && populated && <div className="wyrd-chart-frame wyrd-chart-summary">{legend()}</div>}
    </section>
  );
}
