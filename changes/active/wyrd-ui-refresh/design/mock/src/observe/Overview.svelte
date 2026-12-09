<!--
  Observe → Overview: what the workspace's services did at runtime over one range, from the traces, logs and metrics
  they send. Range, environment and service are in the URL and apply to every figure. Requests, errors and latency
  count root spans, so a service that sends no traces reads "No traces", never 0; a bucket with no sample is a gap.
  Services open their Service Card; every signal link opens Logs, Metrics or Traces with the same filters.
  Nothing here judges a service: no targets, SLOs or verdicts, only what was observed.
-->
<script>
  import LineChart from '../admin/LineChart.svelte';
  import { env, loc, here, href } from '../admin/state.svelte.js';
  import { fmtClock, fmtCompact, fmtDay, fmtDuration, fmtInt, fmtPct } from '../admin/format.js';
  import { DEFAULT_RANGE, ENVIRONMENTS, NOW, RANGES, SERVICE_NAMES, SIGNALS, overview, serviceHref, signalHref } from './observe-data.js';

  const range = $derived(RANGES[loc.params.range] ? loc.params.range : DEFAULT_RANGE);
  const environment = $derived(ENVIRONMENTS.includes(loc.params.environment) ? loc.params.environment : 'all');
  const service = $derived(SERVICE_NAMES.includes(loc.params.service) ? loc.params.service : 'all');
  const partial = $derived(env.observe === 'partial');
  const o = $derived(overview(range, environment, service, partial));
  const filters = $derived({ range: range === DEFAULT_RANGE ? null : range, environment: environment === 'all' ? null : environment, service: service === 'all' ? null : service });
  const xFormat = $derived(range === '7d' ? fmtDay : fmtClock);
  const traces = $derived(o.coverage.find((c) => c.signal === 'traces'));
  const through = $derived(partial ? ` · through ${fmtClock(traces.latest)} UTC` : '');
  const untraced = $derived([...new Set(o.rows.filter((r) => !r.signals.traces).map((r) => r.name))]);
  const ago = (ms) => { const m = Math.round((NOW - ms) / 60_000); return m < 60 ? `${m} min ago` : m < 1440 ? `${Math.round(m / 60)} h ago` : `${Math.round(m / 1440)} d ago`; };
  const pick = (key) => (event) => { location.hash = here({ [key]: event.currentTarget.value === 'all' ? null : event.currentTarget.value }); };
  const pct = (v) => `${v.toFixed(v >= 10 ? 0 : 1)}%`;
</script>

<header class="pagehead">
  <div><h1>Observe</h1><p>What your services did at runtime, from the traces, logs and metrics they send.</p></div>
</header>

<nav class="tabs" aria-label="Observe signals" data-testid="observe-tabs">
  <a href={here({})} aria-current="page">Overview</a>
  {#each ['logs', 'metrics', 'traces'] as s (s)}<a href={signalHref(s, filters)}>{SIGNALS[s]}</a>{/each}
</nav>

{#if env.observe === 'denied'}
  <div class="app-problem" data-state="unauthorized" data-testid="observe-denied">
    <strong>⊘ You can't read observed telemetry in ui-live</strong>
    <p>Observe needs permission to read this workspace's traces, logs and metrics. Ask a workspace admin to grant it in Roles.</p>
    <code>WYRD_PERMISSION_403_DENIED_RBAC</code>
  </div>
{:else}
  <div class="toolbar" data-testid="observe-toolbar">
    <nav class="seg" aria-label="Range">
      {#each Object.keys(RANGES) as key (key)}<a href={here({ range: key === DEFAULT_RANGE ? null : key })} aria-current={range === key ? 'true' : undefined} title="Last {RANGES[key].label}">{key}</a>{/each}
    </nav>
    <label class="sr-only" for="ob-env">Environment</label>
    <select id="ob-env" class="app-input" value={environment} onchange={pick('environment')}>
      <option value="all">All environments</option>
      {#each ENVIRONMENTS as e (e)}<option value={e}>{e}</option>{/each}
    </select>
    <label class="sr-only" for="ob-service">Service</label>
    <select id="ob-service" class="app-input" value={service} onchange={pick('service')}>
      <option value="all">All services</option>
      {#each SERVICE_NAMES as s (s)}<option value={s}>{s}</option>{/each}
    </select>
    {#if environment !== 'all' || service !== 'all'}<a class="app-control" href={here({ environment: null, service: null })}>Clear filters</a>{/if}
    <span class="freshness" data-testid="observe-freshness">
      {#if env.observe === 'error'}
        <span>Last {RANGES[range].label}</span>
      {:else}
        {#if partial}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Partial</span>{/if}
        <span>Last {RANGES[range].label} to {fmtClock(NOW)} UTC</span>
      {/if}
      <span class="sample">Sample telemetry</span>
    </span>
  </div>

  {#if env.observe === 'error'}
    <div class="app-problem" data-state="error" data-testid="observe-error">
      <strong>✕ Observe couldn't read telemetry</strong>
      <p>The telemetry store did not answer. Nothing is shown rather than a partial or zero count. Try again; if it persists, the server log names the failing read.</p>
      <code>WYRD_SERVER_503_SERVICE_UNAVAILABLE</code>
      <p><button type="button" class="app-control" onclick={() => location.reload()}>Try again</button></p>
    </div>
  {:else if env.observe === 'empty'}
    <div class="card empty" data-testid="observe-empty">
      <b>No telemetry in ui-live yet</b>
      <p>Services appear here once they send OpenTelemetry traces, logs or metrics to this workspace with a <span class="mono">service.name</span>. Traffic, errors and latency come from traces; a service that sends only logs or metrics is listed without them.</p>
      <a class="app-control primary" href={href('observe/setup')}>Send telemetry to Wyrd</a>
    </div>
  {:else if !o.rows.length}
    <div class="card empty" data-testid="observe-no-match">
      <b>No service matches these filters</b>
      <p>{service} does not report in {environment}. Choose another environment or service, or clear the filters.</p>
      <a class="app-control" href={here({ environment: null, service: null })}>Clear filters</a>
    </div>
  {:else}
    {#if partial}
      <div class="note warn" data-testid="observe-partial">
        <span class="g" aria-hidden="true">!</span>
        <div class="grow">Traces after {fmtClock(traces.latest)} UTC have not arrived yet, so requests, errors and latency stop there; charts show the gap as missing, not zero. Logs and metrics are current. retrieval-api in staging has sent nothing since {fmtClock(o.rows.find((r) => r.stopped)?.lastSeen ?? NOW)} UTC.</div>
      </div>
    {/if}

    <div class="stats" data-testid="observe-stats">
      <div class="stat" data-testid="stat-requests" data-value={o.totals.requests ?? ''}><span class="v">{o.totals.requests === null ? '—' : fmtCompact(o.totals.requests)}</span><span class="k">Requests · root spans{through}</span></div>
      <div class="stat" data-testid="stat-errors"><span class="v">{o.totals.errorRate === null ? '—' : fmtPct(o.totals.errorRate)}</span><span class="k">{o.totals.errors === null ? 'No traces' : `${fmtInt(o.totals.errors)} root spans with status Error`}</span></div>
      <div class="stat" data-testid="stat-p95"><span class="v">{o.totals.p95 === null ? '—' : fmtDuration(o.totals.p95)}</span><span class="k">p95 root-span duration</span></div>
      <div class="stat" data-testid="stat-logs"><span class="v">{o.totals.errorLogs === null ? '—' : fmtCompact(o.totals.errorLogs)}</span><span class="k">Error logs · severity ERROR or above</span></div>
      <div class="stat" data-testid="stat-services"><span class="v">{o.totals.services}</span><span class="k">Services reporting any signal</span></div>
    </div>
    <p class="population muted small" data-testid="observe-population">
      Requests, errors and latency count root spans, the entry span of each trace, from {o.totals.tracedServices} {o.totals.tracedServices === 1 ? 'service' : 'services'} that send traces.
      {#if untraced.length}{untraced.join(' and ')} {untraced.length === 1 ? 'sends' : 'send'} no traces and {untraced.length === 1 ? 'is' : 'are'} not counted in them.{/if}
      Error logs come from {o.totals.loggedServices} {o.totals.loggedServices === 1 ? 'service' : 'services'} that send logs.
    </p>

    {#if o.totals.tracedServices}
      <div class="grid3">
        <section class="card" aria-labelledby="ob-traffic">
          <header><h2 id="ob-traffic">Requests</h2><span class="muted small">root spans per {RANGES[range].per}{environment === 'all' ? ', by environment' : ''}</span></header>
          <div class="cardbody"><LineChart label="Requests" x={o.x} series={o.requestsBy} {xFormat} yFormat={fmtCompact} unit="spans" height={140} /></div>
        </section>
        <section class="card" aria-labelledby="ob-errors">
          <header><h2 id="ob-errors">Error rate</h2><span class="muted small">share of root spans with status Error</span></header>
          <div class="cardbody"><LineChart label="Error rate" x={o.x} series={o.errorRate} {xFormat} yFormat={pct} unit="% of spans" height={140} /></div>
        </section>
        <section class="card" aria-labelledby="ob-latency">
          <header><h2 id="ob-latency">Latency</h2><span class="muted small">root-span duration, p50 and p95</span></header>
          <div class="cardbody"><LineChart label="Latency" x={o.x} series={o.latency} {xFormat} yFormat={(v) => fmtDuration(v)} unit="seconds" height={140} /></div>
        </section>
      </div>
    {/if}

    <section class="card" aria-labelledby="ob-services">
      <header>
        <h2 id="ob-services">Services</h2><span class="muted small">{RANGES[range].label}, most error spans first</span>
        <span class="right"><a class="app-control" href={signalHref('traces', { ...filters, status: 'error' })}>Open failing traces</a></span>
      </header>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="tablewrap flat" role="region" aria-label="Services" tabindex="0">
        <table>
          <thead>
            <tr><th>Service</th><th>Environment</th><th class="right">Requests</th><th class="right">Errors</th><th class="right">Error rate</th><th class="right">p95</th><th class="right">Error logs</th><th>Last signal</th><th>Open</th></tr>
          </thead>
          <tbody>
            {#each o.rows as r (r.name + r.env)}
              {@const f = { ...filters, service: r.name, environment: r.env }}
              <tr data-service={r.name} data-env={r.env}>
                <td class="svc"><a href={serviceHref(r)} data-testid="service-link">{r.name}</a><span class="muted small">{r.what} · <span class="mono">{r.version}</span></span></td>
                <td>{r.env}</td>
                <td class="num" data-metric="requests" data-value={r.requests ?? ''}>{#if r.requests === null}<span class="unknown">No traces</span>{:else}{fmtInt(r.requests)}{/if}</td>
                <td class="num">{r.errors === null ? '—' : fmtInt(r.errors)}</td>
                <td class="num">{r.errorRate === null ? '—' : fmtPct(r.errorRate)}</td>
                <td class="num">{r.p95Range === null ? '—' : fmtDuration(r.p95Range)}</td>
                <td class="num">{#if r.errorLogs === null}<span class="unknown">No logs</span>{:else}{fmtInt(r.errorLogs)}{/if}</td>
                <td class="nowrap">{#if r.stopped}<span class="pill warn"><span class="g" aria-hidden="true">!</span>{ago(r.lastSeen)}</span>{:else}<span class="muted">{ago(r.lastSeen) === '0 min ago' ? 'now' : ago(r.lastSeen)}</span>{/if}</td>
                <td class="open">
                  {#each ['traces', 'logs', 'metrics'] as s (s)}
                    {#if r.signals[s]}<a href={signalHref(s, f)} data-testid="open-{s}">{SIGNALS[s]}</a>{/if}
                  {/each}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      <div class="cardfoot"><span>Figures are root spans and log records; a dash or "No traces" means the service sends no such signal, not zero.</span></div>
    </section>

    <div class="grid2 pair">
      <section class="card" aria-labelledby="ob-failures">
        <header><h2 id="ob-failures">Recent failures</h2><span class="muted small">root spans with status Error, newest first</span></header>
        <ul class="failures" data-testid="observe-failures">
          {#each o.failures as f (f.trace)}
            <li>
              <div class="what"><b>{f.operation}</b><span class="muted small">{f.name} · {f.env} · {ago(f.at)} · {fmtDuration(f.duration)}</span></div>
              <div class="why"><span class="g" aria-hidden="true">✕</span>{f.message}</div>
              <div class="links"><a href={signalHref('traces', { trace: f.trace })} data-testid="failure-trace">Trace</a><a href={signalHref('logs', { trace: f.trace })}>Logs</a><span class="mono muted">{f.trace.slice(0, 8)}…</span></div>
            </li>
          {:else}
            <li class="muted">No failed root spans in this range{partial ? ` received so far (traces through ${fmtClock(traces.latest)} UTC)` : ''}.</li>
          {/each}
        </ul>
      </section>
      <section class="card" aria-labelledby="ob-coverage">
        <header><h2 id="ob-coverage">Signal coverage</h2><span class="muted small">for the services shown</span></header>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="tablewrap flat" role="region" aria-label="Signal coverage" tabindex="0">
          <table data-testid="observe-coverage">
            <thead><tr><th>Signal</th><th class="right">Services</th><th>Latest record</th><th>Not reporting</th></tr></thead>
            <tbody>
              {#each o.coverage as c (c.signal)}
                <tr data-signal={c.signal}>
                  <td><a href={signalHref(c.signal, filters)}>{SIGNALS[c.signal]}</a></td>
                  <td class="num">{c.reporting} of {o.rows.length}</td>
                  <td class="nowrap">
                    {#if c.latest === null}<span class="unknown">None in range</span>
                    {:else if c.delayed}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Delayed</span> <span class="mono">{fmtClock(c.latest)} UTC</span>
                    {:else}<span class="mono">{fmtClock(c.latest)} UTC</span>{/if}
                  </td>
                  <td class="small">{c.silent.map((r) => `${r.name} (${r.env})`).join(', ') || '—'}</td>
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

<style>
  .flat { border: 0; border-radius: 0; }
  .population { margin: -14px 0 20px; max-width: 920px; }
  .grid3 { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(320px, 100%), 1fr)); gap: 16px; margin-bottom: 24px; }
  .grid3 > .card { margin-bottom: 0; min-width: 0; }
  .svc a { font-weight: var(--weight-strong); }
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
