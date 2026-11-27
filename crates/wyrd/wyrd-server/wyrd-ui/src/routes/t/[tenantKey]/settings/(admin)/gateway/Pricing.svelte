<!--
  Gateway → Pricing: the public catalog snapshot the server refreshes in the background, and the price in force
  for each model, where a tenant's negotiated price overrides the catalog. Every call records the price version
  it was admitted under. A model without a usable price stays unknown and is never shown as zero.
-->
<script lang="ts">
  import { enhance } from '$app/forms';
  import { page } from '$app/state';
  import type { SubmitFunction } from '@sveltejs/kit';
  import { guidance } from '$lib/Entry.svelte';
  import { PRICE_DIMENSIONS, adapterLabel, fmtClock, fmtMoney, fmtWhen, modelPath, perMillion, tiered, type PriceField } from '$lib/gateway';
  import type { WyrdProblem } from '$lib/server/problem';
  import type { CardTypes } from 'wyrd-ai';
  import Refusal from '../Refusal.svelte';
  import type { PageData } from './$types';

  type Form = { problem?: WyrdProblem; section?: string; at?: number; model?: string; view?: CardTypes.GatewayPricingView } | null | undefined;
  interface Props {
    data: Extract<PageData, { tab: 'pricing' }>;
    form: Form;
    here: (change: Record<string, string | null>) => string;
    to: (path: string, params?: Record<string, string>) => string;
  }
  let { data, form, here, to }: Props = $props();
  /** The loaded view, or the one a price save answered with, applied in place of a page reload. */
  const view = $derived(form?.view ?? data.view.value);
  const catalog = $derived(view?.catalog);
  const prices = $derived(view?.models ?? []);
  const CURRENCY = $derived(view?.currency ?? 'USD');
  /** The opened model, with one page of its retained versions; the server reads them only when a model is open. */
  const history = $derived(view?.history ?? null);
  const open = $derived(history?.summary ?? null);
  const at = (iso: string | null | undefined) => (iso ? fmtWhen(Date.parse(iso)) : 'never');
  const day = (iso: string) => iso.slice(0, 10);
  const price = (v: number | null) => (v === null ? null : fmtMoney(v, CURRENCY, 2));
  const refresh = (seconds: number) => (seconds === 3600 ? 'Hourly' : seconds % 3600 === 0 ? `Every ${seconds / 3600} hours` : seconds % 60 === 0 ? `Every ${seconds / 60} minutes` : `Every ${seconds} seconds`);
  /** Version rows, newest first; the one analytics uses for new calls is marked. */
  function versions(p: NonNullable<typeof open>) {
    const inForce = p.analytics?.version;
    const rows = (history?.versions ?? []).map((entry) => ({
      version: entry.version,
      from: day(entry.effective_at),
      source: entry.active ? 'Tenant override' : 'Tenant override, removed',
      currency: entry.currency
    }));
    for (const view of [p.analytics, p.enforcement])
      if (view?.source === 'catalog' && !rows.some((r) => r.version === view.version)) rows.push({ version: view.version, from: '—', source: 'Catalog', currency: view.currency });
    return rows.map((r) => ({ ...r, active: r.version === inForce }));
  }

  const today = $derived(new Date(data.now).toISOString().slice(0, 10));
  type Fields = Record<PriceField, string> & { currency: string; from: string };
  let fields = $state<Fields>({ input: '', output: '', cached: '', currency: 'USD', from: '' });
  let editing = $state(false);
  /** Messages show once a save was refused, and then follow the edits. */
  let refused = $state(false);
  const errors = $derived(refused ? check() : {});
  const changed = $derived(form?.section === 'pricing' && !form.problem && form.model && open && form.model === modelPath(open.model) ? form.at : null);
  let answered = $state(false);
  function start(p: (typeof prices)[number]) {
    const rates = p.analytics?.rates ?? [];
    const value = (dimension: string) => perMillion(rates, dimension)?.toString() ?? '';
    fields = { input: value('input_tokens'), output: value('output_tokens'), cached: value('cache_read_input_tokens'), currency: CURRENCY, from: today };
    refused = false;
    answered = false;
    editing = true;
  }
  const rate = (v: string) => v.trim() === '' || /^\d+(\.\d{1,6})?$/.test(v.trim());
  function check() {
    const e: Partial<Record<PriceField | 'currency' | 'from', string>> = {};
    for (const f of ['input', 'output', 'cached'] as const) if (!rate(fields[f])) e[f] = 'A price of 0 or more per million tokens, or blank';
    if (!fields.input.trim() && !fields.output.trim()) e.input = 'Set an input or output price';
    if (fields.currency !== CURRENCY) e.currency = `Active prices and budgets share one currency. This workspace uses ${CURRENCY}.`;
    if (!/^\d{4}-\d{2}-\d{2}$/.test(fields.from) || Number.isNaN(Date.parse(fields.from))) e.from = 'A date, YYYY-MM-DD';
    return e;
  }
  const save: SubmitFunction = ({ cancel }) => {
    if (Object.keys(check()).length) {
      refused = true;
      cancel();
      return;
    }
    refused = false;
    return async ({ result, update }) => {
      await update({ reset: false, invalidateAll: false });
      answered = true;
      if (result.type === 'success') editing = false;
    };
  };
  const removed: SubmitFunction = () => async ({ update }) => {
    await update({ invalidateAll: false });
    answered = true;
  };
</script>

{#if data.view.problem || !catalog}
  <Refusal problem={data.view.problem} action="Manage the LLM Gateway" />
{:else}
  <section class="card" aria-labelledby="p-catalog" data-testid="catalog">
    <header>
      <h2 id="p-catalog">Price catalog</h2>
      {#if catalog.state === 'stale'}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Stale: using the last good snapshot</span>
      {:else if catalog.state === 'unavailable'}<span class="pill danger"><span class="g" aria-hidden="true">✕</span>Unavailable: no snapshot yet</span>
      {:else}<span class="pill ok"><span class="g" aria-hidden="true">✓</span>Current</span>{/if}
    </header>
    {#if catalog.state !== 'current'}
      <div class="cardbody">
        <div class="note warn flush">
          <span class="g" aria-hidden="true">!</span>
          <div class="grow">
            {catalog.last_error ? `The last fetch failed: ${catalog.last_error}.` : 'The catalog has not been fetched yet.'}
            {catalog.state === 'stale' ? 'Prices from the last good snapshot stay in use until a fetch succeeds.' : 'Calls without a tenant price are unpriced until a fetch succeeds.'}
          </div>
        </div>
      </div>
    {/if}
    <div class="cardbody">
      <dl class="dl">
        <dt>Source</dt><dd>{catalog.source}, public list prices. Indicative; your provider's invoice is final.</dd>
        <dt>Snapshot in use</dt><dd>{#if catalog.revision}<span class="mono">{catalog.revision}</span>, fetched {at(catalog.fetched_at)}{:else}<span class="muted">None</span>{/if}</dd>
        <dt>Refresh</dt><dd>{refresh(catalog.refresh_interval_seconds)}, in the background. Last attempt {at(catalog.last_attempt_at)}.</dd>
        <dt>Price changes</dt><dd>Each call keeps the price version it was admitted under, so earlier costs do not change.</dd>
      </dl>
    </div>
  </section>

  <section class="card" aria-labelledby="p-models">
    <header><h2 id="p-models">Prices in force</h2><span class="muted small">{CURRENCY} per million tokens</span></header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
    <div class="tablewrap flat" role="region" aria-label="Prices in force" tabindex="0">
      <table>
        <thead><tr><th>Model</th><th>Source</th><th class="right">Input</th><th class="right">Output</th><th class="right">Cached input</th><th>State</th><th class="right"><span class="sr-only">Actions</span></th></tr></thead>
        <tbody>
          {#each prices as p (modelPath(p.model))}
            {@const e = p.analytics}
            {@const path = modelPath(p.model)}
            <tr class:selected={open && modelPath(open.model) === path} data-model={path}>
              <td><span class="mono">{p.model.model}</span><br /><span class="muted small">{p.adapter ? adapterLabel(p.adapter) : 'Provider'} · {p.model.deployment}</span></td>
              <td class="nowrap">
                {#if !e}<span class="muted">None</span>
                {:else if e.source === 'tenant'}Tenant override<br /><span class="muted small">from {p.since ? day(p.since) : e.version}</span>
                {:else}Catalog<br /><span class="muted small mono">{catalog.revision}</span>{/if}
              </td>
              {#each PRICE_DIMENSIONS as [f, dimension] (f)}
                {@const value = e ? price(perMillion(e.rates, dimension)) : null}
                <td class="num" data-testid="price-{f}">
                  {#if !e}<span class="unknown">Unknown</span>
                  {:else if value === null}<span class="muted" title="Not billed for this model">—</span>
                  {:else}{value}{/if}
                </td>
              {/each}
              <td>
                {#if !e}<span class="pill warn"><span class="g" aria-hidden="true">!</span>No price: calls unpriced</span>
                {:else}<span class="pill ok"><span class="g" aria-hidden="true">✓</span>Priced</span>{/if}
              </td>
              <td class="right nowrap"><a class="app-control" href={here({ model: open && modelPath(open.model) === path ? null : path, before: null })} aria-expanded={!!open && modelPath(open.model) === path} onclick={() => (editing = false)}>{open && modelPath(open.model) === path ? 'Close' : 'Details'}</a></td>
            </tr>
          {:else}
            <tr><td colspan="7" class="muted">No deployment names a model yet, so no price is in force.</td></tr>
          {/each}
        </tbody>
      </table>
    </div>
    {#if view?.next}<div class="cardfoot"><span></span><a class="app-control" href={here({ after: view.next, model: null, before: null })}>More models</a></div>{/if}

    {#if open}
      {@const e = open.analytics}
      {@const path = modelPath(open.model)}
      <div class="cardbody detail" data-testid="price-detail">
        <h3><span class="mono">{path}</span></h3>
        {#if !prices.some((p) => modelPath(p.model) === path)}<p class="small muted">This model is not on the page of prices above.</p>{/if}
        {#if e && tiered(e.rates)}<p class="small"><b>Condition.</b> Rates change once a call's input passes a token threshold; the table shows the lowest tier.</p>{/if}
        {#if !e}<p class="small">The catalog has no price for this model, so its calls are unpriced and their cost is unknown. A negotiated price applies to calls admitted from its start; earlier calls stay unpriced.</p>{/if}
        {#if open.enforcement && open.enforcement.version !== e?.version}<p class="small">Budgets value calls at <span class="mono">{open.enforcement.version}</span> until the budget policy is saved again.</p>{/if}
        {#if answered && form?.problem}
          <p class="small" role="alert"><span class="badg">⊘</span> Not saved: {form.problem.title}. {guidance(form.problem)} Nothing was changed.</p>
        {:else if changed}<p class="small" role="status"><span class="okg">✓</span> Changed at {fmtClock(changed)} UTC.</p>{/if}

        <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
        <div class="tablewrap" role="region" aria-label="Price versions for {path}" tabindex="0">
          <table class="versions">
            <thead><tr><th>Version</th><th>Applies from</th><th>Source</th><th>Currency</th><th>For new calls</th></tr></thead>
            <tbody>
              {#each versions(open) as v (v.version)}
                <tr><td class="mono">{v.version}</td><td>{v.from}</td><td>{v.source}</td><td class="mono">{v.currency}</td><td>{v.active ? '✓ Yes' : 'No'}</td></tr>
              {:else}
                <tr><td colspan="5" class="muted">No price versions. Every call so far is unpriced.</td></tr>
              {/each}
            </tbody>
          </table>
        </div>
        {#if history?.next_before}<a class="app-control" href={here({ before: history.next_before })}>Older versions</a>{/if}

        {#if editing}
          <form class="override" method="POST" action="?/price" use:enhance={save} novalidate data-testid="override-form">
            <input type="hidden" name="model" value={path} />
            <input type="hidden" name="after" value={page.url.searchParams.get('after') ?? ''} />
            <h4>{open.overridden ? 'Edit negotiated price' : 'Set negotiated price'}</h4>
            <div class="formgrid">
              {#each PRICE_DIMENSIONS as [f, , label] (f)}
                <div class="field">
                  <label for="o-{f}">{label}, per million tokens</label>
                  <input id="o-{f}" class="app-input mono" name={f} inputmode="decimal" bind:value={fields[f]} aria-invalid={!!errors[f]} placeholder="Not billed" />
                  {#if errors[f]}<p class="field-error">{errors[f]}</p>{/if}
                </div>
              {/each}
              <div class="field">
                <label for="o-currency">Currency</label>
                <select id="o-currency" class="app-input" name="currency" bind:value={fields.currency} aria-invalid={!!errors.currency}>
                  {#each [...new Set([CURRENCY, 'USD', 'EUR'])] as c (c)}<option>{c}</option>{/each}
                </select>
                {#if errors.currency}<p class="field-error">{errors.currency}</p>{/if}
              </div>
              <div class="field">
                <label for="o-from">Applies from (UTC)</label>
                <input id="o-from" class="app-input mono" name="from" bind:value={fields.from} aria-invalid={!!errors.from} />
                {#if errors.from}<p class="field-error">{errors.from}</p>{:else}<span class="hint">Calls admitted earlier keep their price.</span>{/if}
              </div>
            </div>
            <div class="buttons">
              <button class="app-control primary" type="submit">Save</button>
              <button class="app-control" type="button" onclick={() => (editing = false)}>Cancel</button>
            </div>
          </form>
        {:else}
          <div class="buttons">
            <button class="app-control" type="button" onclick={() => start(open)} data-testid="override-start">{open.overridden ? 'Edit negotiated price' : 'Set negotiated price'}</button>
            {#if open.overridden}
              <form method="POST" action="?/unprice" use:enhance={removed} class="inline"><input type="hidden" name="model" value={path} /><input type="hidden" name="after" value={page.url.searchParams.get('after') ?? ''} /><button class="app-control danger" type="submit">Remove override</button></form>
            {/if}
            <a class="app-control" href={to('gateway', { deployment: open.model.deployment })}>Usage for this model</a>
          </div>
        {/if}
      </div>
    {/if}
  </section>
{/if}

<style>
  .flat {
    border: 0;
    border-radius: 0;
  }
  .flush {
    margin-bottom: 0;
  }
  .detail {
    border-top: 1px solid var(--border-soft);
    display: grid;
    gap: 12px;
  }
  .detail h3 {
    font-size: 14px;
  }
  .versions {
    font-size: 13px;
  }
  .versions td,
  .versions th {
    padding: 8px 12px;
  }
  .override {
    display: grid;
    gap: 14px;
    padding: 14px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface-2);
  }
  .override h4 {
    margin: 0;
    font-size: 14px;
    font-weight: var(--weight-strong);
  }
  .okg {
    color: var(--ok);
    font-weight: 700;
  }
  .badg {
    color: var(--danger);
    font-weight: 700;
  }
  .inline {
    display: contents;
  }
</style>
