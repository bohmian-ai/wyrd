<!--
  Settings → Usage: what this workspace sends Wyrd to store in a billing period, counted once when it is
  accepted, with retained storage reported apart. A SaaS workspace also sees its plan's allowance and policy;
  charges, invoices and payment stay on Billing, for billing owners only.
-->
<script>
  import StackedBars from './StackedBars.svelte';
  import { env, loc, here, href } from './state.svelte.js';
  import { fmtGB, fmtBytes, fmtPct, fmtDay, fmtInstant, isoDay } from './format.js';
  import { COUNTED_THROUGH, PLAN, REFRESHED_MINUTES_AGO, RETAINED, SOURCES, periodsFor } from './usage-data.js';

  // Only a SaaS hard cap changes what was accepted; self-hosted has no plan.
  const PERIODS = $derived(periodsFor(env.deploy === 'saas' ? env.plan : 'none'));
  const p = $derived(PERIODS.find((q) => q.key === loc.params.period) ?? PERIODS[0]);
  const view = $derived(loc.params.view === 'table' ? 'table' : 'chart');
  const saas = $derived(env.deploy === 'saas');
  let shown = $state(new Set(SOURCES.map((s) => s.key)));
  const toggle = (key) => {
    const next = new Set(shown);
    if (next.has(key)) { if (next.size > 1) next.delete(key); } else next.add(key);
    shown = next;
  };
  const monthName = (q) => new Date(q.start).toLocaleString('en-US', { month: 'long', year: 'numeric', timeZone: 'UTC' });
  const used = $derived(p.total / PLAN.allowance);
  const csv = $derived.by(() => {
    const lines = ['date_utc,source,accepted_bytes'];
    p.days.forEach((day, d) => SOURCES.forEach((s) => { if (p.values[s.key][d] !== null) lines.push(`${isoDay(day)},${s.key},${p.values[s.key][d]}`); }));
    return `data:text/csv;charset=utf-8,${encodeURIComponent(`${lines.join('\n')}\n`)}`;
  });
  const series = $derived(SOURCES.map((s) => ({ key: s.key, label: s.label, values: p.values[s.key] })));
  const gbAxis = (v) => `${Math.round(v / 1e9)}`;
</script>

<header class="pagehead">
  <div>
    <h1>Usage</h1>
    <p>What ui-live sends Wyrd to store, counted once when Wyrd accepts it.</p>
  </div>
  <div class="actions"><a class="app-control" href={csv} download="ui-live-usage-{p.key}-sample.csv" data-testid="usage-csv">Export CSV</a></div>
</header>

<div class="toolbar">
  <nav class="seg" aria-label="Billing period">
    {#each PERIODS as q (q.key)}
      <a href={here({ period: q === PERIODS[0] ? null : q.key })} aria-current={q === p ? 'true' : undefined}>{monthName(q)}</a>
    {/each}
  </nav>
  <span class="freshness" data-testid="usage-freshness">
    <span>{fmtDay(p.start)} – {fmtDay(p.end - 1)} {new Date(p.start).getUTCFullYear()}, UTC</span>
    {#if p.open}<span>Counted through {fmtInstant(COUNTED_THROUGH)} · updated {REFRESHED_MINUTES_AGO} min ago</span>{:else}<span>Closed period</span>{/if}
    {#if p.capReached}<span data-testid="cap-reached">Allowance reached {fmtDay(p.capReached)}; later ingress was refused and not counted</span>{/if}
  </span>
</div>

{#if saas}
  <section class="card" aria-labelledby="plan-title" data-testid="plan">
    <header>
      <h2 id="plan-title">{PLAN.name} plan</h2>
      <span class="pill info"><span class="g" aria-hidden="true">●</span>Plan version {PLAN.version}</span>
      <span class="sample">Sample plan</span>
      {#if env.billing === 'authorized'}<span class="right"><a class="app-control" href={href('settings/billing')}>Billing</a></span>{/if}
    </header>
    <div class="cardbody plan">
      <div>
        <div class="planline"><b>{fmtGB(p.total)}</b><span class="muted">of {fmtGB(PLAN.allowance)} included ingress · {fmtPct(used)}</span></div>
        <div class="meter" role="meter" aria-label="Included ingress used" aria-valuemin="0" aria-valuemax={PLAN.allowance} aria-valuenow={Math.min(p.total, PLAN.allowance)}><i style:width="{Math.min(100, used * 100)}%"></i></div>
      </div>
      <dl class="dl">
        <dt>Beyond the allowance</dt>
        <dd>{env.plan === 'overage' ? 'Ingress continues and is charged as overage.' : 'Hard cap: new ingress is refused until the next period.'}</dd>
        <dt>Charges</dt>
        <dd>{env.billing === 'authorized' ? 'Estimate and invoices are in Billing.' : 'Visible to billing owners only.'}</dd>
      </dl>
    </div>
  </section>
{/if}

<section class="card" aria-labelledby="ingress-title">
  <header>
    <h2 id="ingress-title">Accepted ingress</h2>
    <span class="total"><b data-testid="usage-total">{fmtGB(p.total)}</b> <span class="muted mono">{fmtBytes(p.total)}</span></span>
    <span class="sample">Sample data</span>
    <span class="right">
      <nav class="seg" aria-label="Show as">
        <a href={here({ view: null })} aria-current={view === 'chart' ? 'true' : undefined}>Chart</a>
        <a href={here({ view: 'table' })} aria-current={view === 'table' ? 'true' : undefined}>Table</a>
      </nav>
    </span>
  </header>
  {#if view === 'chart'}
    <div class="cardbody">
      <StackedBars label="Accepted ingress per day, {monthName(p)}" days={p.days} {series} {shown} ontoggle={toggle} xFormat={fmtDay} yFormat={gbAxis} unit="GB" partial={p.partialDay} />
    </div>
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="tablewrap flat" role="region" aria-label="Accepted ingress per day" tabindex="0">
      <table>
        <thead><tr><th>Day (UTC)</th>{#each SOURCES as s (s.key)}<th class="right">{s.label}</th>{/each}<th class="right">Total</th></tr></thead>
        <tbody>
          {#each p.days as day, d (day)}
            {#if p.values.telemetry[d] !== null}
              {@const total = SOURCES.reduce((a, s) => a + p.values[s.key][d], 0)}
              <tr>
                <td class="nowrap">{fmtDay(day)}{d === p.partialDay ? ' (so far)' : ''}</td>
                {#each SOURCES as s (s.key)}<td class="num" title={fmtBytes(p.values[s.key][d])}>{fmtGB(p.values[s.key][d])}</td>{/each}
                <td class="num" title={fmtBytes(total)}><b>{fmtGB(total)}</b></td>
              </tr>
            {/if}
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
</section>

<section class="card" aria-labelledby="sources-title">
  <header><h2 id="sources-title">By source</h2></header>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div class="tablewrap flat" role="region" aria-label="Accepted ingress by source" tabindex="0">
    <table>
      <thead><tr><th>Source</th><th>What counts</th><th class="right">Accepted</th><th class="right">Bytes</th><th class="right">Share</th></tr></thead>
      <tbody>
        {#each SOURCES as s (s.key)}
          <tr>
            <td class="nowrap"><b>{s.label}</b></td>
            <td class="muted small">{s.counts}</td>
            <td class="num">{fmtGB(p.totals[s.key])}</td>
            <td class="num mono muted">{fmtBytes(p.totals[s.key])}</td>
            <td class="num">{fmtPct(p.totals[s.key] / p.total)}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
  <div class="cardfoot">Storing, publishing, compacting, replaying, replicating and reading accepted data never count again. A retried submission counts once.</div>
</section>

<section class="card" aria-labelledby="retained-title" data-testid="retained">
  <header><h2 id="retained-title">Retained storage</h2><span class="muted small">All periods, now. Reported apart from ingress.</span></header>
  <div class="cardbody retained">
    <div><span class="k">Stored, compressed</span><b>{fmtGB(RETAINED.physical)}</b><span class="mono muted">{fmtBytes(RETAINED.physical)}</span></div>
    <div><span class="k">Accepted data it holds</span><b>{fmtGB(RETAINED.logical)}</b><span class="mono muted">{fmtBytes(RETAINED.logical)}</span></div>
    <div><span class="k">Compression</span><b>{(RETAINED.logical / RETAINED.physical).toFixed(1)}×</b><span class="muted small">accepted ÷ stored</span></div>
  </div>
</section>

<style>
  .total { display: inline-flex; gap: 8px; align-items: baseline; flex-wrap: wrap; }
  .total b { font-size: 16px; }
  .plan { display: grid; gap: 14px; }
  .planline { display: flex; flex-wrap: wrap; gap: 4px 10px; align-items: baseline; margin-bottom: 8px; }
  .planline b { font-size: 18px; }
  .flat { border: 0; border-radius: 0; }
  .retained { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(200px, 100%), 1fr)); gap: 14px; }
  .retained > div { display: grid; gap: 2px; }
  .retained .k { font-size: 12px; color: var(--muted); }
  .retained b { font-size: 18px; }
</style>
