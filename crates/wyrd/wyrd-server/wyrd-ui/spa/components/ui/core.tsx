/**
 * Browser-safe React UI primitives shared by both the legacy SSR host and the
 * TanStack SPA. Zero `react-router`, server, or Node SDK imports.
 */
import { createContext, use, useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import type { ComponentProps, KeyboardEvent as ReactKeyboardEvent, ReactNode, RefObject } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import * as RTabs from '@radix-ui/react-tabs';
import { Check, ChevronDown, CircleCheck, CircleDashed, CircleX, Info, TriangleAlert, X, type LucideIcon } from 'lucide-react';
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
export function StatusBadge({
  tone,
  icon,
  children,
  className,
}: {
  tone: keyof typeof STATUS;
  /** Replaces the tone's glyph. */
  icon?: LucideIcon;
  children: ReactNode;
  className?: string;
}) {
  const { ink } = STATUS[tone];
  const Icon = icon ?? STATUS[tone].Icon;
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
export function CopyButton({ text, label = 'Copy', className = CONTROL }: { text: string | (() => string); label?: ReactNode; className?: string }) {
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

/** One choice in a menu. */
export const MENU_ROW = cn(
  'flex h-8 w-full cursor-pointer items-center gap-2 rounded-md border-0 bg-transparent px-2.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--declare-soft)] hover:text-[var(--declare)] disabled:pointer-events-none disabled:opacity-50',
  FOCUS,
  'focus-visible:-outline-offset-2',
);
export const MENU_ROW_ACTIVE = 'bg-[var(--declare-soft)] font-medium text-[var(--declare)]';

/**
 * Button that opens a small non-modal panel beneath itself. Closes on Escape
 * or on a press outside; Escape and `close` return focus to the button.
 */
export function Dropdown({
  trigger,
  triggerLabel,
  triggerVariant = 'default',
  triggerClassName,
  panelLabel,
  align = 'start',
  id,
  disabled,
  className,
  children,
}: {
  trigger: ReactNode;
  triggerLabel?: string;
  triggerVariant?: ButtonVariant;
  triggerClassName?: string;
  panelLabel: string;
  align?: 'start' | 'end';
  id?: string;
  disabled?: boolean;
  className?: string;
  children: (close: () => void) => ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);

  function close() {
    setOpen(false);
    triggerRef.current?.focus();
  }

  useEffect(() => {
    if (!open) return;
    function onPointerDown(event: PointerEvent) {
      if (!rootRef.current?.contains(event.target as Node)) setOpen(false);
    }
    // Captured first, so one Escape inside closes the menu and not the dialog or record around it.
    function onEscapeInside(event: KeyboardEvent) {
      if (event.key !== 'Escape' || !rootRef.current?.contains(event.target as Node)) return;
      event.stopPropagation();
      close();
    }
    // Bubbled to the document: after a focused widget can consume Escape, before a record drawer's window listener.
    function onEscapeOutside(event: KeyboardEvent) {
      if (event.key !== 'Escape' || event.defaultPrevented || rootRef.current?.contains(event.target as Node)) return;
      event.stopPropagation();
      event.preventDefault();
      close();
    }
    document.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onEscapeInside, true);
    document.addEventListener('keydown', onEscapeOutside);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onEscapeInside, true);
      document.removeEventListener('keydown', onEscapeOutside);
    };
  }, [open]);

  return (
    <div ref={rootRef} className="shrink-0">
      <Button
        ref={triggerRef}
        id={id}
        type="button"
        disabled={disabled}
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
        <DropdownPanel trigger={triggerRef} label={panelLabel} align={align} className={className}>
          {children(close)}
        </DropdownPanel>
      )}
    </div>
  );
}

/** Pixels between a panel and the window's edge, and between a panel and its button. */
const PANEL_EDGE = 8;
const PANEL_GAP = 6;

/**
 * An open panel in the browser's top layer, so no scrolling or clipping
 * ancestor cuts it off. It sits below its button, or above when only that
 * side has room, and always inside the window.
 */
function DropdownPanel({
  trigger,
  label,
  align,
  className,
  children,
}: {
  trigger: RefObject<HTMLButtonElement | null>;
  label: string;
  align: 'start' | 'end';
  className?: string;
  children: ReactNode;
}) {
  const panelRef = useRef<HTMLDivElement>(null);
  // Content mounts once the panel is shown, because a hidden field cannot take focus.
  const [shown, setShown] = useState(false);

  useLayoutEffect(() => {
    const panel = panelRef.current;
    const button = trigger.current;
    if (!panel || !button) return;
    const place = () => {
      const box = button.getBoundingClientRect();
      const { clientWidth, clientHeight } = document.documentElement;
      panel.style.setProperty('--trigger-width', `${box.width}px`);
      // Measured from the left edge, where the window does not squeeze it.
      panel.style.left = '0px';
      const { offsetWidth: width, offsetHeight: height } = panel;
      const left = align === 'end' ? box.right - width : box.left;
      const below = box.bottom + PANEL_GAP;
      const above = box.top - PANEL_GAP - height;
      const top = below + height > clientHeight - PANEL_EDGE && above >= PANEL_EDGE ? above : below;
      const inside = (at: number, size: number, room: number) => Math.max(PANEL_EDGE, Math.min(at, room - size - PANEL_EDGE));
      panel.style.left = `${inside(left, width, clientWidth)}px`;
      panel.style.top = `${inside(top, height, clientHeight)}px`;
    };
    const onScroll = (event: Event) => {
      if (!panel.contains(event.target as Node)) place();
    };
    panel.showPopover();
    setShown(true);
    // Also reports the first size, so the panel is placed before it is painted.
    const sizes = new ResizeObserver(place);
    sizes.observe(panel);
    sizes.observe(button);
    window.addEventListener('resize', place);
    document.addEventListener('scroll', onScroll, true);
    return () => {
      sizes.disconnect();
      window.removeEventListener('resize', place);
      document.removeEventListener('scroll', onScroll, true);
      panel.hidePopover();
    };
  }, [trigger, align]);

  return (
    <div
      ref={panelRef}
      popover="manual"
      role="dialog"
      aria-label={label}
      className={cn(
        'fixed inset-auto m-0 max-h-[calc(100dvh-16px)] max-w-[calc(100vw-16px)] min-w-[220px] overflow-y-auto rounded-lg border border-[var(--border)] bg-[var(--bg)] p-1 text-[var(--text)] shadow-[var(--overlay-shadow)]',
        className,
      )}
    >
      {shown && children}
    </div>
  );
}

export interface MenuOption<T extends string> {
  readonly value: T;
  readonly label: string;
  readonly disabled?: boolean;
}

/** Choose one of a few named values. `placeholder` stands in while `value` is none of them. */
export function SelectMenu<T extends string>({
  options,
  value,
  onChange,
  prefix,
  placeholder = '',
  triggerVariant,
  triggerClassName,
  align,
  ariaLabel,
  id,
  disabled,
  more,
}: {
  options: readonly MenuOption<T>[];
  value: string;
  onChange: (value: T) => void;
  /** What the value is, written before it inside the button. */
  prefix?: string;
  placeholder?: string;
  triggerVariant?: ButtonVariant;
  triggerClassName?: string;
  align?: 'start' | 'end';
  ariaLabel?: string;
  id?: string;
  disabled?: boolean;
  /** The button that reads further options, last in the open list. */
  more?: ReactNode;
}) {
  const label = options.find((option) => option.value === value)?.label ?? placeholder;
  const name = ariaLabel ?? prefix ?? 'Options';
  return (
    <Dropdown
      id={id}
      disabled={disabled}
      align={align}
      panelLabel={name}
      triggerLabel={`${name} ${label}`}
      triggerVariant={triggerVariant}
      triggerClassName={cn('gap-1.5', triggerClassName)}
      className="max-h-[260px] w-max min-w-[max(var(--trigger-width),150px)]"
      trigger={
        <>
          {prefix && <span className="font-normal text-[var(--muted)]">{prefix}</span>}
          <span className="min-w-0 truncate">{label}</span>
          <ChevronDown size={13} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
        </>
      }
    >
      {(close) => (
        <MenuOptions
          label={name}
          options={options}
          value={value}
          more={more}
          onClose={close}
          onPick={(next) => {
            close();
            if (next !== value) onChange(next);
          }}
        />
      )}
    </Dropdown>
  );
}

/** The open list. Focus starts on the chosen option and moves to the first of any added later; the arrow keys, Home and End move it. */
function MenuOptions<T extends string>({
  label,
  options,
  value,
  more,
  onPick,
  onClose,
}: {
  label: string;
  options: readonly MenuOption<T>[];
  value: string;
  more?: ReactNode;
  onPick: (value: T) => void;
  onClose: () => void;
}) {
  const list = useRef<HTMLDivElement>(null);
  const enabled = () => [...(list.current?.querySelectorAll<HTMLButtonElement>('button:enabled') ?? [])];
  useEffect(() => {
    const items = enabled();
    (items.find((item) => item.getAttribute('aria-selected') === 'true') ?? items[0])?.focus();
  }, []);
  const shown = useRef(options.length);
  useEffect(() => {
    if (options.length > shown.current) list.current?.querySelectorAll<HTMLElement>('[role=option]')[shown.current]?.focus();
    shown.current = options.length;
  }, [options.length]);

  function onKeyDown(event: ReactKeyboardEvent<HTMLDivElement>) {
    // Focus returns to the button first, so Tab continues from there.
    if (event.key === 'Tab') return onClose();
    const items = enabled();
    const at = items.findIndex((item) => item === document.activeElement);
    const next = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: items.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    items[Math.max(0, Math.min(items.length - 1, next))]?.focus();
  }

  return (
    <div ref={list} onKeyDown={onKeyDown}>
      <div role="listbox" aria-label={label}>
        {options.map((option) => {
          const active = option.value === value;
          return (
            <button
              key={option.value}
              type="button"
              role="option"
              tabIndex={-1}
              aria-selected={active}
              disabled={option.disabled}
              onClick={() => onPick(option.value)}
              className={cn(MENU_ROW, active && MENU_ROW_ACTIVE)}
            >
              <span className="min-w-0 flex-1 truncate">{option.label}</span>
              {active && <Check size={14} aria-hidden="true" className="shrink-0" />}
            </button>
          );
        })}
      </div>
      {more}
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
 * Label, hint, and error around one control. `Input`, `Textarea`, and
 * `PasswordInput` inside automatically pick up `id` and aria wiring so
 * `<label>` always associates programmatically.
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

type LabelledProps = { label: ReactNode; hint?: ReactNode; error?: ReactNode; fieldClassName?: string };

/** `Input` with its label, hint, and error. */
export function TextInput({ label, hint, error, fieldClassName, id, required, ...props }: ComponentProps<'input'> & LabelledProps) {
  return (
    <Field id={id} label={label} hint={hint} error={error} required={required} className={fieldClassName}>
      <Input required={required} {...props} />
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
  // Radix returns focus only to a `Dialog.Trigger`; these overlays open from their caller's state.
  const opener = useRef<Element | null>(null);
  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-50 bg-[var(--evidence-ink)]/30 transition-opacity duration-150 starting:opacity-0 motion-reduce:transition-none" />
        <Dialog.Content
          {...(subtitle ? {} : { 'aria-describedby': undefined })}
          onOpenAutoFocus={() => {
            opener.current = document.activeElement;
          }}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            if (opener.current instanceof HTMLElement) opener.current.focus({ preventScroll: true });
          }}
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
