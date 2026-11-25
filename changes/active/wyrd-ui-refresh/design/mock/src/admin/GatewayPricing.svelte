<!--
  Gateway → Pricing: the public catalog snapshot the server refreshes hourly in the background, and the price in
  force for each model, where a tenant's negotiated price overrides the catalog. Every call records the price
  version it was admitted under. A model without a usable price stays unknown, and a catalog rate with a
  condition Wyrd does not represent leaves those calls unpriced; neither is ever shown as zero.
-->
<script>
  import { env, loc, here, href } from './state.svelte.js';
  import { CATALOG, CURRENCY, DEPLOYMENTS, PRICES } from './gateway-data.js';
  import { overrides, overrideChanged } from './gateway-store.svelte.js';
  import { fmtClock, fmtInstant, fmtMoney } from './format.js';

  const snap = $derived(env.catalog === 'stale' ? CATALOG.stale : CATALOG.current);
  const open = $derived(PRICES.find((p) => p.model === loc.params.model) ?? null);
  const usedBy = (model) => DEPLOYMENTS.filter((d) => d.models.includes(model)).map((d) => d.name);
  const effective = (p) => (overrides[p.model] ? { source: 'override', ...overrides[p.model] } : p.catalog ? { source: 'catalog', ...p.catalog } : null);
  /** Version rows, newest first; the newest override, else the catalog, is the one new calls use. */
  function versions(p) {
    const rows = p.versions.map(([version, from, source, currency]) => ({ version: version === 'catalog' ? `catalog ${snap.revision}` : version, from, source, currency }));
    if (overrideChanged[p.model] && overrides[p.model]) rows.unshift({ version: 'preview override', from: overrides[p.model].from, source: 'Tenant override, this preview', currency: CURRENCY });
    const inForce = overrides[p.model] ? rows.find((r) => r.source.startsWith('Tenant')) : rows.find((r) => r.source === 'Catalog');
    return rows.map((r) => ({ ...r, active: r === inForce }));
  }
  const price = (v) => (v === null || v === undefined || v === '' ? null : fmtMoney(Number(v), CURRENCY, 2));

  const blank = { input: '', output: '', cached: '', currency: CURRENCY, from: '2026-11-25', note: '' };
  let form = $state({ ...blank });
  let editing = $state(false);
  /** Messages show once a save was refused, and then follow the edits. */
  let refused = $state(false);
  const errors = $derived(refused ? check() : {});
  function start(p) {
    const o = overrides[p.model];
    form = o ? { ...o, currency: CURRENCY } : { ...blank, input: p.catalog?.input?.toString() ?? '', output: p.catalog?.output?.toString() ?? '', cached: p.catalog?.cached?.toString() ?? '' };
    refused = false;
    editing = true;
  }
  const rate = (v) => v.trim() === '' || /^\d+(\.\d{1,6})?$/.test(v.trim());
  function check() {
    const e = {};
    for (const f of ['input', 'output', 'cached']) if (!rate(form[f])) e[f] = 'A price of 0 or more per million tokens, or blank';
    if (!form.input.trim() && !form.output.trim()) e.input = 'Set an input or output price';
    if (form.currency !== CURRENCY) e.currency = `Active prices and budgets share one currency. This workspace uses ${CURRENCY}.`;
    if (!/^\d{4}-\d{2}-\d{2}$/.test(form.from) || Number.isNaN(Date.parse(form.from))) e.from = 'A date, YYYY-MM-DD';
    return e;
  }
  function save(event) {
    event.preventDefault();
    if (Object.keys(check()).length) { refused = true; return; }
    refused = false;
    overrides[open.model] = { input: form.input.trim(), output: form.output.trim(), cached: form.cached.trim(), from: form.from, note: form.note.trim() };
    overrideChanged[open.model] = Date.now();
    editing = false;
  }
  function remove() {
    delete overrides[open.model];
    overrideChanged[open.model] = Date.now();
    editing = false;
  }
</script>

<section class="card" aria-labelledby="p-catalog" data-testid="catalog">
  <header>
    <h2 id="p-catalog">Price catalog</h2>
    {#if env.catalog === 'stale'}<span class="pill warn"><span class="g" aria-hidden="true">!</span>Stale: using the last good snapshot</span>
    {:else}<span class="pill ok"><span class="g" aria-hidden="true">✓</span>Current</span>{/if}
    <span class="sample">Sample prices</span>
  </header>
  {#if env.catalog === 'stale'}
    <div class="cardbody"><div class="note warn flush"><span class="g" aria-hidden="true">!</span><div class="grow">{snap.problem} Prices from the last good snapshot stay in use until a fetch succeeds.</div></div></div>
  {/if}
  <div class="cardbody">
    <dl class="dl">
      <dt>Source</dt><dd>{CATALOG.source}, public list prices. Indicative; your provider's invoice is final.</dd>
      <dt>Snapshot in use</dt><dd><span class="mono">{snap.revision}</span>, fetched {fmtInstant(snap.fetched)}</dd>
      <dt>Refresh</dt><dd>Hourly, in the background. Last attempt {fmtInstant(snap.attempted)}.</dd>
      <dt>Price changes</dt><dd>Each call keeps the price version it was admitted under, so earlier costs do not change.</dd>
    </dl>
  </div>
</section>

<section class="card" aria-labelledby="p-models">
  <header><h2 id="p-models">Prices in force</h2><span class="muted small">{CURRENCY} per million tokens</span></header>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div class="tablewrap flat" role="region" aria-label="Prices in force" tabindex="0">
    <table>
      <thead><tr><th>Model</th><th>Source</th><th class="right">Input</th><th class="right">Output</th><th class="right">Cached input</th><th>State</th><th class="right"><span class="sr-only">Actions</span></th></tr></thead>
      <tbody>
        {#each PRICES as p (p.model)}
          {@const e = effective(p)}
          <tr class:selected={open?.model === p.model} data-model={p.model}>
            <td><span class="mono">{p.model}</span><br /><span class="muted small">{p.provider} · {usedBy(p.model).join(', ')}</span></td>
            <td class="nowrap">{#if !e}<span class="muted">None</span>{:else if e.source === 'override'}Tenant override<br /><span class="muted small">from {e.from}</span>{:else}Catalog<br /><span class="muted small mono">{snap.revision}</span>{/if}</td>
            {#each ['input', 'output', 'cached'] as f (f)}
              <td class="num" data-testid="price-{f}">
                {#if !e}<span class="unknown">Unknown</span>
                {:else if price(e[f]) === null}<span class="muted" title="Not billed for this model">—</span>
                {:else}{price(e[f])}{/if}
              </td>
            {/each}
            <td>
              {#if !e}<span class="pill warn"><span class="g" aria-hidden="true">!</span>No price: calls unpriced</span>
              {:else if p.conditional && e.source === 'catalog'}<span class="pill warn" title={p.conditional}><span class="g" aria-hidden="true">!</span>Partly unpriced</span>
              {:else}<span class="pill ok"><span class="g" aria-hidden="true">✓</span>Priced</span>{/if}
            </td>
            <td class="right nowrap"><a class="app-control" href={here({ model: open?.model === p.model ? null : p.model })} aria-expanded={open?.model === p.model} onclick={() => (editing = false)}>{open?.model === p.model ? 'Close' : 'Details'}</a></td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>

  {#if open}
    {@const e = effective(open)}
    <div class="cardbody detail" data-testid="price-detail">
      <h3><span class="mono">{open.model}</span></h3>
      {#if open.conditional}<p class="small"><b>Condition.</b> {open.conditional}</p>{/if}
      {#if !e}<p class="small">The catalog has no price for this model, so its calls are unpriced and their cost is unknown. A negotiated price applies to calls admitted from its start; earlier calls stay unpriced.</p>{/if}
      {#if overrideChanged[open.model]}<p class="small" role="status"><span class="okg">✓</span> Changed in this preview at {fmtClock(overrideChanged[open.model])} UTC. Not sent to a server.</p>{/if}

      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div class="tablewrap" role="region" aria-label="Price versions for {open.model}" tabindex="0">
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

      {#if editing}
        <form class="override" onsubmit={save} novalidate data-testid="override-form">
          <h4>{overrides[open.model] ? 'Edit negotiated price' : 'Set negotiated price'}</h4>
          <div class="formgrid">
            {#each [['input', 'Input'], ['output', 'Output'], ['cached', 'Cached input']] as [f, label] (f)}
              <div class="field">
                <label for="o-{f}">{label}, per million tokens</label>
                <input id="o-{f}" class="app-input mono" inputmode="decimal" bind:value={form[f]} aria-invalid={!!errors[f]} placeholder="Not billed" />
                {#if errors[f]}<p class="field-error">{errors[f]}</p>{/if}
              </div>
            {/each}
            <div class="field">
              <label for="o-currency">Currency</label>
              <select id="o-currency" class="app-input" bind:value={form.currency} aria-invalid={!!errors.currency}><option>USD</option><option>EUR</option></select>
              {#if errors.currency}<p class="field-error">{errors.currency}</p>{/if}
            </div>
            <div class="field">
              <label for="o-from">Applies from (UTC)</label>
              <input id="o-from" class="app-input mono" bind:value={form.from} aria-invalid={!!errors.from} />
              {#if errors.from}<p class="field-error">{errors.from}</p>{:else}<span class="hint">Calls admitted earlier keep their price.</span>{/if}
            </div>
            <div class="field">
              <label for="o-note">Note</label>
              <input id="o-note" class="app-input" bind:value={form.note} placeholder="Contract or reference" />
            </div>
          </div>
          <div class="buttons">
            <button class="app-control primary" type="submit">Save in preview</button>
            <button class="app-control" type="button" onclick={() => (editing = false)}>Cancel</button>
          </div>
        </form>
      {:else}
        <div class="buttons">
          <button class="app-control" type="button" onclick={() => start(open)} data-testid="override-start">{overrides[open.model] ? 'Edit negotiated price' : 'Set negotiated price'}</button>
          {#if overrides[open.model]}<button class="app-control danger" type="button" onclick={remove}>Remove override</button>{/if}
          <a class="app-control" href={href('settings/gateway', { deployment: DEPLOYMENTS.find((d) => d.models.includes(open.model))?.key })}>Usage for this model</a>
        </div>
      {/if}
    </div>
  {/if}
</section>

<style>
  .flat { border: 0; border-radius: 0; }
  .flush { margin-bottom: 0; }
  .detail { border-top: 1px solid var(--border-soft); display: grid; gap: 12px; }
  .detail h3 { font-size: 14px; }
  .versions { font-size: 13px; }
  .versions td, .versions th { padding: 8px 12px; }
  .override { display: grid; gap: 14px; padding: 14px; border: 1px solid var(--border); border-radius: var(--r); background: var(--surface-2); }
  .override h4 { margin: 0; font-size: 14px; font-weight: var(--weight-strong); }
  .okg { color: var(--ok); font-weight: 700; }
</style>
