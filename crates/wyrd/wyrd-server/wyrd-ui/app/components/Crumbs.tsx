import { Fragment } from 'react';
import { Link } from 'react-router';

export interface CrumbItem {
  label: string;
  href?: string;
}

/** Breadcrumb bar at the top of tenant pages, matching Wyrd Evidence Thread styling. */
export function Crumbs({ items }: { items: readonly CrumbItem[] }) {
  return (
    <nav
      aria-label="Breadcrumb"
      className="flex flex-wrap items-center gap-1.5 border-b border-[var(--border-soft)] bg-[var(--bg)] px-6 py-2.5 font-mono text-[12px] text-[var(--muted)]"
    >
      {items.map((item, idx) => (
        <Fragment key={`${item.label}-${idx}`}>
          {idx > 0 && (
            <span aria-hidden="true" className="text-[var(--border)]">
              /
            </span>
          )}
          {item.href ? (
            <Link to={item.href} className="text-[var(--muted)] no-underline hover:text-[var(--declare)] hover:underline">
              {item.label}
            </Link>
          ) : (
            <span className={idx === items.length - 1 ? 'font-medium text-[var(--text)]' : undefined}>{item.label}</span>
          )}
        </Fragment>
      ))}
    </nav>
  );
}
