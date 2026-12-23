<script>
  import LineChart from './LineChart.svelte';
  import Ref from './Ref.svelte';
  import { DATA, METRICS, mval, clock, dur, metricSeries, metricSummary } from './data.js';
  import { ui, selected, compared, href } from './store.svelte.js';

  const PER = 12;
  const run = $derived(selected());
  const set = $derived(compared());
  const live = $derived(set.find((r) => r.status === 'running'));
  const metric = $derived(METRICS[ui.metric]);

  // Table: newest step first, paged. A run that never recorded a step shows an explicit blank, not zero.
  let page = $state(0);
  const maxStep = $derived(Math.max(...set.map((r) => r.steps)));
  const pages = $derived(Math.ceil(maxStep / PER));
  const rows = $derived(Array.from({ length: Math.min(PER, maxStep - page * PER) }, (_, i) => maxStep - page * PER - i));
  $effect(() => { if (page >= pages) page = 0; });
</script>

<div class="cols left">
  <section class="panel" aria-labelledby="ml-h">
    <header class="panel-bar"><h2 id="ml-h" class="ph">Metrics</h2><span class="muted small">latest per name · {run.name}</span></header>
    <table class="outs" data-testid="metric-list">
      <thead><tr><th scope="col">Name</th><th scope="col" class="num">Latest</th><th scope="col" class="num">Step</th></tr></thead>
      <tbody>
        {#each Object.entries(METRICS) as [name, m] (name)}
          <tr aria-selected={name === ui.metric}>
            <td><span class="cellbox"><a href={href({ metric: name })} aria-current={name === ui.metric ? 'true' : undefined}>{name}</a><span class="sub">on {m.data} Data</span></span></td>
            <td class="num">{mval(run, name, run.steps).toFixed(4)}</td>
            <td class="num">{run.steps}</td>
          </tr>
        {/each}
      </tbody>
    </table>
    <p class="foot muted small">Recording <b>{run.recording}</b>. While a run is active its history is incremental: an empty page never means that nothing was logged.</p>
  </section>

  <section class="panel" aria-labelledby="mf-h">
    <header class="panel-bar">
      <h2 id="mf-h" class="ph mono">{ui.metric}</h2>
      <div class="segs" role="group" aria-label="X axis">
        <a class="seg" href={href({ x: 'step' })} aria-current={ui.x === 'step' ? 'page' : undefined}>Step</a>
        <a class="seg" href={href({ x: 'time' })} aria-current={ui.x === 'time' ? 'page' : undefined}>Elapsed time</a>
      </div>
      <div class="segs" role="group" aria-label="View">
        <a class="seg" href={href({ mv: 'chart' })} aria-current={ui.mv === 'chart' ? 'page' : undefined}>Chart</a>
        <a class="seg" href={href({ mv: 'table' })} aria-current={ui.mv === 'table' ? 'page' : undefined}>Table</a>
      </div>
      <span class="grow"></span>
      {#if live}
        <span class="st c-run" data-testid="live-status" role="status"><span class="glyph" aria-hidden="true">{ui.paused ? '❚❚' : '●'}</span><span class="c-text">{ui.paused ? 'Paused' : 'Live'} · step {live.steps} of {live.total}</span></span>
        <button class="btn btn-sm" data-testid="pause" aria-pressed={ui.paused} onclick={() => (ui.paused = !ui.paused)}>{ui.paused ? 'Resume updates' : 'Pause updates'}</button>
      {:else}
        <span class="muted small" data-testid="live-status">No running run in view · history is final</span>
      {/if}
    </header>

    {#if ui.mv === 'chart'}
      <figure class="fig" data-testid="metric-chart">
        <LineChart series={metricSeries(set, ui.metric, ui.x)} xLabel={ui.x === 'time' ? 'Minutes since each run started' : 'Step'} yLabel={ui.metric} label={metricSummary(set, ui.metric, ui.x)} xText={(x) => (ui.x === 'time' ? `Elapsed ${dur(Math.round(x * 60))}` : `Step ${x}`)} />
        <figcaption>{metric.note} Context: <Ref card={DATA[metric.data]} /></figcaption>
      </figure>
    {:else}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="scroll" tabindex="0" role="region" aria-label="{ui.metric} history table">
        <table class="outs" data-testid="metric-table">
          <thead>
            <tr><th scope="col" class="num">Step</th><th scope="col">Observed (UTC) · {run.name}</th>{#each set as r (r.id)}<th scope="col" class="num">{r.name}</th>{/each}</tr>
          </thead>
          <tbody>
            {#each rows as s (s)}
              <tr>
                <td class="num">{s}</td>
                <td>{s <= run.steps ? clock(run, s) : 'not recorded'}</td>
                {#each set as r (r.id)}<td class="num">{s <= r.steps ? mval(r, ui.metric, s).toFixed(4) : 'not recorded'}</td>{/each}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      <nav class="foot pager" aria-label="Metric history pages">
        <button class="btn btn-sm" disabled={page === 0} onclick={() => (page -= 1)}>Newer</button>
        <span class="mono small">steps {rows.at(-1)}–{rows[0]} of {maxStep}</span>
        <button class="btn btn-sm" disabled={page >= pages - 1} onclick={() => (page += 1)}>Older</button>
      </nav>
    {/if}
    {#if live && live.steps >= live.total}<p class="foot muted small">The fixture stream has no further steps. The run stays running until its producer ends it.</p>{/if}
  </section>
</div>
