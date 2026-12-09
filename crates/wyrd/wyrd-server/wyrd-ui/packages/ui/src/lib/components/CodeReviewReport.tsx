/**
 * The code review report the server selected from one completed execution's
 * retained step outputs, read as review content: summary, per-severity counts
 * and coverage, then expandable findings with their explanation, retained
 * source excerpts, remediation, unapplied suggestion and how GitHub delivery
 * prepares them. Which output is the report, where each anchor's lines are
 * retained and how a finding is placed on GitHub are the server's inspection;
 * this view only slices the referenced text. Severity describes a finding and
 * is never the verdict.
 */
import { useState, type ReactNode } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { ActionProps } from '../contract.js';
import type { Part } from '../execution.js';
import { languageOfPath, LANGUAGES, type GutterLine } from '../highlight.js';
import Code from './Code.js';
import FindingFeedback from './FindingFeedback.js';
import './CodeReviewReport.css';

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

const P = 'wyrd-code-review-report';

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

const where = (source: CardTypes.ReportSource) => (source.item == null ? `steps.${source.step}.output` : `steps.${source.step}.output[${source.item}]`);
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

const joined = (lines: readonly { text: string }[]) => lines.map((each) => each.text).join('\n');
const gutter = (lines: readonly { no: number; hit: boolean }[]): GutterLine[] => lines.map((each) => ({ no: each.no, mark: each.hit ? 'hit' : undefined }));
const raw = (value: unknown) => {
  const text = JSON.stringify(value, null, 2) ?? 'null';
  return text.length > RAW ? `${text.slice(0, RAW)}\n…` : text;
};

export default function CodeReviewReport({ details, finding, feedback, actions = {}, onaction, onselect }: Props) {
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

  /*
   * Which cards are expanded is this view's own state, apart from the selected
   * finding. A new finding set starts expanded when short, and a newly selected
   * finding expands; clearing the selection leaves every card as it is.
   */
  const ids = report?.findings.map((each) => each.id) ?? [];
  const key = ids.join('\n');
  const [disclosure, setDisclosure] = useState({ key: undefined as string | undefined, finding, open: new Set<string>() });
  let shown = disclosure;
  if (shown.key !== key) shown = { key, finding, open: new Set([...(ids.length <= 5 ? ids : []), ...(finding ? [finding] : [])]) };
  else if (shown.finding !== finding) shown = { key, finding, open: finding ? new Set([...shown.open, finding]) : shown.open };
  if (shown !== disclosure) setDisclosure(shown);

  /** Record a card as open or closed; a no-op when it already is. */
  function expand(id: string, open: boolean) {
    setDisclosure((held) => {
      if (held.open.has(id) === open) return held;
      const next = new Set(held.open);
      if (open) next.add(id);
      else next.delete(id);
      return { ...held, open: next };
    });
  }

  /** The reader toggled a card: opening selects it in the link, closing the selected card clears it. */
  function toggle(id: string) {
    const open = !shown.open.has(id);
    expand(id, open);
    if (open && finding !== id) onselect({ node: 'report', finding: id });
    else if (!open && finding === id) onselect({ node: 'report' });
  }

  const anchorBlock = (found: CardTypes.FindingInspection | undefined, role: CardTypes.AnchorRole, index: number, anchor: CardTypes.SourceAnchor) => {
    const cut = excerpt(found, role, index, anchor);
    return (
      <div key={index} className={`${P}-anchor`} data-anchor={`${role}:${anchor.path}:${anchor.start_line}`}>
        <div className={`${P}-anchor-head`}>
          <span className={`${P}-mono`}>
            {anchor.path}:{range(anchor)}
          </span>
          <span className={`${P}-small ${P}-muted ${P}-mono`}>@ {short(anchor.commit)}</span>
          {cut.lines && (
            <>
              <span className={`${P}-tag`} data-anchor-placement={cut.changed ? 'changed' : 'context'}>
                {cut.changed ? 'changed line' : 'context'}
              </span>
              <span className={`${P}-tag`} data-language-label="">
                {LANGUAGES[languageOfPath(anchor.path)]}
              </span>
              <span className={`${P}-small ${P}-muted ${P}-mono ${P}-push`} title="Retained text this excerpt is cut from">
                {cut.ref}
              </span>
            </>
          )}
        </div>
        {cut.lines ? (
          <Code text={joined(cut.lines)} language={languageOfPath(anchor.path)} gutter={gutter(cut.lines)} label={`Retained source of ${anchor.path}`} />
        ) : (
          <p className={`${P}-p ${P}-note ${P}-small`} data-no-excerpt="">
            {cut.why}
          </p>
        )}
      </div>
    );
  };

  const badge = (severity: CardTypes.Severity) => (
    <span className={`${P}-badge ${P}-sev`} data-severity={severity}>
      <span aria-hidden="true">{SEVERITY[severity]}</span>
      {severity}
    </span>
  );

  const body = (): ReactNode => {
    if (!review) {
      return (
        <p className={`${P}-p ${P}-note`} data-report-state="none">
          The server returned no review inspection for these completed details, so no report is shown. The verdict and GitHub delivery are recorded separately.
        </p>
      );
    }
    if (review.state === 'unavailable') {
      return (
        <p className={`${P}-p ${P}-note`} data-report-state="unavailable">
          The report cannot be inspected now ({review.reason.replaceAll('_', ' ')}). Every other completed fact stays readable, and the verdict is unchanged.
        </p>
      );
    }
    if (review.state === 'no_retained_envelope') {
      return (
        <p className={`${P}-p ${P}-note`} data-report-state="no_retained_envelope">
          No retained step value of this execution is a code_review report. Capture may have omitted one, so this is not proof that no report was written.
        </p>
      );
    }
    if (review.state === 'invalid') {
      return (
        <div className={`${P}-note`} data-report-state="invalid">
          <p className={`${P}-p`}>
            The value at <b className={`${P}-mono`}>{where(review.source)}</b> is a code_review envelope but not a usable report: <b className={`${P}-mono`}>{review.reason}</b>. {review.message} It is not shown as a report.
          </p>
        </div>
      );
    }
    if (review.state === 'ambiguous') {
      return (
        <div className={`${P}-note`} data-report-state="ambiguous">
          <p className={`${P}-p`}>{review.candidates} step values are code_review envelopes, so none is chosen as the report. Wyrd does not guess between them.</p>
          <div className={`${P}-cites`}>
            {review.sources.map((source) => (
              <button key={where(source)} type="button" className={`${P}-tool`} onClick={() => onselect({ node: `step:${source.step}` })}>
                {where(source)}
              </button>
            ))}
          </div>
        </div>
      );
    }
    if (!report) {
      return (
        <p className={`${P}-p ${P}-note`} data-report-state="uncaptured">
          No report can be shown: no captured value is available at <b className={`${P}-mono`}>{where(review.source)}</b>. The verdict and GitHub delivery are recorded separately.
        </p>
      );
    }
    return (
      <>
        <div className={`${P}-summary`} data-report-summary="">
          <p className={`${P}-p ${P}-prose`}>{report.summary}</p>
          <div className={`${P}-metrics`}>
            {counts.map(([severity, count]) => (
              <span key={severity} className={`${P}-metric`} data-count={severity}>
                <b>{count}</b>
                {badge(severity)}
              </span>
            ))}
            <span className={`${P}-metric`}>
              <b>{report.findings.length}</b>
              <span>findings</span>
            </span>
            <span className={`${P}-metric`} data-coverage={report.coverage.complete ? 'complete' : 'incomplete'}>
              <b>{report.coverage.complete ? '■' : '!'}</b>
              <span>{report.coverage.complete ? 'complete coverage' : 'incomplete coverage'}</span>
            </span>
          </div>
          {report.coverage.limitations.length ? (
            <div>
              <span className={`${P}-label`}>Limitations</span>
              <ul className={`${P}-ul`}>
                {report.coverage.limitations.map((limitation, index) => (
                  <li key={index}>{limitation}</li>
                ))}
              </ul>
            </div>
          ) : (
            <p className={`${P}-p ${P}-small ${P}-muted`}>No coverage limitations recorded.</p>
          )}
        </div>
        <p className={`${P}-p ${P}-note ${P}-small`}>Findings posted to the GitHub review; authored requirements determine the pass/fail verdict.</p>

        {missing && (
          <p className={`${P}-p ${P}-banner warn`} role="status" data-finding-missing="">
            Finding {finding} is not in this report. No other finding was opened in its place.
          </p>
        )}

        {!report.findings.length ? (
          <p className={`${P}-p ${P}-note`} data-no-findings="">
            <b>No findings in this report.</b> {report.coverage.complete ? 'Coverage is complete. An empty report is review content, not a verdict.' : 'Coverage is incomplete, so this is not a clean review.'}
          </p>
        ) : (
          <div className={`${P}-findings`}>
            {report.findings.map((each) => {
              const found = placed.get(each.id);
              const edit = each.remediation?.suggested_edit;
              return (
                <details
                  key={each.id}
                  className={`${P}-finding`}
                  data-finding={each.id}
                  data-severity={each.severity}
                  open={shown.open.has(each.id)}
                  /* Keeps a browser-initiated open (find in page) in step; never selects. */
                  onToggle={(event) => expand(each.id, event.currentTarget.open)}
                >
                  <summary
                    onClick={(event) => {
                      event.preventDefault();
                      toggle(each.id);
                    }}
                  >
                    {badge(each.severity)}
                    <span className={`${P}-mono ${P}-small ${P}-muted`}>{each.id}</span>
                    <span className={`${P}-title`}>{each.title}</span>
                    {each.locations[0] && (
                      <span className={`${P}-mono ${P}-small`}>
                        {each.locations[0].path}:{range(each.locations[0])}
                      </span>
                    )}
                    <span className={`${P}-tag`}>
                      confidence <b>{each.confidence}</b>
                    </span>
                  </summary>
                  <div className={`${P}-field`}>
                    <span className={`${P}-label`}>Explanation</span>
                    <p className={`${P}-p ${P}-prose`}>{each.explanation}</p>
                  </div>
                  <div className={`${P}-field`}>
                    <span className={`${P}-label`}>Locations · {each.locations.length}</span>
                    {each.locations.length ? each.locations.map((anchor, index) => anchorBlock(found, 'location', index, anchor)) : <p className={`${P}-p ${P}-small ${P}-muted`}>No source location.</p>}
                  </div>
                  <div className={`${P}-field`}>
                    <span className={`${P}-label`}>Evidence · {each.evidence.length}</span>
                    {each.evidence.length ? each.evidence.map((anchor, index) => anchorBlock(found, 'evidence', index, anchor)) : <p className={`${P}-p ${P}-small ${P}-muted`}>No supporting source cited.</p>}
                  </div>
                  <div className={`${P}-field`}>
                    <span className={`${P}-label`}>Remediation</span>
                    {each.remediation ? (
                      <>
                        <p className={`${P}-p ${P}-prose`}>{each.remediation.explanation}</p>
                        {edit ? suggestion(found, edit) : <p className={`${P}-p ${P}-small ${P}-muted`}>No suggested replacement.</p>}
                      </>
                    ) : (
                      <p className={`${P}-p ${P}-small ${P}-muted`}>The report offers no remediation for this finding.</p>
                    )}
                  </div>
                  <div className={`${P}-field`} data-on-github={found?.comment.placement}>
                    <span className={`${P}-label`}>In the GitHub review</span>
                    <p className={`${P}-p ${P}-small`}>
                      {!found ? (
                        'The server did not place this finding.'
                      ) : found.comment.placement === 'refused' ? (
                        <>
                          Check summary only, with <span className={`${P}-mono`}>{found.comment.reason}</span>: {REFUSED[found.comment.reason]}. It is not moved to another line.
                        </>
                      ) : found.comment.placement === 'inline' ? (
                        <>
                          Inline comment on{' '}
                          <span className={`${P}-mono`}>
                            {each.locations[0]?.path}:{each.locations[0] ? range(each.locations[0]) : ''}
                          </span>
                          {found.comment.suggestion ? ', with the suggested replacement as a GitHub suggestion' : ''}, and a line in the Check summary.
                        </>
                      ) : (
                        'Check summary only: the location is outside the head-side diff.'
                      )}{' '}
                      <span className={`${P}-muted`}>Delivery outcome for the run is recorded under GitHub delivery above.</span>
                    </p>
                  </div>
                  {each.id === finding && review.state === 'selected' && (
                    <div className={`${P}-field`}>
                      <FindingFeedback
                        execution_id={details.execution_id}
                        target={{ step: review.source.step, ...(review.source.item == null ? {} : { item: review.source.item }), finding: each.id }}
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
        <details className={`${P}-finding`} data-raw="">
          <summary>
            <span className={`${P}-title`}>Raw report value</span>
            <span className={`${P}-tag ${P}-mono`}>{where(review.source)}</span>
          </summary>
          <Code text={raw(report)} language="json" label="Raw report value" />
        </details>
      </>
    );
  };

  const suggestion = (found: CardTypes.FindingInspection | undefined, edit: { readonly location: CardTypes.SourceAnchor; readonly replacement: string }) => {
    const current = excerpt(found, 'suggested_edit', 0, edit.location);
    const language = languageOfPath(edit.location.path);
    const hit = current.lines?.filter((line) => line.hit);
    return (
      <details className={`${P}-fix`} data-suggestion="">
        <summary>
          <span className={`${P}-tag`}>Unapplied suggestion</span> replaces{' '}
          <span className={`${P}-mono`}>
            {edit.location.path}:{range(edit.location)}
          </span>{' '}
          @ <span className={`${P}-mono`}>{short(edit.location.commit)}</span>{' '}
          <span className={`${P}-tag`} data-language-label="">
            {LANGUAGES[language]}
          </span>
        </summary>
        <div className={`${P}-fix-grid`}>
          <div>
            <span className={`${P}-label`}>Current lines · retained source</span>
            {hit ? <Code text={joined(hit)} language={language} gutter={hit.map((line) => ({ no: line.no, mark: 'del' as const }))} label="Current lines" /> : <p className={`${P}-p ${P}-note ${P}-small`}>{current.why}</p>}
          </div>
          <div>
            <span className={`${P}-label`}>Suggested replacement</span>
            <Code text={edit.replacement} language={language} gutter={edit.replacement.split('\n').map(() => ({ no: '+', mark: 'add' as const }))} label="Suggested replacement" />
          </div>
        </div>
        <p className={`${P}-p ${P}-small ${P}-muted`}>Not applied. Wyrd never edits source; GitHub may offer it as a suggestion in the COMMENT review.</p>
      </details>
    );
  };

  /* The host's panel titles the report; this names its source. */
  return (
    <div className={P} data-report="">
      {(review?.state === 'selected' || review?.state === 'invalid') && (
        <div className={`${P}-head`}>
          <span className={`${P}-small ${P}-muted ${P}-mono`}>{where(review.source)} · code_review v1</span>
          <button type="button" className={`${P}-tool ${P}-push`} onClick={() => onselect({ node: `step:${review.source.step}`, finding })}>
            Producer step · {review.source.step}
          </button>
        </div>
      )}
      {body()}
    </div>
  );
}
