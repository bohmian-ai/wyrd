/**
 * React port of `CodeReviewReport.svelte` and `FindingFeedback.svelte`.
 *
 * The code review report the server selected from one completed execution's
 * retained step outputs, read as review content: summary, per-severity counts
 * and coverage, then expandable findings with their explanation, retained
 * source excerpts, remediation, unapplied suggestion and how GitHub delivery
 * prepares them. Which output is the report, where each anchor's lines are
 * retained and how a finding is placed on GitHub are the server's inspection;
 * this view only slices the referenced text. Severity describes a finding and
 * is never the verdict.
 */
import { useEffect, useRef, useState, type FormEvent } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { ActionProps } from 'wyrd-ai-ui/contract';
import type { Part } from 'wyrd-ai-ui/execution';
import { LANGUAGES, languageOfPath, type GutterLine } from 'wyrd-ai-ui/highlight';
import { ActionNote, Code } from './parts';

const FEEDBACK = 'finding.feedback';
const ASSESSMENTS: Record<CardTypes.FindingAssessment, string> = { correct: 'Correct', incorrect: 'Incorrect', not_actionable: 'Not actionable' };
/** The longest note the server keeps. */
const NOTE = 2000;

interface FindingFeedbackProps extends ActionProps {
  execution_id: string;
  target: CardTypes.FindingTarget;
  /** The feedback read of this finding. */
  page?: Part<CardTypes.FindingFeedbackPage>;
}

/**
 * Structured feedback on one exact finding of the selected report: the
 * reader's own current assessment, one required choice and an optional note,
 * and other authors' assessments as the server returns them. Saving is a host
 * action; the server decides who may save, keeps one current assessment per
 * author and refuses a stale change.
 */
function FindingFeedback({ execution_id, target, page, actions = {}, onaction }: FindingFeedbackProps) {
  const read = page?.state === 'populated' ? page.data : undefined;
  const mine = read?.mine ?? undefined;
  const act = actions[FEEDBACK];
  const busy = act?.state === 'pending';
  const readonly = !onaction || act?.state === 'unavailable' || act?.state === 'denied';
  const id = `feedback-${target.step}-${target.item ?? ''}-${target.finding}`.replace(/[^a-z0-9-]+/gi, '-');
  const exact = `${execution_id} · ${target.item == null ? `steps.${target.step}.output` : `steps.${target.step}.output[${target.item}]`} · ${target.finding}`;

  const [editing, setEditing] = useState(false);
  const [choice, setChoice] = useState<CardTypes.FindingAssessment | ''>('');
  const [note, setNote] = useState('');
  const [error, setError] = useState('');
  const first = useRef<HTMLInputElement>(null);
  const saved = useRef<HTMLDivElement>(null);
  const sent = useRef(false);

  const form = !readonly && (!mine || editing);
  // Unicode scalar values, as the server counts them; a native maxlength counts UTF-16 units and would cut astral text short.
  const length = [...note.trim()].length;
  const long = length > NOTE;

  // Only this form's own save answers it: a success closes the form and moves focus to the stored assessment.
  const answer = act?.state;
  useEffect(() => {
    if (!sent.current || answer === undefined || answer === 'pending') return;
    sent.current = false;
    if (answer === 'success') {
      setEditing(false);
      setTimeout(() => saved.current?.focus());
    }
  }, [answer]);

  function change() {
    if (!mine) return;
    setChoice(mine.assessment);
    setNote(mine.note ?? '');
    setError('');
    setEditing(true);
    setTimeout(() => first.current?.focus());
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (busy) return;
    if (!choice) {
      setError('Choose an assessment before submitting.');
      first.current?.focus();
      return;
    }
    if (long) return;
    setError('');
    sent.current = true;
    const trimmed = note.trim();
    onaction?.({ name: FEEDBACK, input: { execution_id, target, assessment: choice, ...(trimmed ? { note: trimmed } : {}), ...(mine ? { expected_revision: mine.revision } : {}) } });
  }

  const who = (author: CardTypes.FeedbackAuthor) => `${author.principal_kind.replaceAll('_', ' ')} ${author.principal_id}${author.delegation?.length ? ' (delegated)' : ''}`;

  return (
    <div className="feedback" data-feedback>
      <span className="label">Your feedback</span>
      {page?.state === 'denied' || page?.state === 'error' ? (
        <p className="note" role="status">
          Feedback on this finding could not be read: {page.problem.title} <span className="mono">{page.problem.code}</span>
        </p>
      ) : page?.state === 'populated' ? (
        <>
          {mine && !editing && (
            <>
              <div className="saved" tabIndex={-1} ref={saved} role="status" data-feedback-saved>
                <p>
                  <b data-feedback-assessment={mine.assessment}>{ASSESSMENTS[mine.assessment]}</b>{' '}
                  <span className="small muted">
                    · revision {mine.revision} · saved {mine.updated_at}
                  </span>
                </p>
                {mine.note ? (
                  <p className="prose" data-feedback-note>
                    {mine.note}
                  </p>
                ) : (
                  <p className="small muted">No note.</p>
                )}
                <p className="small muted">
                  For{' '}
                  <span className="mono" data-feedback-target>
                    {exact}
                  </span>
                  .
                </p>
              </div>
              {!readonly && (
                <button type="button" className="link" onClick={change}>
                  Change feedback
                </button>
              )}
            </>
          )}
          {form ? (
            <form onSubmit={submit} noValidate data-feedback-form>
              <fieldset aria-describedby={error ? `${id}-error` : undefined}>
                <legend className="small">
                  Is this finding right? <span className="muted">Required.</span>
                </legend>
                <div className="choices">
                  {(Object.entries(ASSESSMENTS) as [CardTypes.FindingAssessment, string][]).map(([value, word], index) => (
                    <label key={value}>
                      <input type="radio" name={id} value={value} checked={choice === value} onChange={() => setChoice(value)} ref={index === 0 ? first : undefined} disabled={busy} />
                      {word}
                    </label>
                  ))}
                </div>
              </fieldset>
              {error && (
                <p className="error small" id={`${id}-error`} role="alert">
                  <span aria-hidden="true">✕</span> {error}
                </p>
              )}
              <label className="small muted">
                Note (optional)
                <textarea rows={2} value={note} onChange={(event) => setNote(event.target.value)} disabled={busy} aria-invalid={long ? 'true' : undefined} />
              </label>
              {long && (
                <p className="error small" role="alert">
                  <span aria-hidden="true">✕</span> The note is {length} characters; the server keeps at most {NOTE}.
                </p>
              )}
              <div className="row">
                <button type="submit" className="primary" disabled={busy} aria-busy={busy ? 'true' : undefined}>
                  {busy ? 'Submitting feedback…' : 'Submit feedback'}
                </button>
                {editing && (
                  <button type="button" className="link" disabled={busy} onClick={() => setEditing(false)}>
                    Keep saved feedback
                  </button>
                )}
              </div>
              <p className="small muted">Stays in Wyrd: it is not posted to GitHub and does not change this report, its verdict or its delivery.</p>
            </form>
          ) : (
            !mine && (
              <p className="note" data-feedback-readonly>
                No feedback of yours on this finding. You can read feedback here; saving it needs executions:write on this execution's Repository or Service.
              </p>
            )
          )}
          {readonly && mine && (
            <p className="note small" data-feedback-readonly>
              Read only: saving feedback needs executions:write on this execution's Repository or Service.
            </p>
          )}
          <ActionNote state={act} />
          {read && read.others.length > 0 && (
            <div className="others" data-feedback-others>
              <span className="label">
                Other reviewers · {read.others.length}
                {read.next_cursor ? '+' : ''}
              </span>
              <ul>
                {read.others.map((each) => (
                  <li key={`${each.author.principal_kind}/${each.author.principal_id}`}>
                    <b>{ASSESSMENTS[each.assessment]}</b>{' '}
                    <span className="small muted mono">
                      {who(each.author)} · revision {each.revision}
                    </span>
                    {each.note && <p className="prose">{each.note}</p>}
                  </li>
                ))}
              </ul>
              {read.next_cursor && (
                <button
                  type="button"
                  className="link"
                  disabled={!onaction || actions['execution.page']?.state === 'pending'}
                  onClick={() => onaction?.({ name: 'execution.page', input: { feedback: read.next_cursor } })}
                >
                  Next page of other reviewers
                </button>
              )}
            </div>
          )}
        </>
      ) : null}
    </div>
  );
}

const SEVERITY: Record<CardTypes.Severity, string> = { critical: '■', high: '▲', medium: '◆', low: '○' };
/** Why an anchor's lines are not in retained source, for a reader. */
const REFUSED: Record<CardTypes.AnchorProblemReason, string> = {
  anchor_commit_mismatch: 'the anchor names another commit than the reviewed source',
  anchor_path_unknown: 'no such file in the retained change',
  anchor_source_unavailable: "the file's source is not retained",
  anchor_out_of_range: 'the lines are beyond the retained text',
};
/** The most characters of the raw report drawn. */
const RAW = 65_536;

const where = (source: CardTypes.ReportSource) => (source.item == null ? `steps.${source.step}.output` : `steps.${source.step}.output[${source.item}]`);
const range = (anchor: CardTypes.SourceAnchor) => (anchor.start_line === anchor.end_line ? `${anchor.start_line}` : `${anchor.start_line}–${anchor.end_line}`);
const short = (sha: string) => sha.slice(0, 7);
const joined = (lines: readonly { text: string }[]) => lines.map((each) => each.text).join('\n');
const gutter = (lines: readonly { no: number; hit: boolean }[]): GutterLine[] => lines.map((each) => ({ no: each.no, mark: each.hit ? 'hit' : undefined }));
const raw = (value: unknown) => {
  const text = JSON.stringify(value, null, 2) ?? 'null';
  return text.length > RAW ? `${text.slice(0, RAW)}\n…` : text;
};

/** The string at RFC 6901 `pointer` in `value`, else undefined. */
function at(value: unknown, pointer: string): string | undefined {
  let here = value;
  for (const part of pointer.split('/').slice(1)) {
    const key = part.replaceAll('~1', '/').replaceAll('~0', '~');
    here = here !== null && typeof here === 'object' ? (here as Record<string, unknown>)[key] : undefined;
  }
  return typeof here === 'string' ? here : undefined;
}

interface ExcerptLine {
  readonly no: number;
  readonly text: string;
  readonly hit: boolean;
}
type Excerpt = { readonly why: string; readonly lines?: undefined } | { readonly ref: string; readonly lines: ExcerptLine[]; readonly changed: boolean };

interface CodeReviewReportProps extends ActionProps {
  /** The execution's completed details, with the server's review inspection. */
  details: CardTypes.VerificationDetails;
  /** The finding open in the report. */
  finding?: string;
  /** Feedback on the open finding. */
  feedback?: Part<CardTypes.FindingFeedbackPage>;
  /** Open a finding (or none), or a step's completed value that returns to `finding`. */
  onselect: (next: { node: string; finding?: string }) => void;
}

export function CodeReviewReport({ details, finding, feedback, actions = {}, onaction, onselect }: CodeReviewReportProps) {
  const review = details.review ?? undefined;
  const steps = details.outcome.steps;
  const output = (source: CardTypes.ReportSource): unknown => {
    const value = steps.find((each) => each.id === source.step)?.output;
    return source.item == null ? value : Array.isArray(value) ? value[source.item] : undefined;
  };
  const report = review?.state === 'selected' ? (output(review.source) as CardTypes.CodeReviewReport | undefined) : undefined;
  const placed = review?.state === 'selected' ? new Map(review.findings.map((each) => [each.id, each])) : new Map<string, CardTypes.FindingInspection>();
  const missing = !!report && !!finding && !report.findings.some((each) => each.id === finding);
  const counts = report ? (Object.keys(SEVERITY) as CardTypes.Severity[]).map((severity) => [severity, report.findings.filter((each) => each.severity === severity).length] as const) : [];

  /**
   * The excerpt of `anchor` the server places in retained source: its lines
   * and two either side, cut from the referenced text. A refusal is kept as
   * the server recorded it and never moved to another line.
   */
  function excerpt(found: CardTypes.FindingInspection | undefined, role: CardTypes.AnchorRole, index: number, anchor: CardTypes.SourceAnchor): Excerpt {
    const source = found?.anchors.find((each) => each.role === role && each.index === index)?.source;
    if (!source) return { why: 'The server did not place this anchor in retained source.' };
    if (source.state === 'refused') return { why: `No excerpt: ${REFUSED[source.reason]} (${source.reason}). The anchor is kept exactly as recorded.` };
    const text = at(steps.find((each) => each.id === source.step)?.output, source.pointer);
    if (text === undefined) return { why: 'No excerpt: the retained source text is not in these completed details.' };
    const all = text.replace(/\n$/, '').split('\n');
    const last = source.first_line + all.length - 1;
    const from = Math.max(source.first_line, anchor.start_line - 2);
    const to = Math.min(last, anchor.end_line + 2);
    const lines = all.slice(from - source.first_line, to - source.first_line + 1).map((line, offset) => ({ no: from + offset, text: line, hit: from + offset >= anchor.start_line && from + offset <= anchor.end_line }));
    return { ref: `steps.${source.step}.output${source.pointer}`, lines, changed: source.changed };
  }

  /** Open a finding card in the link; closing the open card clears it. */
  function toggled(id: string, open: boolean) {
    if (open && finding !== id) onselect({ node: 'report', finding: id });
    else if (!open && finding === id) onselect({ node: 'report' });
  }

  const anchorBlock = (found: CardTypes.FindingInspection | undefined, role: CardTypes.AnchorRole, index: number, anchor: CardTypes.SourceAnchor) => {
    const cut = excerpt(found, role, index, anchor);
    return (
      <div key={index} className="anchor" data-anchor={`${role}:${anchor.path}:${anchor.start_line}`}>
        <div className="anchor-head">
          <span className="mono">
            {anchor.path}:{range(anchor)}
          </span>
          <span className="small muted mono">@ {short(anchor.commit)}</span>
          {cut.lines && (
            <>
              <span className="tag" data-anchor-placement={cut.changed ? 'changed' : 'context'}>
                {cut.changed ? 'changed line' : 'context'}
              </span>
              <span className="tag" data-language-label>
                {LANGUAGES[languageOfPath(anchor.path)]}
              </span>
              <span className="small muted mono push" title="Retained text this excerpt is cut from">
                {cut.ref}
              </span>
            </>
          )}
        </div>
        {cut.lines ? (
          <Code text={joined(cut.lines)} language={languageOfPath(anchor.path)} gutter={gutter(cut.lines)} label={`Retained source of ${anchor.path}`} />
        ) : (
          <p className="note small" data-no-excerpt>
            {cut.why}
          </p>
        )}
      </div>
    );
  };

  const sevBadge = (severity: CardTypes.Severity) => (
    <span className="badge sev" data-severity={severity}>
      <span aria-hidden="true">{SEVERITY[severity]}</span>
      {severity}
    </span>
  );

  let body;
  if (!review) {
    body = (
      <p className="note" data-report-state="none">
        The server returned no review inspection for these completed details, so no report is shown. The verdict and GitHub delivery are recorded separately.
      </p>
    );
  } else if (review.state === 'unavailable') {
    body = (
      <p className="note" data-report-state="unavailable">
        The report cannot be inspected now ({review.reason.replaceAll('_', ' ')}). Every other completed fact stays readable, and the verdict is unchanged.
      </p>
    );
  } else if (review.state === 'no_retained_envelope') {
    body = (
      <p className="note" data-report-state="no_retained_envelope">
        No retained step value of this execution is a code_review report. Capture may have omitted one, so this is not proof that no report was written.
      </p>
    );
  } else if (review.state === 'invalid') {
    body = (
      <div className="note" data-report-state="invalid">
        <p>
          The value at <b className="mono">{where(review.source)}</b> is a code_review envelope but not a usable report: <b className="mono">{review.reason}</b>. {review.message} It is not shown as a report.
        </p>
      </div>
    );
  } else if (review.state === 'ambiguous') {
    body = (
      <div className="note" data-report-state="ambiguous">
        <p>{review.candidates} step values are code_review envelopes, so none is chosen as the report. Wyrd does not guess between them.</p>
        <div className="cites">
          {review.sources.map((source) => (
            <button key={where(source)} type="button" className="tool" onClick={() => onselect({ node: `step:${source.step}` })}>
              {where(source)}
            </button>
          ))}
        </div>
      </div>
    );
  } else if (!report) {
    body = (
      <p className="note" data-report-state="uncaptured">
        No report can be shown: no captured value is available at <b className="mono">{where(review.source)}</b>. The verdict and GitHub delivery are recorded separately.
      </p>
    );
  } else {
    const source = review.source;
    body = (
      <>
        <div className="summary" data-report-summary>
          <p className="prose">{report.summary}</p>
          <div className="metrics">
            {counts.map(([severity, count]) => (
              <span key={severity} className="metric" data-count={severity}>
                <b>{count}</b>
                {sevBadge(severity)}
              </span>
            ))}
            <span className="metric">
              <b>{report.findings.length}</b>
              <span>findings</span>
            </span>
            <span className="metric" data-coverage={report.coverage.complete ? 'complete' : 'incomplete'}>
              <b>{report.coverage.complete ? '■' : '!'}</b>
              <span>{report.coverage.complete ? 'complete coverage' : 'incomplete coverage'}</span>
            </span>
          </div>
          {report.coverage.limitations.length ? (
            <div>
              <span className="label">Limitations</span>
              <ul>
                {report.coverage.limitations.map((limitation, index) => (
                  <li key={index}>{limitation}</li>
                ))}
              </ul>
            </div>
          ) : (
            <p className="small muted">No coverage limitations recorded.</p>
          )}
        </div>
        <p className="note small">Findings posted to the GitHub review; authored requirements determine the pass/fail verdict.</p>

        {missing && (
          <p className="banner warn" role="status" data-finding-missing>
            Finding {finding} is not in this report. No other finding was opened in its place.
          </p>
        )}

        {!report.findings.length ? (
          <p className="note" data-no-findings>
            <b>No findings in this report.</b> {report.coverage.complete ? 'Coverage is complete. An empty report is review content, not a verdict.' : 'Coverage is incomplete, so this is not a clean review.'}
          </p>
        ) : (
          <div className="findings">
            {report.findings.map((each) => {
              const found = placed.get(each.id);
              const edit = each.remediation?.suggested_edit;
              const current = edit ? excerpt(found, 'suggested_edit', 0, edit.location) : undefined;
              const language = edit ? languageOfPath(edit.location.path) : 'text';
              const hit = current?.lines?.filter((line) => line.hit);
              return (
                <details
                  key={each.id}
                  className="finding"
                  data-finding={each.id}
                  data-severity={each.severity}
                  open={each.id === finding || (!finding && report.findings.length <= 5)}
                  onToggle={(event) => toggled(each.id, event.currentTarget.open)}
                >
                  <summary>
                    {sevBadge(each.severity)}
                    <span className="mono small muted">{each.id}</span>
                    <span className="title">{each.title}</span>
                    {each.locations[0] && (
                      <span className="mono small">
                        {each.locations[0].path}:{range(each.locations[0])}
                      </span>
                    )}
                    <span className="tag">
                      confidence <b>{each.confidence}</b>
                    </span>
                  </summary>
                  <div className="field">
                    <span className="label">Explanation</span>
                    <p className="prose">{each.explanation}</p>
                  </div>
                  <div className="field">
                    <span className="label">Locations · {each.locations.length}</span>
                    {each.locations.length ? each.locations.map((anchor, index) => anchorBlock(found, 'location', index, anchor)) : <p className="small muted">No source location.</p>}
                  </div>
                  <div className="field">
                    <span className="label">Evidence · {each.evidence.length}</span>
                    {each.evidence.length ? each.evidence.map((anchor, index) => anchorBlock(found, 'evidence', index, anchor)) : <p className="small muted">No supporting source cited.</p>}
                  </div>
                  <div className="field">
                    <span className="label">Remediation</span>
                    {each.remediation ? (
                      <>
                        <p className="prose">{each.remediation.explanation}</p>
                        {edit && current ? (
                          <details className="fix" data-suggestion>
                            <summary>
                              <span className="tag">Unapplied suggestion</span> replaces{' '}
                              <span className="mono">
                                {edit.location.path}:{range(edit.location)}
                              </span>{' '}
                              @ <span className="mono">{short(edit.location.commit)}</span>{' '}
                              <span className="tag" data-language-label>
                                {LANGUAGES[language]}
                              </span>
                            </summary>
                            <div className="fix-grid">
                              <div>
                                <span className="label">Current lines · retained source</span>
                                {hit ? <Code text={joined(hit)} language={language} gutter={hit.map((line) => ({ no: line.no, mark: 'del' }))} label="Current lines" /> : <p className="note small">{current.lines ? undefined : current.why}</p>}
                              </div>
                              <div>
                                <span className="label">Suggested replacement</span>
                                <Code text={edit.replacement} language={language} gutter={edit.replacement.split('\n').map(() => ({ no: '+', mark: 'add' }))} label="Suggested replacement" />
                              </div>
                            </div>
                            <p className="small muted">Not applied. Wyrd never edits source; GitHub may offer it as a suggestion in the COMMENT review.</p>
                          </details>
                        ) : (
                          <p className="small muted">No suggested replacement.</p>
                        )}
                      </>
                    ) : (
                      <p className="small muted">The report offers no remediation for this finding.</p>
                    )}
                  </div>
                  <div className="field" data-on-github={found?.comment.placement}>
                    <span className="label">In the GitHub review</span>
                    <p className="small">
                      {!found ? (
                        'The server did not place this finding.'
                      ) : found.comment.placement === 'refused' ? (
                        <>
                          Check summary only, with <span className="mono">{found.comment.reason}</span>: {REFUSED[found.comment.reason]}. It is not moved to another line.
                        </>
                      ) : found.comment.placement === 'inline' ? (
                        <>
                          Inline comment on{' '}
                          <span className="mono">
                            {each.locations[0]?.path}:{each.locations[0] ? range(each.locations[0]) : ''}
                          </span>
                          {found.comment.suggestion ? ', with the suggested replacement as a GitHub suggestion' : ''}, and a line in the Check summary.
                        </>
                      ) : (
                        'Check summary only: the location is outside the head-side diff.'
                      )}{' '}
                      <span className="muted">Delivery outcome for the run is recorded under GitHub delivery above.</span>
                    </p>
                  </div>
                  {each.id === finding && (
                    <div className="field">
                      <FindingFeedback
                        execution_id={details.execution_id}
                        target={{ step: source.step, ...(source.item == null ? {} : { item: source.item }), finding: each.id }}
                        page={feedback}
                        actions={actions}
                        onaction={onaction}
                      />
                    </div>
                  )}
                </details>
              );
            })}
          </div>
        )}
        <details className="finding" data-raw>
          <summary>
            <span className="title">Raw report value</span>
            <span className="tag mono">{where(source)}</span>
          </summary>
          <Code text={raw(report)} language="json" label="Raw report value" />
        </details>
      </>
    );
  }

  return (
    /* The host's panel titles the report; this names its source. */
    <div className="report" data-report>
      {(review?.state === 'selected' || review?.state === 'invalid') && (
        <div className="head">
          <span className="small muted mono">{where(review.source)} · code_review v1</span>
          <button type="button" className="tool push" onClick={() => onselect({ node: `step:${review.source.step}`, finding })}>
            Producer step · {review.source.step}
          </button>
        </div>
      )}
      {body}
    </div>
  );
}
