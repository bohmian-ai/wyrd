/**
 * The code review report the server selected from one completed execution.
 *
 * Which step output is the report, and where each anchor's lines are retained,
 * are the server's inspection; this view only cuts the referenced text. A
 * severity describes a finding and is never the verdict.
 */
import { useMemo, useState, type FormEvent, type ReactNode } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeft, ChevronDown, ChevronUp } from 'lucide-react';
import { SearchInput, Segmented } from '@spa/components/library';
import { Refused } from '@spa/components/settings/controls';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { Badge, Button, CopyButton, FOCUS, LINK, Notice, ProblemNotice, Textarea, cn } from '@spa/components/ui/core';
import type {
  AnchorProblemReason,
  AnchorRole,
  CodeReviewReport as Report,
  Finding,
  FindingAssessment,
  FindingFeedback,
  FindingInspection,
  JsonValue,
  ReportSource,
  ReviewInspection,
  Severity,
  SourceAnchor,
  StepResult,
  VerificationDetails,
} from '@spa/generated/contracts';
import { fmtCode, fmtNumber } from '@spa/lib/format';
import { languageOfPath, type GutterLine } from '@spa/lib/highlight';
import { narrowCodeReviewReport, putExecutionFeedback } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';
import { executionFeedbackQueryOptions, queryKeys } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

const SEVERITIES = ['critical', 'high', 'medium', 'low'] as const satisfies readonly Severity[];
const SEVERITY: Readonly<Record<Severity, { readonly glyph: string; readonly ink: string }>> = {
  critical: { glyph: '■', ink: 'text-[var(--sev-critical)]' },
  high: { glyph: '▲', ink: 'text-[var(--sev-high)]' },
  medium: { glyph: '◆', ink: 'text-[var(--sev-medium)]' },
  low: { glyph: '○', ink: 'text-[var(--sev-low)]' },
};
/** Why an anchor's lines are not in retained source. */
const REFUSED: Readonly<Record<AnchorProblemReason, string>> = {
  anchor_commit_mismatch: 'the finding names another commit than the reviewed source',
  anchor_path_unknown: 'the retained change has no such file',
  anchor_source_unavailable: "the file's source is not retained",
  anchor_out_of_range: 'the lines are beyond the retained text',
};
const ASSESSMENTS: Readonly<Record<FindingAssessment, string>> = {
  correct: 'Correct',
  incorrect: 'Incorrect',
  not_actionable: 'Not actionable',
};
/** The longest feedback note the server keeps, in characters. */
const MAX_NOTE = 2_000;
const UNPLACED = 'No source location';
const MUTED = 'm-0 text-[13px] text-[var(--muted)]';
const PROSE = 'm-0 max-w-[72ch] text-[14px] leading-[1.6] whitespace-pre-wrap [overflow-wrap:anywhere]';

/* ── Selection ─────────────────────────────────────────────────────────── */

/** The report the server selected, or why there is none to read. */
export type SelectedReport =
  | { readonly state: 'selected'; readonly source: ReportSource; readonly report: Report; readonly placed: readonly FindingInspection[] }
  | { readonly state: 'absent' | 'uncaptured' | Exclude<ReviewInspection['state'], 'selected'>; readonly why: string };

const sourceText = ({ step, item }: ReportSource) => `${step}${item == null ? '' : `[${item}]`}`;

/** Read the report at exactly the source the server chose; nothing is guessed from step names or JSON shape. */
export function selectReport({ review, outcome }: Pick<VerificationDetails, 'review' | 'outcome'>): SelectedReport {
  if (!review) return { state: 'absent', why: 'The server returned no review inspection for this execution.' };
  switch (review.state) {
    case 'no_retained_envelope':
      return {
        state: review.state,
        why: 'No retained step value is a code review report. Capture may have omitted one, so this does not prove that none was written.',
      };
    case 'unavailable':
      return { state: review.state, why: `The report cannot be inspected now: ${fmtCode(review.reason).toLowerCase()}.` };
    case 'invalid':
      return { state: review.state, why: `The value at ${sourceText(review.source)} is not a usable report: ${review.message}` };
    case 'ambiguous':
      return {
        state: review.state,
        why: `${review.candidates} step values are code review reports (${review.sources.map(sourceText).join(', ')}), so none is chosen.`,
      };
    case 'selected': {
      const { source } = review;
      const output = outcome.steps.find(({ id }) => id === source.step)?.output;
      const report = narrowCodeReviewReport(source.item == null ? output : Array.isArray(output) ? output[source.item] : undefined);
      return report
        ? { state: 'selected', source, report, placed: review.findings }
        : { state: 'uncaptured', why: `No captured report is available at ${sourceText(source)}.` };
    }
  }
}

/* ── Source ────────────────────────────────────────────────────────────── */

/** The string at RFC 6901 `pointer`, if there is one. */
function textAt(value: JsonValue | undefined, pointer: string): string | undefined {
  let here: unknown = value;
  for (const part of pointer.split('/').slice(1)) {
    const key = part.replaceAll('~1', '/').replaceAll('~0', '~');
    here = typeof here === 'object' && here !== null && Object.hasOwn(here, key) ? (here as Record<string, unknown>)[key] : undefined;
  }
  return typeof here === 'string' ? here : undefined;
}

type Excerpt =
  | { readonly why: string }
  | { readonly lines: readonly { readonly no: number; readonly text: string; readonly hit: boolean }[]; readonly changed: boolean };

/** `anchor`'s lines and two either side, cut from the retained text the server points at. */
export function excerpt(
  steps: readonly StepResult[],
  placed: FindingInspection | undefined,
  role: AnchorRole,
  index: number,
  anchor: SourceAnchor,
): Excerpt {
  const source = placed?.anchors.find((each) => each.role === role && each.index === index)?.source;
  if (!source) return { why: 'The server did not place this location in retained source.' };
  if (source.state === 'refused') return { why: `No source shown: ${REFUSED[source.reason]}.` };
  const text = textAt(steps.find(({ id }) => id === source.step)?.output, source.pointer);
  if (text === undefined) return { why: 'No source shown: the retained text is not in these details.' };
  const all = text.replace(/\n$/, '').split('\n');
  const from = Math.max(source.first_line, anchor.start_line - 2);
  const to = Math.min(source.first_line + all.length - 1, anchor.end_line + 2);
  return {
    changed: source.changed,
    lines: all.slice(from - source.first_line, to - source.first_line + 1).map((line, offset) => ({
      no: from + offset,
      text: line,
      hit: from + offset >= anchor.start_line && from + offset <= anchor.end_line,
    })),
  };
}

const lineRange = ({ start_line, end_line }: SourceAnchor) => (start_line === end_line ? `${start_line}` : `${start_line}–${end_line}`);

function Source({ anchor, cut }: { readonly anchor: SourceAnchor; readonly cut: Excerpt }) {
  const label = `${anchor.path}:${lineRange(anchor)} · ${anchor.commit.slice(0, 7)}`;
  if ('why' in cut) {
    return (
      <p data-no-excerpt className={cn(MUTED, 'rounded-md border border-[var(--border)] px-3 py-2')}>
        <code className="font-mono text-[12.5px] text-[var(--text)]">{label}</code>
        <br />
        {cut.why}
      </p>
    );
  }
  return (
    <CodeBlock
      code={cut.lines.map(({ text }) => text).join('\n')}
      language={languageOfPath(anchor.path)}
      label={`${label}${cut.changed ? '' : ' · outside the change'}`}
      gutter={cut.lines.map(({ no, hit }): GutterLine => (hit ? { no, mark: 'hit' } : { no }))}
    />
  );
}

/* ── Finding ───────────────────────────────────────────────────────────── */

function SeverityMark({ severity }: { readonly severity: Severity }) {
  const { glyph, ink } = SEVERITY[severity];
  return (
    <span className={cn('inline-flex shrink-0 items-center gap-1.5 text-[13px] font-semibold', ink)}>
      <span aria-hidden="true">{glyph}</span>
      {fmtCode(severity)}
    </span>
  );
}

function Part({ title, children }: { readonly title: string; readonly children: ReactNode }) {
  return (
    <section aria-label={title} className="grid min-w-0 gap-2">
      <h3 className="m-0 text-[14px] font-semibold">{title}</h3>
      {children}
    </section>
  );
}

export interface FindingReaderProps {
  readonly details: VerificationDetails;
  /** The exact result whose report is open; feedback is cached under it. */
  readonly resultId: string | null;
  readonly selected: Extract<SelectedReport, { state: 'selected' }>;
  readonly id: string;
  readonly feedbackCursor?: string;
  readonly onFeedbackCursor: (cursor: string) => void;
  /** Controls that step between findings. */
  readonly stepper?: ReactNode;
}

/** One finding: what it claims, its retained source, the suggested change, and feedback on it alone. */
export function FindingReader({ details, resultId, selected, id, feedbackCursor, onFeedbackCursor, stepper }: FindingReaderProps) {
  const finding = selected.report.findings.find((each) => each.id === id);
  if (!finding) {
    return (
      <Notice
        tone="warn"
        title="Finding not found in selected report"
        detail={`Finding "${id}" does not belong to the server-selected report.`}
      />
    );
  }
  const { steps } = details.outcome;
  const placed = selected.placed.find((each) => each.id === id);
  const edit = finding.remediation?.suggested_edit;
  const replaced = edit && excerpt(steps, placed, 'suggested_edit', 0, edit.location);
  const removed = replaced && 'lines' in replaced ? replaced.lines.filter(({ hit }) => hit) : [];
  const added = edit && edit.replacement !== '' ? edit.replacement.replace(/\n$/, '').split('\n') : [];
  return (
    <div data-selected-finding={id} data-severity={finding.severity} className="grid min-w-0 gap-4 text-[14px] text-[var(--text)]">
      <header className="grid gap-1.5">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
          <SeverityMark severity={finding.severity} />
          <span className={MUTED}>{fmtCode(finding.confidence)} confidence</span>
          <code className="min-w-0 font-mono text-[12.5px] text-[var(--muted)] [overflow-wrap:anywhere]">{id}</code>
          {stepper}
        </div>
        <h2 className="m-0 text-[18px] font-semibold tracking-[-0.02em] [overflow-wrap:anywhere]">{finding.title}</h2>
        <p className={PROSE}>{finding.explanation}</p>
      </header>

      <Part title="Source">
        {finding.locations.length === 0 && <p className={MUTED}>This finding has no source location.</p>}
        {finding.locations.map((anchor, index) => (
          <Source key={index} anchor={anchor} cut={excerpt(steps, placed, 'location', index, anchor)} />
        ))}
      </Part>

      {finding.evidence.length > 0 && (
        <Part title="Supporting source">
          {finding.evidence.map((anchor, index) => (
            <Source key={index} anchor={anchor} cut={excerpt(steps, placed, 'evidence', index, anchor)} />
          ))}
        </Part>
      )}

      {finding.remediation && (
        <Part title="Suggested change">
          <p className={PROSE}>{finding.remediation.explanation}</p>
          {edit && replaced && (
            <div data-suggestion className="grid gap-2">
              {'why' in replaced && <p className={MUTED}>{replaced.why}</p>}
              <CodeBlock
                code={[...removed.map(({ text }) => text), ...added].join('\n')}
                language={languageOfPath(edit.location.path)}
                label={`${edit.location.path}:${lineRange(edit.location)}`}
                gutter={[
                  ...removed.map(({ no }): GutterLine => ({ no: `− ${no}`, mark: 'del' })),
                  ...added.map((): GutterLine => ({ no: '+', mark: 'add' })),
                ]}
              />
              <p className={cn(MUTED, 'flex flex-wrap items-center gap-2')}>
                Not applied. Wyrd never edits source.
                <CopyButton text={edit.replacement} label="Copy replacement" className={cn(LINK, 'text-[13px]')} />
              </p>
            </div>
          )}
        </Part>
      )}

      <Feedback
        key={id}
        executionId={details.execution_id}
        resultId={resultId}
        source={selected.source}
        finding={id}
        cursor={feedbackCursor}
        onCursor={onFeedbackCursor}
      />
    </div>
  );
}

/* ── Feedback ──────────────────────────────────────────────────────────── */

function Feedback({
  executionId,
  resultId,
  source: { step, item },
  finding,
  cursor,
  onCursor,
}: {
  readonly executionId: string;
  readonly resultId: string | null;
  readonly source: ReportSource;
  readonly finding: string;
  readonly cursor: string | undefined;
  readonly onCursor: (cursor: string) => void;
}) {
  const { tenant, principal_id } = useTenantSession();
  const target = { step, ...(item != null && { item }), finding };
  const read = useQuery(executionFeedbackQueryOptions(tenant, principal_id, executionId, resultId, { ...target, ...(cursor && { cursor }) }));
  const next = read.data?.next_cursor;
  return (
    <Part title="Your feedback">
      {read.error ? (
        <ProblemNotice problem={shownProblem(read.error)} title="Feedback unavailable" />
      ) : read.isPending ? (
        <p className={MUTED}>Loading feedback…</p>
      ) : (
        <div data-feedback-panel="ready" className="grid gap-3">
          <FeedbackForm key={read.data.mine?.revision ?? 0} executionId={executionId} target={target} mine={read.data.mine ?? null} />
          {read.data.others.length > 0 && (
            <ul aria-label="Other reviewers" className="m-0 grid list-none gap-2 border-t border-[var(--border)] p-0 pt-3">
              {read.data.others.map((each) => (
                <li key={`${each.author.principal_kind}/${each.author.principal_id}`}>
                  <b className="font-semibold">{ASSESSMENTS[each.assessment]}</b>{' '}
                  <span className={MUTED}>
                    {fmtCode(each.author.principal_kind)} <code className="font-mono text-[12.5px]">{each.author.principal_id}</code>
                  </span>
                  {each.note && <p className={PROSE}>{each.note}</p>}
                </li>
              ))}
            </ul>
          )}
          {next && (
            <div>
              <Button type="button" size="xs" onClick={() => onCursor(next)}>
                Next feedback page
              </Button>
            </div>
          )}
        </div>
      )}
    </Part>
  );
}

/** The reader's one current assessment of a finding; the server refuses a change made over a newer one. */
function FeedbackForm({
  executionId,
  target,
  mine,
}: {
  readonly executionId: string;
  readonly target: { readonly step: string; readonly item?: number; readonly finding: string };
  readonly mine: FindingFeedback | null;
}) {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const [assessment, setAssessment] = useState<FindingAssessment | null>(mine?.assessment ?? null);
  const [note, setNote] = useState(mine?.note ?? '');
  const reread = () => client.invalidateQueries({ queryKey: queryKeys.executionFeedbackPrefix(tenant, principal_id, executionId) });
  const save = useMutation({
    mutationFn: (choice: FindingAssessment) =>
      putExecutionFeedback(tenant, executionId, {
        target,
        assessment: choice,
        ...(note.trim() && { note: note.trim() }),
        ...(mine && { expected_revision: mine.revision }),
      }),
    onSuccess: reread,
  });
  const problem = save.error && shownProblem(save.error);
  // Characters as the server counts them; a native `maxlength` would count UTF-16 units.
  const length = [...note.trim()].length;
  const changed = assessment !== (mine?.assessment ?? null) || note.trim() !== (mine?.note ?? '');

  function submit(event: FormEvent) {
    event.preventDefault();
    if (assessment && !save.isPending) save.mutate(assessment);
  }

  return (
    <form onSubmit={submit} className="grid gap-2.5" aria-label="Your feedback">
      <div role="group" aria-label="Is this finding right?" className="flex flex-wrap gap-2">
        {(Object.keys(ASSESSMENTS) as FindingAssessment[]).map((each) => (
          <Button
            key={each}
            type="button"
            size="sm"
            aria-pressed={assessment === each}
            disabled={save.isPending}
            onClick={() => setAssessment(each)}
            className={cn(assessment === each && 'border-[var(--declare)] bg-[var(--declare-soft)] text-[var(--declare)]')}
          >
            {ASSESSMENTS[each]}
          </Button>
        ))}
      </div>
      <Textarea
        aria-label="Feedback note"
        placeholder="Add a note (optional)"
        rows={2}
        value={note}
        disabled={save.isPending}
        aria-invalid={length > MAX_NOTE || undefined}
        onChange={(event) => setNote(event.currentTarget.value)}
      />
      {length > MAX_NOTE && (
        <p role="alert" className="m-0 text-[13px] text-[var(--danger-text)]">
          The note has {fmtNumber(length)} characters. Keep it to {fmtNumber(MAX_NOTE)}.
        </p>
      )}
      <div className="flex flex-wrap items-center gap-3">
        <Button type="submit" size="sm" variant="primary" disabled={!assessment || !changed || length > MAX_NOTE || save.isPending}>
          {save.isPending ? 'Saving…' : 'Save feedback'}
        </Button>
        {mine && (
          <span role="status" data-feedback-saved={mine.assessment} className={MUTED}>
            {ASSESSMENTS[mine.assessment]}, saved {fmtTimestamp(mine.updated_at, readTimeZoneMode())}
          </span>
        )}
      </div>
      {problem &&
        (problem.status === 409 ? (
          <Refused problem={problem}>
            This assessment changed after you opened it.{' '}
            <button type="button" className={cn(LINK, 'text-[14px]')} onClick={() => void reread()}>
              Load the saved one
            </button>
          </Refused>
        ) : (
          <Refused problem={problem} />
        ))}
      <p className={MUTED}>Stays in Wyrd. It does not change the report or its verdict, and is not posted to GitHub.</p>
    </form>
  );
}

/* ── Report ────────────────────────────────────────────────────────────── */

/** How many findings of each severity a report holds, most severe first; absent severities are left out. */
export function SeverityTally({ findings }: { readonly findings: readonly Finding[] }) {
  return (
    <span data-severity-tally className="inline-flex flex-wrap items-center gap-x-3 gap-y-1">
      {SEVERITIES.map((severity) => {
        const count = findings.filter((each) => each.severity === severity).length;
        return (
          count > 0 && (
            <span key={severity} className={cn('text-[13px] font-medium', SEVERITY[severity].ink)}>
              <span aria-hidden="true">{SEVERITY[severity].glyph}</span> {count} {severity}
            </span>
          )
        );
      })}
    </span>
  );
}

/** Findings under the file of their first location, so one with several is listed once. */
function byFile(findings: readonly Finding[]): readonly (readonly [string, readonly Finding[]])[] {
  const files = new Map<string, Finding[]>();
  for (const finding of findings) {
    const file = finding.locations[0]?.path ?? UNPLACED;
    const listed = files.get(file);
    if (listed) listed.push(finding);
    else files.set(file, [finding]);
  }
  const unplaced = files.get(UNPLACED);
  if (unplaced) {
    files.delete(UNPLACED);
    files.set(UNPLACED, unplaced);
  }
  return [...files];
}

function matches(finding: Finding, needle: string): boolean {
  return [finding.id, finding.title, ...finding.locations.map(({ path }) => path)].some((each) => each.toLowerCase().includes(needle));
}

/** A whole report: its summary and coverage, its findings by file, and the one being read. */
export function CodeReviewReport({
  details,
  resultId,
  finding,
  feedbackCursor,
  onFinding,
  onFeedbackCursor,
}: {
  readonly details: VerificationDetails;
  readonly resultId: string | null;
  readonly finding?: string;
  readonly feedbackCursor?: string;
  readonly onFinding: (id: string | undefined) => void;
  readonly onFeedbackCursor: (cursor: string) => void;
}) {
  const selected = useMemo(() => selectReport(details), [details]);
  const [severity, setSeverity] = useState<Severity | 'all'>('all');
  const [query, setQuery] = useState('');
  if (selected.state !== 'selected') {
    return (
      <div data-report-state={selected.state} className="p-5">
        <Notice title="No report to read" detail={`${selected.why} The verdict is recorded separately.`} />
      </div>
    );
  }

  const { report, source } = selected;
  const { coverage, findings } = report;
  const needle = query.trim().toLowerCase();
  const files = byFile(findings.filter((each) => (severity === 'all' || each.severity === severity) && matches(each, needle)));
  const ordered = files.flatMap(([, listed]) => listed);
  const position = ordered.findIndex(({ id }) => id === finding);
  const step = (label: string, by: -1 | 1) => {
    const to = ordered[position + by];
    const Icon = by < 0 ? ChevronUp : ChevronDown;
    return (
      <Button type="button" size="xs" aria-label={label} title={label} disabled={!to} onClick={() => to && onFinding(to.id)} className="w-7 px-0">
        <Icon size={15} aria-hidden="true" />
      </Button>
    );
  };

  return (
    <div data-report-source-step={source.step} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div className="grid gap-2 border-b border-[var(--border)] px-5 py-3 max-[740px]:px-3">
        <p className={PROSE}>{report.summary}</p>
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
          <Badge tone={coverage.complete ? 'ok' : 'warn'}>
            <span data-coverage={coverage.complete ? 'complete' : 'incomplete'}>
              {coverage.complete ? 'Complete coverage' : 'Incomplete coverage'}
            </span>
          </Badge>
          <span className={MUTED}>
            From step <code className="font-mono text-[12.5px]">{sourceText(source)}</code>
          </span>
        </div>
        {coverage.limitations.length > 0 && (
          <ul aria-label="Coverage limitations" className="m-0 pl-5 text-[13px]">
            {coverage.limitations.map((each) => (
              <li key={each}>{each}</li>
            ))}
          </ul>
        )}
      </div>

      {findings.length === 0 ? (
        <div className="grid gap-4 p-5">
          {finding && <FindingReader {...{ details, resultId, selected, onFeedbackCursor }} id={finding} />}
          <p data-no-findings className="m-0 text-[14px]">
            <b className="font-semibold">No findings in this report.</b>{' '}
            {coverage.complete
              ? 'An empty report is review content, not a verdict.'
              : 'Coverage is incomplete, so this is not a clean review.'}
          </p>
        </div>
      ) : (
        <div className="grid min-h-0 flex-1 lg:grid-cols-[minmax(260px,36%)_minmax(0,1fr)]">
          <nav aria-label="Findings" className={cn('min-w-0 border-[var(--border)] lg:border-r', finding && 'max-lg:hidden')}>
            <div className="grid gap-2 border-b border-[var(--border)] p-3">
              <Segmented
                label="Severity"
                value={severity}
                onChange={setSeverity}
                options={[
                  { value: 'all', label: `All ${findings.length}` },
                  ...SEVERITIES.flatMap((each) => {
                    const count = findings.filter((one) => one.severity === each).length;
                    return count > 0 ? [{ value: each, label: `${fmtCode(each)} ${count}` }] : [];
                  }),
                ]}
              />
              <SearchInput label="Find by file, title or ID" value={query} onChange={setQuery} />
            </div>
            {ordered.length === 0 && <p className={cn(MUTED, 'p-3')}>No finding matches.</p>}
            {files.map(([file, listed]) => (
              <section key={file} aria-label={file}>
                <h3 className="m-0 flex justify-between gap-3 border-b border-[var(--border-soft)] bg-[var(--surface-2)] px-3 py-1.5 text-[12.5px] font-medium">
                  <span className={cn('min-w-0 [overflow-wrap:anywhere]', file !== UNPLACED && 'font-mono')}>{file}</span>
                  <span className="text-[var(--muted)]">{listed.length}</span>
                </h3>
                {listed.map((each) => (
                  <button
                    key={each.id}
                    type="button"
                    data-finding-button={each.id}
                    aria-current={each.id === finding ? 'true' : undefined}
                    onClick={() => onFinding(each.id)}
                    className={cn(
                      'grid w-full cursor-pointer gap-0.5 border-0 border-b border-[var(--border-soft)] bg-transparent px-3 py-2 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
                      each.id === finding && 'bg-[var(--selected)]',
                      FOCUS,
                      'focus-visible:-outline-offset-2',
                    )}
                  >
                    <span className="font-medium [overflow-wrap:anywhere]">{each.title}</span>
                    <span className="flex gap-2 text-[12.5px]">
                      <SeverityMark severity={each.severity} />
                      {each.locations[0] && <span className="text-[var(--muted)]">Line {lineRange(each.locations[0])}</span>}
                    </span>
                  </button>
                ))}
              </section>
            ))}
          </nav>
          <article aria-label="Finding" className={cn('min-w-0 p-5 max-[740px]:p-3', !finding && 'max-lg:hidden')}>
            {finding ? (
              <>
                <Button type="button" size="xs" variant="ghost" onClick={() => onFinding(undefined)} className="mb-3 lg:hidden">
                  <ArrowLeft size={13} aria-hidden="true" />
                  All findings
                </Button>
                <FindingReader
                  {...{ details, resultId, selected, feedbackCursor, onFeedbackCursor }}
                  id={finding}
                  stepper={
                    <span className="ml-auto inline-flex items-center gap-1.5 text-[13px] text-[var(--muted)]">
                      {position >= 0 && `${position + 1} of ${ordered.length}`}
                      {step('Previous finding', -1)}
                      {step('Next finding', 1)}
                    </span>
                  }
                />
              </>
            ) : (
              <p className={MUTED}>Choose a finding to read its source and feedback.</p>
            )}
          </article>
        </div>
      )}
    </div>
  );
}
