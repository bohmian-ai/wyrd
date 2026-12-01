<!--
  One pull request of a Repository: one page of its reviews and the selected
  review's members. The URL holds the provider identity, the pinned review
  and both page cursors, so reload, a copied link and Back restore the same
  view; the plain link follows the latest review. A member opens its exact
  execution page, and every navigation is a real link the framework preloads
  on hover.
-->
<script lang="ts">
  import { goto } from '$app/navigation';
  import { EmptyState, ReviewSets, type ActionIntent, type ActionState, type CardRef } from 'wyrd-ai-ui';
  import { reviewSets, validateIntent, type QueryParam } from 'wyrd-ai-ui/loaders';
  import { requestable } from '$lib/access';
  import { writeDetail } from '$lib/cards-host';
  import AccessRequest from '$lib/AccessRequest.svelte';
  import Crumbs from '$lib/Crumbs.svelte';
  import { pullHref } from '$lib/repositories-host';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const view = $derived.by(() => {
    if (!data.identity || !data.history) return undefined;
    const input = {
      ...data.identity,
      number: data.number,
      ...(data.generation ? { generation: data.generation } : {}),
      ...(data.historyCursor ? { history: data.historyCursor } : {}),
      ...(data.membersCursor ? { members: data.membersCursor } : {})
    };
    return reviewSets(input, data.history, data.selected);
  });
  let actions = $state<Record<string, ActionState>>({});

  /** The URL of each navigation the reviews offer, so it is a real link. */
  function link(intent: ActionIntent): string | undefined {
    const input = intent.input as { generation?: string; history?: QueryParam[]; members?: QueryParam[]; execution_id?: string; card_ref?: CardRef };
    if (intent.name === 'review_set.open') return pullHref(base, { repository: data.name, number: data.number, ...data.identity, ...input });
    if (intent.name === 'record.open' && input.execution_id) return `${base}/verify/executions/${encodeURIComponent(input.execution_id)}`;
    if (intent.name === 'report.open' && input.execution_id) return `${base}/verify/executions/${encodeURIComponent(input.execution_id)}?node=report`;
    if (intent.name === 'card.open' && input.card_ref) return `${base}/cards/detail${writeDetail(input.card_ref)}`;
    return undefined;
  }

  async function onaction(intent: ActionIntent) {
    const valid = validateIntent('ReviewSets', intent);
    if ('code' in valid) return void (actions[intent.name] = { state: 'error', problem: valid });
    const to = link(valid);
    if (!to) return;
    actions[valid.name] = { state: 'pending' };
    await goto(to, valid.name === 'review_set.open' ? { keepFocus: true, noScroll: true } : undefined);
    delete actions[valid.name];
  }
</script>

<svelte:head><title>{data.name}#{data.number} · Repositories · Wyrd</title></svelte:head>
<Crumbs
  items={[
    { label: data.tenant.key },
    { label: 'Repositories', href: `${base}/repositories` },
    { label: data.name, href: `${base}/repositories?${new URLSearchParams({ q: data.name })}` },
    { label: `#${data.number}` }
  ]}
/>
<div class="content">
  {#if data.problem}
    <EmptyState state="error" problem={data.problem} />
  {:else if view}
    <ReviewSets {...view} {link} {actions} {onaction} />
    {#if requestable(view)}<AccessRequest action="Read this Repository's pull requests" />{/if}
  {/if}
</div>

<style>
  .content {
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding: 16px 24px 24px;
  }
  @media (max-width: 767px) {
    .content {
      padding: 16px;
    }
  }
</style>
