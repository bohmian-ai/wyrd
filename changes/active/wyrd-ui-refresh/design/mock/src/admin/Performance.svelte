<!--
  Platform console → Performance: how the Wyrd servers are running, from the metrics and traces they already
  emit. Sections are tabs in the URL; range and replica apply to every chart. Gauges and percentiles draw one
  line per replica, never an average of percentiles; counters are summed. Metric labels are bounded and carry
  no workspace. Traces open in the platform console, never a workspace's Observe.
-->
<script>
  import LineChart from './LineChart.svelte';
  import { env, loc, here, href } from './state.svelte.js';
  import { fmtClock, fmtCompact, fmtDay, fmtDuration, fmtGiB, fmtInt } from './format.js';
  import { NOW, RANGES, REPLICAS, SECTIONS, STALE_MINUTES, TRACES, telemetry } from './perf-data.js';

  const section = $derived(SECTIONS.some(([k]) => k === loc.params.section) ? loc.params.section : 'overview');
  const range = $derived(RANGES[loc.params.range] ? loc.params.range : '6h');
  const replica = $derived(REPLICAS.includes(loc.params.replica) ? loc.params.replica : 'all');
  const stale = $derived(env.telemetry === 'stale');
  const t = $derived(telemetry(range, replica, stale));
  const xFormat = $derived(range === '7d' ? fmtDay : fmtClock);
  const latest = $derived(stale ? NOW - STALE_MINUTES * 60_000 : NOW);
  const gib = (v) => (v / 2 ** 30).toFixed(v >= 10 * 2 ** 30 ? 0 : 1);
  const rate = (v) => fmtCompact(Math.round(v * 10) / 10);
  const secs = (v) => fmtDuration(v);
  const pick = (event) => { location.hash = here({ replica: event.currentTarget.value === 'all' ? null : event.currentTarget.value }); };
  const perReplica = $derived(replica === 'all' ? 'one line per replica' : `${replica} only`);
  const summed = $derived(replica === 'all' ? `sum of ${REPLICAS.length} replicas` : `${replica} only`);
</script>

{#snippet chart(id, title, sub, props, metric)}
  <section class="card" aria-labelledby={id}>
    <header><h2 id={id}>{title}</h2><span class="muted small">{sub}</span></header>
    <div class="cardbody"><LineChart x={t.x} {xFormat} label={title} {...props} /></div>
    <div class="cardfoot"><span>{metric}</span></div>
  </section>
{/snippet}

{#snippet traces(key)}
  <section class="card" aria-labelledby="tr-{key}">
    <header><h2 id="tr-{key}">Slowest recent traces</h2></header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="tablewrap flat" role="region" aria-label="Slowest recent traces" tabindex="0">
      <table>
        <thead><tr><th>Operation</th><th>Replica</th><th class="right">Duration</th><th>Trace</th></tr></thead>
        <tbody>
          {#each TRACES[key].filter(([, , rep]) => replica === 'all' || rep === replica) as [id, op, rep, dur] (id)}
            <tr><td class="mono">{op}</td><td class="mono">{rep}</td><td class="num">{fmtDuration(dur)}</td><td><a class="mono" href={href('platform/traces', { id })} data-testid="platform-trace">{id}</a></td></tr>
          {:else}
            <tr><td colspan="4" class="muted">No slow traces from {replica} in this range.</td></tr>
          {/each}
        </tbody>
      </table>
    </div>
    <div class="cardfoot"><span>Traces open in the platform console and show platform spans only, without workspace records or payloads.</span></div>
  </section>
{/snippet}

<header class="pagehead">
  <div><h1>Performance</h1><p>How the Wyrd servers are running: memory, verification, Bifrost and Gateway.</p></div>
</header>

{#if env.telemetry === 'denied'}
  <div class="app-problem" data-state="unauthorized" data-testid="perf-denied">
    <strong>⊘ You can't view platform performance</strong>
    <p>Reading platform telemetry is a separate platform permission. Ask another platform admin to grant it.</p>
    <code>WYRD_PERMISSION_403_DENIED_RBAC</code>
  </div>
{:else if env.telemetry === 'unconfigured'}
  <div class="card empty" data-testid="perf-unconfigured">
    <b>No telemetry history is configured</b>
    <p>Performance charts read history from the Prometheus-compatible backend that scrapes these servers. Each server's own metrics endpoint holds only current values, so connect that backend in the server configuration to see charts here.</p>
  </div>
{:else}
  <nav class="tabs" aria-label="Performance sections">
    {#each SECTIONS as [key, label] (key)}<a href={here({ section: key === 'overview' ? null : key })} aria-current={section === key ? 'page' : undefined}>{label}</a>{/each}
  </nav>

  <div class="toolbar">
    <nav class="seg" aria-label="Range">
      {#each Object.entries(RANGES) as [key, r] (key)}<a href={here({ range: key === '6h' ? null : key })} aria-current={range === key ? 'true' : undefined}>{r.label}</a>{/each}
    </nav>
    <label class="sr-only" for="perf-replica">Replica</label>
    <select id="perf-replica" class="app-input" value={replica} onchange={pick}>
      <option value="all">All replicas</option>
      {#each REPLICAS as r (r)}<option value={r}>{r}</option>{/each}
    </select>
    <span class="freshness" data-testid="perf-freshness">
      {#if stale}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Stale</span>{:else}<span class="pill ok"><span class="g" aria-hidden="true">✓</span>Live</span>{/if}
      <span>Latest sample {fmtClock(latest)} UTC{stale ? `, ${STALE_MINUTES} min ago` : ''}</span>
      <span class="sample">Sample telemetry</span>
    </span>
  </div>

  {#if stale}
    <div class="note warn" data-testid="perf-stale"><span class="g" aria-hidden="true">!</span><div class="grow">No new samples for {STALE_MINUTES} minutes. Charts end at the last sample; the gap is missing data, not zero.</div></div>
  {/if}

  {#if section === 'overview'}
    <section class="card" aria-labelledby="replicas">
      <header><h2 id="replicas">Replicas</h2><span class="muted small">at the latest sample</span></header>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="tablewrap flat" role="region" aria-label="Replicas" tabindex="0">
        <table>
          <thead><tr><th>Replica</th><th class="right">Managed memory</th><th class="right">Verification runs active</th><th class="right">Bifrost requests / s</th><th class="right">Gateway calls / s</th></tr></thead>
          <tbody>
            {#each t.replicas as r (r.replica)}
              <tr class:selected={replica === r.replica}>
                <td><a class="mono" href={here({ replica: replica === r.replica ? null : r.replica })}>{r.replica}</a></td>
                <td class="num" data-metric="memory" data-value={r.memory}>{gib(r.memory)} GiB of {gib(t.memory.plan)} GiB</td>
                <td class="num" data-metric="active" data-value={r.active}>{fmtInt(r.active)}</td>
                <td class="num" data-metric="bifrost" data-value={r.bifrost}>{rate(r.bifrost)}</td>
                <td class="num" data-metric="gateway" data-value={r.gateway}>{rate(r.gateway)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    </section>
    <div class="grid2">
      {@render chart('o-mem', 'Managed memory in use', perReplica, { series: t.memory.inUse, yFormat: gib, unit: 'GiB', height: 140, threshold: { value: t.memory.plan, label: 'Plan, 12 GiB' } }, 'bifrost_resource_memory_bytes')}
      {@render chart('o-ver', 'Verification runs', `queued, and active ${perReplica}`, { series: t.verification.work, yFormat: fmtCompact, unit: 'runs', height: 140 }, 'wyrd_verification_queue_depth · wyrd_verification_active_runs')}
      {@render chart('o-bif', 'Bifrost requests', summed, { series: t.bifrost.requests, yFormat: rate, unit: 'per second', height: 140 }, 'bifrost_gate_requests_total')}
      {@render chart('o-gw', 'Gateway calls', summed, { series: t.gateway.requests, yFormat: rate, unit: 'per second', height: 140 }, 'wyrd_gateway_requests_total')}
    </div>
  {:else if section === 'memory'}
    <div class="grid2">
      {@render chart('m-use', 'Managed memory in use', perReplica, { series: t.memory.inUse, yFormat: gib, unit: 'GiB', threshold: { value: t.memory.plan, label: 'Plan, 12 GiB' } }, 'bifrost_resource_memory_bytes · wyrd_process_resource_plan{resource="managed_memory_bytes"}')}
      {@render chart('m-wait', 'Memory pressure', `resource acquisitions that waited or were refused, ${summed}`, { series: t.memory.waits, yFormat: rate, unit: 'per second' }, 'bifrost_resource_acquisitions_total')}
    </div>
    <section class="card" aria-labelledby="m-pools">
      <header><h2 id="m-pools">Where memory is held</h2><span class="muted small">{summed}</span></header>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="tablewrap flat" role="region" aria-label="Memory by pool" tabindex="0">
        <table>
          <thead><tr><th>Pool</th><th class="right">Now</th><th class="right">Peak in range</th><th>Metric</th></tr></thead>
          <tbody>{#each t.memory.pools as p (p.pool)}<tr><td>{p.pool}</td><td class="num">{fmtGiB(p.now)}</td><td class="num">{fmtGiB(p.peak)}</td><td class="mono muted">{p.metric}</td></tr>{/each}</tbody>
        </table>
      </div>
    </section>
    {@render traces('memory')}
  {:else if section === 'verification'}
    <div class="grid2">
      {@render chart('v-work', 'Queued and active runs', `queued in total; active ${perReplica}`, { series: t.verification.work, yFormat: fmtCompact, unit: 'runs' }, 'wyrd_verification_queue_depth · wyrd_verification_active_runs')}
      {@render chart('v-lat', 'Run duration', replica === 'all' ? 'p95, one line per replica' : `p50 and p95, ${replica}`, { series: t.verification.latency, yFormat: secs, unit: 'seconds' }, 'wyrd_verification_run_duration_seconds')}
      {@render chart('v-att', 'Run attempts', summed, { series: [t.verification.attempts], yFormat: rate, unit: 'per second' }, 'wyrd_verification_run_attempts_total')}
      <section class="card" aria-labelledby="v-fail">
        <header><h2 id="v-fail">Unsuccessful runs</h2><span class="muted small">in range, by outcome, {summed}</span></header>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="tablewrap flat" role="region" aria-label="Unsuccessful runs by outcome" tabindex="0">
          <table><thead><tr><th>Outcome</th><th class="right">Runs</th></tr></thead><tbody>{#each t.verification.failures as f (f.outcome)}<tr><td class="mono">{f.outcome}</td><td class="num">{fmtInt(f.count)}</td></tr>{/each}</tbody></table>
        </div>
        <div class="cardfoot"><span>wyrd_verification_run_failures_total. A completed failed judgment is not counted here.</span></div>
      </section>
    </div>
    {@render traces('verification')}
  {:else if section === 'bifrost'}
    <div class="grid2">
      {@render chart('b-req', 'Gate requests', `writes and queries, ${summed}`, { series: t.bifrost.requests, yFormat: rate, unit: 'per second' }, 'bifrost_gate_requests_total')}
      {@render chart('b-lat', 'Gate request duration', replica === 'all' ? 'p95, one line per replica' : `p50 and p95, ${replica}`, { series: t.bifrost.latency, yFormat: secs, unit: 'seconds' }, 'bifrost_gate_request_duration_seconds')}
      {@render chart('b-pub', 'Publication latency', replica === 'all' ? 'p95, one line per replica' : `p50 and p95, ${replica}`, { series: t.bifrost.publication, yFormat: secs, unit: 'seconds' }, 'bifrost_scribe_persistence_publication_seconds')}
      {@render chart('b-mnt', 'Maintenance', `tasks running, ${summed}`, { series: t.bifrost.maintenance, yFormat: fmtCompact, unit: 'tasks' }, 'bifrost_forge_active_tasks')}
    </div>
    <section class="card" aria-labelledby="b-rej">
      <header><h2 id="b-rej">Refusals and failures</h2><span class="muted small">in range, {summed}</span></header>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="tablewrap flat" role="region" aria-label="Bifrost refusals and failures" tabindex="0">
        <table><thead><tr><th>Reason</th><th class="right">Count</th><th>Metric</th></tr></thead><tbody>{#each t.bifrost.rejections as r (r.reason)}<tr><td>{r.reason}</td><td class="num">{fmtInt(r.count)}</td><td class="mono muted">{r.metric}</td></tr>{/each}</tbody></table>
      </div>
    </section>
    {@render traces('bifrost')}
  {:else}
    <div class="grid2">
      {@render chart('g-req', 'Calls by outcome', summed, { series: t.gateway.requests, yFormat: rate, unit: 'per second' }, 'wyrd_gateway_requests_total{operation, outcome}')}
      {@render chart('g-lat', 'Call duration', replica === 'all' ? 'p95, one line per replica' : `p50 and p95, ${replica}`, { series: t.gateway.latency, yFormat: secs, unit: 'seconds' }, 'wyrd_gateway_request_duration_seconds{operation, outcome}')}
    </div>
    <section class="card" aria-labelledby="g-fail">
      <header><h2 id="g-fail">Failures by adapter</h2><span class="muted small">in range, {summed}</span></header>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="tablewrap flat" role="region" aria-label="Gateway failures by adapter" tabindex="0">
        <table><thead><tr><th>Adapter or step</th><th class="right">Failures</th><th>Metric</th></tr></thead><tbody>{#each t.gateway.failures as f (f.adapter)}<tr><td>{f.adapter}</td><td class="num">{fmtInt(f.count)}</td><td class="mono muted">{f.metric}</td></tr>{/each}</tbody></table>
      </div>
    </section>
    {@render traces('gateway')}
  {/if}
{/if}

<style>
  .flat { border: 0; border-radius: 0; }
</style>
