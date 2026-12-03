<!--
  The Observe Overview: what the tenant's traced Services did over one range.
  Requests, errors and latency count observed root spans; each Service row
  counts its own entry spans. Each section is its own request to
  `overview/support` and renders as it settles; a newer selection or leaving
  the page cancels the requests in flight, and a signal the reader cannot
  read says so in that section instead of reading zero. Every control and link is a URL, so the selection survives
  reload, Back and a shared link, and each signal opens over the same range,
  Service and environment.
-->
<script lang="ts">
  import '$lib/console.css';
  import { onDestroy, untrack } from 'svelte';
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { Chart, fmtInstant, fmtNumber, parseInstant, type ActionIntent, type ChartProps, type Loaded, type QueryResult } from 'wyrd-ai-ui';
  import { OVERVIEW_SECTIONS, OVERVIEW_SERVICES, failed, validateIntent, type OverviewSection, type OverviewSectionProps } from 'wyrd-ai-ui/loaders';
  import { fmtCompact, fmtSeconds } from '$lib/gateway';
  import { OVERVIEW_PRESETS, fromOverview, writeOverview, writeState, type HostFilter, type ObserveState, type OverviewState } from '$lib/observe-host';
  import { Streamed } from '$lib/streamed.svelte';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  const SIGNALS = { traces: 'Traces', logs: 'Logs', metrics: 'Metrics' } as const;
  const LABELS: Record<string, string> = { '1h': '1 hour', '6h': '6 hours', '24h': '24 hours', '7d': '7 days' };
  type Signal = keyof typeof SIGNALS;
  type Row = { name: string; version: string | null; env: string | null; requests: number; errors: number; rate: number | null; p95?: number };

  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const sel = $derived(data.selection);
  const ov = $derived('overview' in data ? data.overview : undefined);

  /** Each section's newest read: a newer selection cancels the one it supersedes, and a superseded answer never replaces it. */
  const reads = Object.fromEntries(OVERVIEW_SECTIONS.map((name) => [name, new Streamed()])) as { [S in OverviewSection]: Streamed<OverviewSectionProps<S>> };
  /** Read every section for the selection under the range the load resolved, each in its own request. */
  $effect(() => {
    if (!ov) return;
    const search = writeOverview({ ...sel, from: ov.range.from, to: ov.range.to });
    untrack(() => {
      for (const name of OVERVIEW_SECTIONS) {
        const href = `${base}/observe/overview/support?${search}&section=${name}`;
        void reads[name].read(href, href);
      }
    });
  });
  onDestroy(() => OVERVIEW_SECTIONS.forEach((name) => reads[name].stop()));
  /** A section's answer for the current selection, its refusal as a failed read, or `undefined` while it is read. */
  function settled<S extends OverviewSection>(name: S): OverviewSectionProps<S> | Loaded<never> | undefined {
    const read = reads[name];
    if (read.pending) return undefined;
    return read.value ?? (read.problem ? failed(read.problem) : undefined);
  }
  /** A trend's chart for the current selection, or `undefined` while it is read. */
  function trend(name: 'requests' | 'errorRate' | 'latency', input: ChartProps['input']): ChartProps | undefined {
    const read = settled(name);
    return read === undefined || 'input' in read ? read : { input, result: read };
  }
  /** A count's, list's or selector's rows for the current selection, or `undefined` while they are read. */
  const rows = (name: Exclude<OverviewSection, 'requests' | 'errorRate' | 'latency'>) => settled(name) as Loaded<QueryResult> | undefined;
  const totals = $derived(rows('totals'));
  const logTotals = $derived(rows('logTotals'));
  const serviceCount = $derived(rows('serviceCount'));
  const services = $derived(rows('services'));
  const failures = $derived(rows('failures'));

  /** A read's rows as records keyed by column name; none unless it is populated. */
  const records = (read: Loaded<QueryResult> | undefined) =>
    read?.state === 'populated' ? read.data.rows.map((row) => Object.fromEntries(read.data.columns.map((column, at) => [column.name, row[at]]))) : [];
  const unread = (read: Loaded<QueryResult> | undefined) => (read && (read.state === 'denied' || read.state === 'error') ? read : undefined);
  const why = (read: { state: string }) => (read.state === 'denied' ? 'Not readable' : 'Unavailable');
  const rowsOf = (read: Loaded<QueryResult>): Row[] =>
    records(read).map((record) => ({
      name: String(record.service_name),
      version: (record.service_version as string | null) ?? null,
      env: (record.deployment_environment as string | null) ?? null,
      requests: Number(record.requests),
      errors: Number(record.errors ?? 0),
      rate: record.error_rate === null ? null : Number(record.error_rate),
      p95: record.p95_ms === null ? undefined : Number(record.p95_ms)
    }));
  /** A selector's choices: what its read listed, and always the current selection, so the control shows it before and whatever the read answers. */
  const listed = (read: Loaded<QueryResult> | undefined, column: string, chosen?: string) =>
    [...new Set([...records(read).map((each) => each[column]).filter((each): each is string => typeof each === 'string'), ...(chosen ? [chosen] : [])])].sort();

  const here = (next: Partial<OverviewState>) => `?${writeOverview({ ...sel, ...next })}`;
  const pick = (field: 'service' | 'environment') => (event: Event) => goto(here({ [field]: (event.currentTarget as HTMLSelectElement).value || undefined }), { keepFocus: true, noScroll: true });
  /** A signal page over the Overview's range and selection, narrowed to `row` and by `where`. */
  const signalHref = (signal: Signal, row?: Row, where: HostFilter[] = [], more: Partial<ObserveState> = {}) => {
    const chosen = row ? { ...sel, service: row.name, environment: row.env ?? undefined } : sel;
    return `${base}/observe?${writeState({ ...fromOverview(chosen, ov?.range ?? { from: '', to: '' }, signal, where), ...more })}`;
  };
  const serviceHref = (row: Row) =>
    row.version ? `${base}/cards/detail?${new URLSearchParams({ kind: 'Service', name: row.name, version: row.version })}` : `${base}/cards?${new URLSearchParams({ kind: 'Service', q: row.name })}`;
  const pct = (value: unknown) => `${fmtNumber(Math.round(Number(value) * 10) / 10)}%`;
  /** A trend's percent, whole from ten up. */
  const share = (value: number) => `${value.toFixed(value >= 10 ? 0 : 1)}%`;
  const hhmm = (ms: number) => new Date(ms).toISOString().slice(11, 16);
  /** How long ago an instant was, to the nearest minute, hour or day. */
  const ago = (at: number) => {
    const minutes = Math.max(0, Math.round((Date.now() - at) / 60_000));
    return minutes < 60 ? `${minutes} min ago` : minutes < 1440 ? `${Math.round(minutes / 60)} h ago` : `${Math.round(minutes / 1440)} d ago`;
  };
  /** The Error rate chart with its series named as the reader reads it; its SQL keeps the `error_rate` column. */
  const captioned = (chart: ChartProps): ChartProps => {
    const result = chart.result.state === 'populated' || chart.result.state === 'empty'
      ? { ...chart.result, data: { ...chart.result.data, columns: chart.result.data.columns.map((column) => (column.name === 'error_rate' ? { ...column, name: 'Error rate' } : column)) } }
      : chart.result;
    return { ...chart, input: { ...chart.input, y: ['Error rate'] } as ChartProps['input'], result };
  };
  /** Milliseconds as `110 ms` or `1.2 s`. */
  const ms = (value: unknown) => fmtSeconds(Number(value) / 1000);
  const loading = (title: string, unit: string): ChartProps['input'] => ({ type: 'timeseries', title, sql: '', x: 'at', y: [], unit });
  const trends = $derived.by(() => {
    if (!ov) return [];
    const errorRate = trend('errorRate', loading('Error rate', '% of spans'));
    return [
      { title: 'Requests', chart: trend('requests', loading('Requests', 'spans')), unit: 'spans', format: fmtCompact, note: `root spans per ${ov.bucket}${sel.environment ? '' : ', by environment'}` },
      { title: 'Error rate', chart: errorRate && captioned(errorRate), unit: '% of spans', format: share, note: 'share of root spans with status Error' },
      { title: 'Latency', chart: trend('latency', loading('Latency', 'seconds')), unit: 'seconds', format: (value: number) => ms(value), note: 'root-span duration, p50 and p95' }
    ];
  });
  const clock = (value: string) => fmtInstant(Date.parse(value));
  /** A brushed range narrows every section, keeping the preset a range change returns to; Open in Query opens the chart's own SQL and binds, returning here. */
  const onaction = (intent: ActionIntent) => {
    const valid = validateIntent('Chart', intent);
    if ('code' in valid) return;
    if (valid.name === 'chart.open_in_query') {
      const { sql, params } = valid.input as NonNullable<ChartProps['executed']>;
      void goto(`${base}/query?${new URLSearchParams({ sql, params: JSON.stringify(params), back: `${page.url.pathname}${page.url.search}` })}`);
    } else if (valid.name === 'chart.range') {
      const { from, to } = valid.input as { from: string; to: string };
      void goto(here({ from, to }), { keepFocus: true, noScroll: true });
    }
  };
</script>

<svelte:head><title>Observe · {data.tenant.name} · Wyrd</title></svelte:head>

{#snippet stat(testid: string, read: Loaded<QueryResult>, value: (record: Record<string, unknown>) => string, key: (record: Record<string, unknown> | undefined) => string)}
  <div class="stat" data-testid="stat-{testid}">
    {#if unread(read)}<span class="v">{why(read)}</span><span class="k mono">{unread(read)?.problem.code}</span>
    {:else}{@const record = records(read)[0]}<span class="v">{record ? value(record) : '—'}</span><span class="k">{key(record)}</span>{/if}
  </div>
{/snippet}

{#snippet pending(testid: string, key: string)}
  <div class="stat" data-testid="stat-{testid}" aria-busy="true"><span class="v">…</span><span class="k">{key}</span></div>
{/snippet}

<div class="ui-admin">
<div class="work">
  <header class="pagehead">
    <div><h1>Observe</h1><p>What your services did at runtime, from the traces, logs and metrics they send.</p></div>
  </header>

  <nav class="tabs" aria-label="Observe signals" data-testid="observe-tabs">
    <a href={here({})} aria-current="page">Overview</a>
    {#each ['logs', 'metrics', 'traces'] as const as signal (signal)}<a href={signalHref(signal)}>{SIGNALS[signal]}</a>{/each}
    <a href="{base}/rum">Browser</a>
    <a href="{base}/observe/dashboards">Dashboards</a>
  </nav>

  {#if form?.problem}
    <div class="app-problem" role="alert" data-state={form.problem.status === 403 ? 'unauthorized' : 'error'} data-testid="save-problem">
      <strong>{form.problem.status === 403 ? '⊘' : '✕'} This Overview was not saved as a dashboard</strong>
      <p>{form.problem.title}</p>
      <code>{form.problem.code}</code>
    </div>
  {/if}

  {#if 'problem' in data && data.problem}
    <div class="app-problem" data-state="error" data-testid="observe-error">
      <strong>✕ This range can't be read</strong>
      <p>{data.problem.title}</p>
      <code>{data.problem.code}</code>
    </div>
  {:else if ov}
    <div class="toolbar" data-testid="observe-toolbar">
      <nav class="seg" aria-label="Range">
        {#each OVERVIEW_PRESETS as preset (preset)}
          <a href={here({ last: preset, from: undefined, to: undefined })} aria-current={!sel.from && sel.last === preset ? 'true' : undefined} title="Last {LABELS[preset]}">{preset}</a>
        {/each}
      </nav>
      <label class="sr-only" for="ob-env">Environment</label>
      <select id="ob-env" class="app-input" value={sel.environment ?? ''} onchange={pick('environment')}>
        <option value="">All environments</option>
        {#each listed(rows('environmentChoices'), 'deployment_environment', sel.environment) as environment (environment)}<option value={environment}>{environment}</option>{/each}
      </select>
      <label class="sr-only" for="ob-service">Service</label>
      <select id="ob-service" class="app-input" value={sel.service ?? ''} onchange={pick('service')}>
        <option value="">All services</option>
        {#each listed(rows('serviceChoices'), 'service_name', sel.service) as service (service)}<option value={service}>{service}</option>{/each}
      </select>
      {#if sel.environment || sel.service}<a class="app-control" href={here({ environment: undefined, service: undefined })}>Clear filters</a>{/if}
      <form method="POST" action="?/save{page.url.search ? `&${page.url.search.slice(1)}` : ''}">
        <button class="app-control" type="submit" data-testid="save-dashboard">Save as dashboard</button>
      </form>
      <span class="freshness" data-testid="observe-freshness">
        <span>{sel.from ? `${clock(ov.range.from).replace(' UTC', '')} to ${clock(ov.range.to)}` : `Last ${LABELS[sel.last]} to ${hhmm(Date.parse(ov.range.to))} UTC`}</span>
      </span>
    </div>

    <div class="stats" data-testid="observe-stats">
      {#if !totals}
        {@render pending('requests', 'Requests · root spans')}{@render pending('errors', 'Root spans with status Error')}{@render pending('p95', 'p95 root-span duration')}
      {:else}
        {@render stat('requests', totals, (record) => fmtCompact(Number(record.requests)), () => 'Requests · root spans')}
        {@render stat('errors', totals, (record) => pct(record.error_rate), (record) => (record ? `${fmtNumber(Number(record.errors))} root spans with status Error` : 'No traces'))}
        {@render stat('p95', totals, (record) => ms(record.p95_ms), () => 'p95 root-span duration')}
      {/if}
      {#if !logTotals}
        {@render pending('logs', 'Error logs · severity ERROR or above')}
      {:else}
        {@render stat('logs', logTotals, (record) => fmtCompact(Number(record.error_logs)), (record) => (record ? 'Error logs · severity ERROR or above' : 'No logs'))}
      {/if}
      {#if !serviceCount}
        {@render pending('services', 'Traced services')}
      {:else}
        {@render stat('services', serviceCount, (record) => fmtNumber(Number(record.services)), () => 'Traced services')}
      {/if}
    </div>

    <div class="grid3">
      {#each trends as tile (tile.title)}
        {#if !tile.chart}
          <Chart input={loading(tile.title, tile.unit)} result={{ state: 'loading' }} trend note={tile.note} />
        {:else}
          <Chart {...tile.chart} input={{ ...tile.chart.input, unit: tile.unit }} trend note={tile.note} format={tile.format} {onaction} />
        {/if}
      {/each}
    </div>

    <section class="card" aria-labelledby="ob-services">
      <header>
        <h2 id="ob-services">Services</h2><span class="muted small">{sel.from ? 'This range' : LABELS[sel.last]}, highest error rate first</span>
        <span class="right"><a class="app-control" href={signalHref('traces', undefined, [{ column: 'status_code', value: 2 }])}>Open failing traces</a></span>
      </header>
      {#if !services}
        <p class="muted pad" aria-busy="true">Reading services…</p>
      {:else}
        {@const shown = rowsOf(services)}
        {#if services.state === 'empty' && !sel.service && !sel.environment}
          <div class="empty" data-testid="observe-empty">
            <b>No traces in this range</b>
            <p>Services appear here once they send OpenTelemetry traces to this workspace with a <span class="mono">service.name</span>. Logs and metrics are on their own tabs.</p>
            <a class="app-control primary" href="{base}/observe">Send telemetry to Wyrd</a>
          </div>
        {:else if services.state === 'empty'}
          <div class="empty" data-testid="observe-no-match">
            <b>No service matches these filters</b>
            <p>Nothing was observed for {sel.service ?? 'any service'} in {sel.environment ?? 'any environment'} over this range. Choose another environment or service, or clear the filters.</p>
            <a class="app-control" href={here({ environment: undefined, service: undefined })}>Clear filters</a>
          </div>
        {:else}
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div class="tablewrap flat" role="region" aria-label="Services table" tabindex="0">
            <table>
              <thead>
                <tr><th>Service</th><th>Environment</th><th class="right">Requests</th><th class="right">Errors</th><th class="right">Error rate</th><th class="right">p95</th><th>Open</th></tr>
              </thead>
              <tbody>
                {#if unread(services)}
                  <tr><td colspan="7"><span class="unknown">{why(services)}</span> <span class="mono">{unread(services)?.problem.code}</span></td></tr>
                {/if}
                {#each shown as row (JSON.stringify([row.name, row.version, row.env]))}
                  <tr data-service={row.name} data-env={row.env ?? ''}>
                    <td class="svc"><a href={serviceHref(row)} data-testid="service-link" title={row.name}>{row.name}</a>{#if row.version}<span class="muted small mono">{row.version}</span>{/if}</td>
                    <td>{row.env ?? '—'}</td>
                    <td class="num">{fmtNumber(row.requests)}</td>
                    <td class="num">{fmtNumber(row.errors)}</td>
                    <td class="num">{row.rate === null ? '—' : pct(row.rate)}</td>
                    <td class="num">{row.p95 === undefined ? '—' : ms(row.p95)}</td>
                    <td class="open">
                      {#each ['traces', 'logs'] as const as signal (signal)}<a href={signalHref(signal, row)} data-testid="open-{signal}">{SIGNALS[signal]}</a>{/each}
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {/if}
      {/if}
      <div class="cardfoot">
        <span>Each service counts its entry spans: its server and consumer spans, and the traces it starts. At most {OVERVIEW_SERVICES} service versions are listed; choose a service or environment to see others.</span>
      </div>
    </section>

    <section class="card" aria-labelledby="ob-failures">
      <header><h2 id="ob-failures">Recent failures</h2><span class="muted small">root spans with status Error, newest first</span></header>
      <ul class="failures" data-testid="observe-failures">
        {#if !failures}
          <li class="muted" aria-busy="true">Reading failures…</li>
        {:else}
          {#if unread(failures)}
            <li class="muted">{why(failures)} <span class="mono">{unread(failures)?.problem.code}</span></li>
          {:else}
            {#each records(failures) as failure (`${failure.trace_id} ${failure.span_id}`)}
              {@const trace = String(failure.trace_id)}
              <li>
                <div class="what"><b>{failure.name}</b><span class="muted small">{failure.service_name} · {failure.deployment_environment ?? '—'} · {ago(parseInstant(failure.start_time_unix_nano))} · {ms(failure.duration_ms)}</span></div>
                {#if failure.status_message}<div class="why"><span class="g" aria-hidden="true">✕</span>{failure.status_message}</div>{/if}
                <div class="links">
                  <a href={signalHref('traces', undefined, [], { trace })} data-testid="failure-trace">Trace</a>
                  <a href={signalHref('logs', undefined, [{ column: 'trace_id', value: trace }])}>Logs</a>
                  <span class="mono muted">{trace.slice(0, 8)}…</span>
                </div>
              </li>
            {:else}
              <li class="muted">No failed root spans in this range.</li>
            {/each}
          {/if}
        {/if}
      </ul>
    </section>
  {/if}
</div>
</div>

<style>
  /* The approved mock's Overview classes that the shared console stylesheet does not carry. */
  .ui-admin :global(.sr-only) { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); white-space: nowrap; }
  .tabs { display: flex; gap: 22px; border-bottom: 1px solid var(--border); margin-bottom: 20px; overflow-x: auto; }
  .tabs a { padding: 8px 2px; color: var(--muted); text-decoration: none; font-size: 14px; white-space: nowrap; }
  .tabs a:hover { color: var(--text); }
  .tabs a[aria-current='page'] { color: var(--text); font-weight: var(--weight-strong); box-shadow: inset 0 -2px 0 var(--declare); }
  .seg { max-width: 100%; overflow-x: auto; }
  .seg a { white-space: nowrap; }
  .freshness { font: 12px var(--font-mono); color: var(--muted); display: flex; flex-wrap: wrap; gap: 4px 14px; align-items: center; }
  .num { text-align: right; font-variant-numeric: tabular-nums; white-space: nowrap; }
  .small { font-size: 12px; }
  .unknown { color: var(--muted); font-style: italic; }
  .cardfoot { padding: 8px 20px; border-top: 1px solid var(--border-soft); font: 11px var(--font-mono); color: var(--muted); overflow-wrap: anywhere; display: flex; flex-wrap: wrap; gap: 4px 12px; }
  .stat .k.mono { display: block; overflow-wrap: anywhere; }
  .flat { border: 0; border-radius: 0; }
  .grid3 { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(320px, 100%), 1fr)); gap: 16px; margin-bottom: 24px; }
  .grid3 > :global(.chart) { min-width: 0; }
  .svc a { font-weight: var(--weight-strong); }
  /* A long Service name keeps its row one line high, ending in an ellipsis; its title names it in full. */
  .svc a { display: block; max-width: min(32ch, 40vw); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .svc a, .open a { color: var(--declare); text-decoration: none; }
  .svc > span { display: block; white-space: nowrap; }
  td { padding: 10px 16px; }
  .open { white-space: nowrap; }
  .open a + a { margin-left: 12px; }
  .failures { display: grid; }
  .failures li { display: grid; gap: 4px; padding: 12px 20px; border-top: 1px solid var(--border-soft); font-size: 13px; }
  .failures li:first-child { border-top: 0; }
  .what { display: flex; flex-wrap: wrap; gap: 2px 10px; align-items: baseline; }
  .what b { font-size: 14px; }
  .why { display: flex; gap: 6px; overflow-wrap: anywhere; }
  .why .g { color: var(--danger); font-weight: 700; }
  .links { display: flex; gap: 12px; align-items: baseline; }
  .card > header .right { margin-left: auto; }
  .pad { padding: 12px 20px; }
</style>
