<!--
  Gateway → Overview: traffic, failures and latency over a range, then usage and known cost per deployment and
  model. Token kinds stay in their own columns and costs in their own currency; unpriced calls are counted, and
  their cost is unknown rather than zero. Each panel is its own read and loads or fails on its own; the model
  table pages without reloading the range panels. Call recording health is the answering server's own, from its
  Overview view.
-->
<script lang="ts">
  import { goto } from '$app/navigation';
  import LineChart from '$lib/LineChart.svelte';
  import { DEFAULT_RANGE, RANGES, fmtClock, fmtCompact, fmtDay, fmtInt, fmtMoney, fmtPct, fmtSeconds, fmtWhen, type ModelKey } from '$lib/gateway';
  import type { Problem } from 'wyrd-ai-ui/loaders';
  import Refusal from '../Refusal.svelte';
  import More from './More.svelte';
  import type { PageData } from './$types';

  interface Props {
    data: Extract<PageData, { tab: 'overview' }>;
    here: (change: Record<string, string | null>) => string;
    to: (path: string, params?: Record<string, string>) => string;
  }
  let { data, here, to }: Props = $props();
  const o = $derived(data.overview!);
  const listed = $derived('problem' in o.view ? null : o.view);
  const xFormat = $derived(o.range === '24h' ? fmtClock : fmtDay);
  /** Gateway call spans in Observe over this range. */
  const calls = $derived(to('/observe', { signal: 'traces', last: o.range, where: JSON.stringify([{ column: 'service_name', value: 'wyrd.gateway' }]) }));
  /** A status time, or that this server has none. */
  const at = (iso: string | null | undefined) => (iso ? fmtWhen(Date.parse(iso)) : 'never on this server');
  /** The deployment names the select offers: the view's first page, then each page More appends, until the data changes. */
  let names = $derived(listed?.deployments ?? []);
  let next = $derived(listed?.next ?? null);
  /**
   * A range or deployment change, or choosing the shown range again, reads a new population: it drops the frozen
   * window and the model cursor, so the server resolves one new window for every panel and the table.
   */
  const fresh = (change: Record<string, string | null>) => here({ ...change, at: null, after: null, before: null });
  const pick = (event: Event) => {
    const value = (event.currentTarget as HTMLSelectElement).value;
    void goto(fresh({ deployment: value === 'all' ? null : value }), { keepFocus: true, noScroll: true });
  };
  /** The model-table page after or before `model`, over the window this page shows, which stays in the URL. */
  const page = (side: 'after' | 'before', model: ModelKey) => here({ after: null, before: null, [side]: JSON.stringify(model) });
  const unknown = (cell: unknown) => (cell === null ? 'Unavailable' : '');
  /** Range totals the table footer repeats: both tile reads, or null while either loads or when either failed. */
  const footer = $derived(Promise.all([o.tiles, o.costs]).then(([t, c]) => (t.value && c.value ? { unpriced: t.value.unpriced, costs: c.value } : null)));
</script>

{#snippet failed(problem: Problem | null | undefined, what: string, testid: string)}
  <div class="app-problem" role="alert" data-state={problem?.status === 403 ? 'unauthorized' : 'error'} data-testid={testid}>
    <strong>{problem?.status === 403 ? "⊘ You can't read Gateway calls in this workspace" : `✕ ${what} unavailable`}</strong>
    <p>{problem?.status === 403 ? 'Reading calls needs a Bifrost read grant. Ask a workspace administrator.' : 'Please try again later. No figure is shown rather than a wrong one.'}</p>
    {#if problem}<code>{problem.code}</code>{/if}
  </div>
{/snippet}
{#snippet loading(what: string)}<p class="muted small" role="status">Loading {what}…</p>{/snippet}

{#if !listed}
  <Refusal problem={'problem' in o.view ? o.view.problem : null} action="Manage the LLM Gateway" />
{:else}
  <div class="toolbar">
    <nav class="seg" aria-label="Range">
      {#each Object.entries(RANGES) as [key, r] (key)}<a href={fresh({ range: key === DEFAULT_RANGE ? null : key })} aria-current={o.range === key ? 'true' : undefined}>{r.label}</a>{/each}
    </nav>
    <label class="sr-only" for="gw-deployment">Deployment</label>
    <select id="gw-deployment" class="app-input" value={o.deployment ?? 'all'} onchange={pick}>
      <option value="all">All deployments</option>
      <!-- The view lists one page of names at a time; a chosen deployment beyond those shown stays selectable. -->
      {#each o.deployment && !names.includes(o.deployment) ? [...names, o.deployment] : names as name (name)}<option value={name}>{name}</option>{/each}
    </select>
    {#if next}<More list="overview" after={next} label="More deployments" onpage={(items: string[], cursor) => ((names = [...names, ...items]), (next = cursor))} />{/if}
  </div>

  <div class="stats" data-testid="gateway-stats">
    {#await o.tiles}
      {@render loading('call counts')}
    {:then tiles}
      {#if tiles.value}
        {@const t = tiles.value}
        <div class="stat"><span class="v">{fmtCompact(t.requests)}</span><span class="k">Requests</span></div>
        <div class="stat" class:danger={t.failed > 0}><span class="v">{fmtPct(t.failed / Math.max(1, t.requests))}</span><span class="k">Failed · {fmtInt(t.failed)}</span></div>
        <div class="stat"><span class="v">{fmtCompact(t.refused)}</span><span class="k">Refused by policy</span></div>
      {:else}{@render failed(tiles.problem, 'Call counts are', 'overview-problem')}{/if}
    {:catch}{@render failed(null, 'Call counts are', 'overview-problem')}{/await}
    {#await o.costs}
      {@render loading('known cost')}
    {:then costs}
      {#if costs.value}
        {#each costs.value as c (c.currency)}
          <div class="stat"><span class="v">{fmtMoney(c.amount, c.currency)}</span><span class="k">Known cost, {c.currency}</span></div>
        {/each}
      {:else}{@render failed(costs.problem, 'Known cost is', 'costs-problem')}{/if}
    {:catch}{@render failed(null, 'Known cost is', 'costs-problem')}{/await}
    {#await o.tiles then tiles}
      {#if tiles.value}<div class="stat" class:warn={tiles.value.unpriced > 0} data-testid="unpriced"><span class="v">{fmtCompact(tiles.value.unpriced)}</span><span class="k">Unpriced calls · cost unknown</span></div>{/if}
    {/await}
  </div>

  <div class="grid2">
    <section class="card" aria-labelledby="gw-req">
      <header><h2 id="gw-req">Requests by outcome</h2><span class="muted small">per {RANGES[o.range].per}</span></header>
      <div class="cardbody" data-testid="outcomes">
        {#await o.outcomes}
          {@render loading('requests')}
        {:then outcomes}
          {#if outcomes.value}
            <LineChart
              label="Requests by outcome"
              x={outcomes.value.x}
              series={[
                { label: 'Succeeded', values: outcomes.value.succeeded },
                { label: 'Failed', values: outcomes.value.failed },
                { label: 'Refused by policy', values: outcomes.value.refused }
              ]}
              {xFormat}
              yFormat={fmtCompact}
              unit="calls"
            />
          {:else}{@render failed(outcomes.problem, 'Requests are', 'outcomes-problem')}{/if}
        {:catch}{@render failed(null, 'Requests are', 'outcomes-problem')}{/await}
      </div>
    </section>
    <section class="card" aria-labelledby="gw-lat">
      <header><h2 id="gw-lat">Latency</h2><span class="muted small">call start to completion</span></header>
      <div class="cardbody" data-testid="latency">
        {#await o.latency}
          {@render loading('latency')}
        {:then latency}
          {#if latency.value}
            <LineChart
              label="Call latency"
              x={latency.value.x}
              series={[
                { label: 'p50', values: latency.value.p50 },
                { label: 'p95', values: latency.value.p95 }
              ]}
              {xFormat}
              yFormat={(v) => fmtSeconds(v)}
              unit="seconds"
            />
          {:else}{@render failed(latency.problem, 'Latency is', 'latency-problem')}{/if}
        {:catch}{@render failed(null, 'Latency is', 'latency-problem')}{/await}
      </div>
    </section>
  </div>

  <section class="card" aria-labelledby="gw-by">
    <header><h2 id="gw-by">By deployment and model</h2><span class="muted small">{RANGES[o.range].label}</span></header>
    {#if data.models}{#await data.models}
      <div class="cardbody">{@render loading('models')}</div>
    {:then models}
      {#if models.value}
        {@const m = models.value}
        {#if m.tokens || m.costs}<div class="cardbody">{@render failed(m.tokens ?? m.costs, m.tokens ? 'Token totals are' : 'Model costs are', 'enrichment-problem')}</div>{/if}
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
              {#each m.rows as u (u.deployment + '\u0000' + u.model)}
                <tr data-model={u.model}>
                  <td class="nowrap"><a href={to('gateway', { tab: 'deployments', d: u.deployment })}>{u.deployment}</a></td>
                  <td class="mono nowrap">{u.model}</td>
                  <td class="num">{fmtInt(u.requests)}</td>
                  <td class="num">{fmtInt(u.failed)}</td>
                  <td class="num">{fmtInt(u.refused)}</td>
                  <td class="num" data-testid="p95">{fmtSeconds(u.p95)}</td>
                  {#each ['input_tokens', 'output_tokens', 'cache_read_input_tokens'] as const as dimension (dimension)}
                    {@const tokens = u.tokens?.[dimension]}
                    <td class="num" title={tokens}>{unknown(u.tokens) || fmtCompact(tokens === undefined ? null : Number(tokens))}</td>
                  {/each}
                  <td class="num" data-testid="cost">
                    {#if !u.costs}<span class="unknown">Unavailable</span>
                    {:else}
                      {#each u.costs as c, i (c.currency)}{#if i}<br />{/if}{fmtMoney(c.amount, c.currency)}{/each}
                      {#if !u.costs.length}<span class="unknown">Unknown</span>{:else if u.unpriced}<br /><span class="muted">+ unknown</span>{/if}
                    {/if}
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
          {#await footer then f}
            {#if f}
              <span>Known cost: {f.costs.map((c) => `${fmtMoney(c.amount, c.currency)} ${c.currency}`).join(' · ') || 'none'}. Currencies are not combined.</span>
              {#if f.unpriced}<span>{fmtInt(f.unpriced)} calls have no usable price; see <a class="inline" href={to('gateway', { tab: 'pricing' })}>Pricing</a>.</span>{/if}
            {/if}
          {/await}
          {#if m.previous || m.next}
            <span class="pager">
              {#if m.previous}<a class="app-control" href={page('before', m.previous)} data-testid="models-previous">Previous models</a>{/if}
              {#if m.next}<a class="app-control" href={page('after', m.next)} data-testid="models-next">Next models</a>{/if}
            </span>
          {/if}
        </div>
      {:else}<div class="cardbody">{@render failed(models.problem, 'Models are', 'models-problem')}</div>{/if}
    {:catch}<div class="cardbody">{@render failed(null, 'Models are', 'models-problem')}</div>{/await}{/if}
  </section>

  <section class="card" aria-labelledby="gw-rec" data-testid="recording">
    <header><h2 id="gw-rec">Call recording</h2><span class="muted small">This server only, counted in its memory; other servers keep their own</span></header>
    <div class="cardbody">
      {#if listed}
        {@const r = listed.recording}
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
  .flat th,
  .flat td {
    padding: 8px 6px;
  }
  .flat th {
    font-size: 11px;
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
  .pager {
    display: inline-flex;
    gap: 8px;
    margin-left: auto;
  }
</style>
