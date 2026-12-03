<!--
  Stacked bars per period slot. Each series has a colour and a fill pattern (solid, hatched, dotted, ruled),
  repeated in its legend button; pressing a legend button hides or shows that series, and the last shown series
  stays. A slot whose values are all `null` (not counted yet) draws no bar, never a zero-height bar; the `partial`
  slot carries a dashed outline and its label. Bind `hidden` to keep the selection across the chart's unmount.
-->
<script module lang="ts">
  let instances = 0;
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
</script>

<script lang="ts">
  let {
    label,
    slots,
    series,
    xFormat,
    yFormat,
    unit,
    partial = -1,
    height = 200,
    hidden = $bindable(new Set())
  }: {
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
  } = $props();
  const id = `sb${++instances}`;
  let width = $state(0);
  const toggle = (key: string) => {
    const next = new Set(hidden);
    if (next.has(key)) next.delete(key);
    else if (series.length - next.size > 1) next.add(key);
    hidden = next;
  };
  const W = $derived(width > 120 ? width : 560);
  const P = { l: 64, r: 8, t: 18, b: 24 };
  const visible = $derived(series.map((s, i) => ({ ...s, ...FILLS[i % FILLS.length], i })).filter((s) => !hidden.has(s.key)));
  const totals = $derived(slots.map((_, d) => visible.reduce((sum, s) => sum + (s.values[d] ?? 0), 0)));
  const counted = (d: number) => series.some((s) => s.values[d] !== null && s.values[d] !== undefined);
  const top = $derived(niceTop(Math.max(...totals, 0)));
  const slot = $derived((W - P.l - P.r) / Math.max(1, slots.length));
  const bw = $derived(Math.max(2, slot * 0.72));
  const sy = (v: number) => P.t + (1 - v / top) * (height - P.t - P.b);
  const xTicks = $derived.by(() => {
    const step = W < 520 ? 10 : 5;
    const last = slots.length - 1;
    return slots
      .map((_, i) => i)
      .filter((i) => i === 0 || i === last || ((i + 1) % step === 0 && last - i >= Math.ceil(step / 2)));
  });
</script>

<figure class="sb" bind:clientWidth={width}>
  <svg width={W} {height} role="img" aria-label="{label}, {unit} per day. Exact values are in the table view.">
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
    <text class="tick" x={P.l - 8} y="10" text-anchor="end">{unit}</text>
    {#each [0, 1, 2, 3, 4] as k (k)}
      <line class="grid" x1={P.l} x2={W - P.r} y1={sy((top * k) / 4)} y2={sy((top * k) / 4)} />
      <text class="tick" x={P.l - 8} y={sy((top * k) / 4) + 3.5} text-anchor="end">{yFormat((top * k) / 4)}</text>
    {/each}
    {#each slots as start, d (start)}
      {@const x0 = P.l + d * slot + (slot - bw) / 2}
      {#if counted(d)}
        <g>
          <title>{xFormat(start)}{d === partial ? ' (so far)' : ''}: {visible.map((s) => `${s.label} ${yFormat(s.values[d] ?? 0)}`).join(', ')}</title>
          {#each visible as s, k (s.key)}
            {@const below = visible.slice(0, k).reduce((sum, o) => sum + (o.values[d] ?? 0), 0)}
            {@const value = s.values[d] ?? 0}
            {#if value}
              <rect x={x0} width={bw} y={sy(below + value)} height={Math.max(0, sy(below) - sy(below + value))} fill="url(#{id}-{s.i})" class="seg" />
            {/if}
          {/each}
          {#if d === partial}<rect class="partial" x={x0 - 1.5} width={bw + 3} y={sy(totals[d]) - 1.5} height={sy(0) - sy(totals[d]) + 1.5} />{/if}
        </g>
      {/if}
    {/each}
    {#each xTicks as i (i)}
      <text class="tick" x={P.l + i * slot + slot / 2} y={height - 6} text-anchor="middle">{xFormat(slots[i])}</text>
    {/each}
  </svg>
  <figcaption class="legend">
    {#each series as s, i (s.key)}
      <button type="button" class="legendbtn" aria-pressed={!hidden.has(s.key)} onclick={() => toggle(s.key)}>
        <svg width="14" height="14" aria-hidden="true"><rect x=".5" y=".5" width="13" height="13" fill="url(#{id}-{i % FILLS.length})" class="seg" /></svg>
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
  .legendbtn { display: inline-flex; align-items: center; gap: 6px; min-height: 28px; padding: 2px 8px; border: 1px solid var(--border); border-radius: var(--r); background: var(--surface); color: var(--text); font: 12px var(--font-sans); cursor: pointer; }
  .legendbtn[aria-pressed='false'] { color: var(--muted); background: var(--surface-2); text-decoration: line-through; }
  .partialkey { display: inline-flex; align-items: center; gap: 6px; font: 12px var(--font-sans); color: var(--muted); }
</style>
