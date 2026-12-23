<!--
  Gateway → Controls: the workspace's limits, budgets, unknown-cost admission, fallback rules and capture, each
  card edited and saved on its own. Validation follows the gateway contracts (a limit sets at least one value,
  amounts are positive, one rule per scope, no repeated or self-referencing fallback, payload capture names a
  field). In the preview, Save keeps the change in this browser tab only.
-->
<script>
  import { policy, savedAt, newId } from './gateway-store.svelte.js';
  import { CURRENCY, DEPLOYMENTS, MODEL_REFS, OPERATIONS, PRINCIPALS, ROLES, SPEND } from './gateway-data.js';
  import { href } from './state.svelte.js';
  import { fmtClock, fmtInt, fmtMoney } from './format.js';

  const SECTIONS = { limits: ['limits'], budgets: ['budgets', 'unknown'], fallback: ['fallback'], capture: ['capture'] };
  const copy = (v) => structuredClone($state.snapshot(v));
  let draft = $state(copy(policy));
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
  const dirty = (k) => SECTIONS[k].some((p) => !same($state.snapshot(draft[p]), $state.snapshot(policy[p])));

  const posInt = (v) => /^[1-9]\d*$/.test(v.trim());
  const amount = (v) => /^\d+(\.\d{1,2})?$/.test(v.trim()) && Number(v) > 0;
  const CHECK = {
    limits(d) {
      const e = {};
      const seen = new Set();
      for (const r of d.limits) {
        for (const f of ['rpm', 'tpm', 'concurrent']) if (r[f].trim() && !posInt(r[f])) e[`${r.id}.${f}`] = 'A whole number of 1 or more, or blank';
        if (![r.rpm, r.tpm, r.concurrent].some((v) => v.trim())) e[`${r.id}.rpm`] = 'Set at least one limit, or remove the row';
        const key = `${r.subject}|${r.target}`;
        if (seen.has(key)) e[`${r.id}.subject`] = 'Another limit already covers this caller and target';
        seen.add(key);
      }
      return e;
    },
    budgets(d) {
      const e = {};
      const seen = new Set();
      for (const r of d.budgets) {
        if (!amount(r.amount)) e[`${r.id}.amount`] = `A positive amount in ${CURRENCY}, up to two decimals`;
        const key = `${r.subject}|${r.period}`;
        if (seen.has(key)) e[`${r.id}.subject`] = 'Another budget already covers this subject and period';
        seen.add(key);
      }
      return e;
    },
    fallback(d) {
      const e = {};
      const seen = new Set();
      for (const r of d.fallback) {
        if (!r.candidates.length) e[`${r.id}.candidates`] = 'Add at least one candidate, or remove the rule';
        else if (new Set(r.candidates).size !== r.candidates.length) e[`${r.id}.candidates`] = 'A candidate is listed twice';
        else if (r.scope.startsWith('model:') && r.candidates.includes(r.scope.slice(6))) e[`${r.id}.candidates`] = 'A model cannot fall back to itself';
        if (seen.has(r.scope)) e[`${r.id}.scope`] = 'Another rule already has this scope';
        seen.add(r.scope);
      }
      return e;
    },
    capture(d) {
      return d.capture.mode === 'payload' && !d.capture.request && !d.capture.response ? { 'capture.fields': 'Choose the request, the response or both' } : {};
    },
  };

  /** Messages show once a save was refused, and then follow the edits so each clears when fixed. */
  let refused = $state({});
  const errors = $derived(Object.fromEntries(Object.keys(CHECK).map((k) => [k, refused[k] ? CHECK[k](draft) : {}])));
  function save(k) {
    if (Object.keys(CHECK[k](draft)).length) { refused[k] = true; return; }
    refused[k] = false;
    for (const p of SECTIONS[k]) policy[p] = copy(draft[p]);
    savedAt[k] = Date.now();
  }
  function discard(k) {
    for (const p of SECTIONS[k]) draft[p] = copy(policy[p]);
    refused[k] = false;
  }
  const move = (list, i, by) => { const [x] = list.splice(i, 1); list.splice(i + by, 0, x); };
  const scopeLabel = (s) => (s === 'global' ? 'All calls' : s.startsWith('operation:') ? OPERATIONS.find(([k]) => `operation:${k}` === s)?.[1] : s.slice(6));
</script>

{#snippet err(k, key)}
  {#if errors[k][key]}<p class="field-error" id="e-{key}">{errors[k][key]}</p>{/if}
{/snippet}

{#snippet footer(k)}
  <div class="cardfoot controlsfoot">
    <span role="status" data-testid="status-{k}">
      {#if Object.keys(errors[k]).length}<span class="bad-g">⊘</span> Not saved: fix the marked fields.
      {:else if dirty(k)}Unsaved changes.
      {:else if savedAt[k]}<span class="ok-g">✓</span> Saved in this preview at {fmtClock(savedAt[k])} UTC. Not sent to a server.
      {:else}No changes.{/if}
    </span>
    <span class="buttons">
      <button class="app-control" type="button" disabled={!dirty(k)} onclick={() => discard(k)}>Discard</button>
      <button class="app-control primary" type="button" disabled={!dirty(k)} onclick={() => save(k)} data-testid="save-{k}">Save</button>
    </span>
  </div>
{/snippet}

<div class="note" role="note">
  <span class="g" aria-hidden="true">●</span>
  <div class="grow"><b>Preview.</b> Save keeps a change in this browser tab only; nothing is sent or enforced. Enforcement across servers is approximate and can briefly overshoot.</div>
</div>

<section class="card" aria-labelledby="c-limits" data-testid="limits">
  <header><h2 id="c-limits">Limits</h2><span class="muted small">Requests and tokens per minute, and calls at once</span></header>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div class="tablewrap flat" role="region" aria-label="Limits" tabindex="0">
    <table class="form">
      <thead><tr><th>Caller</th><th>Applies to</th><th>Requests / min</th><th>Tokens / min</th><th>Concurrent calls</th><th><span class="sr-only">Remove</span></th></tr></thead>
      <tbody>
        {#each draft.limits as r (r.id)}
          <tr>
            <td>
              <select class="app-input" bind:value={r.subject} aria-label="Caller" aria-invalid={!!errors.limits[`${r.id}.subject`]}>
                <option value="tenant">Whole workspace</option>
                {#each PRINCIPALS as p (p)}<option value="principal:{p}">{p}</option>{/each}
              </select>
              {@render err('limits', `${r.id}.subject`)}
            </td>
            <td>
              <select class="app-input" bind:value={r.target} aria-label="Applies to">
                <option value="all">All deployments</option>
                {#each DEPLOYMENTS as d (d.key)}<option value="deployment:{d.key}">{d.name}, every model</option>{/each}
                {#each MODEL_REFS as m (m)}<option value="model:{m}">{m}</option>{/each}
              </select>
            </td>
            {#each [['rpm', 'Requests per minute'], ['tpm', 'Tokens per minute'], ['concurrent', 'Concurrent calls']] as [f, label] (f)}
              <td>
                <input class="app-input mono short" inputmode="numeric" placeholder="No limit" bind:value={r[f]} aria-label={label} aria-invalid={!!errors.limits[`${r.id}.${f}`]} />
                {@render err('limits', `${r.id}.${f}`)}
              </td>
            {/each}
            <td><button class="app-control" type="button" onclick={() => (draft.limits = draft.limits.filter((x) => x.id !== r.id))}>Remove</button></td>
          </tr>
        {:else}
          <tr><td colspan="6" class="muted">No limits. Every caller is admitted at any rate.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>
  <div class="cardbody"><button class="app-control" type="button" onclick={() => draft.limits.push({ id: newId(), subject: 'tenant', target: 'all', rpm: '', tpm: '', concurrent: '' })}>Add limit</button></div>
  {@render footer('limits')}
</section>

<section class="card" aria-labelledby="c-budgets" data-testid="budgets">
  <header><h2 id="c-budgets">Budgets</h2><span class="muted small">Known cost per UTC day or month, in {CURRENCY}, the workspace's pricing currency</span></header>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div class="tablewrap flat" role="region" aria-label="Budgets" tabindex="0">
    <table class="form">
      <thead><tr><th>Who</th><th>Period</th><th>Amount, {CURRENCY}</th><th class="right">Known cost so far</th><th><span class="sr-only">Remove</span></th></tr></thead>
      <tbody>
        {#each draft.budgets as r (r.id)}
          <tr>
            <td>
              <select class="app-input" bind:value={r.subject} aria-label="Who" aria-invalid={!!errors.budgets[`${r.id}.subject`]}>
                <option value="tenant">Whole workspace</option>
                {#each ROLES as p (p)}<option value="role:{p}">Role: {p}</option>{/each}
                {#each PRINCIPALS as p (p)}<option value="principal:{p}">{p}</option>{/each}
              </select>
              {@render err('budgets', `${r.id}.subject`)}
            </td>
            <td>
              <select class="app-input" bind:value={r.period} aria-label="Period">
                <option value="day">UTC day</option><option value="month">UTC month</option>
              </select>
            </td>
            <td>
              <input class="app-input mono short" inputmode="decimal" bind:value={r.amount} aria-label="Amount in {CURRENCY}" aria-invalid={!!errors.budgets[`${r.id}.amount`]} />
              {@render err('budgets', `${r.id}.amount`)}
            </td>
            <td class="num">{r.subject === 'tenant' ? fmtMoney(r.period === 'day' ? SPEND.day : SPEND.month, CURRENCY) : '—'}</td>
            <td><button class="app-control" type="button" onclick={() => (draft.budgets = draft.budgets.filter((x) => x.id !== r.id))}>Remove</button></td>
          </tr>
        {:else}
          <tr><td colspan="5" class="muted">No budgets.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>
  <div class="cardbody unknowncost">
    <button class="app-control" type="button" onclick={() => draft.budgets.push({ id: newId(), subject: 'tenant', period: 'month', amount: '' })}>Add budget</button>
    <fieldset>
      <legend>Calls whose cost is unknown</legend>
      <label class="check"><input type="radio" name="unknown" value="allow_unpriced" bind:group={draft.unknown.cost} />Admit them as unpriced when no budget applies</label>
      <label class="check"><input type="radio" name="unknown" value="reject" bind:group={draft.unknown.cost} />Refuse them</label>
      <span class="hint">{fmtInt(SPEND.unpricedMonth)} calls this month had no usable price. Their cost is unknown and is not in the totals above. <a href={href('settings/gateway', { tab: 'pricing' })}>Pricing</a></span>
    </fieldset>
  </div>
  {@render footer('budgets')}
</section>

<section class="card" aria-labelledby="c-fallback" data-testid="fallback">
  <header><h2 id="c-fallback">Fallback</h2><span class="muted small">Where a call goes next when its model fails, in order</span></header>
  <div class="cardbody rules">
    {#each draft.fallback as r (r.id)}
      <div class="rule">
        <div class="field">
          <label for="scope-{r.id}">When a call is for</label>
          <select id="scope-{r.id}" class="app-input" bind:value={r.scope} aria-invalid={!!errors.fallback[`${r.id}.scope`]}>
            <option value="global">All calls without a more specific rule</option>
            {#each OPERATIONS as [k, label] (k)}<option value="operation:{k}">Operation: {label}</option>{/each}
            {#each MODEL_REFS as m (m)}<option value="model:{m}">Model: {m}</option>{/each}
          </select>
          {@render err('fallback', `${r.id}.scope`)}
        </div>
        <div class="field">
          <span class="label">Try instead, in order</span>
          <ol class="candidates">
            {#each r.candidates as _, i (i)}
              <li>
                <span class="mono muted">{i + 1}</span>
                <select class="app-input mono" bind:value={r.candidates[i]} aria-label="Candidate {i + 1} for {scopeLabel(r.scope)}">
                  {#each MODEL_REFS as m (m)}<option value={m}>{m}</option>{/each}
                </select>
                <button class="app-control" type="button" disabled={i === 0} onclick={() => move(r.candidates, i, -1)} aria-label="Move candidate {i + 1} up">↑</button>
                <button class="app-control" type="button" onclick={() => r.candidates.splice(i, 1)} aria-label="Remove candidate {i + 1}">Remove</button>
              </li>
            {/each}
          </ol>
          {@render err('fallback', `${r.id}.candidates`)}
          <div class="buttons">
            <button class="app-control" type="button" onclick={() => r.candidates.push(MODEL_REFS.find((m) => !r.candidates.includes(m)) ?? MODEL_REFS[0])}>Add candidate</button>
            <button class="app-control danger" type="button" onclick={() => (draft.fallback = draft.fallback.filter((x) => x.id !== r.id))}>Remove rule</button>
          </div>
        </div>
      </div>
    {:else}
      <p class="muted">No fallback. A failed call fails.</p>
    {/each}
    <div><button class="app-control" type="button" onclick={() => draft.fallback.push({ id: newId(), scope: 'global', candidates: [MODEL_REFS[0]] })}>Add rule</button></div>
  </div>
  {@render footer('fallback')}
</section>

<section class="card" aria-labelledby="c-capture" data-testid="capture">
  <header><h2 id="c-capture">Capture</h2><span class="muted small">What each call publishes to Observe</span></header>
  <div class="cardbody">
    <fieldset>
      <legend class="sr-only">Capture mode</legend>
      <label class="check"><input type="radio" name="capture" value="disabled" bind:group={draft.capture.mode} />Nothing</label>
      <label class="check"><input type="radio" name="capture" value="metadata" bind:group={draft.capture.mode} />Call metadata, without request or response content</label>
      <label class="check"><input type="radio" name="capture" value="payload" bind:group={draft.capture.mode} />Metadata and redacted content</label>
      {#if draft.capture.mode === 'payload'}
        <div class="fields">
          <label class="check"><input type="checkbox" bind:checked={draft.capture.request} />Request</label>
          <label class="check"><input type="checkbox" bind:checked={draft.capture.response} />Response</label>
        </div>
        {@render err('capture', 'capture.fields')}
      {/if}
      <span class="hint">Captured content is stored ingress and counts in <a href={href('settings/usage')}>Usage</a> as Gateway capture. Reading it needs the gateway payload permission, granted in <a href={href('settings/roles')}>Roles</a>.</span>
    </fieldset>
  </div>
  {@render footer('capture')}
</section>

<style>
  .flat { border: 0; border-radius: 0; }
  .form td { vertical-align: top; padding: 10px 12px; }
  .form select { min-width: 160px; }
  .short { width: 116px; }
  .controlsfoot { align-items: center; font-family: var(--font-sans); font-size: 12px; }
  .controlsfoot .buttons { margin-left: auto; }
  .ok-g { color: var(--ok); font-weight: 700; }
  .bad-g { color: var(--danger); font-weight: 700; }
  fieldset { border: 0; margin: 0; padding: 0; display: grid; gap: 8px; }
  legend { font-size: 13px; font-weight: var(--weight-strong); margin-bottom: 6px; padding: 0; }
  .check { display: flex; gap: 8px; align-items: center; font-size: 13px; }
  .hint { font-size: 12px; color: var(--muted); }
  .unknowncost { display: grid; gap: 16px; border-top: 1px solid var(--border-soft); }
  .unknowncost > button { justify-self: start; }
  .fields { display: flex; gap: 16px; padding-left: 24px; }
  .rules { display: grid; gap: 14px; }
  .rule { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1.4fr); gap: 16px; padding: 14px; border: 1px solid var(--border-soft); border-radius: var(--r); }
  .label { font-size: 13px; font-weight: var(--weight-strong); }
  .candidates { margin: 0; padding: 0; list-style: none; display: grid; gap: 6px; }
  .candidates li { display: flex; gap: 6px; align-items: center; min-width: 0; }
  .candidates select { flex: 1; min-width: 0; }
  @media (max-width: 700px) { .rule { grid-template-columns: 1fr; } }
</style>
