/**
 * The one place a component says there is nothing to draw and why. The state
 * word is always written beside its glyph; `code` is the server's stable Wyrd
 * error code verbatim.
 */
import type { Problem } from '../contract.js';
import './EmptyState.css';

interface Props {
  state: 'loading' | 'empty' | 'denied' | 'error';
  /** What is missing or failed; defaults to the problem's title. */
  title?: string;
  detail?: string;
  problem?: Problem;
}

const WORDS = { loading: 'Loading', empty: 'Empty', denied: 'Not authorized', error: 'Error' } as const;
const GLYPHS = { loading: '●', empty: '○', denied: '!', error: '✕' } as const;

export default function EmptyState({ state, title, detail, problem }: Props) {
  const heading = title ?? problem?.title;
  const body = detail ?? problem?.detail;
  return (
    <div
      className="wyrd-empty-state"
      data-state={state}
      role={state === 'loading' ? 'status' : 'note'}
      aria-busy={state === 'loading' ? 'true' : undefined}
    >
      <span className="wyrd-empty-state-word">
        <span aria-hidden="true">{GLYPHS[state]}</span> {WORDS[state]}
      </span>
      {heading && <strong className="wyrd-empty-state-title">{heading}</strong>}
      {body && <p className="wyrd-empty-state-detail">{body}</p>}
      {problem && <code className="wyrd-empty-state-code">{problem.code}</code>}
    </div>
  );
}
