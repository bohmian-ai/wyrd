/**
 * Typed TanStack Router tree for the embedded Wyrd SPA.
 * Every page route is code-split and guarded by `ensureChunkLoaded` so a stale
 * deployment's missing chunk notifies `PreloadErrorBanner` and keeps the active
 * URL and unsaved form draft intact until explicit manual reload.
 * Router caching is disabled (`defaultStaleTime: 0`, `defaultGcTime: 0`) so
 * TanStack Query owns all remote data lifetime inside the active session's `QueryClient`.
 */
import type { ComponentType } from 'react';
import {
  Outlet,
  createRootRouteWithContext,
  createRoute,
  createRouter,
  redirect,
} from '@tanstack/react-router';
import { selectedSessionQueryOptions } from './lib/queries';
import { isValidTenantKey, type SessionController } from './lib/session';

type ResolvedLocationLike = { pathname: string; search: Record<string, unknown>; hash: string };
type RouteLoaderRef = { state: { resolvedLocation?: ResolvedLocationLike } };

/**
 * Guard a lazy route chunk import in `beforeLoad`: when a stale deployment
 * returns 404 for a chunk, notify `PreloadErrorBanner` and cancel navigation
 * back to the currently resolved SPA location (without reloading or unmounting)
 * so mounted dirty inputs stay intact at the current URL.
 */
async function ensureChunkLoaded(
  load: () => Promise<unknown>,
  getResolved: () => ResolvedLocationLike | undefined,
): Promise<void> {
  try {
    await load();
  } catch (error) {
    if (typeof window !== 'undefined') {
      window.dispatchEvent(new CustomEvent('vite:preloadError', { cancelable: true, detail: error }));
      const resolved = getResolved();
      if (resolved) {
        throw redirect({
          to: resolved.pathname as never,
          search: resolved.search as never,
          hash: resolved.hash || undefined,
          replace: true,
        });
      }
    }
    throw error;
  }
}

/**
 * Cache a dynamic route import alongside a render wrapper so `beforeLoad` can
 * cancel failed chunk loads for EVERY split route (not only placeholders)
 * without losing unsaved drafts or triggering reload loops.
 */
function createGuardedLoader<P extends object>(
  importer: () => Promise<{ default: ComponentType<P> }>,
  getRouter: () => RouteLoaderRef | undefined,
) {
  let loaded: ComponentType<P> | null = null;
  let pending: Promise<ComponentType<P>> | null = null;

  const load = async (): Promise<ComponentType<P>> => {
    if (loaded) return loaded;
    pending ??= importer()
      .then((mod) => {
        loaded = mod.default;
        return loaded;
      })
      .catch((error: unknown) => {
        pending = null;
        throw error;
      });
    return pending;
  };

  return {
    guard: () => ensureChunkLoaded(load, () => getRouter()?.state.resolvedLocation),
    render: (props: P) => {
      const Component = loaded;
      return Component ? <Component {...props} /> : null;
    },
  };
}

export type RouterContext = {
  controller: SessionController;
};

export function createSpaRouter(controller: SessionController) {
  let routerRef: RouteLoaderRef | undefined;
  const getRouter = () => routerRef;

  const rootRoute = createRootRouteWithContext<RouterContext>()({
    component: () => <Outlet />,
  });

  // Signed-out root entry routes.
  const homeEntry = createGuardedLoader(() => import('./routes/entry/HomeEntry'), getRouter);
  const indexRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/',
    beforeLoad: homeEntry.guard,
    component: () => homeEntry.render({}),
  });

  const signupEntry = createGuardedLoader(() => import('./routes/entry/SignupPage'), getRouter);
  const signupRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/signup',
    beforeLoad: signupEntry.guard,
    component: () => signupEntry.render({}),
  });

  const signupVerifyEntry = createGuardedLoader(() => import('./routes/entry/SignupVerifyPage'), getRouter);
  const signupVerifyRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/signup/verify',
    beforeLoad: signupVerifyEntry.guard,
    component: () => signupVerifyEntry.render({}),
  });

  const signupWorkspaceEntry = createGuardedLoader(() => import('./routes/entry/SignupWorkspacePage'), getRouter);
  const signupWorkspaceRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/signup/workspace',
    beforeLoad: signupWorkspaceEntry.guard,
    component: () => signupWorkspaceEntry.render({}),
  });

  const workspacesEntry = createGuardedLoader(() => import('./routes/entry/WorkspacesPage'), getRouter);
  const workspacesRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/workspaces',
    beforeLoad: workspacesEntry.guard,
    component: () => workspacesEntry.render({}),
  });

  const workspacesVerifyEntry = createGuardedLoader(() => import('./routes/entry/WorkspacesVerifyPage'), getRouter);
  const workspacesVerifyRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/workspaces/verify',
    beforeLoad: workspacesVerifyEntry.guard,
    component: () => workspacesVerifyEntry.render({}),
  });

  // Signed-out tenant entry routes.
  const loginEntry = createGuardedLoader(() => import('./routes/tenant/LoginPage'), getRouter);
  const tenantLoginRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/login',
    validateSearch: (search: Record<string, unknown>) => ({
      next: typeof search.next === 'string' ? search.next : undefined,
      login: typeof search.login === 'string' ? search.login : undefined,
      reset: typeof search.reset === 'string' ? search.reset : undefined,
    }),
    beforeLoad: loginEntry.guard,
    component: () => loginEntry.render({ controller }),
  });

  const invitationEntry = createGuardedLoader(() => import('./routes/tenant/InvitationPage'), getRouter);
  const tenantSignupRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/signup',
    beforeLoad: invitationEntry.guard,
    component: () => invitationEntry.render({ controller }),
  });

  const resetEntry = createGuardedLoader(() => import('./routes/tenant/ResetPage'), getRouter);
  const tenantResetRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/reset',
    beforeLoad: resetEntry.guard,
    component: () => resetEntry.render({ controller }),
  });

  const contactVerifyEntry = createGuardedLoader(() => import('./routes/tenant/ContactVerifyPage'), getRouter);
  const tenantContactVerifyRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/contact/verify',
    beforeLoad: contactVerifyEntry.guard,
    component: () => contactVerifyEntry.render({}),
  });

  // Authenticated tenant shell layout route.
  const tenantLayoutEntry = createGuardedLoader(() => import('./routes/tenant/TenantLayout'), getRouter);
  const tenantLayoutRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey',
    // Start selected-session lookup BEFORE awaiting the lazy chunk on cold entry
    // or tenant change so session verification and route-module download overlap.
    // Reuse the already-confirmed session on ordinary same-tenant navigation.
    beforeLoad: ({ params }) => {
      if (
        isValidTenantKey(params.tenantKey) &&
        (controller.activeTenant !== params.tenantKey || !controller.activeViewer || controller.hidden)
      ) {
        void controller.queryClient.prefetchQuery(selectedSessionQueryOptions(params.tenantKey));
      }
      return tenantLayoutEntry.guard();
    },
    loader: () => null,
    component: () => tenantLayoutEntry.render({ controller }),
  });

  const tenantHomeEntry = createGuardedLoader(() => import('./routes/tenant/TenantHomePage'), getRouter);
  const tenantHomeRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/',
    beforeLoad: tenantHomeEntry.guard,
    component: () => tenantHomeEntry.render({}),
  });

  const accountEntry = createGuardedLoader(() => import('./routes/tenant/AccountPage'), getRouter);
  const tenantSettingsIndexRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings',
    validateSearch: (search: Record<string, unknown>) => ({
      after: typeof search.after === 'string' ? search.after : undefined,
    }),
    beforeLoad: accountEntry.guard,
    component: () => accountEntry.render({ controller }),
  });
  const tenantAccountRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/account',
    validateSearch: (search: Record<string, unknown>) => ({
      after: typeof search.after === 'string' ? search.after : undefined,
    }),
    beforeLoad: accountEntry.guard,
    component: () => accountEntry.render({ controller }),
  });

  // Honest destination routes for the remaining 6 rail links (no fabricated data).
  const placeholderEntry = createGuardedLoader(() => import('./routes/tenant/PlaceholderPage'), getRouter);
  const placeholder = (path: string, title: string) =>
    createRoute({
      getParentRoute: () => tenantLayoutRoute,
      path,
      beforeLoad: placeholderEntry.guard,
      component: () => placeholderEntry.render({ title }),
    });

  const routeTree = rootRoute.addChildren([
    indexRoute,
    signupRoute,
    signupVerifyRoute,
    signupWorkspaceRoute,
    workspacesRoute,
    workspacesVerifyRoute,
    tenantLoginRoute,
    tenantSignupRoute,
    tenantResetRoute,
    tenantContactVerifyRoute,
    tenantLayoutRoute.addChildren([
      tenantHomeRoute,
      tenantSettingsIndexRoute,
      tenantAccountRoute,
      placeholder('/cards', 'Registry'),
      placeholder('/verify', 'Verify'),
      placeholder('/pulls', 'Review'),
      placeholder('/observe', 'Observe'),
      placeholder('/settings/gateway', 'Gateway'),
      placeholder('/query', 'Bifrost'),
    ]),
  ]);

  const router = createRouter({
    routeTree,
    context: { controller },
    defaultStaleTime: 0,
    defaultGcTime: 0,
    defaultPreloadStaleTime: 0,
  });
  routerRef = router;
  return router;
}
