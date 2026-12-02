<!--
  One dashboard: its pinned charts on the shared WyrdView grid, run as this
  viewer for one range and set of selections. Every panel of a range loads
  through one execution; changing the range or selections aborts the running
  one and reads once more. Editing arranges, adds, re-pins and removes panels
  in a local draft that Save stores as a new revision; a stale save keeps the
  draft and names the revision it must merge onto. Selections live in the URL
  and never change the saved dashboard.
-->
<script lang="ts">
  import { enhance } from '$app/forms';
  import { goto, replaceState } from '$app/navigation';
  import { page } from '$app/state';
  import { Chart, EmptyState, fmtInstant, type ActionIntent, type ChartProps, type Problem } from 'wyrd-ai-ui';
  import { resolveRange } from 'wyrd-ai-ui/loaders';
  import { WyrdView } from 'wyrd-ai-ui/view';
  import type { AnalyticsAssetList, AnalyticsAssetSummary, AssetAccessList, DashboardExecution } from 'wyrd-ai';
  import { guidance } from '$lib/Entry.svelte';
  import { ICONS } from '$lib/icons';
  import Icon from '$lib/Icon.svelte';
  import Overlay from '$lib/Overlay.svelte';
  import Pill from '$lib/Pill.svelte';
  import TimePicker, { type PickedRange } from '$lib/TimePicker.svelte';
  import { RANGES, addPanel, dashboardLoader, dashboardView, executeBody, panelInput, panelProps, ranWith, readSelections, repin, updates, urlRange, type ChartDefinition, type Panel, type Selections } from '$lib/dashboards-host';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  /**
   * The page's query string. Range and selection changes replace it without a
   * reload, which `page.url` does not see, so every link and the loader read
   * it from here; a navigation resets it to the loaded URL.
   */
  let search = $derived(page.url.search);
  const here = $derived(new URLSearchParams(search));
  const tenant = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const drawer = $derived(here.get('drawer'));
  const editing = $derived(here.get('edit') === '1' && !!data.asset?.summary.access.edit && !data.asset.summary.archived_at);
  /** This page with `set` applied to its current query string; an undefined value removes that parameter. */
  function href(set: Record<string, string | undefined>) {
    const next = new URLSearchParams(here);
    for (const [name, value] of Object.entries(set)) value === undefined ? next.delete(name) : next.set(name, value);
    return `${page.url.pathname}${next.size ? `?${next}` : ''}`;
  }
  const without = (...names: string[]) => href(Object.fromEntries(names.map((name) => [name, undefined])));
  const withParam = (name: string, value: string) => href({ [name]: value });

  /** The edited panels and title, until saved or discarded. */
  let draft = $state<Panel[] | undefined>();
  let title = $state<string | undefined>();
  const panels = $derived(draft ?? data.dashboard?.panels ?? []);
  const execution = $derived(data.execution && !('problem' in data.execution) ? (data.execution as DashboardExecution) : undefined);
  /** The saved charts the picker offers: the first page read each time editing starts, never in view mode; each More charts appends the next page and keeps the earlier ones. */
  let charts = $state<AnalyticsAssetSummary[]>([]);
  let chartsCursor = $state<string | undefined>();
  function readCharts(after: string | undefined, signal?: AbortSignal) {
    const query = after ? `?${new URLSearchParams({ after })}` : '';
    return fetch(`${page.url.pathname.replace(/[^/]+$/, '')}charts${query}`, { headers: { accept: 'application/json' }, signal })
      .then(async (response) => {
        if (!response.ok) return;
        const listed = (await response.json()) as AnalyticsAssetList;
        const known = new Set(charts.map((each) => each.id));
        charts = [...charts, ...listed.assets.filter((chart) => !chart.archived_at && !known.has(chart.id))];
        chartsCursor = listed.next_cursor ?? undefined;
      })
      .catch(() => {});
  }
  $effect(() => {
    charts = [];
    chartsCursor = undefined;
    if (!editing) return;
    const controller = new AbortController();
    void readCharts(undefined, controller.signal);
    return () => controller.abort();
  });
  const newer = $derived(updates(panels, charts));

  /** The viewer's range and selections, read from the query string; the load's execution answers the ones it ran with. */
  const ran = $derived(ranWith(here));
  const loaded = $derived(ran === data.ran);
  // Keyed by its text, so a navigation that keeps the range (Edit, a drawer) never resolves a relative one to new instants and runs it again.
  const pickedKey = $derived(JSON.stringify(urlRange(here) ?? null));
  const picked = $derived(JSON.parse(pickedKey) as ReturnType<typeof urlRange> | null);
  const range = $derived(loaded && execution ? execution.range : resolveRange(picked ?? data.dashboard?.default_range ?? { last: '1h' }));
  // Read from the canonical text, so the loader below is rebuilt only when the selections themselves change.
  const selections = $derived(data.dashboard ? readSelections(new URLSearchParams(ran), data.dashboard) : {});
  const zone = 'utc' as const;

  const execute = (chosen: Selections) => async (at: { from: string; to: string }, signal: AbortSignal) => {
    const response = await fetch(`${page.url.pathname}/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', accept: 'application/json' },
      body: JSON.stringify(executeBody(at, chosen)),
      signal
    });
    return (await response.json()) as DashboardExecution | Problem;
  };
  /** One loader per selection set, seeded with the page load's execution while the selections are the ones it ran with. */
  const loader = $derived(dashboardLoader(execute(selections), loaded ? execution : undefined));
  const doc = $derived(data.asset && execution ? dashboardView(range, panels, execution.panels) : undefined);

  /** Keep the viewer's choice in the URL without reloading, so reload and a shared link reopen it. */
  function remember(set: Record<string, string | undefined>) {
    const next = href(set);
    replaceState(next, page.state);
    search = new URL(next, page.url).search;
  }
  function applyRange(chosen: PickedRange) {
    remember('last' in chosen ? { last: chosen.last, from: undefined, to: undefined } : { last: undefined, from: chosen.from, to: chosen.to });
  }
  function applySelections(event: SubmitEvent) {
    event.preventDefault();
    const values = new FormData(event.currentTarget as HTMLFormElement);
    const field = (name: string) => String(values.get(name) ?? '').trim() || undefined;
    remember({
      env: field('env'),
      service: field('service'),
      ...Object.fromEntries((data.dashboard?.variables ?? []).map((variable) => [`var.${variable.name}`, field(`var.${variable.name}`)]))
    });
  }

  /** Who may open this dashboard: read once each time a manager opens Share, then kept current by each grant and revoke. */
  let access = $state<AssetAccessList | Problem | undefined>();
  $effect(() => {
    if (drawer !== 'share' || !data.asset?.summary.access.manage) return void (access = undefined);
    const controller = new AbortController();
    fetch(`${page.url.pathname}/access`, { headers: { accept: 'application/json' }, signal: controller.signal })
      .then(async (response) => (access = (await response.json()) as AssetAccessList | Problem))
      .catch(() => {});
    return () => controller.abort();
  });
  /** Append the next page of grants to the ones shown. */
  async function moreGrants(after: string) {
    const response = await fetch(`${page.url.pathname}/access?${new URLSearchParams({ after })}`, { headers: { accept: 'application/json' } });
    const next = (await response.json()) as AssetAccessList | Problem;
    if (!access || 'code' in access || 'code' in next) return void (access = next);
    access = { ...next, grants: [...access.grants, ...next.grants] };
  }
  /** Grants and revokes answer with the current first page of the access list; nothing else on the page reloads. */
  const shared = () => async ({ result, update }: { result: { type: string; data?: Record<string, unknown> }; update: (options: { reset: boolean; invalidateAll: boolean }) => Promise<void> }) => {
    if (result.type === 'success' && result.data?.access) access = result.data.access as AssetAccessList;
    await update({ reset: result.type === 'success', invalidateAll: false });
  };

  /** Chart intents: Open in Query carries the exact SQL and binds; the brush is handled by the view itself. */
  function onaction(intent: ActionIntent) {
    if (intent.name !== 'chart.open_in_query') return { state: 'unavailable' as const, reason: `Dashboards do not offer ${intent.name}` };
    const input = intent.input as { sql: string; params: unknown[] };
    void goto(`${tenant}/query?${new URLSearchParams({ sql: input.sql, params: JSON.stringify(input.params), back: href({}) })}`);
  }

  // Leaving edit mode or a saved revision drops the draft.
  $effect.pre(() => {
    void data.asset?.revision;
    if (!editing) (draft = undefined), (title = undefined);
  });

  let adding = $state('');
  function addChart() {
    const chart = charts.find((each) => each.id === adding);
    if (chart) draft = addPanel(panels, chart);
    adding = '';
  }
  const conflict = $derived(form?.problem?.code === 'WYRD_ANALYTICS_409_REVISION_CONFLICT' ? (form.problem.details as { current_revision?: number } | null)?.current_revision : undefined);

  /** The chart editor's draft and its one preview. */
  let chart = $state({ title: '', type: 'timeseries', sql: '', x: '', y: '', series: '', unit: '', ranged: true });
  let preview = $state<ChartProps | Problem | undefined>();
  let previewing: AbortController | undefined;
  const definition = $derived.by((): ChartDefinition => {
    const ys = chart.y.split(',').map((each) => each.trim()).filter(Boolean);
    const visualization =
      chart.type === 'timeseries'
        ? { type: 'timeseries' as const, x: chart.x.trim(), y: ys, ...(chart.series.trim() ? { series: chart.series.trim() } : {}) }
        : chart.type === 'bar'
          ? { type: 'bar' as const, x: chart.x.trim(), y: ys }
          : chart.type === 'stat'
            ? { type: 'stat' as const, ...(ys[0] ? { y: ys[0] } : {}) }
            : { type: 'table' as const };
    const parameters = chart.ranged ? [{ binding: 'range_start' as const }, { binding: 'range_end' as const }, { binding: 'bucket' as const }] : [];
    return { visualization, ...(chart.unit.trim() ? { unit: chart.unit.trim() } : {}), query: { inline: { sql: chart.sql, ...(parameters.length ? { parameters } : {}) } } } as ChartDefinition;
  });
  async function runPreview() {
    previewing?.abort();
    const controller = (previewing = new AbortController());
    preview = undefined;
    const response = await fetch(`${page.url.pathname.replace(/\/[^/]+$/, '')}/preview`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', accept: 'application/json' },
      body: JSON.stringify({ chart: definition, range }),
      signal: controller.signal
    }).catch(() => undefined);
    if (!response || controller.signal.aborted) return;
    const answer = (await response.json()) as { executed?: { sql: string; params: unknown[] } | null; outcome: Parameters<typeof panelProps>[0]['outcome']; chart?: ChartDefinition | null } | Problem;
    if ('code' in answer) return void (preview = answer);
    preview = panelProps({ id: 'preview', title: chart.title || 'Preview', chart: answer.chart ?? definition, executed: answer.executed as never, outcome: answer.outcome });
  }
</script>

<svelte:head><title>{data.asset?.title ?? 'Dashboard'} · Observe · {data.tenant.name} · Wyrd</title></svelte:head>

{#if data.problem}
  <div class="app-problem" role="alert" data-state={data.problem.status === 403 ? 'unauthorized' : 'error'}>
    <strong>{data.problem.status === 403 ? '⊘' : '✕'} {data.problem.title}</strong>
    <p>{guidance(data.problem)}</p>
    <code>{data.problem.code}</code>
  </div>
{:else if data.asset && data.dashboard}
  {@const summary = data.asset.summary}
  <header class="pagehead">
    <div>
      <h1>{title ?? data.asset.title}</h1>
      <p>
        <span class="mono">r{data.asset.revision}</span> · {#if summary.association}<span class="mono">{summary.association.service_family.name}</span>{:else}Library{/if} · saved {fmtInstant(Date.parse(data.asset.revision_created_at))}
        {#if summary.archived_at}· <Pill tone="off" label="Archived" />{/if}
      </p>
    </div>
    <div class="actions">
      {#if editing}
        <a class="app-control" href={without('edit')}>Discard</a>
        <form
          method="POST"
          action="?/save"
          use:enhance={() =>
            async ({ result, update }) => {
              if (result.type === 'success') {
                draft = undefined;
                await goto(without('edit'), { invalidateAll: true });
              } else await update({ reset: false, invalidateAll: false });
            }}
        >
          <input type="hidden" name="base_revision" value={conflict ?? data.asset.revision} />
          <input type="hidden" name="title" value={title ?? data.asset.title} />
          <input type="hidden" name="definition" value={JSON.stringify({ ...data.dashboard, panels })} />
          <button class="app-control primary lg" type="submit">{conflict ? `Save over r${conflict}` : 'Save'}</button>
        </form>
      {:else}
        {#if summary.access.edit && !summary.archived_at}<a class="app-control lg" href={withParam('edit', '1')}>Edit</a>{/if}
        <a class="app-control lg" href={withParam('drawer', 'duplicate')} data-sveltekit-noscroll>Duplicate</a>
        {#if !summary.archived_at && !summary.association}<form method="POST" action="?/home" use:enhance><button class="app-control lg" type="submit">Show on Home</button></form>{/if}
        {#if summary.access.manage}<a class="app-control lg" href={withParam('drawer', 'share')} data-sveltekit-noscroll>Share</a>{/if}
        {#if summary.access.edit && !summary.archived_at}
          <details class="menu">
            <summary class="app-control" aria-label="More actions for {data.asset.title}">⋯</summary>
            <div class="menu-list">
              <form method="POST" action="?/archive" use:enhance><button type="submit">Archive<span>Charts it places keep working; it cannot be placed anywhere new</span></button></form>
            </div>
          </details>
        {/if}
      {/if}
    </div>
  </header>

  {#if form?.problem}
    <div class="app-problem" role="alert" data-state={form.problem.status === 403 ? 'unauthorized' : 'error'}>
      <strong>{form.problem.status === 403 ? '⊘' : '✕'} {form.problem.title}</strong>
      {#if conflict}
        <p>Revision {conflict} was saved while you edited. Your draft is kept: open r{conflict} in another tab to compare, then save over it, or duplicate this dashboard to keep both.</p>
      {:else}
        <p>{guidance(form.problem)}{form.problem.details && typeof form.problem.details === 'object' && 'field' in form.problem.details ? ` Field: ${String(form.problem.details.field)}.` : ''} Nothing was changed.</p>
      {/if}
      <code>{form.problem.code}</code>
    </div>
  {:else if form?.done}
    <div class="note ok" role="status"><span class="g" aria-hidden="true">✓</span><div class="grow">{form.done}</div></div>
  {/if}

  <div class="toolbar">
    <TimePicker range={picked ?? range} {zone} presets={RANGES} onapply={(chosen) => applyRange(chosen)} />
    <form class="selections" onsubmit={applySelections}>
      <label>Service <input class="app-input mono" name="service" value={selections.service ?? ''} placeholder="any" autocomplete="off" /></label>
      <label>Environment <input class="app-input mono" name="env" value={selections.environment ?? ''} placeholder="any" autocomplete="off" /></label>
      {#each data.dashboard.variables ?? [] as variable (variable.name)}
        <label>
          {variable.name}
          {#if variable.value_type === 'boolean'}
            <select class="app-input" name="var.{variable.name}" value={String(selections.variables?.[variable.name] ?? '')}>
              <option value="">default</option><option value="true">true</option><option value="false">false</option>
            </select>
          {:else}
            <input class="app-input mono" name="var.{variable.name}" inputmode={variable.value_type === 'string' ? 'text' : 'decimal'} value={String(selections.variables?.[variable.name] ?? '')} placeholder={variable.default === undefined || variable.default === null ? variable.value_type : String(variable.default)} autocomplete="off" />
          {/if}
        </label>
      {/each}
      <button class="app-control" type="submit">Apply</button>
    </form>
  </div>

  <div class="work" class:editing>
    <section class="grid" aria-label="Panels">
      {#if data.execution && 'problem' in data.execution}
        <EmptyState state={data.execution.problem.status === 403 ? 'denied' : 'error'} problem={data.execution.problem as Problem} />
      {:else if doc}
        <WyrdView {doc} load={loader} {onaction} onlayout={editing ? (next) => (draft = panels.map((each) => ({ ...each, layout: next.panels.find((placed) => placed.id === each.id)?.layout ?? each.layout }))) : undefined} />
      {:else}
        <EmptyState state="empty" title="No panels yet" detail={summary.access.edit ? 'Edit the dashboard and add a saved chart, or make a new one.' : 'Nobody has placed a chart on this dashboard yet.'} />
      {/if}
    </section>

    {#if editing}
      <aside class="card editor" aria-label="Edit panels">
        <header><h2>Panels</h2><span class="muted small">{panels.length} of 24</span></header>
        <div class="row"><div class="field grow"><label for="dashboard-title">Name</label><input id="dashboard-title" class="app-input" maxlength="200" value={title ?? data.asset.title} oninput={(event) => (title = event.currentTarget.value)} /></div></div>
        {#each panels as placed (placed.id)}
          {@const run = execution?.panels.find((each) => each.id === placed.id)}
          <div class="row">
            <div class="label">
              <b>{placed.title ?? (run ? panelInput(run).title : placed.id)}</b>
              <span class="mono">{'saved' in placed.chart ? `chart r${placed.chart.saved.revision}` : 'inline chart'} · {placed.layout.w}×{placed.layout.h} at {placed.layout.x},{placed.layout.y}</span>
            </div>
            <div class="ctl">
              {#if newer.has(placed.id)}
                <button class="app-control" type="button" onclick={() => (draft = repin(panels, placed.id, newer.get(placed.id)!))}>Update to r{newer.get(placed.id)}</button>
              {/if}
              <button class="app-control" type="button" aria-label="Remove {placed.id}" onclick={() => (draft = panels.filter((each) => each.id !== placed.id))}>Remove</button>
            </div>
          </div>
        {/each}
        <div class="row">
          <div class="field grow">
            <label for="add-chart">Add a saved chart</label>
            <select id="add-chart" class="app-input" bind:value={adding} disabled={panels.length >= 24}>
              <option value="">Choose a chart…</option>
              {#each charts as each (each.id)}<option value={each.id}>{each.title} · r{each.revision}</option>{/each}
            </select>
            <span class="hint">Placed at its current revision; later revisions never change this dashboard until you update the panel.</span>
          </div>
          <div class="ctl"><button class="app-control" type="button" disabled={!adding || panels.length >= 24} onclick={addChart}>Add</button></div>
        </div>
        {#if chartsCursor}<div class="row"><button class="app-control" type="button" onclick={() => readCharts(chartsCursor)}>More charts</button><span class="muted small">{charts.length} charts listed, newest first; more are older.</span></div>{/if}
        <div class="row"><a class="app-control" href={withParam('drawer', 'chart')} data-sveltekit-noscroll><Icon d={ICONS.plus} />New chart</a><span class="muted small">Drag a panel's handle to move it and its corner to resize; arrow keys move, Shift+arrows resize.</span></div>
      </aside>
    {/if}
  </div>

  {#if drawer === 'duplicate'}
    <Overlay kind="drawer" title="Duplicate {data.asset.title}" close={without('drawer')}>
      <form id="duplicate" method="POST" action="?/duplicate">
        <div class="field"><label for="duplicate-title">Name</label><input id="duplicate-title" class="app-input" name="title" required maxlength="200" value="{data.asset.title} copy" /><span class="hint">A private copy of r{data.asset.revision} that you maintain. Its panels keep the same pinned charts.</span></div>
      </form>
      {#snippet footer()}
        <a class="app-control" href={without('drawer')}>Cancel</a>
        <button class="app-control primary" type="submit" form="duplicate">Duplicate</button>
      {/snippet}
    </Overlay>
  {/if}

  {#if drawer === 'share' && summary.access.manage}
    <Overlay kind="drawer" title="Share {data.asset.title}" close={without('drawer')}>
      {#if access && 'code' in access}
        <EmptyState state={access.status === 403 ? "denied" : "error"} problem={access} />
      {:else if access}
        <p class="muted">Sharing grants the dashboard's definition only. Each viewer still reads every panel with their own data access.</p>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
        <div class="tablewrap" role="region" aria-label="Grants" tabindex="0">
          <table>
            <thead><tr><th>Account or group</th><th>Access</th><th class="right"><span class="sr-only">Actions</span></th></tr></thead>
            <tbody>
              <tr><td class="mono">{access.maintainer}</td><td>Maintainer</td><td></td></tr>
              {#each access.grants as grant (grant.binding_id)}
                <tr>
                  <td class="mono">{'principal' in grant.subject ? `${grant.subject.principal.kind} ${grant.subject.principal.id}` : `group ${grant.subject.group.id}`}</td>
                  <td>{grant.level}</td>
                  <td class="right"><form method="POST" action="?/revoke" use:enhance={shared}><input type="hidden" name="binding_id" value={grant.binding_id} /><button class="app-control" type="submit">Revoke</button></form></td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
        {#if access.next_cursor}{@const cursor = access.next_cursor}<p><button class="app-control" type="button" onclick={() => moreGrants(cursor)}>More grants</button></p>{/if}
        <form id="grant" method="POST" action="?/grant" use:enhance={shared}>
          <div class="field">
            <label for="grant-kind">Share with</label>
            <select id="grant-kind" class="app-input" name="kind"><option value="user">User</option><option value="service">Service account</option><option value="group">Group</option></select>
          </div>
          <div class="field"><label for="grant-subject">Account or group id</label><input id="grant-subject" class="app-input mono" name="subject" required autocomplete="off" /><span class="hint">From Settings → People, Service accounts or Roles.</span></div>
          <div class="field">
            <label for="grant-level">Access</label>
            <select id="grant-level" class="app-input" name="level"><option value="read">Read</option><option value="edit">Edit</option><option value="manage">Manage</option></select>
          </div>
          <label class="check"><input type="checkbox" name="include_dependencies" /> Also share the private charts it places with read access</label>
        </form>
      {/if}
      {#snippet footer()}
        <a class="app-control" href={without('drawer')}>Close</a>
        {#if access && !('code' in access)}<button class="app-control primary" type="submit" form="grant">Share</button>{/if}
      {/snippet}
    </Overlay>
  {/if}

  {#if drawer === 'chart' && editing}
    <Overlay kind="drawer" title="New chart" close={without('drawer')}>
      <form
        id="chart"
        method="POST"
        action="?/chart"
        use:enhance={() =>
          async ({ result, update }) => {
            if (result.type === 'success' && result.data?.chart) {
              const saved = result.data.chart as { id: string; revision: number };
              draft = addPanel(panels, saved);
              await goto(without('drawer'), { noScroll: true, keepFocus: true, invalidateAll: false });
            } else await update({ reset: false, invalidateAll: false });
          }}
      >
        <div class="field"><label for="chart-title">Name</label><input id="chart-title" class="app-input" name="title" required maxlength="200" bind:value={chart.title} /></div>
        <div class="field">
          <label for="chart-type">Type</label>
          <select id="chart-type" class="app-input" bind:value={chart.type}><option value="timeseries">Time series</option><option value="bar">Bar</option><option value="stat">Stat</option><option value="table">Table</option></select>
        </div>
        <div class="field"><label for="chart-sql">SQL</label><textarea id="chart-sql" class="app-input mono sql" rows="6" required bind:value={chart.sql} placeholder="SELECT date_bin(CAST($3 AS INTERVAL), time) AS t, COUNT(*) AS n FROM …"></textarea></div>
        <label class="check"><input type="checkbox" bind:checked={chart.ranged} /> Bind $1 range start, $2 range end and $3 bucket</label>
        {#if chart.type === 'timeseries' || chart.type === 'bar'}
          <div class="field"><label for="chart-x">x column</label><input id="chart-x" class="app-input mono" bind:value={chart.x} required /></div>
        {/if}
        {#if chart.type !== 'table'}
          <div class="field"><label for="chart-y">y {chart.type === 'stat' ? 'column' : 'columns, comma-separated'}</label><input id="chart-y" class="app-input mono" bind:value={chart.y} required={chart.type !== 'stat'} /></div>
        {/if}
        {#if chart.type === 'timeseries'}
          <div class="field"><label for="chart-series">Series column</label><input id="chart-series" class="app-input mono" bind:value={chart.series} /></div>
        {/if}
        <div class="field"><label for="chart-unit">Unit</label><input id="chart-unit" class="app-input" bind:value={chart.unit} placeholder="ms, requests" /></div>
        <input type="hidden" name="chart" value={JSON.stringify(definition)} />
      </form>
      <div class="preview">
        <button class="app-control" type="button" disabled={!chart.sql.trim()} onclick={runPreview}>Preview</button>
        {#if preview && 'code' in preview}
          <EmptyState state="error" problem={preview} />
        {:else if preview}
          <Chart {...preview} />
        {/if}
      </div>
      {#snippet footer()}
        <a class="app-control" href={without('drawer')}>Cancel</a>
        <button class="app-control primary" type="submit" form="chart">Save chart and place it</button>
      {/snippet}
    </Overlay>
  {/if}
{/if}

<style>
  .toolbar {
    gap: 12px;
  }
  .selections {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 12px;
  }
  .selections label {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .selections .app-input {
    width: 140px;
    margin: 0;
  }
  .work {
    display: grid;
    gap: 16px;
  }
  /*
   * The editor sits beside the grid only while the grid keeps the 720px the
   * view needs to stay editable; narrower, it wraps below at full width.
   */
  .work.editing {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
  }
  .work.editing > .grid {
    flex: 999 1 720px;
    min-width: 0;
  }
  .work.editing > .editor {
    flex: 1 0 340px;
  }
  .editor .row {
    flex-wrap: wrap;
    gap: 8px 12px;
  }
  .grow {
    flex: 1;
    min-width: 0;
  }
  .small {
    font-size: 12px;
  }
  .check {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
  }
  .sql {
    height: auto;
    min-height: 120px;
    padding: 8px;
    resize: vertical;
  }
  .preview {
    display: grid;
    gap: 12px;
    margin-top: 16px;
  }
  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip: rect(0 0 0 0);
  }
  :global(.drawer) form {
    display: grid;
    gap: 14px;
  }
</style>
