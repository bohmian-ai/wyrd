<!--
  Choose one Role, from server pages of the tenant's Roles: the first page on
  opening, a literal name-prefix search, and More for the next page. The
  chosen Role stays offered when a search does not list it, and `initial` is
  chosen by its exact name even when it is not on the first page. Loading and
  a refused read show here; neither reads as having no Roles.
-->
<script lang="ts">
  import { page } from '$app/state';
  import type { CardTypes } from 'wyrd-ai';
  import { operationName } from '$lib/access';
  import { RolePages } from './roles.svelte';
  interface Props {
    /** `choices` lists each Role with its description; `select` is one compact control. */
    pick?: 'choices' | 'select';
    /** Roles this form may not grant. */
    exclude?: readonly string[];
    /** The Role chosen on opening, by exact name. */
    initial?: string;
  }
  let { pick = 'select', exclude = [], initial }: Props = $props();
  const uid = $props.id();
  const pages = new RolePages(`/t/${encodeURIComponent(page.params.tenantKey ?? '')}/settings/roles.json`);
  let value = $state('');
  let chosen = $state<CardTypes.RoleView | undefined>();
  const offered = $derived(pages.roles.filter((role) => !exclude.includes(role.name)));
  const listed = $derived(chosen && !offered.some((role) => role.name === chosen!.name) ? [chosen, ...offered] : offered);
  const choose = () => (chosen = listed.find((role) => role.name === value));

  $effect(() => {
    void (async () => {
      await pages.search('');
      if (!initial || value) return;
      const role = pages.roles.find((one) => one.name === initial) ?? (await pages.exact(initial));
      if (role && !value) [value, chosen] = [role.name, role];
    })();
  });
</script>

<div class="field">
  <input
    class="app-input"
    type="search"
    aria-label="Find roles by name"
    placeholder="Find roles by name"
    autocomplete="off"
    oninput={(event) => pages.find(event.currentTarget.value)}
    onkeydown={(event) => event.key === 'Enter' && event.preventDefault()}
  />
</div>
{#if pick === 'choices'}
  <fieldset class="field">
    <legend>Role</legend>
    {#each listed as candidate (candidate.name)}
      <label class="check choice" class:on={value === candidate.name}>
        <input type="radio" name="role" value={candidate.name} required bind:group={value} onchange={choose} />
        <span><b>{candidate.name}</b>{#if candidate.description}<br /><span class="muted">{candidate.description}</span>{/if}</span>
      </label>
    {/each}
  </fieldset>
{:else}
  <div class="field">
    <label for="{uid}-role">Role</label>
    <select id="{uid}-role" class="app-input" name="role" required bind:value onchange={choose}>
      <option value="" disabled>Choose a role</option>
      {#each listed as candidate (candidate.name)}<option value={candidate.name}>{candidate.name}</option>{/each}
    </select>
    {#if chosen}<span class="hint" data-role-operations>{chosen.description ?? chosen.operations.map(operationName).join(', ')}</span>{/if}
  </div>
{/if}
<div class="pages" data-role-pages>
  {#if pages.loading}<span role="status" class="muted small">Loading roles…</span>
  {:else if pages.problem}<span role="status" class="small"><span class="refused" aria-hidden="true">⊘</span> {pages.problem}</span>
  {:else if !listed.length}<span class="muted small">No role name starts with that.</span>{/if}
  {#if pages.next}<button class="app-control" type="button" onclick={() => pages.more()}>More roles</button>{/if}
</div>

<style>
  fieldset {
    margin: 0;
    padding: 0;
    border: 0;
  }
  legend {
    padding: 0 0 6px;
    font-size: 13px;
    font-weight: var(--weight-strong);
  }
  .choice {
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--r);
  }
  .choice.on {
    border-color: var(--declare);
  }
  /* The browser's own radio margin, which the reset removes, aligns it with the role name. */
  .choice input {
    margin: 3px 3px 0 5px;
  }
  .pages {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .pages:empty {
    display: none;
  }
  .refused {
    color: var(--danger);
  }
</style>
