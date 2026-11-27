<!--
  One page of the Agents whose spec references an exact Prompt, each with its
  execution route and the Services that reference it, and the next page.
-->
<script lang="ts">
  import type { ActionProps, CardRef } from '../contract.js';
  import type { UsedByProps } from '../cards.js';
  import { fmtCardRef } from '../format.js';
  import ActionNote from './ActionNote.svelte';
  import EmptyState from './EmptyState.svelte';
  import Panel from './Panel.svelte';

  let { input, result, actions = {}, onaction }: UsedByProps & ActionProps = $props();

  const state = $derived(actions['card.open']);
  const more = $derived(actions['related.more']);
  const disabled = $derived(!onaction || state?.state === 'pending' || state?.state === 'unavailable');
  const open = (ref: CardRef) => onaction?.({ name: 'card.open', input: { card_ref: ref } });
</script>

<Panel title="Used by" note="Agents whose spec.prompt references this Card">
  {#if result.state === 'populated'}
    <table>
      <thead><tr><th>Agent</th><th>Route</th><th>Service</th></tr></thead>
      <tbody>
        {#each result.data.users as user (fmtCardRef(user.ref))}
          <tr>
            <td><button type="button" class="open" {disabled} title={fmtCardRef(user.ref)} onclick={() => open(user.ref)}>{user.ref.name}@{user.ref.version}</button></td>
            <td class="muted">{user.route.kind === 'wyrd_gateway' ? `wyrd_gateway · ${user.route.deployment}` : 'native'}</td>
            <td>
              {#each user.services as service (fmtCardRef(service))}
                <button type="button" class="open" {disabled} title={fmtCardRef(service)} onclick={() => open(service)}>{service.name}</button>
              {:else}<span class="muted">—</span>{/each}
              {#if user.moreServices}<span class="muted">and more</span>{/if}
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
    <ActionNote {state} />
    {#if result.data.next}
      {@const cursor = result.data.next}
      <ActionNote state={more} />
      <button type="button" class="open next" disabled={!onaction || more?.state === 'pending'} onclick={() => onaction?.({ name: 'related.more', input: { cursor } })}>Next page</button>
    {/if}
  {:else if result.state === 'empty'}
    <EmptyState state="empty" title={result.reason} />
  {:else if result.state === 'loading'}
    <EmptyState state="loading" title="Loading Agents using {input.cardRef.name}" />
  {:else}
    <EmptyState state={result.state} problem={result.problem} />
  {/if}
</Panel>

<style>
  .next {
    margin: 9px 16px;
  }
</style>
