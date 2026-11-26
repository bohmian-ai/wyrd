<!--
  The Chart view: the package Chart over the rows a run returned, beside a
  builder that edits only chart-definition fields. Nothing is re-queried or
  re-aggregated: the chart plots the rows as returned.
-->
<script lang="ts" module>
  import type { ExampleChart } from '$lib/query-host';

  /** What the builder edits: the chart's type, axes, unit and title. */
  export type ChartSettings = { type: ExampleChart['type']; x?: string; y: string[]; series?: string; unit: string; title: string };
</script>

<script lang="ts">
  import { Chart, type QueryParam, type QueryResult } from 'wyrd-ai-ui';

  /** `chart` is bindable so the host keeps the settings while this view is closed; unset, they start from `start`. */
  let {
    sql,
    params,
    result,
    start,
    title,
    chart = $bindable()
  }: { sql: string; params: readonly QueryParam[]; result: QueryResult; start?: ExampleChart; title?: string; chart?: ChartSettings } = $props();

  const TYPES = [
    ['timeseries', 'Time series'],
    ['bar', 'Bar'],
    ['stat', 'Stat'],
    ['table', 'Table']
  ] as const;
  const NUMERIC = /^(U?Int|Float|Decimal)/;
  const TIME = /^(Timestamp|Date)/;
  const numericCols = $derived(result.columns.filter((c) => NUMERIC.test(c.data_type)).map((c) => c.name));
  const timeCols = $derived(result.columns.filter((c) => TIME.test(c.data_type)).map((c) => c.name));
  const textCols = $derived(result.columns.filter((c) => !NUMERIC.test(c.data_type) && !TIME.test(c.data_type)).map((c) => c.name));

  /** The example's chart when its columns came back, else a bar of the first text and number columns. */
  function initial(): ChartSettings {
    const names = result.columns.map((c) => c.name);
    if (start && (!start.x || names.includes(start.x)) && (start.y ?? []).every((y) => names.includes(y)))
      return { type: start.type, x: start.x, y: [...(start.y ?? [])], series: start.series, unit: start.unit ?? '', title: title ?? '' };
    if (!numericCols.length) return { type: 'table', y: [], unit: '', title: title ?? '' };
    return { type: 'bar', x: textCols[0] ?? names[0], y: numericCols.slice(0, 1), unit: '', title: title ?? '' };
  }
  // svelte-ignore state_referenced_locally: the settings start once, from the result first shown
  if (!chart) chart = initial();
  const settings = $derived(chart ?? initial());

  function setType(type: ExampleChart['type']) {
    const x = type === 'timeseries' ? timeCols[0] : (textCols[0] ?? result.columns[0]?.name);
    chart = { ...settings, type, x, y: settings.y.length ? (type === 'stat' ? settings.y.slice(0, 1) : settings.y) : numericCols.slice(0, 1) };
  }
  function toggleY(name: string) {
    const y = settings.y.includes(name) ? settings.y.filter((n) => n !== name) : [...settings.y, name];
    if (y.length) chart = { ...settings, y: settings.type === 'stat' ? [name] : y };
  }
  /** The chart definition: only the fields its type allows. */
  const input = $derived.by(() => {
    const common = { sql, ...(settings.title ? { title: settings.title } : {}), ...(settings.unit ? { unit: settings.unit } : {}) };
    if (settings.type === 'timeseries') return { type: 'timeseries' as const, ...common, x: settings.x ?? '', y: settings.y, ...(settings.series ? { series: settings.series } : {}) };
    if (settings.type === 'bar') return { type: 'bar' as const, ...common, x: settings.x ?? '', y: settings.y };
    if (settings.type === 'stat') return { type: 'stat' as const, ...common, y: settings.y.slice(0, 1) };
    return { type: 'table' as const, ...common };
  });
</script>

<div class="panel chartview">
  <div class="plot">
    <Chart {input} executed={{ sql, params: [...params] }} result={result.rows.length ? { state: 'populated', data: result } : { state: 'empty', data: result, reason: 'The SQL returned no rows.' }} />
  </div>
  <form class="builder" aria-label="Chart settings" onsubmit={(event) => event.preventDefault()}>
    <fieldset>
      <legend class="h">Type</legend>
      <div class="seg">
        {#each TYPES as [type, label] (type)}
          <button
            type="button"
            class:on={settings.type === type}
            aria-pressed={settings.type === type}
            disabled={(type === 'timeseries' && !timeCols.length) || (type !== 'table' && !numericCols.length)}
            title={type === 'timeseries' && !timeCols.length ? 'Needs a Timestamp column' : type !== 'table' && !numericCols.length ? 'Needs a numeric column' : undefined}
            onclick={() => setType(type)}>{label}</button
          >
        {/each}
      </div>
    </fieldset>
    {#if settings.type === 'timeseries' || settings.type === 'bar'}
      <label><span class="h">X axis</span><select bind:value={() => settings.x, (x) => (chart = { ...settings, x })}>{#each settings.type === 'timeseries' ? timeCols : result.columns.map((c) => c.name) as c (c)}<option>{c}</option>{/each}</select></label>
    {/if}
    {#if settings.type !== 'table'}
      <fieldset>
        <legend class="h">{settings.type === 'stat' ? 'Value' : 'Y axis'}</legend>
        {#each numericCols as c (c)}<label class="opt"><input type={settings.type === 'stat' ? 'radio' : 'checkbox'} name="y" checked={settings.y.includes(c)} onchange={() => toggleY(c)} />{c}</label>{/each}
      </fieldset>
    {/if}
    {#if settings.type === 'timeseries'}
      <label><span class="h">Series</span><select bind:value={() => settings.series, (series) => (chart = { ...settings, series })}><option value={undefined}>None</option>{#each textCols as c (c)}<option>{c}</option>{/each}</select></label>
    {/if}
    <label><span class="h">Unit</span><input class="mono" bind:value={() => settings.unit, (unit) => (chart = { ...settings, unit })} placeholder="ms, tokens…" /></label>
    <label><span class="h">Title</span><input bind:value={() => settings.title, (title) => (chart = { ...settings, title })} /></label>
    <p class="vs">Plots the rows above as returned; nothing is re-queried or re-aggregated.</p>
  </form>
</div>

<style>
  .panel {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--r);
  }
  .h {
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--muted);
  }
  .vs {
    margin: 0;
    font: 11px var(--font-mono);
    color: var(--muted);
  }
  .chartview {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 260px;
  }
  .plot {
    min-width: 0;
    padding: 16px;
  }
  .builder {
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding: 14px 16px;
    border-left: 1px solid var(--border);
  }
  .builder fieldset {
    border: 0;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .builder label {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .builder label.opt {
    flex-direction: row;
    align-items: center;
    gap: 8px;
    font: 12px var(--font-mono);
  }
  .builder input[type='checkbox'],
  .builder input[type='radio'] {
    width: auto;
    height: auto;
    margin: 0;
    accent-color: var(--declare);
  }
  .builder input:not([type='checkbox']):not([type='radio']),
  .builder select {
    width: 100%;
    box-sizing: border-box;
    height: 30px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-sans);
  }
  .builder input.mono {
    font-family: var(--font-mono);
  }
  .seg {
    display: grid;
    grid-template-columns: 1fr 1fr;
  }
  .seg button {
    height: 30px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-sans);
    cursor: pointer;
    margin: 0 -1px -1px 0;
  }
  .seg button.on {
    background: var(--declare-soft);
    border-color: var(--selected-border);
    color: var(--declare);
    position: relative;
  }
  .seg button:disabled {
    color: var(--muted);
    cursor: not-allowed;
  }
  @media (max-width: 900px) {
    .chartview {
      grid-template-columns: minmax(0, 1fr);
    }
    .builder {
      border-left: 0;
      border-top: 1px solid var(--border);
    }
  }
</style>
