<!--
  One chart over read-only SQL: timeseries, bar, stat or table. A non-populated
  state renders EmptyState in place of the plot and never a value; a degraded
  terminal draws the plot with its partial notice. The footer names the exact
  SQL and, when the host handles it, offers Open in Query with the executed
  binds; without a handler, such as on the Query page itself, there is no link. A timeseries lists its
  series with their latest, largest and mean plotted values; unticking a series
  hides its line, and the series keeps its style while hidden.

  A host may key the series by typed `identity` columns instead: every
  recorded point stays on its own series, nothing is summed or folded, and the
  series table shows the exact `summary` rows under the same identity. Past
  twenty series only the first twenty start shown, and the table says so. A
  host that passes `shown` owns which series are drawn and hears each change
  through `onseries`. A `headline` sets its value beside the title with a
  muted detail, and a `note` reads under the plot. `compact` draws a headline overview tile without the
  table and footer: a 56px plot with no axis text, its time labels beneath,
  and a key when the host names several `colors`; `bars` stacks a
  timeseries' series as bars, as does the input's `mark: 'bar'`, coloured by `colors` when the host names a
  colour per caption; a `transparent` colour draws a dashed outline, for a
  series that is counted without being one of the values. Series take the palette's series order by position
  unless the host names a colour, and every fill is drawn at full strength.
  `trend` draws an overview trend: a 140px plot with the unit over a gutter
  of five value gridlines, up to six time labels, a gap where a bucket has no
  sample, the `note` beside the title, and a key naming each series with its
  latest value in place of the table and footer; Open in Query and brushing
  stay. `format` spells the trend's values, ticks and tooltip.
  A host `heading` replaces the chart's own header and splits it into two
  cards: the plot under that heading, then the selectable series summary
  with Show all and Open in Query in place of the SQL footer. A keyed series' caption stays one line; opening
  it lists every recorded identity cell, and an equal-instant sample keeps its
  own marker and tooltip value. A keyed result's `text` column, when present,
  is the tooltip's spelling of each value, so a host-qualified value such as
  a lower bound reads `≥`.
-->
<script lang="ts">
  import type { Snippet } from 'svelte';
  import type { ActionProps } from '../contract.js';
  import { bucketWidth, type ChartProps } from '../loaders.js';
  import { fmtInstant, fmtNumber } from '../format.js';
  import type { Loaded, QueryResult } from '../contract.js';
  import { MAX_SERIES, SERIES_COLORS, barRows, columnIndex, identityKey, numeric, recordedSeries, timeSeries } from '../plot.js';
  import ActionButton from './ActionButton.svelte';
  import EmptyState from './EmptyState.svelte';
  import StatusPill from './StatusPill.svelte';

  let {
    input,
    executed,
    result,
    actions = {},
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
    colors = {},
    heading,
    note
  }: ChartProps &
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
      heading?: Snippet;
    } = $props();

  /**
   * Rendered plot box. The plot draws in CSS pixels at the box's size, so text
   * keeps its size and a host that widens or heightens the panel gets a larger
   * plot; 560×160 is the fallback before layout.
   */
  /** Whether a timeseries draws stacked bars: the host's `bars`, or the input's own `mark`. */
  const stacked = $derived(stackBars || (input.type === 'timeseries' && input.mark === 'bar'));
  let boxWidth = $state(0);
  let boxHeight = $state(0);
  const W = $derived(boxWidth > 64 ? boxWidth : 560);
  const H = $derived(Math.max(compact ? 56 : trend ? 140 : 160, boxHeight));
  /**
   * Tick labels sit above their gridline at the left; the gutter keeps the
   * first points clear of them. A compact tile draws no axis text, so its
   * plot fills the box and its baseline is the box's bottom edge.
   */
  const PAD = $derived(
    compact ? { left: 0, right: 0, top: 2, bottom: 0 } : trend ? { left: 56, right: 14, top: 18, bottom: 24 } : { left: 32, right: 6, top: 16, bottom: 22 }
  );
  /** A trend value as the host spells it, else as a plotted number with its unit. */
  const spell = (value: number) => (format ? format(value) : `${fmtNumber(value)}${unitLabel}`);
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

  const data = $derived(result.state === 'populated' || result.state === 'empty' ? result.data : undefined);
  const degraded = $derived(data?.terminal.outcome === 'degraded');

  /** Exact summary rows by series key, in the summary's order. */
  const exactRows = $derived(
    identity && exact?.state === 'populated' ? new Map(exact.data.rows.map((row) => [identityKey(exact.data, row, identity), row])) : undefined
  );
  const lines = $derived.by(() => {
    if (!data || input.type !== 'timeseries' || result.state !== 'populated') return [];
    if (!identity) return timeSeries(data, input.x, input.y, input.series);
    const recorded = recordedSeries(data, input.x, input.y[0], identity);
    const order = exactRows ? [...exactRows.keys()] : [];
    const at = (key: string) => (order.includes(key) ? order.indexOf(key) : order.length);
    return recorded.sort((a, b) => at(a.key) - at(b.key));
  });
  const xs = $derived([...new Set(lines.flatMap((line) => line.points.map((point) => point.x)))].sort((a, b) => a - b));
  /** Series the reader chose to draw, by key, when the host does not own the choice; unset draws the first twenty. */
  let chosen = $state.raw<ReadonlySet<string>>();
  /** The keyed series whose full recorded identity the reader opened. */
  let inspected = $state<string>();
  const visible = $derived(shown ?? chosen ?? new Set(lines.slice(0, MAX_SERIES).map((line) => line.key)));
  const drawn = $derived(lines.filter((line) => visible.has(line.key)));
  /** Latest, largest and mean of the values a series plotted; it has at least one. */
  const summary = (points: readonly { y: number }[]) => ({
    latest: points[points.length - 1].y,
    max: Math.max(...points.map((point) => point.y)),
    mean: points.reduce((sum, point) => sum + point.y, 0) / points.length
  });
  /** The exact Latest, Max and Mean text of a keyed series, when the host supplied them. */
  const exactOf = (key: string) => {
    const row = exactRows?.get(key);
    if (!row || exact?.state !== 'populated') return undefined;
    const cell = (name: string) => row[columnIndex(exact.data, name)];
    return { latest: cell('latest'), max: cell('max'), mean: cell('mean') };
  };
  function choose(next: ReadonlySet<string>) {
    if (onseries) onseries(next);
    else chosen = next;
  }
  function toggle(key: string) {
    const next = new Set(visible);
    if (!next.delete(key)) next.add(key);
    choose(next);
  }
  /** Stacked bar geometry: per instant, each drawn series' segment from its running base. */
  const columns = $derived.by(() => {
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
  });
  /**
   * The chart's absolute range and its bucket width: the time axis spans the
   * whole range, so a quiet stretch reads as empty time and a brush maps to
   * real instants even when every point falls in one bucket.
   */
  const queried = $derived.by(() => {
    const range = input.range && 'from' in input.range ? input.range : undefined;
    const [x0, x1] = range ? [Date.parse(range.from), Date.parse(range.to)] : [NaN, NaN];
    return range && x0 < x1 ? { x0, x1, bucket: bucket ?? bucketWidth(range) } : undefined;
  });
  const bounds = $derived.by(() => {
    const ys = stacked ? columns.map((column) => column.total) : drawn.flatMap((line) => line.points.map((point) => point.y));
    const [low, high] = [Math.min(0, ...ys), Math.max(0, ...ys)];
    // Zero always shows; each signed side rounds outward, and an all-zero plot still spans one unit.
    const y0 = low < 0 ? -niceCeil(-low) : 0;
    const [x0, x1] = queried ? [Math.min(queried.x0, xs[0] ?? queried.x0), Math.max(queried.x1, xs[xs.length - 1] ?? queried.x1)] : [xs[0], xs[xs.length - 1]];
    return { x0, x1, y0, y1: high > 0 ? (trend ? quarterCeil(high) : niceCeil(high)) : y0 < 0 ? 0 : 1 };
  });
  const sx = (x: number) =>
    PAD.left + (bounds.x1 > bounds.x0 ? ((x - bounds.x0) / (bounds.x1 - bounds.x0)) * (W - PAD.left - PAD.right) : 0);
  const sy = (y: number) => H - PAD.bottom - ((y - bounds.y0) / (bounds.y1 - bounds.y0)) * (H - PAD.top - PAD.bottom);
  const ticks = $derived((trend ? [0, 0.25, 0.5, 0.75, 1] : [0, 0.5, 1]).map((share) => bounds.y0 + share * (bounds.y1 - bounds.y0)));
  /**
   * Up to four x labels across the axis, or one per 110px up to six in a
   * trend: clock time within a day and a half, else the date, which a trend
   * spells `24 Nov`.
   */
  const xLabels = $derived.by(() => {
    if (xs.length === 0) return [];
    const short = bounds.x1 - bounds.x0 <= 36 * 3_600_000;
    const day = (at: Date) => `${at.getUTCDate()} ${at.toLocaleString('en-US', { month: 'short', timeZone: 'UTC' })}`;
    const label = (ms: number) => (!short && trend ? day(new Date(ms)) : new Date(ms).toISOString().slice(short ? 11 : 5, short ? 16 : 10));
    const n = trend ? Math.max(2, Math.min(6, Math.floor(W / 110))) : 4;
    const picks = bounds.x1 > bounds.x0 ? Array.from({ length: n }, (_, share) => bounds.x0 + (share / (n - 1)) * (bounds.x1 - bounds.x0)) : [bounds.x0];
    return picks.map((at, position) => ({
      at,
      text: label(at),
      anchor: position === 0 ? 'start' : position === picks.length - 1 ? 'end' : 'middle'
    }));
  });
  /** One bar's width: its bucket's share of the axis, else an equal share per instant. */
  const barWidth = $derived.by(() => {
    const plot = W - PAD.left - PAD.right;
    const step = queried?.bucket ?? columns[0]?.step;
    return Math.max(1, (step && bounds.x1 > bounds.x0 ? (step / (bounds.x1 - bounds.x0)) * plot : plot / Math.max(1, xs.length)) * 0.8);
  });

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
  let focused = $state<number | undefined>();
  /** Brush selection in SVG x units while a pointer is down. */
  let brush = $state<{ from: number; to: number } | undefined>();

  function svgX(event: PointerEvent): number {
    const box = (event.currentTarget as SVGElement).getBoundingClientRect();
    return box.width > 0 ? ((event.clientX - box.left) / box.width) * W : 0;
  }
  function nearest(x: number): number {
    let best = 0;
    xs.forEach((value, index) => {
      if (Math.abs(sx(value) - x) < Math.abs(sx(xs[best]) - x)) best = index;
    });
    return best;
  }
  function onkeydown(event: KeyboardEvent) {
    const last = xs.length - 1;
    const step: Record<string, number> = { ArrowLeft: (focused ?? last) - 1, ArrowRight: (focused ?? last) + 1, Home: 0, End: last };
    if (!(event.key in step)) return;
    event.preventDefault();
    focused = Math.max(0, Math.min(last, step[event.key]));
  }
  function release() {
    const selected = brush;
    brush = undefined;
    // Only null values plotted: there is no time domain to brush.
    if (!selected || !onaction || xs.length === 0 || Math.abs(selected.to - selected.from) < 6) return;
    const at = (x: number) => bounds.x0 + ((x - PAD.left) / (W - PAD.left - PAD.right)) * (bounds.x1 - bounds.x0);
    const [from, to] = [at(Math.min(selected.from, selected.to)), at(Math.max(selected.from, selected.to))];
    onaction({ name: 'chart.range', input: { from: new Date(from).toISOString(), to: new Date(to).toISOString() } });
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

  const bars = $derived(data && input.type === 'bar' && result.state === 'populated' ? barRows(data, input.x, input.y) : []);
  /** The bar value domain, always including zero; an all-zero chart spans one unit. */
  const barDomain = $derived.by(() => {
    const values = bars.flatMap((row) => row.values.map((value) => value ?? 0));
    const [low, high] = [Math.min(0, ...values), Math.max(0, ...values)];
    return high > low ? { low, high } : { low: 0, high: 1 };
  });
  /** With negative bars, one value line stays clear below the lowest bar so it never meets the category text. */
  const barFloor = $derived(H - PAD.bottom - (barDomain.low < 0 ? 14 : 0));
  const barY = (value: number) => barFloor - ((value - barDomain.low) / (barDomain.high - barDomain.low)) * (barFloor - PAD.top);
  /** Width of one 10px Fragment Mono glyph, for fitting bar text without measuring. */
  const GLYPH = 6;
  /** Longest category text drawn under a bar; the full name stays in the tooltip and aria-label. */
  const MAX_CHARS = 16;
  /**
   * One drawn bar per category × `y`, positioned across the plot width and
   * spanning from the zero baseline up for positive values or down for negative ones. Values
   * are drawn only when every value fits its slot, and category text is thinned
   * to every `stride`-th bar and clamped inside the plot, so dense results never
   * overprint.
   */
  const barCells = $derived.by(() => {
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
  });

  const stat = $derived.by(() => {
    if (!data || input.type !== 'stat' || result.state !== 'populated') return undefined;
    const index = input.y ? columnIndex(data, input.y[0]) : 0;
    const value = data.rows[0]?.[index];
    return value === null || value === undefined ? undefined : numeric(value);
  });

  const unitLabel = $derived(input.unit ? ` ${input.unit}` : '');
</script>

<section class="chart" class:compact class:trend class:cards={heading} aria-label={input.title ?? 'Chart'}>
  <div class="frame">
  <header>
    {#if heading}
      {@render heading()}
    {:else}
    <h3>{input.title ?? 'Chart'}{#if input.unit && !compact && !trend}{' '}<span class="unit">· {input.unit}</span>{/if}</h3>
    {#if trend && note}<span class="detail">{note}</span>{/if}
    {#if headline}<span class="headline" style:color={headline.tone}>{headline.value}</span>{#if headline.detail}<span class="detail">{headline.detail}</span>{/if}{/if}
    {#if compact && Object.keys(colors).length > 1}
      <span class="key" aria-label="Key">{#each Object.entries(colors) as [label, color] (label)}<span><i class:line={!stacked} class:hollow={color === 'transparent'} style:background={color}></i>{label}</span>{/each}</span>
    {/if}
    {/if}
    {#if degraded && data}
      <span title={data.terminal.warnings.join(', ')}><StatusPill tone="warn" label="Partial result" /></span>
    {/if}
    {#if !compact && !heading && onaction}
    <span class="open">
      <ActionButton
        variant="link"
        label="Open in Query"
        icon="↗"
        state={actions['chart.open_in_query']}
        disabled={!executed}
        onclick={() => executed && onaction?.({ name: 'chart.open_in_query', input: executed })}
      />
    </span>
    {/if}
  </header>

  <div class="body" class:centered={input.type === 'stat' && result.state === 'populated'} >
    {#if result.state === 'populated'}
      {#if degraded && data}
        <p class="partial">Some sources did not complete: {data.terminal.warnings.join(', ') || 'see source completion'}.</p>
      {/if}
      {#if input.type === 'timeseries'}
        <!-- The plot is keyboard-operable: focus opens the tooltip and arrows walk it. -->
        <div class="box" bind:clientWidth={boxWidth} bind:clientHeight={boxHeight}>
          <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
          <svg
            class="plot"
            viewBox="0 0 {W} {H}"
            role="application"
            aria-roledescription="chart"
            tabindex="0"
            aria-label="{input.title ?? 'Time series'}: {drawn.map((line) => line.label).join(', ')}"
            onfocus={() => (focused ??= xs.length - 1)}
            onblur={() => (focused = undefined)}
            {onkeydown}
            onpointerdown={(event) => {
              const x = svgX(event);
              brush = onaction ? { from: x, to: x } : undefined;
              (event.currentTarget as Element).setPointerCapture?.(event.pointerId);
            }}
            onpointermove={(event) => {
              const x = svgX(event);
              if (brush) brush = { ...brush, to: x };
              else focused = nearest(x);
            }}
            onpointerup={release}
            onpointerleave={() => (brush ? undefined : (focused = undefined))}
          >
            {#if compact}
              <line class="baseline" x1="0" x2={W} y1={H - 0.5} y2={H - 0.5} />
            {:else if trend}
              {#if input.unit}<text class="axis unit" x={PAD.left - 8} y="10" text-anchor="end">{input.unit}</text>{/if}
              {#each ticks as tick (tick)}
                <line class="grid" x1={PAD.left} x2={W - PAD.right} y1={sy(tick)} y2={sy(tick)} />
                <text class="axis" x={PAD.left - 8} y={sy(tick) + 3.5} text-anchor="end">{(format ?? fmtNumber)(tick)}</text>
              {/each}
              {#each xLabels as label (label.at)}
                <text class="axis" x={sx(label.at)} y={H - 6} text-anchor={label.anchor}>{label.text}</text>
              {/each}
            {:else}
              {#each ticks as tick (tick)}
                <line class="grid" x1="0" x2={W} y1={sy(tick)} y2={sy(tick)} />
                <text class="axis" x="0" y={sy(tick) - 4}>{fmtNumber(tick)}</text>
              {/each}
              {#each xLabels as label (label.at)}
                <text class="axis" x={sx(label.at)} y={H - 4} text-anchor={label.anchor}>{label.text}</text>
              {/each}
            {/if}
            {#each columns as column (column.x)}
              {@const width = barWidth}
              {#each column.segments as segment (segment.label)}
                {#if segment.to > segment.from}
                  {@const fill = style(segment.index, segment.label).stroke}
                  <rect class="segment" class:hollow={fill === 'transparent'} x={Math.min(sx(column.x), W - PAD.right - width)} y={sy(segment.to)} {width} height={sy(segment.from) - sy(segment.to)} {fill}>
                    <title>{segment.label}: {fmtNumber(segment.to - segment.from)}{unitLabel}</title>
                  </rect>
                {/if}
              {/each}
            {/each}
            {#each stacked ? [] : lines as line, index (line.key)}
              {@const look = style(index, line.label)}
              {#if visible.has(line.key)}
              {#each runs(line.points) as run, part (part)}
                <polyline points={run.map((point) => `${sx(point.x)},${sy(point.y)}`).join(' ')} stroke={look.stroke} stroke-dasharray={look.dash} />
              {/each}
              {#each line.points.length <= 60 ? line.points : [] as point, occurrence (occurrence)}
                <path class="marker" d={marker(look.marker, sx(point.x), sy(point.y))} fill={look.stroke} stroke={look.marker === 'cross' ? look.stroke : undefined} stroke-width={look.marker === 'cross' ? 1.6 : undefined} />
              {/each}
              {/if}
            {/each}
            {#if focused !== undefined && xs[focused] !== undefined}
              <line class="cursor" x1={sx(xs[focused])} x2={sx(xs[focused])} y1={PAD.top} y2={H - PAD.bottom} />
            {/if}
            {#if brush}
              <rect class="brush" x={Math.min(brush.from, brush.to)} y={PAD.top} width={Math.abs(brush.to - brush.from)} height={H - PAD.top - PAD.bottom} />
            {/if}
          </svg>
          {#if focused !== undefined && xs[focused] !== undefined}
            {@const at = xs[focused]}
            <!-- Floats beside the cursor over the plot, so hovering never moves the page. -->
            <p class="tooltip" role="status" class:flip={sx(at) > W / 2} style:left="{(sx(at) / W) * 100}%">
              <time datetime={new Date(at).toISOString()}>{fmtInstant(at)}</time>
              {#each drawn as line (line.key)}
                {@const points = line.points.filter((each) => each.x === at)}
                <span>{line.label}: {points.length ? points.map((point) => point.text ?? spell(point.y)).join(', ') : '—'}</span>
              {/each}
            </p>
          {/if}
        </div>
        {#if compact}
          <p class="times" aria-hidden="true">{#each xLabels as label (label.at)}<span>{label.text}</span>{/each}</p>
        {/if}
        {#if trend}
          <ul class="latest">
            {#each drawn as line (line.key)}
              {@const look = style(lines.indexOf(line), line.label)}
              {@const last = line.points[line.points.length - 1].y}
              <li data-series={line.label} data-latest={last}>
                <svg viewBox="0 0 24 8" width="24" height="8" aria-hidden="true">
                  <line x1="0" x2="24" y1="4" y2="4" stroke={look.stroke} stroke-dasharray={look.dash} />
                  <path d={marker(look.marker, 12, 4)} fill={look.stroke} stroke={look.marker === 'cross' ? look.stroke : undefined} stroke-width={look.marker === 'cross' ? 1.6 : undefined} />
                </svg>
                <span>{line.label}</span><span class="v">{spell(last)}</span>
              </li>
            {/each}
          </ul>
        {:else if !compact && !heading}{@render legend()}{/if}
      {:else if input.type === 'bar'}
        <div class="box" bind:clientWidth={boxWidth} bind:clientHeight={boxHeight}>
          <svg
            class="plot bars"
            viewBox="0 0 {W} {H}"
            role="img"
            aria-label="{input.title ?? 'Bar chart'}: {barCells.map((cell) => `${cell.label} ${cell.value === null ? 'no value' : cell.shown}${unitLabel}`).join(', ')}"
          >
            <line class="grid" x1="0" x2={W} y1={barY(0)} y2={barY(0)} />
            {#each barCells as cell, index (index)}
              <rect class="bar" x={cell.x} y={cell.y} width={cell.width} height={cell.height}><title>{cell.label}: {cell.shown}{unitLabel}</title></rect>
              {#if cell.values}<text class="value" x={cell.x + cell.width / 2} y={cell.valueY} text-anchor="middle">{cell.shown}</text>{/if}
              {#if cell.labelX !== undefined}<text class="axis" x={cell.labelX} y={H - 4} text-anchor="middle">{cell.text}</text>{/if}
            {/each}
          </svg>
        </div>
      {:else if input.type === 'stat'}
        <p class="stat">{stat === undefined ? '—' : fmtNumber(stat)}{#if input.unit}<span class="unit">{input.unit}</span>{/if}</p>
      {:else if data}
        <!-- A wide result scrolls; the focusable region lets a keyboard reader pan it. -->
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="scroller" role="region" aria-label="{input.title ?? 'Result'} table" tabindex="0">
          <table>
            <thead>
              <tr>{#each data.columns as column, index (index)}<th scope="col" title={column.data_type}>{column.name}</th>{/each}</tr>
            </thead>
            <tbody>
              {#each data.rows as row, index (index)}
                <tr>{#each row as cell, position (position)}<td>{cell === null ? '∅' : typeof cell === 'object' ? JSON.stringify(cell) : String(cell)}</td>{/each}</tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    {:else if result.state === 'empty'}
      <EmptyState state="empty" title="No data" detail={result.reason} />
    {:else if result.state === 'loading'}
      <EmptyState state="loading" title="Running query" />
    {:else}
      <EmptyState state={result.state} problem={result.problem} />
    {/if}
    {#if note && !trend && result.state === 'populated'}<p class="note">{note}</p>{/if}
  </div>

  {#if !compact && !heading && !trend}
  <footer>
    <span>source</span>
    <code title={input.sql}>{input.sql}</code>
  </footer>
  {/if}
  </div>
  {#if heading && input.type === 'timeseries' && result.state === 'populated'}
    <div class="frame summary">{@render legend()}</div>
  {/if}
</section>

{#snippet legend()}
        <div class="series">
          <p>
            {lines.length} series{drawn.length < lines.length ? ` · ${drawn.length} shown` : ''}{identity ? ' · exact Latest, Max and Mean' : ''}
            <span class="actions">
              {#if drawn.length < lines.length}<button type="button" onclick={() => choose(new Set(lines.map((line) => line.key)))}>Show all</button>{/if}
              {#if heading && onaction}
                <ActionButton
                  label="Open in Query"
                  icon="↗"
                  state={actions['chart.open_in_query']}
                  disabled={!executed}
                  onclick={() => executed && onaction?.({ name: 'chart.open_in_query', input: executed })}
                />
              {/if}
            </span>
          </p>
          {#if identity && (exact?.state === 'denied' || exact?.state === 'error')}
            <EmptyState state={exact.state} problem={exact.problem} />
          {:else if identity && exact?.state === 'loading'}
            <EmptyState state="loading" title="Reading the exact summary" />
          {/if}
          <table class="legend">
            <thead>
              <tr><th scope="col"><span class="quiet">Shown</span></th><th scope="col">{(input.type === 'timeseries' && input.series) || 'series'}</th><th scope="col">Latest</th><th scope="col">Max</th><th scope="col">Mean</th></tr>
            </thead>
            <tbody>
              {#each lines as line, index (line.key)}
                {@const look = style(index, line.label)}
                {@const values = exactOf(line.key)}
                {@const plotted = summary(line.points)}
                <tr class:off={!visible.has(line.key)}>
                  <td><input type="checkbox" checked={visible.has(line.key)} aria-label="Show {line.label}" onchange={(event) => {
                        toggle(line.key);
                        // The box shows what is drawn; a host may not accept the change.
                        event.currentTarget.checked = visible.has(line.key);
                      }} /></td>
                  <th scope="row">
                    <span class="who">
                      <svg viewBox="0 0 24 8" width="24" height="8" aria-hidden="true">
                        <line x1="0" x2="24" y1="4" y2="4" stroke={look.stroke} stroke-dasharray={look.dash} />
                        <path d={marker(look.marker, 12, 4)} fill={look.stroke} stroke={look.marker === 'cross' ? look.stroke : undefined} stroke-width={look.marker === 'cross' ? 1.6 : undefined} />
                      </svg>
                      {#if identity}
                        <!-- A bounded caption; opening it lists every recorded identity cell. -->
                        <button type="button" class="caption" title={line.label} aria-expanded={inspected === line.key} onclick={() => (inspected = inspected === line.key ? undefined : line.key)}
                          >{line.label}</button
                        >
                      {:else}
                        <span class="caption">{line.label}</span>
                      {/if}
                    </span>
                    {#if identity && inspected === line.key}
                      <dl class="dimensions">
                        {#each JSON.parse(line.key) as cell, at (at)}<dt>{identity[at]}</dt><dd>{cell === null ? '∅' : String(cell)}</dd>{/each}
                      </dl>
                    {/if}
                  </th>
                  {#if identity}
                    <td>{values ? String(values.latest ?? '∅') : '—'}</td>
                    <td>{values ? String(values.max ?? '∅') : '—'}</td>
                    <td>{values ? String(values.mean ?? '∅') : '—'}</td>
                  {:else}
                    <td>{fmtNumber(plotted.latest)}</td>
                    <td>{fmtNumber(plotted.max)}</td>
                    <td>{fmtNumber(plotted.mean)}</td>
                  {/if}
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
{/snippet}

<style>
  .chart {
    display: flex;
    flex-direction: column;
    gap: 16px;
    min-width: 0;
    color: var(--text);
    font-family: var(--font-sans);
  }
  .frame {
    display: flex;
    flex: 1;
    flex-direction: column;
    min-width: 0;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
  }
  .summary {
    flex: none;
  }
  .cards header {
    justify-content: space-between;
    padding: 12px 14px;
  }
  .cards .body {
    padding: 14px;
  }
  header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 10px;
    border-bottom: 1px solid var(--border);
    padding: 10px 16px;
  }
  h3 {
    margin: 0;
    min-width: 0;
    color: var(--muted);
    font: 400 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }
  .open {
    margin-left: auto;
  }
  .headline {
    color: var(--text);
    font: 15px var(--font-mono);
    font-variant-numeric: tabular-nums;
  }
  .detail,
  .note {
    margin: 0;
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  .compact .frame {
    border: 0;
    background: transparent;
  }
  .compact header {
    align-items: baseline;
    border: 0;
    padding: 0 0 4px;
  }
  .compact .body {
    padding: 0;
  }
  .compact .body {
    gap: 4px;
  }
  .compact .box {
    flex: none;
    height: 56px;
    min-height: 56px;
  }
  .trend header {
    gap: 8px 12px;
    border-bottom-color: var(--border-soft);
    padding: 14px 20px;
  }
  .trend h3 {
    color: var(--text);
    font: var(--weight-strong, 600) 16px var(--font-sans);
    letter-spacing: normal;
    text-transform: none;
  }
  .trend .detail {
    font: 12px var(--font-sans);
  }
  .trend .plot {
    overflow: visible;
  }
  .trend .box {
    flex: none;
    height: 140px;
    min-height: 140px;
  }
  .trend .grid {
    stroke-dasharray: none;
    stroke: var(--border-soft);
  }
  .latest {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 16px;
    margin: 0;
    padding: 0;
    list-style: none;
    font: 12px var(--font-sans);
  }
  .latest li {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .latest .v {
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  .baseline {
    stroke: var(--border);
  }
  .times {
    display: flex;
    justify-content: space-between;
    margin: 0;
    color: var(--muted);
    font: 10px var(--font-mono);
  }
  .body {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: 8px;
    min-width: 0;
    padding: 12px 16px;
  }
  .centered {
    justify-content: center;
  }
  .partial {
    margin: 0;
    color: var(--warn);
    font: 11px var(--font-mono);
  }
  /* Fills the body's spare height, never less than the default plot. */
  .box {
    position: relative;
    flex: 1;
    min-height: 160px;
  }
  .plot {
    position: absolute;
    inset: 0;
    display: block;
    width: 100%;
    height: 100%;
    touch-action: none;
    user-select: none;
  }
  .plot:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: 2px;
  }
  polyline {
    fill: none;
    stroke-width: 1.6;
  }
  .grid {
    stroke: var(--border);
    stroke-dasharray: 3 3;
  }
  .axis,
  .value {
    fill: var(--muted);
    font: 10px var(--font-mono);
  }
  .value {
    fill: var(--text);
  }
  .bar {
    fill: var(--declare);
  }
  .cursor {
    stroke: var(--muted);
  }
  .brush {
    fill: var(--declare-soft);
    stroke: var(--declare);
    opacity: 0.6;
  }
  .tooltip {
    position: absolute;
    top: 0;
    z-index: 1;
    display: flex;
    flex-direction: column;
    gap: 2px;
    margin: 0 0 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 6px 8px;
    background: var(--surface);
    font: 11px var(--font-mono);
    white-space: nowrap;
    pointer-events: none;
  }
  .tooltip.flip {
    margin: 0 0 0 -8px;
    transform: translateX(-100%);
  }
  .series {
    max-height: 220px;
    overflow: auto;
  }
  .series p {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 8px;
    margin: 0 0 4px;
    font: 12px var(--font-mono);
  }
  .actions {
    display: flex;
    gap: 6px;
  }
  .summary .series {
    max-height: none;
  }
  .summary .series p {
    margin: 0;
    padding: 10px 14px;
    border-bottom: 1px solid var(--border);
  }
  .summary .legend th,
  .summary .legend td {
    height: 28px;
    padding: 0 14px;
  }
  .series p button {
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 2px 8px;
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-sans);
    cursor: pointer;
  }
  .legend {
    width: 100%;
    border-collapse: collapse;
    color: var(--text);
    font: 12px var(--font-mono);
    font-variant-numeric: tabular-nums;
  }
  .legend th,
  .legend td {
    height: 26px;
    padding: 0 6px;
    border-top: 1px solid var(--border-soft);
    text-align: right;
    white-space: nowrap;
  }
  .legend thead th {
    border-top: 0;
    color: var(--muted);
    font-size: 11px;
    font-weight: normal;
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }
  .legend th:nth-child(2),
  .legend td:first-child {
    width: 100%;
    text-align: left;
  }
  /* The caption column takes the spare width and no more, so the exact values always show. */
  .legend th:nth-child(2) {
    max-width: 0;
  }
  .who {
    display: flex;
    align-items: center;
    min-width: 0;
  }
  .caption {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    border: 0;
    padding: 0;
    background: transparent;
    color: inherit;
    font: inherit;
    text-align: left;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  button.caption {
    cursor: pointer;
  }
  .caption:focus-visible {
    outline: 2px solid var(--declare);
  }
  .dimensions {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    gap: 2px 8px;
    margin: 4px 0 6px 30px;
    color: var(--muted);
    white-space: normal;
  }
  .dimensions dd {
    margin: 0;
    overflow-wrap: anywhere;
    color: var(--text);
  }
  .key {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 12px;
    margin-left: auto;
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  .key i {
    display: inline-block;
    width: 8px;
    height: 8px;
    margin-right: 6px;
  }
  .key i.hollow {
    box-sizing: border-box;
    border: 1px dashed var(--muted);
  }
  .segment.hollow {
    stroke: var(--muted);
    stroke-dasharray: 2 2;
  }
  .key i.line {
    width: 10px;
    height: 2px;
    vertical-align: middle;
  }
  .legend td:first-child {
    width: 1%;
  }
  .legend tbody th {
    font-weight: normal;
    letter-spacing: normal;
    text-transform: none;
  }
  .legend tbody th svg {
    display: inline-block;
    margin-right: 6px;
    vertical-align: middle;
  }
  .off {
    color: var(--muted);
  }
  .quiet {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
  }
  .stat {
    margin: 0;
    padding: 8px 0;
    font: 600 40px/1.1 var(--font-sans);
    font-variant-numeric: tabular-nums;
  }
  .stat .unit {
    margin-left: 6px;
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  .unit {
    text-transform: none;
  }
  .scroller {
    max-height: 320px;
    margin: 0 -16px -12px;
    overflow: auto;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th {
    position: sticky;
    top: 0;
    border-bottom: 1px solid var(--border);
    padding: 8px 16px;
    background: var(--surface);
    color: var(--muted);
    font-size: 11px;
    font-weight: 400;
    letter-spacing: 0.06em;
    text-align: left;
    text-transform: uppercase;
  }
  td {
    padding: 9px 16px;
    white-space: nowrap;
  }
  tbody tr:not(:last-child) td {
    border-bottom: 1px solid var(--border-soft);
  }
  footer {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
    border-top: 1px solid var(--border-soft);
    padding: 8px 16px;
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  footer code {
    min-width: 0;
    overflow: hidden;
    font: inherit;
    color: var(--text);
    text-overflow: ellipsis;
    white-space: nowrap;
  }
</style>
