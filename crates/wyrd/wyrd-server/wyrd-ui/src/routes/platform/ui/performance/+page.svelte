<!--
  Platform console → Performance: how the Wyrd servers are running, from the metrics and traces they already
  emit. Sections, range and replica live in the URL and apply to every chart. Gauges and percentiles draw one
  line per replica; counters are summed by the server. Every figure is a served value: the latest point of a
  served series, or the server's own in-range total or peak. Traces open in the platform console, never a
  workspace's Observe. A visible page rereads its metrics every 15 seconds and a hidden one waits; traces reread
  only on an explicit action.
-->
<script lang="ts">
  import { goto, invalidate } from '$app/navigation';
  import { page } from '$app/state';
  import { EmptyState, LineChart, type LineSeries } from 'wyrd-ai-ui';
  import ConsoleProblem from '$lib/ConsoleProblem.svelte';
  import { RANGES, SECTIONS, fmt, latestValue, onTimes, panelKey, sampleTimes, type MetricsResponse, type Panel, type Range, type Read } from '$lib/performance';
  import type { PageProps } from './$types';
  let { data }: PageProps = $props();

  /** A visible page rereads its metrics every 15 seconds; a hidden one waits and rereads as soon as it is shown again. */
  const REFRESH_MS = 15_000;
  $effect(() => {
    const refresh = () => {
      if (document.visibilityState === 'visible') void invalidate('platform:performance');
    };
    const timer = setInterval(refresh, REFRESH_MS);
    document.addEventListener('visibilitychange', refresh);
    return () => {
      clearInterval(timer);
      document.removeEventListener('visibilitychange', refresh);
    };
  });

  const section = $derived(data.section);
  const range = $derived(data.range as Range);
  const replica = $derived(data.replica);
  /** A link to this page with `changes` applied; `null` removes a parameter. */
  const here = (changes: Record<string, string | null>) => {
    const params = new URLSearchParams(page.url.search);
    for (const [key, value] of Object.entries(changes)) {
      if (value === null) params.delete(key);
      else params.set(key, value);
    }
    const query = params.toString();
    return `${page.url.pathname}${query ? `?${query}` : ''}`;
  };
  const pick = (event: Event & { currentTarget: HTMLSelectElement }) => {
    const value = event.currentTarget.value;
    void goto(here({ replica: value === 'all' ? null : value }), { keepFocus: true, noScroll: true });
  };

  /** One panel read of the page; scoped reads follow the replica selection. */
  const read = (panel: Panel, scoped = true): Read<MetricsResponse> | undefined =>
    data.panels?.[panelKey(panel, scoped && replica !== null)];
  const fleet = $derived(read('fleet_replicas', false));
  const x = $derived(fleet?.ok ? sampleTimes(fleet.data) : []);
  const xFormat = $derived(range === '7d' ? fmt.day : fmt.clock);
  const replicas = $derived(fleet?.ok ? [...new Set(fleet.data.series.map((s) => s.labels.replica).filter(Boolean))].sort() : []);
  const latest = $derived(fleet?.ok && fleet.data.latest_sample ? Date.parse(fleet.data.latest_sample) : null);
  const stale = $derived(fleet?.ok && fleet.data.freshness === 'stale');
  const staleMinutes = $derived(latest === null || !data.now ? 0 : Math.round((Date.parse(data.now) - latest) / 60_000));

  const perReplica = $derived(replica === null ? 'one line per replica' : `${replica} only`);
  const summed = $derived(replica === null ? `sum of ${replicas.length} replicas` : `${replica} only`);
  const percentiles = $derived(replica === null ? 'p95, one line per replica' : `p50 and p95, ${replica}`);

  /** A served series' label, by the panel's closed dimension. */
  const OPERATIONS: Record<string, string> = { write: 'Writes', query: 'Queries' };
  const POOLS: Record<string, [string, string]> = {
    memtable: ['Active memtable', 'bifrost_scribe_active_memtable_bytes'],
    immutable_memtable: ['Immutable memtable', 'bifrost_scribe_immutable_memtable_bytes'],
    staging: ['Staging, live', 'bifrost_scribe_staging_live_bytes'],
    resources: ['Bifrost resources', 'bifrost_resource_current_bytes']
  };
  const REFUSALS: Record<string, string> = { maintenance_failure: 'Maintenance task failures' };
  const replicaLines = (response: MetricsResponse, suffix = ''): LineSeries[] =>
    response.series.map((s) => ({ label: `${s.labels.replica ?? 'all replicas'}${suffix}`, values: onTimes(s, x) }));
  /** Percentile lines: p95 per replica for every replica, p50 and p95 for one. */
  const quantileLines = (response: MetricsResponse): LineSeries[] =>
    response.series
      .filter((s) => (replica === null ? s.labels.quantile === '0.95' : s.labels.quantile === '0.5' || s.labels.quantile === '0.95'))
      .map((s) => ({ label: replica === null ? `${s.labels.replica} p95` : `p${Number(s.labels.quantile) * 100}`, values: onTimes(s, x) }));
  const labelled = (response: MetricsResponse, key: string, names: Record<string, string> = {}): LineSeries[] =>
    response.series.map((s) => ({ label: names[s.labels[key]] ?? s.labels[key] ?? 'all', values: onTimes(s, x) }));
  const single = (response: MetricsResponse, label: string): LineSeries[] => response.series.map((s) => ({ label, values: onTimes(s, x) }));
  const work = (response: MetricsResponse): LineSeries[] =>
    response.series.map((s) => ({ label: s.labels.status === 'queued' ? 'Queued' : `${s.labels.replica} active`, values: onTimes(s, x) }));

  /** The configured managed-memory capacity drawn on the in-use charts: the selected replica's, or the one every replica shares. */
  const plan = $derived.by(() => {
    const capacity = read('managed_memory_capacity', false);
    if (!capacity?.ok) return null;
    const values = capacity.data.series.filter((s) => replica === null || s.labels.replica === replica).map(latestValue).filter((v): v is number => v !== null);
    const distinct = [...new Set(values)];
    return distinct.length === 1 ? { value: distinct[0], label: `Plan, ${fmt.gibValue(distinct[0])} GiB` } : null;
  });

  /** Overview's replica table: every replica at its own latest served sample. */
  const table = $derived.by(() => {
    const by = (panel: Panel) => {
      const response = read(panel, false);
      return (name: string) => (response?.ok ? latestValue(response.data.series.find((s) => s.labels.replica === name && s.labels.status !== 'queued')) : null);
    };
    const [memory, capacity, active, bifrost, gateway] = (['managed_memory', 'managed_memory_capacity', 'verification_work', 'bifrost_requests_by_replica', 'gateway_requests_by_replica'] as const).map(by);
    return replicas.map((name) => ({ replica: name, memory: memory(name), capacity: capacity(name), active: active(name), bifrost: bifrost(name), gateway: gateway(name) }));
  });
  const totals = (response: MetricsResponse, key: string) => response.series.map((s) => ({ key: s.labels[key] ?? '', count: latestValue(s) }));
  const unknown = '—';
</script>

{#snippet chart(id: string, title: string, sub: string, response: Read<MetricsResponse> | undefined, lines: (r: MetricsResponse) => LineSeries[], yFormat: (v: number) => string, unit: string, metric: string, more: { height?: number; threshold?: { value: number; label: string } | null; absent?: string } = {})}
  <section class="card" aria-labelledby={id}>
    <header><h2 id={id}>{title}</h2><span class="muted small">{sub}</span></header>
    <div class="cardbody">
      {#if !response}
        <EmptyState state="loading" title="Loading {title.toLowerCase()}" />
      {:else if !response.ok}
        <ConsoleProblem issue={response.problem} />
      {:else if more.absent && response.data.series.length === 0}
        <EmptyState state="empty" title={more.absent} detail="This deployment's scrape does not carry {metric}. Managed memory and capacity above come from Bifrost's own series." />
      {:else}
        <LineChart {x} {xFormat} label={title} series={lines(response.data)} {yFormat} {unit} height={more.height} threshold={more.threshold ?? null} />
      {/if}
    </div>
    <div class="cardfoot"><span>{metric}</span>{#if response?.ok && response.data.truncated}<span>More series than the panel shows</span>{/if}</div>
  </section>
{/snippet}

{#snippet traces(key: string)}
  <section class="card" aria-labelledby="tr-{key}">
    <header><h2 id="tr-{key}">Slowest recent traces</h2></header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="tablewrap flat" role="region" aria-label="Slowest recent traces" tabindex="0">
      <table>
        <thead><tr><th>Operation</th><th>Replica</th><th class="right">Duration</th><th>Trace</th></tr></thead>
        <tbody>
          {#if data.status && data.status.traces.state !== 'available'}
            <tr><td colspan="4" class="muted">{data.status?.traces.state === 'unconfigured' ? 'This server does not collect its own traces.' : 'Trace collection is unavailable on this server.'}</td></tr>
          {:else}
            {#await data.traces}
              <tr><td colspan="4" class="muted">Reading traces…</td></tr>
            {:then traces}
              {#if traces && !traces.ok}
                <tr><td colspan="4"><ConsoleProblem issue={traces.problem} /></td></tr>
              {:else if traces?.ok}
                {#each traces.data.traces as trace (trace.trace_id)}
                  <tr>
                    <td class="mono">{trace.operation}</td>
                    <td class="mono">{trace.replica}</td>
                    <td class="num">{fmt.seconds(trace.duration_ns / 1e9)}</td>
                    <td><a class="mono" href="/platform/ui/traces/{trace.trace_id}" data-testid="platform-trace">{trace.trace_id}</a></td>
                  </tr>
                {:else}
                  <tr><td colspan="4" class="muted">No slow traces in this range.</td></tr>
                {/each}
              {/if}
            {/await}
          {/if}
        </tbody>
      </table>
    </div>
    <div class="cardfoot"><span>Traces open in the platform console and show platform spans only, without workspace records or payloads.</span></div>
  </section>
{/snippet}

<div class="perf">
  <header class="pagehead">
    <div><h1>Performance</h1><p>How the Wyrd servers are running: memory, verification, Bifrost and Gateway.</p></div>
  </header>

  {#if data.denied}
    <div class="app-problem" data-state="unauthorized" data-testid="perf-denied">
      <strong>⊘ You can't view platform performance</strong>
      <p>Reading platform telemetry is a separate platform permission. Ask another platform admin to grant it.</p>
      <code>{data.denied.code}</code>
    </div>
  {:else if data.status}
    {#if data.status.metrics === 'unconfigured'}
      <div class="card empty" data-testid="perf-unconfigured">
        <b>No telemetry history is configured</b>
        <p>
          Performance charts read history from the Prometheus-compatible backend that scrapes these servers. Each server's own metrics endpoint holds only current values, so connect that backend in the server
          configuration to see charts here.
        </p>
      </div>
    {/if}
    {#if data.status.metrics !== 'unconfigured' || data.status.traces.state === 'available'}
      <nav class="tabs" aria-label="Performance sections">
        {#each SECTIONS as [key, label] (key)}<a href={here({ section: key === 'overview' ? null : key })} aria-current={section === key ? 'page' : undefined}>{label}</a>{/each}
      </nav>

      <div class="toolbar">
        <nav class="seg" aria-label="Range">
          {#each Object.entries(RANGES) as [key, r] (key)}<a href={here({ range: key === '6h' ? null : key })} aria-current={range === key ? 'true' : undefined}>{r.label}</a>{/each}
        </nav>
        {#if data.status.metrics !== 'unconfigured'}
          <label class="sr-only" for="perf-replica">Replica</label>
          <select id="perf-replica" class="app-input" value={replica ?? 'all'} onchange={pick}>
            <option value="all">All replicas</option>
            {#each replicas as r (r)}<option value={r}>{r}</option>{/each}
            {#if replica !== null && !replicas.includes(replica)}<option value={replica}>{replica}</option>{/if}
          </select>
          <span class="freshness" data-testid="perf-freshness">
            {#if latest === null}<span class="pill off"><span class="g" aria-hidden="true">○</span>No samples</span><span>No sample in this range</span>
            {:else if stale}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Stale</span><span>Latest sample {fmt.clock(latest)} UTC, {staleMinutes} min ago</span>
            {:else}<span class="pill ok"><span class="g" aria-hidden="true">✓</span>Live</span><span>Latest sample {fmt.clock(latest)} UTC</span>{/if}
          </span>
        {/if}
      </div>

      {#if stale}
        <div class="note warn" data-testid="perf-stale"><span class="g" aria-hidden="true">!</span><div class="grow">No new samples for {staleMinutes} minutes. Charts end at the last sample; the gap is missing data, not zero.</div></div>
      {/if}
      {#if fleet && !fleet.ok}<ConsoleProblem issue={fleet.problem} />{/if}

      {#if data.status.metrics === 'unconfigured'}
        {#if section !== 'overview'}{@render traces(section)}{/if}
      {:else if section === 'overview'}
        <section class="card" aria-labelledby="replicas">
          <header><h2 id="replicas">Replicas</h2><span class="muted small">at the latest sample</span></header>
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div class="tablewrap flat" role="region" aria-label="Replicas" tabindex="0">
            <table>
              <thead><tr><th>Replica</th><th class="right">Managed memory</th><th class="right">Verification runs active</th><th class="right">Bifrost requests / s</th><th class="right">Gateway calls / s</th></tr></thead>
              <tbody>
                {#each table as r (r.replica)}
                  <tr class:selected={replica === r.replica}>
                    <td><a class="mono" href={here({ replica: replica === r.replica ? null : r.replica })}>{r.replica}</a></td>
                    <td class="num" data-metric="memory" data-value={r.memory}>{r.memory === null ? unknown : fmt.gibValue(r.memory)} GiB of {r.capacity === null ? unknown : fmt.gibValue(r.capacity)} GiB</td>
                    <td class="num" data-metric="active" data-value={r.active}>{r.active === null ? unknown : fmt.int(r.active)}</td>
                    <td class="num" data-metric="bifrost" data-value={r.bifrost}>{r.bifrost === null ? unknown : fmt.rate(r.bifrost)}</td>
                    <td class="num" data-metric="gateway" data-value={r.gateway}>{r.gateway === null ? unknown : fmt.rate(r.gateway)}</td>
                  </tr>
                {:else}
                  <tr><td colspan="5" class="muted">No replica was scraped in this range.</td></tr>
                {/each}
              </tbody>
            </table>
          </div>
        </section>
        <div class="grid2">
          {@render chart('o-mem', 'Managed memory in use', perReplica, read('managed_memory'), (r) => replicaLines(r), fmt.gibValue, 'GiB', 'bifrost_resource_memory_bytes', { height: 140, threshold: plan })}
          {@render chart('o-ver', 'Verification runs', `queued, and active ${perReplica}`, read('verification_work'), work, fmt.compact, 'runs', 'wyrd_verification_queue_depth · wyrd_verification_active_runs', { height: 140 })}
          {@render chart('o-bif', 'Bifrost requests', summed, read('bifrost_requests'), (r) => labelled(r, 'operation', OPERATIONS), fmt.rate, 'per second', 'bifrost_gate_requests_total', { height: 140 })}
          {@render chart('o-gw', 'Gateway calls', summed, read('gateway_requests'), (r) => labelled(r, 'outcome'), fmt.rate, 'per second', 'wyrd_gateway_requests_total', { height: 140 })}
        </div>
      {:else if section === 'memory'}
        <div class="grid2">
          {@render chart('m-use', 'Managed memory in use', perReplica, read('managed_memory'), (r) => replicaLines(r), fmt.gibValue, 'GiB', 'bifrost_resource_memory_bytes{kind="governed_used"} · bifrost_resource_memory_bytes{kind="managed"}', { threshold: plan })}
          {@render chart('m-wait', 'Memory pressure', `resource acquisitions that were refused, ${summed}`, read('memory_pressure'), (r) => single(r, 'Acquisitions refused'), fmt.rate, 'per second', 'bifrost_resource_acquisitions_total{result="refused"}')}
          {@render chart('m-rss', 'Process memory', `resident, ${perReplica}`, read('process_memory'), (r) => replicaLines(r), fmt.gibValue, 'GiB', 'process_resident_memory_bytes', { absent: 'Process metrics not collected' })}
          {@render chart('m-cpu', 'Process CPU', `cores in use, ${perReplica}`, read('process_cpu'), (r) => replicaLines(r), fmt.cores, 'cores', 'process_cpu_seconds_total', { absent: 'Process metrics not collected' })}
        </div>
        {@const pools = read('memory_pools')}
        {@const peaks = read('memory_pool_peaks')}
        <section class="card" aria-labelledby="m-pools">
          <header><h2 id="m-pools">Where memory is held</h2><span class="muted small">{summed}</span></header>
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div class="tablewrap flat" role="region" aria-label="Memory by pool" tabindex="0">
            <table>
              <thead><tr><th>Pool</th><th class="right">Now</th><th class="right">Peak in range</th><th>Metric</th></tr></thead>
              <tbody>
                {#if pools && !pools.ok}<tr><td colspan="4"><ConsoleProblem issue={pools.problem} /></td></tr>
                {:else if pools}
                  {#each pools.data.series as s (s.labels.pool)}
                    {@const now = latestValue(s)}
                    {@const peak = peaks?.ok ? latestValue(peaks.data.series.find((p) => p.labels.pool === s.labels.pool)) : null}
                    <tr>
                      <td>{POOLS[s.labels.pool]?.[0] ?? s.labels.pool}</td>
                      <td class="num">{now === null ? unknown : fmt.gib(now)}</td>
                      <td class="num">{peak === null ? unknown : fmt.gib(peak)}</td>
                      <td class="mono muted">{POOLS[s.labels.pool]?.[1] ?? ''}</td>
                    </tr>
                  {:else}
                    <tr><td colspan="4" class="muted">No pool reported in this range.</td></tr>
                  {/each}
                {/if}
              </tbody>
            </table>
          </div>
        </section>
        {@render traces('memory')}
      {:else if section === 'verification'}
        {@const failures = read('verification_failures')}
        <div class="grid2">
          {@render chart('v-work', 'Queued and active runs', `queued in total; active ${perReplica}`, read('verification_work'), work, fmt.compact, 'runs', 'wyrd_verification_queue_depth · wyrd_verification_active_runs')}
          {@render chart('v-lat', 'Run duration', percentiles, read('verification_duration'), quantileLines, fmt.seconds, 'seconds', 'wyrd_verification_run_duration_seconds')}
          {@render chart('v-att', 'Run attempts', summed, read('verification_attempts'), (r) => single(r, 'Attempts'), fmt.rate, 'per second', 'wyrd_verification_run_attempts_total')}
          <section class="card" aria-labelledby="v-fail">
            <header><h2 id="v-fail">Unsuccessful runs</h2><span class="muted small">in range, by outcome, {summed}</span></header>
            <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
            <div class="tablewrap flat" role="region" aria-label="Unsuccessful runs by outcome" tabindex="0">
              <table>
                <thead><tr><th>Outcome</th><th class="right">Runs</th></tr></thead>
                <tbody>
                  {#if failures && !failures.ok}<tr><td colspan="2"><ConsoleProblem issue={failures.problem} /></td></tr>
                  {:else if failures}
                    {#each totals(failures.data, 'outcome') as f (f.key)}<tr><td class="mono">{f.key}</td><td class="num">{f.count === null ? unknown : fmt.int(f.count)}</td></tr>
                    {:else}<tr><td colspan="2" class="muted">No unsuccessful runs in this range.</td></tr>{/each}
                  {/if}
                </tbody>
              </table>
            </div>
            <div class="cardfoot"><span>wyrd_verification_run_failures_total. A completed failed judgment is not counted here.</span></div>
          </section>
        </div>
        {@render traces('verification')}
      {:else if section === 'bifrost'}
        {@const refusals = read('bifrost_refusals')}
        <div class="grid2">
          {@render chart('b-req', 'Gate requests', `writes and queries, ${summed}`, read('bifrost_requests'), (r) => labelled(r, 'operation', OPERATIONS), fmt.rate, 'per second', 'bifrost_gate_requests_total')}
          {@render chart('b-lat', 'Gate request duration', percentiles, read('bifrost_duration'), quantileLines, fmt.seconds, 'seconds', 'bifrost_gate_request_duration_seconds')}
          {@render chart('b-pub', 'Publication latency', percentiles, read('bifrost_publication'), quantileLines, fmt.seconds, 'seconds', 'bifrost_scribe_persistence_publication_seconds')}
          {@render chart('b-mnt', 'Maintenance', `tasks running, ${summed}`, read('bifrost_maintenance'), (r) => single(r, 'Active maintenance tasks'), fmt.compact, 'tasks', 'bifrost_forge_active_tasks')}
        </div>
        <section class="card" aria-labelledby="b-rej">
          <header><h2 id="b-rej">Refusals and failures</h2><span class="muted small">in range, {summed}</span></header>
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div class="tablewrap flat" role="region" aria-label="Bifrost refusals and failures" tabindex="0">
            <table>
              <thead><tr><th>Reason</th><th class="right">Count</th><th>Metric</th></tr></thead>
              <tbody>
                {#if refusals && !refusals.ok}<tr><td colspan="3"><ConsoleProblem issue={refusals.problem} /></td></tr>
                {:else if refusals}
                  {#each totals(refusals.data, 'reason') as r (r.key)}
                    <tr><td>{REFUSALS[r.key] ?? r.key}</td><td class="num">{r.count === null ? unknown : fmt.int(r.count)}</td><td class="mono muted">{r.key === 'maintenance_failure' ? 'bifrost_forge_task_failures_total' : 'bifrost_gate_rejections_total'}</td></tr>
                  {:else}<tr><td colspan="3" class="muted">No refusals or failures in this range.</td></tr>{/each}
                {/if}
              </tbody>
            </table>
          </div>
        </section>
        {@render traces('bifrost')}
      {:else}
        {@const failures = read('gateway_failures')}
        <div class="grid2">
          {@render chart('g-req', 'Calls by outcome', summed, read('gateway_requests'), (r) => labelled(r, 'outcome'), fmt.rate, 'per second', 'wyrd_gateway_requests_total{operation, outcome}')}
          {@render chart('g-lat', 'Call duration', percentiles, read('gateway_duration'), quantileLines, fmt.seconds, 'seconds', 'wyrd_gateway_request_duration_seconds{operation, outcome}')}
        </div>
        <section class="card" aria-labelledby="g-fail">
          <header><h2 id="g-fail">Failures by adapter</h2><span class="muted small">in range, {summed}</span></header>
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div class="tablewrap flat" role="region" aria-label="Gateway failures by adapter" tabindex="0">
            <table>
              <thead><tr><th>Adapter or step</th><th class="right">Failures</th><th>Metric</th></tr></thead>
              <tbody>
                {#if failures && !failures.ok}<tr><td colspan="3"><ConsoleProblem issue={failures.problem} /></td></tr>
                {:else if failures}
                  {#each totals(failures.data, 'class') as f (f.key)}
                    <tr><td>{f.key === 'credential' ? 'Credential resolution' : f.key}</td><td class="num">{f.count === null ? unknown : fmt.int(f.count)}</td><td class="mono muted">{f.key === 'credential' ? 'wyrd_gateway_secret_resolution_failures_total' : 'wyrd_gateway_provider_failures_total'}</td></tr>
                  {:else}<tr><td colspan="3" class="muted">No failures in this range.</td></tr>{/each}
                {/if}
              </tbody>
            </table>
          </div>
        </section>
        {@render traces('gateway')}
      {/if}
    {/if}
  {/if}
</div>

<style>
  .flat {
    border: 0;
    border-radius: 0;
  }
  /* The Performance additions the mock's admin stylesheet carries for its new pages. */
  .perf :global(.tabs) {
    display: flex;
    gap: 22px;
    border-bottom: 1px solid var(--border);
    margin-bottom: 20px;
    overflow-x: auto;
  }
  .perf :global(.tabs a) {
    padding: 8px 2px;
    color: var(--muted);
    text-decoration: none;
    font-size: 14px;
    white-space: nowrap;
  }
  .perf :global(.tabs a:hover) {
    color: var(--text);
  }
  .perf :global(.tabs a[aria-current='page']) {
    color: var(--text);
    font-weight: var(--weight-strong);
    box-shadow: inset 0 -2px 0 var(--declare);
  }
  .perf :global(.freshness) {
    font: 12px var(--font-mono);
    color: var(--muted);
    display: flex;
    flex-wrap: wrap;
    gap: 4px 14px;
    align-items: center;
  }
  .perf :global(.grid2) {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(440px, 100%), 1fr));
    gap: 16px;
    margin-bottom: 24px;
  }
  .perf :global(.grid2 > .card) {
    margin-bottom: 0;
    min-width: 0;
  }
  .perf :global(.cardbody) {
    padding: 14px 20px;
  }
  .perf :global(.cardfoot) {
    padding: 8px 20px;
    border-top: 1px solid var(--border-soft);
    font: 11px var(--font-mono);
    color: var(--muted);
    overflow-wrap: anywhere;
    display: flex;
    flex-wrap: wrap;
    gap: 4px 12px;
  }
  .perf :global(.num) {
    text-align: right;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }
  .perf :global(.small) {
    font-size: 12px;
  }
  .perf :global(td.mono),
  .perf :global(.mono) {
    font-size: 12px;
  }
  /* A server replica id stays on one line; the table scrolls instead. */
  .perf :global(td.mono) {
    white-space: nowrap;
  }
  .perf :global(.selected td) {
    background: var(--declare-soft);
  }
  .perf :global(select.app-input) {
    padding-right: 28px;
  }
  /* The mock's replica picker sits beside the range, not pushed to the end as the console's search inputs are. */
  .perf :global(.toolbar .app-input) {
    width: auto;
    margin-left: 0;
  }
  /* Replica and trace links read as links, as the mock's do. */
  .perf :global(a.mono) {
    color: var(--declare);
    text-decoration: none;
  }
  .perf :global(.seg) {
    max-width: 100%;
    overflow-x: auto;
  }
  .perf :global(.seg a) {
    white-space: nowrap;
  }
  .perf :global(.card.empty) {
    padding: 36px 20px;
    text-align: center;
    display: grid;
    gap: 8px;
    justify-items: center;
  }
  .perf :global(.card.empty b) {
    font-size: 15px;
  }
  .perf :global(.card.empty p) {
    color: var(--muted);
    font-size: 13px;
    max-width: 460px;
  }
</style>
