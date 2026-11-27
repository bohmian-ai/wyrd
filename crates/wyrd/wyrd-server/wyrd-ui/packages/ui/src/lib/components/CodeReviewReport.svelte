<!--
  The code review report the server selected from one completed execution's
  retained step outputs, read as review content: summary, per-severity counts
  and coverage, then expandable findings with their explanation, retained
  source excerpts, remediation, unapplied suggestion and how GitHub delivery
  prepares them. Which output is the report, where each anchor's lines are
  retained and how a finding is placed on GitHub are the server's inspection;
  this view only slices the referenced text. Severity describes a finding and
  is never the verdict.
-->
<script lang="ts">
  import type { CardTypes } from 'wyrd-ai';
  import type { ActionProps } from '../contract.js';
  import type { Part } from '../execution.js';
  import { languageOfPath, LANGUAGES, type GutterLine } from '../highlight.js';
  import Code from './Code.svelte';
  import FindingFeedback from './FindingFeedback.svelte';

  interface Props extends ActionProps {
    /** The execution's completed details, with the server's review inspection. */
    details: CardTypes.VerificationDetails;
    /** The finding open in the report. */
    finding?: string;
    /** Feedback on the open finding. */
    feedback?: Part<CardTypes.FindingFeedbackPage>;
    /** Open a finding (or none), or a step's completed value that returns to `finding`. */
    onselect: (next: { node: string; finding?: string }) => void;
  }

  let { details, finding, feedback, actions = {}, onaction, onselect }: Props = $props();

  const SEVERITY: Record<CardTypes.Severity, string> = { critical: '■', high: '▲', medium: '◆', low: '○' };
  /** Why an anchor's lines are not in retained source, for a reader. */
  const REFUSED: Record<CardTypes.AnchorProblemReason, string> = {
    anchor_commit_mismatch: 'the anchor names another commit than the reviewed source',
    anchor_path_unknown: 'no such file in the retained change',
    anchor_source_unavailable: "the file's source is not retained",
    anchor_out_of_range: 'the lines are beyond the retained text'
  };
  /** The most characters of the raw report drawn. */
  const RAW = 65_536;

  const review = $derived(details.review ?? undefined);
  const steps = $derived(details.outcome.steps);
  const where = (source: CardTypes.ReportSource) => (source.item == null ? `steps.${source.step}.output` : `steps.${source.step}.output[${source.item}]`);
  const output = (source: CardTypes.ReportSource): unknown => {
    const value = steps.find((each) => each.id === source.step)?.output;
    return source.item == null ? value : Array.isArray(value) ? value[source.item] : undefined;
  };
  const report = $derived(review?.state === 'selected' ? (output(review.source) as CardTypes.CodeReviewReport | undefined) : undefined);
  const placed = $derived(review?.state === 'selected' ? new Map(review.findings.map((each) => [each.id, each])) : new Map<string, CardTypes.FindingInspection>());
  const missing = $derived(!!report && !!finding && !report.findings.some((each) => each.id === finding));
  const counts = $derived(report ? (Object.keys(SEVERITY) as CardTypes.Severity[]).map((severity) => [severity, report.findings.filter((each) => each.severity === severity).length] as const) : []);
  const range = (anchor: CardTypes.SourceAnchor) => (anchor.start_line === anchor.end_line ? `${anchor.start_line}` : `${anchor.start_line}–${anchor.end_line}`);
  const short = (sha: string) => sha.slice(0, 7);

  /** The string at RFC 6901 `pointer` in `value`, else undefined. */
  function at(value: unknown, pointer: string): string | undefined {
    let here = value;
    for (const raw of pointer.split('/').slice(1)) {
      const key = raw.replaceAll('~1', '/').replaceAll('~0', '~');
      here = here !== null && typeof here === 'object' ? (here as Record<string, unknown>)[key] : undefined;
    }
    return typeof here === 'string' ? here : undefined;
  }

  /**
   * The excerpt of `anchor` the server places in retained source: its lines
   * and two either side, cut from the referenced text. A refusal is kept as
   * the server recorded it and never moved to another line.
   */
  function excerpt(found: CardTypes.FindingInspection | undefined, role: CardTypes.AnchorRole, index: number, anchor: CardTypes.SourceAnchor) {
    const source = found?.anchors.find((each) => each.role === role && each.index === index)?.source;
    if (!source) return { why: 'The server did not place this anchor in retained source.' };
    if (source.state === 'refused') return { why: `No excerpt: ${REFUSED[source.reason]} (${source.reason}). The anchor is kept exactly as recorded.` };
    const text = at(steps.find((each) => each.id === source.step)?.output, source.pointer);
    if (text === undefined) return { why: 'No excerpt: the retained source text is not in these completed details.' };
    const all = text.replace(/\n$/, '').split('\n');
    const last = source.first_line + all.length - 1;
    const from = Math.max(source.first_line, anchor.start_line - 2);
    const to = Math.min(last, anchor.end_line + 2);
    const lines = all.slice(from - source.first_line, to - source.first_line + 1).map((text, offset) => ({ no: from + offset, text, hit: from + offset >= anchor.start_line && from + offset <= anchor.end_line }));
    return { ref: `steps.${source.step}.output${source.pointer}`, lines, changed: source.changed };
  }
  const joined = (lines: readonly { text: string }[]) => lines.map((each) => each.text).join('\n');
  const gutter = (lines: readonly { no: number; hit: boolean }[]): GutterLine[] => lines.map((each) => ({ no: each.no, mark: each.hit ? 'hit' : undefined }));

  /** Open a finding card in the link; closing the open card clears it. */
  function toggled(id: string, open: boolean) {
    if (open && finding !== id) onselect({ node: 'report', finding: id });
    else if (!open && finding === id) onselect({ node: 'report' });
  }
  const raw = (value: unknown) => {
    const text = JSON.stringify(value, null, 2) ?? 'null';
    return text.length > RAW ? `${text.slice(0, RAW)}\n…` : text;
  };
</script>

{#snippet anchorBlock(found: CardTypes.FindingInspection | undefined, role: CardTypes.AnchorRole, index: number, anchor: CardTypes.SourceAnchor)}
  {@const cut = excerpt(found, role, index, anchor)}
  <div class="anchor" data-anchor="{role}:{anchor.path}:{anchor.start_line}">
    <div class="anchor-head">
      <span class="mono">{anchor.path}:{range(anchor)}</span><span class="small muted mono">@ {short(anchor.commit)}</span>
      {#if cut.lines}<span class="tag" data-anchor-placement={cut.changed ? 'changed' : 'context'}>{cut.changed ? 'changed line' : 'context'}</span><span class="tag" data-language-label>{LANGUAGES[languageOfPath(anchor.path)]}</span><span class="small muted mono push" title="Retained text this excerpt is cut from">{cut.ref}</span>{/if}
    </div>
    {#if cut.lines}
      <Code text={joined(cut.lines)} language={languageOfPath(anchor.path)} gutter={gutter(cut.lines)} label="Retained source of {anchor.path}" />
    {:else}
      <p class="note small" data-no-excerpt>{cut.why}</p>
    {/if}
  </div>
{/snippet}

<!-- The host's panel titles the report; this names its source. -->
<div class="report" data-report>
  {#if review?.state === 'selected' || review?.state === 'invalid'}
    {@const step = review.source.step}
    <div class="head">
      <span class="small muted mono">{where(review.source)} · code_review v1</span>
      <button type="button" class="tool push" onclick={() => onselect({ node: `step:${step}`, finding })}>Producer step · {step}</button>
    </div>
  {/if}

  {#if !review}
    <p class="note" data-report-state="none">The server returned no review inspection for these completed details, so no report is shown. The verdict and GitHub delivery are recorded separately.</p>
  {:else if review.state === 'unavailable'}
    <p class="note" data-report-state="unavailable">The report cannot be inspected now ({review.reason.replaceAll('_', ' ')}). Every other completed fact stays readable, and the verdict is unchanged.</p>
  {:else if review.state === 'no_retained_envelope'}
    <p class="note" data-report-state="no_retained_envelope">No retained step value of this execution is a code_review report. Capture may have omitted one, so this is not proof that no report was written.</p>
  {:else if review.state === 'invalid'}
    <div class="note" data-report-state="invalid">
      <p>The value at <b class="mono">{where(review.source)}</b> is a code_review envelope but not a usable report: <b class="mono">{review.reason}</b>. {review.message} It is not shown as a report.</p>
    </div>
  {:else if review.state === 'ambiguous'}
    <div class="note" data-report-state="ambiguous">
      <p>{review.candidates} step values are code_review envelopes, so none is chosen as the report. Wyrd does not guess between them.</p>
      <div class="cites">{#each review.sources as source (where(source))}<button type="button" class="tool" onclick={() => onselect({ node: `step:${source.step}` })}>{where(source)}</button>{/each}</div>
    </div>
  {:else if !report}
    <p class="note" data-report-state="uncaptured">No report can be shown: no captured value is available at <b class="mono">{where(review.source)}</b>. The verdict and GitHub delivery are recorded separately.</p>
  {:else}
    <div class="summary" data-report-summary>
      <p class="prose">{report.summary}</p>
      <div class="metrics">
        {#each counts as [severity, count] (severity)}<span class="metric" data-count={severity}><b>{count}</b><span class="badge sev" data-severity={severity}><span aria-hidden="true">{SEVERITY[severity]}</span>{severity}</span></span>{/each}
        <span class="metric"><b>{report.findings.length}</b><span>findings</span></span>
        <span class="metric" data-coverage={report.coverage.complete ? 'complete' : 'incomplete'}><b>{report.coverage.complete ? '■' : '!'}</b><span>{report.coverage.complete ? 'complete coverage' : 'incomplete coverage'}</span></span>
      </div>
      {#if report.coverage.limitations.length}
        <div><span class="label">Limitations</span><ul>{#each report.coverage.limitations as limitation, index (index)}<li>{limitation}</li>{/each}</ul></div>
      {:else}<p class="small muted">No coverage limitations recorded.</p>{/if}
    </div>
    <p class="note small">These findings are what this execution's GitHub COMMENT review is written from. Severity describes a finding; the verdict comes from the authored requirement.</p>

    {#if missing}<p class="banner warn" role="status" data-finding-missing>Finding {finding} is not in this report. No other finding was opened in its place.</p>{/if}

    {#if !report.findings.length}
      <p class="note" data-no-findings><b>No findings in this report.</b> {report.coverage.complete ? 'Coverage is complete. An empty report is review content, not a verdict.' : 'Coverage is incomplete, so this is not a clean review.'}</p>
    {:else}
      <div class="findings">
        {#each report.findings as each (each.id)}
          {@const found = placed.get(each.id)}
          <details class="finding" data-finding={each.id} data-severity={each.severity} open={each.id === finding} ontoggle={(event) => toggled(each.id, event.currentTarget.open)}>
            <summary>
              <span class="badge sev" data-severity={each.severity}><span aria-hidden="true">{SEVERITY[each.severity]}</span>{each.severity}</span>
              <span class="mono small muted">{each.id}</span>
              <span class="title">{each.title}</span>
              {#if each.locations[0]}<span class="mono small">{each.locations[0].path}:{range(each.locations[0])}</span>{/if}
              <span class="tag">confidence <b>{each.confidence}</b></span>
            </summary>
            <div class="field"><span class="label">Explanation</span><p class="prose">{each.explanation}</p></div>
            <div class="field"><span class="label">Locations · {each.locations.length}</span>
              {#each each.locations as anchor, index (index)}{@render anchorBlock(found, 'location', index, anchor)}{:else}<p class="small muted">No source location.</p>{/each}</div>
            <div class="field"><span class="label">Evidence · {each.evidence.length}</span>
              {#each each.evidence as anchor, index (index)}{@render anchorBlock(found, 'evidence', index, anchor)}{:else}<p class="small muted">No supporting source cited.</p>{/each}</div>
            <div class="field"><span class="label">Remediation</span>
              {#if each.remediation}
                <p class="prose">{each.remediation.explanation}</p>
                {#if each.remediation.suggested_edit}
                  {@const edit = each.remediation.suggested_edit}
                  {@const current = excerpt(found, 'suggested_edit', 0, edit.location)}
                  {@const language = languageOfPath(edit.location.path)}
                  <details class="fix" data-suggestion>
                    <summary><span class="tag">Unapplied suggestion</span> replaces <span class="mono">{edit.location.path}:{range(edit.location)}</span> @ <span class="mono">{short(edit.location.commit)}</span> <span class="tag" data-language-label>{LANGUAGES[language]}</span></summary>
                    <div class="fix-grid">
                      <div><span class="label">Current lines · retained source</span>
                        {#if current.lines}{@const hit = current.lines.filter((line) => line.hit)}<Code text={joined(hit)} {language} gutter={hit.map((line) => ({ no: line.no, mark: 'del' }))} label="Current lines" />{:else}<p class="note small">{current.why}</p>{/if}</div>
                      <div><span class="label">Suggested replacement</span><Code text={edit.replacement} {language} gutter={edit.replacement.split('\n').map(() => ({ no: '+', mark: 'add' }))} label="Suggested replacement" /></div>
                    </div>
                    <p class="small muted">Not applied. Wyrd never edits source; GitHub may offer it as a suggestion in the COMMENT review.</p>
                  </details>
                {:else}<p class="small muted">No suggested replacement.</p>{/if}
              {:else}<p class="small muted">The report offers no remediation for this finding.</p>{/if}
            </div>
            <div class="field" data-on-github={found?.comment.placement}><span class="label">In the GitHub review</span>
              <p class="small">
                {#if !found}The server did not place this finding.
                {:else if found.comment.placement === 'refused'}Check summary only, with <span class="mono">{found.comment.reason}</span>: {REFUSED[found.comment.reason]}. It is not moved to another line.
                {:else if found.comment.placement === 'inline'}Inline comment on <span class="mono">{each.locations[0]?.path}:{each.locations[0] ? range(each.locations[0]) : ''}</span>{found.comment.suggestion ? ', with the suggested replacement as a GitHub suggestion' : ''}, and a line in the Check summary.
                {:else}Check summary only: the location is outside the head-side diff.{/if}
                <span class="muted">What delivery writes from this finding, not a per-comment receipt; GitHub delivery above records the outcome for the whole execution.</span>
              </p>
            </div>
            {#if each.id === finding && review.state === 'selected'}
              <div class="field"><FindingFeedback execution_id={details.execution_id} target={{ step: review.source.step, ...(review.source.item == null ? {} : { item: review.source.item }), finding: each.id }} page={feedback} {actions} {onaction} /></div>
            {/if}
          </details>
        {/each}
      </div>
    {/if}
    <details class="finding" data-raw>
      <summary><span class="title">Raw report value</span><span class="tag mono">{where(review.source)}</span></summary>
      <Code text={raw(report)} language="json" label="Raw report value" />
    </details>
  {/if}
</div>

<style>
  .report {
    display: flex;
    flex-direction: column;
    gap: 12px;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .head {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 8px 12px;
  }
  p,
  ul {
    margin: 0;
  }
  ul {
    padding-left: 18px;
    font-size: 13px;
  }
  .push {
    margin-left: auto;
  }
  .summary,
  .field,
  .anchor {
    display: flex;
    flex-direction: column;
    gap: 6px;
    min-width: 0;
  }
  .metrics {
    display: flex;
    flex-wrap: wrap;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--bg);
  }
  .metric {
    display: flex;
    flex-direction: column;
    gap: 1px;
    padding: 6px 14px;
    border-right: 1px solid var(--border-soft);
    font: 11px var(--font-mono);
    color: var(--muted);
  }
  .metric:last-child {
    border-right: 0;
  }
  .metric b {
    font: 18px var(--font-mono);
    color: var(--text);
    font-weight: 400;
  }
  .metric .badge {
    align-self: flex-start;
  }
  .label {
    color: var(--muted);
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }
  .badge.sev {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 0 6px;
    border: 2px solid var(--sev);
    border-radius: var(--r);
    background: var(--surface);
    color: var(--sev);
    font-size: 11px;
    font-weight: 600;
    line-height: 18px;
  }
  [data-severity='critical'] {
    --sev: var(--sev-critical);
  }
  [data-severity='high'] {
    --sev: var(--sev-high);
  }
  [data-severity='medium'] {
    --sev: var(--sev-medium);
  }
  [data-severity='low'] {
    --sev: var(--sev-low);
  }
  .findings {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .finding {
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
  }
  .finding > summary {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 10px;
    padding: 8px 12px;
    cursor: pointer;
  }
  .finding > summary:hover {
    background: var(--surface-hover);
  }
  .finding > summary:focus-visible,
  .fix > summary:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: -2px;
  }
  .finding[open] > summary {
    border-bottom: 1px solid var(--border-soft);
  }
  .finding > :not(summary) {
    margin: 10px 12px;
  }
  .title {
    font-weight: 600;
  }
  .anchor-head {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 10px;
    font-size: 12px;
  }
  .fix > summary {
    cursor: pointer;
    font-size: 12px;
  }
  .fix-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
    gap: 10px;
    margin-top: 8px;
  }
  .cites {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 6px;
  }
  .prose,
  .note {
    font-size: 13px;
  }
  .note {
    max-width: 80ch;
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
  }
  .tag {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    border: 1px dashed var(--border);
    border-radius: var(--r);
    padding: 0 6px;
    color: var(--muted);
    font: 11px/17px var(--font-mono);
    white-space: nowrap;
  }
  .tag b {
    color: var(--text);
    font-weight: 400;
  }
  .banner {
    border: 1px solid var(--border);
    border-left: 2px solid var(--warn);
    border-radius: var(--r);
    padding: 8px 12px;
    background: var(--surface);
    font-size: 13px;
  }
  .tool {
    height: 28px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 0 10px;
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-sans);
    cursor: pointer;
  }
  .tool:hover {
    background: var(--surface-hover);
  }
</style>
