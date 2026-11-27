<!--
  Where an exact Verifier version runs: one page of the Services and Agents
  that reference it, the subject of each binding and when it runs, and the
  next page.
-->
<script lang="ts">
  import type { ActionProps, CardRef } from '../contract.js';
  import type { RunsOnProps } from '../verifier.js';
  import { fmtCardRef } from '../format.js';
  import ActionNote from './ActionNote.svelte';
  import EmptyState from './EmptyState.svelte';
  import Panel from './Panel.svelte';

  let { input, result, actions = {}, onaction }: RunsOnProps & ActionProps = $props();

  const state = $derived(actions['card.open']);
  const more = $derived(actions['related.more']);
  const disabled = $derived(!onaction || state?.state === 'pending' || state?.state === 'unavailable');
  const open = (ref: CardRef) => onaction?.({ name: 'card.open', input: { card_ref: ref } });
</script>

<Panel title="Runs on" note="Bindings that pin this exact version">
  {#if result.state === 'populated'}
    <ul class="flush">
      {#each result.data.owners as owner (fmtCardRef(owner.ref))}
        <li>
          <span class="owner">
            <span class="kind">{owner.ref.kind}</span>
            <button type="button" class="open" {disabled} title={fmtCardRef(owner.ref)} onclick={() => open(owner.ref)}>{owner.ref.name}@{owner.ref.version}</button>
          </span>
          {#each owner.bindings as binding, index (index)}
            <span class="muted">{binding.subject ? `component ${binding.subject}` : 'the whole Card'} · {binding.when}</span>
          {:else}
            <span class="muted">references this version without a binding</span>
          {/each}
        </li>
      {/each}
    </ul>
    <ActionNote {state} />
    {#if result.data.next}
      {@const cursor = result.data.next}
      <ActionNote state={more} />
      <button type="button" class="open next" disabled={!onaction || more?.state === 'pending'} onclick={() => onaction?.({ name: 'related.more', input: { cursor } })}>Next page</button>
    {/if}
  {:else if result.state === 'empty'}
    <EmptyState state="empty" title={result.reason} />
  {:else if result.state === 'loading'}
    <EmptyState state="loading" title="Loading where {input.cardRef.name}@{input.cardRef.version} runs" />
  {:else}
    <EmptyState state={result.state} problem={result.problem} />
  {/if}
</Panel>

<style>
  ul {
    margin: 0;
    padding: 0;
    list-style: none;
    font: 12px var(--font-mono);
  }
  li {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 9px 16px;
    border-bottom: 1px solid var(--border-soft);
    overflow-wrap: anywhere;
  }
  li:last-child {
    border-bottom: 0;
  }
  .owner {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .next {
    margin: 9px 16px;
  }
  .kind {
    border: 1px solid var(--selected-border);
    border-radius: var(--r);
    padding: 0 6px;
    background: var(--declare-soft);
    font: 10px/16px var(--font-mono);
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }
</style>
