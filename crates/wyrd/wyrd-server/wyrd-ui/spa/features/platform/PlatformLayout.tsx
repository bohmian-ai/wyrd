/**
 * The signed-in platform console: its own query cache, its own session and the
 * shell around every platform page. Nothing is shown until the server has
 * confirmed a live platform session. A session that may have ended or changed
 * hands, whether this window learns it from a read, a change, another window or
 * Back, first hides the console and discards everything read, then either shows
 * a fresh one or leaves for sign-in.
 */
import { useEffect, useRef, useState, type ReactNode } from 'react';
import { flushSync } from 'react-dom';
import { QueryClientProvider, useQuery, type QueryClient } from '@tanstack/react-query';
import { Outlet } from '@tanstack/react-router';
import { ProblemNotice } from '@spa/components/ui/core';
import { postPlatformLogout } from '@spa/lib/http';
import { PLATFORM_LOGIN, announcePlatform, onPlatformMessage, platformKeys, platformSessionOptions } from '@spa/lib/platform';
import { isEnded, shownProblem, type ShownProblem } from '@spa/lib/problems';
import { createSessionQueryClient } from '@spa/lib/query';
import { ConfirmProvider } from './confirm';
import { PlatformShell, ReadProblem } from './PlatformShell';

export default function PlatformLayout() {
  /** The one cache whose answers still count; a discarded cache's late replies do not. */
  const live = useRef<QueryClient | null>(null);
  /** Whether this window has shown a signed-in console, so that losing it is an ending. */
  const seen = useRef(false);
  /** Whether another window reported the change, and so already knows how it ends. */
  const told = useRef(false);
  const visits = useRef(0);
  const [visit, setVisit] = useState<{ readonly id: number; readonly client: QueryClient } | null>(null);

  /** Hide the console and drop everything it read. */
  function conceal() {
    const old = live.current;
    live.current = null;
    setVisit(null);
    void old?.cancelQueries();
    old?.clear();
  }

  function leave(to: string) {
    conceal();
    window.location.replace(to);
  }

  /** Start over from the server's word on the session. */
  function reconcile(heard = false) {
    conceal();
    told.current = heard;
    const next = createSessionQueryClient({
      sharedPermissions: [platformKeys.telemetry],
      onUnauthenticated: () => {
        if (live.current !== next) return;
        if (seen.current && !told.current) announcePlatform({ kind: 'session-changed' });
        leave(seen.current ? `${PLATFORM_LOGIN}?ended=true` : PLATFORM_LOGIN);
      },
    });
    live.current = next;
    setVisit({ id: (visits.current += 1), client: next });
  }

  useEffect(() => {
    reconcile();
    const stop = onPlatformMessage((message) => {
      if (message.kind === 'session-changed') reconcile(true);
      if (message.kind === 'provider-tested') void live.current?.invalidateQueries({ queryKey: platformKeys.providers });
    });
    // Hidden before the page is frozen, so Back never paints the previous session's content.
    const hide = (event: PageTransitionEvent) => event.persisted && flushSync(conceal);
    const show = (event: PageTransitionEvent) => event.persisted && reconcile();
    window.addEventListener('pagehide', hide);
    window.addEventListener('pageshow', show);
    return () => {
      stop();
      window.removeEventListener('pagehide', hide);
      window.removeEventListener('pageshow', show);
      conceal();
    };
  }, []);

  if (!visit) return <Checking />;
  return (
    <QueryClientProvider key={visit.id} client={visit.client}>
      <Console
        onSignedIn={() => {
          seen.current = true;
          told.current = false;
        }}
        onEnded={() => reconcile()}
        onSignedOut={() => {
          announcePlatform({ kind: 'session-changed' });
          leave(PLATFORM_LOGIN);
        }}
      />
    </QueryClientProvider>
  );
}

/** Shown in place of the console until the server confirms the session, or says why it cannot. */
function Checking({ children }: { children?: ReactNode }) {
  return (
    <main className="grid min-h-dvh place-items-center bg-[var(--bg)] px-6">
      {children ?? (
        <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
          Checking your platform session…
        </p>
      )}
    </main>
  );
}

function Console({ onSignedIn, onEnded, onSignedOut }: { onSignedIn: () => void; onEnded: () => void; onSignedOut: () => void }) {
  const session = useQuery(platformSessionOptions);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const principal = session.data?.principal_id;

  useEffect(() => {
    if (principal) onSignedIn();
  }, [principal]);

  async function signOut() {
    try {
      await postPlatformLogout();
    } catch (cause) {
      return setProblem(shownProblem(cause));
    }
    onSignedOut();
  }

  if (!session.data) {
    return <Checking>{session.error && !isEnded(session.error) ? <ReadProblem read={session} /> : undefined}</Checking>;
  }

  return (
    <ConfirmProvider session={session.data} onEnded={onEnded}>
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
