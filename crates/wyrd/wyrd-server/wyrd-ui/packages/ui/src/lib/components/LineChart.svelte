<!--
  A small timeseries over shared sample times. Each series keeps the brand order of colour, dash and marker,
  mirrored in the legend with its latest value, so no series is told apart by colour alone. A `null` value is a
  gap (no sample), never a zero. An optional `threshold` is an existing configured value drawn as a labelled
  dashed rule.
-->
<script module lang="ts">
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
</script>

<script lang="ts">
  let {
    label,
    x,
    series,
    xFormat,
    yFormat,
    unit,
    height = 168,
    threshold = null
  }: {
    label: string;
    x: readonly number[];
    series: readonly LineSeries[];
    xFormat: (ms: number) => string;
    yFormat: (value: number) => string;
    unit: string;
    height?: number;
    threshold?: { readonly value: number; readonly label: string } | null;
  } = $props();
  let width = $state(0);
  const W = $derived(width > 120 ? width : 560);
  const P = { l: 56, r: 14, t: 18, b: 24 };
  const styled = $derived(series.map((s, i) => ({ ...STYLES[i % STYLES.length], ...s })));
  const values = $derived(styled.flatMap((s) => s.values).filter((v): v is number => v !== null && v !== undefined));
  const top = $derived(niceTop(Math.max(threshold?.value ?? 0, ...values, 0)));
  const sx = (i: number) => P.l + (x.length < 2 ? 0 : (i * (W - P.l - P.r)) / (x.length - 1));
  const sy = (v: number) => P.t + (1 - v / top) * (height - P.t - P.b);
  const yTicks = $derived([0, 1, 2, 3, 4].map((k) => (top * k) / 4));
  const xTicks = $derived.by(() => {
    if (x.length === 0) return [];
    const n = Math.max(2, Math.min(6, Math.floor(W / 110)));
    return [...new Set(Array.from({ length: n }, (_, k) => Math.round((k * (x.length - 1)) / (n - 1))))];
  });
  const every = $derived(Math.max(1, Math.ceil(x.length / 14)));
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
  const latest = (vs: readonly (number | null)[]) => [...vs].reverse().find((v): v is number => v !== null && v !== undefined);
</script>

{#snippet mark(shape: string, cx: number, cy: number, color: string)}
  {#if shape === 'circle'}<circle {cx} {cy} r="2.6" style:fill="var({color})" />
  {:else if shape === 'square'}<rect x={cx - 2.4} y={cy - 2.4} width="4.8" height="4.8" style:fill="var({color})" />
  {:else if shape === 'triangle'}<path d="M{cx},{cy - 3.2}L{cx + 3},{cy + 2.4}L{cx - 3},{cy + 2.4}Z" style:fill="var({color})" />
  {:else if shape === 'diamond'}<path d="M{cx},{cy - 3.2}L{cx + 3.2},{cy}L{cx},{cy + 3.2}L{cx - 3.2},{cy}Z" style:fill="var({color})" />
  {:else}<path d="M{cx - 2.6},{cy - 2.6}L{cx + 2.6},{cy + 2.6}M{cx + 2.6},{cy - 2.6}L{cx - 2.6},{cy + 2.6}" style:stroke="var({color})" stroke-width="1.6" />{/if}
{/snippet}

<figure class="lc" bind:clientWidth={width}>
  <svg
    width={W}
    {height}
    role="img"
    aria-label="{label}, {unit}. {styled
      .map((s) => {
        const last = latest(s.values);
        return `${s.label}: latest ${last === undefined ? 'no sample' : yFormat(last)}`;
      })
      .join('; ')}"
  >
    <text class="unit" x={P.l - 8} y="10" text-anchor="end">{unit}</text>
    {#each yTicks as t (t)}
      <line class="grid" x1={P.l} x2={W - P.r} y1={sy(t)} y2={sy(t)} />
      <text class="tick" x={P.l - 8} y={sy(t) + 3.5} text-anchor="end">{yFormat(t)}</text>
    {/each}
    {#each xTicks as i (i)}
      <text class="tick" x={sx(i)} y={height - 6} text-anchor={i === 0 ? 'start' : i === x.length - 1 ? 'end' : 'middle'}>{xFormat(x[i])}</text>
    {/each}
    {#if threshold}
      <line class="threshold" x1={P.l} x2={W - P.r} y1={sy(threshold.value)} y2={sy(threshold.value)} />
      <line class="thresholdtick" x1={W - P.r} x2={W - P.r} y1={sy(threshold.value) - 4} y2={sy(threshold.value) + 4} />
      <text class="tick" x={W - P.r - 4} y={sy(threshold.value) - 5} text-anchor="end">{threshold.label}</text>
    {/if}
    {#each styled as s (s.label)}
      <path d={path(s.values)} fill="none" style:stroke="var({s.color})" stroke-width="1.6" stroke-dasharray={s.dash || undefined} />
      {#each s.values as v, i (i)}
        {#if v !== null && v !== undefined && (i % every === 0 || i === x.length - 1)}
          <g><title>{s.label} · {xFormat(x[i])} · {yFormat(v)}</title>{@render mark(s.marker, sx(i), sy(v), s.color)}</g>
        {/if}
      {/each}
    {/each}
  </svg>
  <figcaption>
    <ul class="legend">
      {#each styled as s (s.label)}
        {@const last = latest(s.values)}
        <li data-series={s.label} data-latest={last ?? ''}>
          <svg width="26" height="10" aria-hidden="true"
            ><line x1="1" x2="25" y1="5" y2="5" style:stroke="var({s.color})" stroke-width="1.6" stroke-dasharray={s.dash || undefined} />{@render mark(
              s.marker,
              13,
              5,
              s.color
            )}</svg
          >
          <span>{s.label}</span><span class="v">{last === undefined ? 'no sample' : yFormat(last)}</span>
        </li>
      {/each}
      {#if threshold}<li><svg width="26" height="10" aria-hidden="true"><line class="threshold" x1="1" x2="25" y1="5" y2="5" /></svg><span>{threshold.label}</span></li>{/if}
    </ul>
  </figcaption>
</figure>

<style>
  .lc {
    margin: 0;
    min-width: 0;
  }
  svg {
    display: block;
    overflow: visible;
  }
  .grid {
    stroke: var(--border-soft);
    stroke-width: 1;
  }
  .tick,
  .unit {
    fill: var(--muted);
    font: 10px var(--font-mono);
  }
  .threshold {
    stroke: var(--muted);
    stroke-width: 1;
    stroke-dasharray: 4 3;
  }
  .thresholdtick {
    stroke: var(--muted);
    stroke-width: 1;
  }
  .legend {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 16px;
    margin: 6px 0 0;
    padding: 0;
    list-style: none;
    font: 12px var(--font-sans);
    color: var(--text);
  }
  .legend li {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .legend .v {
    font: 11px var(--font-mono);
    color: var(--muted);
  }
</style>
