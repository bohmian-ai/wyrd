/**
 * Browser-only UI primitives for the TanStack SPA, styled exclusively with the
 * generated tokens from `brand/theme.css`. Zero `react-router` or Node imports.
 */
import { createContext, use, useId, useState, type ComponentProps, type ReactNode } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import { Check, CircleCheck, CircleX, Copy, Eye, EyeOff, Info, TriangleAlert, X } from 'lucide-react';
import { clsx } from 'clsx';
import { twMerge } from 'tailwind-merge';
import { problemGuidance, type ShownProblem } from '../lib/problems';
import type { CredentialSummary } from '../lib/session';

export function cn(...inputs: (string | undefined | null | false)[]): string {
  return twMerge(clsx(inputs));
}

const FOCUS = 'focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]';
export const MONO = 'font-mono text-[12px]';
export const HINT = 'm-0 text-[12px] leading-[17px] text-[var(--muted)]';
export const LINK = 'text-[var(--declare)] no-underline hover:underline cursor-pointer';
export const ROWS = 'divide-y divide-[var(--border-soft)]';
export const TD = 'px-3 py-2 align-middle text-[13px] border-t border-[var(--border-soft)]';

export function WyrdLogo({ size = 22 }: { size?: number }) {
  return (
    <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width={size} height={size} role="img" aria-label="Wyrd">
      <path d="M42 92 L30 92 L6 8 L22 8 Z" className="fill-[var(--declare)] stroke-[var(--evidence-ink)]" strokeWidth="2" />
      <path d="M58 92 L70 92 L94 8 L78 8 Z" className="fill-[var(--declare)] stroke-[var(--evidence-ink)]" strokeWidth="2" />
      <path d="M44 8 h12 v84 h-12 z" className="fill-[var(--evidence)] stroke-[var(--evidence-ink)]" strokeWidth="2" />
    </svg>
  );
}

type ButtonVariant = 'default' | 'primary' | 'ghost' | 'danger';

export function Button({
  variant = 'default',
  size = 'sm',
  className,
  ...props
}: ComponentProps<'button'> & { variant?: ButtonVariant; size?: 'xs' | 'sm' | 'md' }) {
  return (
    <button
      {...props}
      className={cn(
        'inline-flex items-center justify-center gap-1.5 rounded-[2px] border font-medium transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed',
        FOCUS,
        size === 'xs' && 'h-7 px-2.5 text-[12px]',
        size === 'sm' && 'h-8 px-3 text-[13px]',
        size === 'md' && 'h-9 px-3.5 text-[13.5px]',
        variant === 'default' && 'border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]',
        variant === 'primary' && 'border-transparent bg-[var(--declare-fill)] text-[var(--declare-ink)] hover:opacity-90 font-semibold',
        variant === 'ghost' && 'border-transparent bg-transparent text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]',
        variant === 'danger' && 'border-[var(--danger)]/40 bg-[var(--danger-soft)] text-[var(--danger-text)] hover:border-[var(--danger)]',
        className,
      )}
    />
  );
}

const FieldIdContext = createContext<string | undefined>(undefined);

export function Input({ className, id, ...props }: ComponentProps<'input'>) {
  const fieldId = use(FieldIdContext);
  return (
    <input
      {...props}
      id={id ?? fieldId}
      className={cn(
        'h-8 w-full min-w-0 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[13px] text-[var(--text)] placeholder:text-[var(--muted)]',
        FOCUS,
        'aria-[invalid=true]:border-[var(--danger)]',
        className,
      )}
    />
  );
}

export function PasswordInput({ className, ...props }: Omit<ComponentProps<'input'>, 'type'>) {
  const [shown, setShown] = useState(false);
  return (
    <div className="relative flex items-center">
      <Input {...props} type={shown ? 'text' : 'password'} className={cn('pr-8', className)} />
      <button
        type="button"
        aria-pressed={shown}
        onClick={() => setShown((prev) => !prev)}
        className={cn(
          'absolute right-1 inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-[2px] border-0 bg-transparent text-[var(--muted)] hover:text-[var(--text)]',
          FOCUS,
        )}
      >
        {shown ? <EyeOff size={14} aria-hidden="true" /> : <Eye size={14} aria-hidden="true" />}
        <span className="sr-only">{shown ? 'Hide password' : 'Show password'}</span>
      </button>
    </div>
  );
}

export function Checkbox({
  label,
  className,
  ...props
}: Omit<ComponentProps<'input'>, 'type'> & { label: ReactNode }) {
  const id = useId();
  return (
    <label htmlFor={props.id ?? id} className={cn('inline-flex cursor-pointer items-center gap-2 text-[13px] text-[var(--text)]', className)}>
      <input
        {...props}
        id={props.id ?? id}
        type="checkbox"
        className={cn('h-3.5 w-3.5 shrink-0 accent-[var(--declare)]', FOCUS)}
      />
      <span className="min-w-0 [overflow-wrap:anywhere]">{label}</span>
    </label>
  );
}

export function Field({
  id,
  label,
  hint,
  error,
  children,
}: {
  id?: string;
  label: string;
  hint?: ReactNode;
  error?: string;
  children: ReactNode;
}) {
  const autoId = useId();
  const fieldId = id ?? autoId;
  return (
    <div className="grid gap-1 text-[12.5px] font-medium text-[var(--text)]">
      <label htmlFor={fieldId} className="cursor-pointer">
        {label}
      </label>
      <FieldIdContext value={fieldId}>{children}</FieldIdContext>
      {error ? (
        <span role="alert" className="text-[12px] font-normal text-[var(--danger-text)]">
          {error}
        </span>
      ) : (
        hint && <span className="text-[12px] font-normal text-[var(--muted)]">{hint}</span>
      )}
    </div>
  );
}

type NoticeTone = 'info' | 'ok' | 'warn' | 'danger';
const NOTICE_ICON = { info: Info, ok: CircleCheck, warn: TriangleAlert, danger: CircleX } as const;

export function Notice({
  tone = 'info',
  title,
  detail,
  code,
  children,
}: {
  tone?: NoticeTone;
  title: string;
  detail?: ReactNode;
  code?: string;
  children?: ReactNode;
}) {
  const Icon = NOTICE_ICON[tone];
  return (
    <div
      role={tone === 'danger' || tone === 'warn' ? 'alert' : 'status'}
      className={cn(
        'grid gap-1.5 rounded-[2px] border px-3 py-2.5 text-[13px]',
        tone === 'info' && 'border-[var(--border)] bg-[var(--surface-2)] text-[var(--text)]',
        tone === 'ok' && 'border-[var(--ok)]/40 bg-[var(--ok-soft)] text-[var(--text)]',
        tone === 'warn' && 'border-[var(--warn)]/40 bg-[var(--warn-soft)] text-[var(--text)]',
        tone === 'danger' && 'border-[var(--danger)]/40 bg-[var(--danger-soft)] text-[var(--text)]',
      )}
    >
      <div className="flex items-start gap-2">
        <Icon
          size={15}
          aria-hidden="true"
          className={cn(
            'mt-0.5 shrink-0',
            tone === 'info' && 'text-[var(--muted)]',
            tone === 'ok' && 'text-[var(--ok-text)]',
            tone === 'warn' && 'text-[var(--warn-text)]',
            tone === 'danger' && 'text-[var(--danger-text)]',
          )}
        />
        <div className="min-w-0 flex-1 grid gap-1">
          <div className="flex flex-wrap items-baseline justify-between gap-2">
            <strong className="font-semibold text-[var(--text)]">{title}</strong>
            {code && <code className="font-mono text-[11px] text-[var(--muted)]">{code}</code>}
          </div>
          {detail && <div className="text-[12.5px] leading-[1.45] text-[var(--muted)]">{detail}</div>}
          {children}
        </div>
      </div>
    </div>
  );
}

export function ProblemNotice({ problem }: { problem: ShownProblem }) {
  const tone = (problem.status ?? 0) >= 500 ? 'danger' : 'warn';
  return <Notice tone={tone} title={problem.title} detail={problemGuidance(problem)} code={problem.code || undefined} />;
}

export function Pill({ tone = 'neutral', label }: { tone?: 'ok' | 'warn' | 'danger' | 'off' | 'neutral'; label: string }) {
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1 rounded-[2px] border px-1.5 py-0.5 text-[11px] font-medium whitespace-nowrap',
        tone === 'ok' && 'border-[var(--ok)]/40 bg-[var(--ok-soft)] text-[var(--ok-text)]',
        tone === 'warn' && 'border-[var(--warn)]/40 bg-[var(--warn-soft)] text-[var(--warn-text)]',
        tone === 'danger' && 'border-[var(--danger)]/40 bg-[var(--danger-soft)] text-[var(--danger-text)]',
        (tone === 'off' || tone === 'neutral') && 'border-[var(--border)] bg-[var(--surface-2)] text-[var(--muted)]',
      )}
    >
      <span aria-hidden="true">{tone === 'ok' ? '●' : tone === 'danger' ? '■' : tone === 'warn' ? '▲' : '○'}</span>
      {label}
    </span>
  );
}

export function PageHeader({ title, description, actions }: { title: string; description?: string; actions?: ReactNode }) {
  return (
    <header className="flex flex-wrap items-start justify-between gap-3 border-b border-[var(--border-soft)] px-6 py-4">
      <div className="min-w-0 grid gap-1">
        <h1 className="m-0 text-[21px] font-semibold tracking-[-0.02em] text-[var(--text)] [overflow-wrap:anywhere]">{title}</h1>
        {description && <p className="m-0 text-[13px] text-[var(--muted)]">{description}</p>}
      </div>
      {actions && <div className="flex flex-wrap items-center gap-2">{actions}</div>}
    </header>
  );
}

export function Section({
  title,
  description,
  actions,
  padded = true,
  children,
  'data-testid': testId,
  'aria-label': ariaLabel,
}: {
  title: string;
  description?: string;
  actions?: ReactNode;
  padded?: boolean;
  children: ReactNode;
  'data-testid'?: string;
  'aria-label'?: string;
}) {
  return (
    <section
      data-testid={testId}
      aria-label={ariaLabel ?? title}
      className="min-w-0 rounded-[2px] border border-[var(--border)] bg-[var(--surface)]"
    >
      <header className="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--border-soft)] px-4 py-3">
        <div className="min-w-0 grid gap-0.5">
          <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">{title}</h2>
          {description && <p className="m-0 text-[12px] text-[var(--muted)]">{description}</p>}
        </div>
        {actions && <div className="flex flex-wrap items-center gap-2">{actions}</div>}
      </header>
      <div className={cn(padded && 'p-4')}>{children}</div>
    </section>
  );
}

export function Row({ title, detail, children }: { title: string; detail?: string; children: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
      <div className="min-w-0 grid gap-0.5">
        <span className="text-[13px] font-medium text-[var(--text)]">{title}</span>
        {detail && <span className="text-[12px] text-[var(--muted)]">{detail}</span>}
      </div>
      <div className="flex flex-wrap items-center gap-2">{children}</div>
    </div>
  );
}

export function EmptyState({ title, detail }: { title: string; detail?: string }) {
  return (
    <div className="grid justify-items-center gap-1 px-4 py-8 text-center">
      <p className="m-0 text-[13px] font-medium text-[var(--text)]">{title}</p>
      {detail && <p className="m-0 text-[12px] text-[var(--muted)]">{detail}</p>}
    </div>
  );
}

export function Modal({
  open,
  onOpenChange,
  title,
  description,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description?: string;
  children: ReactNode;
}) {
  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-40 bg-black/45" />
        <Dialog.Content className="fixed left-1/2 top-1/2 z-50 grid w-[calc(100vw-2rem)] max-w-[520px] max-h-[calc(100vh-2rem)] -translate-x-1/2 -translate-y-1/2 gap-3 overflow-y-auto rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-5 text-[var(--text)]">
          <div className="flex items-start justify-between gap-3">
            <div className="grid gap-1">
              <Dialog.Title className="m-0 text-[16px] font-semibold text-[var(--text)]">{title}</Dialog.Title>
              {description && <Dialog.Description className="m-0 text-[12.5px] text-[var(--muted)]">{description}</Dialog.Description>}
            </div>
            <Dialog.Close asChild>
              <button
                type="button"
                aria-label="Close"
                className={cn(
                  'inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-[2px] border border-transparent bg-transparent text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]',
                  FOCUS,
                )}
              >
                <X size={15} aria-hidden="true" />
              </button>
            </Dialog.Close>
          </div>
          {children}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}

export function CopyButton({ text, label = 'Copy', className }: { text: string; label?: string; className?: string }) {
  const [copied, setCopied] = useState(false);
  async function handleCopy() {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      setTimeout(() => setCopied(false), 1800);
    } catch {
      // Clipboard may be unavailable in restricted contexts.
    }
  }
  return (
    <Button type="button" size="xs" onClick={handleCopy} className={className}>
      {copied ? <Check size={13} aria-hidden="true" /> : <Copy size={13} aria-hidden="true" />}
      {copied ? 'Copied' : label}
    </Button>
  );
}

export function IssuedKey({ credential, onDismiss }: { credential: string; onDismiss: () => void }) {
  return (
    <Notice tone="ok" title="Key created" detail="Copy it now; it is not shown again.">
      <code
        data-secret
        className="block rounded-[2px] border border-[var(--border)] bg-[var(--code-bg)] px-2.5 py-1.5 font-mono text-[12px] text-[var(--code-text)] [overflow-wrap:anywhere] select-all"
      >
        {credential}
      </code>
      <div className="flex flex-wrap gap-2 pt-1">
        <CopyButton text={credential} />
        <Button type="button" size="xs" onClick={onDismiss}>
          Dismiss
        </Button>
      </div>
    </Notice>
  );
}

export function Mark({ method, size = 14 }: { method: 'google' | 'github' | 'sso'; size?: number }) {
  if (method === 'sso') {
    return (
      <span
        aria-hidden="true"
        style={{ width: size, height: size }}
        className="inline-flex shrink-0 items-center justify-center rounded-[2px] border border-[var(--declare)]/40 bg-[var(--declare-soft)] font-mono text-[9px] font-semibold text-[var(--declare)]"
      >
        ID
      </span>
    );
  }
  return (
    <span
      aria-hidden="true"
      style={{ width: size, height: size }}
      className="inline-flex shrink-0 items-center justify-center rounded-[2px] border border-[var(--border)] bg-[var(--surface-2)] font-mono text-[9px] font-semibold text-[var(--text)]"
    >
      {method === 'google' ? 'G' : 'GH'}
    </span>
  );
}

export function keyState(key: CredentialSummary): 'active' | 'expired' | 'revoked' {
  if (key.revoked_at) return 'revoked';
  if (key.expires_at && Date.parse(key.expires_at) <= Date.now()) return 'expired';
  return 'active';
}

export function fmtTimestamp(value: string | null | undefined): string {
  return value ? new Date(value).toISOString().slice(0, 16).replace('T', ' ') : '—';
}
