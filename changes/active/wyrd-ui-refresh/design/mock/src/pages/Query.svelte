<script>
  // Table, Chart and Details are three views of one bounded result (q_07). The Chart view is the package's own
  // Chart component fed a BoundedQueryResult; Details reads only that result and the bifrost.query request.
  import Chart from '../../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/dist/components/Chart.svelte';

  let { view = 'table' } = $props();
  const VIEWS = [['table', 'Table'], ['chart', 'Chart'], ['details', 'Details']];

  const SQL = `SELECT s.card_uid,
       count(*) AS calls,
       count(*) FILTER (WHERE s.status_code = 'error') AS errors,
       approx_percentile_cont(s.duration / 1e6, 0.95) AS p95_ms,
       avg(CASE v.verdict WHEN 'passed' THEN 1.0 ELSE 0 END) AS pass_rate
FROM vala.traces.spans s
JOIN vala.verification.results v ON v.run_id = s.run_id AND v.card_uid = s.card_uid
WHERE s.name = 'agent.invoke'
GROUP BY s.card_uid ORDER BY errors DESC`;
  /** The bifrost.query request the page sent: no binds, no deadline (server default), Limit as max_rows. */
  const request = { op: 'bifrost.query', sql: SQL, params: [], max_rows: 1000 };
  /** BoundedQueryResult: columns from the Arrow schema, positional rows, the terminal frame without outcome failed. */
  const result = {
    columns: [
      { name: 'card_uid', data_type: 'Utf8', nullable: false },
      { name: 'calls', data_type: 'Int64', nullable: false },
      { name: 'errors', data_type: 'Int64', nullable: false },
      { name: 'p95_ms', data_type: 'Float64', nullable: true },
      { name: 'pass_rate', data_type: 'Float64', nullable: true },
    ],
    rows: [
    ['card_01JD35Q4R8ZT6M2XKC9VBN0F7H', 100, 10, 287, 0.9], // sim-flaky-2-agent
    ['card_01JDAGQ4R8ZT6M2XKC9VBN0F7H', 100, 9, 271, 0.91], // sim-flaky-7-agent
    ['card_01JDHVQ4R8ZT6M2XKC9VBN0F7H', 100, 0, 1690, 1], // sim-slow-6-agent
    ['card_01JDR6Q4R8ZT6M2XKC9VBN0F7H', 100, 0, 1288, 1], // sim-slow-1-agent
    ['card_01JDZHQ4R8ZT6M2XKC9VBN0F7H', 100, 0, 231, 0], // sim-failing-3-agent
    ['card_01JD6WQ4R8ZT6M2XKC9VBN0F7H', 100, 0, 244, 1], // sim-drifting-4-agent
    ['card_01JDD7Q4R8ZT6M2XKC9VBN0F7H', 100, 0, 247, 1], // sim-healthy-0-agent
    ['card_01JDMJQ4R8ZT6M2XKC9VBN0F7H', 100, 0, 239, 1], // sim-healthy-5-agent
    ['card_01JDVXQ4R8ZT6M2XKC9VBN0F7H', 100, 0, 236, 1], // sim-healthy-8-agent
    ['card_01JD28Q4R8ZT6M2XKC9VBN0F7H', 100, 0, 229, 1], // sim-healthy-9-agent
    ['card_01JD9KQ4R8ZT6M2XKC9VBN0F7H', 100, 0, 241, 1], // sim-healthy-10-agent
    ['card_01JDGYQ4R8ZT6M2XKC9VBN0F7H', 100, 0, 233, 1], // sim-healthy-11-agent
    ],
    terminal: {
      outcome: 'success',
      query_class: 'interactive',
      row_count: 12,
      warnings: [],
      source_completion: [
        { source: 'iceberg', outcome: 'complete' },
        { source: 'hot_sealed', outcome: 'complete' },
        { source: 'live_tail', outcome: 'complete' },
      ],
    },
  };
  /** ChartInputSchema's four types; timeseries needs a time column on x, which this result has none of. */
  const TYPES = [['timeseries', 'Time series'], ['bar', 'Bar'], ['stat', 'Stat'], ['table', 'Table']];
  const hasTime = result.columns.some((c) => /^Timestamp|^Date/.test(c.data_type));
  let type = $state('bar');
  const input = $derived(
    type === 'bar' ? { type, title: 'p95_ms by card_uid', sql: SQL, unit: 'ms', x: 'card_uid', y: ['p95_ms'] }
    : type === 'stat' ? { type, title: 'p95_ms', sql: SQL, unit: 'ms', y: ['p95_ms'] }
    : { type, title: 'q_07', sql: SQL },
  );
  const NUMERIC = /^(U?Int|Float|Decimal)/;
  const SOURCE = { iceberg: 'published Iceberg snapshot', hot_sealed: 'sealed, not yet published', live_tail: 'live rows from online Scribes' };
</script>

<style>
  .grid td, .grid th { padding: 6px 12px; border-right: 1px solid var(--border-soft); white-space: nowrap; }
  .grid th { text-transform: none; letter-spacing: 0; font-size: 12px; color: var(--text); background: var(--surface-2); }
  .grid th .sub { margin-left: 4px; }
  .grid .rn { width: 1%; color: var(--muted); text-align: right; background: var(--surface-2); }
  .grid tbody tr:hover td { background: var(--surface-hover); }
  .sr-only { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); }
</style>

<!-- Ported from wyrd-ui-main-integration/references/canvas/Query.dc.html; colours and fonts are brand tokens. -->
<div style="background: var(--bg); color: var(--text); font-family: var(--font-sans);">
  <header style="display: flex; align-items: center; gap: 14px; padding: 10px 24px; border-bottom: 1px solid var(--border); background: var(--nav-surface);">
    
    <span class="mono" style="font-size: 12px; color: var(--muted); ">Query</span>
    <span style="margin-left: auto; display: flex; gap: 8px; align-items: center;"></span>
  </header>
<div style="display:flex;align-items:center;gap:8px;padding:12px 24px;border-bottom:1px solid var(--border)">
      <h1 style="margin:0;font-size:20px;font-weight:600;margin-right:12px">Query</h1>
      <span class="chip">Untitled query ▾</span>
      <span style="flex:1"></span>
      <a class="btn" href="#/elsewhere/TimePicker" style="min-width:176px;justify-content:space-between"><span>▦</span><span>Last 6 hours</span><span>▾</span></a>
      <span class="btn" style="color:var(--muted)">Limit 1,000 ▾</span>
      <button class="btn">⧉ Copy SQL</button>
      <button class="btn">↧ CSV</button>
      <button class="btn primary">▶ Run <kbd style="opacity:.7;font:11px var(--font-mono)">⌘↵</kbd></button>
    </div>
  <div style="display:grid;grid-template-columns:300px minmax(0,1fr);min-height:900px">
    <aside style="border-right:1px solid var(--border);display:flex;flex-direction:column">
      <div style="padding:12px 14px;border-bottom:1px solid var(--border)"><div style="height:32px;box-sizing:border-box;display:flex;align-items:center;gap:8px;padding:0 10px;background:var(--surface);border:1px solid var(--border);font:12px var(--font-mono);color:var(--muted)">⌕ Search tables and columns</div></div>
      <div style="padding:10px 0;flex:1"><div class="mono" style="font-size:12px;display:flex;flex-direction:column"><div style="padding:5px 14px;color:var(--muted)">▾ vala</div><div style="padding:4px 14px 4px 26px;color:var(--muted)">▾ traces</div><div style="padding:4px 14px 4px 42px;background:var(--declare-soft);color:var(--text);box-shadow:inset 2px 0 0 var(--declare);display:flex;justify-content:space-between"><span>spans</span><span style="color:var(--muted)">table</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>trace_id</span><span style="color:var(--muted);font-size:10.5px">Utf8</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>span_id</span><span style="color:var(--muted);font-size:10.5px">Utf8</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>parent_span_id</span><span style="color:var(--muted);font-size:10.5px">Utf8</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>name</span><span style="color:var(--muted);font-size:10.5px">Utf8</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>service_name</span><span style="color:var(--muted);font-size:10.5px">Utf8</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>start_time_unix_nano</span><span style="color:var(--muted);font-size:10.5px">Timestamp</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>duration</span><span style="color:var(--muted);font-size:10.5px">Int64</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>status_code</span><span style="color:var(--muted);font-size:10.5px">Utf8</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>attributes</span><span style="color:var(--muted);font-size:10.5px">Variant</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>card_uid</span><span style="color:var(--observe);font-size:10.5px">Utf8 · correlation</span></div><div style="padding:3px 14px 3px 58px;display:flex;justify-content:space-between;gap:8px"><span>run_id</span><span style="color:var(--observe);font-size:10.5px">Utf8 · correlation</span></div><div style="padding:4px 14px 4px 26px;color:var(--muted)">▸ logs</div><div style="padding:4px 14px 4px 26px;color:var(--muted)">▸ metrics</div><div style="padding:4px 14px 4px 26px;color:var(--muted)">▸ verification</div><div style="padding:4px 14px 4px 26px;color:var(--muted)">▸ drift</div><div style="padding:4px 14px 4px 26px;color:var(--muted)">▸ gateway</div><div style="padding:4px 14px 4px 26px;color:var(--muted)">▸ system</div></div><div class="mono" style="font-size:11px;color:var(--muted);padding:8px 14px">Click a column to insert it · <span style="color:var(--observe)">correlation</span> columns join any table</div></div>
      <div style="border-top:1px solid var(--border)"><div class="ph" style="border-bottom:1px solid var(--border)"><span class="h">Starter queries</span></div><a href="#/elsewhere/Unmocked" style="display:block;padding:7px 14px;border-bottom:1px solid var(--border-soft);font-size:13px;color:var(--text)">Errors by Service<br><span class="vs">spans · status_code · service_name</span></a><a href="#/elsewhere/Unmocked" style="display:block;padding:7px 14px;border-bottom:1px solid var(--border-soft);font-size:13px;color:var(--text)">Agents: latency + pass rate<br><span class="vs">spans ⋈ verification.results on run_id</span></a><a href="#/elsewhere/Unmocked" style="display:block;padding:7px 14px;border-bottom:1px solid var(--border-soft);font-size:13px;color:var(--text)">Failing verifications with their trace<br><span class="vs">verification.results ⋈ spans on run_id</span></a><a href="#/elsewhere/Unmocked" style="display:block;padding:7px 14px;border-bottom:1px solid var(--border-soft);font-size:13px;color:var(--text)">Drift features over threshold<br><span class="vs">drift.result_features</span></a><a href="#/elsewhere/Unmocked" style="display:block;padding:7px 14px;border-bottom:1px solid var(--border-soft);font-size:13px;color:var(--text)">Who queried what<br><span class="vs">system.audit_log</span></a></div>
    </aside>
    <main style="display:flex;flex-direction:column;gap:16px;padding:16px 24px 24px;min-width:0">
      <div class="panel"><div class="ph"><span class="h">SQL</span><span class="vs">one read-only SELECT · ⌃Space completes tables, columns, functions</span></div><div class="mono sql" style="font-size:12.5px;line-height:21px;padding:12px 14px;background:var(--nav-surface);min-height:220px"><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">1</span><span style="white-space:pre"><span style="color:var(--declare)">SELECT</span> s.card_uid, </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">2</span><span style="white-space:pre">       <span style="color:var(--declare)">count</span>(*) <span style="color:var(--declare)">AS</span> calls, </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">3</span><span style="white-space:pre">       <span style="color:var(--declare)">count</span>(*) <span style="color:var(--declare)">FILTER</span> (<span style="color:var(--declare)">WHERE</span> s.status_code = <span style="color:var(--observe)">'error'</span>) <span style="color:var(--declare)">AS</span> errors, </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">4</span><span style="white-space:pre">       <span style="color:var(--declare)">approx_percentile_cont</span>(s.duration / <span style="color:var(--warn)">1e6</span>, <span style="color:var(--warn)">0.95</span>) <span style="color:var(--declare)">AS</span> p95_ms, </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">5</span><span style="white-space:pre">       <span style="color:var(--declare)">avg</span>(<span style="color:var(--declare)">CASE</span> v.verdict <span style="color:var(--declare)">WHEN</span> <span style="color:var(--observe)">'passed'</span> <span style="color:var(--declare)">THEN</span> <span style="color:var(--warn)">1.0</span> <span style="color:var(--declare)">ELSE</span> <span style="color:var(--warn)">0</span> <span style="color:var(--declare)">END</span>) <span style="color:var(--declare)">AS</span> pass_rate </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">6</span><span style="white-space:pre"><span style="color:var(--declare)">FROM</span> vala.traces.spans s </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">7</span><span style="white-space:pre"><span style="color:var(--declare)">JOIN</span> vala.verification.results v <span style="color:var(--declare)">ON</span> v.run_id = s.run_id <span style="color:var(--declare)">AND</span> v.card_uid = s.card_uid </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">8</span><span style="white-space:pre"><span style="color:var(--declare)">WHERE</span> s.name = <span style="color:var(--observe)">'agent.invoke'</span> </span></div><div style="display:grid;grid-template-columns:28px minmax(0,1fr);gap:10px"><span style="color:var(--muted);text-align:right">9</span><span style="white-space:pre"><span style="color:var(--declare)">GROUP BY</span> s.card_uid <span style="color:var(--declare)">ORDER BY</span> errors <span style="color:var(--declare)">DESC</span> </span></div><div style="display:grid;grid-template-columns:28px 1fr;gap:10px"><span style="color:var(--muted);text-align:right">10</span><span><span style="display:inline-block;width:7px;height:15px;background:var(--declare);vertical-align:middle"></span></span></div></div>
        <div class="mono" style="display:flex;gap:16px;padding:8px 14px;border-top:1px solid var(--border);font-size:11px;color:var(--muted)"><span>Time range applies to each table's time column</span><span style="margin-left:auto">one SELECT · SQL ≤ 64 KiB · server deadline 2 h · rows bounded by Limit</span></div></div>
      <div class="panel" style="flex:1;display:flex;flex-direction:column"><div style="display:flex;align-items:center;padding:0 16px;border-bottom:1px solid var(--border)"><nav style="display:flex" aria-label="Result views">{#each VIEWS as [v, label] (v)}<a class="tab" href={v === 'table' ? '#/query' : `#/query?view=${v}`} aria-current={view === v ? 'page' : undefined}>{label}</a>{/each}<span class="tab" aria-disabled="true" title="Query history is not available yet" style="opacity:.5;cursor:not-allowed">History</span></nav><span style="margin-left:auto"><span class="mono" style="font-size:11.5px;color:var(--muted)"><span style="color:var(--ok)">✓ success</span> · 12 rows · interactive</span></span></div>
        {#if view === 'chart'}
        <div style="display:flex;gap:10px;align-items:center;padding:12px 16px;border-bottom:1px solid var(--border);flex-wrap:wrap">
    <div role="group" aria-label="Chart type" style="display:inline-flex">{#each TYPES as [t, label], i (t)}<button type="button" class="btn" style="height:28px;{i ? 'margin-left:-1px;' : ''}{type === t ? 'background:var(--declare-soft);border-color:var(--selected-border)' : ''}" aria-pressed={type === t} disabled={t === 'timeseries' && !hasTime} title={t === 'timeseries' && !hasTime ? 'Needs a Timestamp column on x' : undefined} onclick={() => (type = t)}>{label}</button>{/each}</div>
    {#if type === 'bar'}<span class="chip">x · card_uid</span><span class="chip">y · p95_ms</span><span class="chip">unit · ms</span>{:else if type === 'stat'}<span class="chip">y · p95_ms</span><span class="chip">unit · ms</span>{/if}
    <span class="vs" style="margin-left:auto">the same 12 rows as Table · no re-query</span>
    </div>
  <div style="padding:16px"><Chart {input} executed={{ sql: SQL, params: [] }} result={{ state: 'populated', data: result }} /></div>
        {:else if view === 'details'}
        <div style="display:grid;grid-template-columns:minmax(0,1fr) minmax(0,1fr)">
    <section style="border-right:1px solid var(--border);min-width:0" aria-label="Terminal frame">
      <div class="ph"><span class="h">Terminal</span>{#if result.terminal.outcome === 'success'}<span class="ok">✓ success</span>{:else}<span class="neutral" style="color:var(--warn);border-color:var(--warn)">◐ degraded</span>{/if}</div>
      <dl class="kv pb" style="margin:0">
        <dt>outcome</dt><dd>{result.terminal.outcome}</dd>
        <dt>query_class</dt><dd>{result.terminal.query_class}</dd>
        <dt>row_count</dt><dd>{result.terminal.row_count}</dd>
        <dt>warnings</dt><dd>{result.terminal.warnings.length ? result.terminal.warnings.join(', ') : 'none'}</dd>
      </dl>
      <div class="ph" style="border-top:1px solid var(--border)"><span class="h">source_completion</span><span class="vs">one entry per source in the cut</span></div>
      <table><tbody><tr><th>source</th><th>outcome</th></tr>{#each result.terminal.source_completion as s (s.source)}<tr><td>{s.source} <span class="sub">{SOURCE[s.source]}</span></td><td>{#if s.outcome === 'complete'}<span class="ok">✓ complete</span>{:else}<span class="bad">✕ unavailable</span>{/if}</td></tr>{/each}</tbody></table>
    </section>
    <section style="min-width:0" aria-label="Request and columns">
      <div class="ph"><span class="h">Request</span><span class="vs">bifrost.query</span></div>
      <dl class="kv pb" style="margin:0">
        <dt>params</dt><dd>{request.params.length ? request.params.length : 'none'}</dd>
        <dt>deadline_ms</dt><dd>unset · server default 2 h</dd>
        <dt>max_rows</dt><dd>{request.max_rows.toLocaleString('en-US')} · the Limit control</dd>
        <dt>max_bytes</dt><dd>unset</dd>
      </dl>
      <div class="ph" style="border-top:1px solid var(--border)"><span class="h">Columns</span><span class="vs">{result.columns.length} · engine order</span></div>
      <table><tbody><tr><th>#</th><th>name</th><th>data_type</th><th>nullable</th></tr>{#each result.columns as c, i (i)}<tr><td class="sub">{i + 1}</td><td>{c.name}</td><td>{c.data_type}</td><td>{c.nullable ? 'yes' : 'no'}</td></tr>{/each}</tbody></table>
    </section>
  </div>
  <div class="ph" style="border-top:1px solid var(--border)"><span class="h">Run the same read</span><span class="vs">rows to stdout · terminal frame to stderr</span></div>
  <pre class="code" style="margin:12px 16px 16px">wyrd query --file q_07.sql --format jsonl   # server from WYRD_SERVER_URL</pre>
        {:else}
        <div role="region" aria-label="Result rows" tabindex="0" style="overflow-x:auto"><table class="grid"><thead><tr><th class="rn" scope="col"><span class="sr-only">Row</span></th>{#each result.columns as c, i (i)}<th scope="col" style:text-align={NUMERIC.test(c.data_type) ? 'right' : 'left'}>{c.name} <span class="sub">{c.data_type}</span></th>{/each}</tr></thead><tbody>{#each result.rows as row, r (r)}<tr><td class="rn">{r + 1}</td>{#each row as cell, i (i)}<td style:text-align={NUMERIC.test(result.columns[i].data_type) ? 'right' : 'left'}>{#if cell === null}<span class="sub">NULL</span>{:else}{cell}{/if}</td>{/each}</tr>{/each}</tbody></table></div><div class="mono" style="padding:10px 16px;font-size:11px;color:var(--muted);border-top:1px solid var(--border)">{result.terminal.row_count} rows · bounded by max_rows {request.max_rows.toLocaleString('en-US')}</div>
        {/if}</div>
    </main>
  </div>
</div>
