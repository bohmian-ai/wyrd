<!--
  The Observe Overview: what the tenant's Services did over one range, from
  the traces, logs and metrics they sent. Requests, errors and latency count
  observed root spans; a Service that sends no traces, or a signal the reader
  cannot read, says so instead of reading zero. Every control and link is a
  URL, so the selection survives reload, Back and a shared link, and each
  signal opens over the same range, Service and environment.
-->
<script lang="ts">
  import '$lib/console.css';
  import { goto, invalidateAll } from '$app/navigation';
  import { page } from '$app/state';
  import { Chart, fmtInstant, fmtNumber, parseInstant, type ActionIntent, type ChartProps, type Loaded, type QueryResult } from 'wyrd-ai-ui';
  import { OVERVIEW_SERVICES, validateIntent } from 'wyrd-ai-ui/loaders';
  import { fmtCompact, fmtSeconds } from '$lib/gateway';
  import { OVERVIEW_PRESETS, fromOverview, writeOverview, writeState, type HostFilter, type ObserveState, type OverviewState } from '$lib/observe-host';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  const SIGNALS = { traces: 'Traces', logs: 'Logs', metrics: 'Metrics' } as const;
  const LABELS: Record<string, string> = { '1h': '1 hour', '6h': '6 hours', '24h': '24 hours', '7d': '7 days' };
  /**
   * How far a live signal's or Service's newest record may trail the newest
   * record of the rest before it reads Delayed or stopped.
   * ponytail: one fixed lag for every range; a per-signal ingest SLO from the server when one exists.
   */
  const LAG = 15 * 60_000;
  type Signal = keyof typeof SIGNALS;
  type Row = { name: string; version: string | null; env: string | null; requests?: number; errors?: number; p95?: number; errorLogs?: number; latest: number; signals: Set<Signal> };

  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const sel = $derived(data.selection);
  const ov = $derived('overview' in data ? data.overview : undefined);

  /** A read's rows as records keyed by column name; none unless it is populated. */
  const records = (read: Loaded<QueryResult> | undefined) =>
    read?.state === 'populated' ? read.data.rows.map((row) => Object.fromEntries(read.data.columns.map((column, at) => [column.name, row[at]]))) : [];
  const unread = (read: Loaded<QueryResult> | undefined) => (read && (read.state === 'denied' || read.state === 'error') ? read : undefined);
  const why = (read: { state: string }) => (read.state === 'denied' ? 'Not readable' : 'Unavailable');
  const key = (record: Record<string, unknown>) => JSON.stringify([record.service_name, record.service_version, record.deployment_environment]);

  /** Traced rows in the server's order, then Services that send only logs, then only metrics. */
  const rows = $derived.by(() => {
    if (!ov) return [];
    const composed = new Map<string, Row>();
    const add = (record: Record<string, unknown>, signal: Signal) => {
      const at = key(record);
      const row = composed.get(at) ?? { name: String(record.service_name), version: (record.service_version as string | null) ?? null, env: (record.deployment_environment as string | null) ?? null, latest: 0, signals: new Set() };
      row.signals.add(signal);
      row.latest = Math.max(row.latest, parseInstant(record.latest));
      if (signal === 'traces') Object.assign(row, { requests: Number(record.requests), errors: Number(record.errors ?? 0), p95: record.p95_ms === null ? undefined : Number(record.p95_ms) });
      if (signal === 'logs') row.errorLogs = Number(record.error_logs);
      composed.set(at, row);
    };
    for (const record of records(ov.services)) add(record, 'traces');
    for (const record of records(ov.logs)) add(record, 'logs');
    for (const record of records(ov.metrics)) add(record, 'metrics');
    return [...composed.values()];
  });
  const totals = $derived(records(ov?.totals)[0]);
  const logTotals = $derived(records(ov?.logTotals)[0]);
  const sections = $derived(ov ? [ov.totals, ov.logTotals, ov.metrics] : []);
  const denied = $derived(sections.length > 0 && sections.every((each) => each.state === 'denied') ? (ov?.totals as { problem: { code: string } }) : undefined);
  const down = $derived(!denied && sections.length > 0 && sections.every((each) => unread(each)) ? (unread(ov?.totals) as { problem: { code: string } }) : undefined);
  const empty = $derived(ov !== undefined && Object.values(ov.choices).every((each) => each.state === 'empty'));
  const untraced = $derived([...new Set(rows.filter((row) => !row.signals.has('traces')).map((row) => row.name))]);
  const traced = $derived(new Set(rows.filter((row) => row.signals.has('traces')).map((row) => row.name)).size);
  const logged = $derived(new Set(rows.filter((row) => row.signals.has('logs')).map((row) => row.name)).size);
  const choices = $derived.by(() => {
    const all = ov ? Object.values(ov.choices).flatMap((each) => records(each)) : [];
    const sorted = (values: unknown[], chosen?: string) => [...new Set([...values.filter((each): each is string => typeof each === 'string'), ...(chosen ? [chosen] : [])])].sort();
    return { services: sorted(all.map((each) => each.service_name), sel.service), environments: sorted(all.map((each) => each.deployment_environment), sel.environment) };
  });
  /** Each row's newest record per signal it sends, from that signal's own read. */
  const seen = $derived.by(() => {
    const at = new Map<string, number>();
    if (ov) for (const [signal, read] of [['traces', ov.services], ['logs', ov.logs], ['metrics', ov.metrics]] as const) for (const record of records(read)) at.set(`${signal} ${key(record)}`, parseInstant(record.latest));
    return at;
  });
  const signalLatest = (signal: Signal, row: Row) => seen.get(`${signal} ${JSON.stringify([row.name, row.version, row.env])}`) ?? 0;
  /** Only a live preset can lag: an absolute range ends where the reader put it. */
  const live = $derived(!sel.from);
  const coverage = $derived.by(() => {
    const each = (['traces', 'logs', 'metrics'] as const).map((signal) => {
      const read = ov && { traces: ov.services, logs: ov.logs, metrics: ov.metrics }[signal];
      const reporting = rows.filter((row) => row.signals.has(signal));
      return { signal, unread: unread(read), reporting, latest: reporting.length ? Math.max(...reporting.map((row) => signalLatest(signal, row))) : undefined, silent: rows.filter((row) => !row.signals.has(signal)) };
    });
    const newest = Math.max(0, ...each.map((signal) => signal.latest ?? 0));
    return each.map((signal) => ({ ...signal, delayed: live && signal.latest !== undefined && signal.latest < newest - LAG }));
  });
  const delayed = $derived(coverage.filter((each) => each.delayed));
  const tracesThrough = $derived(coverage.find((each) => each.signal === 'traces' && each.delayed)?.latest);
  /** A live row whose newest record trails its signals' newest record from any Service has stopped sending. */
  const stopped = (row: Row) => live && [...row.signals].every((signal) => signalLatest(signal, row) < (coverage.find((each) => each.signal === signal)?.latest ?? 0) - LAG);
  const halted = $derived(rows.filter(stopped));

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
  const trends = $derived(
    ov
      ? [
          { chart: ov.requests, unit: 'spans', format: fmtCompact, note: `root spans per ${ov.bucket}${sel.environment ? '' : ', by environment'}` },
          { chart: captioned(ov.errorRate), unit: '% of spans', format: share, note: 'share of root spans with status Error' },
          { chart: ov.latency, unit: 'seconds', format: (value: number) => ms(value), note: 'root-span duration, p50 and p95' }
        ]
      : []
  );
  /** Milliseconds as `110 ms` or `1.2 s`. */
  const ms = (value: unknown) => fmtSeconds(Number(value) / 1000);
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
<div class="ui-admin">
<div class="work">
  <header class="pagehead">
    <div><h1>Observe</h1><p>What your services did at runtime, from the traces, logs and metrics they send.</p></div>
  </header>

  <nav class="tabs" aria-label="Observe signals" data-testid="observe-tabs">
    <a href={here({})} aria-current="page">Overview</a>
    {#each ['logs', 'metrics', 'traces'] as const as signal (signal)}<a href={signalHref(signal)}>{SIGNALS[signal]}</a>{/each}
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
  {:else if ov && denied}
    <div class="app-problem" data-state="unauthorized" data-testid="observe-denied">
      <strong>⊘ You can't read observed telemetry in {data.tenant.name}</strong>
      <p>Observe needs permission to read this workspace's traces, logs and metrics. Ask a workspace admin to grant it in Roles.</p>
      <code>{denied.problem.code}</code>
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
        {#each choices.environments as environment (environment)}<option value={environment}>{environment}</option>{/each}
      </select>
      <label class="sr-only" for="ob-service">Service</label>
      <select id="ob-service" class="app-input" value={sel.service ?? ''} onchange={pick('service')}>
        <option value="">All services</option>
        {#each choices.services as service (service)}<option value={service}>{service}</option>{/each}
      </select>
      {#if sel.environment || sel.service}<a class="app-control" href={here({ environment: undefined, service: undefined })}>Clear filters</a>{/if}
      <form method="POST" action="?/save{page.url.search ? `&${page.url.search.slice(1)}` : ''}">
        <button class="app-control" type="submit" data-testid="save-dashboard">Save as dashboard</button>
      </form>
      <span class="freshness" data-testid="observe-freshness">
        {#if delayed.length || halted.length}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Partial</span>{/if}
        <span>{sel.from ? `${clock(ov.range.from).replace(' UTC', '')} to ${clock(ov.range.to)}` : `Last ${LABELS[sel.last]} to ${hhmm(Date.parse(ov.range.to))} UTC`}</span>
      </span>
    </div>

    {#if down}
      <div class="app-problem" data-state="error" data-testid="observe-error">
        <strong>✕ Observe couldn't read telemetry</strong>
        <p>The telemetry store did not answer. Nothing is shown rather than a partial or zero count. Try again; if it persists, the server log names the failing read.</p>
        <code>{down.problem.code}</code>
        <p><button type="button" class="app-control" onclick={() => invalidateAll()} data-testid="observe-retry">Try again</button></p>
      </div>
    {:else if empty}
      <div class="card empty" data-testid="observe-empty">
        <b>No telemetry in this range</b>
        <p>Services appear here once they send OpenTelemetry traces, logs or metrics to this workspace with a <span class="mono">service.name</span>. Traffic, errors and latency come from traces; a service that sends only logs or metrics is listed without them.</p>
        <a class="app-control primary" href="{base}/observe">Send telemetry to Wyrd</a>
      </div>
    {:else if !rows.length && !unread(ov.services) && !unread(ov.logs) && !unread(ov.metrics)}
      <div class="card empty" data-testid="observe-no-match">
        <b>No service matches these filters</b>
        <p>Nothing was observed for {sel.service ?? 'any service'} in {sel.environment ?? 'any environment'} over this range. Choose another environment or service, or clear the filters.</p>
        <a class="app-control" href={here({ environment: undefined, service: undefined })}>Clear filters</a>
      </div>
    {:else}
      {#if delayed.length || halted.length}
        {@const current = coverage.filter((each) => !each.delayed && !each.unread && each.latest !== undefined).map((each) => SIGNALS[each.signal])}
        <div class="note warn" data-testid="observe-partial">
          <span class="g" aria-hidden="true">!</span>
          <div class="grow">
            {#each delayed as each (each.signal)}{SIGNALS[each.signal]} after {hhmm(each.latest ?? 0)} UTC have not arrived yet{each.signal === 'traces' ? ', so requests, errors and latency stop there; charts show the gap as missing, not zero' : ''}. {/each}
            {#if delayed.length && current.length}{current.join(' and ')} {current.length === 1 ? 'is' : 'are'} current. {/if}
            {#each halted as row (JSON.stringify([row.name, row.version, row.env]))}{row.name} in {row.env ?? 'no environment'} has sent nothing since {hhmm(row.latest)} UTC. {/each}
          </div>
        </div>
      {/if}

      <div class="stats" data-testid="observe-stats">
        <div class="stat" data-testid="stat-requests">
          {#if unread(ov.totals)}<span class="v">{why(ov.totals)}</span><span class="k mono">{unread(ov.totals)?.problem.code}</span>
          {:else}<span class="v">{totals ? fmtCompact(Number(totals.requests)) : '—'}</span><span class="k">Requests · root spans{tracesThrough === undefined ? '' : ` · through ${hhmm(tracesThrough)} UTC`}</span>{/if}
        </div>
        <div class="stat" data-testid="stat-errors">
          <span class="v">{totals ? pct(totals.error_rate) : '—'}</span><span class="k">{totals ? `${fmtNumber(Number(totals.errors))} root spans with status Error` : 'No traces'}</span>
        </div>
        <div class="stat" data-testid="stat-p95"><span class="v">{totals ? ms(totals.p95_ms) : '—'}</span><span class="k">p95 root-span duration</span></div>
        <div class="stat" data-testid="stat-logs">
          {#if unread(ov.logTotals)}<span class="v">{why(ov.logTotals)}</span><span class="k mono">{unread(ov.logTotals)?.problem.code}</span>
          {:else}<span class="v">{logTotals ? fmtCompact(Number(logTotals.error_logs)) : '—'}</span><span class="k">{logTotals ? 'Error logs · severity ERROR or above' : 'No logs'}</span>{/if}
        </div>
        <div class="stat" data-testid="stat-services"><span class="v">{rows.length}</span><span class="k">Services reporting any readable signal</span></div>
      </div>
      <p class="population muted small" data-testid="observe-population">
        Requests, errors and latency count root spans, the entry span of each trace, from {traced} {traced === 1 ? 'service' : 'services'} that send traces. They are the sampled traces Wyrd received, not all traffic.
        {#if untraced.length}{untraced.join(' and ')} {untraced.length === 1 ? 'sends' : 'send'} no traces and {untraced.length === 1 ? 'is' : 'are'} not counted in them.{/if}
        Error logs come from {logged} {logged === 1 ? 'service' : 'services'} that send logs.
      </p>

      {#if totals}
        <div class="grid3">
          {#each trends as tile (tile.chart.input.title)}
            <Chart {...tile.chart} input={{ ...tile.chart.input, unit: tile.unit }} trend note={tile.note} format={tile.format} {onaction} />
          {/each}
        </div>
      {/if}

      <section class="card" aria-labelledby="ob-services">
        <header>
          <h2 id="ob-services">Services</h2><span class="muted small">{sel.from ? 'This range' : LABELS[sel.last]}, most error spans first</span>
          <span class="right"><a class="app-control" href={signalHref('traces', undefined, [{ column: 'status_code', value: 2 }])}>Open failing traces</a></span>
        </header>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="tablewrap flat" role="region" aria-label="Services table" tabindex="0">
          <table>
            <thead>
              <tr><th>Service</th><th>Environment</th><th class="right">Requests</th><th class="right">Errors</th><th class="right">Error rate</th><th class="right">p95</th><th class="right">Error logs</th><th>Last signal</th><th>Open</th></tr>
            </thead>
            <tbody>
              {#each rows as row (JSON.stringify([row.name, row.version, row.env]))}
                <tr data-service={row.name} data-env={row.env ?? ''}>
                  <td class="svc"><a href={serviceHref(row)} data-testid="service-link">{row.name}</a>{#if row.version}{@const what = ov.descriptions[`${row.name}@${row.version}`]}<span class="muted small" data-testid="service-what">{#if what}{`${what} · `}{/if}<span class="mono">{row.version}</span></span>{/if}</td>
                  <td>{row.env ?? '—'}</td>
                  <td class="num">{#if row.requests !== undefined}{fmtNumber(row.requests)}{:else if unread(ov.services)}<span class="unknown">{why(ov.services)}</span>{:else}<span class="unknown">No traces</span>{/if}</td>
                  <td class="num">{row.errors === undefined ? '—' : fmtNumber(row.errors)}</td>
                  <td class="num">{row.requests ? pct(((row.errors ?? 0) * 100) / row.requests) : '—'}</td>
                  <td class="num">{row.p95 === undefined ? '—' : ms(row.p95)}</td>
                  <td class="num">{#if row.errorLogs !== undefined}{fmtNumber(row.errorLogs)}{:else if unread(ov.logs)}<span class="unknown">{why(ov.logs)}</span>{:else}<span class="unknown">No logs</span>{/if}</td>
                  <td class="nowrap">{#if stopped(row)}<span class="pill warn"><span class="g" aria-hidden="true">!</span>{ago(row.latest)}</span>{:else}<span class="muted">{ago(row.latest) === '0 min ago' ? 'now' : ago(row.latest)}</span>{/if}</td>
                  <td class="open">
                    {#each ['traces', 'logs', 'metrics'] as const as signal (signal)}
                      {#if row.signals.has(signal)}<a href={signalHref(signal, row)} data-testid="open-{signal}">{SIGNALS[signal]}</a>{/if}
                    {/each}
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
        <div class="cardfoot">
          <span>Figures are root spans and log records; "No traces" or "No logs" means the service sends no such signal, not zero.</span>
          {#if ov.truncated}<span data-testid="observe-truncated">More service versions were observed than listed: each signal lists its first {OVERVIEW_SERVICES}. Choose a service or environment to see the rest.</span>{/if}
        </div>
      </section>

      <div class="grid2 pair">
        <section class="card" aria-labelledby="ob-failures">
          <header><h2 id="ob-failures">Recent failures</h2><span class="muted small">root spans with status Error, newest first</span></header>
          <ul class="failures" data-testid="observe-failures">
            {#if unread(ov.failures)}
              <li class="muted">{why(ov.failures)} <span class="mono">{unread(ov.failures)?.problem.code}</span></li>
            {:else}
              {#each records(ov.failures) as failure (failure.trace_id)}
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
                <li class="muted">No failed root spans in this range{tracesThrough === undefined ? '' : ` received so far (traces through ${hhmm(tracesThrough)} UTC)`}.</li>
              {/each}
            {/if}
          </ul>
        </section>
        <section class="card" aria-labelledby="ob-coverage">
          <header><h2 id="ob-coverage">Signal coverage</h2><span class="muted small">for the services shown</span></header>
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div class="tablewrap flat" role="region" aria-label="Signal coverage table" tabindex="0">
            <table data-testid="observe-coverage">
              <thead><tr><th>Signal</th><th class="right">Services</th><th>Latest record</th><th>Not reporting</th></tr></thead>
              <tbody>
                {#each coverage as each (each.signal)}
                  <tr data-signal={each.signal}>
                    <td><a href={signalHref(each.signal)}>{SIGNALS[each.signal]}</a></td>
                    {#if each.unread}
                      <td colspan="3"><span class="unknown">{why(each.unread)}</span> <span class="mono">{each.unread.problem.code}</span></td>
                    {:else}
                      <td class="num">{each.reporting.length} of {rows.length}</td>
                      <td class="nowrap">
                        {#if each.latest === undefined}<span class="unknown">None in range</span>
                        {:else if each.delayed}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Delayed</span> <span class="mono">{hhmm(each.latest)} UTC</span>
                        {:else}<span class="mono">{hhmm(each.latest)} UTC</span>{/if}
                      </td>
                      <td class="small">{each.silent.map((row) => `${row.name} (${row.env ?? '—'})`).join(', ') || '—'}</td>
                    {/if}
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
          <div class="cardfoot"><span>Rows count service versions per environment. A missing signal is unknown, never counted as zero.</span></div>
        </section>
      </div>
    {/if}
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
  .nowrap { white-space: nowrap; }
  .small { font-size: 12px; }
  .unknown { color: var(--muted); font-style: italic; }
  .cardfoot { padding: 8px 20px; border-top: 1px solid var(--border-soft); font: 11px var(--font-mono); color: var(--muted); overflow-wrap: anywhere; display: flex; flex-wrap: wrap; gap: 4px 12px; }
  .stat .k.mono { display: block; overflow-wrap: anywhere; }
  .flat { border: 0; border-radius: 0; }
  .population { margin: -14px 0 20px; max-width: 920px; }
  .grid2 { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(440px, 100%), 1fr)); gap: 16px; margin-bottom: 24px; }
  .grid3 { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(320px, 100%), 1fr)); gap: 16px; margin-bottom: 24px; }
  .grid2 > .card { margin-bottom: 0; min-width: 0; }
  .grid3 > :global(.chart) { min-width: 0; }
  .svc a { font-weight: var(--weight-strong); }
  .svc a, .open a { color: var(--declare); text-decoration: none; }
  .svc > span { display: block; white-space: nowrap; }
  .pair { align-items: start; }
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
</style>
