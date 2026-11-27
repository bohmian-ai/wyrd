<!--
  Structured feedback on one exact finding of the selected report: the
  reader's own current assessment, one required choice and an optional note,
  and other authors' assessments as the server returns them. Saving is a host
  action; the server decides who may save, keeps one current assessment per
  author and refuses a stale change. It is not a comment thread and never
  changes the report, its verdict or GitHub delivery.
-->
<script lang="ts">
  import { tick } from 'svelte';
  import type { CardTypes } from 'wyrd-ai';
  import type { ActionProps } from '../contract.js';
  import type { Part } from '../execution.js';
  import ActionNote from './ActionNote.svelte';

  interface Props extends ActionProps {
    execution_id: string;
    target: CardTypes.FindingTarget;
    /** The feedback read of this finding. */
    page?: Part<CardTypes.FindingFeedbackPage>;
  }

  let { execution_id, target, page, actions = {}, onaction }: Props = $props();

  const NAME = 'finding.feedback';
  const ASSESSMENTS: Record<CardTypes.FindingAssessment, string> = { correct: 'Correct', incorrect: 'Incorrect', not_actionable: 'Not actionable' };
  /** The longest note the server keeps. */
  const NOTE = 2000;

  const read = $derived(page?.state === 'populated' ? page.data : undefined);
  const mine = $derived(read?.mine ?? undefined);
  const act = $derived(actions[NAME]);
  const busy = $derived(act?.state === 'pending');
  const readonly = $derived(!onaction || act?.state === 'unavailable' || act?.state === 'denied');
  const id = $derived(`feedback-${target.step}-${target.item ?? ''}-${target.finding}`.replace(/[^a-z0-9-]+/gi, '-'));
  const exact = $derived(`${execution_id} · ${target.item == null ? `steps.${target.step}.output` : `steps.${target.step}.output[${target.item}]`} · ${target.finding}`);

  let editing = $state(false);
  let choice = $state<CardTypes.FindingAssessment | ''>('');
  let note = $state('');
  let error = $state('');
  let first = $state<HTMLInputElement>();
  let saved = $state<HTMLElement>();
  let sent = false;

  const form = $derived(!readonly && (!mine || editing));
  // Unicode scalar values, as the server counts them; a native maxlength counts UTF-16 units and would cut astral text short.
  const length = $derived([...note.trim()].length);
  const long = $derived(length > NOTE);

  // Only this form's own save answers it: a success closes the form and moves focus to the stored assessment.
  $effect(() => {
    const answer = act?.state;
    if (!sent || answer === undefined || answer === 'pending') return;
    sent = false;
    if (answer === 'success') {
      editing = false;
      void tick().then(() => saved?.focus());
    }
  });

  async function change() {
    if (!mine) return;
    choice = mine.assessment;
    note = mine.note ?? '';
    error = '';
    editing = true;
    await tick();
    first?.focus();
  }

  function submit(event: SubmitEvent) {
    event.preventDefault();
    if (busy) return;
    if (!choice) {
      error = 'Choose an assessment before submitting.';
      first?.focus();
      return;
    }
    if (long) return;
    error = '';
    sent = true;
    const trimmed = note.trim();
    onaction?.({ name: NAME, input: { execution_id, target, assessment: choice, ...(trimmed ? { note: trimmed } : {}), ...(mine ? { expected_revision: mine.revision } : {}) } });
  }

  const who = (author: CardTypes.FeedbackAuthor) => `${author.principal_kind.replaceAll('_', ' ')} ${author.principal_id}${author.delegation?.length ? ' (delegated)' : ''}`;
</script>

<div class="feedback" data-feedback>
  <span class="label">Your feedback</span>
  {#if page?.state === 'denied' || page?.state === 'error'}
    <p class="note" role="status">Feedback on this finding could not be read: {page.problem.title} <span class="mono">{page.problem.code}</span></p>
  {:else if page?.state === 'populated'}
    {#if mine && !editing}
      <div class="saved" tabindex="-1" bind:this={saved} role="status" data-feedback-saved>
        <p><b data-feedback-assessment={mine.assessment}>{ASSESSMENTS[mine.assessment]}</b> <span class="small muted">· revision {mine.revision} · saved {mine.updated_at}</span></p>
        {#if mine.note}<p class="prose" data-feedback-note>{mine.note}</p>{:else}<p class="small muted">No note.</p>{/if}
        <p class="small muted">For <span class="mono" data-feedback-target>{exact}</span>.</p>
      </div>
      {#if !readonly}<button type="button" class="link" onclick={change}>Change feedback</button>{/if}
    {/if}
    {#if form}
      <form onsubmit={submit} novalidate data-feedback-form>
        <fieldset aria-describedby={error ? `${id}-error` : undefined}>
          <legend class="small">Is this finding right? <span class="muted">Required.</span></legend>
          <div class="choices">
            {#each Object.entries(ASSESSMENTS) as [value, word], index (value)}
              {#if index === 0}
                <label><input type="radio" name={id} {value} bind:group={choice} bind:this={first} disabled={busy} />{word}</label>
              {:else}
                <label><input type="radio" name={id} {value} bind:group={choice} disabled={busy} />{word}</label>
              {/if}
            {/each}
          </div>
        </fieldset>
        {#if error}<p class="error small" id="{id}-error" role="alert"><span aria-hidden="true">✕</span> {error}</p>{/if}
        <label class="small muted">Note (optional)
          <textarea rows="2" bind:value={note} disabled={busy} aria-invalid={long ? 'true' : undefined}></textarea>
        </label>
        {#if long}<p class="error small" role="alert"><span aria-hidden="true">✕</span> The note is {length} characters; the server keeps at most {NOTE}.</p>{/if}
        <div class="row">
          <button type="submit" class="primary" disabled={busy} aria-busy={busy ? 'true' : undefined}>{busy ? 'Submitting feedback…' : 'Submit feedback'}</button>
          {#if editing}<button type="button" class="link" disabled={busy} onclick={() => (editing = false)}>Keep saved feedback</button>{/if}
        </div>
        <p class="small muted">Stays in Wyrd: it is not posted to GitHub and does not change this report, its verdict or its delivery.</p>
      </form>
    {:else if !mine}
      <p class="note" data-feedback-readonly>No feedback of yours on this finding. You can read feedback here; saving it needs executions:write on this execution's Repository or Service.</p>
    {/if}
    {#if readonly && mine}<p class="note small" data-feedback-readonly>Read only: saving feedback needs executions:write on this execution's Repository or Service.</p>{/if}
    <ActionNote state={act} />
    {#if read?.others.length}
      <div class="others" data-feedback-others>
        <span class="label">Other reviewers · {read.others.length}{read.next_cursor ? '+' : ''}</span>
        <ul>
          {#each read.others as each (`${each.author.principal_kind}/${each.author.principal_id}`)}
            <li><b>{ASSESSMENTS[each.assessment]}</b> <span class="small muted mono">{who(each.author)} · revision {each.revision}</span>{#if each.note}<p class="prose">{each.note}</p>{/if}</li>
          {/each}
        </ul>
        {#if read.next_cursor}
          {@const cursor = read.next_cursor}
          <button type="button" class="link" disabled={!onaction || actions['execution.page']?.state === 'pending'} onclick={() => onaction?.({ name: 'execution.page', input: { feedback: cursor } })}>Next page of other reviewers</button>
        {/if}
      </div>
    {/if}
  {/if}
</div>

<style>
  .feedback,
  form,
  .saved {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .feedback {
    border-top: 1px solid var(--border-soft);
    padding-top: 10px;
  }
  p,
  ul,
  fieldset {
    margin: 0;
  }
  fieldset {
    border: 0;
    padding: 0;
  }
  ul {
    padding-left: 18px;
  }
  .label {
    color: var(--muted);
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }
  .choices,
  .row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 14px;
    font-size: 13px;
  }
  .choices label {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  textarea {
    display: block;
    width: 100%;
    min-height: 52px;
    margin-top: 4px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 6px 8px;
    background: var(--surface);
    color: var(--text);
    font: 13px var(--font-sans);
  }
  .saved:focus-visible,
  input:focus-visible,
  textarea:focus-visible,
  button:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: 2px;
  }
  button {
    height: 28px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 0 10px;
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-sans);
    cursor: pointer;
  }
  button.primary {
    border-color: var(--declare);
    background: var(--declare);
    color: var(--declare-ink);
  }
  button.link {
    align-self: flex-start;
    height: auto;
    border: 0;
    padding: 0;
    background: none;
    color: var(--declare);
    text-decoration: underline;
  }
  button:disabled {
    cursor: not-allowed;
    opacity: 0.6;
  }
  .error {
    color: var(--danger);
  }
  .note,
  .prose {
    font-size: 13px;
  }
  .note {
    color: var(--muted);
  }
  .small {
    font-size: 12px;
  }
  .muted {
    color: var(--muted);
  }
  .mono {
    font-family: var(--font-mono);
    overflow-wrap: anywhere;
  }
</style>
