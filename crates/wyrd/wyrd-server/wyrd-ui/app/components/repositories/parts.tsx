/** The small pieces the Repositories pages share: page body spacing, intent links, fact badges, problems and the dense table. */
import type { ReactNode } from 'react';
import { Link } from 'react-router';
import type { ActionIntent, ActionProps, ActionState, IntentLink, Problem } from 'wyrd-ai-ui/contract';
import { EXECUTION_MARKS } from 'wyrd-ai-ui/loaders';
import { Badge, Notice, cn } from '~/components/ui/primitives';

/** The padded column under a page's `PageHeader`. */
export const BODY = 'flex flex-col gap-4 px-6 py-5 pb-8';
const FOCUS = 'focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]';
/** A text link, or a button that reads as one. */
export const LINK = cn(
  'cursor-pointer border-0 bg-transparent p-0 text-left text-[13px] font-medium text-[var(--declare)] no-underline hover:underline disabled:cursor-not-allowed disabled:opacity-50',
  FOCUS
);
/** An anchor or copy control drawn as the default `Button`. */
export const CONTROL = cn(
  'inline-flex h-8 cursor-pointer items-center gap-1.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 text-[13px] font-medium whitespace-nowrap text-[var(--text)] no-underline hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-50',
  FOCUS
);
export const MONO = 'font-mono text-[12.5px]';
export const SUB = 'block text-[12px] text-[var(--muted)]';
export const NOTE = 'm-0 max-w-[80ch] text-[12.5px] text-[var(--muted)]';
export const TD = 'px-4 py-2.5 align-top text-[13px] text-[var(--text)]';
/** A numeric cell: right-aligned under a `right` column of `DataTable`. */
export const NUM = cn(TD, 'text-right font-mono text-[12.5px] tabular-nums whitespace-nowrap');

/**
 * One navigation: a real link where the host's `link` routes the intent, else a
 * button that emits it. `document` loads pages this app does not route yet.
 */
export function IntentNav({
  intent,
  link,
  onaction,
  document = false,
  className = LINK,
  title,
  current,
  children,
}: {
  intent: ActionIntent;
  link?: IntentLink;
  onaction?: ActionProps['onaction'];
  document?: boolean;
  className?: string;
  title?: string;
  current?: boolean;
  children: ReactNode;
}) {
  const href = link?.(intent);
  const shared = { className, title, 'aria-current': current ? ('true' as const) : undefined };
  if (!href) {
    return (
      <button type="button" disabled={!onaction} onClick={() => onaction?.(intent)} {...shared}>
        {children}
      </button>
    );
  }
  return (
    // Opening an execution or a Card leaves the page; every other intent changes this page's view in place.
    <Link to={href} reloadDocument={document} preventScrollReset={intent.name !== 'record.open' && intent.name !== 'report.open' && intent.name !== 'card.open'} {...shared}>
      {children}
    </Link>
  );
}

/** A glyph and a word toned by token: how access, readiness and binding facts read. */
export function Fact({ glyph, word, tone }: { glyph: string; word: string; tone: 'ok' | 'warn' | 'danger' | 'muted' }) {
  return (
    <Badge tone={tone === 'muted' ? 'neutral' : tone}>
      <span aria-hidden="true">{glyph}</span>
      {word}
    </Badge>
  );
}

const MARK_TONES = { text: 'neutral', muted: 'neutral', run: 'declare', ok: 'ok', warn: 'warn', danger: 'danger' } as const;

/** One recorded execution status or verdict, with the glyph and word `EXECUTION_MARKS` gives it. */
export function ExecutionMark({ value }: { value: string }) {
  const [glyph, word, tone] = EXECUTION_MARKS[value] ?? (['', value, 'text'] as const);
  return (
    <Badge tone={MARK_TONES[tone]}>
      {glyph && <span aria-hidden="true">{glyph}</span>}
      {word}
    </Badge>
  );
}

/** A refused or failed read as the server's stable problem. */
export function ProblemNotice({ problem }: { problem: Problem }) {
  return <Notice tone="danger" title={problem.title} detail={problem.detail} code={problem.code} remediation={problem.remediation} />;
}

/** The refusal of a host action; a navigation that worked says nothing. */
export function ActionNotice({ state }: { state?: ActionState }) {
  if (state?.state === 'denied' || state?.state === 'error') return <ProblemNotice problem={state.problem} />;
  if (state?.state === 'unavailable') return <Notice tone="warn" title={state.reason} />;
  return null;
}

/** A dense table in a labeled horizontal scroll region. `right` names the columns whose headers align right, over numeric cells; `className` overrides the table's minimum width. */
export function DataTable({ label, columns, right = [], className, children }: { label: string; columns: readonly string[]; right?: readonly string[]; className?: string; children: ReactNode }) {
  return (
    <div role="region" aria-label={label} tabIndex={0} className={cn('overflow-x-auto', FOCUS)}>
      <table className={cn('w-full min-w-[640px] border-collapse text-left', className)}>
        <thead>
          <tr className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]/50">
            {columns.map((column) => (
              <th key={column} scope="col" className={cn('px-4 py-2 text-[11.5px] font-medium whitespace-nowrap text-[var(--muted)]', right.includes(column) && 'text-right')}>
                {column}
              </th>
            ))}
          </tr>
        </thead>
        <tbody className="divide-y divide-[var(--border-soft)]">{children}</tbody>
      </table>
    </div>
  );
}
