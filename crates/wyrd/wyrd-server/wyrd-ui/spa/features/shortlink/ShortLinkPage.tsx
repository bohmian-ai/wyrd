/**
 * Tenant-scoped short-link resolver (`/t/$tenantKey/s/$linkId`).
 *
 * Resolves the link once and renders its authorized target under the opaque
 * URL, so a reload authorizes the reader again and literal filter text never
 * reaches the address bar or browser history. A denied, missing or expired
 * link shows the server's exact problem and nothing about its target.
 */
import { Suspense, lazy } from 'react';
import { useNavigate, useParams } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { Button, PageHeader, ProblemNotice } from '@spa/components/ui/core';
import type { ShortLinkTarget } from '@spa/generated/contracts';
import { SpaHttpError, localFailureDisplay, type ShownProblem } from '@spa/lib/problems';
import { shortLinkQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

const VerifyPage = lazy(() => import('@spa/features/verify/VerifyPage'));
const ObservePage = lazy(() => import('@spa/features/observe/ObservePage'));
const TracePage = lazy(() => import('@spa/features/trace/TracePage'));
const ExecutionPage = lazy(() => import('@spa/features/execution/ExecutionPage'));
const HomePage = lazy(() => import('@spa/features/home/HomePage'));
const QueryPage = lazy(() => import('@spa/features/query/QueryPage'));
const DashboardPage = lazy(() => import('@spa/features/dashboards/DashboardPage'));

function Loading({ label }: { readonly label: string }) {
  return (
    <main className="grid min-h-[240px] place-items-center p-6">
      <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
        {label}
      </p>
    </main>
  );
}

function Unavailable({ linkId, problem }: { readonly linkId: string; readonly problem: ShownProblem }) {
  const session = useTenantSession();
  const navigate = useNavigate();
  return (
    <>
      <PageHeader title="Shared link unavailable" eyebrow={`short link · ${linkId}`} />
      <div className="grid max-w-[640px] gap-4 p-6">
        <ProblemNotice problem={problem} />
        <div>
          <Button
            type="button"
            onClick={() => void navigate({ to: `/t/${encodeURIComponent(session.tenant)}` as never })}
          >
            Back to Home
          </Button>
        </div>
      </div>
    </>
  );
}

function SharedTarget({ target }: { readonly target: ShortLinkTarget }) {
  switch (target.route_kind) {
    case 'verify':
      return <VerifyPage shortLinkOverride={target} />;
    case 'observe':
      return <ObservePage shortLinkOverride={target} />;
    case 'trace':
      return <TracePage shortLinkOverride={target} />;
    case 'execution':
      return <ExecutionPage shortLinkOverride={target} />;
    case 'home':
      return <HomePage shortLinkOverride={target} />;
    case 'dashboard':
      return <DashboardPage shortLinkOverride={target} />;
    case 'query':
      return <QueryPage shortLinkOverride={target} />;
    default: {
      const unhandled: never = target;
      return unhandled;
    }
  }
}

export default function ShortLinkPage() {
  const session = useTenantSession();
  const { linkId } = useParams({ strict: false }) as { linkId: string };
  const query = useQuery({
    ...shortLinkQueryOptions(session.tenant, session.principal_id, linkId),
    retry: false,
    // One resolution per visit: a focus or reconnect never swaps the view being read.
    staleTime: Number.POSITIVE_INFINITY,
  });

  if (query.isError) {
    const problem = query.error instanceof SpaHttpError ? query.error.problem : localFailureDisplay('network');
    return <Unavailable linkId={linkId} problem={problem} />;
  }
  if (!query.data) return <Loading label="Resolving shared link…" />;
  return (
    <Suspense fallback={<Loading label="Loading shared view…" />}>
      <SharedTarget key={linkId} target={query.data.target} />
    </Suspense>
  );
}
