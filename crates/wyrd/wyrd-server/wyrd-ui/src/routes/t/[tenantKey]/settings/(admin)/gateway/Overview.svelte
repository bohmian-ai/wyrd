<!--
  Gateway → Overview: traffic, failures and latency over a range, then usage and known cost per deployment and
  model. Token kinds stay in their own columns and costs in their own currency; unpriced calls are counted, and
  their cost is unknown rather than zero. Call recording health is the answering server's own, from its Overview view.
-->
<script lang="ts">
  import { goto } from '$app/navigation';
  import LineChart from '$lib/LineChart.svelte';
  import { DEFAULT_RANGE, RANGES, fmtClock, fmtCompact, fmtDay, fmtInt, fmtMoney, fmtPct, fmtSeconds, fmtWhen } from '$lib/gateway';
  import Refusal from '../Refusal.svelte';
  import More from './More.svelte';
  import type { PageData } from './$types';

  interface Props {
    data: Extract<PageData, { tab: 'overview' }>;
    here: (change: Record<string, string | null>) => string;
    to: (path: string, params?: Record<string, string>) => string;
  }
  let { data, here, to }: Props = $props();
  const o = $derived(data.overview);
  const xFormat = $derived(data.range === '24h' ? fmtClock : fmtDay);
  /** Gateway call spans in Observe over this range. */
  const calls = $derived(to('/observe', { signal: 'traces', last: data.range, where: JSON.stringify([{ column: 'service_name', value: 'wyrd.gateway' }]) }));
  /** A status time, or that this server has none. */
  const at = (iso: string | null | undefined) => (iso ? fmtWhen(Date.parse(iso)) : 'never on this server');
  /** The deployment names the select offers: the view's first page, then each page More appends, until the data changes. */
  let names = $derived(data.deployments ?? []);
  let next = $derived(data.next);
  const pick = (event: Event) => {
    const value = (event.currentTarget as HTMLSelectElement).value;
    void goto(here({ deployment: value === 'all' ? null : value }), { keepFocus: true, noScroll: true });
  };
</script>

{#if data.problem || !data.deployments || !data.recording}
  <Refusal problem={data.problem} action="Manage the LLM Gateway" />
{:else}
  <div class="toolbar">
    <nav class="seg" aria-label="Range">
      {#each Object.entries(RANGES) as [key, r] (key)}<a href={here({ range: key === DEFAULT_RANGE ? null : key })} aria-current={data.range === key ? 'true' : undefined}>{r.label}</a>{/each}
    </nav>
    <label class="sr-only" for="gw-deployment">Deployment</label>
    <select id="gw-deployment" class="app-input" value={data.deployment ?? 'all'} onchange={pick}>
      <option value="all">All deployments</option>
      <!-- The view lists one page of names at a time; a chosen deployment beyond those shown stays selectable. -->
      {#each data.deployment && !names.includes(data.deployment) ? [...names, data.deployment] : names as name (name)}<option value={name}>{name}</option>{/each}
    </select>
    {#if next}<More list="overview" after={next} label="More deployments" onpage={(items: string[], cursor) => ((names = [...names, ...items]), (next = cursor))} />{/if}
  </div>

  {#if !o}
    <div class="app-problem" role="alert" data-state={data.overviewProblem?.status === 403 ? 'unauthorized' : 'error'} data-testid="overview-problem">
      <strong>{data.overviewProblem?.status === 403 ? "⊘ You can't read Gateway calls in this workspace" : '✕ Gateway calls are unavailable'}</strong>
      <p>{data.overviewProblem?.status === 403 ? 'Reading calls needs a Bifrost read grant. Ask a workspace administrator.' : 'Please try again later. No figure is shown rather than a wrong one.'}</p>
      <code>{data.overviewProblem?.code}</code>
    </div>
  {:else}
    <div class="stats" data-testid="gateway-stats">
      <div class="stat"><span class="v">{fmtCompact(o.totals.requests)}</span><span class="k">Requests</span></div>
      <div class="stat" class:danger={o.totals.failed > 0}><span class="v">{fmtPct(o.totals.failed / Math.max(1, o.totals.requests))}</span><span class="k">Failed · {fmtInt(o.totals.failed)}</span></div>
      <div class="stat"><span class="v">{fmtCompact(o.totals.refused)}</span><span class="k">Refused by policy</span></div>
      {#each o.costs as c (c.currency)}
        <div class="stat"><span class="v">{fmtMoney(c.amount, c.currency)}</span><span class="k">Known cost, {c.currency}</span></div>
      {/each}
      <div class="stat" class:warn={o.totals.unpriced > 0} data-testid="unpriced"><span class="v">{fmtCompact(o.totals.unpriced)}</span><span class="k">Unpriced calls · cost unknown</span></div>
    </div>

    <div class="grid2">
      <section class="card" aria-labelledby="gw-req">
        <header><h2 id="gw-req">Requests by outcome</h2><span class="muted small">per {RANGES[data.range].per}</span></header>
        <div class="cardbody">
          <LineChart
            label="Requests by outcome"
            x={o.timeline.x}
            series={[
              { label: 'Succeeded', values: o.timeline.succeeded },
              { label: 'Failed', values: o.timeline.failed },
              { label: 'Refused by policy', values: o.timeline.refused }
            ]}
            {xFormat}
            yFormat={fmtCompact}
            unit="calls"
          />
        </div>
      </section>
      <section class="card" aria-labelledby="gw-lat">
        <header><h2 id="gw-lat">Latency</h2><span class="muted small">call start to last token</span></header>
        <div class="cardbody">
          <LineChart
            label="Call latency"
            x={o.timeline.x}
            series={[
              { label: 'p50', values: o.timeline.p50 },
              { label: 'p95', values: o.timeline.p95 }
            ]}
            {xFormat}
            yFormat={(v) => fmtSeconds(v)}
            unit="seconds"
          />
        </div>
      </section>
    </div>

    <section class="card" aria-labelledby="gw-by">
      <header><h2 id="gw-by">By deployment and model</h2><span class="muted small">{RANGES[data.range].label}</span></header>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
      <div class="tablewrap flat" role="region" aria-label="Usage by deployment and model" tabindex="0">
        <table>
          <thead>
            <tr>
              <th>Deployment</th><th>Model</th><th class="right">Requests</th><th class="right">Failed</th><th class="right">Refused</th><th class="right">p95</th>
              <th class="right">Input tokens</th><th class="right">Output tokens</th><th class="right">Cached input</th><th class="right">Known cost</th><th class="right">Unpriced</th><th><span class="sr-only">Calls</span></th>
            </tr>
          </thead>
          <tbody>
            {#each o.models as u (u.deployment + '\u0000' + u.model)}
              <tr data-model={u.model}>
                <td class="nowrap"><a href={to('gateway', { tab: 'deployments', d: u.deployment })}>{u.deployment}</a></td>
                <td class="mono nowrap">{u.model}</td>
                <td class="num">{fmtInt(u.requests)}</td>
                <td class="num">{fmtInt(u.failed)}</td>
                <td class="num">{fmtInt(u.refused)}</td>
                <td class="num" data-testid="p95">{fmtSeconds(u.p95)}</td>
                <td class="num">{fmtCompact(u.tokens.input_tokens)}</td>
                <td class="num">{fmtCompact(u.tokens.output_tokens)}</td>
                <td class="num">{fmtCompact(u.tokens.cache_read_input_tokens)}</td>
                <td class="num" data-testid="cost">
                  {#each u.costs as c, i (c.currency)}{#if i}<br />{/if}{fmtMoney(c.amount, c.currency)}{/each}
                  {#if !u.costs.length}<span class="unknown">Unknown</span>{:else if u.unpriced}<br /><span class="muted">+ unknown</span>{/if}
                </td>
                <td class="num">{u.unpriced ? fmtInt(u.unpriced) : '—'}</td>
                <td class="nowrap"><a href={calls}>Calls</a></td>
              </tr>
            {:else}
              <tr><td colspan="12" class="muted">No calls in this range.</td></tr>
            {/each}
          </tbody>
        </table>
      </div>
      <div class="cardfoot">
        <span>Known cost: {o.costs.map((c) => `${fmtMoney(c.amount, c.currency)} ${c.currency}`).join(' · ') || 'none'}. Currencies are not combined.</span>
        {#if o.totals.unpriced}<span>{fmtInt(o.totals.unpriced)} calls have no usable price; see <a class="inline" href={to('gateway', { tab: 'pricing' })}>Pricing</a>.</span>{/if}
      </div>
    </section>
  {/if}

  <section class="card" aria-labelledby="gw-rec" data-testid="recording">
    <header><h2 id="gw-rec">Call recording</h2><span class="muted small">This server only, counted in its memory; other servers keep their own</span></header>
    <div class="cardbody">
      {#if data.recording}
        {@const r = data.recording}
        <dl class="dl">
          <dt>Rows staged for Bifrost</dt><dd data-testid="recording-staged">{fmtInt(r.staged)} · last {at(r.last_staged_at)}</dd>
          <dt>Rows lost</dt>
          <dd data-testid="recording-dropped" class:bad={r.dropped > 0}>{fmtInt(r.dropped)} · last {at(r.last_dropped_at)}{#if r.last_drop_reason}{' · reason '}<code>{r.last_drop_reason}</code>{/if}</dd>
        </dl>
      {/if}
    </div>
  </section>
{/if}

<style>
  .flat {
    border: 0;
    border-radius: 0;
  }
  .bad {
    color: var(--danger);
  }
  .cardfoot a.inline {
    margin-left: 0;
  }
  /* The deployment filter sits beside the range at its own width, as in the approved mock. */
  .toolbar select.app-input {
    width: auto;
    margin-left: 0;
  }
</style>
