<script>
  import { nice } from './data.js';
  import { SERIES_COLORS } from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/plot.ts';

  // The one line chart of the mock, following the wyrd-ai-ui Chart pattern: straight segments between recorded
  // points, drawn in CSS pixels at the measured width, with a nearest-sample cursor and tooltip driven by pointer
  // or keyboard. A null y is a gap, never a zero, and the tooltip reads only recorded samples.
  let { series, xLabel, yLabel, label, zero = false, h = 280, dp = 4, unit = '', xText = (x) => `${xLabel} ${x}` } = $props();

  // Chart.svelte's order: colour and dash cycle by five, marker by four.
  const MARKERS = ['square', 'circle', 'triangle', 'diamond'];
  const DASHES = ['', '6 3', '2 3', '8 2 2 2', '1 4'];
  const look = (i) => ({ stroke: SERIES_COLORS[i % SERIES_COLORS.length], kind: MARKERS[i % 4], dash: DASHES[i % 5] });
  const L = 58, R = 14, T = 12, B = 40;

  let boxWidth = $state(0);
  let tipWidth = $state(0);
  /** 560 is the fallback before layout, as in Chart.svelte. */
  const W = $derived(boxWidth > 64 ? boxWidth : 560);

  const lines = $derived(
    series.map((s, i) => {
      const runs = [[]];
      for (const p of s.pts) p[1] == null ? runs.push([]) : runs.at(-1).push(p);
      const real = runs.flat();
      return { label: s.label, ...look(i), real, runs: runs.filter((r) => r.length > 1), at: new Map(real) };
    }),
  );
  const all = $derived(lines.flatMap((l) => l.real));
  /** Every x that holds at least one recorded sample, ascending. */
  const xs = $derived([...new Set(all.map((p) => p[0]))].sort((a, b) => a - b));
  const X = $derived(nice(xs[0], xs.at(-1), Math.max(2, Math.min(8, Math.floor((W - L - R) / 56)))));
  const Y = $derived(nice(zero ? 0 : Math.min(...all.map((p) => p[1])), Math.max(...all.map((p) => p[1])), 5));
  const sx = (v) => L + ((v - X.lo) / (X.hi - X.lo)) * (W - L - R);
  const sy = (v) => h - B - ((v - Y.lo) / (Y.hi - Y.lo)) * (h - T - B);
  const tick = (v) => String(+v.toFixed(6));
  const value = (y) => `${y.toFixed(dp)}${unit ? ` ${unit}` : ''}`;

  /** Cursor position as an index into `xs`. */
  let focused = $state();
  const at = $derived(focused === undefined ? undefined : xs[Math.min(focused, xs.length - 1)]);

  function nearest(event) {
    const box = event.currentTarget.getBoundingClientRect();
    const x = box.width > 0 ? ((event.clientX - box.left) / box.width) * W : 0;
    let best = 0;
    xs.forEach((v, i) => { if (Math.abs(sx(v) - x) < Math.abs(sx(xs[best]) - x)) best = i; });
    return best;
  }
  function onkeydown(event) {
    const last = xs.length - 1;
    const step = { ArrowLeft: (focused ?? last) - 1, ArrowRight: (focused ?? last) + 1, Home: 0, End: last };
    if (!(event.key in step)) return;
    event.preventDefault();
    focused = Math.max(0, Math.min(last, step[event.key]));
  }
  function marker(kind, x, y) {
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
  <p class="note box" role="status">No points recorded yet.</p>
{:else}
  <div class="chart-box" style:height="{h}px" bind:clientWidth={boxWidth}>
    <!-- The plot is keyboard-operable: focus opens the tooltip and arrows walk it. -->
    <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
    <svg
      class="chart"
      viewBox="0 0 {W} {h}"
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
        <line class="axis" x1={sx(t)} x2={sx(t)} y1={h - B} y2={h - B + 5} />
        <text x={sx(t)} y={h - B + 18} text-anchor="middle">{tick(t)}</text>
      {/each}
      <line class="axis" x1={L} x2={W - R} y1={h - B} y2={h - B} />
      <line class="axis" x1={L} x2={L} y1={T} y2={h - B} />
      <text x={(L + W - R) / 2} y={h - 6} text-anchor="middle">{xLabel}</text>
      <text transform="translate(13 {(T + h - B) / 2}) rotate(-90)" text-anchor="middle">{yLabel}</text>
      {#each lines as line (line.label)}
        {#each line.runs as run, i (i)}
          <polyline points={run.map(([x, y]) => `${sx(x)},${sy(y)}`).join(' ')} stroke={line.stroke} stroke-dasharray={line.dash} />
        {/each}
        {#each line.real.length <= 60 ? line.real : [] as [x, y] (x)}
          <path d={marker(line.kind, sx(x), sy(y))} fill={line.stroke} />
        {/each}
      {/each}
      {#if at !== undefined}
        <line class="cursor" x1={sx(at)} x2={sx(at)} y1={T} y2={h - B} />
        {#each lines as line (line.label)}
          {#if line.at.has(at)}<path class="hit" d={marker(line.kind, sx(at), sy(line.at.get(at)))} fill={line.stroke} />{/if}
        {/each}
      {/if}
    </svg>
    {#if at !== undefined}
      <!-- Floats beside the cursor over the plot, so hovering never moves the page. -->
      <p class="tooltip" role="status" data-testid="chart-tooltip" data-x={at} bind:offsetWidth={tipWidth} style:left="{tipLeft}px">
        <b>{xText(at)}</b>
        {#each lines as line (line.label)}
          {@const y = line.at.get(at)}
          <span data-series={line.label} data-value={y}>{line.label}: {y === undefined ? '—' : value(y)}</span>
        {/each}
      </p>
    {/if}
  </div>
  <ul class="chart-legend">
    {#each lines as line (line.label)}
      <li>
        <svg width="34" height="12" aria-hidden="true"><line x1="0" x2="34" y1="6" y2="6" stroke={line.stroke} stroke-width="1.6" stroke-dasharray={line.dash} /><path d={marker(line.kind, 17, 6)} fill={line.stroke} /></svg>
        <span>{line.label}</span>
        <span class="mono muted">latest {line.real.at(-1) ? value(line.real.at(-1)[1]) : 'none'}</span>
      </li>
    {/each}
  </ul>
{/if}

<style>
  .chart-box {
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
</style>
