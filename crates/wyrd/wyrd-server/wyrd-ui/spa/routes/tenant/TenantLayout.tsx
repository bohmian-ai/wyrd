/**
 * Authenticated workspace parent layout (`/t/$tenantKey`).
 * Validates the tenant slug, reconciles the selected browser session, handles
 * 401 expiry teardown, 400 ambiguous cookie refusal, 503 unavailable state,
 * cross-tab session notifications (including confirmed provider logins and
 * loss of a previously active session), BFCache `pageshow` reconciliation, and
 * owns the single shared logout action used by both shell and Account.
 * Shares the profile query with Account so cold Account executes exactly 1 profile read.
 */
import { createContext, use, useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from 'react';
import { createPortal, flushSync } from 'react-dom';
import { Outlet, useLocation, useParams, useRouter } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { ChevronRight } from 'lucide-react';
import { Entry } from '@spa/components/onboarding';
import { Button, CONTROL, Notice, ProblemNotice, cn } from '@spa/components/ui/core';
import { WorkspaceShell } from '@spa/components/WorkspaceShell';
import type { BrowserSessionView } from '@spa/generated/contracts';
import { SpaHttpError, shownProblem, type ShownProblem } from '@spa/lib/problems';
import { profileQueryOptions, queryKeys, selectedSessionQueryOptions } from '@spa/lib/queries';
import { consumePendingProviderLogin, type RecentEntry, type SessionController } from '@spa/lib/session';
import { isValidTenantKey } from '@spa/lib/tenant';
import { RecoveryPage } from './RecoveryPage';
import { safeNextPath } from '@spa/lib/tenant-navigation';

type LogoutHandler = () => Promise<{ ok: true } | { ok: false; problem: ShownProblem }>;
type RecordRecentHandler = (entry: RecentEntry) => void;
type ForgetRecentHandler = (key: string) => void;

const TenantSessionContext = createContext<BrowserSessionView | null>(null);
const TenantLogoutContext = createContext<LogoutHandler | null>(null);
const TenantRecordRecentContext = createContext<RecordRecentHandler>(() => {});
const TenantForgetRecentContext = createContext<ForgetRecentHandler>(() => {});
const TenantRecentContext = createContext<readonly RecentEntry[]>([]);
const ShellSlotsContext = createContext<{
  title: HTMLElement | null;
  topBar: HTMLElement | null;
  sidebar: HTMLElement | null;
}>({ title: null, topBar: null, sidebar: null });

/**
 * Name the record a page shows, and its version, in the shell's last breadcrumb. The name is the page's heading.
 * `version` is text, or the control that chooses another one.
 */
export function TopBarTitle({ title, version }: { title: string; version: ReactNode }) {
  const { title: slot } = use(ShellSlotsContext);
  return (
    slot &&
    createPortal(
      <>
        <ChevronRight size={16} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
        <h1 title={title} className="m-0 truncate text-[14px] font-semibold text-[var(--text)]">
          {title}
        </h1>
        {typeof version === 'string' ? (
          <span className="shrink-0 rounded-sm bg-[var(--surface-2)] px-1.5 py-0.5 font-mono text-[12px] font-normal text-[var(--muted)]">
            {version}
          </span>
        ) : (
          version
        )}
      </>,
      slot,
    )
  );
}

/** Render a page's actions in the shell's top bar, before the account menu. */
export function TopBarActions({ children }: { children: ReactNode }) {
  const { topBar } = use(ShellSlotsContext);
  return topBar && createPortal(children, topBar);
}

/** Render a page's filters or related links below Recent. Renders nothing while the sidebar is hidden. */
export function SidebarExtra({ children }: { children: ReactNode }) {
  const { sidebar } = use(ShellSlotsContext);
  return sidebar && createPortal(children, sidebar);
}

/** Whether what a page puts in the sidebar is on screen: the desktop sidebar or the navigation drawer is open. */
export function useSidebarVisible(): boolean {
  return use(ShellSlotsContext).sidebar !== null;
}

/**
 * The mounted slot element and the ref that tracks it. Cleanup drops only its own
 * element: the sidebar slot moves between the page and the drawer at the desktop
 * breakpoint, and the old element may detach after the new one attaches.
 */
function useSlot() {
  const [element, setElement] = useState<HTMLElement | null>(null);
  const ref = useCallback((mounted: HTMLElement | null) => {
    setElement(mounted);
    return () => setElement((current) => (current === mounted ? null : current));
  }, []);
  return [element, ref] as const;
}

export function useTenantSession(): BrowserSessionView {
  const session = use(TenantSessionContext);
  if (!session) throw new Error('useTenantSession must be used inside TenantLayout');
  return session;
}

/** Shared authoritative logout handler owned by `TenantLayout` and `SessionController`. */
export function useTenantLogout(): LogoutHandler {
  const logout = use(TenantLogoutContext);
  if (!logout) throw new Error('useTenantLogout must be used inside TenantLayout');
  return logout;
}

/** Record one loaded record in the tab-local Recent list (max 5 distinct entries, zero reads, cleared on identity change). */
export function useRecordRecent(): RecordRecentHandler {
  return use(TenantRecordRecentContext);
}

/** The tab-local Recent list, newest first. */
export function useRecent(): readonly RecentEntry[] {
  return use(TenantRecentContext);
}

/** Drop one record from Recent by its key once the reader can no longer read it. */
export function useForgetRecent(): ForgetRecentHandler {
  return use(TenantForgetRecentContext);
}

export default function TenantLayout({ controller }: { controller: SessionController }) {
  const { tenantKey } = useParams({ strict: false }) as { tenantKey: string };
  const { pathname, searchStr } = useLocation();
  const { history } = useRouter();
  const validTenant = isValidTenantKey(tenantKey);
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
  const [reconcileProblem, setReconcileProblem] = useState<ShownProblem | null>(null);
  const [logoutProblem, setLogoutProblem] = useState<ShownProblem | null>(null);
  const [title, titleRef] = useSlot();
  const [topBar, topBarRef] = useSlot();
  const [sidebar, sidebarRef] = useSlot();
  const slots = useMemo(() => ({ title, topBar, sidebar }), [title, topBar, sidebar]);
  const hadActiveSessionRef = useRef(false);
  const activeRef = useRef(true);
  const lastReconciledVersionRef = useRef(0);

  useEffect(() => {
    activeRef.current = true;
    return () => {
      activeRef.current = false;
    };
  }, []);

  const sessionQuery = useQuery({
    ...selectedSessionQueryOptions(tenantKey),
    enabled: validTenant && !hidden && !controller.redirecting,
    // Join the route loader's prefetch and reuse the confirmed session across
    // ordinary same-tenant navigations; explicit reconciliation fetches directly.
    staleTime: Number.POSITIVE_INFINITY,
    refetchOnMount: false,
    retry: (count, error) => {
      if (error instanceof SpaHttpError && error.kind !== 'unavailable' && error.kind !== 'network') return false;
      return count < 2;
    },
  });

  const session = sessionQuery.data ?? null;

  const redirectToLogin = useCallback(
    (broadcastExpired: boolean) => {
      // Guard against duplicate expiry redirects/broadcasts when multiple queries fail together,
      // and prevent remounted layouts (caused by version increment) from re-reconciling during navigation.
      if (!activeRef.current || controller.redirecting) return;
      activeRef.current = false;
      controller.markRedirecting();
      const next = `${pathname}${searchStr}`;
      controller.resetForIdentityChange({
        tenant: tenantKey,
        event: 'expired',
        broadcast: broadcastExpired,
      });
      window.location.replace(`/t/${encodeURIComponent(tenantKey)}/login?next=${encodeURIComponent(next)}`);
    },
    [controller, pathname, searchStr, tenantKey],
  );

  // Unified reconciliation path for cross-tab reset, persisted pageshow restore,
  // and manual Retry after transient unavailability (works at version === 0 and for same viewer).
  const reconcileSession = useCallback(
    async (options: { broadcastOnExpiry: boolean }) => {
      if (!validTenant || !activeRef.current) return;
      setReconciling(true);
      setReconcileProblem(null);
      try {
        // Never join an obsolete pre-restore session prefetch when reconciling after pageshow or manual Retry.
        await controller.queryClient.cancelQueries({ queryKey: queryKeys.session(tenantKey) });
        const queryDefaults = controller.queryClient.getDefaultOptions().queries;
        const nextSession = await controller.queryClient.fetchQuery({
          ...selectedSessionQueryOptions(tenantKey),
          staleTime: 0,
          retry: queryDefaults?.retry,
          retryDelay: queryDefaults?.retryDelay,
        });
        if (!activeRef.current) return;
        if (!nextSession) {
          redirectToLogin(options.broadcastOnExpiry && hadActiveSessionRef.current);
          return;
        }
        hadActiveSessionRef.current = true;
        controller.bindIdentity(nextSession.tenant, nextSession.principal_id);
        controller.revealAfterReconcile();
      } catch (cause) {
        if (!activeRef.current) return;
        if (cause instanceof SpaHttpError && cause.kind === 'unauthenticated') {
          redirectToLogin(options.broadcastOnExpiry && hadActiveSessionRef.current);
          return;
        }
        // Keep private content hidden while offering manual retry.
        controller.hideUntilReconciled();
        setReconcileProblem(shownProblem(cause));
      } finally {
        if (activeRef.current) setReconciling(false);
      }
    },
    [controller, redirectToLogin, tenantKey, validTenant],
  );

  // Bind active identity once session resolves; consume any pending provider-login
  // marker ONLY on the confirmed fixed-return tenant Home route (`/t/{tenant}`),
  // then continue to the page that asked for the sign-in.
  useEffect(() => {
    if (!session) return;
    hadActiveSessionRef.current = true;
    controller.bindIdentity(session.tenant, session.principal_id);
    const tenantRoot = `/t/${encodeURIComponent(session.tenant)}`;
    const isFixedReturn = pathname === tenantRoot || pathname === `${tenantRoot}/`;
    const completed = consumePendingProviderLogin(session.tenant, { isFixedReturn });
    if (!completed) return;
    controller.broadcast(session.tenant, 'login');
    const next = safeNextPath(completed.next, session.tenant, window.location.origin);
    if (next) history.replace(next);
  }, [controller, history, pathname, session?.tenant, session?.principal_id]);

  // Confirmed 401 expiry: hide, cancel, clear/discard QueryClient + Recent, redirect to login.
  // Broadcasts only when a previously active session is lost (never on anonymous entry).
  const isUnauthenticated =
    validTenant &&
    ((sessionQuery.error instanceof SpaHttpError && sessionQuery.error.kind === 'unauthenticated') ||
      (sessionQuery.isSuccess && session === null));

  useEffect(() => {
    if (!isUnauthenticated) return;
    redirectToLogin(hadActiveSessionRef.current);
  }, [isUnauthenticated, redirectToLogin]);

  // Any protected query returning confirmed 401 on the active QueryClient tears down the session.
  useEffect(() => {
    if (!validTenant) return;
    return controller.onUnauthenticated(() => {
      redirectToLogin(hadActiveSessionRef.current);
    });
  }, [controller, redirectToLogin, validTenant]);

  // Re-reconcile session after cross-tab reset notification (once per version, never after teardown or redirect).
  useEffect(() => {
    if (!validTenant || !activeRef.current || controller.redirecting || version === 0 || !hidden) return;
    if (lastReconciledVersionRef.current === version) return;
    lastReconciledVersionRef.current = version;
    void reconcileSession({ broadcastOnExpiry: false });
  }, [controller, hidden, reconcileSession, tenantKey, validTenant, version]);

  // BFCache / history restoration: hide before the page is frozen, so Back never paints
  // the previous session's content, then reveal only after the session reconciles.
  useEffect(() => {
    if (!validTenant) return;
    function onPageHide(event: PageTransitionEvent) {
      if (event.persisted) flushSync(() => controller.hideUntilReconciled());
    }
    function onPageShow(event: PageTransitionEvent) {
      if (!event.persisted) return;
      controller.hideUntilReconciled();
      void reconcileSession({ broadcastOnExpiry: hadActiveSessionRef.current });
    }
    window.addEventListener('pagehide', onPageHide);
    window.addEventListener('pageshow', onPageShow);
    return () => {
      window.removeEventListener('pagehide', onPageHide);
      window.removeEventListener('pageshow', onPageShow);
    };
  }, [controller, reconcileSession, validTenant]);

  // Shared profile query: identical queryOptions key as AccountPage so cold Account makes exactly 1 request.
  // Settings Overview spends its whole request budget on its sections, so there the shell shows a
  // profile already read, or the name the session carries.
  const onOverview = /^\/t\/[^/]+\/settings\/?$/.test(pathname);
  const profileQuery = useQuery({
    ...profileQueryOptions(tenantKey, session?.principal_id ?? ''),
    enabled: Boolean(session) && !session?.deleting && !hidden && !onOverview,
  });

  // Profile expiry ends the session; a refused profile is suppressed by the session's QueryClient.
  useEffect(() => {
    if (profileQuery.error instanceof SpaHttpError && profileQuery.error.kind === 'unauthenticated') {
      redirectToLogin(true);
    }
  }, [profileQuery.error, redirectToLogin]);

  const handleLogout: LogoutHandler = useCallback(async () => {
    setLogoutProblem(null);
    const result = await controller.logout(tenantKey);
    if (!result.ok) {
      return result;
    }
    activeRef.current = false;
    window.location.replace(`/t/${encodeURIComponent(tenantKey)}/login`);
    return result;
  }, [controller, tenantKey]);

  const handleShellSignOut = useCallback(() => {
    void handleLogout().then((result) => {
      if (!result.ok && activeRef.current) {
        setLogoutProblem(result.problem);
      }
    });
  }, [handleLogout]);

  const recordRecent = useCallback(
    (entry: RecentEntry) => {
      controller.recordRecent(entry);
    },
    [controller],
  );
  const forgetRecent = useCallback((key: string) => controller.forgetRecent(key), [controller]);

  if (!validTenant) {
    return (
      <Entry heading="Workspace not found">
        <Notice tone="warn" title="Invalid workspace key" detail="Check the workspace URL and try again." />
      </Entry>
    );
  }

  const activeUnavailableProblem =
    reconcileProblem ??
    (sessionQuery.error instanceof SpaHttpError &&
    (sessionQuery.error.kind === 'unavailable' ||
      sessionQuery.error.kind === 'network' ||
      sessionQuery.error.kind === 'malformed')
      ? sessionQuery.error.problem
      : null);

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
            className={cn(CONTROL, 'h-9 w-full justify-center')}
          >
            Back to sign-in
          </a>
        </Entry>
      );
    }
  }

  if (activeUnavailableProblem && !reconciling) {
    return (
      <Entry heading="Workspace unavailable" eyebrow={`tenant · ${tenantKey}`}>
        <ProblemNotice problem={activeUnavailableProblem} />
        <Button type="button" variant="primary" size="md" className="w-full" onClick={() => void reconcileSession({ broadcastOnExpiry: hadActiveSessionRef.current })}>
          Retry
        </Button>
      </Entry>
    );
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

  // Work has stopped: nothing but the recovery answers this session.
  if (session.deleting) return <RecoveryPage session={session} controller={controller} />;

  const profile = profileQuery.data;
  const viewerName = profile?.display_name ?? profile?.username ?? profile?.email ?? session.username ?? session.tenant_name;
  const viewerDetail = profile?.email ?? session.tenant;

  return (
    <TenantSessionContext value={session}>
      <TenantLogoutContext value={handleLogout}>
        <TenantRecordRecentContext value={recordRecent}>
          <TenantForgetRecentContext value={forgetRecent}>
            <TenantRecentContext value={recent}>
              <ShellSlotsContext value={slots}>
                <WorkspaceShell
                  tenantKey={session.tenant}
                  tenantName={session.tenant_name}
                  viewerName={viewerName}
                  viewerDetail={viewerDetail}
                  recent={recent}
                  onSignOut={handleShellSignOut}
                  topBarTitleRef={titleRef}
                  topBarActionsRef={topBarRef}
                  sidebarExtraRef={sidebarRef}
                >
                  {logoutProblem && (
                    <div className="px-6 pt-4">
                      <ProblemNotice problem={logoutProblem} />
                    </div>
                  )}
                  <Outlet />
                </WorkspaceShell>
              </ShellSlotsContext>
            </TenantRecentContext>
          </TenantForgetRecentContext>
        </TenantRecordRecentContext>
      </TenantLogoutContext>
    </TenantSessionContext>
  );
}
