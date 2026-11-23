<script>
  import LineChart from './LineChart.svelte';
  import { hwSamples, dur } from './data.js';
  import { selected } from './store.svelte.js';

  // Scope and unit are explicit per chart and per series; nothing is a generic "usage" number.
  const CHARTS = [
    { title: 'CPU utilization', scope: 'host', unit: 'percent of all cores', u: '%', dp: 1, series: [['host CPU', 'cpu']] },
    { title: 'Memory', scope: 'host and process', unit: 'GiB', u: 'GiB', dp: 2, series: [['host used (of 64 GiB total)', 'mem'], ['process resident (producer)', 'rss']] },
    { title: 'Network', scope: 'host, all interfaces', unit: 'MiB per 10 s interval', u: 'MiB / 10 s', dp: 2, series: [['host received', 'rx'], ['host sent', 'tx']] },
    { title: 'Disk I/O', scope: 'process', unit: 'MiB per 10 s interval', u: 'MiB / 10 s', dp: 1, series: [['process read', 'dr'], ['process written', 'dw']] },
  ];
  const run = $derived(selected());
  const samples = $derived(run.hw ? hwSamples(run) : []);
  const seriesOf = (chart) => chart.series.map(([label, key]) => ({ label, pts: samples.map((s) => [+s.t.toFixed(3), s[key]]) }));
  const summary = (chart) =>
    `${chart.title}, ${chart.scope} scope, ${chart.unit}. ` +
    chart.series.map(([label, key]) => `${label}: latest ${samples.at(-1)?.[key]?.toFixed(chart.dp) ?? 'none'}`).join('; ');
</script>

<section class="panel" aria-labelledby="hw-h">
  <header class="panel-bar">
    <h2 id="hw-h" class="ph">Producer hardware</h2>
    <span class="muted small">measures the machine and process that ran the experiment, never the Wyrd server</span>
  </header>
  {#if !run.hw}
    <p class="note box pad-m" role="status" data-testid="hw-empty">
      Hardware recording was not enabled for {run.name} (<span class="mono small">record_hardware=False</span>), so no samples exist. This is absence, not zero usage.
    </p>
  {:else}
    <dl class="facts flat">
      <div><dt>Producer</dt><dd class="mono small">trainer-03 · linux x86_64</dd></div>
      <div><dt>Sampling</dt><dd class="mono small">every 10 s</dd></div>
      <div><dt>Samples</dt><dd class="mono small" data-testid="hw-samples">{samples.length}</dd></div>
      <div><dt>Baseline</dt><dd class="small">CPU, network and disk are deltas; the first sample has no baseline and is left as a gap.</dd></div>
    </dl>
    <p class="bound pad-m">Illustrative fixture. Hardware collection is proposed in the public-interface design and is not implemented; the measurement names, sample shape and units here are placeholders for review.</p>
    <div class="hw-grid" data-testid="hw-charts">
      {#each CHARTS as chart (chart.title)}
        <figure class="fig">
          <div class="fig-h"><h3>{chart.title}</h3><span class="tag">scope <b>{chart.scope}</b></span><span class="tag">unit <b>{chart.unit}</b></span></div>
          <LineChart series={seriesOf(chart)} xLabel="Minutes since run start" yLabel={chart.unit} label={summary(chart)} zero h={230} dp={chart.dp} unit={chart.u} xText={(x) => `Sample at ${dur(Math.round(x * 60))}`} />
        </figure>
      {/each}
    </div>
    <ul class="foot muted small limits">
      <li>Network counters cover every host interface, not only this run’s traffic.</li>
      <li>GPU utilization is not collected: no vendor collector is in the proposed scope.</li>
      <li>A run resumed on another host records under a separate producer identity; hosts are never merged into one series.</li>
    </ul>
  {/if}
</section>
