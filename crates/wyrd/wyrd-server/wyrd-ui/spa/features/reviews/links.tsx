/** How every page names a pull request and opens one of its reviews. */
import type { ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { LINK, cn } from '@spa/components/ui/core';
import type { ReviewedPullRequest } from '@spa/generated/contracts';
import type { PullSearch } from '@spa/lib/investigation';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

/** A pull request's page, named by the provider's stable repository ID because its name can change. */
export const pullPath = (tenant: string, { host, repository_id, number }: ReviewedPullRequest) =>
  `/t/${encodeURIComponent(tenant)}/pulls/${encodeURIComponent(host)}/${encodeURIComponent(repository_id)}/${number}`;

/** Opens one Verifier of an exact review, on whichever page of the review holds it. */
export const memberSearch = (generation: string, execution: string): PullSearch => ({ generation, execution, around: execution });

/** Opens one pull request: pinned to `search.generation`, or following its latest review without one. */
export function PullLink({
  pull,
  search = {},
  className,
  children,
}: {
  readonly pull: ReviewedPullRequest;
  readonly search?: PullSearch;
  readonly className?: string;
  readonly children: ReactNode;
}) {
  const { tenant } = useTenantSession();
  return (
    <Link to={pullPath(tenant, pull) as never} search={search as never} className={cn(LINK, className)}>
      {children}
    </Link>
  );
}
