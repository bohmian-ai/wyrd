import type { ReactNode, ButtonHTMLAttributes } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import { clsx } from 'clsx';
import { twMerge } from 'tailwind-merge';
import { X } from 'lucide-react';

export function cn(...inputs: (string | undefined | null | false)[]) {
  return twMerge(clsx(inputs));
}

type BadgeTone = 'neutral' | 'declare' | 'observe' | 'ok' | 'warn' | 'danger';
export function Badge({
  tone = 'neutral',
  children,
  className,
}: {
  tone?: BadgeTone;
  children: ReactNode;
  className?: string;
}) {
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1 rounded-[2px] border px-1.5 py-0.5 font-mono text-[11px] font-medium whitespace-nowrap',
        tone === 'neutral' && 'border-[var(--border)] bg-[var(--surface-2)] text-[var(--muted)]',
        tone === 'declare' && 'border-[var(--declare)]/40 bg-[var(--declare-soft)] text-[var(--declare)]',
        tone === 'observe' && 'border-[var(--observe)]/40 bg-[var(--observe-soft)] text-[var(--observe-text)]',
        tone === 'ok' && 'border-[var(--ok)]/40 bg-[var(--ok-soft)] text-[var(--ok)]',
        tone === 'warn' && 'border-[var(--warn)]/40 bg-[var(--warn-soft)] text-[var(--warn)]',
        tone === 'danger' && 'border-[var(--danger)]/40 bg-[var(--danger-soft)] text-[var(--danger)]',
        className
      )}
    >
      {children}
    </span>
  );
}

type ButtonVariant = 'default' | 'primary' | 'ghost';
export function Button({
  variant = 'default',
  size = 'sm',
  className,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & { variant?: ButtonVariant; size?: 'xs' | 'sm' | 'md' }) {
  return (
    <button
      {...props}
      className={cn(
        'inline-flex items-center justify-center gap-1.5 rounded-[2px] border font-medium transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed',
        size === 'xs' && 'h-7 px-2.5 text-[12px]',
        size === 'sm' && 'h-8 px-3 text-[13px]',
        size === 'md' && 'h-9 px-3.5 text-[13.5px]',
        variant === 'default' && 'border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)]',
        variant === 'primary' && 'border-transparent bg-[var(--declare)] text-[var(--declare-ink)] hover:opacity-90 font-semibold',
        variant === 'ghost' && 'border-transparent bg-transparent text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]',
        className
      )}
    />
  );
}

/** Accessible slide-over Drawer built on Radix Dialog (shadcn Sheet pattern) with sharp 2px Wyrd geometry. */
export function SheetDrawer({
  open,
  onOpenChange,
  width,
  title,
  heading,
  tools,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  width: string;
  title: string;
  heading: ReactNode;
  tools?: ReactNode;
  children: ReactNode;
}) {
  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-40 bg-black/45" />
        <Dialog.Content
          aria-describedby={undefined}
          className="fixed top-0 right-0 bottom-0 z-50 flex max-w-full flex-col overflow-hidden border-l border-[var(--border)] bg-[var(--surface)] shadow-2xl focus:outline-none"
          style={{ width }}
        >
          <Dialog.Title className="sr-only">{title}</Dialog.Title>
          <header className="flex shrink-0 flex-wrap items-start justify-between gap-3 border-b border-[var(--border)] px-4 py-3.5">
            <div className="min-w-0 flex-1">{heading}</div>
            <div className="flex shrink-0 items-center gap-1.5">
              {tools}
              <Dialog.Close asChild>
                <button
                  type="button"
                  aria-label="Close"
                  className="inline-flex h-7 w-7 items-center justify-center rounded-[2px] border border-transparent text-[var(--muted)] hover:border-[var(--border)] hover:text-[var(--text)] cursor-pointer"
                >
                  <X className="h-4 w-4" />
                </button>
              </Dialog.Close>
            </div>
          </header>
          <div className="min-w-0 flex-1 overflow-y-auto overflow-x-hidden px-4 py-3">{children}</div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}

export function WyrdLogo({ size = 22 }: { size?: number }) {
  return (
    <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width={size} height={size} role="img" aria-label="Wyrd">
      <path d="M42 92 L30 92 L6 8 L22 8 Z" fill="#7a8cff" stroke="#0b0c12" strokeWidth="2" />
      <path d="M58 92 L70 92 L94 8 L78 8 Z" fill="#7a8cff" stroke="#0b0c12" strokeWidth="2" />
      <path d="M44 8 h12 v84 h-12 z" fill="#c5f23b" stroke="#0b0c12" strokeWidth="2" />
    </svg>
  );
}
