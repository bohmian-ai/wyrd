<!--
  The Experiment's Runs: one server page of trial rows, filtered and ordered
  by the tracking owner before paging, each with its recorded parameters and
  latest metrics. Pointer anywhere on a row, or Enter/Space on a focused row,
  selects it; its comparison checkbox and links keep their own actions. The
  selected Run's panel reuses its listed row, and a comparison aligns the
  compared Runs' recorded metric points by step, their recorded parameters
  and the exact Cards each recorded as inputs and outputs.
-->
<script lang="ts">
  import { EmptyState, LineChart, StatusPill } from 'wyrd-ai-ui';
  import { cardLabel, parameterText } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { MAX_COMPARED, metricRead, type TrackingPage } from '$lib/experiment-host.svelte';
  import { holdReads, latestMetrics, runLabel, runTone, span, utc, type Workspace } from './workspace.svelte';

  let { ws }: { ws: Workspace } = $props();

  /** Recorded columns shown in the table; the rest are a page away. */
  const COLUMNS = 6;
  const STATUSES: readonly CardTypes.RunStatus[] = ['running', 'finished', 'failed', 'killed'];
  const ui = $derived(ws.state);
  const rows = $derived(ws.listed.state === 'populated' ? ws.listed.data.items : []);
  const page = $derived(ws.listed.state === 'populated' ? ws.listed.data : undefined);
  const run = $derived(ws.selected);
  const set = $derived(run ? [run, ...ws.compared] : []);
  const parameterKeys = $derived([...new Set(rows.flatMap((each) => Object.keys(each.parameters)))].sort());
  const metricNames = $derived([...new Set(rows.flatMap((each) => each.metrics.map((point) => point.name)))].sort());
  /** The charted metric: the URL's, else the selected Run's first recorded name. */
  const metric = $derived(ui.metric ?? run?.metrics.map((point) => point.name).sort()[0]);
  const windows = $derived(metric ? set.map((each) => metricRead(each.run_id, metric)) : []);
  const records = $derived(set.map((each) => ({ read: 'run', run_id: each.run_id }) as const));
  holdReads(() => ws.data, () => [...windows, ...records]);

  const series = $derived(
    set.map((each, index) => {
      const held = windows[index] && ws.data.value<TrackingPage<CardTypes.MetricPoint>>(windows[index]);
      return { label: runLabel(each), points: (held?.items ?? []).map((point) => [point.step, point.value] as const) };
    })
  );
  const record = $derived(run ? ws.data.value<CardTypes.RunRecord>(records[0]) : undefined);
  const models = $derived(record?.cards.filter((each) => each.role === 'output' && each.card.kind === 'Model') ?? []);
  const differing = $derived(
    [...new Set(set.flatMap((each) => Object.keys(each.parameters)))].sort().filter((key) => new Set(set.map((each) => parameterText(each.parameters[key]))).size > 1)
  );
  /** Each recorded association role and context, with every compared Run's exact Card there. */
  const identity = $derived.by(() => {
    const recorded = set.map((each, index) => ws.data.value<CardTypes.RunRecord>(records[index]));
    const slots = new Map<string, string[]>();
    recorded.forEach((each, index) => {
      for (const link of each?.cards ?? []) {
        const slot = `${link.card.kind} (${link.role}${link.context ? `, ${link.context}` : ''})`;
        const values = slots.get(slot) ?? set.map(() => 'not recorded');
        values[index] = cardLabel(link.card);
        slots.set(slot, values);
      }
    });
    const source = set.map((each) => (each.source?.commit ? `${each.source.commit}${each.source.dirty ? ' (dirty)' : ''}` : 'not recorded'));
    return { loaded: recorded.every(Boolean), rows: [...slots, ['Source commit', source] as [string, string[]]] };
  });

  const latestStep = (each: CardTypes.RunSummary) => (each.metrics.length ? Math.max(...each.metrics.map((point) => point.step)) : undefined);
  function selectRow(event: MouseEvent | KeyboardEvent, id: string) {
    if ((event.target as HTMLElement).closest('a, input, button, select, textarea, label')) return;
    if (event instanceof KeyboardEvent) {
      if (event.target !== event.currentTarget || (event.key !== 'Enter' && event.key !== ' ')) return;
      event.preventDefault();
    }
    void ws.go({ run: id });
  }
  const toggle = (id: string, on: boolean) => ws.go({ cmp: on ? [...ui.cmp, id].slice(0, MAX_COMPARED) : ui.cmp.filter((each) => each !== id) });
  const toggleStatus = (status: CardTypes.RunStatus, on: boolean) =>
    ws.go({ status: on ? STATUSES.filter((each) => each === status || ui.status.includes(each)) : ui.status.filter((each) => each !== status) });
</script>

<div class="cols">
  <section class="panel" aria-labelledby="runs-h">
    <header class="panel-bar">
      <h2 id="runs-h" class="ph">Runs</h2>
      <fieldset class="toolbar statuses" aria-label="Statuses listed">
        {#each STATUSES as status (status)}
          <label class="check small"
            ><input type="checkbox" data-status={status} checked={ui.status.includes(status)} onchange={(event) => toggleStatus(status, event.currentTarget.checked)} />
            {status}</label
          >
        {/each}
      </fieldset>
      <span class="grow"></span>
      <label class="small muted" for="runs-sort">Order</label>
      <select id="runs-sort" class="vsel" data-testid="runs-sort" value={ui.sort} onchange={(event) => ws.go({ sort: event.currentTarget.value })}>
        <option value="started_at">Started</option>
        <option value="ended_at">Ended</option>
        {#each metricNames as name (name)}<option value="metric:{name}">Latest {name}</option>{/each}
        {#if ui.sort.startsWith('metric:') && !metricNames.includes(ui.sort.slice(7))}<option value={ui.sort}>Latest {ui.sort.slice(7)}</option>{/if}
      </select>
      <button type="button" class="btn btn-sm" data-testid="runs-direction" onclick={() => ws.go({ desc: !ui.desc })}>{ui.desc ? 'Descending' : 'Ascending'}</button>
    </header>
    {#if ws.listed.state !== 'populated'}
      <EmptyState state={ws.listed.state === 'empty' ? 'empty' : ws.listed.state} title={ws.listed.state === 'loading' ? 'Loading Runs' : undefined} problem={'problem' in ws.listed ? ws.listed.problem : undefined} />
    {:else if !rows.length}
      <p class="note box pad-m" role="status" data-testid="runs-empty">
        {ui.rc ? 'No further Runs.' : ui.status.length ? `No ${ui.status.join(' or ')} Run is recorded under this Experiment.` : 'No Run is recorded under this Experiment yet.'}
      </p>
    {:else}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="scroll" tabindex="0" role="region" aria-label="Runs in this Experiment">
        <table class="outs runs" data-testid="runs">
          <thead>
            <tr>
              <th scope="col">Compare</th><th scope="col">Run</th><th scope="col">Status</th><th scope="col">Started (UTC)</th>
              <th scope="col" class="num">Duration</th><th scope="col" class="num">Step</th>
              {#each parameterKeys.slice(0, COLUMNS) as key (key)}<th scope="col" class="num" data-parameter={key}>{key}</th>{/each}
              {#each metricNames.slice(0, COLUMNS) as name (name)}<th scope="col" class="num" data-metric={name}>{name}</th>{/each}
              <th scope="col">Source</th>
            </tr>
          </thead>
          <tbody>
            {#each rows as each (each.run_id)}
              {@const isSelected = each.run_id === run?.run_id}
              {@const inComparison = ui.cmp.includes(each.run_id)}
              {@const latest = latestMetrics(each)}
              <tr tabindex="0" aria-selected={isSelected} data-run={each.run_id} onclick={(event) => selectRow(event, each.run_id)} onkeydown={(event) => selectRow(event, each.run_id)}>
                <td>
                  {#if isSelected}<span class="tag">selected</span>
                  {:else}<input
                      type="checkbox"
                      checked={inComparison}
                      disabled={!inComparison && ui.cmp.length >= MAX_COMPARED}
                      aria-label="Compare {runLabel(each)} with the selected run"
                      onchange={(event) => toggle(each.run_id, event.currentTarget.checked)}
                    />{/if}
                </td>
                <td><span class="cellbox"><a href={ws.href({ run: each.run_id })} aria-current={isSelected ? 'true' : undefined}>{runLabel(each)}</a><span class="sub">{each.run_id}</span></span></td>
                <td><StatusPill tone={runTone(each.status)} label={each.status} /></td>
                <td>{utc(each.started_at)}</td>
                <td class="num">{span(each.started_at, each.ended_at ?? Date.now())}</td>
                <td class="num">{latestStep(each) ?? '—'}</td>
                {#each parameterKeys.slice(0, COLUMNS) as key (key)}<td class="num">{each.parameters[key] ? parameterText(each.parameters[key]) : '—'}</td>{/each}
                {#each metricNames.slice(0, COLUMNS) as name (name)}<td class="num" data-metric={name}>{latest.get(name)?.value ?? '—'}</td>{/each}
                <td>
                  {#if each.source?.commit}<a href={ws.href({ view: 'lineage', run: each.run_id })}>{each.source.commit.slice(0, 12)}</a>{#if each.source.dirty}
                      <span class="tag">! dirty</span>{/if}{:else}<span class="muted">—</span>{/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
    <nav class="foot pager" aria-label="Run pages">
      <span class="muted small" data-testid="runs-count">{rows.length} Runs on this page · server order</span>
      <span class="grow"></span>
      <a class="btn btn-sm" href={ws.href({ rc: undefined })} aria-disabled={!ui.rc} data-testid="runs-first">First page</a>
      {#if page?.next_cursor}<a class="btn btn-sm" href={ws.href({ rc: page.next_cursor })} data-testid="runs-next">Next page</a>{/if}
    </nav>
    {#if parameterKeys.length > COLUMNS || metricNames.length > COLUMNS}
      <p class="foot muted small">The first {COLUMNS} parameters and metrics by name are shown; Parameters and Metrics list every one a Run recorded.</p>
    {/if}
    <p class="foot muted small">Metric columns show each Run's latest recorded value. Ordering is a viewer's lens; the Experiment declares no objective.</p>
  </section>

  <aside class="panel" aria-labelledby="sel-h" data-testid="selected-run">
    <header class="panel-bar"><h2 id="sel-h" class="ph">Selected run</h2><span class="grow"></span>{#if run}<StatusPill tone={runTone(run.status)} label={run.status} />{/if}</header>
    {#if run}
      <div class="pad stack">
        <div><b data-testid="selected-name">{runLabel(run)}</b> <span class="sub">{run.run_id}</span></div>
        {#if run.description}<p class="note">{run.description}</p>{/if}
        <dl class="dkv">
          <dt>Started</dt><dd>{utc(run.started_at)} UTC</dd>
          <dt>Step</dt><dd>{latestStep(run) ?? 'none recorded'} · {span(run.started_at, run.ended_at ?? Date.now())}</dd>
          <dt>Recording</dt><dd>{run.recording}{run.recording === 'pending' ? ' (history is incremental)' : ''}</dd>
          <dt>Output</dt><dd>{#if !record}…{:else if models.length}{models.map((each) => cardLabel(each.card)).join(', ')}{:else}no Model recorded{/if}</dd>
          <dt>Hardware</dt><dd>{record ? (record.hardware.enabled ? 'recorded' : 'not enabled') : '…'}</dd>
        </dl>
        {#if metric}
          <figure class="fig small-fig">
            <LineChart series={series.slice(0, 1)} xLabel="Step" yLabel={metric} label="{metric} of {runLabel(run)} by step" height={170} />
          </figure>
        {/if}
        <div class="xactions">
          <a class="btn btn-sm" class:btn-primary={run.status === 'running'} href={ws.href({ view: 'metrics', live: run.status === 'running' || ui.live })}>{run.status === 'running' ? 'Follow live metrics' : 'Metrics'}</a>
          <a class="btn btn-sm" href={ws.href({ view: 'artifacts' })}>Artifacts</a>
          <a class="btn btn-sm" href={ws.href({ view: 'lineage' })}>Lineage</a>
        </div>
      </div>
    {:else if ws.listed.state === 'populated' && !rows.length}
      <p class="note pad">No Run to select.</p>
    {/if}
  </aside>
</div>

{#if run && ws.compared.length}
  <section class="panel" aria-labelledby="cmp-h" data-testid="comparison">
    <header class="panel-bar">
      <h2 id="cmp-h" class="ph">Comparison</h2>
      <span class="muted small">selected run + {ws.compared.length} · aligned by recorded step; a shorter run ends where its recording ended</span>
      <span class="grow"></span>
      <a class="btn btn-sm" href={ws.href({ cmp: [] })}>Clear comparison</a>
    </header>
    <div class="cmp-grid">
      <div>
        <div class="toolbar pad-s">
          <label class="small muted" for="cmp-metric">Metric</label>
          <select id="cmp-metric" class="vsel" value={metric} onchange={(event) => ws.go({ metric: event.currentTarget.value })}>
            {#each [...new Set(set.flatMap((each) => each.metrics.map((point) => point.name)))].sort() as name (name)}<option value={name}>{name}</option>{/each}
          </select>
          <a class="small" href={ws.href({ view: 'metrics' })}>Open in Metrics</a>
        </div>
        {#if metric}
          <figure class="fig"><LineChart {series} xLabel="Step" yLabel={metric} label="{metric} by step for {set.map(runLabel).join(', ')}" /></figure>
        {/if}
      </div>
      <div class="stack pad">
        <h3 class="h">Parameter differences · {differing.length}</h3>
        {#if differing.length}
          <div class="outs-wrap">
            <table class="outs" data-testid="parameter-differences">
              <thead><tr><th scope="col">Key</th>{#each set as each (each.run_id)}<th scope="col">{runLabel(each)}</th>{/each}</tr></thead>
              <tbody>
                {#each differing as key (key)}<tr><td>{key}</td>{#each set as each (each.run_id)}<td>{parameterText(each.parameters[key])}</td>{/each}</tr>{/each}
              </tbody>
            </table>
          </div>
        {:else}<p class="note box">These runs recorded identical parameters.</p>{/if}
        <a class="small" href={ws.href({ view: 'parameters' })}>All parameters</a>
        <h3 class="h">Input and output identity</h3>
        {#if identity.loaded}
          <div class="outs-wrap">
            <table class="outs" data-testid="identity">
              <thead><tr><th scope="col">Identity</th>{#each set as each (each.run_id)}<th scope="col">{runLabel(each)}</th>{/each}<th scope="col">Across runs</th></tr></thead>
              <tbody>
                {#each identity.rows as [name, values] (name)}
                  <tr><td>{name}</td>{#each values as value, index (index)}<td>{value}</td>{/each}<td><span class="tag">{new Set(values).size === 1 ? '= same' : '≠ differs'}</span></td></tr>
                {/each}
              </tbody>
            </table>
          </div>
        {:else}<EmptyState state="loading" title="Loading recorded associations" />{/if}
        <p class="note">Identical inputs make the metric curves comparable; they do not make one Run's evidence apply to another Run's Model.</p>
      </div>
    </div>
  </section>
{/if}

<style>
  .statuses {
    border: 0;
    margin: 0;
    padding: 0;
  }
  a.btn[aria-disabled='true'] {
    pointer-events: none;
    opacity: 0.6;
  }
</style>
