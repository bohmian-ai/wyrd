/** What the Gateway's four pages share. */
import { useNavigate } from '@tanstack/react-router';
import { TriangleAlert } from 'lucide-react';
import { Button, cn } from '@spa/components/ui/core';
import type { PageRead } from '@spa/features/observe/shared';
import type { GatewaySearch } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';

export interface GatewayPageProps {
  readonly tenant: string;
  readonly viewer: string;
  /** The console path of this workspace. */
  readonly base: string;
  readonly search: GatewaySearch;
}

/** Show another place in the Gateway without leaving the page. */
export function useGatewayNavigate(base: string) {
  const navigate = useNavigate();
  return (search: GatewaySearch, replace = false) =>
    void navigate({ to: `${base}/settings/gateway` as never, search: search as never, replace, resetScroll: false });
}

/** Why one part of a page is missing, in its place, with a way to ask for it again. */
export function PartProblem({
  query,
  title,
  className,
}: {
  readonly query: Pick<PageRead<unknown>, 'error' | 'isFetching' | 'refetch'>;
  readonly title: string;
  readonly className?: string;
}) {
  if (!query.error) return null;
  const problem = shownProblem(query.error);
  return (
    <div
      role="alert"
      className={cn(
        'flex min-h-14 flex-wrap items-center gap-x-2 gap-y-1 bg-[var(--surface-2)] px-3.5 py-2 text-[13px] text-[var(--warn-text)]',
        className,
      )}
    >
      <TriangleAlert size={16} aria-hidden="true" className="shrink-0" />
      <span className="font-medium">{title}</span>
      <span className="text-[var(--muted)]">
        {problem.title}
        {problem.code && <code className="ml-2 text-[12px]">{problem.code}</code>}
      </span>
      <Button type="button" size="xs" className="ml-auto" disabled={query.isFetching} onClick={() => void query.refetch()}>
        Retry
      </Button>
    </div>
  );
}

const DAY = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });
const CLOCK = new Intl.DateTimeFormat('en-US', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZone: 'UTC' });

/** A UTC day → "Dec 17". */
export const utcDay = (at: string | Date): string => DAY.format(new Date(at));
/** A UTC time of day → "14:32 UTC". */
export const utcClock = (at: string | Date): string => `${CLOCK.format(new Date(at))} UTC`;
