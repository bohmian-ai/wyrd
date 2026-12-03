<!--
  Gateway → Controls: the workspace's limits, budgets, unknown-cost admission, fallback rules and capture, each
  card edited and saved on its own. Validation follows the gateway contracts (a limit sets at least one value,
  amounts are positive, one rule per scope, no repeated or self-referencing fallback, payload capture names a
  field); the server checks every save again and its refusal is shown on the card, with nothing changed.
-->
<script lang="ts">
  import { enhance } from '$app/forms';
  import type { SubmitFunction } from '@sveltejs/kit';
  import { guidance } from '$lib/Entry.svelte';
  import { SECTIONS, fmtClock, fmtInt, fmtMoney, fmtWhen, modelPaths, type Draft, type Section } from '$lib/gateway';
  import type { WyrdProblem } from '$lib/server/problem';
  import Refusal from '../Refusal.svelte';
  import { RolePages } from '../roles.svelte';
  import More from './More.svelte';
  import type { PageData } from './$types';

  type Form = { problem?: WyrdProblem; section?: string; at?: number; stored?: Partial<Draft>; quotas?: PageData['quotas'] } | null | undefined;
  interface Props {
    data: Extract<PageData, { tab: 'controls' }>;
    form: Form;
    to: (path: string, params?: Record<string, string>) => string;
  }
  let { data, form, to }: Props = $props();
  const copy = <T,>(value: T): T => structuredClone($state.snapshot(value) as T);
  const OPERATIONS = [
    ['chat_completions', 'Chat Completions'],
    ['responses', 'Responses'],
    ['embeddings', 'Embeddings'],
    ['batches', 'Batches']
  ] as const;
  /** What the selects offer: each view's first page, then each page More appends. */
  // svelte-ignore state_referenced_locally -- pages appended in place; a reload starts again from the first
  let deployments = $state(copy(data.deployments));
  // svelte-ignore state_referenced_locally -- the deployment cursor after the pages appended so far
  let deploymentsNext = $state(data.next);
  // svelte-ignore state_referenced_locally -- pages appended in place; a reload starts again from the first
  let principals = $state(copy(data.principals));
  // svelte-ignore state_referenced_locally -- the choice cursor after the pages appended so far
  let principalsNext = $state(data.principalsNext);
  // svelte-ignore state_referenced_locally -- enforcement's quotas as loaded, then as a budget save answers them
  let quotas = $state(data.quotas);
  /** The Roles budgets offer: server pages read through the Settings Role picker route, searched by name. */
  // svelte-ignore state_referenced_locally -- the Settings route is fixed for this tab
  const roles = new RolePages(to('roles.json'));
  $effect(() => void roles.search(''));
  const roleNames = $derived(roles.roles.map((role) => role.name));
  const MODEL_REFS = $derived(modelPaths(deployments));
  const CURRENCY = $derived(data.currency);

  // svelte-ignore state_referenced_locally -- the stored policy as loaded, then as each save's answer stores it, so a save never reloads the page
  let stored = $state<Draft | null>(data.draft ? copy(data.draft) : null);
  // svelte-ignore state_referenced_locally -- the draft starts from the stored policy and is reset per card on save or discard
  let draft = $state<Draft | null>(data.draft ? copy(data.draft) : null);
  let next = 10_000;
  const newId = () => `n${++next}`;
  const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
  const dirty = (k: Section) => !!draft && !!stored && SECTIONS[k].some((p) => !same($state.snapshot(draft![p]), $state.snapshot(stored![p])));

  const posInt = (v: string) => /^[1-9]\d*$/.test(v.trim());
  const amount = (v: string) => /^\d+(\.\d{1,2})?$/.test(v.trim()) && Number(v) > 0;
  const CHECK: Record<Section, (d: Draft) => Record<string, string>> = {
    limits(d) {
      const e: Record<string, string> = {};
      const seen = new Set<string>();
      for (const r of d.limits) {
        for (const f of ['rpm', 'tpm', 'concurrent'] as const) if (r[f].trim() && !posInt(r[f])) e[`${r.id}.${f}`] = 'A whole number of 1 or more, or blank';
        if (![r.rpm, r.tpm, r.concurrent].some((v) => v.trim())) e[`${r.id}.rpm`] = 'Set at least one limit, or remove the row';
        const key = `${r.subject}|${r.target}`;
        if (seen.has(key)) e[`${r.id}.subject`] = 'Another limit already covers this caller and target';
        seen.add(key);
      }
      return e;
    },
    budgets(d) {
      const e: Record<string, string> = {};
      const seen = new Set<string>();
      for (const r of d.budgets) {
        if (!amount(r.amount)) e[`${r.id}.amount`] = `A positive amount in ${CURRENCY}, up to two decimals`;
        const key = `${r.subject}|${r.period}`;
        if (seen.has(key)) e[`${r.id}.subject`] = 'Another budget already covers this subject and period';
        seen.add(key);
      }
      return e;
    },
    fallback(d) {
      const e: Record<string, string> = {};
      const seen = new Set<string>();
      for (const r of d.fallback) {
        if (!r.candidates.length) e[`${r.id}.candidates`] = 'Add at least one candidate, or remove the rule';
        else if (new Set(r.candidates).size !== r.candidates.length) e[`${r.id}.candidates`] = 'A candidate is listed twice';
        else if (r.scope.startsWith('model:') && r.candidates.includes(r.scope.slice(6))) e[`${r.id}.candidates`] = 'A model cannot fall back to itself';
        if (seen.has(r.scope)) e[`${r.id}.scope`] = 'Another rule already has this scope';
        seen.add(r.scope);
      }
      return e;
    },
    capture(d): Record<string, string> {
      return d.capture.mode === 'payload' && !d.capture.request && !d.capture.response ? { 'capture.fields': 'Choose the request, the response or both' } : {};
    }
  };

  /** Messages show once a save was refused, and then follow the edits so each clears when fixed. */
  let refused = $state<Partial<Record<Section, boolean>>>({});
  const errors = $derived(
    Object.fromEntries((Object.keys(CHECK) as Section[]).map((k) => [k, refused[k] && draft ? CHECK[k](draft) : {}])) as Record<Section, Record<string, string>>
  );
  /** The card whose Save the server answered last, and that answer. */
  let answered = $state<Section | null>(null);
  const saved = $derived(form?.section && !form.problem ? (form.section as Section) : null);

  /** Check one card, send only its sections, and on success take the sections the server stored back into that card, in place. */
  const submit =
    (k: Section): SubmitFunction =>
    ({ cancel }) => {
      if (!draft || Object.keys(CHECK[k](draft)).length) {
        refused[k] = true;
        cancel();
        return;
      }
      refused[k] = false;
      return async ({ result, update }) => {
        await update({ reset: false, invalidateAll: false });
        answered = k;
        const answer = result.type === 'success' ? (result.data as Form) : undefined;
        const saved = answer?.stored;
        if (answer && answer.quotas !== undefined) quotas = answer.quotas;
        if (saved && draft && stored)
          for (const p of SECTIONS[k]) {
            (stored as Record<string, unknown>)[p] = copy(saved[p]);
            (draft as Record<string, unknown>)[p] = copy(saved[p]);
          }
      };
    };
  function discard(k: Section) {
    if (!draft || !stored) return;
    for (const p of SECTIONS[k]) (draft as Record<string, unknown>)[p] = copy(stored[p]);
    refused[k] = false;
  }
  const move = (list: string[], i: number, by: number) => {
    const [x] = list.splice(i, 1);
    list.splice(i + by, 0, x);
  };
  const scopeLabel = (s: string) => (s === 'global' ? 'All calls' : s.startsWith('operation:') ? (OPERATIONS.find(([k]) => `operation:${k}` === s)?.[1] ?? s.slice(10)) : s.slice(6));
  const principalLabel = (key: string) => principals.find((p) => `principal:${p.id}` === key)?.label ?? key.slice('principal:'.length);
  /** Stored choices the lists no longer offer stay selectable, so a save never silently changes them. */
  const extra = (values: string[], offered: string[]) => [...new Set(values.filter((v) => !offered.includes(v)))];
  /**
   * Enforcement's quota for the stored budget a row was loaded from, so unsaved edits never change it: `unsaved`
   * for a row not yet saved, `unknown` when status could not be read, and null when status holds no quota for it.
   */
  function enforced(id: string) {
    const budget = stored?.budgets.find((b) => b.id === id);
    if (!budget) return 'unsaved' as const;
    if (!quotas) return 'unknown' as const;
    return (
      quotas.find((q) => {
        if (typeof q.scope === 'string' || !('budget' in q.scope)) return false;
        const b = q.scope.budget;
        const key = b.subject === 'tenant' ? 'tenant' : 'principal' in b.subject ? `principal:${b.subject.principal.principal_id}` : `role:${b.subject.role.role_name}`;
        return key === budget.subject && JSON.stringify(b.target) === JSON.stringify(budget.target) && b.period === (budget.period === 'day' ? 'calendar_day_utc' : 'calendar_month_utc');
      }) ?? null
    );
  }
</script>

{#snippet err(k: Section, key: string)}
  {#if errors[k][key]}<p class="field-error" id="e-{key}">{errors[k][key]}</p>{/if}
{/snippet}

{#snippet footer(k: Section)}
  <form class="cardfoot controlsfoot" method="POST" action="?/{k}" use:enhance={submit(k)}>
    {#each SECTIONS[k] as p (p)}<input type="hidden" name={p} value={draft ? JSON.stringify(draft[p]) : ''} />{/each}
    {#if k === 'budgets'}<input type="hidden" name="currency" value={CURRENCY} />{/if}
    <span role="status" data-testid="status-{k}">
      {#if Object.keys(errors[k]).length}<span class="bad-g">⊘</span> Not saved: fix the marked fields.
      {:else if answered === k && form?.problem}<span class="bad-g">⊘</span> Not saved: {form.problem.title}. {guidance(form.problem)}
      {:else if dirty(k)}Unsaved changes.
      {:else if saved === k && form?.at}<span class="ok-g">✓</span> Saved at {fmtClock(form.at)} UTC.
      {:else}No changes.{/if}
    </span>
    <span class="buttons">
      <button class="app-control" type="button" disabled={!dirty(k)} onclick={() => discard(k)}>Discard</button>
      <button class="app-control primary" type="submit" disabled={!dirty(k)} data-testid="save-{k}">Save</button>
    </span>
  </form>
{/snippet}

{#if data.problem || !draft}
  <Refusal problem={data.problem} action="Manage the LLM Gateway" />
{:else}
  <div class="note" role="note">
    <span class="g" aria-hidden="true">●</span>
    <div class="grow">Each card saves on its own. Enforcement across servers is approximate and can briefly overshoot.</div>
  </div>
  <div class="pages" data-testid="role-pages">
    <label class="muted small" for="controls-role-search">Role pickers</label>
    <input id="controls-role-search" class="app-input" type="search" aria-label="Find roles by name" placeholder="Find roles by name" autocomplete="off" oninput={(event) => roles.find(event.currentTarget.value)} />
    {#if roles.next}<button class="app-control" type="button" onclick={() => roles.more()}>More roles</button>{/if}
    {#if roles.loading}<span role="status" class="muted small">Loading roles…</span>{:else if roles.problem}<span role="status" class="small"><span class="bad-g">⊘</span> Roles: {roles.problem}</span>{/if}
  </div>
  {#if principalsNext || deploymentsNext}
    <div class="pages">
      {#if principalsNext}<More list="principals" after={principalsNext} label="More people and services" onpage={(items: typeof principals, cursor) => ((principals = [...principals, ...items.filter((p) => !principals.some((q) => q.id === p.id))]), (principalsNext = cursor))} />{/if}
      {#if deploymentsNext}<More list="controls" after={deploymentsNext} label="More deployments" onpage={(items: typeof deployments, cursor) => ((deployments = [...deployments, ...items]), (deploymentsNext = cursor))} />{/if}
    </div>
  {/if}

  <section class="card" aria-labelledby="c-limits" data-testid="limits">
    <header><h2 id="c-limits">Limits</h2><span class="muted small">Requests and tokens per minute, and calls at once</span></header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
    <div class="tablewrap flat" role="region" aria-label="Limits" tabindex="0">
      <table class="form">
        <thead><tr><th>Caller</th><th>Applies to</th><th>Requests / min</th><th>Tokens / min</th><th>Concurrent calls</th><th><span class="sr-only">Remove</span></th></tr></thead>
        <tbody>
          {#each draft.limits as r (r.id)}
            <tr>
              <td>
                <select class="app-input" bind:value={r.subject} aria-label="Caller" aria-invalid={!!errors.limits[`${r.id}.subject`]}>
                  <option value="tenant">Whole workspace</option>
                  {#each principals as p (p.id)}<option value="principal:{p.id}">{p.label}</option>{/each}
                  {#each extra([r.subject], ['tenant', ...principals.map((p) => `principal:${p.id}`)]) as v (v)}<option value={v}>{principalLabel(v)}</option>{/each}
                </select>
                {@render err('limits', `${r.id}.subject`)}
              </td>
              <td>
                <select class="app-input" bind:value={r.target} aria-label="Applies to">
                  <option value="all">All deployments</option>
                  {#each deployments as d (d.name)}<option value="deployment:{d.name}">{d.name}, every model</option>{/each}
                  {#each MODEL_REFS as m (m)}<option value="model:{m}">{m}</option>{/each}
                  {#each extra([r.target], ['all', ...deployments.map((d) => `deployment:${d.name}`), ...MODEL_REFS.map((m) => `model:${m}`)]) as v (v)}<option value={v}>{v.slice(v.indexOf(':') + 1)}</option>{/each}
                </select>
              </td>
              {#each [['rpm', 'Requests per minute'], ['tpm', 'Tokens per minute'], ['concurrent', 'Concurrent calls']] as const as [f, label] (f)}
                <td>
                  <input class="app-input mono short" inputmode="numeric" placeholder="No limit" bind:value={r[f]} aria-label={label} aria-invalid={!!errors.limits[`${r.id}.${f}`]} />
                  {@render err('limits', `${r.id}.${f}`)}
                </td>
              {/each}
              <td><button class="app-control" type="button" onclick={() => (draft!.limits = draft!.limits.filter((x) => x.id !== r.id))}>Remove</button></td>
            </tr>
          {:else}
            <tr><td colspan="6" class="muted">No limits. Every caller is admitted at any rate.</td></tr>
          {/each}
        </tbody>
      </table>
    </div>
    <div class="cardbody"><button class="app-control" type="button" onclick={() => draft!.limits.push({ id: newId(), subject: 'tenant', target: 'all', rpm: '', tpm: '', concurrent: '' })}>Add limit</button></div>
    {@render footer('limits')}
  </section>

  <section class="card" aria-labelledby="c-budgets" data-testid="budgets">
    <header><h2 id="c-budgets">Budgets</h2><span class="muted small">Known cost per UTC day or month, in {CURRENCY}, the workspace's pricing currency</span></header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
    <div class="tablewrap flat" role="region" aria-label="Budgets" tabindex="0">
      <table class="form">
        <thead><tr><th>Who</th><th>Period</th><th>Amount, {CURRENCY}</th><th class="right">Known cost so far</th><th><span class="sr-only">Remove</span></th></tr></thead>
        <tbody>
          {#each draft.budgets as r (r.id)}
            {@const q = enforced(r.id)}
            <tr>
              <td>
                <select class="app-input" bind:value={r.subject} aria-label="Who" aria-invalid={!!errors.budgets[`${r.id}.subject`]}>
                  <option value="tenant">Whole workspace</option>
                  {#each roleNames as p (p)}<option value="role:{p}">Role: {p}</option>{/each}
                  {#each principals as p (p.id)}<option value="principal:{p.id}">{p.label}</option>{/each}
                  {#each extra([r.subject], ['tenant', ...roleNames.map((p) => `role:${p}`), ...principals.map((p) => `principal:${p.id}`)]) as v (v)}<option value={v}>{v.startsWith('role:') ? `Role: ${v.slice(5)}` : principalLabel(v)}</option>{/each}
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
              <td class="num" data-testid="spent">
                {#if q === 'unsaved'}<span class="muted">Not saved</span>
                {:else if q === 'unknown' || (q && !q.consumed)}Unknown
                {:else if !q}—
                {:else}{fmtMoney(q.consumed!, q.currency ?? CURRENCY)}
                {/if}
              </td>
              <td><button class="app-control" type="button" onclick={() => (draft!.budgets = draft!.budgets.filter((x) => x.id !== r.id))}>Remove</button></td>
            </tr>
            {#if q && q !== 'unsaved'}
              <tr class="facts">
                <td colspan="5" data-testid="budget-enforcement">
                  {#if q === 'unknown'}Enforcement status could not be read.
                  {:else}
                    {@const money = (v: string | null | undefined) => (v ? fmtMoney(v, q.currency ?? CURRENCY) : 'unknown')}
                    Limit {money(q.limit)}, {money(q.remaining)} left · {q.resets_at ? `resets ${fmtWhen(Date.parse(q.resets_at))}` : 'reset unknown'}, {#if q.refusal_code}then refused with
                    <code>{q.refusal_code}</code>{:else}then reported, not refused{/if} · {q.approximate ? 'approximate across servers' : 'exact'}, {q.refreshed_at ? `refreshed ${fmtClock(Date.parse(q.refreshed_at))} UTC` : 'never refreshed'}
                  {/if}
                </td>
              </tr>
            {/if}
          {:else}
            <tr><td colspan="5" class="muted">No budgets.</td></tr>
          {/each}
        </tbody>
      </table>
    </div>
    <div class="cardbody unknowncost">
      <button class="app-control" type="button" onclick={() => draft!.budgets.push({ id: newId(), subject: 'tenant', period: 'month', amount: '', target: 'all' })}>Add budget</button>
      <fieldset>
        <legend>Calls whose cost is unknown</legend>
        <label class="check"><input type="radio" name="unknown" value="allow_unpriced" bind:group={draft.unknown.cost} />Admit them as unpriced unless a rejecting budget covers them</label>
        <label class="check"><input type="radio" name="unknown" value="reject" bind:group={draft.unknown.cost} />Refuse them</label>
        <span class="hint" data-testid="unpriced-month">
          {#if data.unpricedMonth === null}Calls without a usable price this month could not be counted.{:else}{fmtInt(data.unpricedMonth)} calls this month had no usable price.{/if}
          Their cost is unknown and is not in the totals above. <a href={to('gateway', { tab: 'pricing' })}>Pricing</a>
        </span>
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
              {#each extra([r.scope], ['global', ...OPERATIONS.map(([k]) => `operation:${k}`), ...MODEL_REFS.map((m) => `model:${m}`)]) as v (v)}<option value={v}>{scopeLabel(v)}</option>{/each}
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
                    {#each [...MODEL_REFS, ...extra([r.candidates[i]], MODEL_REFS)] as m (m)}<option value={m}>{m}</option>{/each}
                  </select>
                  <button class="app-control" type="button" disabled={i === 0} onclick={() => move(r.candidates, i, -1)} aria-label="Move candidate {i + 1} up">↑</button>
                  <button class="app-control" type="button" onclick={() => r.candidates.splice(i, 1)} aria-label="Remove candidate {i + 1}">Remove</button>
                </li>
              {/each}
            </ol>
            {@render err('fallback', `${r.id}.candidates`)}
            <div class="buttons">
              <button class="app-control" type="button" disabled={!MODEL_REFS.length} onclick={() => r.candidates.push(MODEL_REFS.find((m) => !r.candidates.includes(m)) ?? MODEL_REFS[0])}>Add candidate</button>
              <button class="app-control danger" type="button" onclick={() => (draft!.fallback = draft!.fallback.filter((x) => x.id !== r.id))}>Remove rule</button>
            </div>
          </div>
        </div>
      {:else}
        <p class="muted">No fallback. A failed call fails.</p>
      {/each}
      <div><button class="app-control" type="button" disabled={!MODEL_REFS.length} onclick={() => draft!.fallback.push({ id: newId(), scope: 'global', candidates: [MODEL_REFS[0]] })}>Add rule</button></div>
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
        <span class="hint">Captured content is stored ingress and counts in <a href={to('usage')}>Usage</a> as Gateway capture. Reading it needs the gateway payload permission, granted in <a href={to('roles')}>Roles</a>.</span>
      </fieldset>
    </div>
    {@render footer('capture')}
  </section>
{/if}

<style>
  .flat {
    border: 0;
    border-radius: 0;
  }
  .form td {
    vertical-align: top;
    padding: 10px 12px;
  }
  /* Real principal and role names can be long; a select never grows past one column's share. */
  .form select {
    min-width: 160px;
    max-width: 280px;
  }
  .short {
    width: 116px;
  }
  .controlsfoot {
    align-items: center;
    font-family: var(--font-sans);
    font-size: 12px;
  }
  .pages {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-bottom: 12px;
  }
  .controlsfoot .buttons {
    margin-left: auto;
  }
  .ok-g {
    color: var(--ok);
    font-weight: 700;
  }
  .bad-g {
    color: var(--danger);
    font-weight: 700;
  }
  fieldset {
    border: 0;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 8px;
  }
  legend {
    font-size: 13px;
    font-weight: var(--weight-strong);
    margin-bottom: 6px;
    padding: 0;
  }
  .check {
    display: flex;
    gap: 8px;
    align-items: center;
    font-size: 13px;
  }
  /* A stored budget's enforcement facts sit under its row, so the mock's columns keep their widths. */
  tr:has(+ .facts) td {
    border-bottom: 0;
  }
  .facts td {
    padding-top: 0;
    font-size: 12px;
    color: var(--muted);
  }
  .hint {
    font-size: 12px;
    color: var(--muted);
  }
  .unknowncost {
    display: grid;
    gap: 16px;
    border-top: 1px solid var(--border-soft);
  }
  .unknowncost > button {
    justify-self: start;
  }
  .fields {
    display: flex;
    gap: 16px;
    padding-left: 24px;
  }
  .rules {
    display: grid;
    gap: 14px;
  }
  .rule {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(0, 1.4fr);
    gap: 16px;
    padding: 14px;
    border: 1px solid var(--border-soft);
    border-radius: var(--r);
  }
  .label {
    font-size: 13px;
    font-weight: var(--weight-strong);
  }
  .candidates {
    margin: 0;
    padding: 0;
    list-style: none;
    display: grid;
    gap: 6px;
  }
  .candidates li {
    display: flex;
    gap: 6px;
    align-items: center;
    min-width: 0;
  }
  .candidates select {
    flex: 1;
    min-width: 0;
  }
  @media (max-width: 700px) {
    .rule {
      grid-template-columns: 1fr;
    }
  }
</style>
