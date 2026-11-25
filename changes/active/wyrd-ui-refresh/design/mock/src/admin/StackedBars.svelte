<!--
  Daily stacked bars for Usage. Each source has a colour and a fill pattern (solid, hatched, dotted, ruled),
  repeated in its legend button; pressing a legend button hides or shows that source. A day without a count yet
  (later in the period) draws no bar, not a zero-height bar; a partial day carries a dashed outline and its label.
-->
<script module>
  let instances = 0;
  export const FILLS = [
    { color: '--declare', pattern: 'solid' },
    { color: '--observe', pattern: 'hatch' },
    { color: '--series-3', pattern: 'dots' },
    { color: '--series-5', pattern: 'rule' },
  ];
</script>

<script>
  import { niceTop } from './LineChart.svelte';
  let { label, days, series, shown, ontoggle, xFormat, yFormat, unit, partial = -1, height = 200 } = $props();
  const id = `sb${++instances}`;
  let width = $state(0);
  const W = $derived(width > 120 ? width : 560);
  const P = { l: 64, r: 8, t: 18, b: 24 };
  const visible = $derived(series.map((s, i) => ({ ...s, ...FILLS[i % FILLS.length], i })).filter((s) => shown.has(s.key)));
  const totals = $derived(days.map((_, d) => visible.reduce((sum, s) => (s.values[d] === null ? sum : sum + s.values[d]), 0)));
  const counted = (d) => series.some((s) => s.values[d] !== null);
  const top = $derived(niceTop(Math.max(...totals, 0)));
  const slot = $derived((W - P.l - P.r) / days.length);
  const bw = $derived(Math.max(2, slot * 0.72));
  const sy = (v) => P.t + (1 - v / top) * (height - P.t - P.b);
  const xTicks = $derived(days.map((_, i) => i).filter((i) => i === 0 || i === days.length - 1 || (i + 1) % (W < 520 ? 10 : 5) === 0));
</script>

{#snippet defs()}
  <defs>
    {#each FILLS as f, i (i)}
      <pattern id="{id}-{i}" width="6" height="6" patternUnits="userSpaceOnUse">
        <rect width="6" height="6" style:fill="var({f.color})" />
        {#if f.pattern === 'hatch'}<path d="M-1,1 l2,-2 M0,6 l6,-6 M5,7 l2,-2" class="ink" />
        {:else if f.pattern === 'dots'}<circle cx="3" cy="3" r="1.1" class="dot" />
        {:else if f.pattern === 'rule'}<path d="M0,3 h6" class="ink" />{/if}
      </pattern>
    {/each}
  </defs>
{/snippet}

<figure class="sb" bind:clientWidth={width}>
  <svg width={W} {height} role="img" aria-label="{label}, {unit} per day. Exact values are in the table view.">
    {@render defs()}
    <text class="tick" x={P.l - 8} y="10" text-anchor="end">{unit}</text>
    {#each [0, 1, 2, 3, 4] as k (k)}
      <line class="grid" x1={P.l} x2={W - P.r} y1={sy((top * k) / 4)} y2={sy((top * k) / 4)} />
      <text class="tick" x={P.l - 8} y={sy((top * k) / 4) + 3.5} text-anchor="end">{yFormat((top * k) / 4)}</text>
    {/each}
    {#each days as day, d (day)}
      {@const x0 = P.l + d * slot + (slot - bw) / 2}
      {#if counted(d)}
        <g>
          <title>{xFormat(day)}{d === partial ? ' (so far)' : ''}: {visible.map((s) => `${s.label} ${yFormat(s.values[d] ?? 0)}`).join(', ')}</title>
          {#each visible as s, k (s.key)}
            {@const below = visible.slice(0, k).reduce((sum, o) => sum + (o.values[d] ?? 0), 0)}
            {#if s.values[d]}
              <rect x={x0} width={bw} y={sy(below + s.values[d])} height={Math.max(0, sy(below) - sy(below + s.values[d]))} fill="url(#{id}-{s.i})" class="seg" />
            {/if}
          {/each}
          {#if d === partial}<rect class="partial" x={x0 - 1.5} width={bw + 3} y={sy(totals[d]) - 1.5} height={sy(0) - sy(totals[d]) + 1.5} />{/if}
        </g>
      {/if}
    {/each}
    {#each xTicks as i (i)}
      <text class="tick" x={P.l + i * slot + slot / 2} y={height - 6} text-anchor="middle">{xFormat(days[i])}</text>
    {/each}
  </svg>
  <figcaption class="legend">
    {#each series as s, i (s.key)}
      <button type="button" class="legendbtn" aria-pressed={shown.has(s.key)} onclick={() => ontoggle(s.key)}>
        <svg width="14" height="14" aria-hidden="true"><rect x=".5" y=".5" width="13" height="13" fill="url(#{id}-{i})" class="seg" /></svg>
        {s.label}
      </button>
    {/each}
    {#if partial >= 0}<span class="partialkey"><svg width="14" height="14" aria-hidden="true"><rect class="partial" x="1" y="1" width="12" height="12" /></svg>Today so far</span>{/if}
  </figcaption>
</figure>

<style>
  .sb { margin: 0; min-width: 0; }
  svg { display: block; overflow: visible; }
  .grid { stroke: var(--border-soft); }
  .tick { fill: var(--muted); font: 10px var(--font-mono); }
  .seg { stroke: var(--surface); stroke-width: 1; }
  .ink { stroke: var(--surface); stroke-width: 1.4; }
  .dot { fill: var(--surface); }
  .partial { fill: none; stroke: var(--text); stroke-width: 1; stroke-dasharray: 3 2; }
  .legend { display: flex; flex-wrap: wrap; gap: 6px; margin-top: 8px; align-items: center; }
  .partialkey { display: inline-flex; align-items: center; gap: 6px; font: 12px var(--font-sans); color: var(--muted); }
</style>
