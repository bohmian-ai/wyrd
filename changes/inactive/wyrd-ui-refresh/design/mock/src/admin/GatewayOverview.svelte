<!--
  Gateway → Overview: traffic, failures and latency over a range, then usage and known cost per deployment and
  model. Token kinds stay in their own columns and costs in their own currency; unpriced calls are counted, and
  their cost is unknown rather than zero.
-->
<script>
  import LineChart from './LineChart.svelte';
  import { loc, here, href } from './state.svelte.js';
  import { fmtCompact, fmtInt, fmtMoney, fmtPct, fmtDuration, fmtClock, fmtDay } from './format.js';
  import { DEPLOYMENTS, RANGES, timeline, usage } from './gateway-data.js';

  const range = $derived(RANGES[loc.params.range] ? loc.params.range : '7d');
  const deployment = $derived(DEPLOYMENTS.some((d) => d.key === loc.params.deployment) ? loc.params.deployment : 'all');
  const rows = $derived(usage(range).filter((u) => deployment === 'all' || u.deployment === deployment));
  const t = $derived(timeline(range, rows));
  const sum = (k) => rows.reduce((a, u) => a + (u[k] ?? 0), 0);
  const requests = $derived(sum('requests'));
  const costs = $derived.by(() => {
    const by = {};
    for (const u of rows) for (const c of u.costs) by[c.currency] = Math.round(((by[c.currency] ?? 0) + c.amount) * 100) / 100;
    return Object.entries(by);
  });
  const unpriced = $derived(sum('unpriced'));
  const xFormat = $derived(range === '24h' ? fmtClock : fmtDay);
  const name = (key) => DEPLOYMENTS.find((d) => d.key === key)?.name ?? key;
  const pick = (event) => { location.hash = here({ deployment: event.currentTarget.value === 'all' ? null : event.currentTarget.value }); };
</script>

<div class="toolbar">
  <nav class="seg" aria-label="Range">
    {#each Object.entries(RANGES) as [key, r] (key)}<a href={here({ range: key === '7d' ? null : key })} aria-current={range === key ? 'true' : undefined}>{r.label}</a>{/each}
  </nav>
  <label class="sr-only" for="gw-deployment">Deployment</label>
  <select id="gw-deployment" class="app-input" value={deployment} onchange={pick}>
    <option value="all">All deployments</option>
    {#each DEPLOYMENTS as d (d.key)}<option value={d.key}>{d.name}</option>{/each}
  </select>
  <span class="sample">Sample data</span>
</div>

<div class="stats" data-testid="gateway-stats">
  <div class="stat"><span class="v">{fmtCompact(requests)}</span><span class="k">Requests</span></div>
  <div class="stat" class:danger={sum('failed') > 0}><span class="v">{fmtPct(sum('failed') / Math.max(1, requests))}</span><span class="k">Failed · {fmtInt(sum('failed'))}</span></div>
  <div class="stat"><span class="v">{fmtCompact(sum('refused'))}</span><span class="k">Refused by policy</span></div>
  {#each costs as [currency, amount] (currency)}
    <div class="stat"><span class="v">{fmtMoney(amount, currency)}</span><span class="k">Known cost, {currency}</span></div>
  {/each}
  <div class="stat" class:warn={unpriced > 0} data-testid="unpriced"><span class="v">{fmtCompact(unpriced)}</span><span class="k">Unpriced calls · cost unknown</span></div>
</div>

<div class="grid2">
  <section class="card" aria-labelledby="gw-req">
    <header><h2 id="gw-req">Requests by outcome</h2><span class="muted small">per {range === '24h' ? 'hour' : range === '7d' ? '6 hours' : 'day'}</span></header>
    <div class="cardbody"><LineChart label="Requests by outcome" x={t.x} series={t.requests} {xFormat} yFormat={fmtCompact} unit="calls" /></div>
  </section>
  <section class="card" aria-labelledby="gw-lat">
    <header><h2 id="gw-lat">Latency</h2><span class="muted small">call start to last token</span></header>
    <div class="cardbody"><LineChart label="Call latency" x={t.x} series={t.latency} {xFormat} yFormat={(v) => fmtDuration(v)} unit="seconds" /></div>
  </section>
</div>

<section class="card" aria-labelledby="gw-by">
  <header><h2 id="gw-by">By deployment and model</h2><span class="muted small">{RANGES[range].label}</span></header>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div class="tablewrap flat" role="region" aria-label="Usage by deployment and model" tabindex="0">
    <table>
      <thead>
        <tr>
          <th>Deployment</th><th>Model</th><th class="right">Requests</th><th class="right">Failed</th><th class="right">Refused</th><th class="right">p95</th>
          <th class="right">Input tokens</th><th class="right">Output tokens</th><th class="right">Cached input</th><th class="right">Known cost</th><th class="right">Unpriced</th><th><span class="sr-only">Calls</span></th>
        </tr>
      </thead>
      <tbody>
        {#each rows as u (u.deployment + u.model)}
          <tr data-model={u.model}>
            <td class="nowrap"><a href={href('settings/gateway', { tab: 'deployments', d: u.deployment })}>{name(u.deployment)}</a></td>
            <td class="mono nowrap">{u.model}</td>
            <td class="num">{fmtInt(u.requests)}</td>
            <td class="num">{fmtInt(u.failed)}</td>
            <td class="num">{fmtInt(u.refused)}</td>
            <td class="num">{fmtDuration(u.p95)}</td>
            <td class="num">{fmtCompact(u.input)}</td>
            <td class="num">{u.output === null ? '—' : fmtCompact(u.output)}</td>
            <td class="num">{u.cached === null ? '—' : fmtCompact(u.cached)}</td>
            <td class="num" data-testid="cost">
              {#each u.costs as c, i (c.currency)}{#if i}<br />{/if}{fmtMoney(c.amount, c.currency)}{/each}
              {#if !u.costs.length}<span class="unknown">Unknown</span>{:else if u.unpriced}<br /><span class="muted">+ unknown</span>{/if}
            </td>
            <td class="num">{u.unpriced ? fmtInt(u.unpriced) : '—'}</td>
            <td class="nowrap"><a href={href('elsewhere/Observe', { deployment: u.deployment, model: u.model })}>Calls</a></td>
          </tr>
        {:else}
          <tr><td colspan="12" class="muted">No calls in this range.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>
  <div class="cardfoot">
    <span>Known cost: {costs.map(([c, a]) => `${fmtMoney(a, c)} ${c}`).join(' · ') || 'none'}. Currencies are not combined.</span>
    {#if unpriced}<span>{fmtInt(unpriced)} calls have no usable price; see <a class="inline" href={href('settings/gateway', { tab: 'pricing' })}>Pricing</a>.</span>{/if}
  </div>
</section>

<style>
  .flat { border: 0; border-radius: 0; }
  .cardfoot a.inline { margin-left: 0; }
</style>
