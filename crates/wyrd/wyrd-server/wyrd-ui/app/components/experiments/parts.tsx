/**
 * Small presentation owners every Experiment view shares: a status as glyph
 * and word, an exact Card reference, a refused read's problem, and a link
 * that moves the workspace through its URL state.
 */
import type { AnchorHTMLAttributes, MouseEvent, ReactNode } from 'react';
import type { CardRef } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/contract';
import type { ExperimentUrlState, Navigation } from './types';

/** Status is always glyph + word; hue is never the only channel. */
const STATUS: Record<string, readonly [string, string, string]> = {
  running: ['●', 'Running', 'c-run'],
  finished: ['✓', 'Finished', 'c-ok'],
  failed: ['✕', 'Failed', 'c-danger'],
  killed: ['■', 'Killed', 'c-muted'],
  active: ['✓', 'Active', 'c-ok'],
  pass: ['✓', 'Pass', 'c-ok'],
  fail: ['✕', 'Fail', 'c-danger'],
  inconclusive: ['?', 'Inconclusive', 'c-warn'],
  none: ['○', 'No judgment', 'c-muted'],
};

export function Status({ status }: { status: string }) {
  const [glyph, word, tone] = STATUS[status] ?? ['○', status, 'c-muted'];
  return (
    <span className={`st ${tone}`} data-status={status}>
      <span className="glyph" aria-hidden="true">
        {glyph}
      </span>
      <span className="c-text">{word}</span>
    </span>
  );
}

/** An exact Card reference: kind, name and one version. */
export function Ref({ card }: { card: Pick<CardRef, 'kind' | 'name' | 'version'> }) {
  return (
    <span className="ident">
      <span className="kt">{card.kind}</span>
      <span className="mono small">
        {card.name}@{card.version}
      </span>
    </span>
  );
}

/** A refused or failed read: its stable code, title and remediation, never a raw message. */
export function ProblemState({ problem, children }: { problem: Problem; children?: ReactNode }) {
  return (
    <div className="state err" role="alert" data-state="error" data-code={problem.code}>
      <b>
        <span aria-hidden="true">✕</span> {problem.title}
      </b>
      {problem.detail && <p>{problem.detail}</p>}
      {problem.remediation && <p className="small">{problem.remediation}</p>}
      <span className="mono small">{problem.code}</span>
      {children}
    </div>
  );
}

export function Loading({ what }: { what: string }) {
  return (
    <div className="state" role="status" data-state="loading">
      <b>Reading {what}…</b>
    </div>
  );
}

/** Whether a click asks the browser for a new tab or window, which a link must keep. */
const modified = (event: MouseEvent) => event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey;

/** A real link to `patch`; a plain click moves the workspace in place. */
export function MoveLink({ nav, patch, children, ...rest }: { nav: Navigation; patch: Partial<ExperimentUrlState>; children: ReactNode } & Omit<AnchorHTMLAttributes<HTMLAnchorElement>, 'href' | 'onClick'>) {
  return (
    <a
      {...rest}
      href={nav.href(patch)}
      onClick={(event) => {
        if (modified(event)) return;
        event.preventDefault();
        nav.go(patch);
      }}
    >
      {children}
    </a>
  );
}

/** A recorded number at six significant digits, its exact value on hover; absent reads `—`. */
export function Num({ value }: { value: number | undefined }) {
  if (value === undefined) return <span className="muted">—</span>;
  const shown = Number.isInteger(value) ? String(value) : String(Number(value.toPrecision(6)));
  return (
    <span className="num" title={shown === String(value) ? undefined : String(value)}>
      {shown}
    </span>
  );
}

/** A UTC instant as `YYYY-MM-DD HH:MM:SS`. */
export function utc(instant: string): string {
  const ms = Date.parse(instant);
  return Number.isNaN(ms) ? instant : new Date(ms).toISOString().slice(0, 19).replace('T', ' ');
}

/** A duration in whole seconds as `Hh Mm Ss`, dropping leading zero units. */
export function duration(seconds: number): string {
  const s = Math.max(0, Math.round(seconds));
  const [h, m] = [Math.floor(s / 3600), Math.floor((s % 3600) / 60)];
  return h ? `${h}h ${m}m` : `${m}m ${String(s % 60).padStart(2, '0')}s`;
}
