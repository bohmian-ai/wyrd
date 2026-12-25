/** How a verdict, requirement outcome or execution status is drawn everywhere. */
import { CircleCheck, CircleDashed, CircleSlash, CircleX, Clock, type LucideIcon } from 'lucide-react';
import { cn } from '@spa/components/ui/core';
import { fmtCode } from '@spa/lib/format';

/** The glyph and ink of each recorded outcome or status. */
export const OUTCOMES: Readonly<Record<string, { readonly Icon: LucideIcon; readonly ink: string }>> = {
  passed: { Icon: CircleCheck, ink: 'text-[var(--ok-text)]' },
  succeeded: { Icon: CircleCheck, ink: 'text-[var(--ok-text)]' },
  failed: { Icon: CircleX, ink: 'text-[var(--danger-text)]' },
  errored: { Icon: CircleX, ink: 'text-[var(--danger-text)]' },
  timed_out: { Icon: Clock, ink: 'text-[var(--danger-text)]' },
  inconclusive: { Icon: CircleSlash, ink: 'text-[var(--warn-text)]' },
  waiting: { Icon: Clock, ink: 'text-[var(--warn-text)]' },
};
/** Drawn for a state with no outcome yet. */
export const NO_OUTCOME = { Icon: CircleDashed, ink: 'text-[var(--muted)]' };

/** An outcome or status as a glyph and a word, so color never carries it alone. */
export function Outcome({
  value,
  label,
  className,
}: {
  readonly value: string;
  readonly label?: string;
  readonly className?: string;
}) {
  const { Icon, ink } = OUTCOMES[value] ?? NO_OUTCOME;
  return (
    <span className={cn('inline-flex shrink-0 items-center gap-1.5 text-[13px] font-medium whitespace-nowrap', ink, className)}>
      <Icon size={16} aria-hidden="true" className="shrink-0" />
      {label ?? fmtCode(value)}
    </span>
  );
}
