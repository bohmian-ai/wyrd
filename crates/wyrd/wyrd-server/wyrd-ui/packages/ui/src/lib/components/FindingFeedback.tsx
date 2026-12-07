/**
 * Structured feedback on one exact finding of the selected report: the
 * reader's own current assessment, one required choice and an optional note,
 * and other authors' assessments as the server returns them. Saving is a host
 * action; the server decides who may save, keeps one current assessment per
 * author and refuses a stale change. It is not a comment thread and never
 * changes the report, its verdict or GitHub delivery.
 */
import { useEffect, useRef, useState, type FormEvent } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { ActionProps } from '../contract.js';
import type { Part } from '../execution.js';
import ActionNote from './ActionNote.js';
import './FindingFeedback.css';

interface Props extends ActionProps {
  execution_id: string;
  target: CardTypes.FindingTarget;
  /** The feedback read of this finding. */
  page?: Part<CardTypes.FindingFeedbackPage>;
}

const NAME = 'finding.feedback';
const ASSESSMENTS: Record<CardTypes.FindingAssessment, string> = { correct: 'Correct', incorrect: 'Incorrect', not_actionable: 'Not actionable' };
/** The longest note the server keeps. */
const NOTE = 2000;

const who = (author: CardTypes.FeedbackAuthor) => `${author.principal_kind.replaceAll('_', ' ')} ${author.principal_id}${author.delegation?.length ? ' (delegated)' : ''}`;

const P = 'wyrd-finding-feedback';

export default function FindingFeedback({ execution_id, target, page, actions = {}, onaction }: Props) {
  const read = page?.state === 'populated' ? page.data : undefined;
  const mine = read?.mine ?? undefined;
  const act = actions[NAME];
  const busy = act?.state === 'pending';
  const readOnly = !onaction || act?.state === 'unavailable' || act?.state === 'denied';
  const id = `feedback-${target.step}-${target.item ?? ''}-${target.finding}`.replace(/[^a-z0-9-]+/gi, '-');
  const exact = `${execution_id} · ${target.item == null ? `steps.${target.step}.output` : `steps.${target.step}.output[${target.item}]`} · ${target.finding}`;

  const [editing, setEditing] = useState(false);
  const [choice, setChoice] = useState<CardTypes.FindingAssessment | ''>('');
  const [note, setNote] = useState('');
  const [error, setError] = useState('');
  /** Where focus moves once the next render has drawn it. */
  const [focus, setFocus] = useState<{ readonly on: 'first' | 'saved' }>();
  const first = useRef<HTMLInputElement>(null);
  const saved = useRef<HTMLDivElement>(null);
  const sent = useRef(false);

  const form = !readOnly && (!mine || editing);
  // Unicode scalar values, as the server counts them; a native maxlength counts UTF-16 units and would cut astral text short.
  const length = [...note.trim()].length;
  const long = length > NOTE;

  useEffect(() => {
    if (focus) (focus.on === 'saved' ? saved : first).current?.focus();
  }, [focus]);

  // Only this form's own save answers it: a success closes the form and moves focus to the stored assessment.
  useEffect(() => {
    const answer = act?.state;
    if (!sent.current || answer === undefined || answer === 'pending') return;
    sent.current = false;
    if (answer === 'success') {
      setEditing(false);
      setFocus({ on: 'saved' });
    }
  }, [act]);

  function change() {
    if (!mine) return;
    setChoice(mine.assessment);
    setNote(mine.note ?? '');
    setError('');
    setEditing(true);
    setFocus({ on: 'first' });
  }

  function submit(event: FormEvent<HTMLFormElement>) {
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
    onaction?.({ name: NAME, input: { execution_id, target, assessment: choice, ...(trimmed ? { note: trimmed } : {}), ...(mine ? { expected_revision: mine.revision } : {}) } });
  }

  return (
    <div className={P} data-feedback="">
      <span className={`${P}-label`}>Your feedback</span>
      {page?.state === 'denied' || page?.state === 'error' ? (
        <p className={`${P}-text ${P}-note`} role="status">
          Feedback on this finding could not be read: {page.problem.title} <span className={`${P}-mono`}>{page.problem.code}</span>
        </p>
      ) : read ? (
        <>
          {mine && !editing && (
            <>
              <div className={`${P}-saved`} tabIndex={-1} ref={saved} role="status" data-feedback-saved="">
                <p className={`${P}-text`}>
                  <b data-feedback-assessment={mine.assessment}>{ASSESSMENTS[mine.assessment]}</b>{' '}
                  <span className={`${P}-small ${P}-muted`}>
                    · revision {mine.revision} · saved {mine.updated_at}
                  </span>
                </p>
                {mine.note ? (
                  <p className={`${P}-text ${P}-prose`} data-feedback-note="">
                    {mine.note}
                  </p>
                ) : (
                  <p className={`${P}-text ${P}-small ${P}-muted`}>No note.</p>
                )}
                <p className={`${P}-text ${P}-small ${P}-muted`}>
                  For{' '}
                  <span className={`${P}-mono`} data-feedback-target="">
                    {exact}
                  </span>
                  .
                </p>
              </div>
              {!readOnly && (
                <button type="button" className={`${P}-button ${P}-link`} onClick={change}>
                  Change feedback
                </button>
              )}
            </>
          )}
          {form ? (
            <form className={`${P}-form`} onSubmit={submit} noValidate data-feedback-form="">
              <fieldset className={`${P}-fieldset`} aria-describedby={error ? `${id}-error` : undefined}>
                <legend className={`${P}-small`}>
                  Is this finding right? <span className={`${P}-muted`}>Required.</span>
                </legend>
                <div className={`${P}-choices`}>
                  {(Object.entries(ASSESSMENTS) as [CardTypes.FindingAssessment, string][]).map(([value, word], index) => (
                    <label key={value} className={`${P}-choice`}>
                      <input
                        className={`${P}-input`}
                        type="radio"
                        name={id}
                        value={value}
                        checked={choice === value}
                        onChange={() => setChoice(value)}
                        ref={index === 0 ? first : undefined}
                        disabled={busy}
                      />
                      {word}
                    </label>
                  ))}
                </div>
              </fieldset>
              {error && (
                <p className={`${P}-text ${P}-error ${P}-small`} id={`${id}-error`} role="alert">
                  <span aria-hidden="true">✕</span> {error}
                </p>
              )}
              <label className={`${P}-small ${P}-muted`}>
                Note (optional)
                <textarea className={`${P}-textarea`} rows={2} value={note} onChange={(event) => setNote(event.target.value)} disabled={busy} aria-invalid={long ? 'true' : undefined}></textarea>
              </label>
              {long && (
                <p className={`${P}-text ${P}-error ${P}-small`} role="alert">
                  <span aria-hidden="true">✕</span> The note is {length} characters; the server keeps at most {NOTE}.
                </p>
              )}
              <div className={`${P}-row`}>
                <button type="submit" className={`${P}-button ${P}-primary`} disabled={busy} aria-busy={busy ? 'true' : undefined}>
                  {busy ? 'Submitting feedback…' : 'Submit feedback'}
                </button>
                {editing && (
                  <button type="button" className={`${P}-button ${P}-link`} disabled={busy} onClick={() => setEditing(false)}>
                    Keep saved feedback
                  </button>
                )}
              </div>
              <p className={`${P}-text ${P}-small ${P}-muted`}>Stays in Wyrd: it is not posted to GitHub and does not change this report, its verdict or its delivery.</p>
            </form>
          ) : !mine ? (
            <p className={`${P}-text ${P}-note`} data-feedback-readonly="">
              No feedback of yours on this finding. You can read feedback here; saving it needs executions:write on this execution's Repository or Service.
            </p>
          ) : null}
          {readOnly && mine && (
            <p className={`${P}-text ${P}-note ${P}-small`} data-feedback-readonly="">
              Read only: saving feedback needs executions:write on this execution's Repository or Service.
            </p>
          )}
          <ActionNote state={act} />
          {read.others.length > 0 && (
            <div className="others" data-feedback-others="">
              <span className={`${P}-label`}>
                Other reviewers · {read.others.length}
                {read.next_cursor ? '+' : ''}
              </span>
              <ul className={`${P}-list`}>
                {read.others.map((each) => (
                  <li key={`${each.author.principal_kind}/${each.author.principal_id}`}>
                    <b>{ASSESSMENTS[each.assessment]}</b>{' '}
                    <span className={`${P}-small ${P}-muted ${P}-mono`}>
                      {who(each.author)} · revision {each.revision}
                    </span>
                    {each.note && <p className={`${P}-text ${P}-prose`}>{each.note}</p>}
                  </li>
                ))}
              </ul>
              {read.next_cursor && (
                <button
                  type="button"
                  className={`${P}-button ${P}-link`}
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
