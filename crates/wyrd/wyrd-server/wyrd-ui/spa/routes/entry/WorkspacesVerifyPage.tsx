/** Verify a workspace discovery proof (`/workspaces/verify`). */
import { useEffect, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import type { DiscoveredWorkspace, DiscoveryPage } from '@spa/generated/contracts';
import { verifyWorkspaceDiscovery } from '@spa/lib/onboarding';
import { EntryLink, Links, NOTE, Proof } from '@spa/components/onboarding';
import { Button, ProblemNotice } from '@spa/components/ui/core';
import { SpaHttpError, type ShownProblem } from '@spa/lib/problems';
import { discoveryPageQueryOptions } from '@spa/lib/queries';

export default function WorkspacesVerifyPage() {
  const [shown, setShown] = useState<DiscoveredWorkspace[]>([]);
  const [cursor, setCursor] = useState<string | null>(null);
  const [requestedCursor, setRequestedCursor] = useState<string | null>(null);
  const [takenCursors, setTakenCursors] = useState<Set<string>>(() => new Set());

  const moreQuery = useQuery({
    ...discoveryPageQueryOptions(requestedCursor ?? ''),
    enabled: requestedCursor !== null,
  });

  function take(page: DiscoveryPage, completedCursor?: string) {
    setShown((before) => {
      const seen = new Set(before.map((item) => item.tenant));
      return [...before, ...page.workspaces.filter((item) => !seen.has(item.tenant))];
    });
    setCursor(page.next_cursor ?? null);
    if (completedCursor) {
      setTakenCursors((prev) => new Set(prev).add(completedCursor));
    }
  }

  useEffect(() => {
    if (!requestedCursor || !moreQuery.isSuccess || takenCursors.has(requestedCursor)) return;
    take(moreQuery.data, requestedCursor);
    setRequestedCursor(null);
  }, [moreQuery.data, moreQuery.isSuccess, requestedCursor, takenCursors]);

  async function verify(proof: string) {
    const result = await verifyWorkspaceDiscovery(proof);
    if ('problem' in result) return result.problem;
    take(result);
    return null;
  }

  // Keep continuation errors inside Proof's children so Entry never hides the
  // already-accepted first page of workspaces or the manual Retry control on 5xx.
  const moreIssue: ShownProblem | null = moreQuery.error instanceof SpaHttpError ? moreQuery.error.problem : null;
  const transientIssue = Boolean(moreIssue && (moreIssue.status ?? 0) >= 500);
  const loading = moreQuery.isFetching;

  return (
    <Proof heading="Find your workspaces" doneHeading="Your workspaces" verify={verify} restart={['/workspaces', 'Request a new link']}>
      {shown.length ? (
        <>
          <p className={NOTE}>Sign in to each workspace on its own page. This list stays readable for five minutes.</p>
          <ul aria-label="Workspaces for this address" className="m-0 list-none divide-y divide-[var(--border-soft)] border-y border-[var(--border-soft)] p-0">
            {shown.map((workspace) => (
              <li key={workspace.tenant}>
                <a
                  href={workspace.login_url}
                  className="group flex items-baseline justify-between gap-3 px-1 py-2 text-[13px] no-underline hover:bg-[var(--surface-hover)]"
                >
                  <span className="min-w-0 font-medium text-[var(--declare)] [overflow-wrap:anywhere] group-hover:underline">{workspace.display_name}</span>
                  <code className="font-mono text-[11.5px] text-[var(--muted)]">{workspace.tenant}</code>
                </a>
              </li>
            ))}
          </ul>
          {moreIssue && (
            <div className="grid gap-2">
              <ProblemNotice problem={moreIssue} />
              {transientIssue && requestedCursor && (
                <Button type="button" size="md" className="w-full" onClick={() => void moreQuery.refetch()} disabled={loading}>
                  Retry
                </Button>
              )}
            </div>
          )}
          {cursor && !moreIssue && (
            <Button
              type="button"
              size="md"
              className="w-full"
              onClick={() => setRequestedCursor(cursor)}
              disabled={loading}
              aria-busy={loading || undefined}
            >
              {loading ? 'Loading…' : 'More workspaces'}
            </Button>
          )}
        </>
      ) : (
        <p role="status" className={NOTE}>
          No workspaces to show for this address. Only workspaces where it is a verified recovery email appear here.
        </p>
      )}
      <Links>
        <EntryLink href="/">Enter a workspace URL</EntryLink>
        {moreIssue && <EntryLink href="/workspaces">Request a new link</EntryLink>}
      </Links>
    </Proof>
  );
}
