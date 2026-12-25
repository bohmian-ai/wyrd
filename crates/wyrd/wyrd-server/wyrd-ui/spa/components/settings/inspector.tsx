/**
 * The inventory-and-inspector frame shared by the workspace settings pages:
 * a compact title band, a full-height list, and one selected record beside it.
 * Below the `lg` width the inspector takes the list's place until it closes.
 */
import type { ReactNode } from 'react';
import { X, type LucideIcon } from 'lucide-react';
import { Button, cn } from '@spa/components/ui/core';

/** The page's title, one line of context, and its actions. */
export function PageBand({ title, detail, children }: { title: string; detail: string; children?: ReactNode }) {
  return (
    <header className="flex min-h-[52px] flex-wrap items-center justify-between gap-x-4 gap-y-2 border-b border-[var(--border)] px-[19px] py-2">
      <div className="flex min-w-0 flex-wrap items-baseline gap-x-2">
        <h1 className="m-0 text-[16px] font-semibold tracking-[-0.02em] text-[var(--text)]">{title}</h1>
        <p className="m-0 text-[13px] text-[var(--muted)]">{detail}</p>
      </div>
      {children && <div className="flex flex-wrap items-center gap-2 text-[13px]">{children}</div>}
    </header>
  );
}

/** A list with the selected record's inspector beside it, or in its place when narrow. */
export function InspectorLayout({ label, inspector, children }: { label: string; inspector: ReactNode; children: ReactNode }) {
  const open = Boolean(inspector);
  return (
    <div className={cn('grid flex-1', open && 'lg:grid-cols-[minmax(0,1fr)_350px]')}>
      <div className={cn('min-w-0', open && 'max-lg:hidden')}>{children}</div>
      {open && (
        <aside aria-label={label} className="min-w-0 border-[var(--border)] lg:border-l">
          {inspector}
        </aside>
      )}
    </div>
  );
}

/** The selected record's name with the control that closes it. */
export function InspectorHeading({ title, icon: Icon, onClose, children }: { title: string; icon?: LucideIcon; onClose: () => void; children?: ReactNode }) {
  return (
    <div className="px-4 pt-4 pb-3">
      <div className="flex items-start gap-2">
        {Icon && <Icon size={15} aria-hidden="true" className="mt-2 shrink-0 text-[var(--muted)]" />}
        <h2 className="m-0 min-w-0 flex-1 pt-1 text-[16px] font-semibold tracking-[-0.02em] [overflow-wrap:anywhere] text-[var(--text)]">{title}</h2>
        <Button type="button" aria-label="Close details" onClick={onClose} className="w-8 shrink-0 px-0">
          <X size={15} aria-hidden="true" />
        </Button>
      </div>
      <div className="mt-2 flex items-center justify-between gap-3 text-[13px] text-[var(--muted)]">{children}</div>
    </div>
  );
}

/** Facts about the selected record, one per line. */
export function Facts({ items }: { items: readonly (readonly [label: string, value: ReactNode])[] }) {
  return (
    <dl className="m-0 divide-y divide-[var(--border)] border-y border-[var(--border)] text-[13px]">
      {items.map(([label, value]) => (
        <div key={label} className="flex min-h-[45px] items-center justify-between gap-4 px-4 py-2">
          <dt className="shrink-0 text-[var(--muted)]">{label}</dt>
          <dd className="m-0 min-w-0 text-right font-semibold [overflow-wrap:anywhere] text-[var(--text)]">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

/** One consequence worth reading before acting, tinted across the inspector's width. */
export function InspectorNote({ icon: Icon, children }: { icon: LucideIcon; children: ReactNode }) {
  return (
    <p className="m-0 flex gap-2 bg-[var(--declare-soft)] px-4 py-3 text-[13px] text-[var(--text)]">
      <Icon size={15} aria-hidden="true" className="mt-0.5 shrink-0 text-[var(--declare)]" />
      <span>{children}</span>
    </p>
  );
}

/** A titled part of the inspector, with its own action on the right. */
export function InspectorSection({ title, action, children }: { title: string; action?: ReactNode; children?: ReactNode }) {
  return (
    <section aria-label={title}>
      <div className="flex min-h-[42px] items-center justify-between gap-2 border-b border-[var(--border)] bg-[var(--surface-2)] px-4 py-1">
        <h3 className="m-0 text-[14px] font-semibold text-[var(--text)]">{title}</h3>
        {action}
      </div>
      {children}
    </section>
  );
}
