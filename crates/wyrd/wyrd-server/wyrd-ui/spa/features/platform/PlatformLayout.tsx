/**
 * The signed-in platform console: its own query cache, its own session and the
 * shell around every platform page. Nothing is shown until the server has
 * confirmed a live platform session, and a session that ends or changes hands
 * leaves the console through a full page load, which drops everything read.
 */
import { useEffect, useRef, useState } from 'react';
import { QueryClientProvider, useQuery, useQueryClient } from '@tanstack/react-query';
import { Outlet } from '@tanstack/react-router';
import { Button, ProblemNotice } from '@spa/components/ui/core';
import { postPlatformLogout } from '@spa/lib/http';
import { PLATFORM_LOGIN, announcePlatform, onPlatformMessage, platformKeys, platformSessionOptions } from '@spa/lib/platform';
import { SpaHttpError, shownProblem, type ShownProblem } from '@spa/lib/problems';
import { createSessionQueryClient } from '@spa/lib/query';
import { ConfirmProvider } from './confirm';
import { PlatformShell } from './PlatformShell';

export default function PlatformLayout() {
  const seen = useRef(false);
  const leave = () => window.location.replace(seen.current ? `${PLATFORM_LOGIN}?ended=true` : PLATFORM_LOGIN);
  const [client] = useState(() => createSessionQueryClient({ onUnauthenticated: () => leave() }));
  return (
    <QueryClientProvider client={client}>
      <Console onSignedIn={() => (seen.current = true)} leave={leave} />
    </QueryClientProvider>
  );
}

function Console({ onSignedIn, leave }: { onSignedIn: () => void; leave: () => void }) {
  const client = useQueryClient();
  const session = useQuery(platformSessionOptions);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const principal = session.data?.principal_id;
  const first = useRef(principal);

  // Another administrator signed in from another window: this page's drafts and reads were not theirs.
  if (principal && first.current === undefined) first.current = principal;
  const replaced = principal !== undefined && principal !== first.current;

  useEffect(() => {
    if (replaced) window.location.reload();
    else if (principal) onSignedIn();
  }, [principal, replaced]);

  useEffect(
    () =>
      onPlatformMessage((message) => {
        if (message.kind === 'session-changed') void client.invalidateQueries({ queryKey: platformKeys.session });
      }),
    [client],
  );

  async function signOut() {
    try {
      await postPlatformLogout();
    } catch (cause) {
      return setProblem(shownProblem(cause));
    }
    announcePlatform({ kind: 'session-changed' });
    window.location.replace(PLATFORM_LOGIN);
  }

  if (!session.data || replaced) {
    const failed = session.error instanceof SpaHttpError && session.error.kind !== 'unauthenticated' ? session.error.problem : null;
    return (
      <main className="grid min-h-dvh place-items-center bg-[var(--bg)] px-6">
        {failed ? (
          <div className="grid w-full max-w-[420px] gap-3">
            <ProblemNotice problem={failed} />
            <Button type="button" onClick={() => void session.refetch()}>
              Retry
            </Button>
          </div>
        ) : (
          <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
            Checking your platform session…
          </p>
        )}
      </main>
    );
  }

  return (
    <ConfirmProvider session={session.data} onEnded={leave}>
      <PlatformShell session={session.data} onSignOut={() => void signOut()}>
        {problem && (
          <div className="px-8 pt-6">
            <ProblemNotice problem={problem} title="You are still signed in" />
          </div>
        )}
        <Outlet />
      </PlatformShell>
    </ConfirmProvider>
  );
}
