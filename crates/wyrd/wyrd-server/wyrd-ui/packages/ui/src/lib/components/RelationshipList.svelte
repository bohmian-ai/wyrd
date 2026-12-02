<!--
  An exact Card's server-derived relationships: the Cards it references, then
  one page of the Cards that reference it, each an exact version the host can
  open, and the next page.
-->
<script lang="ts">
  import { navigation, type ActionProps, type IntentLink } from '../contract.js';
  import type { CardRelationship, RelationshipListProps } from '../cards.js';
  import { fmtCardRef } from '../format.js';
  import ActionNote from './ActionNote.svelte';
  import EmptyState from './EmptyState.svelte';
  import Panel from './Panel.svelte';

  interface Props {
    /**
     * The host's name for one edge, such as "component of"; undefined keeps
     * the alias or the direction. Only words: the edge itself is the server's.
     */
    label?: (direction: 'references' | 'used by', relationship: CardRelationship) => string | undefined;
    /** The URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
    link?: IntentLink;
  }

  let { input, result, actions = {}, onaction, label, link }: RelationshipListProps & ActionProps & Props = $props();

  const state = $derived(actions['card.open']);
  const more = $derived(actions['related.more']);
  const disabled = $derived(state?.state === 'pending' || state?.state === 'unavailable');
  const groups = $derived(
    result.state === 'populated'
      ? ([
          ['references', result.data.outbound],
          ['used by', result.data.inbound]
        ] as const)
      : []
  );
</script>

<Panel title="Relationships" note="server-derived">
  {#if result.state === 'populated'}
    <ul class="flush">
      {#each groups as [edge, refs] (edge)}
        {#each refs as relationship (fmtCardRef(relationship.ref))}
          {@const named = label?.(edge, relationship) ?? relationship.alias ?? edge}
          {@const to = navigation({ name: 'card.open', input: { card_ref: relationship.ref } }, link, onaction, disabled)}
          <li>
            <svelte:element this={to.tag} class="row" aria-label="{named} {fmtCardRef(relationship.ref)}" {...to.attrs}>
              <span class="edge">{named}</span>
              <span class="kind">{relationship.ref.kind}</span>
              <span class="ref">{relationship.ref.name}@{relationship.ref.version}</span>
            </svelte:element>
          </li>
        {/each}
      {/each}
    </ul>
    <ActionNote {state} />
    {#if result.data.next}
      {@const to = navigation({ name: 'related.more', input: { cursor: result.data.next } }, link, onaction, more?.state === 'pending')}
      <ActionNote state={more} />
      <svelte:element this={to.tag} class="open next" {...to.attrs}>Next page</svelte:element>
    {/if}
  {:else if result.state === 'empty'}
    <EmptyState state="empty" title={result.reason} />
  {:else if result.state === 'loading'}
    <EmptyState state="loading" title="Loading relationships of {input.cardRef.name}" />
  {:else}
    <EmptyState state={result.state} problem={result.problem} />
  {/if}
</Panel>

<style>
  ul {
    margin: 0;
    padding: 0;
    list-style: none;
  }
  li + li {
    border-top: 1px solid var(--border-soft);
  }
  .row {
    display: flex;
    align-items: center;
    gap: 10px;
    width: 100%;
    border: 0;
    padding: 8px 16px;
    background: none;
    color: var(--text);
    font: 12px var(--font-mono);
    text-align: left;
    text-decoration: none;
    cursor: pointer;
  }
  .row:hover {
    background: var(--surface-2);
  }
  .row:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: -2px;
  }
  .edge {
    flex: 0 0 96px;
    color: var(--muted);
    font-size: 10.5px;
    white-space: nowrap;
  }
  .kind {
    border: 1px solid var(--selected-border);
    border-radius: var(--r);
    padding: 1px 6px;
    background: var(--declare-soft);
    color: color-mix(in srgb, var(--declare) 45%, var(--text));
    font-size: 10px;
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }
  .next {
    margin: 9px 16px;
  }
  .ref {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
</style>
