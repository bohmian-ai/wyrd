<!--
  One exact Card version: name, kind, lifecycle status, copyable identity,
  host tabs and Open in Observe. The version chooser reads nothing until the
  reader opens it; then it shows one page of the family's versions, highest
  SemVer precedence first, with its own state, so a failed page never hides
  the Card itself. The shown version stays shown whatever page is open.
-->
<script lang="ts">
  import type { Snippet } from 'svelte';
  import { navigation, type ActionIntent, type ActionProps, type ActionState, type CardRef, type IntentLink } from '../contract.js';
  import type { CardHeaderProps } from '../loaders.js';
  import { fmtAgo, fmtCardRef, fmtInstant, fmtShortId, parseInstant } from '../format.js';
  import ActionButton from './ActionButton.svelte';
  import ActionNote from './ActionNote.svelte';
  import EmptyState from './EmptyState.svelte';
  import StatusPill, { CARD_TONES } from './StatusPill.svelte';

  /**
   * `primary` replaces the header's primary action. A Prompt or Data Card
   * runs no workload, so it never offers Open in Observe; its host may offer
   * another action here, such as opening an Agent that uses it. `link` is
   * the URL a routing host gives an intent: each navigation is then a real
   * link. Without one, it is a button.
   */
  let { input, result, actions = {}, onaction, primary, link }: CardHeaderProps & ActionProps & { primary?: Snippet; link?: IntentLink } = $props();

  const card = $derived(result.state === 'populated' ? result.data.card : undefined);
  /** The description the Card's spec declares, when it declares one; a Verifier's definition panel shows its own. */
  const description = $derived.by(() => {
    if (card?.kind === 'Verifier') return undefined;
    const declared = card && (card.spec as { description?: unknown } | undefined)?.description;
    return typeof declared === 'string' && declared.trim() ? declared : undefined;
  });
  const versions = $derived(result.state === 'populated' ? result.data.versions : undefined);
  const registered = $derived(result.state === 'populated' ? result.data.registered : undefined);
  const ref = $derived<CardRef | undefined>(card && { kind: card.kind, name: card.metadata.name, version: input.cardRef.version });
  const phase = $derived(card?.status?.phase);
  const tab = $derived(input.tab ?? input.tabs?.[0]?.id);
  const unavailable = { state: 'unavailable', reason: 'This host offers no navigation' } as const;
  const versionState = $derived(actions['card.version'] ?? actions['card.versions']);
  const tabState = $derived(actions['card.tab']);
  /** A pending or unavailable action takes no further input, so an intent is never sent twice. */
  const blocked = (state: ActionState | undefined) => state?.state === 'pending' || state?.state === 'unavailable';
  const go = (intent: ActionIntent, state?: ActionState) => navigation(intent, link, onaction, blocked(state));

  /** Local clipboard feedback; copying is not a host action. */
  let copied = $state<'Copied' | 'Copy failed' | undefined>();
  async function copy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      copied = 'Copied';
    } catch {
      copied = 'Copy failed';
    }
  }
</script>

{#snippet nav(intent: ActionIntent, text: string, state: ActionState | undefined, attrs: Record<string, string | undefined> = {})}{@const to = go(intent, state)}<svelte:element
    this={to.tag}
    {...attrs}
    {...to.attrs}
    aria-busy={state?.state === 'pending' ? 'true' : undefined}>{text}</svelte:element
  >{/snippet}

{#if result.state === 'populated' && card && ref}
  <header class="card-header">
    <div class="top">
      <div class="identity">
        <div class="title">
          <h2>{card.metadata.name}</h2>
          <span class="kind"><span aria-hidden="true">●</span> {card.kind}</span>
          <span class="version">
            {#if versions}
              {@render nav({ name: 'card.tab', input: { tab } }, `v${ref.version} ▴`, tabState, { class: 'chooser', 'aria-label': `Close the versions of ${ref.name}` })}
            {:else}
              {@render nav({ name: 'card.versions', input: {} }, `v${ref.version} ▾`, versionState, { class: 'chooser', 'aria-label': `Choose another version of ${ref.name}` })}
            {/if}
          </span>
          <ActionNote state={versionState} />
          {#if phase}<span class="status"><StatusPill tone={CARD_TONES[phase]} label={phase} /></span>{/if}
        </div>
        {#if versions}
          <nav class="versions" aria-label="Versions of {ref.name}">
            {#if versions.state === 'populated'}
              <ul>
                {#if !versions.data.items.some((item) => item.version === ref.version)}
                  <li aria-current="page"><span class="shown">v{ref.version}</span><span class="muted">shown</span></li>
                {/if}
                {#each versions.data.items as item (item.card_uid)}
                  <li aria-current={item.version === ref.version ? 'page' : undefined}>
                    {@render nav({ name: 'card.version', input: { card_ref: { ...ref, version: item.version } } }, `v${item.version}`, versionState)}
                    <span class="muted">{item.status}</span>
                  </li>
                {/each}
              </ul>
              {#if versions.data.next}{@render nav({ name: 'card.versions', input: { cursor: versions.data.next } }, 'More versions', versionState, { class: 'more' })}{/if}
            {:else if versions.state === 'denied' || versions.state === 'error'}
              <p class="problem" role="note">versions unavailable: {versions.problem.title} ({versions.problem.code})</p>
            {/if}
          </nav>
        {/if}
        {#if description}<p class="description">{description}</p>{/if}
        <p class="meta">
          <span>{ref.kind} / {ref.name}@{ref.version}</span>
          {#if card.metadata.uid}
            <span title={card.metadata.uid}>
              uid {fmtShortId(card.metadata.uid)}
              <button type="button" class="icon" aria-label="Copy uid" onclick={() => copy(card.metadata.uid ?? '')}>⧉</button>
            </span>
          {/if}
          {#if registered}
            <span>registered <time datetime={registered} title={fmtInstant(parseInstant(registered))}>{fmtAgo(parseInstant(registered))}</time></span>
          {/if}
          {#if copied}<span role="status">{copied}</span>{/if}
        </p>
      </div>
      <div class="actions">
        <ActionButton label="Copy ref" lead="⧉" onclick={() => copy(fmtCardRef(ref))} />
        {#if primary}
          {@render primary()}
        {:else if ref.kind !== 'Prompt' && ref.kind !== 'Data'}
          <ActionButton
            variant="primary"
            label="Open in Observe"
            icon="↗"
            state={onaction ? actions['card.open_in_observe'] : unavailable}
            onclick={() => onaction?.({ name: 'card.open_in_observe', input: { card_ref: ref } })}
          />
        {/if}
      </div>
    </div>

    {#if input.tabs?.length}
      <nav class="tabs" aria-label="{card.metadata.name} sections">
        {#each input.tabs as each (each.id)}
          {@render nav({ name: 'card.tab', input: { tab: each.id } }, each.label, tabState, { 'aria-current': each.id === tab ? 'page' : undefined })}
        {/each}
        <ActionNote state={tabState} />
      </nav>
    {/if}
  </header>
{:else if result.state === 'loading'}
  <EmptyState state="loading" title="Loading {input.cardRef.name}@{input.cardRef.version}" />
{:else if result.state === 'denied' || result.state === 'error'}
  <EmptyState state={result.state} problem={result.problem} />
{/if}

<style>
  .card-header {
    display: flex;
    flex-direction: column;
    gap: 16px;
    min-width: 0;
    color: var(--text);
    font-family: var(--font-sans);
  }
  .top {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    gap: 12px 16px;
  }
  .identity {
    display: flex;
    flex: 1 1 320px;
    flex-direction: column;
    gap: 8px;
    min-width: 0;
  }
  .title {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    min-width: 0;
  }
  h2 {
    margin: 0;
    min-width: 0;
    font: 600 28px/1.15 var(--font-sans);
    letter-spacing: -0.01em;
    overflow-wrap: anywhere;
  }
  .kind {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    border: 1px solid var(--selected-border);
    border-radius: var(--r);
    padding: 2px 8px;
    background: var(--declare-soft);
    color: color-mix(in srgb, var(--declare) 45%, var(--text));
    font: 11px var(--font-mono);
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }
  .version {
    display: inline-flex;
  }
  .chooser {
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 3px 9px;
    background: var(--surface-2);
    color: var(--text);
    font: 12px var(--font-mono);
    text-decoration: none;
    cursor: pointer;
  }
  .chooser:hover {
    background: var(--surface-hover);
  }
  .versions {
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-width: 480px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 8px 10px;
    background: var(--surface);
    font: 12px var(--font-mono);
  }
  .versions ul {
    display: flex;
    flex-direction: column;
    gap: 2px;
    max-height: 280px;
    margin: 0;
    padding: 0;
    overflow-y: auto;
    list-style: none;
  }
  .versions li {
    display: flex;
    justify-content: space-between;
    gap: 12px;
    padding: 2px 4px;
  }
  .versions li[aria-current] {
    background: var(--surface-hover);
  }
  .versions :is(a, button) {
    border: 0;
    padding: 0;
    background: none;
    color: var(--declare);
    font: inherit;
    cursor: pointer;
  }
  .muted {
    color: var(--muted);
  }
  .status :global(.pill) {
    text-transform: uppercase;
  }
  .description {
    margin: 0;
    color: var(--text);
    font: 15px var(--font-sans);
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 14px;
    margin: 0;
    color: var(--muted);
    font: 11.5px var(--font-mono);
  }
  .meta span {
    overflow-wrap: anywhere;
  }
  .problem {
    margin: 0;
    color: var(--warn);
  }
  .icon {
    border: 0;
    padding: 0 2px;
    background: none;
    color: var(--muted);
    font: inherit;
    cursor: pointer;
  }
  .icon:hover {
    color: var(--declare);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    justify-content: flex-end;
    gap: 8px;
    margin-left: auto;
  }
  .tabs {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0 22px;
  }
  .tabs > :is(a, button) {
    border: 0;
    padding: 10px 2px;
    background: none;
    color: var(--muted);
    font: 13px var(--font-sans);
    text-decoration: none;
    cursor: pointer;
  }
  .tabs > :is(a, button):hover {
    color: var(--text);
  }
  .tabs > [aria-current='page'] {
    color: var(--text);
    box-shadow: inset 0 -2px 0 var(--declare);
  }
  .tabs > button:disabled {
    cursor: default;
  }
  :is(a, button):focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: 2px;
  }
</style>
