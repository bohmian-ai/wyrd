<script>
  import { DETAILS_NOTE, SEVERITY, DELIVERY, DELIVERY_REASON, ANCHOR_REASON, resolveAnchor, textAt, githubPlacement } from './codereview.js';
  import { instKey } from './data.js';
  import { ui, current, reportOf, detailsOf, jump, sync, pullHref, feedbackKey } from './store.svelte.js';
  import FindingFeedback from './FindingFeedback.svelte';
  import Code from './Code.svelte';
  import { LANG_NAME, langOfPath } from './highlight.js';
  import { CONN } from './catalog.js';

  // The code review report of the current execution, read as review content. Finding cards follow the ordinary
  // code-review convention: a scannable header (severity, title, location) that expands to explanation, source
  // evidence and remediation. The verdict stays in the page header; delivery has its own section.
  const x = $derived(current().exec);
  const def = $derived(current().def);
  const sel = $derived(reportOf(x));
  const details = $derived(detailsOf(x));
  const report = $derived(sel.kind === 'one' ? sel.report : null);
  const settled = $derived(!['pending', 'running'].includes(x.status));
  const missingFinding = $derived(report && ui.finding && !report.findings.some((f) => f.id === ui.finding));
  const counts = $derived(report ? Object.keys(SEVERITY).map((s) => [s, report.findings.filter((f) => f.severity === s).length]) : []);
  const consensus = $derived(x.steps.consensus?.value?.state === 'captured' ? x.steps.consensus.value.content : null);
  const short = (sha) => sha.slice(0, 7);
  const where = (s) => (s.item == null ? `steps.${s.step}.output` : `steps.${s.step}.output[${s.item}]`);
  const range = (a) => (a.start_line === a.end_line ? `${a.start_line}` : `${a.start_line}–${a.end_line}`);

  /** Opens a finding card and records it in the link; closing the selected card clears it. */
  function toggled(id, open) {
    if (open && ui.finding !== id) { ui.finding = id; sync(); }
    else if (!open && ui.finding === id) { ui.finding = ''; sync(); }
  }
  /**
   * The excerpt for an anchor. Whether and where it lands is the server's resolution (simulated in codereview.js);
   * the UI only slices the referenced retained text to the anchored lines and two lines either side.
   */
  function excerpt(a) {
    const r = resolveAnchor(x, a);
    if (r.problem) return { why: `No excerpt: ${ANCHOR_REASON[r.problem]} (${r.problem}). The anchor is kept exactly as recorded.` };
    const lines = textAt(x, r.pointer).replace(/\n$/, '').split('\n');
    const from = Math.max(r.first, a.start_line - 2), to = Math.min(r.last, a.end_line + 2);
    return { ref: `steps.pr.output${r.pointer}`, placement: r.placement,
      lines: lines.slice(from - r.first, to - r.first + 1).map((text, k) => ({ n: from + k, text, hit: from + k >= a.start_line && from + k <= a.end_line })) };
  }
  const settledInst = (item) => instKey(x.steps.sweep.inst.filter((i) => i.item === item).at(-1));
  const openValue = (step, opts = {}) => jump(`step:${step}`, { tab: 'value', ...opts });
  // Code block inputs for excerpt lines: the exact text and a gutter of line numbers and marks.
  // ponytail: an excerpt is tokenized from its first shown line, so a construct opened above the cut (a docstring)
  // can colour wrongly; tokenizing the whole retained text and slicing fixes it if a sample needs it.
  const joined = (lines) => lines.map((l) => l.text).join('\n');
  const gutter = (lines, mark) => lines.map((l) => ({ no: l.n, cls: mark(l) }));
</script>

{#snippet anchor(a, kind)}
  {@const e = excerpt(a)}
  <div class="anchor" data-anchor="{kind}:{a.path}:{a.start_line}">
    <div class="anchor-head"><span class="loc-tag mono">{a.path}:{range(a)}</span><span class="small muted mono">@ {short(a.commit)}</span>
      {#if e.lines}<span class="tag">{e.placement}</span><span class="tag" data-lang-label>{LANG_NAME[langOfPath(a.path)]}</span><span class="small muted mono push" title="Retained extraction text this excerpt is sliced from">{e.ref}</span>{/if}</div>
    {#if e.lines}
      <Code class="excerpt" code={joined(e.lines)} lang={langOfPath(a.path)} gutter={gutter(e.lines, (l) => (l.hit ? 'hit' : ''))} aria-label="Retained source excerpt of {a.path}" />
    {:else}<p class="note small" data-testid="no-excerpt">{e.why}</p>{/if}
  </div>
{/snippet}

{#snippet stateNote(text, testid)}<p class="note box" data-testid={testid} role="status">{text}</p>{/snippet}

<div class="insp-head">
  <span class="gn-id" data-testid="insp-title">Code review report</span><span class="tag">sample data</span>
  {#if report || sel.kind === 'invalid'}<span class="small muted mono">{where(sel.source)} · code_review v1</span>{/if}
  {#if sel.source}<span class="right"><button class="btn btn-sm" data-testid="producer" onclick={() => openValue(sel.source.step)}>Producer step · {sel.source.step}</button></span>{/if}
</div>

<div class="rgrid">
  <div class="rmain">
    {#if !settled}
      {@render stateNote('This execution has not settled. A report is selected from settled step results, so none is shown yet.', 'report-state')}
    {:else if details !== 'allowed'}
      {@render stateNote(DETAILS_NOTE[details], `details-${details}`)}
    {:else if sel.kind === 'none'}
      {@render stateNote('No readable step value of this execution is a code_review report. This describes the retained record; it is not proof that no report was written.', 'report-none')}
    {:else if sel.kind === 'uncaptured'}
      <p class="note box" data-testid="report-uncaptured">No report can be shown: no captured value is available for step <b class="mono">{sel.steps.join(', ')}</b>. The completed record does not say why; that does not mean the step returned nothing. The verdict and GitHub delivery are recorded separately.</p>
    {:else if sel.kind === 'invalid'}
      <div class="note box" data-testid="report-invalid">
        <p class="prose">The value at <b class="mono">{where(sel.source)}</b> is a code_review envelope but not a usable report: <b class="mono">{sel.problem.reason}</b>{#if sel.problem.finding}{' '}in finding {sel.problem.finding}{/if}{#if sel.problem.detail}{' '}({sel.problem.detail}){/if}. It is not shown as a report.</p>
        <button class="linkbtn small" onclick={() => openValue(sel.source.step)}>Read the raw value</button>
      </div>
    {:else if sel.kind === 'ambiguous'}
      <div class="note box" data-testid="report-ambiguous">
        <p class="prose">{sel.sources.length} step values are code_review envelopes, so none is chosen as the report. Wyrd does not guess between them.</p>
        <div class="finals">{#each sel.sources as s (where(s))}<button class="cite" data-source={s.step} onclick={() => openValue(s.step)}>{where(s)}</button>{/each}</div>
      </div>
    {:else}
      <section class="rsec" aria-label="Summary and coverage" data-testid="report-summary">
        <p class="prose">{report.summary}</p>
        <div class="metrics" data-testid="metrics">
          {#each counts as [s, n] (s)}<span class="metric" data-count={s}><b>{n}</b><span class="badge {SEVERITY[s][2]}"><span aria-hidden="true">{SEVERITY[s][0]}</span>{s}</span></span>{/each}
          <span class="metric"><b>{report.findings.length}</b><span>findings</span></span>
          <span class="metric" data-testid="coverage"><b class={report.coverage.complete ? 'c-text' : 'c-warn'}>{report.coverage.complete ? '■' : '!'}</b><span>{report.coverage.complete ? 'complete coverage' : 'incomplete coverage'}</span></span>
        </div>
        {#if report.coverage.limitations.length}
          <div data-testid="limitations"><span class="h">Limitations</span>
            <ul class="lims">{#each report.coverage.limitations as l, k (k)}<li>{l}</li>{/each}</ul></div>
        {:else}<p class="small muted">No coverage limitations recorded.</p>{/if}
      </section>
      <p class="note small" data-testid="feeds-github">These findings are what this execution's GitHub <b>COMMENT review</b> is written from. A finding anchored on a changed line of the head-side diff becomes an inline PR comment, its suggestion applicable on GitHub; other findings stay in the Check summary, and an anchor that does not resolve is named there. Severity describes a finding; the verdict comes from the authored requirement.</p>

      {#if missingFinding}<p class="banner warn" role="status" data-testid="finding-missing">Finding {ui.finding} is not in this report. No other finding was opened in its place.</p>{/if}

      {#if !report.findings.length}
        <div class="nofind" data-testid="no-findings">
          <b>No findings in this report.</b>
          <span class="small muted">{report.coverage.complete ? 'Coverage is complete. An empty report is review content, not a verdict.' : 'Coverage is incomplete, so this is not a clean review.'}</span>
        </div>
      {:else}
        <div class="fcards" data-testid="findings">
          {#each report.findings as f (f.id)}
            {@const sv = SEVERITY[f.severity]}
            {@const gh = githubPlacement(x, f)}
            <details class="fcard" data-finding={f.id} data-sev={f.severity} open={f.id === ui.finding} ontoggle={(e) => toggled(f.id, e.currentTarget.open)}>
              <summary>
                <span class="badge {sv[2]}"><span aria-hidden="true">{sv[0]}</span>{sv[1]}</span>
                <span class="mono small muted">{f.id}</span>
                <span class="ftitle">{f.title}</span>
                {#if f.locations[0]}<span class="loc-tag mono">{f.locations[0].path}:{range(f.locations[0])}</span>{/if}
                <span class="tag">confidence <b>{f.confidence}</b></span>
                <span class="chev" aria-hidden="true">▾</span>
              </summary>
              <div class="ffield"><span class="h">Explanation</span><p class="prose">{f.explanation}</p></div>
              <div class="ffield"><span class="h">Locations · {f.locations.length}</span>
                {#each f.locations as a, k (k)}{@render anchor(a, 'loc')}{:else}<p class="small muted">No source location.</p>{/each}</div>
              <div class="ffield"><span class="h">Evidence · {f.evidence.length}</span>
                {#each f.evidence as a, k (k)}{@render anchor(a, 'ev')}{:else}<p class="small muted">No supporting source cited.</p>{/each}</div>
              <div class="ffield"><span class="h">Remediation</span>
                {#if f.remediation}
                  <p class="prose">{f.remediation.explanation}</p>
                  {#if f.remediation.suggested_edit}
                    {@const ed = f.remediation.suggested_edit}
                    {@const cur = excerpt(ed.location)}
                    <details class="fix" data-testid="suggestion">
                      <summary><span class="tag">Unapplied suggestion</span> replaces <span class="mono">{ed.location.path}:{range(ed.location)}</span> @ <span class="mono">{short(ed.location.commit)}</span> <span class="tag" data-lang-label>{LANG_NAME[langOfPath(ed.location.path)]}</span></summary>
                      <div class="fix-grid">
                        <div><span class="h">Current lines · retained source</span>
                          {#if cur.lines}{@const hit = cur.lines.filter((l) => l.hit)}<Code class="excerpt" code={joined(hit)} lang={langOfPath(ed.location.path)} gutter={gutter(hit, () => 'del')} data-testid="current" />{:else}<p class="note small">{cur.why}</p>{/if}</div>
                        <div><span class="h">Suggested replacement</span><Code class="excerpt" code={ed.replacement} lang={langOfPath(ed.location.path)} gutter={ed.replacement.split('\n').map(() => ({ no: '+', cls: 'add' }))} data-testid="replacement" /></div>
                      </div>
                      <p class="small muted">Not applied. Wyrd never edits source; GitHub may offer it as a suggestion in the COMMENT review.</p>
                    </details>
                  {:else}<p class="small muted">No suggested replacement.</p>{/if}
                {:else}<p class="small muted">The report offers no remediation for this finding.</p>{/if}
              </div>
              <div class="ffield" data-testid="on-github"><span class="h">In the GitHub review</span>
                <p class="small" data-github={gh.where}>
                  {#if gh.problem}Check summary only, with <span class="mono">{gh.problem}</span>: {ANCHOR_REASON[gh.problem]}. It is not moved to another line.
                  {:else if gh.where === 'inline'}Inline comment on <span class="mono">{gh.anchor.path}:{range(gh.anchor)}</span>{gh.suggestion ? ', with the suggested replacement as a GitHub suggestion' : ''}, and a line in the Check summary.
                  {:else}Check summary only: the location is outside the head-side diff.{/if}
                  <span class="muted">What delivery writes from this finding; the GitHub delivery card records the outcome for the whole execution.</span></p>
              </div>
              {#if consensus}
                {@const kept = consensus.kept.find((k) => k.finding === f.id)}
                {#if kept}
                  <div class="ffield" data-testid="trail"><span class="h">How the pipeline reached it · retained analysis, not report content</span>
                    <p class="small muted">Candidate {kept.candidate}: found by {kept.sweeps.length} of 8 sweeps, upheld by the critic, kept by consensus (at least 3 distinct sweeps). This Verifier's authored policy.</p>
                    <div class="finals">
                      {#each kept.sweeps as k (k)}<button class="cite" data-sweep={k} onclick={() => openValue('sweep', { inst: settledInst(k), ret: f.id })}>sweep item {k}</button>{/each}
                      <button class="cite" data-trail="critic" onclick={() => openValue('critic', { ret: f.id })}>critic</button>
                      <button class="cite" data-trail="consensus" onclick={() => openValue('consensus', { ret: f.id })}>consensus</button>
                    </div>
                  </div>
                {/if}
              {/if}
              <FindingFeedback target={feedbackKey(x, sel.source, f.id)} />
            </details>
          {/each}
        </div>
      {/if}

      {#if consensus?.rejected.length}
        <details class="fcard" data-testid="rejected">
          <summary><span class="ftitle">{consensus.rejected.length} {consensus.rejected.length === 1 ? 'candidate' : 'candidates'} not in the report</span><span class="tag">retained analysis · consensus</span><span class="chev" aria-hidden="true">▾</span></summary>
          <div class="outs-wrap"><table class="outs"><thead><tr><th>Candidate</th><th>Claim</th><th>Sweeps</th><th>Why it was rejected</th></tr></thead>
            <tbody>{#each consensus.rejected as c (c.candidate)}<tr><td><span>{c.candidate}</span></td><td class="cell"><span class="prose">{c.claim}</span></td><td><span>{c.sweeps.join(', ')}</span></td><td class="cell"><span class="prose">{c.reason}</span></td></tr>{/each}</tbody></table></div>
          <p class="small" style="padding: 8px 14px"><button class="linkbtn small" onclick={() => openValue('consensus')}>Open the consensus step value</button></p>
        </details>
      {/if}
      <details class="fcard" data-testid="raw">
        <summary><span class="ftitle">Raw report value</span><span class="tag mono">{where(sel.source)}</span><span class="chev" aria-hidden="true">▾</span></summary>
        <Code code={JSON.stringify(report, null, 2)} lang="json" style="margin: 10px" />
      </details>
    {/if}
  </div>

  <aside class="rside" aria-label="Review context and GitHub delivery">
    <section class="sidecard" data-testid="review-context"><h3 class="h">Reviewed source</h3>
      <dl class="dkv">
        <dt>Pull request</dt><dd><a href={pullHref(x.card, x.pr)}>{x.repo}#{x.pr}</a></dd>
        <dt>Commit</dt><dd data-testid="reviewed-commit">{x.sha ?? x.head}</dd>
        {#if x.set}<dt>Review set</dt><dd><a href={pullHref(x.card, x.pr, x.set)}>{x.set}</a></dd>{/if}
        <dt>Verifier</dt><dd>{def.key}</dd>
      </dl>
    </section>
    {#if x.delivery}
      {@const d = DELIVERY[x.delivery.status]}
      <section class="sidecard" data-testid="delivery"><h3 class="h">GitHub delivery</h3>
        <p><span class="badge {d[2]}" data-delivery={x.delivery.status}><span aria-hidden="true">{d[0]}</span>{d[1]}</span>
          {#if x.delivery.reason}<span class="mono small" data-testid="delivery-reason">{x.delivery.reason}</span>{/if}</p>
        {#if x.delivery.reason}<p class="small">{DELIVERY_REASON[x.delivery.reason]}</p>{/if}
        <p class="small muted">One record for this execution's Check and COMMENT review at <span class="mono">{short(x.sha)}</span>. It never changes the verdict.</p>
        {#if x.delivery.problems.length}
          <ul class="lims small" data-testid="anchor-problems">{#each x.delivery.problems as p (p.finding + p.reason)}<li><b class="mono">{p.finding}</b> · <span class="mono">{p.reason}</span>: {ANCHOR_REASON[p.reason]}. In the Check summary, not inline.</li>{/each}</ul>
        {/if}
        <p class="small muted">No receipt per comment, and GitHub replies or resolutions are not read back.</p>
        <a class="small" href="https://{CONN.host}/{x.repo}/pull/{x.pr}/commits/{x.sha}" target="_blank" rel="noopener noreferrer">{x.repo}#{x.pr} at {short(x.sha)} on GitHub ↗</a>
      </section>
    {/if}
  </aside>
</div>
