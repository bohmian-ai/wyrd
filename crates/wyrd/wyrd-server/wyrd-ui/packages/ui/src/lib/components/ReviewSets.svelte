<!--
  One pull request's reviews: one page of its retained review generations
  newest first, the pinned or latest one selected, and one page of that
  generation's frozen members. Each member keeps its own recorded admission,
  status, verdict and failed requirements, each read on its own; a generation
  has no combined verdict. A pinned generation that is not retained is
  reported, never replaced by the latest. Nothing here requests a review or
  reruns one.
-->
<script lang="ts">
  import type { ActionIntent, ActionProps, QueryParam } from '../contract.js';
  import { fmtInstant, fmtShortId, parseInstant } from '../format.js';
  import type { PullRequestReview, ReviewMember, ReviewSetsProps } from '../observe.js';
  import ActionNote from './ActionNote.svelte';
  import EmptyState from './EmptyState.svelte';
  import StatusMark from './StatusMark.svelte';
  import RepositorySheet from './RepositorySheet.svelte';

  /** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
  let { input, result, actions = {}, onaction, link }: ReviewSetsProps & ActionProps & { link?: (intent: ActionIntent) => string | undefined } = $props();

  const disabled = $derived(!onaction);
  /** Open `generation` (none follows the latest), keeping the shown history page unless `history` says otherwise. */
  const openReview = (generation?: string, more: { history?: readonly QueryParam[] | null; members?: readonly QueryParam[] } = {}): ActionIntent => {
    const history = more.history === undefined ? input.history : (more.history ?? undefined);
    return { name: 'review_set.open', input: { ...(generation ? { generation } : {}), ...(history ? { history } : {}), ...(more.members ? { members: more.members } : {}) } };
  };
  /** A link to `intent` where the host routes it, else a button that emits it: the element and its attributes. */
  const go = (intent: ActionIntent) => {
    const href = link?.(intent);
    return href ? { tag: 'a', attrs: { href } } : { tag: 'button', attrs: { type: 'button', disabled, onclick: () => onaction?.(intent) } };
  };
  const CAUSES: Readonly<Record<string, string>> = { fresh_review: 'review requested', ready_for_review: 'ready for review', converted_to_draft: 'converted to draft' };
  const cause = (review: PullRequestReview) => CAUSES[review.admission_cause] ?? review.admission_cause;
  const head = (review: PullRequestReview) => `head ${review.head_sha.slice(0, 7)}`;
  const OPEN = ['pending', 'running', 'retrying', 'waiting'];
  const verifierOf = (member: ReviewMember) => `${member.verifier.name}@${member.verifier.version}`;
</script>

{#snippet nav(intent: ActionIntent, text: string, title?: string)}{@const to = go(intent)}<svelte:element this={to.tag} class={title ? 'link mono' : 'link'} {title} {...to.attrs}>{text}</svelte:element>{/snippet}

<RepositorySheet>
  {#if result.state === 'populated'}
    {@const history = result.data.history}
    {@const selected = result.data.selected}
    {@const page = selected?.state === 'populated' ? selected.data : undefined}
    {@const latest = !input.history && history.state === 'populated' ? history.data.reviews[0] : undefined}
    {@const shown = page?.review ?? latest}
    {@const generation = page?.review.generation ?? input.generation}
    <div class="xhead">
      <div class="xtitle">
        <div class="xname"><span class="kt">Pull request</span>{#if shown}<h1>{shown.title}</h1>{:else}<h1 class="mono">#{input.number}</h1>{/if}</div>
        <div class="xmeta">{shown?.full_name ?? input.repository_id}<span class="sep">·</span>#{input.number}<span class="sep">·</span>{input.host}</div>
      </div>
      <div class="xactions">
        {#if shown}<a class="btn btn-sm" href="https://{input.host}/{shown.full_name}/pull/{input.number}" target="_blank" rel="noopener noreferrer">{shown.full_name}#{input.number} ↗</a>{/if}
        <ActionNote state={actions['review_set.open'] ?? actions['record.open'] ?? actions['card.open']} />
      </div>
    </div>

    <section class="section" aria-labelledby="review-sets-heading">
      <div class="section-head"><h2 class="h" id="review-sets-heading">Reviews{#if history.state === 'populated'}{` · ${history.data.reviews.length}${history.data.next ? '+' : ''}`}{/if}</h2></div>
      {#if history.state === 'populated'}
        <nav class="sets" aria-label="Reviews of #{input.number}">
          {#each history.data.reviews as each (each.generation)}
            {@const to = go(each === latest ? openReview() : openReview(each.generation))}
            <svelte:element this={to.tag} class="setrow" aria-current={each.generation === generation ? 'true' : undefined} {...to.attrs}>
              <span class="mono" title={each.generation}>{fmtShortId(each.generation)}</span>
              <span class="small">{cause(each)}</span>
              <span class="mono small" title={each.head_sha}>{head(each)}</span>
              <span class="mono small muted push">{fmtInstant(parseInstant(each.observed_at))}{each === latest ? ' · latest' : ''}</span>
            </svelte:element>
          {/each}
        </nav>
      {:else if history.state === 'empty'}
        <p class="note">{history.reason}</p>
      {:else}
        <EmptyState state={history.state} problem={history.problem} />
      {/if}
      {#if input.history || (history.state === 'populated' && history.data.next)}
        <p class="note pager">
          {#if input.history}{@render nav(openReview(generation, { history: null }), 'Newest reviews')}{/if}
          {#if history.state === 'populated' && history.data.next}{@render nav(openReview(generation, { history: history.data.next }), 'Older reviews')}{/if}
        </p>
      {/if}
    </section>

    {#if !selected}
      <p class="note box">Choose a review to see its members.</p>
    {:else if selected.state === 'empty'}
      <div class="banner warn" role="status">
        {#if input.members}
          {selected.reason}
          {@render nav(openReview(generation), 'First members')}
        {:else}
          Review {fmtShortId(generation ?? '')} is not retained for this pull request.
          {@render nav(openReview(), 'Latest review')}
        {/if}
      </div>
    {:else if selected.state !== 'populated'}
      <EmptyState state={selected.state} problem={selected.problem} />
    {:else if page}
      {@const review = page.review}
      {#if input.generation && latest && review.generation !== latest.generation}
        <div class="banner" role="status">
          You are viewing earlier review {fmtShortId(review.generation)}. This link stays on it.
          {@render nav(openReview(undefined, { history: null }), `Latest review ${fmtShortId(latest.generation)}`)}
        </div>
      {:else if input.generation && latest}
        <div class="banner" role="status">
          Pinned to {fmtShortId(review.generation)}, the latest review when this link was made.
          {@render nav(openReview(undefined, { history: null }), 'Follow the latest review')}
        </div>
      {:else if input.generation}
        <div class="banner" role="status">
          You are viewing review {fmtShortId(review.generation)}. This link stays on it.
          {@render nav(openReview(undefined, { history: null }), 'Follow the latest review')}
        </div>
      {/if}
      <section class="section" aria-labelledby="review-members-heading">
        <div class="section-head"><h2 class="h" id="review-members-heading">{fmtShortId(review.generation)} · {cause(review)} · {head(review)} · {fmtInstant(parseInstant(review.observed_at))}</h2></div>
        {#if page.executions.state !== 'populated'}
          <p class="note box">Execution status is unavailable: {page.executions.state === 'empty' ? page.executions.reason : `${page.executions.problem.title} (${page.executions.problem.code})`}</p>
        {/if}
        {#if page.failed && page.failed.state !== 'populated'}
          <p class="note box">Failed requirements are unavailable: {page.failed.state === 'empty' ? page.failed.reason : `${page.failed.problem.title} (${page.failed.problem.code})`}</p>
        {/if}
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="outs-wrap" role="region" aria-label="Members of review {fmtShortId(review.generation)}" tabindex="0">
          <table class="outs">
            <thead>
              <tr><th scope="col">Execution</th><th scope="col">Verifier</th><th scope="col">Admission</th><th scope="col">Status</th><th scope="col">Verdict</th><th scope="col">Failed requirements</th><th scope="col">Review report</th></tr>
            </thead>
            <tbody>
              {#each page.members as member (member.execution_id)}
                {@const execution = page.executions.state === 'populated' ? page.executions.data[member.execution_id] : undefined}
                {@const failedIds = execution?.result_id && page.failed?.state === 'populated' ? (page.failed.data[execution.result_id] ?? []) : []}
                <tr>
                  <td><div class="cellbox">{@render nav({ name: 'record.open', input: { execution_id: member.execution_id } }, fmtShortId(member.execution_id), member.execution_id)}</div></td>
                  <td><div class="cellbox">{@render nav({ name: 'card.open', input: { card_ref: { kind: 'Verifier', name: member.verifier.name, version: member.verifier.version } } }, verifierOf(member), member.verifier.uid ?? undefined)}</div></td>
                  <td><div class="cellbox" data-admission={member.admission_disposition}>{#if member.admission_disposition === 'refused'}<span class="c-danger">✕ refused</span>{#if member.refusal_code}<span class="mono small muted" title={member.refusal_message ?? undefined}>{member.refusal_code}</span>{/if}{:else}<span class="muted">{member.admission_disposition}</span>{/if}</div></td>
                  <td><div class="cellbox">{#if execution}<StatusMark value={execution.status} />{:else if page.executions.state === 'populated'}<span class="muted">no execution evidence</span>{:else}<span class="muted">unavailable</span>{/if}</div></td>
                  <td><div class="cellbox">{#if execution?.verdict}<StatusMark value={execution.verdict} badge />{:else}<span class="muted">none</span>{/if}</div></td>
                  <td><div class="cellbox">{#if failedIds.length}<span class="mono c-danger">{failedIds.join(', ')}</span>{:else}<span class="muted mono">—</span>{/if}</div></td>
                  <td><div class="cellbox">{#if !execution}<span class="muted mono">—</span>{:else if OPEN.includes(execution.status)}<span class="small muted">after it settles</span>{:else}{@render nav({ name: 'report.open', input: { execution_id: member.execution_id } }, 'Open review report')}{/if}</div></td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
        {#if input.members || page.next}
          <p class="note pager">
            {#if input.members}{@render nav(openReview(review.generation), 'First members')}{/if}
            {#if page.next}{@render nav(openReview(review.generation, { members: page.next }), 'More members')}{/if}
          </p>
        {/if}
        <p class="note">Each Verifier records its own status and verdict. A review has no combined verdict.</p>
      </section>
    {/if}
  {:else if result.state === 'loading'}
    <EmptyState state="loading" title="Loading reviews of #{input.number}" />
  {:else if result.state === 'empty'}
    <EmptyState state="empty" title={result.reason} />
  {:else}
    <EmptyState state={result.state} problem={result.problem} />
  {/if}
</RepositorySheet>

<style>
  .sets {
    display: flex;
    flex-direction: column;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
  }
  .setrow {
    display: flex;
    text-decoration: none;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 14px;
    padding: 8px 12px;
    border: 0;
    border-bottom: 1px solid var(--border-soft);
    background: transparent;
    color: var(--text);
    font: inherit;
    text-align: left;
    cursor: pointer;
  }
  .setrow:last-child {
    border-bottom: 0;
  }
  .setrow:hover {
    background: var(--surface-hover);
  }
  .setrow[aria-current='true'] {
    background: var(--declare-soft);
    box-shadow: inset 2px 0 0 var(--declare);
  }
  .push {
    margin-left: auto;
  }
  .pager {
    display: flex;
    gap: 14px;
  }
</style>
