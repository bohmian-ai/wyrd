<script>
  // Query: an analytics workspace. Schema browser on the left; the SQL panel above, resizable by its handle; results
  // below. Results, Chart and Details are views of one bounded result: Results is the package's RecordTable fed the
  // authored SQL, Chart is the package's Chart, and the builder edits only ChartInputSchema fields.
  import Chart from '../../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/dist/components/Chart.svelte';
  import { CATALOG, EXAMPLES, RANGE } from '../query-examples.js';

  let { view = 'table', example = 'by-service' } = $props();

  const VIEWS = [['table', 'Results'], ['chart', 'Chart'], ['details', 'Details']];
  const LIMITS = [100, 1000, 10000];
  const TYPES = [['timeseries', 'Time series'], ['bar', 'Bar'], ['stat', 'Stat'], ['table', 'Table']];
  const NUMERIC = /^(U?Int|Float|Decimal)/;
  const TIME = /^(Timestamp|Date)/;
  const SOURCE = { iceberg: 'published Iceberg snapshot', hot_sealed: 'sealed, not yet published', live_tail: 'live rows from online Scribes' };
  const KEYWORDS = /^(SELECT|FROM|WHERE|AND|OR|NOT|IN|IS|NULL|AS|GROUP|BY|ORDER|ASC|DESC|LIMIT|FILTER|CAST|JOIN|ON|CASE|WHEN|THEN|ELSE|END|INTERVAL|TIMESTAMP|count|sum|avg|min|max|date_bin|approx_percentile_cont)$/i;

  const current = EXAMPLES.find((e) => e.id === example) ?? EXAMPLES[0];
  let limit = $state(1000);
  let search = $state('');
  let open = $state(new Set(['traces', 'traces.spans']));
  let schemaOpen = $state(false);

  const result = $derived(current.result);
  const numericCols = $derived(result.columns.filter((c) => NUMERIC.test(c.data_type)).map((c) => c.name));
  const timeCols = $derived(result.columns.filter((c) => TIME.test(c.data_type)).map((c) => c.name));
  const textCols = $derived(result.columns.filter((c) => !NUMERIC.test(c.data_type) && !TIME.test(c.data_type)).map((c) => c.name));

  // Chart builder state, reset to the example's chart whenever another example loads.
  let chart = $state({ ...current.chart, title: current.title });
  const href = (v, q) => `#/query?${new URLSearchParams({ ...(v !== 'table' ? { view: v } : {}), ...(q !== EXAMPLES[0].id ? { q } : {}) })}`.replace(/\?$/, '');
  function setType(type) {
    const x = type === 'timeseries' ? timeCols[0] : (textCols[0] ?? result.columns[0].name);
    chart = { ...chart, type, x, y: chart.y?.length ? (type === 'stat' ? chart.y.slice(0, 1) : chart.y) : numericCols.slice(0, 1) };
  }
  function toggleY(name) {
    const y = chart.y.includes(name) ? chart.y.filter((n) => n !== name) : [...chart.y, name];
    if (y.length) chart = { ...chart, y: chart.type === 'stat' ? [name] : y };
  }
  /** The ChartInputSchema value: only the fields its type allows. */
  const input = $derived.by(() => {
    const common = { sql: current.sql, ...(chart.title ? { title: chart.title } : {}), ...(chart.unit ? { unit: chart.unit } : {}), range: { from: RANGE.from, to: RANGE.to } };
    if (chart.type === 'timeseries') return { type: 'timeseries', ...common, x: chart.x, y: chart.y, ...(chart.series ? { series: chart.series } : {}) };
    if (chart.type === 'bar') return { type: 'bar', ...common, x: chart.x, y: chart.y };
    if (chart.type === 'stat') return { type: 'stat', ...common, y: chart.y.slice(0, 1) };
    return { type: 'table', ...common };
  });

  /** One line of SQL as highlighted tokens. */
  const tokens = (line) =>
    line.split(/('[^']*'|\$\d+|\b\d+(?:\.\d+)?(?:e\d+)?\b|\b\w+\b)/).filter(Boolean).map((t) => ({
      t,
      c: t.startsWith("'") ? 'str' : /^\$\d+$/.test(t) ? 'bind' : /^\d/.test(t) ? 'nb' : KEYWORDS.test(t) ? 'kw' : '',
    }));
  const lines = $derived(current.sql.split('\n'));

  const visibleCatalog = $derived(
    CATALOG.map((ns) => ({
      ...ns,
      tables: ns.tables
        .map((t) => ({ ...t, columns: (t.columns ?? []).filter(([n]) => !search || n.includes(search.toLowerCase())) }))
        .filter((t) => !search || t.name.includes(search.toLowerCase()) || t.columns.length),
    })).filter((ns) => ns.tables.length),
  );
  /** The managed envelope Wyrd adds to every table, listed apart from the table's own fields. */
  const ENVELOPE = new Set(['workload_card_uid', 'subject_card_uid', 'run_id', 'sub_principal_id', 'act_principal_id', 'wyrd_request_id', 'wyrd_ingested_at']);
  /** The table the current SQL reads, highlighted in the tree. */
  const queried = $derived(current.sql.match(/FROM\s+bifrost\.(\w+\.\w+)/i)?.[1]);

  // Authored SQL returns complete rows (bounded by max_rows), so a heading sorts them in the page, as RecordTable does.
  let sort = $state(undefined);
  const sortBy = (i) => (sort = sort?.i === i ? (sort.desc ? undefined : { i, desc: true }) : { i, desc: false });
  const rows = $derived.by(() => {
    if (!sort) return result.rows.map((row, n) => [n + 1, row]);
    const { i, desc } = sort;
    return result.rows
      .map((row, n) => [n + 1, row])
      .sort(([, a], [, b]) => (a[i] === null ? 1 : b[i] === null ? -1 : (a[i] < b[i] ? -1 : a[i] > b[i] ? 1 : 0) * (desc ? -1 : 1)));
  });
  const cell = (v) => (typeof v === 'number' ? v.toLocaleString('en-US', { maximumFractionDigits: 3 }) : String(v));

  const toggle = (key) => { const next = new Set(open); next.has(key) ? next.delete(key) : next.add(key); open = next; };
  // The SQL panel's height: dragged by its handle, or ArrowUp/ArrowDown on the focused handle.
  const EDITOR = { min: 96, max: 640, step: 24 };
  const clamp = (h) => Math.min(Math.max(h, EDITOR.min), EDITOR.max);
  let editorHeight = $state(clamp(current.sql.split('\n').length * 20 + 20));
  function drag(event) {
    const offset = event.clientY - editorHeight;
    const move = (e) => (editorHeight = clamp(e.clientY - offset));
    addEventListener('pointermove', move);
    addEventListener('pointerup', () => removeEventListener('pointermove', move), { once: true });
  }
  function nudge(event) {
    const step = { ArrowUp: -EDITOR.step, ArrowDown: EDITOR.step }[event.key];
    if (step) { event.preventDefault(); editorHeight = clamp(editorHeight + step); }
  }
</script>

<div class="ws">
  <!-- Below 900px the schema browser and examples fold behind this control so SQL and results get the full width. -->
  <button class="schema-toggle" type="button" aria-expanded={schemaOpen} aria-controls="query-schema" onclick={() => (schemaOpen = !schemaOpen)}>
    <span class="car" aria-hidden="true">{schemaOpen ? '▾' : '▸'}</span>Schema and examples<span class="vs">bifrost · {current.title}</span>
  </button>
  <aside id="query-schema" class="schema" class:closed={!schemaOpen} aria-label="Schema browser">
    <div class="side-h"><span class="h">Schema</span><span class="vs">bifrost</span></div>
    <label class="search"><span class="sr-only">Filter tables and columns</span><input class="mono" placeholder="Filter tables and columns" bind:value={search} /></label>
    <div class="tree" role="tree" aria-label="bifrost tables">
      {#each visibleCatalog as ns (ns.namespace)}
        {@const nsOpen = open.has(ns.namespace) || !!search}
        <button class="tn ns" role="treeitem" aria-selected="false" aria-expanded={nsOpen} onclick={() => toggle(ns.namespace)}>
          <span class="car">{nsOpen ? '▾' : '▸'}</span>{ns.namespace}<span class="count">{ns.tables.length}</span>
        </button>
        {#if nsOpen}
          <div class="group" role="group">
            {#each ns.tables as t (t.name)}
              {@const key = `${ns.namespace}.${t.name}`}
              {@const tOpen = t.columns.length > 0 && (open.has(key) || !!search)}
              <button class="tn tbl" class:on={queried === key} role="treeitem" aria-selected={queried === key} aria-expanded={tOpen} onclick={() => toggle(key)}>
                <span class="car">{tOpen ? '▾' : '▸'}</span><span class="tg" aria-hidden="true">▦</span>{t.name}
                {#if t.columns.length}<span class="count">{t.columns.length}</span>{/if}
              </button>
              {#if tOpen}
                <div class="group" role="group">
                  {#each [['Fields', t.columns.filter(([n]) => !ENVELOPE.has(n))], ['Wyrd envelope', t.columns.filter(([n]) => ENVELOPE.has(n))]] as [label, cols] (label)}
                    {#if cols.length}
                      <div class="sub-h">{label} · {cols.length}</div>
                      {#each cols as [name, type] (name)}
                        <div class="tn col" role="treeitem" aria-selected="false" title="{name} · {type}">
                          <span class="cn">{name}</span><span class="ty">{type.replace('FixedSizeBinary', 'Binary')}</span>
                        </div>
                      {/each}
                    {/if}
                  {/each}
                </div>
              {/if}
            {/each}
          </div>
        {/if}
      {/each}
    </div>
    <div class="side-h" style="border-top:1px solid var(--border)"><span class="h">Examples</span></div>
    <nav class="examples" aria-label="Example queries">
      {#each EXAMPLES as e (e.id)}<a class:on={current.id === e.id} aria-current={current.id === e.id ? 'true' : undefined} href={href(view, e.id)}><b>{e.title}</b><span class="vs">{e.tables}</span></a>{/each}
    </nav>
  </aside>

  <section class="work" aria-label="Query">
    <header class="head">
      <h1>Query</h1>
      <span class="name">{current.title}</span>
      <span class="grow"></span>
      <button class="btn" title="Time range: bound to $1 and $2">▦ {RANGE.label} ▾</button>
      <label class="btn sel">
        Limit
        <select bind:value={limit} aria-label="Row limit (max_rows)">
          {#each LIMITS as l (l)}<option value={l}>{l.toLocaleString('en-US')}</option>{/each}
        </select>
      </label>
      <button class="btn">⧉ Copy SQL</button>
      <button class="btn primary">▶ Run <kbd>⌘↵</kbd></button>
    </header>

    <div class="body">
      <section class="panel sqlp" aria-label="SQL">
        <div class="ph">
          <span class="h">SQL</span>
          <span class="vs">one read-only SELECT · server deadline 2 h</span>
        </div>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex: long SQL lines scroll inside the editor, so keyboard users must be able to focus it -->
        <div class="editor mono" style:height="{editorHeight}px" role="region" aria-label="SQL editor" tabindex="0">
          {#each lines as line, n (n)}
            <div class="ln"><span class="no">{n + 1}</span><span class="code-line">{#each tokens(line) as tok, i (i)}{#if tok.c}<span class={tok.c}>{tok.t}</span>{:else}{tok.t}{/if}{/each}</span></div>
          {/each}
        </div>
        <div class="binds mono" aria-label="Bind values">
          {#each current.params as p, i (i)}<span><b>${i + 1}</b> {p}</span>{/each}
          <span class="vs">$1 and $2 bind the time range</span>
        </div>
        <div
          class="grip"
          role="separator"
          aria-orientation="horizontal"
          aria-label="Resize the SQL editor"
          aria-valuemin={EDITOR.min}
          aria-valuemax={EDITOR.max}
          aria-valuenow={editorHeight}
          tabindex="0"
          onpointerdown={drag}
          onkeydown={nudge}
        ></div>
      </section>

      <section class="results" aria-label="Results">
        <div class="rbar">
          <nav class="tabs" aria-label="Result views">
            {#each VIEWS as [v, label] (v)}
              <a class="tab" href={href(v, current.id)} aria-current={view === v ? 'page' : undefined}>{label}</a>
            {/each}
            <span class="tab off" aria-disabled="true" title="Query history is not available yet">History</span>
          </nav>
          <span class="status mono"><span class="ok">✓ success</span> · {result.terminal.row_count} rows · {result.terminal.query_class} · max_rows {limit.toLocaleString('en-US')}</span>
          <button class="btn sm">↧ CSV</button>
        </div>

        {#if view === 'chart'}
          <div class="panel chartview">
            <div class="plot"><Chart {input} executed={{ sql: current.sql, params: current.params }} result={{ state: 'populated', data: result }} /></div>
            <form class="builder" aria-label="Chart settings" onsubmit={(e) => e.preventDefault()}>
              <fieldset><legend class="h">Type</legend>
                <div class="seg">
                  {#each TYPES as [t, label] (t)}
                    <button
                      type="button"
                      class:on={chart.type === t}
                      aria-pressed={chart.type === t}
                      disabled={t === 'timeseries' && !timeCols.length}
                      title={t === 'timeseries' && !timeCols.length ? 'Needs a Timestamp column' : undefined}
                      onclick={() => setType(t)}>{label}</button>
                  {/each}
                </div>
              </fieldset>
              {#if chart.type === 'timeseries' || chart.type === 'bar'}
                <label><span class="h">X axis</span><select bind:value={chart.x}>{#each chart.type === 'timeseries' ? timeCols : result.columns.map((c) => c.name) as c (c)}<option>{c}</option>{/each}</select></label>
              {/if}
              {#if chart.type !== 'table'}
                <fieldset><legend class="h">{chart.type === 'stat' ? 'Value' : 'Y axis'}</legend>
                  {#each numericCols as c (c)}<label class="opt"><input type={chart.type === 'stat' ? 'radio' : 'checkbox'} name="y" checked={chart.y.includes(c)} onchange={() => toggleY(c)} />{c}</label>{/each}
                </fieldset>
              {/if}
              {#if chart.type === 'timeseries'}
                <label><span class="h">Series</span><select bind:value={chart.series}><option value={undefined}>None</option>{#each textCols as c (c)}<option>{c}</option>{/each}</select></label>
              {/if}
              <label><span class="h">Unit</span><input class="mono" bind:value={chart.unit} placeholder="ms, tokens…" /></label>
              <label><span class="h">Title</span><input bind:value={chart.title} /></label>
              <p class="vs">Plots the rows above as returned; nothing is re-queried or re-aggregated.</p>
            </form>
          </div>
        {:else if view === 'details'}
          <div class="details">
            <section class="panel" aria-label="Terminal frame">
              <div class="ph"><span class="h">Terminal</span><span class="ok">✓ {result.terminal.outcome}</span></div>
              <dl class="kv pb">
                <dt>outcome</dt><dd>{result.terminal.outcome}</dd>
                <dt>query_class</dt><dd>{result.terminal.query_class}</dd>
                <dt>row_count</dt><dd>{result.terminal.row_count}</dd>
                <dt>warnings</dt><dd>{result.terminal.warnings.length ? result.terminal.warnings.join(', ') : 'none'}</dd>
              </dl>
              <div class="ph bt"><span class="h">source_completion</span></div>
              <table><tbody>
                {#each result.terminal.source_completion as s (s.source)}
                  <tr>
                    <td>{s.source} <span class="sub">{SOURCE[s.source]}</span></td>
                    <td style="text-align:right">
                      {#if s.outcome === 'complete'}<span class="ok">✓ complete</span>{:else}<span class="bad">✕ unavailable</span>{/if}
                    </td>
                  </tr>
                {/each}
              </tbody></table>
            </section>
            <section class="panel" aria-label="Request">
              <div class="ph"><span class="h">Request</span><span class="vs">bifrost.query</span></div>
              <dl class="kv pb">{#each current.params as p, i (i)}<dt>${i + 1}</dt><dd>{p}</dd>{/each}<dt>deadline_ms</dt><dd>unset · server default 2 h</dd><dt>max_rows</dt><dd>{limit.toLocaleString('en-US')}</dd><dt>max_bytes</dt><dd>unset</dd></dl>
              <div class="ph bt"><span class="h">Same read from the CLI</span></div>
              <pre class="code" style="margin:12px 16px;white-space:pre-wrap">wyrd query --file query.sql --format jsonl</pre>
            </section>
            <section class="panel" aria-label="Columns">
              <div class="ph"><span class="h">Columns</span><span class="vs">{result.columns.length} · engine order</span></div>
              <table><tbody><tr><th>name</th><th>data_type</th><th>nullable</th></tr>{#each result.columns as c, i (i)}<tr><td>{c.name}</td><td>{c.data_type}</td><td>{c.nullable ? 'yes' : 'no'}</td></tr>{/each}</tbody></table>
            </section>
          </div>
        {:else}
          <div class="frame">
            <!-- svelte-ignore a11y_no_noninteractive_tabindex: a scrollable result region must take focus so keyboard users can scroll it -->
            <div class="scroll" role="region" aria-label="Result rows" tabindex="0">
              <table class="grid">
                <thead>
                  <tr>
                    <th class="rn" scope="col"><span class="sr-only">Row</span></th>
                    {#each result.columns as c, i (i)}
                      <th scope="col" class:num={NUMERIC.test(c.data_type)} aria-sort={sort?.i === i ? (sort.desc ? 'descending' : 'ascending') : undefined}>
                        <button type="button" onclick={() => sortBy(i)} title="{c.name} · {c.data_type}{c.nullable ? ' · nullable' : ''}">
                          <span class="hn"><span>{c.name}</span><span class="ht">{c.data_type}</span></span><span class="arrow" aria-hidden="true">{sort?.i === i ? (sort.desc ? '↓' : '↑') : '↕'}</span>
                        </button>
                      </th>
                    {/each}
                  </tr>
                </thead>
                <tbody>
                  {#each rows as [n, row] (n)}
                    <tr>
                      <td class="rn">{n}</td>
                      {#each row as v, i (i)}
                        <td class:num={NUMERIC.test(result.columns[i].data_type)}>{#if v === null}<span class="null">NULL</span>{:else}{cell(v)}{/if}</td>
                      {/each}
                    </tr>
                  {/each}
                </tbody>
              </table>
            </div>
            <div class="tfoot mono">
              <span>{result.rows.length} rows · {result.columns.length} columns</span>
              <span>{sort ? `sorted by ${result.columns[sort.i].name} in the page` : 'in returned order'}</span>
            </div>
          </div>
        {/if}
      </section>
    </div>
  </section>
</div>

<style>
  .ws { display: grid; grid-template-columns: 296px minmax(0, 1fr); min-height: calc(100vh - 29px); }
  .sr-only { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); }
  .schema { position: sticky; top: 0; display: flex; flex-direction: column; height: calc(100vh - 29px); border-right: 1px solid var(--border); background: var(--nav-surface); }
  .side-h { display: flex; justify-content: space-between; align-items: center; padding: 10px 14px; border-bottom: 1px solid var(--border); }
  .search { padding: 8px 10px; border-bottom: 1px solid var(--border-soft); }
  .builder input[type='checkbox'], .builder input[type='radio'] { width: auto; height: auto; margin: 0; accent-color: var(--declare); }
  .search input, .builder input:not([type='checkbox']):not([type='radio']), .builder select { width: 100%; box-sizing: border-box; height: 30px; padding: 0 8px; border: 1px solid var(--border); border-radius: var(--r); background: var(--surface); color: var(--text); font: 12px var(--font-sans); }
  .search input { font-family: var(--font-mono); }
  .tree { flex: 1; min-height: 0; overflow: auto; }
  .tn { display: flex; align-items: center; gap: 6px; width: 100%; box-sizing: border-box; height: 26px; padding: 0 12px 0 8px; border: 0; border-radius: var(--r); background: none; color: var(--text); font: 12px var(--font-mono); text-align: left; cursor: pointer; }
  .tn:hover { background: var(--surface-hover); }
  .ns { font-family: var(--font-sans); font-size: 13px; font-weight: 600; }
  .tbl.on { background: var(--declare-soft); color: var(--declare); }
  .col { cursor: default; color: var(--text); padding-left: 26px; }
  .group { margin-left: 13px; padding-left: 6px; border-left: 1px solid var(--border-soft); }
  .car { width: 10px; flex: none; color: var(--muted); font-size: 10px; }
  .tg { flex: none; width: 18px; color: var(--muted); font: 10.5px var(--font-mono); text-align: center; }
  .tbl.on .tg { color: var(--declare); }
  .cn { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .count { margin-left: auto; color: var(--muted); font: 11px var(--font-mono); font-weight: 400; }
  .ty { flex: none; margin-left: auto; padding-left: 10px; color: var(--muted); font: 11px var(--font-mono); white-space: nowrap; }
  .sub-h { padding: 8px 8px 2px 26px; color: var(--muted); font: 10.5px var(--font-mono); letter-spacing: 0.06em; text-transform: uppercase; }
  .tree { padding: 6px; }
  .examples { display: flex; flex-direction: column; max-height: 34%; overflow: auto; }
  .examples a { display: flex; flex-direction: column; gap: 2px; padding: 8px 14px; border-bottom: 1px solid var(--border-soft); color: var(--text); font: 13px var(--font-sans); }
  .examples a b { font-weight: 600; font-size: 12.5px; }
  .examples a:hover { background: var(--surface-hover); }
  .examples a.on { background: var(--declare-soft); box-shadow: inset 2px 0 0 var(--declare); }

  .work { min-width: 0; }
  .head { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; padding: 14px 24px; border-bottom: 1px solid var(--border); }
  .head h1 { margin: 0 8px 0 0; font: 600 20px var(--font-sans); }
  .name { color: var(--muted); font: 13px var(--font-sans); }
  .grow { flex: 1; }
  .btn kbd { opacity: 0.7; font: 11px var(--font-mono); }
  .sel select { border: 0; background: none; color: var(--text); font: inherit; }
  .body { display: flex; flex-direction: column; gap: 16px; padding: 20px 24px 32px; }

  .sqlp { position: relative; }
  .sqlp .ph { flex-wrap: wrap; gap: 4px 12px; }
  /* A work surface, not a code block: page surface and ink in both modes. Lime strings and amber numbers read only on
     the dark field; on the light field they fall back to ink, so keywords and binds carry the highlighting. */
  .editor { --str: var(--code-string); --num: var(--code-number); overflow: auto; padding: 10px 0; background: var(--surface); color: var(--text); font-size: 12.5px; line-height: 20px; }
  :global([data-mode='light']) .editor { --str: var(--text); --num: var(--text); }
  .ln { display: grid; grid-template-columns: 44px minmax(0, 1fr); }
  .no { color: var(--muted); text-align: right; padding-right: 14px; user-select: none; }
  .code-line { white-space: pre; }
  .kw { color: var(--declare); }
  .str { color: var(--str); }
  .nb { color: var(--num); }
  .bind { color: var(--declare); font-weight: 600; }
  .binds { display: flex; flex-wrap: wrap; gap: 6px 16px; align-items: center; padding: 8px 16px; border-top: 1px solid var(--border-soft); font-size: 11.5px; }
  .binds b { color: var(--declare); font-weight: 400; margin-right: 4px; }
  .binds .vs { margin-left: auto; }
  .grip { height: 8px; border-top: 1px solid var(--border); cursor: row-resize; touch-action: none; }
  .grip::after { content: ''; display: block; width: 32px; height: 2px; margin: 2px auto 0; background: var(--border); }
  .grip:hover::after, .grip:focus-visible::after { background: var(--declare); }

  .rbar { display: flex; flex-wrap: wrap; align-items: center; gap: 4px 12px; margin-bottom: 12px; border-bottom: 1px solid var(--border); }
  .tabs { display: flex; flex-wrap: wrap; }
  .tab.off { opacity: 0.5; cursor: not-allowed; }
  .status { margin-left: auto; font-size: 11.5px; color: var(--muted); }
  .btn.sm { height: 28px; padding: 0 10px; font-size: 12px; }

  .frame { border: 1px solid var(--border); border-radius: var(--r); background: var(--surface); }
  .scroll { max-height: 560px; overflow: auto; }
  .grid { width: 100%; border-collapse: separate; border-spacing: 0; font: 12px var(--font-mono); font-variant-numeric: tabular-nums; }
  .grid th { position: sticky; top: 0; z-index: 1; height: 44px; padding: 0; border-bottom: 1px solid var(--border); border-right: 1px solid var(--border-soft); background: var(--surface-2); text-align: left; white-space: nowrap; }
  .grid th button { display: flex; align-items: center; gap: 8px; width: 100%; height: 44px; padding: 0 12px; border: 0; background: none; color: var(--text); font: 500 12px var(--font-mono); cursor: pointer; }
  .grid th.num button { justify-content: flex-end; }
  .grid th button:hover { background: var(--surface-hover); }
  .hn { display: flex; flex-direction: column; gap: 2px; text-align: left; }
  .grid th.num .hn { text-align: right; }
  .ht { color: var(--muted); font: 400 10.5px var(--font-mono); }
  .arrow { color: var(--muted); visibility: hidden; }
  .grid th button:hover .arrow, .grid th[aria-sort] .arrow { visibility: visible; }
  .grid th[aria-sort] .arrow { color: var(--declare); }
  .grid td { height: 30px; padding: 0 12px; border-bottom: 1px solid var(--border-soft); border-right: 1px solid var(--border-soft); white-space: nowrap; }
  .grid th:last-child, .grid td:last-child { border-right: 0; }
  .grid tbody tr:last-child td { border-bottom: 0; }
  .grid tbody tr:hover td { background: var(--surface-hover); }
  .grid .num { text-align: right; }
  .grid .rn { position: sticky; left: 0; width: 1%; padding: 0 10px; background: var(--surface-2); color: var(--muted); text-align: right; }
  .grid th.rn { z-index: 2; }
  .null { color: var(--muted); font-style: italic; }
  .tfoot { display: flex; flex-wrap: wrap; gap: 4px 12px; justify-content: space-between; padding: 8px 12px; border-top: 1px solid var(--border); color: var(--muted); font-size: 11px; }

  .chartview { display: grid; grid-template-columns: minmax(0, 1fr) 260px; }
  .plot { min-width: 0; padding: 16px; }
  .builder { display: flex; flex-direction: column; gap: 14px; padding: 14px 16px; border-left: 1px solid var(--border); }
  .builder fieldset { border: 0; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 6px; }
  .builder label { display: flex; flex-direction: column; gap: 6px; }
  .builder label.opt { flex-direction: row; align-items: center; gap: 8px; font: 12px var(--font-mono); padding: 0; }
  .builder .h { padding: 0; }
  .seg { display: grid; grid-template-columns: 1fr 1fr; }
  .seg button { height: 30px; border: 1px solid var(--border); background: var(--surface); color: var(--text); font: 12px var(--font-sans); cursor: pointer; margin: 0 -1px -1px 0; }
  .seg button.on { background: var(--declare-soft); border-color: var(--selected-border); color: var(--declare); position: relative; }
  .seg button:disabled { color: var(--muted); cursor: not-allowed; }

  .details { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr)); gap: 16px; align-items: start; }
  .details .kv { margin: 0; }
  /* A long data_type widens the Columns table past a phone; it scrolls inside its panel. */
  .details > .panel { min-width: 0; overflow-x: auto; }
  .bt { border-top: 1px solid var(--border); }

  /* The disclosure exists only where the schema browser cannot sit beside the work area. */
  .schema-toggle { display: none; }
  @media (max-width: 900px) {
    .ws { grid-template-columns: minmax(0, 1fr); min-height: 0; }
    .schema-toggle { display: flex; align-items: center; gap: 8px; width: 100%; min-height: 40px; padding: 8px 16px; border: 0; border-bottom: 1px solid var(--border); background: var(--nav-surface); color: var(--text); font: 600 13px var(--font-sans); text-align: left; white-space: nowrap; cursor: pointer; }
    .schema-toggle .vs { margin-left: auto; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-weight: 400; }
    .schema { position: static; height: auto; max-height: 70vh; border-right: 0; border-bottom: 1px solid var(--border); }
    .schema.closed { display: none; }
    .head { padding: 12px 16px; }
    .body { padding: 16px 16px 24px; }
    .chartview { grid-template-columns: minmax(0, 1fr); }
    .builder { border-left: 0; border-top: 1px solid var(--border); }
  }
</style>
