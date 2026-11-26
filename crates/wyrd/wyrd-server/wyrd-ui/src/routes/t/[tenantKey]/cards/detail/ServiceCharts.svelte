<!--
  The Charts tab of one exact Service: the range, the population every chart
  reads, the built-in charts, one chart per custom metric, the charts saved to
  the Service family and the charts this version declares in
  ServiceSpec.charts, each drawn by the shared Chart from its own execution.
  New chart saves to the family; editing a declared chart registers the next
  version. Open in Query carries the exact SQL, binds and Service scope.
-->
<script lang="ts">
  import { enhance } from '$app/forms';
  import { goto } from '$app/navigation';
  import { Chart, EmptyState, Panel, fmtYaml, type ActionIntent } from 'wyrd-ai-ui';
  import type { CardTypes, DashboardExecution } from 'wyrd-ai';
  import type { ChartProps, Problem } from 'wyrd-ai-ui/loaders';
  import { RANGES, panelProps, type ChartDefinition } from '$lib/dashboards-host';
  import { BIND_LABELS, BUILT_INS, METRICS, bindsOf, costTotal, declaredId, editedChart, metricCharts, nextMinor, runOf } from '$lib/service-charts';
  import type { ServiceSelection } from '$lib/service-host';
  import type { AnalyticsAssetSummary } from 'wyrd-ai';

  interface Props {
    base: string;
    back: string;
    range: string;
    selection: ServiceSelection;
    spec: CardTypes.ServiceSpec;
    defined: DashboardExecution | { problem: Problem };
    family?: { summary: AnalyticsAssetSummary; execution?: DashboardExecution | { problem: Problem } };
    listProblem?: Problem;
    form?: { problem?: Problem; done?: string } | null;
  }

  let { base, back, range, selection, spec, defined, family, listProblem, form }: Props = $props();
  const service = $derived(selection.service.ref);
  const execution = $derived('problem' in defined ? undefined : defined);
  const saved = $derived(family?.execution && !('problem' in family.execution) ? family.execution : undefined);
  const declared = $derived(spec.charts ?? []);

  /** The chart being edited: a declared one by index, a new family chart, or none. */
  let editing = $state<{ index: number } | { new: true } | undefined>(undefined);
  const editingDeclared = $derived(editing && 'index' in editing ? declared[editing.index] : undefined);
  /** The editor's fields, seeded from the chart being edited. */
  let fields = $state({ title: '', sql: '', type: 'timeseries', x: 'at', y: '', series: '', mark: 'line', unit: '' });

  function edit(target: { index: number } | { new: true }) {
    editing = target;
    const chart = 'index' in target ? (declared[target.index]?.chart as ChartDefinition | undefined) : undefined;
    const shown = chart?.visualization;
    fields = {
      title: 'index' in target ? (declared[target.index]?.title ?? '') : '',
      sql: chart && 'inline' in chart.query ? chart.query.inline.sql : 'SELECT date_bin($3::interval, start_time_unix_nano) AS at, count(*) AS spans\nFROM bifrost.traces.spans\nWHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz\nGROUP BY 1 ORDER BY 1',
      type: shown?.type ?? 'timeseries',
      x: shown && 'x' in shown ? shown.x : 'at',
      y: shown && 'y' in shown ? [shown.y ?? []].flat().join(', ') : 'spans',
      series: shown?.type === 'timeseries' ? (shown.series ?? '') : '',
      mark: shown?.type === 'timeseries' && shown.mark === 'bar' ? 'bar' : 'line',
      unit: chart?.unit ?? ''
    };
  }

  /** The declaration the editor would save, as the YAML the Card carries. */
  const preview = $derived(
    editing ? fmtYaml(editingDeclared ? { charts: [{ name: editingDeclared.name, title: fields.title, chart: editedChart(fields) }] } : { title: fields.title, chart: editedChart(fields) }) : ''
  );
  const binds = $derived(editing ? bindsOf(fields.sql) : []);
  const bindValues = $derived(execution ? [execution.range.from, execution.range.to, execution.bucket] : []);

  /** Open the exact SQL and binds in Query, keeping this Service's population. */
  function onaction(intent: ActionIntent) {
    if (intent.name !== 'chart.open_in_query') return { state: 'unavailable' as const, reason: `Service charts do not offer ${intent.name}` };
    const input = intent.input as { sql: string; params: unknown[] };
    void goto(`${base}/query?${new URLSearchParams({ sql: input.sql, params: JSON.stringify(input.params), back, service_uid: selection.service.uid })}`);
  }

  const drawn = (run: ReturnType<typeof runOf>): ChartProps | undefined => (run ? panelProps(run) : undefined);
  const metrics = $derived(metricCharts(runOf(execution, METRICS.id)));
  const cost = $derived(costTotal(runOf(execution, 'usage')));
  const savedRuns = $derived(saved?.panels ?? []);
  const components = $derived(selection.components.filter((component) => component.uid).length);
</script>

<div class="charts" class:with-editor={editing}>
  <div class="main">
    <div class="toolbar">
      <label class="chip">
        <span class="sr">Range</span>
        <select class="range" aria-label="Range" value={range} onchange={(event) => goto(`?${new URLSearchParams({ kind: 'Service', name: service.name, version: service.version, tab: 'charts', last: event.currentTarget.value })}`, { keepFocus: true, noScroll: true })}>
          {#each RANGES as each (each)}<option value={each}>Last {each}</option>{/each}
        </select>
      </label>
      {#if execution}<span class="chip">bucket {execution.bucket} · auto</span>{/if}
      <span class="vs" aria-label="Population">every chart: workload_card_uid = {service.name}@{service.version}{components ? `, or subject_card_uid in its ${components} components` : ''}</span>
      <button type="button" class="app-control new" onclick={() => edit({ new: true })}>+ New chart</button>
    </div>

    {#if form?.problem}
      <div class="app-problem" role="alert" data-state={form.problem.status === 403 ? 'unauthorized' : 'error'}>
        <strong>{form.problem.status === 403 ? '⊘' : '✕'} {form.problem.title}</strong>
        {#if form.problem.detail}<p>{form.problem.detail}</p>{/if}
        <code>{form.problem.code}</code>
      </div>
    {:else if form?.done}
      <p class="done" role="status">{form.done}</p>
    {/if}

    {#if 'problem' in defined}
      <EmptyState state={defined.problem.status === 403 ? 'denied' : 'error'} problem={defined.problem} />
    {:else}
      <div class="sec"><h2>Built in</h2><span class="vs">same chart definition as custom charts · read-only</span></div>
      <section class="grid" aria-label="Built-in charts">
        {#each BUILT_INS as builtIn (builtIn.id)}
          {@const chart = drawn(runOf(execution, builtIn.id))}
          {#if chart}<Chart {...chart} {onaction} colors={builtIn.colors} note="{builtIn.source}{builtIn.id === 'usage' && cost ? ` · ${cost}` : ''}" />{/if}
        {/each}
      </section>

      {#if metrics.length && !(metrics.length === 1 && metrics[0].result.state !== 'populated')}
        <div class="sec"><h2>Custom metrics</h2><span class="vs">{METRICS.source} · {metrics.length}</span></div>
        <section class="grid" aria-label="Custom metrics">
          {#each metrics as chart (chart.input.title)}<Chart {...chart} {onaction} />{/each}
        </section>
      {:else}
        <Panel title="Custom metrics" note={METRICS.source}>
          {#if metrics[0] && metrics[0].result.state !== 'empty' && metrics[0].result.state !== 'populated'}
            <Chart {...metrics[0]} {onaction} />
          {:else}
            <div class="hint">
              <span>No metric points carry this Service in the last {range}.</span>
              <span class="vs">Metrics appear here when the process exporting them sets <span class="code">OTEL_RESOURCE_ATTRIBUTES=wyrd.service.card_uid={selection.service.uid}</span>, or exports with a credential bound to this Service. One chart per metric_name.</span>
            </div>
          {/if}
        </Panel>
      {/if}
    {/if}

    <div class="sec"><h2>Saved to the {service.name} family · {savedRuns.length}</h2><span class="vs">shared by every version · needs family write to change</span></div>
    {#if listProblem}
      <EmptyState state={listProblem.status === 403 ? 'denied' : 'error'} problem={listProblem} />
    {:else if family?.execution && 'problem' in family.execution}
      <EmptyState state={family.execution.problem.status === 403 ? 'denied' : 'error'} problem={family.execution.problem} />
    {:else if savedRuns.length}
      <section class="grid" aria-label="Family charts">
        {#each savedRuns as run (run.id)}<Chart {...panelProps(run)} {onaction} />{/each}
      </section>
    {:else}
      <p class="vs">No chart is saved to this family yet. + New chart saves one for every version of {service.name}.</p>
    {/if}

    <div class="sec"><h2>Defined in ServiceSpec.charts · {declared.length}</h2><span class="vs">versioned with {service.name} · edit opens a new version</span></div>
    {#if declared.length}
      <section class="grid" aria-label="Declared charts">
        {#each declared as chart, index (chart.name)}
          {@const run = drawn(runOf(execution, declaredId(index)))}
          <div class="declared" class:selected={editing && 'index' in editing && editing.index === index} data-chart={chart.name}>
            {#if run}<Chart {...run} {onaction} note="ServiceSpec.charts · {chart.name}" />{/if}
            <button type="button" class="app-control edit" onclick={() => edit({ index })}>Edit {chart.title}</button>
          </div>
        {/each}
      </section>
    {:else}
      <p class="vs">This version declares no charts.</p>
    {/if}
  </div>

  {#if editing}
    <aside class="editor" aria-label="Edit chart">
      <Panel title={editingDeclared ? `Edit chart · ${editingDeclared.name}` : 'New chart'} note={editingDeclared ? 'declared' : `saved to the ${service.name} family`}>
        {#snippet tools()}<button type="button" class="close" aria-label="Close editor" onclick={() => (editing = undefined)}>✕</button>{/snippet}
        <form
          method="POST"
          action={editingDeclared ? '?/declare' : '?/chart'}
          class="fields"
          use:enhance={() =>
            async ({ result, update }) => {
              if (result.type === 'success') editing = undefined;
              await update({ reset: false });
            }}
        >
          <input type="hidden" name="service" value={service.name} />
          <input type="hidden" name="name" value={service.name} />
          <input type="hidden" name="version" value={service.version} />
          {#if editing && 'index' in editing}<input type="hidden" name="index" value={editing.index} />{/if}
          {#if family}<input type="hidden" name="dashboard" value={family.summary.id} />{/if}
          <label>Title<input class="app-input" name="title" required bind:value={fields.title} /></label>
          <label>SQL<textarea class="app-input mono" name="sql" rows="8" required bind:value={fields.sql}></textarea></label>
          <div class="row">
            <label>Type<select class="app-input" name="type" bind:value={fields.type}><option>timeseries</option><option>bar</option><option>stat</option><option>table</option></select></label>
            {#if fields.type === 'timeseries'}<label>Mark<select class="app-input" name="mark" bind:value={fields.mark}><option>line</option><option>bar</option></select></label>{/if}
            <label>Unit<input class="app-input" name="unit" bind:value={fields.unit} /></label>
          </div>
          <div class="row">
            {#if fields.type === 'timeseries' || fields.type === 'bar'}<label>x<input class="app-input mono" name="x" bind:value={fields.x} /></label>{/if}
            {#if fields.type !== 'table'}<label>y<input class="app-input mono" name="y" bind:value={fields.y} /></label>{/if}
            {#if fields.type === 'timeseries'}<label>series<input class="app-input mono" name="series" bind:value={fields.series} /></label>{/if}
          </div>
          <pre class="code" aria-label="Chart definition">{preview}</pre>
          <div>
            <div class="h">Binds · supplied by the page</div>
            {#if binds.length}
              <dl class="kv binds">
                {#each binds as _bind, index (index)}<dt>${index + 1}</dt><dd>{bindValues[index] ?? ''} · {BIND_LABELS[index]}</dd>{/each}
              </dl>
            {:else}
              <p class="vs">This SQL uses no page binds.</p>
            {/if}
          </div>
          <div class="buttons">
            <button type="button" class="app-control" onclick={() => (editing = undefined)}>Cancel</button>
            <button type="submit" class="app-control primary">{editingDeclared ? `Save chart → registers ${service.name} v${nextMinor(service.version) ?? '?'}` : `Save to the ${service.name} family`}</button>
          </div>
        </form>
      </Panel>
    </aside>
  {/if}
</div>

<style>
  .charts {
    display: flex;
    flex-wrap: wrap;
    gap: 20px;
    align-items: flex-start;
  }
  .main {
    flex: 999 1 520px;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 16px;
  }
  .editor {
    flex: 1 1 440px;
    min-width: 0;
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    min-height: 28px;
    padding: 0 10px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-mono);
  }
  .range {
    border: 0;
    background: transparent;
    color: inherit;
    font: inherit;
  }
  .new {
    margin-left: auto;
  }
  .vs {
    margin: 0;
    color: var(--muted);
    font: 11.5px/1.5 var(--font-mono);
  }
  .toolbar .vs {
    margin-left: 6px;
  }
  .sec {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 12px;
  }
  .sec h2 {
    margin: 0;
    font: 600 15px var(--font-sans);
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 300px), 1fr));
    gap: 16px;
  }
  .declared {
    display: flex;
    flex-direction: column;
    gap: 6px;
    min-width: 0;
  }
  .declared.selected :global(.panel),
  .declared.selected > :global(*:first-child) {
    outline: 2px solid var(--declare);
    outline-offset: -1px;
  }
  .edit {
    align-self: flex-end;
  }
  .hint {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px 0;
    font-size: 14px;
  }
  .code {
    overflow-wrap: anywhere;
    color: var(--text);
  }
  .fields {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .fields label {
    display: flex;
    flex-direction: column;
    gap: 4px;
    flex: 1 1 120px;
    color: var(--muted);
    font: 12px var(--font-sans);
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .binds {
    margin: 0;
    grid-template-columns: 36px minmax(0, 1fr);
  }
  .h {
    margin-bottom: 6px;
    font: 600 12px var(--font-sans);
  }
  .buttons {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    justify-content: flex-end;
    border-top: 1px solid var(--border);
    padding-top: 14px;
  }
  .close {
    border: 0;
    background: transparent;
    color: var(--muted);
    cursor: pointer;
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip: rect(0 0 0 0);
  }
</style>
