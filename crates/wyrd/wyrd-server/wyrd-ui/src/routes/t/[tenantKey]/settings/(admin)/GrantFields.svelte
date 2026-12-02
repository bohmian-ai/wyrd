<!--
  The role and explicit scope of one grant, shared by the invitation and grant
  forms. Roles come from the Role picker's server pages. The scope starts at
  the whole workspace; any other scope asks for its references, and the server
  decides which of the role's operations apply there.
-->
<script lang="ts">
  import { CARD_KINDS, SCOPE_TYPES } from '$lib/access';
  import RolePicker from './RolePicker.svelte';
  interface Props {
    /** `choices` lists each Role with its description; `select` is one compact control. */
    pick?: 'choices' | 'select';
    /** Roles this form may not grant. */
    exclude?: readonly string[];
    /** The Role chosen on opening, by exact name. */
    initial?: string;
  }
  let { pick = 'select', exclude, initial }: Props = $props();
  const uid = $props.id();
  let type = $state('all');
  const SCOPES = SCOPE_TYPES.map(([value, label]) => [value, value === 'all' ? 'The whole workspace' : label] as const);
</script>

<RolePicker {pick} {exclude} {initial} />
<div class="field">
  <label for="{uid}-scope">Applies to</label>
  <select id="{uid}-scope" class="app-input" name="scopeType" required bind:value={type}>
    {#each SCOPES as [value, label] (value)}<option {value}>{label}</option>{/each}
  </select>
  {#if type === 'all'}<span class="hint">Every resource in this workspace, now and later.</span>{/if}
</div>
{#if type === 'card_family' || type === 'card_version'}
  <div class="field">
    <label for="{uid}-kind">Card kind</label>
    <select id="{uid}-kind" class="app-input" name="cardKind" required>
      {#each CARD_KINDS as kind (kind)}<option value={kind}>{kind}</option>{/each}
    </select>
  </div>
  <div class="field"><label for="{uid}-cardName">Card name</label><input id="{uid}-cardName" class="app-input mono" name="cardName" required autocomplete="off" /></div>
  {#if type === 'card_version'}
    <div class="field">
      <label for="{uid}-cardUid">Card UID</label><input id="{uid}-cardUid" class="app-input mono" name="cardUid" required autocomplete="off" />
      <span class="hint">Only this exact version. A later version of the Card is not covered.</span>
    </div>
  {:else}
    <span class="hint">Covers every version of this Card, including versions registered later.</span>
  {/if}
{:else if type === 'bifrost_schema' || type === 'bifrost_table'}
  <div class="field"><label for="{uid}-catalog">Catalog</label><input id="{uid}-catalog" class="app-input mono" name="catalog" required value="bifrost" autocomplete="off" /></div>
  <div class="field"><label for="{uid}-schema">Schema</label><input id="{uid}-schema" class="app-input mono" name="schema" required autocomplete="off" /></div>
  {#if type === 'bifrost_table'}<div class="field"><label for="{uid}-tableUid">Table UID</label><input id="{uid}-tableUid" class="app-input mono" name="tableUid" required autocomplete="off" /></div>{/if}
{:else if type === 'gateway_deployment' || type === 'gateway_model'}
  <div class="field"><label for="{uid}-deployment">Deployment</label><input id="{uid}-deployment" class="app-input mono" name="deployment" required autocomplete="off" /></div>
  {#if type === 'gateway_model'}<div class="field"><label for="{uid}-model">Model</label><input id="{uid}-model" class="app-input mono" name="model" required autocomplete="off" /></div>{/if}
{:else if type === 'github_connection'}
  <div class="field"><label for="{uid}-connection">Connection ID</label><input id="{uid}-connection" class="app-input mono" name="connection" required autocomplete="off" /></div>
{:else if type === 'tool'}
  <div class="field"><label for="{uid}-tool">Tool</label><input id="{uid}-tool" class="app-input mono" name="tool" required autocomplete="off" /></div>
{/if}
