/**
 * The pieces the Observe pages share (Traces, Logs, Overview, Dashboards and
 * Browser): the top bar with its signal tabs, the problem notice, the
 * segmented control and the URL-driven drawer. Internal; pages place them.
 */
import type { ReactNode } from 'react';
import { Link, useNavigate } from 'react-router';
import { AccessRequest } from '~/components/AccessRequest';
import { Drawer, Notice, cn } from '~/components/ui/primitives';
import type { ShownProblem } from '~/server/session';

export type { ShownProblem };

const SIGNALS = [
  ['overview', 'Overview'],
  ['logs', 'Logs'],
  ['metrics', 'Metrics'],
  ['traces', 'Traces'],
  ['browser', 'Browser'],
  ['dashboards', 'Dashboards'],
] as const;

/**
 * The 58px Observe bar: the breadcrumb, then one tab per signal. `trail`
 * follows "Observe" and `current` marks the open tab. `links` replaces the
 * Logs and Traces hrefs, so a page can carry its range and selection across.
 */
export function ObserveTop({
  base,
  tenant,
  current,
  trail,
  links,
}: {
  base: string;
  tenant: string;
  current: (typeof SIGNALS)[number][0];
  trail: ReactNode;
  links?: { logs?: string; traces?: string };
}) {
  const hrefs: Record<string, string | undefined> = {
    overview: `${base}/observe/overview`,
    logs: `${base}/observe?signal=logs`,
    traces: `${base}/observe`,
    browser: `${base}/rum`,
    dashboards: `${base}/observe/dashboards`,
    ...links,
  };
  return (
    <header className="flex min-h-[58px] flex-wrap items-center gap-x-12 gap-y-2 border-b border-[var(--border)] px-6">
      <p className="m-0 text-[13px] text-[var(--muted)] [&_a]:text-[var(--muted)] [&_a]:no-underline [&_a:hover]:text-[var(--declare)] [&_strong]:font-semibold [&_strong]:text-[var(--text)]">
        <span>{tenant}</span> / <Link to={`${base}/observe/overview`}>Observe</Link> / {trail}
      </p>
      <nav className="flex self-stretch overflow-x-auto" aria-label="Signal">
        {SIGNALS.map(([id, label]) => {
          const href = hrefs[id];
          const tab = 'flex items-center whitespace-nowrap px-3.5 text-[13px] font-medium no-underline';
          return href ? (
            <Link
              key={id}
              to={href}
              aria-current={id === current ? 'page' : undefined}
              className={cn(
                tab,
                'focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]',
                id === current ? 'text-[var(--text)] shadow-[inset_0_-2px_0_var(--declare)]' : 'text-[var(--muted)] hover:text-[var(--text)]'
              )}
            >
              {label}
            </Link>
          ) : (
            // Metrics has no page in this UI yet; the tab says so instead of opening Traces.
            <span key={id} title={`${label} is not available in this UI yet`} className={cn(tab, 'text-[var(--muted)] opacity-55')}>
              {label}
            </span>
          );
        })}
      </nav>
    </header>
  );
}

/** What to do about a problem: when to retry a throttle, else the server's remediation. */
export function guidance(issue: ShownProblem): string {
  const wait = (issue.details as { retry_after_seconds?: number } | null | undefined)?.retry_after_seconds;
  if (!wait) return issue.remediation ?? issue.detail ?? '';
  const minutes = Math.ceil(wait / 60);
  return `Try again in ${wait < 60 ? `${wait} seconds` : `${minutes} minute${minutes === 1 ? '' : 's'}`}.`;
}

/**
 * A refused read or action. The code is the server's verbatim; a refusal for
 * lack of permission also offers the access request to copy.
 */
export function ProblemNotice({ problem, title, children, testid }: { problem: ShownProblem; title?: string; children?: ReactNode; testid?: string }) {
  const denied = problem.status === 403;
  return (
    <div data-testid={testid}>
      <Notice tone={denied ? 'warn' : 'danger'} title={title ?? problem.title} detail={children ?? guidance(problem)} code={problem.code}>
        {denied && <AccessRequest action={title ?? problem.title} />}
      </Notice>
    </div>
  );
}

/**
 * A segmented choice. An item with `to` is a link, so the choice is a URL;
 * one with `onClick` is a button for a choice resolved at the click.
 */
export function Seg({
  label,
  items,
}: {
  label: string;
  items: readonly ({ key: string; label: ReactNode; current: boolean; title?: string } & ({ to: string; onClick?: never } | { onClick: () => void; to?: never }))[];
}) {
  return (
    <div role="group" aria-label={label} className="inline-flex max-w-full overflow-x-auto">
      {items.map((item) => {
        const className = cn(
          '-ml-px inline-flex h-8 cursor-pointer items-center border px-3 text-[13px] font-medium whitespace-nowrap no-underline first:ml-0 first:rounded-l-[2px] last:rounded-r-[2px]',
          'focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]',
          item.current
            ? 'z-10 border-[var(--selected-border)] bg-[var(--selected)] text-[var(--text)]'
            : 'border-[var(--border)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--text)]'
        );
        return item.to ? (
          <Link key={item.key} to={item.to} title={item.title} aria-current={item.current ? 'true' : undefined} preventScrollReset className={className}>
            {item.label}
          </Link>
        ) : (
          <button key={item.key} type="button" title={item.title} aria-pressed={item.current} onClick={item.onClick} className={className}>
            {item.label}
          </button>
        );
      })}
    </div>
  );
}

/**
 * A drawer whose open state lives in the URL: the page renders it while its
 * query parameter is present, and the backdrop, the close control and Escape
 * all navigate to `close`, which writes nothing.
 */
export function UrlDrawer({ title, close, wide = false, footer, children }: { title: ReactNode; close: string; wide?: boolean; footer?: ReactNode; children: ReactNode }) {
  const navigate = useNavigate();
  return (
    <Drawer
      open
      onOpenChange={(open) => {
        if (!open) void navigate(close, { preventScrollReset: true });
      }}
      title={title}
      footer={footer}
      className={wide ? 'w-[720px]' : undefined}
    >
      {children}
    </Drawer>
  );
}
