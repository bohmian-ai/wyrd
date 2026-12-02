<!--
  The Query workbench: the schema browser and examples beside the SQL panel,
  and Results, Chart, Details and Profile over the one bounded result a Run
  returned. Opening the page never runs SQL. Run sends the SQL once, bounded
  by Limit and profiled; switching views, examples, range or limit reads
  nothing, and the Profile view shows that same run's profile. A profile
  named in the URL is reopened from history without running anything.
-->
<script lang="ts">
  import { untrack } from 'svelte';
  import { enhance, deserialize } from '$app/forms';
  import { replaceState } from '$app/navigation';
  import { EmptyState, RecordTable, type Problem, type QueryParam, type QueryResult } from 'wyrd-ai-ui';
  import { rowsCsv, wyrdProblem } from 'wyrd-ai-ui/loaders';
  import TimePicker, { type PickedRange, type Zone } from '$lib/TimePicker.svelte';
  import {
    EXAMPLES,
    LIMITS,
    PRESETS,
    bindCount,
    describedColumns,
    namespaces,
    queriedTable,
    shownPage,
    rangeBinds,
    writeQuery,
    type ChartSettings,
    type DescribedColumns,
    type Example,
    type QueryState,
    type QueryView,
    type Reopened,
    type Workbench
  } from '$lib/query-host';
  import type { TableListing } from 'wyrd-ai-ui/loaders';
  import type { AnalyticsExecution } from 'wyrd-ai';
  import ChartBuilder from './ChartBuilder.svelte';
  import ProfileView from './ProfileView.svelte';
  import SchemaBrowser from './SchemaBrowser.svelte';
  import SqlEditor from './SqlEditor.svelte';

  type BindType = 'string' | 'number' | 'boolean' | 'null';
  /** The Service population the server resolved for a scoped Run. */
  type Population = NonNullable<NonNullable<AnalyticsExecution['executed']>['population']>;
  /** What a scoped Run kept, as the server reports it: a Service family by name, or one exact version and its components. */
  const populated = (population: Population) =>
    population.mode === 'family'
      ? `service_name = ${population.service_name} · every version`
      : `${population.service.name}@${population.service.version} · ${population.component_uids.length} declared component${population.component_uids.length === 1 ? '' : 's'}`;

  /** What the last Run answered: its request and result, or its refusal. */
  type Ran = {
    run?: { sql: string; params: readonly QueryParam[]; limit: number };
    result?: QueryResult;
    problem?: Problem;
    /** The Service population a scoped Run kept, as the server resolved it. */
    population?: Population | null;
  } | null | undefined;

  /** What a Save answered: the saved asset at its new revision, or its refusal. */
  type Saved = { id: string; kind: 'query' | 'chart'; revision: number; title: string };

  let { data, form }: { data: Workbench & { state: QueryState; saved?: Reopened | { problem: Problem } }; form: Ran } = $props();

  const TABS: readonly [QueryView, string][] = [
    ['table', 'Results'],
    ['chart', 'Chart'],
    ['details', 'Details'],
    ['profile', 'Profile']
  ];
  const SOURCE: Record<string, string> = { iceberg: 'published Iceberg snapshot', hot_sealed: 'sealed, not yet published', live_tail: 'live rows from online Scribes' };

  // The working state starts from the URL and changes in the page; the URL follows it.
  let sql = $derived(data.state.sql);
  let example = $derived<Example | undefined>(data.state.example);
  let binds = $derived<QueryParam[]>([...data.state.params]);
  let ranged = $derived(data.state.ranged);
  let range = $derived<PickedRange>(data.state.range);
  let zone = $state<Zone>('utc');
  let limit = $derived<number>(data.state.limit);
  let view = $derived<QueryView>(data.state.view);
  let request = $derived(data.state.request);
  let schemaOpen = $state(false);
  /** Whether a wide screen hides the schema sidebar so SQL and results take the full width. */
  let schemaHidden = $state(false);

  /** Binds as many as the SQL references, missing ones null. */
  const shownBinds = $derived(Array.from({ length: bindCount(sql) }, (_, at) => binds[at] ?? null));

  function sync() {
    const state: QueryState = { sql, example, params: shownBinds, ranged, range, limit: limit as QueryState['limit'], view, request, back: data.state.back, service: data.state.service, asset: savedAs?.id };
    try {
      replaceState(`?${writeQuery(state)}`, {});
    } catch {
      // Before the router starts the URL catches up on the next change.
    }
  }
  const href = (state: Partial<QueryState>) =>
    `?${writeQuery({ sql, example, params: shownBinds, ranged, range, limit: limit as QueryState['limit'], view, request, back: data.state.back, service: data.state.service, asset: savedAs?.id, ...state })}`;

  function pickExample(event: MouseEvent, next: Example) {
    event.preventDefault();
    example = next;
    sql = next.sql;
    binds = rangeBinds(next.sql, [], range);
    ranged = true;
    types = [];
    chart = undefined;
    describeQueried();
    sync();
  }
  function pickView(event: MouseEvent, next: QueryView) {
    event.preventDefault();
    view = next;
    sync();
  }
  function applyRange(next: PickedRange, nextZone: Zone) {
    range = next;
    zone = nextZone;
    binds = rangeBinds(sql, ranged ? [] : binds, next).map((value, at) => (ranged || at < 2 ? value : (binds[at] ?? value)));
    ranged = true;
    sync();
  }
  /** Each bind's chosen type: its value's, until the reader picks another; an emptied number stays a number. */
  let types = $state<BindType[]>([]);
  const typeOf = (value: QueryParam): BindType => (value === null ? 'null' : typeof value === 'number' ? 'number' : typeof value === 'boolean' ? 'boolean' : 'string');
  const shownTypes = $derived(shownBinds.map((value, at) => (value === null && types[at] ? types[at] : typeOf(value))));
  /** `text` as a `type` bind: a number from its digits (empty is null), a boolean from `true`, null for null. */
  const typed = (text: string, type: BindType): QueryParam =>
    type === 'string' ? text : type === 'number' ? (text.trim() === '' || !Number.isFinite(Number(text)) ? null : Number(text)) : type === 'boolean' ? text === 'true' : null;
  /** One bind edited, as text or as a new type; the URL follows without reading anything. */
  function editBind(at: number, text: string, type = shownTypes[at]) {
    types = shownTypes.map((each, index) => (index === at ? type : each));
    binds = shownBinds.map((each, index) => (index === at ? typed(text, type) : each));
    ranged = false;
    sync();
  }
  function editSql(next: string) {
    sql = next;
    sync();
  }

  // Described tables by key: the page load's, then each one the reader opens, read once.
  let described = $state<Record<string, DescribedColumns | Problem | 'loading'>>({});
  $effect.pre(() => {
    if (data.described && !described[data.described.key])
      described[data.described.key] = data.described.result.ok ? describedColumns(data.described.result.value) : data.described.result.problem;
  });
  async function describe(namespace: string, name: string) {
    const key = `${namespace}.${name}`;
    if (described[key]) return;
    described[key] = 'loading';
    const body = new FormData();
    body.set('namespace', namespace);
    body.set('name', name);
    try {
      const answer = deserialize(await (await fetch('?/describe', { method: 'POST', body, headers: { accept: 'application/json', 'x-sveltekit-action': 'true' } })).text());
      const value = (answer.type === 'success' || answer.type === 'failure' ? answer.data : undefined) as { described?: unknown; problem?: Problem } | undefined;
      described[key] = value?.problem ?? (value?.described ? describedColumns(value.described as never) : wyrdProblem('upstream', `${key} could not be described`));
    } catch {
      delete described[key];
    }
  }
  // The schema browser's tables: the opening page, then each searched or next page read on request.
  type Listing = { prefix: string; tables: TableListing['tables']; more: boolean; problem?: Problem };
  const opening = (tables: Workbench['tables']): Listing => (tables.ok ? { prefix: '', ...shownPage(tables.value) } : { prefix: '', tables: [], more: false, problem: tables.problem });
  let listing = $state<Listing>(untrack(() => opening(data.tables)));
  $effect.pre(() => {
    listing = opening(data.tables);
  });
  /** Read one page of tables: the first whose `namespace.table` starts with `prefix`, or the one after those listed. */
  async function readTables(prefix: string, after = '') {
    const body = new FormData();
    body.set('prefix', prefix);
    body.set('after', after);
    try {
      const answer = deserialize(await (await fetch('?/tables', { method: 'POST', body, headers: { accept: 'application/json', 'x-sveltekit-action': 'true' } })).text());
      const value = (answer.type === 'success' || answer.type === 'failure' ? answer.data : undefined) as { tables?: TableListing; problem?: Problem } | undefined;
      if (!value?.tables) {
        listing = { prefix, tables: [], more: false, problem: value?.problem ?? wyrdProblem('upstream', 'the tables could not be listed') };
        return;
      }
      const page = shownPage(value.tables);
      listing = { prefix, tables: after ? [...listing.tables, ...page.tables] : page.tables, more: page.more };
    } catch {
      // A navigation away cancelled the read; the listing stays as it was.
    }
  }
  const searchTables = (text: string) => void readTables(text && !text.startsWith('bifrost.') ? `bifrost.${text}` : text);
  const moreTables = () => {
    const last = listing.tables.at(-1);
    if (last) void readTables(listing.prefix, `${last.namespace}.${last.name}`);
  };
  function describeQueried() {
    const table = queriedTable(sql);
    if (table) void describe(table.namespace, table.name);
  }
  const queried = $derived.by(() => {
    const table = queriedTable(sql);
    return table ? `${table.namespace}.${table.name}` : undefined;
  });

  // The chart settings of the current result, kept across views; a new run or example starts them again.
  // A reopened chart's settings are where each run's chart starts.
  const reopenedAs = $derived(data.saved && !('problem' in data.saved) ? data.saved : undefined);
  // svelte-ignore state_referenced_locally: the page opens with the saved chart; Save keeps it current
  let chart = $state<ChartSettings | undefined>(reopenedAs?.chart);

  // Save: the asset this work was reopened from or last saved as.
  // svelte-ignore state_referenced_locally: the asset the page opened with; Save replaces it
  let savedAs = $state<Saved | undefined>(reopenedAs && { id: reopenedAs.id, kind: reopenedAs.kind, revision: reopenedAs.revision, title: reopenedAs.title });
  // svelte-ignore state_referenced_locally: the chart the page opened with; Save chart replaces it
  let savedChart = $state<ChartSettings | undefined>(reopenedAs?.chart);
  let saveOpen = $state(false);
  // svelte-ignore state_referenced_locally: the title the page opened with; the reader edits it
  let saveTitle = $state(reopenedAs?.title ?? '');
  let saveProblem = $state<Problem>();
  let saving = $state(false);

  // Run and cancel.
  let runner = $state<HTMLFormElement>();
  let running = $state<AbortController | undefined>();
  let cancelled = $state(false);
  const result = $derived(cancelled ? undefined : form?.result);
  const problem = $derived(cancelled ? undefined : form?.problem);
  const ranRun = $derived(form?.run);
  const runParams = $derived(JSON.stringify(ranged && 'last' in range ? rangeBinds(sql, shownBinds, range) : shownBinds));
  function run() {
    if (!running) runner?.requestSubmit();
  }
  function cancel() {
    cancelled = true;
    running?.abort();
    running = undefined;
  }

  // The run's own profile, or the one the URL reopened.
  const ranProfile = $derived(result?.terminal.profile ?? undefined);
  const history = $derived(ranProfile ? undefined : data.history);

  const terminal = $derived(result?.terminal);
  const tone = $derived(terminal?.outcome === 'success' ? 'ok' : terminal?.outcome === 'degraded' ? 'warn' : 'bad');
  const csvHref = $derived(result ? `data:text/csv;charset=utf-8,${encodeURIComponent(rowsCsv(result, result.columns.map((column) => column.name)))}` : undefined);
  const copy = () => navigator.clipboard?.writeText(sql);
  const title = $derived(example && sql === example.sql ? example.title : 'Authored SQL');
  const count = (n: number) => n.toLocaleString('en-US');
  const stateOf = (problem: Problem) => (problem.status === 401 || problem.status === 403 ? 'denied' : 'error');
  const MISSING = 'WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND';
</script>

<div class="ws" class:wide={schemaHidden}>
  <!-- Below 900px the schema browser and examples fold behind this control so SQL and results get the full width. -->
  <button class="schema-toggle" type="button" aria-expanded={schemaOpen} aria-controls="query-schema" onclick={() => (schemaOpen = !schemaOpen)}>
    <span class="car" aria-hidden="true">{schemaOpen ? '▾' : '▸'}</span>Schema and examples<span class="vs">bifrost · {title}</span>
  </button>
  <aside id="query-schema" class="schema" class:closed={!schemaOpen} class:hidden={schemaHidden} aria-label="Schema browser">
    <SchemaBrowser
      namespaces={namespaces(listing.tables)}
      problem={listing.problem}
      more={listing.more}
      {described}
      {queried}
      ondescribe={describe}
      onsearch={searchTables}
      onmore={moreTables}
    />
    <div class="side-h bt"><span class="h">Examples</span></div>
    <nav class="examples" aria-label="Example queries">
      {#each EXAMPLES as each (each.id)}
        {@const on = example?.id === each.id && sql === each.sql}
        <a class:on aria-current={on ? 'true' : undefined} href={href({ example: each, sql: each.sql, ranged: true, request: undefined })} onclick={(event) => pickExample(event, each)}><b>{each.title}</b><span class="vs">{each.tables}</span></a>
      {/each}
    </nav>
  </aside>

  <section class="work" aria-label="Query">
    <header class="head">
      <button class="btn rail" type="button" aria-expanded={!schemaHidden} aria-controls="query-schema" aria-label="Schema and examples" title={schemaHidden ? 'Show schema and examples' : 'Hide schema and examples'} onclick={() => (schemaHidden = !schemaHidden)}
        ><span aria-hidden="true">{schemaHidden ? '»' : '«'}</span></button
      >
      <h1>Query</h1>
      <span class="name">{title}</span>
      {#if data.state.back}<a class="back" href={data.state.back}>← Back</a>{/if}
      <span class="grow"></span>
      <TimePicker {range} {zone} presets={PRESETS} onapply={applyRange} />
      <label class="btn sel">
        Limit
        <select bind:value={limit} aria-label="Row limit (max_rows)" onchange={sync}>
          {#each LIMITS as each (each)}<option value={each}>{count(each)}</option>{/each}
        </select>
      </label>
      <button class="btn" type="button" onclick={copy}>⧉ Copy SQL</button>
      <button class="btn" type="button" aria-expanded={saveOpen} aria-controls="query-save" onclick={() => (saveOpen = !saveOpen)}>Save</button>
      {#if running}
        <button class="btn" type="button" onclick={cancel}>■ Cancel</button>
        <button class="btn primary" type="button" disabled>Running…</button>
      {:else}
        <button class="btn primary" type="submit" form="query-run">▶ Run <kbd>⌘↵</kbd></button>
      {/if}
    </header>

    {#if data.saved && 'problem' in data.saved}
      <p class="saveline mono" role="alert">The saved query could not be opened: {data.saved.problem.code}</p>
    {/if}
    {#if saveOpen}
      <form
        id="query-save"
        class="saveline"
        method="POST"
        action="?/save"
        aria-label="Save"
        use:enhance={({ formData }) => {
          saving = true;
          saveProblem = undefined;
          const kind = formData.get('kind');
          return async ({ result: answer }) => {
            saving = false;
            const value = (answer.type === 'success' || answer.type === 'failure' ? answer.data : undefined) as { saved?: Saved; problem?: Problem } | undefined;
            if (answer.type === 'success' && value?.saved) {
              savedAs = value.saved;
              if (kind === 'chart') savedChart = chart;
              sync();
            } else saveProblem = value?.problem ?? wyrdProblem('upstream', 'The save was not answered');
          };
        }}
      >
        <label>Title <input name="title" bind:value={saveTitle} required maxlength="200" /></label>
        <input type="hidden" name="sql" value={sql} />
        <input type="hidden" name="params" value={JSON.stringify(shownBinds)} />
        <input type="hidden" name="ranged" value={String(ranged)} />
        <input type="hidden" name="limit" value={limit} />
        {#if chart}<input type="hidden" name="chart" value={JSON.stringify(chart)} />{/if}
        {#if savedAs}
          <input type="hidden" name="asset" value={savedAs.id} />
          <input type="hidden" name="asset_kind" value={savedAs.kind} />
          <input type="hidden" name="base_revision" value={savedAs.revision} />
        {/if}
        <button class="btn sm" name="kind" value="query" disabled={saving}>{savedAs?.kind === 'query' ? 'Save query revision' : 'Save query'}</button>
        <button class="btn sm" name="kind" value="chart" disabled={saving || !chart} title={chart ? undefined : 'Run the query and open Chart first'}
          >{savedAs?.kind === 'chart' ? 'Save chart revision' : 'Save chart'}</button
        >
        {#if saveProblem}
          <span class="mono" role="alert">{saveProblem.code}{saveProblem.status === 409 ? ': saved by someone else since you opened it; your draft is kept' : ''}</span>
        {:else if savedAs}
          <span class="vs" role="status">Saved {savedAs.title} · {savedAs.kind} revision {savedAs.revision}</span>
        {/if}
      </form>
    {/if}

    <form
      id="query-run"
      method="POST"
      action="?/run"
      bind:this={runner}
      use:enhance={({ controller }) => {
        running = controller;
        cancelled = false;
        return async ({ result: answer, update }) => {
          running = undefined;
          chart = savedAs?.kind === 'chart' ? savedChart : undefined;
          await update({ reset: false, invalidateAll: false });
          if (answer.type === 'success') {
            const id = (answer.data as Ran)?.result?.terminal.profile?.request_id;
            request = id ?? undefined;
            sync();
          }
        };
      }}
    >
      <input type="hidden" name="sql" value={sql} />
      <input type="hidden" name="params" value={runParams} />
      <input type="hidden" name="limit" value={limit} />
      {#if data.state.service}<input type="hidden" name="service_name" value={data.state.service} />{/if}
    </form>

    <div class="body">
      <section class="panel sqlp" aria-label="SQL">
        <div class="ph">
          <span class="h">SQL</span>
          <span class="vs">one read-only SELECT · server deadline 2 h</span>
        </div>
        <SqlEditor bind:value={() => sql, editSql} onrun={run} />
        {#if shownBinds.length}
          <div class="binds mono" role="group" aria-label="Bind values">
            {#each shownBinds as value, at (at)}
              {@const type = shownTypes[at]}
              <span class="bind"
                ><b>${at + 1}</b>{#if type === 'boolean'}<select class="mono" aria-label="Bind ${at + 1}" value={String(value)} onchange={(event) => editBind(at, event.currentTarget.value)}
                    ><option value="true">true</option><option value="false">false</option></select
                  >{:else}<input
                    class="mono"
                    type={type === 'number' ? 'number' : 'text'}
                    value={value === null ? '' : String(value)}
                    placeholder="NULL"
                    disabled={type === 'null'}
                    size={Math.max(4, String(value ?? '').length)}
                    aria-label="Bind ${at + 1}"
                    oninput={(event) => editBind(at, event.currentTarget.value)}
                  />{/if}<select
                  class="mono type"
                  aria-label="Bind ${at + 1} type"
                  value={type}
                  onchange={(event) => editBind(at, value === null ? '' : String(value), event.currentTarget.value as BindType)}
                  >{#each ['string', 'number', 'boolean', 'null'] as each (each)}<option value={each}>{each}</option>{/each}</select
                ></span
              >
            {/each}
            {#if ranged}<span class="vs">$1 and $2 bind the time range{bindCount(sql) >= 3 ? ', $3 its bucket' : ''}</span>{/if}
          </div>
        {/if}
        {#if data.state.service}
          <p class="vs population" aria-label="Population">
            Every scan keeps only rows recorded under the Service <span class="mono">{data.state.service}</span>, in every version: rows whose service_name is that name. Your own access to each table still applies.
            {#if form?.population}<span role="status">{populated(form.population)}</span>{/if}
          </p>
        {/if}
      </section>

      <section class="results" aria-label="Results">
        <div class="rbar">
          <nav class="tabs" aria-label="Result views">
            {#each TABS as [each, label] (each)}
              <a class="tab" href={href({ view: each })} aria-current={view === each ? 'page' : undefined} onclick={(event) => pickView(event, each)}>{label}</a>
            {/each}
            <span class="tab off" aria-disabled="true" title="Query history is not available yet">History</span>
          </nav>
          {#if running}
            <span class="status mono" role="status">Running · max_rows {count(limit)}</span>
          {:else if cancelled}
            <span class="status mono" role="status">Cancelled; no result was kept.</span>
          {:else if terminal}
            <span class="status mono" role="status"
              ><span class={tone}>{tone === 'ok' ? '✓' : tone === 'warn' ? '△' : '✕'} {terminal.outcome}</span> · {count(terminal.row_count)} rows · {terminal.query_class} · max_rows {count(ranRun?.limit ?? limit)}</span
            >
            <a class="btn sm" href={csvHref} download="query.csv">↧ CSV</a>
          {:else if problem}
            <span class="status mono" role="status"><span class="bad">✕ {problem.code}</span></span>
          {/if}
        </div>

        {#if view === 'profile'}
          {#if ranProfile}
            <ProfileView profile={ranProfile} />
          {:else if history?.ok}
            <ProfileView profile={history.value.profile} recordedAt={history.value.recorded_at} />
          {:else if history && history.problem.code === MISSING}
            <EmptyState state="empty" title="No profile is retained for this request: it was not recorded, or it is past retention." detail={history.problem.code} />
          {:else if history}
            <EmptyState state={stateOf(history.problem)} problem={history.problem} />
          {:else if problem}
            <EmptyState state="empty" title="The run returned no profile: it failed before its terminal." detail={problem.code} />
          {:else if running}
            <EmptyState state="loading" title="Running; the profile follows the run's terminal." />
          {:else}
            <EmptyState state="empty" title="Run the query to profile it." />
          {/if}
        {:else if running}
          <EmptyState state="loading" title="Running the query" />
        {:else if cancelled}
          <EmptyState state="empty" title="Cancelled; no result was kept." />
        {:else if problem}
          <EmptyState state={stateOf(problem)} {problem} />
        {:else if !result}
          <EmptyState state="empty" title="Run the query to see its rows." />
        {:else if view === 'chart'}
          <ChartBuilder sql={ranRun?.sql ?? sql} params={ranRun?.params ?? shownBinds} {result} start={example?.chart} title={example?.title} bind:chart />
        {:else if view === 'details'}
          <div class="details">
            <section class="panel" aria-label="Terminal frame">
              <div class="ph"><span class="h">Terminal</span><span class={tone}>{tone === 'ok' ? '✓' : tone === 'warn' ? '△' : '✕'} {result.terminal.outcome}</span></div>
              <dl class="kv pb">
                <dt>outcome</dt><dd>{result.terminal.outcome}</dd>
                <dt>query_class</dt><dd>{result.terminal.query_class}</dd>
                <dt>row_count</dt><dd>{result.terminal.row_count}</dd>
                <dt>warnings</dt><dd>{result.terminal.warnings.length ? result.terminal.warnings.join(', ') : 'none'}</dd>
              </dl>
              <div class="ph bt"><span class="h">source_completion</span></div>
              <table>
                <tbody>
                  {#each result.terminal.source_completion ?? [] as source (source.source)}
                    <tr>
                      <td>{source.source} <span class="sub">{SOURCE[source.source] ?? ''}</span></td>
                      <td class="right">{#if source.outcome === 'complete'}<span class="ok">✓ complete</span>{:else}<span class="bad">✕ unavailable</span>{/if}</td>
                    </tr>
                  {/each}
                </tbody>
              </table>
            </section>
            <section class="panel" aria-label="Request">
              <div class="ph"><span class="h">Request</span><span class="vs">bifrost.query</span></div>
              <dl class="kv pb">
                {#each ranRun?.params ?? [] as value, at (at)}<dt>${at + 1}</dt><dd>{JSON.stringify(value)}</dd>{/each}
                <dt>deadline_ms</dt><dd>unset · server default 2 h</dd>
                <dt>max_rows</dt><dd>{count(ranRun?.limit ?? limit)}</dd>
                <dt>max_bytes</dt><dd>unset</dd>
                <dt>profile</dt><dd>true</dd>
              </dl>
              <div class="ph bt"><span class="h">Same read from the CLI</span></div>
              <pre class="code">wyrd query --file query.sql --format jsonl</pre>
            </section>
            <section class="panel" aria-label="Columns">
              <div class="ph"><span class="h">Columns</span><span class="vs">{result.columns.length} · engine order</span></div>
              <table>
                <tbody>
                  <tr><th>name</th><th>data_type</th><th>nullable</th></tr>
                  {#each result.columns as column, at (at)}<tr><td>{column.name}</td><td>{column.data_type}</td><td>{column.nullable ? 'yes' : 'no'}</td></tr>{/each}
                </tbody>
              </table>
            </section>
          </div>
        {:else}
          <RecordTable
            input={{ sql: ranRun?.sql ?? sql }}
            result={result.rows.length ? { state: 'populated', data: { rows: result } } : { state: 'empty', data: { rows: result }, reason: 'The SQL returned no rows.' }}
          />
        {/if}
      </section>
    </div>
  </section>
</div>

<style>
  .ws {
    display: grid;
    grid-template-columns: 296px minmax(0, 1fr);
    min-height: 100vh;
  }
  .schema {
    position: sticky;
    top: 0;
    display: flex;
    flex-direction: column;
    height: 100vh;
    border-right: 1px solid var(--border);
    background: var(--nav-surface);
  }
  .side-h {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 10px 14px;
    border-bottom: 1px solid var(--border);
  }
  .bt {
    border-top: 1px solid var(--border);
  }
  .examples {
    display: flex;
    flex-direction: column;
    max-height: 34%;
    overflow: auto;
  }
  .examples a {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 8px 14px;
    border-bottom: 1px solid var(--border-soft);
    color: var(--text);
    font: 13px var(--font-sans);
    text-decoration: none;
  }
  .examples a b {
    font-weight: 600;
    font-size: 12.5px;
  }
  .examples a:hover {
    background: var(--surface-hover);
  }
  .examples a.on {
    background: var(--declare-soft);
    box-shadow: inset 2px 0 0 var(--declare);
  }
  .work {
    min-width: 0;
  }
  .head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    padding: 14px 24px;
    border-bottom: 1px solid var(--border);
  }
  .head h1 {
    margin: 0 8px 0 0;
    font: 600 20px var(--font-sans);
  }
  .name {
    color: var(--muted);
    font: 13px var(--font-sans);
  }
  .back {
    color: var(--declare);
    font: 13px var(--font-sans);
    text-decoration: none;
  }
  .grow {
    flex: 1;
  }
  .saveline {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    margin: 0;
    padding: 8px 24px;
    border-bottom: 1px solid var(--border);
    font: 12px var(--font-sans);
  }
  .saveline label {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .saveline input {
    min-width: 0;
    height: 28px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
    color: var(--text);
    font: inherit;
  }
  .btn {
    height: 34px;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    padding: 0 12px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--r);
    color: var(--text);
    font: 13px var(--font-sans);
    cursor: pointer;
    white-space: nowrap;
    text-decoration: none;
  }
  .btn:hover {
    background: var(--surface-hover);
  }
  .btn.primary {
    background: var(--declare);
    border-color: var(--declare);
    color: var(--declare-ink);
    font-weight: 600;
  }
  .btn:disabled {
    cursor: progress;
    opacity: 0.8;
  }
  .btn kbd {
    opacity: 0.7;
    font: 11px var(--font-mono);
  }
  .btn.sm {
    height: 28px;
    padding: 0 10px;
    font-size: 12px;
  }
  .sel select {
    border: 0;
    background: none;
    color: var(--text);
    font: inherit;
  }
  .body {
    display: flex;
    flex-direction: column;
    gap: 16px;
    padding: 20px 24px 32px;
  }
  .panel {
    min-width: 0;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--r);
  }
  .ph {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 12px;
    justify-content: space-between;
    align-items: center;
    padding: 10px 16px;
    border-bottom: 1px solid var(--border);
  }
  .pb {
    padding: 14px 16px;
  }
  .h {
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--muted);
  }
  .vs {
    font: 11px var(--font-mono);
    color: var(--muted);
  }
  .sub {
    color: var(--muted);
    font-size: 11px;
  }
  .mono {
    font-family: var(--font-mono);
  }
  .ok,
  .warn,
  .bad {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 1px 7px;
    border: 1px solid var(--ok);
    color: var(--ok);
    font: 11px var(--font-mono);
    border-radius: var(--r);
    white-space: nowrap;
  }
  .warn {
    border-color: var(--warn);
    color: var(--warn);
  }
  .bad {
    border-color: var(--danger);
    color: var(--danger);
  }
  .population {
    margin: 0;
    padding: 8px 12px;
    overflow-wrap: anywhere;
  }
  .binds {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 16px;
    align-items: center;
    padding: 8px 16px;
    border-top: 1px solid var(--border-soft);
    font-size: 11.5px;
  }
  .binds .bind {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    max-width: 100%;
  }
  .binds .bind input {
    min-width: 0;
  }
  .binds b {
    color: var(--declare);
    font-weight: 400;
    margin-right: 4px;
  }
  .binds input,
  .binds select {
    max-width: 100%;
    padding: 0 2px;
    border: 0;
    border-bottom: 1px dashed var(--border);
    background: none;
    color: var(--text);
    font: inherit;
  }
  .binds .type {
    color: var(--text-muted);
  }
  .binds input:focus,
  .binds select:focus {
    outline: none;
    border-bottom: 1px solid var(--declare);
  }
  .binds .vs {
    margin-left: auto;
  }
  .rbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 12px;
    margin-bottom: 12px;
    border-bottom: 1px solid var(--border);
  }
  .tabs {
    display: flex;
    flex-wrap: wrap;
  }
  .tab {
    padding: 10px 2px;
    margin-right: 22px;
    color: var(--muted);
    font: 13px var(--font-sans);
    text-decoration: none;
  }
  .tab[aria-current] {
    color: var(--text);
    box-shadow: inset 0 -2px 0 var(--declare);
  }
  .tab.off {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .status {
    margin-left: auto;
    font-size: 11.5px;
    color: var(--muted);
  }
  .kv {
    display: grid;
    grid-template-columns: 120px minmax(0, 1fr);
    gap: 8px 12px;
    margin: 0;
    font: 12px var(--font-mono);
  }
  .kv dt {
    color: var(--muted);
  }
  .kv dd {
    margin: 0;
    color: var(--text);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .details {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
    gap: 16px;
    align-items: start;
  }
  /* A long data_type widens the Columns table past a phone; it scrolls inside its panel. */
  .details > .panel {
    overflow-x: auto;
  }
  .details table {
    width: 100%;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  .details th {
    text-align: left;
    font-weight: 400;
    color: var(--muted);
    font-size: 11px;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    padding: 8px 16px;
    border-bottom: 1px solid var(--border);
  }
  .details td {
    padding: 9px 16px;
    border-bottom: 1px solid var(--border-soft);
    color: var(--text);
  }
  .details tr:last-child td {
    border-bottom: 0;
  }
  .right {
    text-align: right;
  }
  .code {
    margin: 12px 16px;
    padding: 12px 14px;
    font: 12px/1.7 var(--font-mono);
    background: var(--nav-surface);
    border: 1px solid var(--border);
    color: var(--text);
    white-space: pre-wrap;
  }
  .car {
    width: 10px;
    flex: none;
    color: var(--muted);
    font-size: 10px;
  }
  /* The disclosure exists only where the schema browser cannot sit beside the work area. */
  .schema-toggle {
    display: none;
  }
  @media (min-width: 901px) {
    .ws.wide {
      grid-template-columns: minmax(0, 1fr);
    }
    .schema.hidden {
      display: none;
    }
  }
  @media (max-width: 900px) {
    .ws {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: auto auto 1fr;
      min-height: 0;
    }
    .schema-toggle {
      display: flex;
      align-items: center;
      gap: 8px;
      width: 100%;
      min-height: 40px;
      padding: 8px 16px;
      border: 0;
      border-bottom: 1px solid var(--border);
      background: var(--nav-surface);
      color: var(--text);
      font: 600 13px var(--font-sans);
      text-align: left;
      white-space: nowrap;
      cursor: pointer;
    }
    .schema-toggle .vs {
      margin-left: auto;
      min-width: 0;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      font-weight: 400;
    }
    .schema {
      position: static;
      height: auto;
      max-height: 70vh;
      border-right: 0;
      border-bottom: 1px solid var(--border);
    }
    .schema.closed,
    .rail {
      display: none;
    }
    .head {
      padding: 12px 16px;
    }
    .body {
      padding: 16px 16px 24px;
    }
  }
</style>
