/**
 * The code review workbench: the report the server selected from one
 * completed execution's retained step outputs, read the way a reviewer
 * triages it. A summary and filter bar, a navigator of findings by file or
 * severity, and one focused finding at a time with its retained source first,
 * then the suggested change, the explanation, the remediation and the
 * reader's feedback. Which output is the report, where each anchor's lines
 * are retained and how a finding is placed on GitHub are the server's
 * inspection; this view only slices the referenced text. Severity describes a
 * finding and is never the verdict.
 */
import { useEffect, useMemo, useRef, useState, type FormEvent, type ReactNode } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { ActionProps } from 'wyrd-ai-ui/contract';
import type { Part } from 'wyrd-ai-ui/execution';
import { LANGUAGES, languageOfPath, type GutterLine } from 'wyrd-ai-ui/highlight';
import { useResource } from './artifacts';
import { ActionNote, Code, CopyButton, Tabs } from './parts';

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
const SEVERITIES = Object.keys(SEVERITY) as CardTypes.Severity[];
/** Why an anchor's lines are not in retained source, for a reader. */
const REFUSED: Record<CardTypes.AnchorProblemReason, string> = {
  anchor_commit_mismatch: 'the anchor names another commit than the reviewed source',
  anchor_path_unknown: 'no such file in the retained change',
  anchor_source_unavailable: "the file's source is not retained",
  anchor_out_of_range: 'the lines are beyond the retained text',
};
/** The most characters of the raw report drawn. */
const RAW = 65_536;
const UNPLACED = 'No source location';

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

/**
 * The excerpt of `anchor` the server places in retained source: its lines
 * and two either side, cut from the referenced text. A refusal is kept as
 * the server recorded it and never moved to another line.
 */
function excerpt(steps: readonly CardTypes.StepResult[], found: CardTypes.FindingInspection | undefined, role: CardTypes.AnchorRole, index: number, anchor: CardTypes.SourceAnchor): Excerpt {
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

function SeverityBadge({ severity }: { severity: CardTypes.Severity }) {
  return (
    <span className="badge sev" data-severity={severity}>
      <span aria-hidden="true">{SEVERITY[severity]}</span>
      {severity}
    </span>
  );
}

/** One anchor: where it points, then its retained lines or the server's reason there are none. */
function Anchor({ cut, anchor, role }: { cut: Excerpt; anchor: CardTypes.SourceAnchor; role: CardTypes.AnchorRole }) {
  return (
    <div className="anchor" data-anchor={`${role}:${anchor.path}:${anchor.start_line}`}>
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
        <p className="note small refusal" data-no-excerpt>
          {cut.why}
        </p>
      )}
    </div>
  );
}

/** The open finding's feedback, read for that finding alone and read again with the page after a save. */
function Feedback({ base, cursor, ...props }: Omit<FindingFeedbackProps, 'page'> & { base: string; cursor?: string }) {
  const { step, item, finding } = props.target;
  const query = new URLSearchParams({ step, finding, ...(item == null ? {} : { item: String(item) }), ...(cursor ? { cursor } : {}) });
  const { data } = useResource<Part<CardTypes.FindingFeedbackPage>>(`${base}/feedback?${query}`, { keep: () => false, auto: true });
  return (
    <>
      <FindingFeedback {...props} page={data} />
      {!data && (
        <p className="small muted" role="status">
          Reading feedback…
        </p>
      )}
    </>
  );
}

interface WorkbenchProps extends ActionProps {
  /** The execution's resource-route base, for on-demand reads. */
  base: string;
  details: CardTypes.VerificationDetails;
  /** The finding the link names; absent, the first shown finding is open. */
  finding?: string;
  /** Continue the open finding's other reviewers from this cursor. */
  feedbackCursor?: string;
  /** The execution's GitHub delivery, as the host words it. */
  delivery?: ReactNode;
  onfinding: (id: string) => void;
  /** Open a step in the Pipeline tab. */
  onstep: (step: string) => void;
}

function Workbench({ base, details, finding, feedbackCursor, delivery, actions, onaction, onfinding, onstep, report, review }: WorkbenchProps & { report: CardTypes.CodeReviewReport; review: CardTypes.ReviewInspectionSelected }) {
  const steps = details.outcome.steps;
  const [severity, setSeverity] = useState<CardTypes.Severity | 'all'>('all');
  const [grouping, setGrouping] = useState<'file' | 'severity'>('file');
  const placed = useMemo(() => new Map(review.findings.map((each) => [each.id, each])), [review]);

  /** The navigator: the findings the filter shows, grouped, in the order Prev and Next walk them. */
  const groups = useMemo(() => {
    const shown = report.findings.filter((each) => severity === 'all' || each.severity === severity);
    const by = new Map<string, CardTypes.Finding[]>(grouping === 'severity' ? SEVERITIES.map((each) => [each, []]) : []);
    for (const each of shown) {
      const key = grouping === 'severity' ? each.severity : (each.locations[0]?.path ?? UNPLACED);
      const list = by.get(key);
      if (list) list.push(each);
      else by.set(key, [each]);
    }
    return [...by].filter(([, list]) => list.length);
  }, [report, severity, grouping]);
  const ordered = groups.flatMap(([, list]) => list);
  const missing = !!finding && !report.findings.some((each) => each.id === finding);
  const open = finding ? report.findings.find((each) => each.id === finding) : ordered[0];
  const index = open ? ordered.indexOf(open) : -1;
  const step = (delta: number) => {
    const next = ordered[index < 0 ? 0 : index + delta];
    if (next && next !== open) onfinding(next.id);
  };

  // j/k and the arrows walk the navigator, except while the reader types.
  useEffect(() => {
    function key(event: KeyboardEvent) {
      if (event.metaKey || event.ctrlKey || event.altKey) return;
      if ((event.target as Element | null)?.closest?.('input, textarea, select, [contenteditable="true"]')) return;
      const delta = event.key === 'j' || event.key === 'ArrowDown' ? 1 : event.key === 'k' || event.key === 'ArrowUp' ? -1 : 0;
      if (!delta) return;
      event.preventDefault();
      step(delta);
    }
    window.addEventListener('keydown', key);
    return () => window.removeEventListener('keydown', key);
  });

  const found = open ? placed.get(open.id) : undefined;
  const first = open?.locations[0];
  const firstCut = open && first ? excerpt(steps, found, 'location', 0, first) : undefined;
  const edit = open?.remediation?.suggested_edit;
  const current = edit ? excerpt(steps, found, 'suggested_edit', 0, edit.location) : undefined;
  const replaced = current?.lines?.filter((line) => line.hit) ?? [];
  const added = edit?.replacement.split('\n') ?? [];
  const source = review.source;

  return (
    <>
      <div className="review-bar" data-report-summary>
        <p className="prose">{report.summary}</p>
        <div className="review-tools">
          <div className="pills" role="group" aria-label="Filter by severity">
            <button type="button" className="pill" aria-pressed={severity === 'all'} onClick={() => setSeverity('all')}>
              All <b>{report.findings.length}</b>
            </button>
            {SEVERITIES.map((each) => (
              <button key={each} type="button" className="pill" data-severity={each} data-count={each} aria-pressed={severity === each} onClick={() => setSeverity(each)}>
                <span aria-hidden="true">{SEVERITY[each]}</span> {each} <b>{report.findings.filter((one) => one.severity === each).length}</b>
              </button>
            ))}
          </div>
          <Tabs
            small
            label="Group findings"
            value={grouping}
            onChange={setGrouping}
            tabs={[
              { id: 'file', label: 'By file' },
              { id: 'severity', label: 'By severity' },
            ]}
          />
          <span className="tag" data-coverage={report.coverage.complete ? 'complete' : 'incomplete'} title={report.coverage.limitations.join('\n') || 'No coverage limitations recorded.'}>
            {report.coverage.complete ? '■ complete coverage' : '! incomplete coverage'}
            {report.coverage.limitations.length > 0 && <b>· {report.coverage.limitations.length} limitations</b>}
          </span>
          {delivery}
          <span className="push" />
          <span className="small muted mono">{where(source)}</span>
          <button type="button" className="tool" onClick={() => onstep(source.step)}>
            Producer step →
          </button>
        </div>
        {report.coverage.limitations.length > 0 && (
          <details className="limits">
            <summary>Coverage limitations · {report.coverage.limitations.length}</summary>
            <ul>
              {report.coverage.limitations.map((limitation, at) => (
                <li key={at}>{limitation}</li>
              ))}
            </ul>
          </details>
        )}
      </div>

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
        <div className="review-cols">
          <nav className="review-nav" aria-label="Findings">
            {groups.map(([name, list]) => (
              <div key={name} className="group">
                <div className="group-head" title={name}>
                  {grouping === 'severity' ? <SeverityBadge severity={name as CardTypes.Severity} /> : <span className="mono">{name}</span>}
                  <span className="muted">{list.length}</span>
                </div>
                {list.map((each) => (
                  <button key={each.id} type="button" className="item" data-finding={each.id} data-severity={each.severity} aria-current={each === open ? 'true' : undefined} onClick={() => onfinding(each.id)}>
                    <span className="dot" title={each.severity} aria-label={each.severity}>
                      {SEVERITY[each.severity]}
                    </span>
                    <span className="text">
                      <span className="title">{each.title}</span>
                      {each.locations[0] && (
                        <span className="mono small muted">
                          {grouping === 'severity' ? `${each.locations[0].path}:` : 'L'}
                          {range(each.locations[0])}
                        </span>
                      )}
                    </span>
                  </button>
                ))}
              </div>
            ))}
            {!ordered.length && <p className="small muted">No finding has this severity.</p>}
          </nav>

          {open ? (
            <article className="review-main" data-open-finding={open.id} data-severity={open.severity}>
              <header className="finding-head">
                <div className="row">
                  <SeverityBadge severity={open.severity} />
                  <h2 className="title">{open.title}</h2>
                  <span className="push" />
                  <span className="stepper" role="group" aria-label="Walk findings">
                    <button type="button" className="tool" disabled={index <= 0} title="Previous finding (k or ↑)" onClick={() => step(-1)}>
                      ← Prev
                    </button>
                    <span className="small muted mono" data-finding-position>
                      {index < 0 ? '–' : index + 1} of {ordered.length}
                    </span>
                    <button type="button" className="tool" disabled={index < 0 ? !ordered.length : index >= ordered.length - 1} title="Next finding (j or ↓)" onClick={() => step(1)}>
                      Next →
                    </button>
                  </span>
                </div>
                <div className="row">
                  {first ? (
                    <span className="mono small">
                      {first.path}:{range(first)} <span className="muted">@ {short(first.commit)}</span>
                    </span>
                  ) : (
                    <span className="small muted">No source location</span>
                  )}
                  {firstCut?.lines && (
                    <span className="tag" data-anchor-placement={firstCut.changed ? 'changed' : 'context'}>
                      {firstCut.changed ? 'changed line' : 'context'}
                    </span>
                  )}
                  <span
                    className="tag"
                    data-on-github={found?.comment.placement}
                    title={
                      !found
                        ? 'The server did not place this finding.'
                        : found.comment.placement === 'refused'
                          ? `Check summary only: ${REFUSED[found.comment.reason]} (${found.comment.reason}). It is not moved to another line.`
                          : found.comment.placement === 'inline'
                            ? `Inline comment${found.comment.suggestion ? ' with the suggested replacement as a GitHub suggestion' : ''}, and a line in the Check summary.`
                            : 'Check summary only: the location is outside the head-side diff.'
                    }
                  >
                    GitHub <b>{!found ? 'not placed' : found.comment.placement === 'inline' ? 'inline comment' : 'summary only'}</b>
                  </span>
                  <span className="tag">
                    confidence <b>{open.confidence}</b>
                  </span>
                  <span className="mono small muted">{open.id}</span>
                </div>
              </header>

              <section className="field" aria-label="Retained source">
                {open.locations.length ? (
                  open.locations.map((anchor, at) => <Anchor key={at} role="location" anchor={anchor} cut={at === 0 && firstCut ? firstCut : excerpt(steps, found, 'location', at, anchor)} />)
                ) : (
                  <p className="small muted">This finding has no source location.</p>
                )}
              </section>

              {edit && (
                <section className="field" data-suggestion aria-label="Suggested change">
                  <div className="anchor-head">
                    <span className="label">Suggested change</span>
                    <span className="mono small">
                      {edit.location.path}:{range(edit.location)} <span className="muted">@ {short(edit.location.commit)}</span>
                    </span>
                    <span className="push" />
                    <CopyButton text={edit.replacement} />
                  </div>
                  <Code
                    text={[...replaced.map((line) => line.text), ...added].join('\n')}
                    language={languageOfPath(edit.location.path)}
                    gutter={[...replaced.map((line): GutterLine => ({ no: line.no, mark: 'del' })), ...added.map((): GutterLine => ({ no: '+', mark: 'add' }))]}
                    label="Suggested change"
                  />
                  {!current?.lines && <p className="note small refusal">{current?.why}</p>}
                  <p className="small muted">Not applied. Wyrd never edits source; GitHub may offer it as a suggestion in the COMMENT review.</p>
                </section>
              )}

              <section className="field" aria-label="Explanation">
                <span className="label">Explanation</span>
                <p className="prose">{open.explanation}</p>
              </section>

              <section className="field" aria-label="Remediation">
                <span className="label">Remediation</span>
                {open.remediation ? <p className="prose">{open.remediation.explanation}</p> : <p className="small muted">The report offers no remediation for this finding.</p>}
              </section>

              {open.evidence.length > 0 && (
                <section className="field" aria-label="Evidence">
                  <span className="label">Supporting evidence · {open.evidence.length}</span>
                  {open.evidence.map((anchor, at) => (
                    <Anchor key={at} role="evidence" anchor={anchor} cut={excerpt(steps, found, 'evidence', at, anchor)} />
                  ))}
                </section>
              )}

              <Feedback
                key={open.id}
                base={base}
                cursor={feedbackCursor}
                execution_id={details.execution_id}
                target={{ step: source.step, ...(source.item == null ? {} : { item: source.item }), finding: open.id }}
                actions={actions}
                onaction={onaction}
              />

              <details className="rawreport" data-raw>
                <summary>
                  Raw report value <span className="tag mono">{where(source)}</span>
                </summary>
                <Code text={raw(report)} language="json" label="Raw report value" />
              </details>
            </article>
          ) : (
            <article className="review-main">
              <p className="note">{missing ? 'Choose a finding in the navigator.' : 'No finding matches this filter.'}</p>
            </article>
          )}
        </div>
      )}
    </>
  );
}

/** The Review tab: the workbench for a selected report, else the server's own reason there is none to read. */
export function CodeReviewReport(props: WorkbenchProps) {
  const { details, onstep } = props;
  const review = details.review ?? undefined;
  const output = (source: CardTypes.ReportSource): unknown => {
    const value = details.outcome.steps.find((each) => each.id === source.step)?.output;
    return source.item == null ? value : Array.isArray(value) ? value[source.item] : undefined;
  };
  const report = review?.state === 'selected' ? (output(review.source) as CardTypes.CodeReviewReport | undefined) : undefined;

  return (
    <div className="report" data-report>
      {!review ? (
        <p className="note" data-report-state="none">
          The server returned no review inspection for these completed details, so no report is shown. The verdict and GitHub delivery are recorded separately.
        </p>
      ) : review.state === 'unavailable' ? (
        <p className="note" data-report-state="unavailable">
          The report cannot be inspected now ({review.reason.replaceAll('_', ' ')}). Every other completed fact stays readable, and the verdict is unchanged.
        </p>
      ) : review.state === 'no_retained_envelope' ? (
        <p className="note" data-report-state="no_retained_envelope">
          No retained step value of this execution is a code_review report. Capture may have omitted one, so this is not proof that no report was written.
        </p>
      ) : review.state === 'invalid' ? (
        <div className="note" data-report-state="invalid">
          <p>
            The value at <b className="mono">{where(review.source)}</b> is a code_review envelope but not a usable report: <b className="mono">{review.reason}</b>. {review.message} It is not shown as a report.
          </p>
          <button type="button" className="tool" onClick={() => onstep(review.source.step)}>
            Producer step →
          </button>
        </div>
      ) : review.state === 'ambiguous' ? (
        <div className="note" data-report-state="ambiguous">
          <p>{review.candidates} step values are code_review envelopes, so none is chosen as the report. Wyrd does not guess between them.</p>
          <div className="cites">
            {review.sources.map((source) => (
              <button key={where(source)} type="button" className="tool" onClick={() => onstep(source.step)}>
                {where(source)}
              </button>
            ))}
          </div>
        </div>
      ) : !report ? (
        <p className="note" data-report-state="uncaptured">
          No report can be shown: no captured value is available at <b className="mono">{where(review.source)}</b>. The verdict and GitHub delivery are recorded separately.
        </p>
      ) : (
        <Workbench {...props} report={report} review={review} />
      )}
    </div>
  );
}
