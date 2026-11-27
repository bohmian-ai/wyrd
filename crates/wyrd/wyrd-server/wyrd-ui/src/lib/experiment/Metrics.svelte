<!--
  The selected Run's recorded metrics: the latest point of each name, then one
  name's recorded points by step or by elapsed time, as a chart or a table.
  One window of points is read at a time, in step order, and the page says
  so; Next follows the tracking owner's continuation. A compared Run shows its
  first window under the same name. Chart and table draw the same window, so
  switching between them reads nothing.
-->
<script lang="ts">
  import { EmptyState, LineChart } from 'wyrd-ai-ui';
  import type { CardTypes } from 'wyrd-ai';
  import { METRIC_PAGE, metricRead, type TrackingPage } from '$lib/experiment-host.svelte';
  import { holdReads, latestMetrics, runLabel, span, utc, type Workspace } from './workspace.svelte';

  let { ws, run }: { ws: Workspace; run: CardTypes.RunSummary } = $props();

  const ui = $derived(ws.state);
  const set = $derived([run, ...ws.compared]);
  const latest = $derived(latestMetrics(run));
  const names = $derived([...new Set(set.flatMap((each) => each.metrics.map((point) => point.name)))].sort());
  const metric = $derived(ui.metric && names.includes(ui.metric) ? ui.metric : (names[0] ?? ui.metric));
  const windows = $derived(metric ? set.map((each, index) => metricRead(each.run_id, metric, index === 0 ? ui.mc : undefined)) : []);
  holdReads(() => ws.data, () => windows);

  const held = $derived(windows.map((read) => ws.data.get<TrackingPage<CardTypes.MetricPoint>>(read)));
  const first = $derived(held[0]);
  const page = $derived(first?.state === 'populated' ? first.data : undefined);
  const minutes = (each: CardTypes.RunSummary, point: CardTypes.MetricPoint) => (Date.parse(point.timestamp) - Date.parse(each.started_at)) / 60_000;
  const series = $derived(
    set.map((each, index) => ({
      label: runLabel(each),
      points: (held[index]?.state === 'populated' ? held[index].data.items : []).map((point) => [ui.x === 'time' ? +minutes(each, point).toFixed(4) : point.step, point.value] as const)
    }))
  );
  /** Compared values at each step of the selected window. */
  const byStep = $derived(set.map((_, index) => new Map((held[index]?.state === 'populated' ? held[index].data.items : []).map((point) => [point.step, point.value]))));
  const live = $derived(set.find((each) => each.status === 'running'));
</script>

<div class="cols left">
  <section class="panel" aria-labelledby="ml-h">
    <header class="panel-bar"><h2 id="ml-h" class="ph">Metrics</h2><span class="muted small">latest per name · {runLabel(run)}</span></header>
    {#if names.length}
      <table class="outs" data-testid="metric-list">
        <thead><tr><th scope="col">Name</th><th scope="col" class="num">Latest</th><th scope="col" class="num">Step</th></tr></thead>
        <tbody>
          {#each names as name (name)}
            {@const point = latest.get(name)}
            <tr aria-selected={name === metric} data-metric={name}>
              <td><a href={ws.href({ metric: name })} aria-current={name === metric ? 'true' : undefined}>{name}</a></td>
              <td class="num">{point?.value ?? 'not recorded'}</td>
              <td class="num">{point?.step ?? '—'}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    {:else}
      <p class="note box pad-m" role="status" data-testid="metrics-empty">{runLabel(run)} has recorded no metric{run.recording === 'pending' ? ' yet' : ''}.</p>
    {/if}
    <p class="foot muted small">Recording <b>{run.recording}</b>. While a Run is active its history is incremental: an empty page never means nothing was logged.</p>
  </section>

  <section class="panel" aria-labelledby="mf-h">
    <header class="panel-bar">
      <h2 id="mf-h" class="ph mono">{metric ?? 'No metric'}</h2>
      <div class="segs" role="group" aria-label="X axis">
        <a class="seg" href={ws.href({ x: 'step' })} aria-current={ui.x === 'step' ? 'page' : undefined}>Step</a>
        <a class="seg" href={ws.href({ x: 'time' })} aria-current={ui.x === 'time' ? 'page' : undefined}>Elapsed time</a>
      </div>
      <div class="segs" role="group" aria-label="View">
        <a class="seg" href={ws.href({ mv: 'chart' })} aria-current={ui.mv === 'chart' ? 'page' : undefined}>Chart</a>
        <a class="seg" href={ws.href({ mv: 'table' })} aria-current={ui.mv === 'table' ? 'page' : undefined}>Table</a>
      </div>
      <span class="grow"></span>
      {#if live}
        <span class="small" data-testid="live-status" role="status">{ui.live ? 'Live' : 'Not following'} · {runLabel(live)} is running</span>
        <a class="btn btn-sm" href={ws.href({ live: !ui.live })} data-testid="follow">{ui.live ? 'Pause updates' : 'Follow updates'}</a>
      {:else}
        <span class="muted small" data-testid="live-status">No running Run in view · history is final</span>
      {/if}
    </header>
    {#if !metric}
      <p class="note box pad-m">Nothing to chart.</p>
    {:else if first && first.state !== 'populated'}
      <EmptyState state={first.state === 'empty' ? 'empty' : first.state} title={first.state === 'loading' ? `Loading ${metric}` : undefined} problem={'problem' in first ? first.problem : undefined} />
    {:else if ui.mv === 'chart'}
      <figure class="fig" data-testid="metric-chart">
        <LineChart
          {series}
          xLabel={ui.x === 'time' ? 'Minutes since each Run started' : 'Step'}
          yLabel={metric}
          label="{metric} by {ui.x === 'time' ? 'elapsed time' : 'step'} for {set.map(runLabel).join(', ')}"
          xText={(x) => (ui.x === 'time' ? `Elapsed ${span(new Date(0).toISOString(), Math.round(x * 60_000))}` : `Step ${x}`)}
        />
      </figure>
    {:else}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="scroll" tabindex="0" role="region" aria-label="{metric} history table">
        <table class="outs" data-testid="metric-table">
          <thead>
            <tr><th scope="col" class="num">Step</th><th scope="col">Observed (UTC) · {runLabel(run)}</th>{#each set as each (each.run_id)}<th scope="col" class="num">{runLabel(each)}</th>{/each}</tr>
          </thead>
          <tbody>
            {#each page?.items ?? [] as point, row (row)}
              <tr>
                <td class="num">{point.step}</td>
                <td>{utc(point.timestamp)}</td>
                {#each set as each, index (each.run_id)}<td class="num">{byStep[index].get(point.step) ?? 'not recorded'}</td>{/each}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
    {#if page}
      <nav class="foot pager" aria-label="Metric history windows">
        <span class="mono small" data-testid="metric-window"
          >{page.items.length ? `steps ${page.items[0].step}–${page.items[page.items.length - 1].step}` : 'no points'} · {page.items.length} of at most {METRIC_PAGE} points
          read{page.next_cursor ? ' · more are recorded' : ''}</span
        >
        <span class="grow"></span>
        {#if ui.mc}<a class="btn btn-sm" href={ws.href({ mc: undefined })}>First points</a>{/if}
        {#if page.next_cursor}<a class="btn btn-sm" href={ws.href({ mc: page.next_cursor })} data-testid="metric-next">Next points</a>{/if}
      </nav>
    {/if}
    {#if ws.compared.length && ui.mc}<p class="foot muted small">Compared Runs show their first window of {metric}.</p>{/if}
  </section>
</div>
