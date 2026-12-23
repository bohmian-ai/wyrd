<script>
  import { tick } from 'svelte';
  import { ui, admin, feedback, giveFeedback, ASSESSMENTS } from './store.svelte.js';

  // Structured feedback on one exact finding: one assessment, an optional note. Simulated and session-only; it is
  // review of the finding, not a comment thread, and it never changes the report, verdict or GitHub delivery.
  let { target } = $props();
  const id = $derived(`fb-${target.replace(/[^a-z0-9]+/gi, '-')}`);
  const saved = $derived(feedback[target]);
  const busy = $derived(ui.busy === `feedback:${target}`);
  let editing = $state(false);
  let choice = $state('');
  let note = $state('');
  let error = $state('');
  const radios = [];
  let ack = $state();

  async function change() {
    choice = saved.assessment; note = saved.note ?? ''; error = ''; editing = true;
    await tick();
    radios.find((r) => r?.checked)?.focus();
  }
  async function submit(e) {
    e.preventDefault();
    if (!choice) { error = 'Choose an assessment before submitting.'; radios[0].focus(); return; }
    error = '';
    if (!(await giveFeedback(target, choice, note))) return;
    editing = false;
    await tick();
    ack?.focus();
  }
</script>

<div class="ffield" data-testid="feedback">
  <div class="fb-head"><span class="h">Your feedback</span><span class="tag">preview · simulated · this session only</span></div>
  {#if saved && !editing}
    <div class="fb-saved" tabindex="-1" bind:this={ack} role="status" data-testid="feedback-saved">
      <p><span class="badge c-ok"><span aria-hidden="true">✓</span>saved (simulated)</span> <b data-testid="feedback-assessment">{ASSESSMENTS[saved.assessment]}</b> <span class="small muted">· {saved.by} · {saved.at}</span></p>
      {#if saved.note}<p class="prose fb-note" data-testid="feedback-note-text">{saved.note}</p>{:else}<p class="small muted">No note.</p>{/if}
      <p class="small muted">For <span class="mono" data-testid="feedback-target">{target}</span>. Kept in this page only: not sent to a server or to GitHub, and gone on reload.</p>
    </div>
    {#if admin()}<button class="linkbtn small fb-change" data-testid="feedback-change" onclick={change}>Change feedback</button>{/if}
  {:else if admin()}
    <form class="fb" onsubmit={submit} novalidate data-testid="feedback-form">
      <fieldset class="fb-choices" aria-describedby={error ? `${id}-err` : undefined}>
        <legend class="small">Is this finding right? <span class="muted">Required.</span></legend>
        <div class="segs">
          {#each Object.entries(ASSESSMENTS) as [value, word], k (value)}
            <label class="seg fb-choice"><input type="radio" name={id} {value} bind:group={choice} bind:this={radios[k]} disabled={busy} data-choice={value}>{word}</label>
          {/each}
        </div>
      </fieldset>
      {#if error}<p class="fb-err small" id="{id}-err" role="alert" data-testid="feedback-error"><span aria-hidden="true">✕</span> {error}</p>{/if}
      <label class="field small muted">Note (optional)
        <textarea rows="2" maxlength="2000" bind:value={note} disabled={busy} data-testid="feedback-note"></textarea>
      </label>
      <div class="xactions">
        <button class="btn btn-primary btn-sm" type="submit" disabled={busy} data-testid="feedback-submit">Submit feedback</button>
        {#if editing}<button class="btn btn-sm" type="button" disabled={busy} onclick={() => (editing = false)}>Keep saved feedback</button>{/if}
        {#if busy}<span class="small muted" role="status">Saving (simulated)…</span>{/if}
      </div>
      <p class="small muted">Stays in Wyrd: it is not posted to GitHub and does not change this report, its verdict or its delivery.</p>
    </form>
  {:else}
    <p class="note" data-testid="feedback-readonly">No feedback on this finding in this session. The preview Viewer role is read-only here; who may give finding feedback in the product is not decided by this preview.</p>
  {/if}
  {#if saved && !admin()}<p class="note small" data-testid="feedback-readonly">Read only: the preview Viewer role cannot change this feedback.</p>{/if}
</div>
