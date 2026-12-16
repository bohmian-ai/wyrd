<script>
  import LineChart from './LineChart.svelte';
  import Status from './Status.svelte';
  import Ref from './Ref.svelte';
  import { EXP, DATA, MODEL, METRICS, REPO, mval, elapsed, dur, pfmt, ref, metricSeries, metricSummary } from './data.js';
  import { ui, runs, selected, compared, href, go, pickRun } from './store.svelte.js';

  const run = $derived(selected());
  const set = $derived(compared());
  const keys = Object.keys(runs[0].params);
  const differing = $derived(keys.filter((k) => new Set(set.map((r) => pfmt(r.params[k]))).size > 1));
  const same = (values) => new Set(values).size === 1;

  function toggle(id, on) {
    go({ cmp: on ? [...ui.cmp, id].slice(0, 2) : ui.cmp.filter((c) => c !== id) });
  }
  function selectRow(event, id) {
    if (event.target.closest('a, input, button, select, textarea')) return;
    if (event.type === 'keydown') {
      if (event.target !== event.currentTarget || !['Enter', ' '].includes(event.key)) return;
      event.preventDefault();
    }
    go(pickRun(id));
  }
  /** Identity rows for the comparison: exact references, flagged same or differs. */
  const identity = $derived([
    ['Experiment', set.map(() => `${EXP.ref.name}@${EXP.ref.version}`)],
    ['Training Data (input)', set.map(() => `${DATA.training.name}@${DATA.training.version}`)],
    ['Evaluation Data (input)', set.map(() => `${DATA.evaluation.name}@${DATA.evaluation.version}`)],
    ['Model (output)', set.map((r) => (r.model ? `${MODEL}@${r.model}` : 'not logged'))],
    ['Source commit', set.map((r) => `${r.commit}${r.dirty ? ' (dirty)' : ''}`)],
  ]);
</script>

<div class="cols">
  <section class="panel" aria-labelledby="runs-h">
    <header class="panel-bar">
      <h2 id="runs-h" class="ph">Runs</h2>
      <span class="muted small">{runs.length} of {runs.length} · newest start first (server order)</span>
      <span class="grow"></span>
      <span class="muted small" data-testid="cmp-hint">{ui.cmp.length ? `Comparing ${set.length} runs` : 'Tick up to two runs to compare with the selected run'}</span>
    </header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="scroll" tabindex="0" role="region" aria-label="Runs in this Experiment">
      <table class="outs runs" data-testid="runs">
        <thead>
          <tr>
            <th scope="col">Compare</th><th scope="col">Run</th><th scope="col">Status</th><th scope="col">Started (UTC)</th>
            <th scope="col" class="num">Duration</th><th scope="col" class="num">Step</th>
            <th scope="col" class="num">max_depth</th><th scope="col" class="num">learning_rate</th><th scope="col" class="num">n_estimators</th>
            <th scope="col" class="num">val_auc</th><th scope="col" class="num">val_loss</th><th scope="col">Source</th>
          </tr>
        </thead>
        <tbody>
          {#each runs as r (r.id)}
            {@const isSel = r.id === ui.run}
            {@const inCmp = ui.cmp.includes(r.id)}
            <tr tabindex="0" aria-selected={isSel} data-run={r.id}
              onclick={(event) => selectRow(event, r.id)}
              onkeydown={(event) => selectRow(event, r.id)}>
              <td>
                {#if isSel}<span class="tag">selected</span>
                {:else}<input type="checkbox" checked={inCmp} disabled={!inCmp && ui.cmp.length >= 2} aria-label="Compare {r.name} with the selected run" onchange={(e) => toggle(r.id, e.currentTarget.checked)}>{/if}
              </td>
              <td><span class="cellbox"><a href={href(pickRun(r.id))} aria-current={isSel ? 'true' : undefined}>{r.name}</a><span class="sub">{r.id}</span></span></td>
              <td><Status status={r.status} /></td>
              <td><span>{r.started.slice(5, 16)}</span></td>
              <td class="num"><span>{dur(elapsed(r))}</span></td>
              <td class="num"><span>{r.steps}{r.status === 'running' ? ` / ${r.total}` : ''}</span></td>
              <td class="num"><span>{r.params.max_depth}</span></td>
              <td class="num"><span>{r.params.learning_rate}</span></td>
              <td class="num"><span>{r.params.n_estimators}</span></td>
              <td class="num"><span>{mval(r, 'val_auc', r.steps).toFixed(4)}</span></td>
              <td class="num"><span>{mval(r, 'val_loss', r.steps).toFixed(4)}</span></td>
              <td><span><a href={href({ view: 'lineage', ...pickRun(r.id) })} title="Opens the provider commit in production; opens this run's provenance in the preview">{r.commit}</a>{#if r.dirty} <span class="tag">! dirty</span>{/if}</span></td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    <p class="foot muted small">Metric columns show the latest recorded value per run. Sorting and “best” are a viewer’s lens; the Experiment declares no objective.</p>
  </section>

  <aside class="panel" aria-labelledby="sel-h" data-testid="selected-run">
    <header class="panel-bar"><h2 id="sel-h" class="ph">Selected run</h2><span class="grow"></span><Status status={run.status} /></header>
    <div class="pad stack">
      <div><b>{run.name}</b> <span class="sub">{run.id}</span></div>
      <p class="note">{run.description}</p>
      <dl class="dkv">
        <dt>Started</dt><dd>{run.started} UTC</dd>
        <dt>Step</dt><dd>{run.steps}{run.status === 'running' ? ` of ${run.total}` : ''} · {dur(elapsed(run))}</dd>
        <dt>Recording</dt><dd>{run.recording}{run.recording === 'pending' ? ' (history is incremental)' : ''}</dd>
        <dt>Output</dt><dd>{#if run.model}<Ref card={ref('Model', MODEL, run.model)} />{:else}no Model logged{/if}</dd>
        <dt>Hardware</dt><dd>{run.hw ? 'recorded' : 'not enabled'}</dd>
      </dl>
      <figure class="fig small-fig">
        <LineChart series={metricSeries([run], 'val_auc', 'step')} xLabel="Step" yLabel="val_auc" label={metricSummary([run], 'val_auc', 'step')} h={170} />
      </figure>
      <div class="xactions">
        {#if run.status === 'running'}<a class="btn btn-sm btn-primary" href={href({ view: 'metrics' })}>Follow live metrics</a>{:else}<a class="btn btn-sm" href={href({ view: 'metrics' })}>Metrics</a>{/if}
        <a class="btn btn-sm" href={href({ view: 'artifacts' })}>Artifacts</a>
        <a class="btn btn-sm" href={href({ view: 'lineage' })}>Lineage</a>
      </div>
    </div>
  </aside>
</div>

{#if ui.cmp.length}
  <section class="panel" aria-labelledby="cmp-h" data-testid="comparison">
    <header class="panel-bar">
      <h2 id="cmp-h" class="ph">Comparison</h2>
      <span class="muted small">selected run + {ui.cmp.length} · aligned by recorded step; a shorter run ends where its recording ended</span>
      <span class="grow"></span>
      <a class="btn btn-sm" href={href({ cmp: [] })}>Clear comparison</a>
    </header>
    <div class="cmp-grid">
      <div>
        <div class="toolbar pad-s">
          <label class="small muted" for="cmp-metric">Metric</label>
          <select id="cmp-metric" class="vsel" value={ui.metric} onchange={(e) => go({ metric: e.currentTarget.value })}>
            {#each Object.keys(METRICS) as m (m)}<option value={m}>{m}</option>{/each}
          </select>
          <a class="small" href={href({ view: 'metrics' })}>Open in Metrics</a>
        </div>
        <figure class="fig">
          <LineChart series={metricSeries(set, ui.metric, 'step')} xLabel="Step" yLabel={ui.metric} label={metricSummary(set, ui.metric, 'step')} />
        </figure>
      </div>
      <div class="stack pad">
        <h3 class="h">Parameter differences · {differing.length} of {keys.length}</h3>
        {#if differing.length}
          <div class="outs-wrap">
            <table class="outs">
              <thead><tr><th scope="col">Key</th>{#each set as r (r.id)}<th scope="col">{r.name}</th>{/each}</tr></thead>
              <tbody>
                {#each differing as k (k)}<tr><td><span>{k}</span></td>{#each set as r (r.id)}<td><span>{pfmt(r.params[k])}</span></td>{/each}</tr>{/each}
              </tbody>
            </table>
          </div>
        {:else}<p class="note box">These runs recorded identical parameters.</p>{/if}
        <a class="small" href={href({ view: 'parameters' })}>All parameters</a>

        <h3 class="h">Input and output identity</h3>
        <div class="outs-wrap">
          <table class="outs">
            <thead><tr><th scope="col">Identity</th>{#each set as r (r.id)}<th scope="col">{r.name}</th>{/each}<th scope="col">Across runs</th></tr></thead>
            <tbody>
              {#each identity as [name, values] (name)}
                <tr><td><span>{name}</span></td>{#each values as v, i (i)}<td><span>{v}</span></td>{/each}<td><span class="tag">{same(values) ? '= same' : '≠ differs'}</span></td></tr>
              {/each}
            </tbody>
          </table>
        </div>
        <p class="note">Repository <span class="mono small">{REPO.name}@{REPO.version}</span>. Identical inputs make the metric curves comparable; they do not make one run’s evidence apply to another run’s Model.</p>
      </div>
    </div>
  </section>
{/if}
