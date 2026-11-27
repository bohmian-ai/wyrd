<!--
  The producer's recorded hardware samples for the selected Run: one chart per
  measurement and unit, one series per producer, scope and resource, drawn from
  one bounded page of samples read once for every chart. A missing value is a
  gap, never a zero, and the page says when later samples exist, so a loaded
  page is never shown as the Run's whole lifetime. Whether recording was on,
  and which measurements were unavailable, come from the Run record.
-->
<script lang="ts">
  import { EmptyState, LineChart } from 'wyrd-ai-ui';
  import { HARDWARE_PAGE, hardwareAfter, type ExperimentRead, type QueryResult } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { holdReads, runLabel, span, utc, type Workspace } from './workspace.svelte';

  let { ws, run }: { ws: Workspace; run: CardTypes.RunSummary } = $props();

  const ui = $derived(ws.state);
  const recordRead = $derived<ExperimentRead>({ read: 'run', run_id: run.run_id });
  const held = $derived(ws.data.get<CardTypes.RunRecord>(recordRead));
  const hardware = $derived(held.state === 'populated' ? held.data.hardware : undefined);
  const samplesRead = $derived<ExperimentRead | undefined>(
    hardware?.enabled ? { read: 'hardware', experiment_uid: ws.experiment.uid, run_id: run.run_id, ...(ui.ha ? { after: [...ui.ha] as [string, string, string] } : {}) } : undefined
  );
  holdReads(() => ws.data, () => [recordRead, samplesRead]);
  const samples = $derived(samplesRead ? ws.data.get<QueryResult>(samplesRead) : undefined);
  const page = $derived(samples?.state === 'populated' ? samples.data : undefined);
  const next = $derived(page ? hardwareAfter(page) : undefined);

  /** Columns of the hardware read, in its projected order. */
  const [PRODUCER, NAME, SCOPE, RESOURCE, UNIT, OBSERVED, VALUE] = [0, 1, 2, 3, 4, 5, 6];
  const start = $derived(Date.parse(run.started_at));
  const charts = $derived.by(() => {
    const byChart = new Map<string, { name: string; unit: string; series: Map<string, { label: string; points: [number, number | null][] }> }>();
    for (const row of page?.rows ?? []) {
      const [name, unit] = [String(row[NAME]), String(row[UNIT] ?? '')];
      const key = JSON.stringify([name, unit]);
      const chart = byChart.get(key) ?? { name, unit, series: new Map() };
      byChart.set(key, chart);
      const label = [row[PRODUCER], row[SCOPE], row[RESOURCE]].filter((part) => part !== null && part !== '').join(' · ');
      const series = chart.series.get(label) ?? { label, points: [] };
      chart.series.set(label, series);
      const value = row[VALUE] === null ? null : Number(row[VALUE]);
      series.points.push([+((Date.parse(String(row[OBSERVED])) - start) / 60_000).toFixed(4), value]);
    }
    return [...byChart.values()].map((chart) => ({ ...chart, series: [...chart.series.values()] }));
  });
  const first = $derived(page?.rows[0]?.[OBSERVED]);
  const last = $derived(page?.rows.at(-1)?.[OBSERVED]);
</script>

<section class="panel" aria-labelledby="hw-h">
  <header class="panel-bar">
    <h2 id="hw-h" class="ph">Producer hardware</h2>
    <span class="muted small">measures the machine and process that ran the experiment, never the Wyrd server</span>
  </header>
  {#if held.state !== 'populated'}
    <EmptyState state={held.state === 'empty' ? 'empty' : held.state} title={held.state === 'loading' ? 'Loading the Run record' : undefined} problem={'problem' in held ? held.problem : undefined} />
  {:else if !hardware?.enabled}
    <p class="note box pad-m" role="status" data-testid="hw-empty">
      Hardware recording was not enabled for {runLabel(run)}, so no samples exist. This is absence, not zero usage.
    </p>
  {:else}
    {#if hardware.limitations?.length}
      <ul class="foot limits" data-testid="hw-limitations">
        {#each hardware.limitations as limitation, index (index)}
          <li class="bound"><span class="mono small">{limitation.measurement}</span> unavailable{limitation.producer_id ? ` on ${limitation.producer_id}` : ''}: {limitation.reason}</li>
        {/each}
      </ul>
    {/if}
    {#if !samples || samples.state !== 'populated'}
      <EmptyState
        state={!samples || samples.state === 'loading' ? 'loading' : samples.state === 'empty' ? 'empty' : samples.state}
        title={!samples || samples.state === 'loading' ? 'Loading hardware samples' : undefined}
        problem={samples && 'problem' in samples ? samples.problem : undefined}
      />
    {:else if !charts.length}
      <p class="note box pad-m" role="status" data-testid="hw-none">
        {runLabel(run)} has recorded no hardware sample{ui.ha ? ' past this page' : run.recording === 'pending' ? ' yet' : ''}.
      </p>
    {:else}
      <dl class="facts flat">
        <div><dt>Samples</dt><dd class="mono small" data-testid="hw-samples">{page?.rows.length}</dd></div>
        <div><dt>Observed (UTC)</dt><dd class="mono small" data-testid="hw-range">{utc(String(first))} – {utc(String(last))}</dd></div>
        <div><dt>Measurements</dt><dd class="mono small">{charts.length}</dd></div>
      </dl>
      <div class="hw-grid" data-testid="hw-charts">
        {#each charts as chart (`${chart.name}|${chart.unit}`)}
          <figure class="fig" data-measurement={chart.name}>
            <div class="fig-h"><h3 class="mono">{chart.name}</h3>{#if chart.unit}<span class="tag">unit <b>{chart.unit}</b></span>{/if}</div>
            <LineChart
              series={chart.series}
              xLabel="Minutes since run start"
              yLabel={chart.unit || chart.name}
              label="{chart.name}{chart.unit ? ` in ${chart.unit}` : ''} for {chart.series.map((each) => each.label).join(', ')}"
              unit={chart.unit}
              height={230}
              xText={(x) => `Sample at ${span(new Date(0).toISOString(), Math.round(x * 60_000))}`}
            />
          </figure>
        {/each}
      </div>
    {/if}
    {#if ui.ha || next}
      <nav class="foot pager" aria-label="Hardware sample pages">
        <span class="muted small">At most {HARDWARE_PAGE} samples are read at once{next ? '; later samples are recorded' : ''}.</span>
        <span class="grow"></span>
        {#if ui.ha}<a class="btn btn-sm" href={ws.href({ ha: undefined })}>First samples</a>{/if}
        {#if next}<a class="btn btn-sm" href={ws.href({ ha: [String(next[0]), String(next[1]), String(next[2])] })} data-testid="hw-next">Later samples</a>{/if}
      </nav>
    {/if}
  {/if}
</section>
