/**
 * How to register one connected repository
 * (`/t/$tenantKey/repositories/declare/$repositoryId`). Declaration runs from a
 * checkout with the CLI; this page gives the file and the command and writes
 * nothing.
 */
import type { ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useInfiniteQuery, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowUpRight, RefreshCw } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { ReadState } from '@spa/components/FacetRail';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { Button, LINK, Notice, StatusBadge, cn } from '@spa/components/ui/core';
import { githubConnectionQueryOptions, queryKeys, repositoriesQueryOptions } from '@spa/lib/queries';
import { TopBarTitle, useTenantSession } from '@spa/routes/tenant/TenantLayout';

const WYRD_TOML = `# wyrd.toml at the repository root. provider, host and repository_id
# are inferred from origin and verified by the server.
[repository.verified_by]
verifier = [
  "./review/pr-review.yaml",
]
runs_on = { kind = "pull_request" }
`;

export default function DeclarePage({ repositoryId }: { readonly repositoryId: string }) {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const base = `/t/${encodeURIComponent(tenant)}`;
  const connection = useQuery(githubConnectionQueryOptions(tenant, principal_id));
  const repository = connection.data?.repositories.find((each) => each.repository_id === repositoryId);
  const declared = useInfiniteQuery({
    ...repositoriesQueryOptions(tenant, principal_id, { repository_id: repositoryId, limit: 1 }),
    enabled: repository !== undefined,
  });
  const entry = declared.data?.pages[0]?.items[0];
  return (
    <div className="mx-auto grid w-full max-w-[860px] gap-6 p-6 max-[740px]:p-3.5">
      <TopBarTitle title={repository?.full_name ?? repositoryId} version="Declare" />
      <ReadState query={connection} loading="Loading the GitHub connection…">
        {(view) =>
          !repository ? (
            <Notice
              tone="warn"
              title="GitHub does not grant access to this repository"
              detail={
                <>
                  Repository {repositoryId} is not reachable through this workspace's installation.{' '}
                  <Link to={`${base}/settings/integrations` as never} className={LINK}>
                    Open the GitHub connection
                  </Link>
                </>
              }
            />
          ) : (
            <>
              <header className="flex flex-wrap items-center gap-x-4 gap-y-2">
                <h2 className="m-0 mr-auto text-[20px] font-semibold tracking-[-0.03em]">{repository.full_name}</h2>
                <StatusBadge tone="ok" className="text-[13px]">
                  GitHub access granted
                </StatusBadge>
                <a
                  href={`https://${view.host}/${repository.full_name}`}
                  target="_blank"
                  rel="noreferrer"
                  className={cn(LINK, 'inline-flex items-center gap-1 text-[13px]')}
                >
                  View on GitHub
                  <ArrowUpRight size={14} aria-hidden="true" />
                </a>
              </header>
              {entry?.name && entry.opens ? (
                <Notice
                  tone="ok"
                  title="This repository has a Card"
                  detail={<CardLink card={{ kind: 'Repository', name: entry.name, version: entry.opens }} />}
                />
              ) : (
                <ol className="m-0 grid list-none gap-6 p-0">
                  <Step title="1. Add wyrd.toml">
                    <CodeBlock code={WYRD_TOML} language="toml" label="wyrd.toml" copyable />
                  </Step>
                  <Step title="2. Set the Verifier path">
                    <p className="m-0 text-[14px]">
                      Replace <code className="font-mono text-[13px]">./review/pr-review.yaml</code> with your own Verifier. The path is
                      relative to wyrd.toml.
                    </p>
                  </Step>
                  <Step title="3. Declare the repository">
                    <CodeBlock code="wyrd declare wyrd.toml" label="From the repository root" copyable />
                    <p className="m-0 text-[13px] text-[var(--muted)]">
                      Declaring selects this version. New pull request changes then start its Verifiers.
                    </p>
                  </Step>
                </ol>
              )}
              <div className="flex flex-wrap gap-3">
                <Button
                  type="button"
                  disabled={declared.isFetching}
                  onClick={() => void client.invalidateQueries({ queryKey: queryKeys.repositoriesPrefix(tenant, principal_id) })}
                >
                  <RefreshCw size={14} aria-hidden="true" />
                  Check again
                </Button>
                <Link to={`${base}/repositories` as never} className={cn(LINK, 'self-center')}>
                  Back to repositories
                </Link>
              </div>
            </>
          )
        }
      </ReadState>
    </div>
  );
}

function Step({ title, children }: { readonly title: string; readonly children: ReactNode }) {
  return (
    <li className="grid gap-2">
      <h3 className="m-0 text-[15px] font-semibold">{title}</h3>
      {children}
    </li>
  );
}
