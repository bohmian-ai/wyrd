/**
 * Shared TanStack Query options for entry, session, shell, and Account reads.
 * Route loaders and components share these exact option objects so preloads
 * and re-renders never trigger duplicate requests.
 */
import { queryOptions } from '@tanstack/react-query';
import { credentialsPath } from '$lib/account';
import type {
  BrowserSessionView,
  BrowserSessionsResponse,
  CredentialListResponse,
  CurrentUserProfile,
  LoginMethods,
} from '$lib/browser-contracts';
import { loadMoreWorkspaces, readSignupProof, type DiscoveryPage } from '$lib/onboarding';
import { CACHE_TIERS } from './query';
import { classifyHttpError, fallbackProblem, SpaHttpError, type WyrdProblem } from './problems';
import { sameOriginJson } from './session';

/** Normalized query keys: always scoped by tenant, viewer (when known), operation, and normalized inputs. */
export const queryKeys = {
  session: (tenantKey: string) => ['session', tenantKey] as const,
  sessionList: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'session-list'] as const,
  methods: (tenantKey: string | null) => ['methods', tenantKey ?? '__root__'] as const,
  signupProof: () => ['signup', 'proof'] as const,
  discoveryPage: (cursor: string) => ['workspaces', 'discovery', cursor] as const,
  profile: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'profile'] as const,
  credentials: (tenantKey: string, viewerId: string, after: string | null) =>
    ['tenant', tenantKey, viewerId, 'credentials', after ?? ''] as const,
};

function onboardingReadError(problem: WyrdProblem, signal: AbortSignal): SpaHttpError {
  if (problem.status === 0 && signal.aborted) {
    return new SpaHttpError(0, fallbackProblem(0), 'aborted');
  }
  return new SpaHttpError(problem.status, problem, classifyHttpError(problem.status, problem));
}

/** Selected workspace session (`GET /auth/browser/session?tenant=<key>`). */
export function selectedSessionQueryOptions(tenantKey: string) {
  return queryOptions({
    queryKey: queryKeys.session(tenantKey),
    queryFn: async ({ signal }): Promise<BrowserSessionView | null> => {
      const result = await sameOriginJson<BrowserSessionsResponse>(
        `/auth/browser/session?tenant=${encodeURIComponent(tenantKey)}`,
        { signal },
      );
      return result.sessions.find((session) => session.tenant === tenantKey) ?? null;
    },
    staleTime: 0,
    // Keep the loader's in-flight/just-settled promise alive until TenantLayout mounts,
    // without retaining stale sessions across identity resets (which discard the QueryClient).
    gcTime: 5_000,
  });
}

/** Advertised authentication methods (`GET /auth/browser/methods[?tenant=<key>]`). */
export function methodsQueryOptions(tenantKey: string | null) {
  const query = tenantKey === null ? '' : `?tenant=${encodeURIComponent(tenantKey)}`;
  return queryOptions({
    queryKey: queryKeys.methods(tenantKey),
    queryFn: ({ signal }) => sameOriginJson<LoginMethods>(`/auth/browser/methods${query}`, { signal }),
    ...CACHE_TIERS.settings,
  });
}

/** Live signup proof metadata (`GET /auth/signup/proof`) with cancellation and transient retry. */
export function signupProofQueryOptions() {
  return queryOptions({
    queryKey: queryKeys.signupProof(),
    queryFn: async ({ signal }): Promise<{ method: string }> => {
      const result = await readSignupProof(signal);
      if ('method' in result) return result;
      throw onboardingReadError(result.problem, signal);
    },
    staleTime: 0,
    gcTime: 0,
  });
}

/** Next page of workspace discovery (`GET /auth/browser/workspaces?cursor=...`) with cancellation and bounded retries. */
export function discoveryPageQueryOptions(cursor: string) {
  return queryOptions({
    queryKey: queryKeys.discoveryPage(cursor),
    queryFn: async ({ signal }): Promise<DiscoveryPage> => {
      const result = await loadMoreWorkspaces(cursor, signal);
      if ('workspaces' in result) return result;
      throw onboardingReadError(result.problem, signal);
    },
    staleTime: Number.POSITIVE_INFINITY,
    gcTime: 300_000,
  });
}

/** Authenticated viewer's profile (`GET /v1/tenants/{tenantKey}/principals/me`). Shared by shell and Account. */
export function profileQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.profile(tenantKey, viewerId),
    queryFn: ({ signal }) =>
      sameOriginJson<CurrentUserProfile>(`/v1/tenants/${encodeURIComponent(tenantKey)}/principals/me`, { signal }),
    ...CACHE_TIERS.settings,
  });
}

/** One page of the viewer's own personal API keys (`GET /v1/tenants/{tenantKey}/principals/{viewerId}/credentials`). */
export function credentialsQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  return queryOptions({
    queryKey: queryKeys.credentials(tenantKey, viewerId, after),
    queryFn: ({ signal }) =>
      sameOriginJson<CredentialListResponse>(
        `/v1/tenants/${encodeURIComponent(tenantKey)}${credentialsPath(viewerId, after)}`,
        { signal },
      ),
    ...CACHE_TIERS.settings,
  });
}

/** Live session enumeration for Account's workspace switcher (`GET /auth/browser/session`). */
export function sessionListQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.sessionList(tenantKey, viewerId),
    queryFn: async ({ signal }) => {
      const result = await sameOriginJson<BrowserSessionsResponse>('/auth/browser/session', { signal });
      return result.sessions;
    },
    ...CACHE_TIERS.settings,
  });
}
