/**
 * Typed TanStack Router tree for the embedded Wyrd SPA.
 * Every page route is code-split via `lazyRouteComponent`. Router caching is
 * disabled (`defaultStaleTime: 0`, `defaultGcTime: 0`) so TanStack Query owns
 * all remote data lifetime inside the active session's `QueryClient`.
 */
import {
  Outlet,
  createRootRouteWithContext,
  createRoute,
  createRouter,
  lazyRouteComponent,
  redirect,
} from '@tanstack/react-router';
import { selectedSessionQueryOptions } from './lib/queries';
import { isValidTenantKey, type SessionController } from './lib/session';

/**
 * Guard a lazy route chunk import in `beforeLoad`: when a stale deployment
 * returns 404 for a chunk, notify `PreloadErrorBanner` and cancel navigation
 * back to the currently resolved SPA location (without reloading or unmounting)
 * so mounted dirty inputs stay intact at the current URL.
 */
async function ensureChunkLoaded(
  load: () => Promise<unknown>,
  getResolved: () => { pathname: string; search: Record<string, unknown>; hash: string } | undefined,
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

export type RouterContext = {
  controller: SessionController;
};

export function createSpaRouter(controller: SessionController) {
  const rootRoute = createRootRouteWithContext<RouterContext>()({
    component: () => <Outlet />,
  });

  // Signed-out root entry routes.
  const indexRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/',
    component: lazyRouteComponent(() => import('./routes/entry/HomeEntry')),
  });
  const signupRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/signup',
    component: lazyRouteComponent(() => import('./routes/entry/SignupPage')),
  });
  const signupVerifyRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/signup/verify',
    component: lazyRouteComponent(() => import('./routes/entry/SignupVerifyPage')),
  });
  const signupWorkspaceRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/signup/workspace',
    component: lazyRouteComponent(() => import('./routes/entry/SignupWorkspacePage')),
  });
  const workspacesRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/workspaces',
    component: lazyRouteComponent(() => import('./routes/entry/WorkspacesPage')),
  });
  const workspacesVerifyRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/workspaces/verify',
    component: lazyRouteComponent(() => import('./routes/entry/WorkspacesVerifyPage')),
  });

  // Signed-out tenant entry routes.
  const TenantLoginLazy = lazyRouteComponent(() =>
    import('./routes/tenant/LoginPage').then((mod) => ({
      default: () => <mod.default controller={controller} />,
    })),
  );
  const tenantLoginRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/login',
    validateSearch: (search: Record<string, unknown>) => ({
      next: typeof search.next === 'string' ? search.next : undefined,
      login: typeof search.login === 'string' ? search.login : undefined,
      reset: typeof search.reset === 'string' ? search.reset : undefined,
    }),
    component: TenantLoginLazy,
  });

  const TenantInvitationLazy = lazyRouteComponent(() =>
    import('./routes/tenant/InvitationPage').then((mod) => ({
      default: () => <mod.default controller={controller} />,
    })),
  );
  const tenantSignupRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/signup',
    component: TenantInvitationLazy,
  });

  const tenantResetRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/reset',
    component: lazyRouteComponent(() => import('./routes/tenant/ResetPage')),
  });

  const tenantContactVerifyRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey/contact/verify',
    component: lazyRouteComponent(() => import('./routes/tenant/ContactVerifyPage')),
  });

  // Authenticated tenant shell layout route.
  const TenantLayoutLazy = lazyRouteComponent(() =>
    import('./routes/tenant/TenantLayout').then((mod) => ({
      default: () => <mod.default controller={controller} />,
    })),
  );
  const tenantLayoutRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/t/$tenantKey',
    // Start selected-session lookup in the loader alongside lazy route chunk imports,
    // without returning private response data into TanStack Router's loader cache.
    loader: ({ params }) => {
      if (isValidTenantKey(params.tenantKey)) {
        void controller.queryClient.prefetchQuery(selectedSessionQueryOptions(params.tenantKey));
      }
      return null;
    },
    component: TenantLayoutLazy,
  });

  const tenantHomeRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/',
    component: lazyRouteComponent(() => import('./routes/tenant/TenantHomePage')),
  });

  const AccountLazy = lazyRouteComponent(() =>
    import('./routes/tenant/AccountPage').then((mod) => ({
      default: () => <mod.default controller={controller} />,
    })),
  );
  const tenantSettingsIndexRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings',
    validateSearch: (search: Record<string, unknown>) => ({
      after: typeof search.after === 'string' ? search.after : undefined,
    }),
    component: AccountLazy,
  });
  const tenantAccountRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/account',
    validateSearch: (search: Record<string, unknown>) => ({
      after: typeof search.after === 'string' ? search.after : undefined,
    }),
    component: AccountLazy,
  });

  // Honest destination routes for the remaining 6 rail links (no fabricated data).
  let routerRef: { state: { resolvedLocation?: { pathname: string; search: Record<string, unknown>; hash: string } } } | undefined;
  let loadedPlaceholder: React.ComponentType<{ title: string }> | null = null;
  const loadPlaceholder = async () => {
    if (loadedPlaceholder) return loadedPlaceholder;
    const mod = await import('./routes/tenant/PlaceholderPage');
    loadedPlaceholder = mod.default;
    return loadedPlaceholder;
  };
  const placeholder = (path: string, title: string) =>
    createRoute({
      getParentRoute: () => tenantLayoutRoute,
      path,
      beforeLoad: () => ensureChunkLoaded(loadPlaceholder, () => routerRef?.state.resolvedLocation),
      component: () => {
        const Component = loadedPlaceholder;
        return Component ? <Component title={title} /> : null;
      },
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
