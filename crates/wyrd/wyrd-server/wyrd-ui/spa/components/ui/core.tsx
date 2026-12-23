/**
 * Browser-safe React UI primitives shared by both the legacy SSR host and the
 * TanStack SPA. Zero `react-router`, server, or Node SDK imports.
 */
import { createContext, use, useEffect, useId, useRef, useState } from 'react';
import type { ComponentProps, ReactNode } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import * as RSelect from '@radix-ui/react-select';
import * as RTabs from '@radix-ui/react-tabs';
import { Check, ChevronDown, CircleCheck, CircleDashed, CircleX, Info, TriangleAlert, X } from 'lucide-react';
import { clsx } from 'clsx';
import { twMerge } from 'tailwind-merge';
import { problemGuidance, type ShownProblem } from '@spa/lib/problems';

export function cn(...inputs: (string | undefined | null | false)[]) {
  return twMerge(clsx(inputs));
}

export const FOCUS = 'focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--declare)]';
export const EYEBROW = 'm-0 text-[13px] font-medium text-[var(--muted)]';
export const MONO = 'font-mono text-[13px]';
export const TD = 'px-3 py-1.5 align-middle text-[14px] text-[var(--text)]';

/** A text link, or a button that reads as one. */
export const LINK = cn(
  'cursor-pointer rounded-sm border-0 bg-transparent p-0 text-left text-[14px] font-medium text-[var(--declare)] no-underline hover:underline disabled:cursor-not-allowed disabled:opacity-50',
  FOCUS,
);

const DEFAULT_CONTROL = 'border-[var(--border)] bg-[var(--bg)] text-[var(--text)] hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]';

/** An anchor or copy control drawn as the default `Button`. */
export const CONTROL = cn(
  'inline-flex h-8 cursor-pointer items-center gap-2 rounded-md border px-[11px] text-[14px] font-medium whitespace-nowrap no-underline disabled:cursor-not-allowed disabled:opacity-50',
  DEFAULT_CONTROL,
  FOCUS,
);

export type BadgeTone = 'neutral' | 'declare' | 'observe' | 'ok' | 'warn' | 'danger';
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
        'inline-flex items-center gap-1 rounded-sm px-[7px] py-0.5 text-[12px] font-medium whitespace-nowrap',
        tone === 'neutral' && 'bg-[var(--surface-2)] text-[var(--muted)]',
        tone === 'declare' && 'bg-[var(--declare-soft)] text-[var(--declare)]',
        tone === 'observe' && 'bg-[var(--observe-soft)] text-[var(--observe-text)]',
        tone === 'ok' && 'bg-[var(--ok-soft)] text-[var(--ok-text)]',
        tone === 'warn' && 'bg-[var(--warn-soft)] text-[var(--warn-text)]',
        tone === 'danger' && 'bg-[var(--danger-soft)] text-[var(--danger-text)]',
        className,
      )}
    >
      {children}
    </span>
  );
}

const STATUS = {
  ok: { Icon: CircleCheck, ink: 'text-[var(--ok-text)]' },
  warn: { Icon: TriangleAlert, ink: 'text-[var(--warn-text)]' },
  danger: { Icon: CircleX, ink: 'text-[var(--danger-text)]' },
  neutral: { Icon: CircleDashed, ink: 'text-[var(--muted)]' },
} as const;

/** A verdict or status as a glyph and a word, so color never carries it alone. */
export function StatusBadge({ tone, children, className }: { tone: keyof typeof STATUS; children: ReactNode; className?: string }) {
  const { Icon, ink } = STATUS[tone];
  return (
    <span className={cn('inline-flex items-center gap-1.5 whitespace-nowrap', ink, className)}>
      <Icon className="h-4 w-4 shrink-0" aria-hidden="true" />
      {children}
    </span>
  );
}

type ButtonVariant = 'default' | 'primary' | 'ghost' | 'subtle' | 'danger';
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
        'inline-flex items-center justify-center gap-2 rounded-md border font-medium whitespace-nowrap transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed',
        FOCUS,
        size === 'xs' && 'h-7 gap-1.5 px-2 text-[13px]',
        size === 'sm' && 'h-8 px-[11px] text-[14px]',
        size === 'md' && 'h-9 px-3.5 text-[14px]',
        variant === 'default' && DEFAULT_CONTROL,
        variant === 'primary' &&
          'border-[var(--declare-fill-border)] bg-[var(--declare-fill)] font-semibold text-[var(--declare-ink)] hover:bg-[var(--declare-fill-hover)]',
        variant === 'ghost' && 'border-transparent bg-transparent text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]',
        variant === 'subtle' && 'border-transparent bg-[var(--surface-2)] text-[var(--text)] hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]',
        variant === 'danger' && 'border-[var(--danger)]/40 bg-[var(--danger-soft)] text-[var(--danger-text)] hover:border-[var(--danger)]',
        className,
      )}
    />
  );
}

/** Copy `text` to the clipboard and report outcome on the button. */
export function CopyButton({ text, label = 'Copy', className = CONTROL }: { text: string | (() => string); label?: string; className?: string }) {
  const [said, setSaid] = useState<string>();
  async function copy() {
    setSaid(await navigator.clipboard.writeText(typeof text === 'string' ? text : text()).then(() => 'Copied', () => 'Copy refused'));
    setTimeout(() => setSaid(undefined), 1500);
  }
  return (
    <button type="button" className={className} onClick={copy} aria-live="polite">
      {said ?? label}
    </button>
  );
}

/** The Wyrd mark. `rail` draws the unoutlined two-tone version for the plum product rail. */
export function WyrdLogo({ size = 22, rail = false }: { size?: number; rail?: boolean }) {
  const wing = rail ? 'fill-[var(--rail-mark)]' : 'fill-[var(--declare)] stroke-[var(--evidence-ink)]';
  return (
    <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width={size} height={size} role="img" aria-label="Wyrd">
      <path d="M42 92 L30 92 L6 8 L22 8 Z" className={wing} strokeWidth="2" />
      <path d="M58 92 L70 92 L94 8 L78 8 Z" className={wing} strokeWidth="2" />
      <path d="M44 8 h12 v84 h-12 z" className={cn('fill-[var(--evidence)]', !rail && 'stroke-[var(--evidence-ink)]')} strokeWidth="2" />
    </svg>
  );
}

/* ── Layout ─────────────────────────────────────────────────────────────── */

/** Page title band under the top bar: eyebrow, h1, description, right-aligned actions. */
export function PageHeader({
  eyebrow,
  title,
  description,
  actions,
  className,
}: {
  eyebrow?: ReactNode;
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  className?: string;
}) {
  return (
    <header className={cn('flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-b border-[var(--border)] px-6 pt-5 pb-4', className)}>
      <div className="min-w-0">
        {eyebrow && <p className={cn(EYEBROW, 'mb-1')}>{eyebrow}</p>}
        <h1 className="m-0 text-[23px] font-semibold tracking-[-0.035em] text-[var(--text)]">{title}</h1>
        {description && <p className="m-0 mt-1 text-[14px] text-[var(--muted)]">{description}</p>}
      </div>
      {actions && <div className="flex items-center gap-2">{actions}</div>}
    </header>
  );
}

/** Hairline surface panel. Pass `padded={false}` when the body is a table or list that runs edge to edge. */
export function Section({
  title,
  description,
  actions,
  padded = true,
  className,
  children,
  ...props
}: Omit<ComponentProps<'section'>, 'title'> & {
  title?: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  padded?: boolean;
}) {
  return (
    <section {...props} className={cn('overflow-hidden rounded-md border border-[var(--border)] bg-[var(--bg)]', className)}>
      {(title || actions) && (
        <header className="flex min-h-[42px] items-center justify-between gap-2 border-b border-[var(--border)] px-4 py-2">
          <div className="min-w-0">
            {title && <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">{title}</h2>}
            {description && <p className="m-0 mt-0.5 text-[13px] text-[var(--muted)]">{description}</p>}
          </div>
          {actions && <div className="flex shrink-0 items-center gap-2">{actions}</div>}
        </header>
      )}
      <div className={cn(padded && 'p-4')}>{children}</div>
    </section>
  );
}

/** Work area beside a contextual inspector. The inspector stacks below on narrow screens and takes no space when absent. */
export function SplitPanel({ detail, detailLabel, className, children }: { detail?: ReactNode; detailLabel: string; className?: string; children: ReactNode }) {
  return (
    <div className={cn('grid min-h-0', Boolean(detail) && 'lg:grid-cols-[minmax(0,1fr)_43%]', className)}>
      <div className="min-w-0 overflow-auto">{children}</div>
      {detail && (
        <aside
          aria-label={detailLabel}
          className="min-w-0 overflow-auto border-t border-[var(--border)] bg-[var(--surface-2)] px-[22px] py-5 lg:border-t-0 lg:border-l"
        >
          {detail}
        </aside>
      )}
    </div>
  );
}

/* ── Table ──────────────────────────────────────────────────────────────── */

/** Data table that scrolls inside itself, so a wide table never widens the page. Row heights come from `app.css`. */
export function Table({ className, ...props }: ComponentProps<'table'>) {
  return (
    <div className="overflow-x-auto">
      <table {...props} className={cn('w-full border-collapse text-[14px]', className)} />
    </div>
  );
}

export function TableHead({ className, ...props }: ComponentProps<'thead'>) {
  return <thead {...props} className={cn('sticky top-0 z-[1] border-b border-[var(--border)] bg-[var(--surface-2)]', className)} />;
}

/** One record. `failed` adds the leading bar; the row must still say so in words. */
export function TableRow({ failed, selected, className, ...props }: ComponentProps<'tr'> & { failed?: boolean; selected?: boolean }) {
  return (
    <tr
      aria-selected={selected}
      {...props}
      className={cn(
        'border-b border-[var(--border)] hover:bg-[var(--surface-hover)]',
        selected && 'bg-[var(--selected)]',
        failed && '[&>:first-child]:shadow-[inset_3px_0_0_var(--failure)]',
        className,
      )}
    />
  );
}

export function TableHeaderCell({ className, ...props }: ComponentProps<'th'>) {
  return <th scope="col" {...props} className={cn('px-3 whitespace-nowrap', className)} />;
}

export function TableCell({ className, ...props }: ComponentProps<'td'>) {
  return <td {...props} className={cn(TD, className)} />;
}

/* ── Filters ────────────────────────────────────────────────────────────── */

/** Row of filter controls under the top bar; wraps when narrow. */
export function FilterBar({ className, ...props }: ComponentProps<'div'>) {
  return <div {...props} className={cn('flex min-h-[50px] flex-wrap items-center gap-2 border-b border-[var(--border)] px-[22px] py-2', className)} />;
}

/** One applied filter. `onRemove` adds a clear button named by `removeLabel`. */
export function Chip({
  children,
  className,
  ...remove
}: { children: ReactNode; className?: string } & ({ onRemove: () => void; removeLabel: string } | { onRemove?: undefined; removeLabel?: undefined })) {
  return (
    <span className={cn('inline-flex min-w-0 items-center gap-1 rounded-sm bg-[var(--declare-soft)] px-[7px] py-0.5 text-[13px] text-[var(--declare)]', className)}>
      <span className="truncate">{children}</span>
      {remove.onRemove && (
        <button
          type="button"
          aria-label={remove.removeLabel}
          onClick={remove.onRemove}
          className={cn('inline-flex shrink-0 cursor-pointer items-center rounded-sm border-0 bg-transparent p-0.5 text-inherit', FOCUS)}
        >
          <X className="h-3 w-3" aria-hidden="true" />
        </button>
      )}
    </span>
  );
}

/**
 * Button that opens a small non-modal panel beneath itself. Closes on Escape
 * (returning focus to the button) and on a press outside.
 * ponytail: positioned in flow, so an `overflow-hidden` ancestor clips it; portal it if a caller needs that.
 */
export function Dropdown({
  trigger,
  triggerLabel,
  triggerVariant = 'default',
  triggerClassName,
  panelLabel,
  align = 'start',
  className,
  children,
}: {
  trigger: ReactNode;
  triggerLabel?: string;
  triggerVariant?: ButtonVariant;
  triggerClassName?: string;
  panelLabel: string;
  align?: 'start' | 'end';
  className?: string;
  children: (close: () => void) => ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (!open) return;
    function onPointerDown(event: PointerEvent) {
      if (!rootRef.current?.contains(event.target as Node)) setOpen(false);
    }
    function onKeyDown(event: KeyboardEvent) {
      if (event.key !== 'Escape') return;
      setOpen(false);
      triggerRef.current?.focus();
    }
    document.addEventListener('pointerdown', onPointerDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [open]);

  return (
    <div ref={rootRef} className="relative shrink-0">
      <Button
        ref={triggerRef}
        type="button"
        variant={triggerVariant}
        aria-label={triggerLabel}
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={() => setOpen((shown) => !shown)}
        className={triggerClassName}
      >
        {trigger}
      </Button>
      {open && (
        <div
          role="dialog"
          aria-label={panelLabel}
          className={cn(
            'absolute top-full z-50 mt-1.5 min-w-[220px] rounded-lg border border-[var(--border)] bg-[var(--bg)] p-1 shadow-[var(--overlay-shadow)]',
            align === 'end' ? 'right-0' : 'left-0',
            className,
          )}
        >
          {children(() => setOpen(false))}
        </div>
      )}
    </div>
  );
}

/** Compact KPI tile: eyebrow label, tabular headline value, optional detail line. */
export function MetricCard({
  label,
  value,
  detail,
  tone,
  className,
}: {
  label: ReactNode;
  value: ReactNode;
  detail?: ReactNode;
  tone?: 'ok' | 'warn' | 'danger';
  className?: string;
}) {
  return (
    <div className={cn('rounded-md border border-[var(--border)] bg-[var(--bg)] px-4 py-3', className)}>
      <p className={EYEBROW}>{label}</p>
      <p
        className={cn(
          'm-0 mt-1 text-[22px] font-semibold tracking-[-0.02em] tabular-nums text-[var(--text)]',
          tone === 'ok' && 'text-[var(--ok-text)]',
          tone === 'warn' && 'text-[var(--warn-text)]',
          tone === 'danger' && 'text-[var(--danger-text)]',
        )}
      >
        {value}
      </p>
      {detail && <p className="m-0 mt-0.5 text-[13px] text-[var(--muted)]">{detail}</p>}
    </div>
  );
}

/** Label/value metadata. `rows` is a two-column list; `grid` flows label-over-value tiles. */
export function KeyValueList({
  items,
  layout = 'rows',
  className,
}: {
  items: readonly { label: ReactNode; value: ReactNode; mono?: boolean }[];
  layout?: 'rows' | 'grid';
  className?: string;
}) {
  return (
    <dl
      className={cn(
        'm-0 grid text-[14px]',
        layout === 'rows' ? 'gap-y-1.5' : 'grid-cols-[repeat(auto-fill,minmax(160px,1fr))] gap-x-6 gap-y-3',
        className,
      )}
    >
      {items.map((item, i) => (
        <div key={i} className={cn('min-w-0', layout === 'rows' && 'grid grid-cols-[minmax(96px,30%)_minmax(0,1fr)] gap-x-4')}>
          <dt className={layout === 'rows' ? 'text-[var(--muted)]' : EYEBROW}>{item.label}</dt>
          <dd className={cn('m-0 text-[var(--text)] [overflow-wrap:anywhere]', item.mono && MONO, layout === 'grid' && 'mt-0.5')}>
            {item.value}
          </dd>
        </div>
      ))}
    </dl>
  );
}

/** Centered placeholder for a list, table, or panel with nothing to show. */
export function EmptyState({
  icon,
  title,
  description,
  action,
  className,
}: {
  icon?: ReactNode;
  title: ReactNode;
  description?: ReactNode;
  action?: ReactNode;
  className?: string;
}) {
  return (
    <div className={cn('flex flex-col items-center gap-1.5 px-4 py-10 text-center', className)}>
      {icon && (
        <span className="mb-1 text-[var(--muted)]" aria-hidden="true">
          {icon}
        </span>
      )}
      <p className="m-0 text-[14px] font-semibold text-[var(--text)]">{title}</p>
      {description && <p className="m-0 max-w-[420px] text-[14px] text-[var(--muted)]">{description}</p>}
      {action && <div className="mt-2">{action}</div>}
    </div>
  );
}

/* ── Status ─────────────────────────────────────────────────────────────── */

const NOTICE = {
  info: { Icon: Info, box: 'border-[var(--declare)]/40 bg-[var(--declare-soft)]', ink: 'text-[var(--declare)]' },
  ok: { Icon: CircleCheck, box: 'border-[var(--ok)]/40 bg-[var(--ok-soft)]', ink: 'text-[var(--ok-text)]' },
  warn: { Icon: TriangleAlert, box: 'border-[var(--warn)]/40 bg-[var(--warn-soft)]', ink: 'text-[var(--warn-text)]' },
  danger: { Icon: CircleX, box: 'border-[var(--danger)]/40 bg-[var(--danger-soft)]', ink: 'text-[var(--danger-text)]' },
} as const;

/**
 * Status or error banner. Its props match `ShownProblem`, so a problem spreads straight in:
 * `<Notice tone="danger" {...problem} />`. `warn` and `danger` announce as alerts.
 */
export function Notice({
  tone = 'info',
  title,
  detail,
  code,
  remediation,
  children,
  className,
}: {
  tone?: keyof typeof NOTICE;
  title: ReactNode;
  detail?: ReactNode;
  code?: string;
  remediation?: ReactNode;
  children?: ReactNode;
  className?: string;
}) {
  const { Icon, box, ink } = NOTICE[tone];
  return (
    <div
      role={tone === 'warn' || tone === 'danger' ? 'alert' : 'status'}
      className={cn('flex gap-2.5 rounded-md border px-3.5 py-3 text-[14px] text-[var(--text)]', box, className)}
    >
      <Icon className={cn('mt-0.5 h-4 w-4 shrink-0', ink)} aria-hidden="true" />
      <div className="min-w-0 flex-1 space-y-1">
        <p className="m-0 flex flex-wrap items-baseline gap-x-2 font-semibold">
          {title}
          {code && <code className="font-mono text-[12px] font-normal [overflow-wrap:anywhere]">{code}</code>}
        </p>
        {detail && <p className="m-0 [overflow-wrap:anywhere]">{detail}</p>}
        {remediation && <p className="m-0">{remediation}</p>}
        {children}
      </div>
    </div>
  );
}

/** Browser-safe refusal banner using the canonical problem guidance helper. */
export function ProblemNotice({ problem, title, children, testid }: { problem: ShownProblem; title?: string; children?: ReactNode; testid?: string }) {
  const tone = (problem.status ?? 0) >= 500 ? 'danger' : 'warn';
  return (
    <div data-testid={testid}>
      <Notice tone={tone} title={title ?? problem.title} detail={children ?? problemGuidance(problem)} code={problem.code || undefined} />
    </div>
  );
}

/* ── Forms ──────────────────────────────────────────────────────────────── */

const INPUT_CONTROL = cn(
  'h-8 w-full rounded-md border border-[var(--border)] bg-[var(--bg)] px-2.5 text-[14px] text-[var(--text)] placeholder:text-[var(--muted)]',
  'disabled:cursor-not-allowed disabled:opacity-50 aria-[invalid=true]:border-[var(--danger)]',
  FOCUS,
);

type FieldWiring = { id: string; 'aria-describedby'?: string; 'aria-invalid'?: true };
const FieldContext = createContext<FieldWiring | undefined>(undefined);

/**
 * Label, hint, and error around one control. `Input`, `Textarea`, `Select`,
 * `PasswordInput`, and `RadixSelect` inside automatically pick up `id` and
 * aria wiring so `<label>` always associates programmatically.
 */
export function Field({
  id: explicitId,
  label,
  hint,
  error,
  required,
  className,
  children,
}: {
  id?: string;
  label: ReactNode;
  hint?: ReactNode;
  error?: ReactNode;
  required?: boolean;
  className?: string;
  children: ReactNode;
}) {
  const generatedId = useId();
  const id = explicitId ?? generatedId;
  const hintId = hint ? `${id}-hint` : undefined;
  const errorId = error ? `${id}-error` : undefined;
  const describedBy = [hintId, errorId].filter(Boolean).join(' ') || undefined;
  return (
    <div className={cn('grid gap-1.5', className)}>
      <label htmlFor={id} className="text-[13px] font-medium text-[var(--text)]">
        {label}
        {required && (
          <span className="ml-0.5 text-[var(--danger-text)]" aria-hidden="true">
            *
          </span>
        )}
      </label>
      <FieldContext value={{ id, 'aria-describedby': describedBy, 'aria-invalid': error ? true : undefined }}>{children}</FieldContext>
      {hint && (
        <p id={hintId} className="m-0 text-[13px] text-[var(--muted)]">
          {hint}
        </p>
      )}
      {error && (
        <p id={errorId} role="alert" className="m-0 text-[13px] text-[var(--danger-text)]">
          {error}
        </p>
      )}
    </div>
  );
}

export function Input({ className, ...props }: ComponentProps<'input'>) {
  return <input {...use(FieldContext)} {...props} className={cn(INPUT_CONTROL, className)} />;
}

export function Textarea({ className, ...props }: ComponentProps<'textarea'>) {
  return <textarea {...use(FieldContext)} {...props} className={cn(INPUT_CONTROL, 'h-auto min-h-20 py-2', className)} />;
}

/** Native select: submits with plain HTML forms and `FormData`. Children are `<option>`s. */
export function Select({ className, ...props }: ComponentProps<'select'>) {
  return <select {...use(FieldContext)} {...props} className={cn(INPUT_CONTROL, 'cursor-pointer', className)} />;
}

type LabelledProps = { label: ReactNode; hint?: ReactNode; error?: ReactNode; fieldClassName?: string };

/** `Input` with its label, hint, and error. */
export function TextInput({ label, hint, error, fieldClassName, id, required, ...props }: ComponentProps<'input'> & LabelledProps) {
  return (
    <Field id={id} label={label} hint={hint} error={error} required={required} className={fieldClassName}>
      <Input required={required} {...props} />
    </Field>
  );
}

/** Native `Select` with its label, hint, and error. */
export function SelectField({ label, hint, error, fieldClassName, id, required, ...props }: ComponentProps<'select'> & LabelledProps) {
  return (
    <Field id={id} label={label} hint={hint} error={error} required={required} className={fieldClassName}>
      <Select required={required} {...props} />
    </Field>
  );
}

/** Native checkbox with its label; submits with `FormData` like any checkbox. */
export function Checkbox({ label, className, ...props }: Omit<ComponentProps<'input'>, 'type'> & { label?: ReactNode }) {
  return (
    <label className={cn('inline-flex items-center gap-2 text-[14px] text-[var(--text)] has-[:disabled]:opacity-50', className)}>
      <input
        {...props}
        type="checkbox"
        className={cn('h-3.5 w-3.5 cursor-pointer accent-[var(--declare)] disabled:cursor-not-allowed', FOCUS)}
      />
      {label}
    </label>
  );
}

/**
 * Radix select for rich option labels. `name` still submits through `FormData`.
 * Radix reserves the empty string, so no option may use `value: ''`.
 */
export function RadixSelect({
  options,
  placeholder,
  className,
  'aria-label': ariaLabel,
  ...root
}: Omit<ComponentProps<typeof RSelect.Root>, 'children'> & {
  options: readonly { value: string; label: ReactNode; disabled?: boolean }[];
  placeholder?: string;
  className?: string;
  'aria-label'?: string;
}) {
  return (
    <RSelect.Root {...root}>
      <RSelect.Trigger
        {...use(FieldContext)}
        aria-label={ariaLabel}
        className={cn(INPUT_CONTROL, 'inline-flex cursor-pointer items-center justify-between gap-2 data-[placeholder]:text-[var(--muted)]', className)}
      >
        <RSelect.Value placeholder={placeholder} />
        <RSelect.Icon>
          <ChevronDown className="h-3.5 w-3.5 text-[var(--muted)]" />
        </RSelect.Icon>
      </RSelect.Trigger>
      <RSelect.Portal>
        <RSelect.Content
          position="popper"
          sideOffset={4}
          className="z-[60] max-h-[var(--radix-select-content-available-height)] min-w-[var(--radix-select-trigger-width)] overflow-y-auto rounded-lg border border-[var(--border)] bg-[var(--bg)] p-1 shadow-[var(--overlay-shadow)]"
        >
          <RSelect.Viewport>
            {options.map((option) => (
              <RSelect.Item
                key={option.value}
                value={option.value}
                disabled={option.disabled}
                className="flex h-8 cursor-pointer items-center justify-between gap-2 rounded-md px-2 text-[14px] text-[var(--text)] outline-none select-none data-[disabled]:cursor-not-allowed data-[disabled]:opacity-50 data-[highlighted]:bg-[var(--surface-hover)] data-[state=checked]:bg-[var(--selected)]"
              >
                <RSelect.ItemText>{option.label}</RSelect.ItemText>
                <RSelect.ItemIndicator>
                  <Check className="h-3.5 w-3.5 text-[var(--declare)]" />
                </RSelect.ItemIndicator>
              </RSelect.Item>
            ))}
          </RSelect.Viewport>
        </RSelect.Content>
      </RSelect.Portal>
    </RSelect.Root>
  );
}

/* ── Overlays ───────────────────────────────────────────────────────────── */

export type OverlayProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: ReactNode;
  subtitle?: ReactNode;
  footer?: ReactNode;
  className?: string;
  children: ReactNode;
};

/** Shared Radix Dialog frame: backdrop, fixed header with close, scrolling body, optional footer. */
function Overlay({ open, onOpenChange, title, subtitle, footer, className, children }: OverlayProps) {
  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-50 bg-[var(--evidence-ink)]/30 transition-opacity duration-150 starting:opacity-0 motion-reduce:transition-none" />
        <Dialog.Content
          {...(subtitle ? {} : { 'aria-describedby': undefined })}
          className={cn(
            'fixed z-50 flex flex-col bg-[var(--bg)] text-[var(--text)] shadow-[var(--overlay-shadow)] duration-200 focus:outline-none motion-reduce:transition-none',
            className,
          )}
        >
          <header className="flex shrink-0 items-start justify-between gap-3 border-b border-[var(--border)] px-4 py-3">
            <div className="min-w-0">
              <Dialog.Title className="m-0 text-[17px] font-semibold tracking-[-0.025em] text-[var(--text)]">{title}</Dialog.Title>
              {subtitle && (
                <Dialog.Description className="m-0 mt-1 text-[13px] text-[var(--muted)] [overflow-wrap:anywhere]">
                  {subtitle}
                </Dialog.Description>
              )}
            </div>
            <Dialog.Close
              aria-label="Close"
              className={cn(
                'inline-flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md border-0 bg-transparent text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]',
                FOCUS,
              )}
            >
              <X className="h-4 w-4" />
            </Dialog.Close>
          </header>
          <div className="min-h-0 flex-1 overflow-y-auto p-4">{children}</div>
          {footer && (
            <footer className="flex shrink-0 items-center justify-end gap-2 border-t border-[var(--border)] px-4 py-3">{footer}</footer>
          )}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}

/** Right slide-over sheet. Override the width with `className`, e.g. `w-[640px]`. */
export function Drawer({ className, ...props }: OverlayProps) {
  return (
    <Overlay
      {...props}
      className={cn('inset-y-0 right-0 w-[440px] max-w-full border-l border-[var(--border)] transition-transform starting:translate-x-full', className)}
    />
  );
}

/** Centered dialog for confirmations and short forms. */
export function Modal({ className, ...props }: OverlayProps) {
  return (
    <Overlay
      {...props}
      className={cn(
        'top-1/2 left-1/2 max-h-[85vh] w-[480px] max-w-[calc(100vw-2rem)] -translate-x-1/2 -translate-y-1/2 rounded-[10px] border border-[var(--border)] transition-opacity starting:opacity-0',
        className,
      )}
    />
  );
}

/* ── Tabs ───────────────────────────────────────────────────────────────── */

export const TAB_STRIP = 'flex gap-6 overflow-x-auto border-b border-[var(--border)]';
export const TAB = cn(
  'inline-flex h-[42px] shrink-0 cursor-pointer items-center gap-1.5 whitespace-nowrap border-0 bg-transparent px-0 text-[14px] font-medium text-[var(--muted)] no-underline hover:text-[var(--declare)] disabled:cursor-not-allowed disabled:opacity-55 disabled:hover:text-[var(--muted)]',
  FOCUS,
  'focus-visible:-outline-offset-2',
);
export const TAB_ACTIVE = 'font-semibold text-[var(--declare)] shadow-[inset_0_-2px_0_var(--declare)]';

/**
 * Tab strip click handler: releases focus after a pointer press. Browsers turn
 * a clicked button into `:focus-visible` on the next key press (a shortcut, a
 * lone modifier), which would ring a tab nobody reached by keyboard. Keyboard
 * activation has `detail` 0 and keeps its focus and ring.
 */
export function dropPointerFocus(event: { readonly detail: number }) {
  if (event.detail > 0 && document.activeElement instanceof HTMLElement) document.activeElement.blur();
}

/** Controlled view switcher: the caller owns `value` (state or URL) and renders the body itself. */
export function Tabs<T extends string>({
  tabs,
  value,
  onChange,
  className,
  'aria-label': ariaLabel,
}: {
  tabs: readonly { id: T; label: ReactNode; disabled?: boolean }[];
  value: T;
  onChange: (id: T) => void;
  className?: string;
  'aria-label': string;
}) {
  return (
    <nav aria-label={ariaLabel} onClick={dropPointerFocus} className={cn(TAB_STRIP, className)}>
      {tabs.map((tab) => (
        <button
          key={tab.id}
          type="button"
          disabled={tab.disabled}
          aria-current={tab.id === value ? 'true' : undefined}
          onClick={() => onChange(tab.id)}
          className={cn(TAB, tab.id === value && TAB_ACTIVE)}
        >
          {tab.label}
        </button>
      ))}
    </nav>
  );
}

/** Radix tabs with panels: arrow-key roving focus and tabpanel wiring. Controlled or uncontrolled. */
export function RadixTabs({
  tabs,
  className,
  'aria-label': ariaLabel,
  ...root
}: Omit<ComponentProps<typeof RTabs.Root>, 'children'> & {
  tabs: readonly { value: string; label: ReactNode; content: ReactNode; disabled?: boolean }[];
  'aria-label': string;
}) {
  return (
    <RTabs.Root {...root} className={className}>
      <RTabs.List aria-label={ariaLabel} className={TAB_STRIP}>
        {tabs.map((tab) => (
          <RTabs.Trigger
            key={tab.value}
            value={tab.value}
            disabled={tab.disabled}
            className={cn(TAB, 'data-[state=active]:font-semibold data-[state=active]:text-[var(--declare)] data-[state=active]:shadow-[inset_0_-2px_0_var(--declare)]')}
          >
            {tab.label}
          </RTabs.Trigger>
        ))}
      </RTabs.List>
      {tabs.map((tab) => (
        <RTabs.Content key={tab.value} value={tab.value} className={cn('pt-4', FOCUS)}>
          {tab.content}
        </RTabs.Content>
      ))}
    </RTabs.Root>
  );
}
