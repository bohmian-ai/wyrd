/**
 * Typed TanStack Router tree for the embedded Wyrd SPA.
 * Every page route is code-split and guarded by `ensureChunkLoaded` so a stale
 * deployment's missing chunk notifies `PreloadErrorBanner` and keeps the active
 * URL and unsaved form draft intact until explicit manual reload.
 * Router caching is disabled (`defaultStaleTime: 0`, `defaultGcTime: 0`) so
 * TanStack Query owns all remote data lifetime inside the active session's `QueryClient`.
 * Every investigation route parses its URL strictly before its page mounts, so a
 * malformed link shows its problem and starts no read.
 */
import { useMemo, type ComponentType, type ReactNode } from 'react';
import {
  Outlet,
  createRootRouteWithContext,
  createRoute,
  createRouter,
  parseSearchWith,
  redirect,
  stringifySearchWith,
  useParams,
  useSearch,
} from '@tanstack/react-router';
import { PageHeader, ProblemNotice } from './components/ui/core';
import {
  GATEWAY_WINDOWS,
  OBSERVE_DEFAULT_RANGE_MS,
  PULLS_DEFAULT_RANGE_MS,
  VERIFY_DEFAULT_RANGE_MS,
  gatewayWindowRange,
  parseCardSearch,
  parseCardsSearch,
  parseDashboardSearch,
  parseExecutionSearch,
  parseGatewaySearch,
  parseHomeSearch,
  parseObserveSearch,
  parsePullRoute,
  parsePullSearch,
  parsePullsSearch,
  parseQuerySearch,
  parseRepositoriesSearch,
  parseSearchValue,
  parseShortLinkRoute,
  parseTraceSearch,
  parseUsageSearch,
  parseVerifySearch,
  withDefaultRange,
  type CardSearch,
  type CardsSearch,
  type GatewaySearch,
  type ObserveSearch,
  type PullRoute,
  type PullSearch,
  type PullsSearch,
  type RawSearch,
  type RepositoriesSearch,
  type SearchResult,
  type UsageSearch,
  type VerifySearch,
} from './lib/investigation';
import { parseGuideSearch } from './features/guides/guide-search';
import { parseDirectorySearch } from './features/platform/directory-search';
import { parsePerformanceSearch, parseServerTraceSearch } from './features/platform/performance-search';
import { selectedSessionQueryOptions } from './lib/queries';
import { isValidTenantKey, type SessionController } from './lib/session';
import { presetRange, type UtcRange } from './lib/time';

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
 * cancel failed chunk loads for EVERY split route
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

type SearchParser<T> = (params: RawSearch, search: RawSearch) => SearchResult<T>;

/**
 * Canonicalize a valid search in the URL and keep an invalid one exactly as
 * linked, so `ValidatedSearch` can show what was refused.
 */
function canonicalSearch(parse: (search: RawSearch) => SearchResult<object>) {
  return (search: Record<string, unknown>): Record<string, unknown> => {
    const parsed = parse(search);
    return parsed.ok ? { ...parsed.value } : search;
  };
}

/** A search value kept only when it is nonempty text. */
const optionalNumber = (value: unknown): number | undefined => (Number.isInteger(value) ? (value as number) : undefined);
const optionalText = (value: unknown): string | undefined => (typeof value === 'string' && value !== '' ? value : undefined);

/** Keep the supplied search; `ValidatedSearch` decides whether the page may read it. */
const suppliedSearch = (search: Record<string, unknown>): Record<string, unknown> => search;

/** Replace a URL without a range by the same URL with the default window as absolute UTC bounds. */
function resolveDefaultRange(
  parse: (search: RawSearch) => SearchResult<Partial<UtcRange>>,
  durationMs: number,
  location: ResolvedLocationLike,
): void {
  const parsed = parse(location.search);
  if (!parsed.ok || parsed.value.from !== undefined) return;
  throw redirect({
    to: location.pathname as never,
    search: { ...presetRange(durationMs), ...parsed.value } as never,
    hash: location.hash || undefined,
    replace: true,
  });
}

/** Mount an investigation page only for a URL it can honor; otherwise show why and read nothing. */
function ValidatedSearch<T>({
  title,
  parse,
  children,
}: {
  readonly title: string;
  readonly parse: SearchParser<T>;
  readonly children: (value: T) => ReactNode;
}) {
  const params: RawSearch = useParams({ strict: false });
  const search: RawSearch = useSearch({ strict: false });
  const parsed = useMemo(() => parse(params, search), [params, parse, search]);
  if (parsed.ok) return children(parsed.value);
  return (
    <>
      <PageHeader title={title} />
      <div className="max-w-[640px] p-6">
        <ProblemNotice problem={parsed.problem} />
      </div>
    </>
  );
}

const verifySearch: SearchParser<VerifySearch> = (_params, search) => parseVerifySearch(search);
const gatewaySearch: SearchParser<GatewaySearch> = (_params, search) => parseGatewaySearch(search);
const observeSearch: SearchParser<ObserveSearch> = (_params, search) => parseObserveSearch(search);
const cardsSearch: SearchParser<CardsSearch> = (_params, search) => parseCardsSearch(search);
const cardSearch: SearchParser<CardSearch> = (_params, search) => parseCardSearch(search);
const pullsSearch: SearchParser<PullsSearch & UtcRange> = (_params, search) =>
  withDefaultRange(parsePullsSearch(search), PULLS_DEFAULT_RANGE_MS);
const pullSearch: SearchParser<{ readonly route: PullRoute; readonly search: PullSearch }> = (params, search) => {
  const route = parsePullRoute(params);
  if (!route.ok) return route;
  const parsed = parsePullSearch(search);
  return parsed.ok ? { ok: true, value: { route: route.value, search: parsed.value } } : parsed;
};
const repositoriesSearch: SearchParser<RepositoriesSearch> = (_params, search) => parseRepositoriesSearch(search);
const homeSearch: SearchParser<RawSearch> = (_params, search) => parseHomeSearch(search);
const usageSearch: SearchParser<UsageSearch> = (_params, search) => parseUsageSearch(search);
const querySearch: SearchParser<RawSearch> = (_params, search) => parseQuerySearch(search);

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

  const tenantHomeEntry = createGuardedLoader(() => import('./features/home/HomePage'), getRouter);
  const tenantHomeRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/',
    validateSearch: suppliedSearch,
    beforeLoad: tenantHomeEntry.guard,
    component: () => (
      <ValidatedSearch title="Home" parse={homeSearch}>
        {() => tenantHomeEntry.render({})}
      </ValidatedSearch>
    ),
  });

  const guidesEntry = createGuardedLoader(() => import('./features/guides/GuidesPage'), getRouter);
  const tenantGuidesRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/getting-started',
    validateSearch: parseGuideSearch,
    beforeLoad: guidesEntry.guard,
    component: () => guidesEntry.render({}),
  });

  const verifyEntry = createGuardedLoader(() => import('./features/verify/VerifyPage'), getRouter);
  const tenantVerifyRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/verify',
    validateSearch: canonicalSearch(parseVerifySearch),
    beforeLoad: ({ location }) => {
      resolveDefaultRange(parseVerifySearch, VERIFY_DEFAULT_RANGE_MS, location);
      return verifyEntry.guard();
    },
    component: () => (
      <ValidatedSearch title="Verify" parse={verifySearch}>
        {(search) => verifyEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const executionEntry = createGuardedLoader(() => import('./features/execution/ExecutionPage'), getRouter);
  const tenantExecutionRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/verify/executions/$executionId',
    validateSearch: suppliedSearch,
    beforeLoad: executionEntry.guard,
    component: () => (
      <ValidatedSearch title="Execution" parse={parseExecutionSearch}>
        {() => executionEntry.render({})}
      </ValidatedSearch>
    ),
  });

  const observeEntry = createGuardedLoader(() => import('./features/observe/ObservePage'), getRouter);
  const tenantObserveRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/observe',
    validateSearch: canonicalSearch(parseObserveSearch),
    beforeLoad: ({ location }) => {
      resolveDefaultRange(parseObserveSearch, OBSERVE_DEFAULT_RANGE_MS, location);
      return observeEntry.guard();
    },
    component: () => (
      <ValidatedSearch title="Observe" parse={observeSearch}>
        {(search) => observeEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const traceEntry = createGuardedLoader(() => import('./features/trace/TracePage'), getRouter);
  const tenantTraceRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/observe/traces/$traceId',
    validateSearch: suppliedSearch,
    beforeLoad: traceEntry.guard,
    component: () => (
      <ValidatedSearch title="Trace" parse={parseTraceSearch}>
        {(selection) => traceEntry.render({ selection })}
      </ValidatedSearch>
    ),
  });

  const cardsEntry = createGuardedLoader(() => import('./features/cards/CardsPage'), getRouter);
  const tenantCardsRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/cards',
    validateSearch: canonicalSearch(parseCardsSearch),
    beforeLoad: cardsEntry.guard,
    component: () => (
      <ValidatedSearch title="Cards" parse={cardsSearch}>
        {(search) => cardsEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const cardEntry = createGuardedLoader(() => import('./features/cards/CardPage'), getRouter);
  const tenantCardRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/cards/detail',
    validateSearch: canonicalSearch(parseCardSearch),
    beforeLoad: cardEntry.guard,
    component: () => (
      <ValidatedSearch title="Card" parse={cardSearch}>
        {(search) => cardEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const queryEntry = createGuardedLoader(() => import('./features/query/QueryPage'), getRouter);
  const tenantQueryRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/query',
    validateSearch: suppliedSearch,
    beforeLoad: queryEntry.guard,
    component: () => (
      <ValidatedSearch title="Query" parse={querySearch}>
        {() => queryEntry.render({})}
      </ValidatedSearch>
    ),
  });

  const dashboardsEntry = createGuardedLoader(() => import('./features/dashboards/DashboardsPage'), getRouter);
  const tenantDashboardsRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/dashboards',
    beforeLoad: dashboardsEntry.guard,
    component: () => dashboardsEntry.render({}),
  });

  const dashboardEntry = createGuardedLoader(() => import('./features/dashboards/DashboardPage'), getRouter);
  const tenantDashboardRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/dashboards/$dashboardId',
    validateSearch: suppliedSearch,
    beforeLoad: dashboardEntry.guard,
    component: () => (
      <ValidatedSearch title="Dashboard" parse={parseDashboardSearch}>
        {() => dashboardEntry.render({})}
      </ValidatedSearch>
    ),
  });

  const shortLinkEntry = createGuardedLoader(() => import('./features/shortlink/ShortLinkPage'), getRouter);
  const tenantShortLinkRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/s/$linkId',
    validateSearch: suppliedSearch,
    beforeLoad: shortLinkEntry.guard,
    component: () => (
      <ValidatedSearch title="Shared link" parse={parseShortLinkRoute}>
        {() => shortLinkEntry.render({})}
      </ValidatedSearch>
    ),
  });

  const overviewEntry = createGuardedLoader(() => import('./routes/tenant/OverviewPage'), getRouter);
  const tenantSettingsIndexRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings',
    beforeLoad: overviewEntry.guard,
    component: () => overviewEntry.render({}),
  });

  const deleteEntry = createGuardedLoader(() => import('./routes/tenant/DeletePage'), getRouter);
  const tenantDeleteRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/delete',
    beforeLoad: deleteEntry.guard,
    component: () => deleteEntry.render({ controller }),
  });

  const accountEntry = createGuardedLoader(() => import('./routes/tenant/AccountPage'), getRouter);
  const tenantAccountRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/account',
    validateSearch: (search: Record<string, unknown>) => ({
      after: typeof search.after === 'string' ? search.after : undefined,
    }),
    beforeLoad: accountEntry.guard,
    component: () => accountEntry.render({ controller }),
  });

  const peopleEntry = createGuardedLoader(() => import('./routes/tenant/PeoplePage'), getRouter);
  const tenantPeopleRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/people',
    validateSearch: (search: Record<string, unknown>) => ({
      tab: search.tab === 'invitations' ? ('invitations' as const) : undefined,
      q: optionalText(search.q),
      role: optionalText(search.role),
      after: optionalText(search.after),
      person: optionalText(search.person),
    }),
    beforeLoad: peopleEntry.guard,
    component: () => peopleEntry.render({}),
  });

  const rolesEntry = createGuardedLoader(() => import('./routes/tenant/RolesPage'), getRouter);
  const tenantRolesRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/roles',
    validateSearch: (search: Record<string, unknown>) => ({
      q: optionalText(search.q),
      after: optionalText(search.after),
      open: optionalText(search.open),
    }),
    beforeLoad: rolesEntry.guard,
    component: () => rolesEntry.render({}),
  });

  const serviceAccountsEntry = createGuardedLoader(() => import('./routes/tenant/ServiceAccountsPage'), getRouter);
  const tenantServiceAccountsRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/service-accounts',
    validateSearch: (search: Record<string, unknown>) => ({
      after: optionalText(search.after),
      account: optionalText(search.account),
    }),
    beforeLoad: serviceAccountsEntry.guard,
    component: () => serviceAccountsEntry.render({}),
  });

  const gatewayEntry = createGuardedLoader(() => import('./features/gateway/GatewayPage'), getRouter);
  const tenantGatewayRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/gateway',
    validateSearch: canonicalSearch(parseGatewaySearch),
    beforeLoad: ({ location }) => {
      const parsed = parseGatewaySearch(location.search);
      // Usage is read over one window that stays fixed while its panels load and its models page.
      if (parsed.ok && (parsed.value.tab ?? 'overview') === 'overview' && parsed.value.from === undefined) {
        throw redirect({
          to: location.pathname as never,
          search: { ...parsed.value, ...gatewayWindowRange(GATEWAY_WINDOWS[1]) } as never,
          replace: true,
        });
      }
      return gatewayEntry.guard();
    },
    component: () => (
      <ValidatedSearch title="Gateway" parse={gatewaySearch}>
        {(search) => gatewayEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const usageEntry = createGuardedLoader(() => import('./routes/tenant/UsagePage'), getRouter);
  const tenantUsageRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/usage',
    validateSearch: suppliedSearch,
    beforeLoad: usageEntry.guard,
    component: () => (
      <ValidatedSearch title="Usage" parse={usageSearch}>
        {(search) => usageEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const signInEntry = createGuardedLoader(() => import('./routes/tenant/SignInPage'), getRouter);
  const tenantSignInRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/sign-in',
    validateSearch: (search: Record<string, unknown>) => ({
      setup: search.setup === 'register' || search.setup === 'connection' || search.setup === 'candidate' ? search.setup : undefined,
    }),
    beforeLoad: signInEntry.guard,
    component: () => signInEntry.render({}),
  });

  const secretsEntry = createGuardedLoader(() => import('./routes/tenant/SecretsPage'), getRouter);
  const tenantSecretsRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/secrets',
    validateSearch: (search: Record<string, unknown>) => ({
      keys: optionalText(search.keys),
      connections: optionalText(search.connections),
      issuers: optionalText(search.issuers),
      secret: optionalText(search.secret),
    }),
    beforeLoad: secretsEntry.guard,
    component: () => secretsEntry.render({}),
  });

  const notificationsEntry = createGuardedLoader(() => import('./routes/tenant/NotificationsPage'), getRouter);
  const tenantNotificationsRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/integrations/notifications',
    validateSearch: (search: Record<string, unknown>) => ({
      after: optionalText(search.after),
      destination: optionalText(search.destination),
      view: search.view === 'history' || search.view === 'tests' ? search.view : undefined,
      outcome: optionalText(search.outcome),
      days: optionalNumber(search.days),
      delivery: optionalText(search.delivery),
    }),
    beforeLoad: notificationsEntry.guard,
    component: () => notificationsEntry.render({}),
  });

  const expirationEntry = createGuardedLoader(() => import('./routes/tenant/ExpirationPage'), getRouter);
  const tenantExpirationRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/expiration',
    validateSearch: (search: Record<string, unknown>) => ({
      cursor: optionalText(search.cursor),
      table: optionalText(search.table),
    }),
    beforeLoad: expirationEntry.guard,
    component: () => expirationEntry.render({}),
  });

  const pullsEntry = createGuardedLoader(() => import('./features/reviews/PullsPage'), getRouter);
  const tenantPullsRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/pulls',
    validateSearch: canonicalSearch(parsePullsSearch),
    beforeLoad: ({ location }) => {
      resolveDefaultRange(parsePullsSearch, PULLS_DEFAULT_RANGE_MS, location);
      return pullsEntry.guard();
    },
    component: () => (
      <ValidatedSearch title="Pull requests" parse={pullsSearch}>
        {(search) => pullsEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const pullEntry = createGuardedLoader(() => import('./features/reviews/PullPage'), getRouter);
  const tenantPullRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/pulls/$host/$repositoryId/$number',
    validateSearch: canonicalSearch(parsePullSearch),
    beforeLoad: pullEntry.guard,
    component: () => (
      <ValidatedSearch title="Pull request" parse={pullSearch}>
        {(place) => pullEntry.render(place)}
      </ValidatedSearch>
    ),
  });

  const repositoriesEntry = createGuardedLoader(() => import('./features/repositories/RepositoriesPage'), getRouter);
  const tenantRepositoriesRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/repositories',
    validateSearch: canonicalSearch(parseRepositoriesSearch),
    beforeLoad: repositoriesEntry.guard,
    component: () => (
      <ValidatedSearch title="Repositories" parse={repositoriesSearch}>
        {(search) => repositoriesEntry.render({ search })}
      </ValidatedSearch>
    ),
  });

  const declareEntry = createGuardedLoader(() => import('./features/repositories/DeclarePage'), getRouter);
  const tenantDeclareRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/repositories/declare/$repositoryId',
    beforeLoad: declareEntry.guard,
    component: () => {
      const { repositoryId } = tenantDeclareRoute.useParams();
      return declareEntry.render({ repositoryId });
    },
  });

  const integrationsEntry = createGuardedLoader(() => import('./routes/tenant/IntegrationsPage'), getRouter);
  const tenantIntegrationsRoute = createRoute({
    getParentRoute: () => tenantLayoutRoute,
    path: '/settings/integrations',
    beforeLoad: integrationsEntry.guard,
    component: () => integrationsEntry.render({}),
  });

  // The platform console: its own sign-in, session and shell, never a workspace's.
  const platformLoginEntry = createGuardedLoader(() => import('./features/platform/LoginPage'), getRouter);
  const platformLoginRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/platform/ui/login',
    validateSearch: (search: Record<string, unknown>): { ended?: true; refused?: true } => ({
      ended: search.ended === true || undefined,
      refused: search.refused === true || undefined,
    }),
    beforeLoad: platformLoginEntry.guard,
    component: () => platformLoginEntry.render({}),
  });
  const platformCallbackEntry = createGuardedLoader(() => import('./features/platform/CallbackPage'), getRouter);
  const platformCallbackRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/platform/ui/callback',
    beforeLoad: platformCallbackEntry.guard,
    component: () => platformCallbackEntry.render({}),
  });
  const platformEntryRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/platform',
    beforeLoad: () => {
      throw redirect({ to: '/platform/ui', replace: true });
    },
  });
  const platformLayoutEntry = createGuardedLoader(() => import('./features/platform/PlatformLayout'), getRouter);
  const platformLayoutRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: '/platform/ui',
    beforeLoad: platformLayoutEntry.guard,
    component: () => platformLayoutEntry.render({}),
  });
  const platformPage = (path: string, importer: () => Promise<{ default: ComponentType }>) => {
    const entry = createGuardedLoader(importer, getRouter);
    return { getParentRoute: () => platformLayoutRoute, path, beforeLoad: entry.guard, component: () => entry.render({}) };
  };
  const platformRoutes = [
    createRoute(platformPage('/', () => import('./features/platform/OverviewPage'))),
    createRoute({
      ...platformPage('/tenants', () => import('./features/platform/WorkspacesPage')),
      validateSearch: parseDirectorySearch,
    }),
    createRoute(platformPage('/tenants/$tenantId/resources', () => import('./features/platform/ResourcesPage'))),
    createRoute({
      ...platformPage('/admins', () => import('./features/platform/AdminsPage')),
      validateSearch: parseDirectorySearch,
    }),
    createRoute(platformPage('/providers', () => import('./features/platform/ProvidersPage'))),
    createRoute(platformPage('/mail', () => import('./features/platform/MailPage'))),
    createRoute({
      ...platformPage('/performance', () => import('./features/platform/PerformancePage')),
      validateSearch: parsePerformanceSearch,
    }),
    createRoute({
      ...platformPage('/performance/traces/$traceId', () => import('./features/platform/ServerTracePage')),
      validateSearch: parseServerTraceSearch,
    }),
  ];

  const routeTree = rootRoute.addChildren([
    platformEntryRoute,
    platformLoginRoute,
    platformCallbackRoute,
    platformLayoutRoute.addChildren(platformRoutes),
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
      tenantGuidesRoute,
      tenantSettingsIndexRoute,
    tenantDeleteRoute,
      tenantAccountRoute,
      tenantPeopleRoute,
      tenantRolesRoute,
      tenantServiceAccountsRoute,
      tenantGatewayRoute,
      tenantSignInRoute,
      tenantSecretsRoute,
      tenantNotificationsRoute,
      tenantExpirationRoute,
      tenantIntegrationsRoute,
      tenantUsageRoute,
      tenantVerifyRoute,
      tenantExecutionRoute,
      tenantObserveRoute,
      tenantTraceRoute,
      tenantQueryRoute,
      tenantDashboardsRoute,
      tenantDashboardRoute,
      tenantShortLinkRoute,
      tenantCardsRoute,
      tenantCardRoute,
      tenantPullsRoute,
      tenantPullRoute,
      tenantRepositoriesRoute,
      tenantDeclareRoute,
    ]),
  ]);

  const router = createRouter({
    routeTree,
    context: { controller },
    parseSearch: parseSearchWith(parseSearchValue),
    stringifySearch: stringifySearchWith(JSON.stringify, parseSearchValue),
    defaultStaleTime: 0,
    defaultGcTime: 0,
    defaultPreloadStaleTime: 0,
  });
  routerRef = router;
  return router;
}
