<!--
  Recorded points over a numeric x, such as a metric's steps, for one or more
  series: straight segments between recorded points, never smoothed or
  filled. It follows Chart's look: the series palette with a dash and marker
  per series, a nearest-sample cursor and a tooltip driven by pointer or
  keyboard. A null y is a gap, never a zero, and the tooltip reads only
  recorded samples. Chart plots time on x; this plots any number.
-->
<script lang="ts">
  import { SERIES_COLORS } from '../plot.js';

  type Point = readonly [x: number, y: number | null];
  interface Props {
    series: readonly { readonly label: string; readonly points: readonly Point[] }[];
    xLabel: string;
    yLabel: string;
    /** The plot's accessible name: what it shows and each series' latest value. */
    label: string;
    /** Start the y axis at zero. */
    zero?: boolean;
    height?: number;
    digits?: number;
    unit?: string;
    /** The tooltip heading for an x. */
    xText?: (x: number) => string;
  }

  let { series, xLabel, yLabel, label, zero = false, height = 280, digits = 4, unit = '', xText = (x) => `${xLabel} ${x}` }: Props = $props();

  const MARKERS = ['square', 'circle', 'triangle', 'diamond'] as const;
  const DASHES = ['', '6 3', '2 3', '8 2 2 2', '1 4'];
  const [L, R, T, B] = [58, 14, 12, 40];

  let boxWidth = $state(0);
  let tipWidth = $state(0);
  /** 560 is the fallback before layout, as in Chart. */
  const W = $derived(boxWidth > 64 ? boxWidth : 560);

  /** Round axis bounds and ticks covering `lo`..`hi`. */
  function nice(lo: number, hi: number, n: number) {
    if (lo === hi) [lo, hi] = [lo - 1, hi + 1];
    const raw = (hi - lo) / n;
    const magnitude = 10 ** Math.floor(Math.log10(raw));
    const step = [1, 2, 2.5, 5, 10].map((m) => m * magnitude).find((s) => s >= raw * 0.999) as number;
    lo = Math.floor(lo / step + 1e-9) * step;
    hi = Math.ceil(hi / step - 1e-9) * step;
    const ticks: number[] = [];
    for (let v = lo; v <= hi + step / 2; v += step) ticks.push(+v.toFixed(10));
    return { lo, hi, ticks };
  }

  const lines = $derived(
    series.map((each, index) => {
      const runs: [number, number][][] = [[]];
      for (const [x, y] of each.points) y === null ? runs.push([]) : runs[runs.length - 1].push([x, y]);
      const recorded = runs.flat();
      return {
        label: each.label,
        stroke: SERIES_COLORS[index % SERIES_COLORS.length],
        kind: MARKERS[index % MARKERS.length],
        dash: DASHES[index % DASHES.length],
        recorded,
        runs: runs.filter((run) => run.length > 1),
        at: new Map(recorded)
      };
    })
  );
  const all = $derived(lines.flatMap((line) => line.recorded));
  /** Every x that holds at least one recorded sample, ascending. */
  const xs = $derived([...new Set(all.map(([x]) => x))].sort((a, b) => a - b));
  const X = $derived(nice(xs[0], xs[xs.length - 1], Math.max(2, Math.min(8, Math.floor((W - L - R) / 56)))));
  const Y = $derived(nice(zero ? 0 : Math.min(...all.map(([, y]) => y)), Math.max(...all.map(([, y]) => y)), 5));
  const sx = (v: number) => L + ((v - X.lo) / (X.hi - X.lo)) * (W - L - R);
  const sy = (v: number) => height - B - ((v - Y.lo) / (Y.hi - Y.lo)) * (height - T - B);
  const tick = (v: number) => String(+v.toFixed(6));
  const value = (y: number) => `${y.toFixed(digits)}${unit ? ` ${unit}` : ''}`;

  /** Cursor position as an index into `xs`. */
  let focused = $state<number>();
  const at = $derived(focused === undefined ? undefined : xs[Math.min(focused, xs.length - 1)]);

  function nearest(event: PointerEvent) {
    const box = (event.currentTarget as SVGElement).getBoundingClientRect();
    const x = box.width > 0 ? ((event.clientX - box.left) / box.width) * W : 0;
    let best = 0;
    xs.forEach((v, index) => {
      if (Math.abs(sx(v) - x) < Math.abs(sx(xs[best]) - x)) best = index;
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
  function marker(kind: (typeof MARKERS)[number], x: number, y: number) {
    if (kind === 'square') return `M${x - 3},${y - 3}h6v6h-6z`;
    if (kind === 'circle') return `M${x - 3},${y}a3,3 0 1,0 6,0a3,3 0 1,0 -6,0`;
    if (kind === 'triangle') return `M${x},${y - 4}l4,7h-8z`;
    return `M${x},${y - 4}l4,4l-4,4l-4,-4z`;
  }
  /** Beside the cursor, flipped to its left when the right side has no room, and never outside the plot box. */
  const tipLeft = $derived.by(() => {
    if (at === undefined) return 0;
    const x = sx(at);
    return Math.max(0, x + 8 + tipWidth <= W ? x + 8 : Math.min(x - 8 - tipWidth, W - tipWidth));
  });
</script>

{#if !all.length}
  <p class="none" role="status">No points recorded yet.</p>
{:else}
  <div class="box" style:height="{height}px" bind:clientWidth={boxWidth}>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
    <svg
      class="chart"
      viewBox="0 0 {W} {height}"
      role="application"
      aria-roledescription="chart"
      tabindex="0"
      aria-label={label}
      data-testid="chart-plot"
      data-hover-x={at}
      onfocus={() => (focused ??= xs.length - 1)}
      onblur={() => (focused = undefined)}
      {onkeydown}
      onpointermove={(event) => (focused = nearest(event))}
      onpointerleave={() => (focused = undefined)}
    >
      {#each Y.ticks as t (t)}
        <line class="grid" x1={L} x2={W - R} y1={sy(t)} y2={sy(t)} />
        <text x={L - 8} y={sy(t) + 4} text-anchor="end">{tick(t)}</text>
      {/each}
      {#each X.ticks as t (t)}
        <line class="axis" x1={sx(t)} x2={sx(t)} y1={height - B} y2={height - B + 5} />
        <text x={sx(t)} y={height - B + 18} text-anchor="middle">{tick(t)}</text>
      {/each}
      <line class="axis" x1={L} x2={W - R} y1={height - B} y2={height - B} />
      <line class="axis" x1={L} x2={L} y1={T} y2={height - B} />
      <text x={(L + W - R) / 2} y={height - 6} text-anchor="middle">{xLabel}</text>
      <text transform="translate(13 {(T + height - B) / 2}) rotate(-90)" text-anchor="middle">{yLabel}</text>
      {#each lines as line, index (index)}
        {#each line.runs as run, part (part)}
          <polyline points={run.map(([x, y]) => `${sx(x)},${sy(y)}`).join(' ')} stroke={line.stroke} stroke-dasharray={line.dash} />
        {/each}
        {#each line.recorded.length <= 60 ? line.recorded : [] as [x, y], point (point)}
          <path d={marker(line.kind, sx(x), sy(y))} fill={line.stroke} />
        {/each}
      {/each}
      {#if at !== undefined}
        <line class="cursor" x1={sx(at)} x2={sx(at)} y1={T} y2={height - B} />
        {#each lines as line, index (index)}
          {@const y = line.at.get(at)}
          {#if y !== undefined}<path class="hit" d={marker(line.kind, sx(at), sy(y))} fill={line.stroke} />{/if}
        {/each}
      {/if}
    </svg>
    {#if at !== undefined}
      <p class="tooltip" role="status" data-testid="chart-tooltip" data-x={at} bind:offsetWidth={tipWidth} style:left="{tipLeft}px">
        <b>{xText(at)}</b>
        {#each lines as line, index (index)}
          {@const y = line.at.get(at)}
          <span data-series={line.label} data-value={y}>{line.label}: {y === undefined ? '—' : value(y)}</span>
        {/each}
      </p>
    {/if}
  </div>
  <ul class="legend">
    {#each lines as line, index (index)}
      {@const latest = line.recorded[line.recorded.length - 1]}
      <li>
        <svg width="34" height="12" aria-hidden="true"
          ><line x1="0" x2="34" y1="6" y2="6" stroke={line.stroke} stroke-width="1.6" stroke-dasharray={line.dash} /><path d={marker(line.kind, 17, 6)} fill={line.stroke} /></svg
        >
        <span>{line.label}</span>
        <span class="latest">latest {latest ? value(latest[1]) : 'none'}</span>
      </li>
    {/each}
  </ul>
{/if}

<style>
  .box {
    position: relative;
  }
  .chart {
    position: absolute;
    inset: 0;
    display: block;
    width: 100%;
    height: 100%;
    touch-action: none;
    user-select: none;
  }
  .chart:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: 2px;
  }
  .chart text {
    fill: var(--muted);
    font: 10px var(--font-mono);
  }
  polyline {
    fill: none;
    stroke-width: 1.6;
  }
  .grid {
    stroke: var(--border);
    stroke-dasharray: 3 3;
  }
  .axis {
    stroke: var(--border);
  }
  .cursor {
    stroke: var(--muted);
  }
  .hit {
    stroke: var(--text);
  }
  .tooltip {
    position: absolute;
    top: 0;
    z-index: 1;
    display: flex;
    flex-direction: column;
    gap: 2px;
    box-sizing: border-box;
    max-width: 100%;
    margin: 0;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 6px 8px;
    background: var(--surface);
    font: 11px var(--font-mono);
    white-space: nowrap;
    pointer-events: none;
  }
  .tooltip span {
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .legend {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 16px;
    margin: 8px 0 0;
    padding: 0;
    list-style: none;
    font: 12px var(--font-sans);
  }
  .legend li {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .latest {
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  .none {
    margin: 0;
    color: var(--muted);
    font: 13px var(--font-sans);
  }
</style>
