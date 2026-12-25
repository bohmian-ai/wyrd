/** Small pieces every Card view shares. */
import { useState, type ReactNode } from 'react';
import { Check, Copy } from 'lucide-react';
import { FOCUS, StatusBadge, cn } from '@spa/components/ui/core';
import { fmtCode } from '@spa/lib/format';

const PHASES: Readonly<Record<string, 'ok' | 'danger'>> = { active: 'ok', failed: 'danger' };

/** A Card version's lifecycle status in words and a glyph. */
export function Lifecycle({ phase }: { readonly phase: string }) {
  return (
    <StatusBadge tone={PHASES[phase.toLowerCase()] ?? 'neutral'} className="text-[13px]">
      {fmtCode(phase.toLowerCase())}
    </StatusBadge>
  );
}

/** Copies `text`; the check, or the refused label, says what happened. */
export function CopyIcon({ text, label }: { readonly text: string; readonly label: string }) {
  const [said, setSaid] = useState<'Copied' | 'Copy refused'>();
  const Icon = said === 'Copied' ? Check : Copy;
  return (
    <button
      type="button"
      aria-label={said ?? label}
      title={said ?? label}
      onClick={() => {
        void navigator.clipboard.writeText(text).then(
          () => setSaid('Copied'),
          () => setSaid('Copy refused'),
        );
        setTimeout(() => setSaid(undefined), 1500);
      }}
      className={cn(
        'inline-flex shrink-0 cursor-pointer rounded-sm border-0 bg-transparent p-0.5 text-[var(--muted)] hover:text-[var(--declare)]',
        FOCUS,
      )}
    >
      <Icon size={13} aria-hidden="true" />
    </button>
  );
}

/** One titled band of a Card's Overview, full width with a rule below. */
export function Band({
  title,
  count,
  icon,
  actions,
  children,
  className,
}: {
  readonly title: string;
  readonly count?: number;
  readonly icon?: ReactNode;
  readonly actions?: ReactNode;
  readonly children: ReactNode;
  readonly className?: string;
}) {
  return (
    <section aria-label={title} className={cn('min-w-0 border-b border-[var(--border)]', className)}>
      <header className="flex min-h-12 flex-wrap items-center gap-2.5 px-6 py-2 max-[740px]:px-3.5">
        {icon && <span className="text-[var(--declare)]">{icon}</span>}
        <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">{title}</h2>
        {count !== undefined && <Count>{count}</Count>}
        {actions && <span className="ml-auto flex min-w-0 items-center gap-2">{actions}</span>}
      </header>
      {children}
    </section>
  );
}

export function Count({ children }: { readonly children: ReactNode }) {
  return (
    <span className="rounded-sm bg-[var(--surface-2)] px-1.5 py-0.5 font-mono text-[12px] text-[var(--muted)]">{children}</span>
  );
}

/** Declared facts in one wrapping row; one with no value is left out. */
export function Facts({
  items,
  className,
}: {
  readonly items: readonly (readonly [label: string, value: ReactNode])[];
  readonly className?: string;
}) {
  const shown = items.filter(([, value]) => value !== undefined && value !== null && value !== '');
  if (shown.length === 0) return null;
  return (
    <dl
      className={cn(
        'm-0 flex flex-wrap gap-x-8 gap-y-3 border-b border-[var(--border)] bg-[var(--surface-2)] px-6 py-3.5 text-[13px] max-[740px]:px-3.5',
        className,
      )}
    >
      {shown.map(([label, value]) => (
        <div key={label} className="min-w-0">
          <dt className="text-[var(--muted)]">{label}</dt>
          <dd className="m-0 mt-0.5 font-mono text-[13px] text-[var(--text)] [overflow-wrap:anywhere]">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

export const PAD = 'px-6 max-[740px]:px-3.5';
export const NOTE = 'm-0 text-[13px] text-[var(--muted)]';
