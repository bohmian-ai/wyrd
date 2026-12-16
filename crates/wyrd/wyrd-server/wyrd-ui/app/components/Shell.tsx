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
 *
 * On a narrow screen the location row wraps: the page's controls move below
 * the breadcrumb and wrap among themselves, so none is clipped or covered.
 */
import type { ReactNode } from 'react';
import { Link } from 'react-router';
import { ChevronRight, Waypoints, X } from 'lucide-react';
import { cn } from '~/components/ui/primitives';

/** The route handle a page exports when it draws its own frame. */
export const OWN_FRAME = { frame: true } as const;

export type Crumb = { readonly label: string; readonly to?: string; readonly title?: string };

/** What the tenant shell offers the page it frames, through the outlet context. */
export type ShellContext = {
  /** The viewer the shell's Recent is kept for: the principal the newest authenticated read answered as. */
  readonly viewer: string;
  /** An Experiment page reports the Run it loaded, by id and name, so Recent admits only a Run that opened; null when none has. */
  runOpened(run: { readonly run: string; readonly label: string } | null): void;
  /**
   * A page reports the principal an authenticated read it made in the browser
   * (a fetcher, a resource route) answered as, so the shell's Recent follows
   * the newest viewer even when no loader under the tenant ran again.
   */
  viewerSeen(viewer: string): void;
};

/**
 * The fetcher key of a page's record read: a trace page's span, or an Observe
 * list's log record. The shell reads the same fetcher, so the viewer an
 * answer names reaches Recent in the render that delivers it.
 */
export const SPAN_FETCHER = 'observe-span';

/**
 * The span fetcher's reads, numbered by a counter that only grows: each read
 * sends its number as `seq` and its answer echoes it. `active` is the read
 * a page asked last, with the page read it was asked under. The shell
 * takes the viewer only from that read's answer, and only while that page
 * read is still a route's data in the same render, so an answer asked before
 * the page was read again, or after it closed, never names a viewer.
 */
export const spanReads: { seq: number; active?: { seq: number; trace: unknown } } = { seq: 0 };

/**
 * The location row's scope chip: the one Service a list is scoped to, as a
 * Service's links apply it, with the link that removes it. A long name
 * truncates inside a bounded chip; the chip's title and the remove link's
 * label carry it whole.
 */
export function ScopeChip({ service, remove }: { service: string; remove: string }) {
  return (
    <span
      data-scope="service"
      title={`Service ${service}`}
      className="inline-flex h-6 min-w-0 max-w-[min(240px,100%)] items-center gap-1.5 rounded-[2px] bg-[var(--declare-soft)] px-1.5 text-[12px] text-[var(--declare)]"
    >
      <Waypoints className="h-3 w-3 flex-none" aria-hidden="true" />
      <span className="flex-none">service</span>
      <b className="min-w-0 truncate font-medium text-[var(--text)]">{service}</b>
      <Link to={remove} aria-label={`Remove Service scope ${service}`} className="inline-flex flex-none text-[var(--muted)] no-underline hover:text-[var(--text)]">
        <X className="h-3 w-3" aria-hidden="true" />
      </Link>
    </span>
  );
}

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
      <div className="flex min-h-10 min-w-0 flex-none flex-wrap items-center gap-x-2 gap-y-1 border-b border-[var(--border-soft)] bg-[var(--surface)] py-[3px] pr-3 pl-4 text-[13px]">
        <nav aria-label="Breadcrumb" className="flex min-w-0 max-w-full items-center gap-1.5 text-[var(--muted)]">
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
        {tools && (
          <div data-tools className="flex min-w-0 max-w-full flex-wrap items-center gap-2">
            {tools}
          </div>
        )}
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
