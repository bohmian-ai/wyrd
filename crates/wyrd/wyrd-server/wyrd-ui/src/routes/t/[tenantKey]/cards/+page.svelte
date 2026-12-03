<!--
  The registry inventory. Filters and pages live in the URL, so Back from a
  Card returns to the same rows. Rows and the next page are real links, so
  hovering one preloads its exact version or page.
-->
<script lang="ts">
  import { goto } from '$app/navigation';
  import { CardInventory, EmptyState, type ActionIntent, type ActionState, type CardRef } from 'wyrd-ai-ui';
  import { validateIntent, type CardInventoryInput } from 'wyrd-ai-ui/loaders';
  import { writeDetail, writeInventory } from '$lib/cards-host';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  let actions = $state<Record<string, ActionState>>({});

  async function onaction(intent: ActionIntent) {
    const valid = validateIntent('CardInventory', intent);
    if ('code' in valid) return void (actions[intent.name] = { state: 'error', problem: valid });
    // Opening a row and the next page are links; the filters are the only actions.
    actions[valid.name] = { state: 'pending' };
    await goto(`${base}/cards${writeInventory(valid.input as CardInventoryInput)}`, { keepFocus: true, noScroll: true });
    delete actions[valid.name];
  }

  /** The URL of each navigation the inventory offers as a link. */
  function link(intent: ActionIntent): string | undefined {
    const props = 'code' in data.inventory ? undefined : data.inventory;
    if (intent.name === 'card.open') return `${base}/cards/detail${writeDetail((intent.input as { card_ref: CardRef }).card_ref)}`;
    if (intent.name === 'cards.more') return `${base}/cards${writeInventory({ ...props?.input, ...(intent.input as { cursor: string }) })}`;
    return undefined;
  }
</script>

<svelte:head><title>Cards · {data.tenant.name} · Wyrd</title></svelte:head>
<header class="bar">
  <h1 class="sr-only">Cards</h1>
  <span>{data.tenant.key} /</span><span class="here">Cards</span>
</header>
<div class="cards">
  {#if 'code' in data.inventory}
    <EmptyState state="error" problem={data.inventory} />
  {:else}
    <CardInventory {...data.inventory} {actions} {onaction} {link} />
  {/if}
</div>

<style>
  .bar {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 14px 24px;
    border-bottom: 1px solid var(--border);
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .here {
    color: var(--text);
  }
  .cards {
    padding: 16px 24px 24px;
  }
  @media (max-width: 767px) {
    .bar {
      padding: 12px 16px;
    }
    .cards {
      padding: 16px;
    }
  }
</style>
