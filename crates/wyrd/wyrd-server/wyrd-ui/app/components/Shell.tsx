/**
 * The tenant shell's work area: a 40px location row (breadcrumb, then whatever
 * scope chip, time control and actions the page supplies), the page body, and
 * a 24px status line (the page's own text on the left, `⌘K jump` on the
 * right). The status line runs beneath the tenant sidebar too: it reaches left
 * by the layout's `--side-w`, which the narrow layout sets to zero.
 *
 * The tenant layout draws one around every page with a `Product › Destination`
 * breadcrumb. A page that supplies its own breadcrumb, actions or status
 * exports `handle = { frame: true }` and renders its own `ShellFrame`, so all
 * of it renders on the server with the page.
 */
import type { ReactNode } from 'react';
import { Link } from 'react-router';
import { ChevronRight } from 'lucide-react';
import { cn } from '~/components/ui/primitives';

/** The route handle a page exports when it draws its own frame. */
export const OWN_FRAME = { frame: true } as const;

export type Crumb = { readonly label: string; readonly to?: string; readonly title?: string };

export function ShellFrame({
  crumbs,
  tools,
  status,
  scroll = true,
  children,
}: {
  crumbs: readonly Crumb[];
  /** The page's time control and actions, right of the breadcrumb. */
  tools?: ReactNode;
  /** The status line's left side. */
  status?: ReactNode;
  /** Whether the body scrolls as one region; a page with its own scrolling panes passes false. */
  scroll?: boolean;
  children: ReactNode;
}) {
  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col">
      <div className="flex h-10 min-w-0 flex-none items-center gap-2 border-b border-[var(--border-soft)] bg-[var(--surface)] pr-3 pl-4 text-[13px]">
        <nav aria-label="Breadcrumb" className="flex min-w-0 items-center gap-1.5 text-[var(--muted)]">
          {crumbs.map((crumb, at) => {
            const last = at === crumbs.length - 1;
            return (
              <span key={at} className="flex min-w-0 items-center gap-1.5">
                {at > 0 && <ChevronRight aria-hidden="true" className="h-3 w-3 flex-none opacity-60" />}
                {last ? (
                  <b aria-current="page" title={crumb.title ?? crumb.label} className="truncate font-medium text-[var(--text)]">
                    {crumb.label}
                  </b>
                ) : crumb.to ? (
                  <Link to={crumb.to} className="truncate text-[var(--muted)] no-underline hover:text-[var(--text)]">
                    {crumb.label}
                  </Link>
                ) : (
                  <span className="truncate">{crumb.label}</span>
                )}
              </span>
            );
          })}
        </nav>
        <span className="min-w-0 flex-1" />
        {tools && <div className="flex flex-none items-center gap-2">{tools}</div>}
      </div>
      <div className={cn('min-h-0 min-w-0 flex-1 bg-[var(--surface)]', scroll ? 'overflow-auto' : 'flex flex-col overflow-hidden')}>{children}</div>
      <div
        role="status"
        className="ml-[calc(-1*var(--side-w,0px))] flex h-6 flex-none items-center gap-3 overflow-hidden border-t border-[var(--border-soft)] bg-[var(--bg)] px-3 font-mono text-[11px] tracking-normal whitespace-nowrap text-[var(--muted)]"
      >
        <span className="min-w-0 truncate">{status}</span>
        <span className="ml-auto flex-none">⌘K jump</span>
      </div>
    </div>
  );
}
