import type { ReactNode } from 'react';

/** Class strings the Query workbench's panels share, so its tables, hints and tree rows read as one surface. */
export const EYEBROW = 'm-0 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]';
export const HINT = 'm-0 font-mono text-[11px] text-[var(--muted)] [overflow-wrap:anywhere]';
export const FOCUS = 'focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]';
export const SIDE_HEAD = 'flex shrink-0 items-center justify-between gap-2 border-b border-[var(--border)] px-3.5 py-2.5';
export const TABLE = 'w-full border-collapse font-mono text-[12px] tabular-nums [&_tr:last-child>td]:border-b-0';
export const TH = 'border-b border-[var(--border)] px-4 py-2 text-left text-[11px] font-normal uppercase tracking-[0.06em] text-[var(--muted)]';
export const TD = 'border-b border-[var(--border-soft)] px-4 py-2 text-[var(--text)] [overflow-wrap:anywhere]';
export const NOTE = 'm-0 px-4 py-3.5 text-[12px] text-[var(--muted)]';
export const CODE =
  'm-4 rounded-[2px] border border-[var(--border)] bg-[var(--nav-surface)] px-3 py-2.5 font-mono text-[12px] leading-[1.6] whitespace-pre-wrap text-[var(--text)] [overflow-wrap:anywhere]';

/** One machine-shaped `KeyValueList` row. */
export const kv = (label: string, value: ReactNode) => ({ label, value, mono: true });

/** A heading between two parts of one `Section` body. */
export function SubHead({ title, detail }: { title: string; detail?: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 border-y border-[var(--border-soft)] px-4 py-2">
      <span className={EYEBROW}>{title}</span>
      {detail !== undefined && <span className={HINT}>{detail}</span>}
    </div>
  );
}
