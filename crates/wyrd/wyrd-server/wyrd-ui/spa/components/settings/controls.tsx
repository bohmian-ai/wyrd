/**
 * Settings and credential controls owned by the SPA.
 */
import { useState, type ComponentProps, type FormEvent, type ReactNode } from 'react';
import { Building2, KeyRound } from 'lucide-react';
import type { AccountAuthentication } from '@spa/generated/contracts';
import { problemGuidance, shownProblem, type ShownProblem } from '@spa/lib/problems';
import { Badge, Button, CONTROL, CopyButton, Input, Modal, Notice, ProblemNotice, cn } from '@spa/components/ui/core';

/** A link drawn as the primary `Button`. */
export const PRIMARY = cn(
  CONTROL,
  'border-transparent bg-[var(--declare-fill)] font-semibold text-[var(--declare-ink)] hover:bg-[var(--declare-fill)] hover:opacity-90',
);
/** A link drawn as the danger `Button`. */
export const DANGER = cn(
  CONTROL,
  'border-[var(--danger)]/40 bg-[var(--danger-soft)] text-[var(--danger-text)] hover:border-[var(--danger)] hover:bg-[var(--danger-soft)]',
);
/** The body of a `Section padded={false}` that holds `Row`s. */
export const ROWS = 'divide-y divide-[var(--border-soft)]';
/** `CONTROL`, `PRIMARY` or `DANGER` at table-row size. */
export const SMALL = 'h-7 px-2.5 text-[12px]';
/** The rule-topped strip that closes a `Section padded={false}`. */
export const FOOT =
  'flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-t border-[var(--border-soft)] px-4 py-3 text-[12.5px] text-[var(--muted)]';
/** A row of `MetricCard`s. */
export const STATS = 'grid grid-cols-[repeat(auto-fill,minmax(180px,1fr))] gap-3';
/** The table row the URL has open. */
export const SELECTED = 'bg-[var(--selected)]';
/** A refused field's message under a control that has no `Field`. */
export const FIELD_ERROR = 'm-0 mt-1 text-[12px] text-[var(--danger-text)]';
export const HINT = 'm-0 text-[12.5px] text-[var(--muted)]';
export const SECRET =
  'block rounded-[2px] border border-[var(--border)] bg-[var(--code-bg)] px-2.5 py-1.5 font-mono text-[12px] text-[var(--code-text)] [overflow-wrap:anywhere] select-all';

const PILL = {
  ok: ['✓', 'ok'],
  warn: ['!', 'warn'],
  danger: ['✕', 'danger'],
  info: ['●', 'declare'],
  off: ['–', 'neutral'],
} as const;

/** A status pill combining a glyph and a word so state never relies on color alone. */
export function Pill({ tone = 'ok', label }: { tone?: keyof typeof PILL; label: string }) {
  const [glyph, badge] = PILL[tone];
  return (
    <Badge tone={badge}>
      <span aria-hidden="true">{glyph}</span>
      {label}
    </Badge>
  );
}

export type Method = AccountAuthentication;

const GOOGLE =
  'M9 3.48c1.69 0 2.83.73 3.48 1.34l2.54-2.48C13.46.89 11.43 0 9 0 5.48 0 2.44 2.02.96 4.96l2.91 2.26C4.6 5.05 6.62 3.48 9 3.48zM17.64 9.2c0-.74-.06-1.28-.19-1.84H9v3.34h4.96c-.1.83-.64 2.08-1.84 2.92l2.84 2.2c1.7-1.57 2.68-3.88 2.68-6.62zM3.88 10.78A5.54 5.54 0 0 1 3.58 9c0-.62.11-1.22.29-1.78L.96 4.96A9 9 0 0 0 0 9c0 1.45.35 2.82.96 4.04l2.92-2.26zM9 18c2.43 0 4.47-.8 5.96-2.18l-2.84-2.2c-.76.53-1.78.9-3.12.9-2.38 0-4.4-1.57-5.12-3.74L.97 13.04C2.45 15.98 5.48 18 9 18z';
const GITHUB =
  'M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8 8 0 0 0 16 8c0-4.42-3.58-8-8-8z';

/** The mark of a sign-in method, in the text colour. */
export function Mark({ method, size = 16 }: { method: Method; size?: number }) {
  if (method === 'password') return <KeyRound width={size} height={size} className="shrink-0" aria-hidden="true" />;
  if (method === 'sso') return <Building2 width={size} height={size} className="shrink-0" aria-hidden="true" />;
  return (
    <svg
      className="shrink-0"
      width={size}
      height={size}
      viewBox={method === 'google' ? '0 0 18 18' : '0 0 16 16'}
      fill="currentColor"
      aria-hidden="true"
    >
      <path d={method === 'google' ? GOOGLE : GITHUB} />
    </svg>
  );
}

/** One setting: what it is on the left, its value or control on the right. */
export function Row({
  title,
  detail,
  children,
  className,
}: {
  title?: ReactNode;
  detail?: ReactNode;
  children?: ReactNode;
  className?: string;
}) {
  return (
    <div className={cn('flex flex-wrap items-center justify-between gap-x-6 gap-y-2 px-4 py-3', className)}>
      <div className="min-w-0 flex-1 basis-[220px]">
        {title && <p className="m-0 text-[13px] font-medium text-[var(--text)]">{title}</p>}
        {detail && <p className="m-0 mt-0.5 text-[12.5px] text-[var(--muted)]">{detail}</p>}
      </div>
      {children && <div className="flex flex-wrap items-center gap-2 text-[13px] text-[var(--text)]">{children}</div>}
    </div>
  );
}

/**
 * A password field with a keyboard-reachable Show/Hide control. Toggling
 * changes only the input type, so the value, autocomplete, label association,
 * and submission stay intact.
 */
export function PasswordInput(props: Omit<ComponentProps<'input'>, 'type'>) {
  const [shown, setShown] = useState(false);
  return (
    <span className="flex gap-1.5">
      <Input {...props} type={shown ? 'text' : 'password'} className={cn('min-w-0 flex-1 font-mono', props.className)} />
      <Button type="button" aria-pressed={shown} onClick={() => setShown(!shown)}>
        {shown ? 'Hide' : 'Show'}
        <span className="sr-only"> password</span>
      </Button>
    </span>
  );
}

/** One failed read and a Retry of that read alone; a refusal has none, as asking again changes nothing. */
export function ReadFailed({ read, title }: { read: { readonly error: unknown; readonly refetch: () => unknown }; title: string }) {
  const problem = shownProblem(read.error);
  return (
    <div className="grid justify-items-start gap-2">
      <ProblemNotice problem={problem} title={title} />
      {problem.status !== 403 && (
        <Button type="button" size="xs" aria-label={`Retry: ${title}`} onClick={() => void read.refetch()}>
          Retry
        </Button>
      )}
    </div>
  );
}

/** An action the server refused, with nothing changed; `children` replaces the server's guidance. */
export function Refused({ problem, children }: { problem: ShownProblem; children?: ReactNode }) {
  return (
    <Notice
      tone={problem.status === 403 ? 'warn' : 'danger'}
      title={problem.title}
      detail={children ?? `${problemGuidance(problem)} Nothing was changed.`}
      code={problem.code}
    />
  );
}

/** A key's secret, shown once: copy it or dismiss it; a reload never brings it back. */
export function IssuedKey({ credential, onDismiss }: { credential: string; onDismiss: () => void }) {
  return (
    <Notice tone="ok" title="Key created" detail="Copy it now; it is not shown again.">
      <code className={SECRET} data-secret>
        {credential}
      </code>
      <div className="flex gap-2 pt-1">
        <CopyButton className={CONTROL} text={credential} />
        <Button type="button" onClick={onDismiss}>
          Dismiss
        </Button>
      </div>
    </Notice>
  );
}

/** One change in a form dialog, which stays open on a refusal. `ready` holds submission until the form is complete. */
export function ChangeDialog({
  title,
  action,
  ready = true,
  className,
  danger,
  pending,
  error,
  onSubmit,
  onClose,
  children,
}: {
  title: string;
  action: string;
  ready?: boolean;
  className?: string;
  danger?: boolean;
  pending: boolean;
  error: unknown;
  onSubmit: (form: FormData) => void;
  onClose: () => void;
  children: ReactNode;
}) {
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (ready && !pending) onSubmit(new FormData(event.currentTarget));
  }
  return (
    <Modal open onOpenChange={(open) => !open && !pending && onClose()} title={title} className={className}>
      <form onSubmit={submit} className="grid gap-4 text-[14px]">
        {error != null && <Refused problem={shownProblem(error)} />}
        {children}
        <div className="flex justify-end gap-2">
          <Button type="button" disabled={pending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant={danger ? 'danger' : 'primary'} disabled={pending || !ready}>
            {pending ? 'Saving…' : action}
          </Button>
        </div>
      </form>
    </Modal>
  );
}
