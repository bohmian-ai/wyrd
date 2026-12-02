<!--
  One page of the exact Agents whose spec references an exact Prompt, and the
  next page. Each Agent is a real link where the host routes it.
-->
<script lang="ts">
  import { navigation, type ActionIntent, type ActionProps, type IntentLink } from '../contract.js';
  import type { UsedByProps } from '../cards.js';
  import { fmtCardRef } from '../format.js';
  import ActionNote from './ActionNote.svelte';
  import EmptyState from './EmptyState.svelte';
  import Panel from './Panel.svelte';

  /** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
  let { input, result, actions = {}, onaction, link }: UsedByProps & ActionProps & { link?: IntentLink } = $props();

  const state = $derived(actions['card.open']);
  const more = $derived(actions['related.more']);
  const busy = (each: typeof state) => each?.state === 'pending' || each?.state === 'unavailable';
</script>

{#snippet nav(intent: ActionIntent, text: string, disabled: boolean, title?: string, extra = '')}{@const to = navigation(intent, link, onaction, disabled)}<svelte:element
    this={to.tag}
    class="open {extra}"
    {title}
    {...to.attrs}>{text}</svelte:element
  >{/snippet}

<Panel title="Used by" note="Agents whose spec.prompt references this Card">
  {#if result.state === 'populated'}
    <table>
      <thead><tr><th>Agent</th></tr></thead>
      <tbody>
        {#each result.data.users as user (fmtCardRef(user))}
          <tr><td>{@render nav({ name: 'card.open', input: { card_ref: user } }, `${user.name}@${user.version}`, busy(state), fmtCardRef(user))}</td></tr>
        {/each}
      </tbody>
    </table>
    <ActionNote {state} />
    {#if result.data.next}
      <ActionNote state={more} />
      {@render nav({ name: 'related.more', input: { cursor: result.data.next } }, 'Next page', more?.state === 'pending', undefined, 'next')}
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
