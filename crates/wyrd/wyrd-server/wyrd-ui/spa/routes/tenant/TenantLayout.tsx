/**
 * Authenticated workspace parent layout (`/t/$tenantKey`).
 * Validates the tenant slug, reconciles the selected browser session, handles
 * 401 expiry teardown, 400 ambiguous cookie refusal, 503 unavailable state,
 * cross-tab session notifications, and BFCache `pageshow` reconciliation.
 * Shares the profile query with Account so cold Account executes exactly 1 profile read.
 */
import { createContext, use, useEffect, useState, useSyncExternalStore } from 'react';
import { Outlet, useLocation, useParams } from '@tanstack/react-router';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Entry } from '../../components/EntryLayout';
import { Button, Notice, ProblemNotice } from '../../components/primitives';
import { WorkspaceShell } from '../../components/WorkspaceShell';
import { SpaHttpError, type ShownProblem } from '../../lib/problems';
import { profileQueryOptions, selectedSessionQueryOptions } from '../../lib/queries';
import {
  isValidTenantKey,
  sameOriginJson,
  type BrowserSessionView,
  type SessionController,
} from '../../lib/session';

const TenantSessionContext = createContext<BrowserSessionView | null>(null);

export function useTenantSession(): BrowserSessionView {
  const session = use(TenantSessionContext);
  if (!session) throw new Error('useTenantSession must be used inside TenantLayout');
  return session;
}

export default function TenantLayout({ controller }: { controller: SessionController }) {
  const { tenantKey } = useParams({ strict: false }) as { tenantKey: string };
  const { pathname, searchStr } = useLocation();
  const validTenant = isValidTenantKey(tenantKey);
  const queryClient = useQueryClient();
  const version = useSyncExternalStore(
    (listener) => controller.subscribe(listener),
    () => controller.version,
    () => controller.version,
  );
  const hidden = useSyncExternalStore(
    (listener) => controller.subscribe(listener),
    () => controller.hidden,
    () => controller.hidden,
  );
  const recent = useSyncExternalStore(
    (listener) => controller.subscribe(listener),
    () => controller.recent,
    () => controller.recent,
  );
  const [reconciling, setReconciling] = useState(false);
  const [logoutProblem, setLogoutProblem] = useState<ShownProblem | null>(null);

  const sessionQuery = useQuery({
    ...selectedSessionQueryOptions(tenantKey),
    enabled: validTenant,
    // Join the route loader's prefetch instead of issuing a second session read on mount.
    refetchOnMount: false,
    retry: (count, error) => {
      if (error instanceof SpaHttpError && error.kind !== 'unavailable') return false;
      return count < 2;
    },
  });

  const session = sessionQuery.data ?? null;

  // Bind active identity once session resolves; resets cache & Recent if viewer or tenant changed.
  useEffect(() => {
    if (!session) return;
    controller.bindIdentity(session.tenant, session.principal_id);
  }, [controller, session?.tenant, session?.principal_id]);

  // Confirmed 401 expiry: hide, cancel, clear/discard QueryClient + Recent, redirect to login with return URL.
  const isUnauthenticated =
    validTenant &&
    ((sessionQuery.error instanceof SpaHttpError && sessionQuery.error.kind === 'unauthenticated') ||
      (sessionQuery.isSuccess && session === null));

  useEffect(() => {
    if (!isUnauthenticated) return;
    const next = `${pathname}${searchStr}`;
    controller.resetForIdentityChange({ tenant: tenantKey, event: 'expired', broadcast: false });
    const loginUrl = `/t/${encodeURIComponent(tenantKey)}/login?next=${encodeURIComponent(next)}`;
    window.location.replace(loginUrl);
  }, [controller, isUnauthenticated, pathname, searchStr, tenantKey]);

  // Re-reconcile session after cross-tab reset notification.
  useEffect(() => {
    if (!validTenant || version === 0 || !hidden) return;
    let active = true;
    setReconciling(true);
    void queryClient
      .fetchQuery(selectedSessionQueryOptions(tenantKey))
      .then((nextSession) => {
        if (!active) return;
        if (!nextSession) {
          const next = `${pathname}${searchStr}`;
          window.location.replace(`/t/${encodeURIComponent(tenantKey)}/login?next=${encodeURIComponent(next)}`);
          return;
        }
        controller.bindIdentity(nextSession.tenant, nextSession.principal_id);
        controller.revealAfterReconcile();
      })
      .catch((cause) => {
        if (!active) return;
        if (cause instanceof SpaHttpError && cause.kind === 'unauthenticated') {
          const next = `${pathname}${searchStr}`;
          window.location.replace(`/t/${encodeURIComponent(tenantKey)}/login?next=${encodeURIComponent(next)}`);
        }
      })
      .finally(() => {
        if (active) setReconciling(false);
      });
    return () => {
      active = false;
    };
  }, [controller, hidden, pathname, queryClient, searchStr, tenantKey, version]);

  // BFCache / history restoration: hide protected content until the selected session reconciles.
  useEffect(() => {
    if (!validTenant) return;
    function onPageShow(event: PageTransitionEvent) {
      if (!event.persisted) return;
      controller.hideUntilReconciled();
      setReconciling(true);
      void controller.queryClient
        .fetchQuery(selectedSessionQueryOptions(tenantKey))
        .then((nextSession) => {
          if (!nextSession) {
            const next = `${pathname}${searchStr}`;
            controller.resetForIdentityChange({ tenant: tenantKey, event: 'expired', broadcast: false });
            window.location.replace(`/t/${encodeURIComponent(tenantKey)}/login?next=${encodeURIComponent(next)}`);
            return;
          }
          controller.bindIdentity(nextSession.tenant, nextSession.principal_id);
          controller.revealAfterReconcile();
        })
        .catch(() => {
          // Stay hidden if reconciliation fails.
        })
        .finally(() => setReconciling(false));
    }
    window.addEventListener('pageshow', onPageShow);
    return () => window.removeEventListener('pageshow', onPageShow);
  }, [controller, pathname, searchStr, tenantKey, validTenant]);

  // Shared profile query: identical queryOptions key as AccountPage so cold Account makes exactly 1 request.
  const profileQuery = useQuery({
    ...profileQueryOptions(tenantKey, session?.principal_id ?? ''),
    enabled: Boolean(session) && !hidden,
  });

  // Resource refusal on profile evicts only the profile cache entry without signing out.
  useEffect(() => {
    if (!session || !(profileQuery.error instanceof SpaHttpError)) return;
    if (profileQuery.error.kind === 'unauthenticated') {
      const next = `${pathname}${searchStr}`;
      controller.resetForIdentityChange({ tenant: tenantKey, event: 'expired', broadcast: true });
      window.location.replace(`/t/${encodeURIComponent(tenantKey)}/login?next=${encodeURIComponent(next)}`);
    } else if (profileQuery.error.kind === 'refused') {
      controller.evictQuery(profileQueryOptions(tenantKey, session.principal_id).queryKey);
    }
  }, [controller, pathname, profileQuery.error, searchStr, session, tenantKey]);

  async function handleSignOut() {
    setLogoutProblem(null);
    try {
      await sameOriginJson<void>('/auth/browser/logout', {
        method: 'POST',
        body: { tenant: tenantKey },
      });
    } catch (cause) {
      if (!(cause instanceof SpaHttpError && cause.kind === 'unauthenticated')) {
        setLogoutProblem(
          cause instanceof SpaHttpError
            ? cause.problem
            : { status: 503, title: 'Unable to sign out', remediation: 'Try again later.' },
        );
        return;
      }
    }
    controller.resetForIdentityChange({ tenant: tenantKey, event: 'logout', broadcast: true });
    window.location.replace(`/t/${encodeURIComponent(tenantKey)}/login`);
  }

  if (!validTenant) {
    return (
      <Entry heading="Workspace not found">
        <Notice tone="warn" title="Invalid workspace key" detail="Check the workspace URL and try again." code="WYRD_SPEC_404_NOT_FOUND" />
      </Entry>
    );
  }

  if (sessionQuery.error instanceof SpaHttpError) {
    if (sessionQuery.error.kind === 'unauthenticated') {
      return null;
    }
    if (sessionQuery.error.kind === 'ambiguous') {
      return (
        <Entry heading="Session conflict" eyebrow={`tenant · ${tenantKey}`}>
          <ProblemNotice problem={sessionQuery.error.problem} />
          <p className="m-0 text-[12.5px] text-[var(--muted)]">
            Multiple session cookies matched this workspace. No valid session was cleared.
          </p>
          <a
            href={`/t/${encodeURIComponent(tenantKey)}/login`}
            className="inline-flex h-9 w-full items-center justify-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] text-[13px] font-medium text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
          >
            Back to sign-in
          </a>
        </Entry>
      );
    }
    if (sessionQuery.error.kind === 'unavailable') {
      return (
        <Entry heading="Workspace unavailable" eyebrow={`tenant · ${tenantKey}`}>
          <ProblemNotice problem={sessionQuery.error.problem} />
          <Button type="button" variant="primary" size="md" className="w-full" onClick={() => void sessionQuery.refetch()}>
            Retry
          </Button>
        </Entry>
      );
    }
  }

  if (isUnauthenticated) {
    return null;
  }

  if (!session || hidden || reconciling) {
    return (
      <main className="grid min-h-screen place-items-center bg-[var(--bg)] text-[var(--text)]">
        <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
          Checking session…
        </p>
      </main>
    );
  }

  const profile = profileQuery.data;
  const viewerName = profile?.display_name ?? profile?.username ?? profile?.email ?? session.username ?? session.tenant_name;
  const viewerDetail = profile?.email ?? session.tenant;

  return (
    <TenantSessionContext value={session}>
      <WorkspaceShell
        tenantKey={session.tenant}
        tenantName={session.tenant_name}
        viewerName={viewerName}
        viewerDetail={viewerDetail}
        recent={recent}
        onSignOut={() => void handleSignOut()}
      >
        {logoutProblem && (
          <div className="px-6 pt-4">
            <ProblemNotice problem={logoutProblem} />
          </div>
        )}
        <Outlet />
      </WorkspaceShell>
    </TenantSessionContext>
  );
}
