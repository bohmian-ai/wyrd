/**
 * Shared TanStack Query keys, options, invalidation prefixes, and Account
 * credential mutations. Route loaders and components share these exact option
 * objects so preloads and re-renders never trigger duplicate requests.
 */
import { queryOptions, type QueryClient } from '@tanstack/react-query';
import type {
  BrowserSessionView,
  CreateUserCredentialRequest,
  CredentialListResponse,
  CurrentUserProfile,
  DiscoveryPage,
  IssuedCredential,
  LoginMethodsResponse,
  SignupProofResponse,
} from '@spa/generated/contracts';
import {
  deleteUserCredential,
  getBrowserSessions,
  getCurrentUserProfile,
  getLoginMethods,
  listPrincipalCredentials,
  postCreateUserCredential,
} from './http';
import { fetchDiscoveryPage, fetchSignupProof } from './onboarding';
import { CACHE_TIERS } from './query';

/** Normalized query keys and invalidation prefixes: always scoped by tenant, viewer (when known), operation, and normalized inputs. */
export const queryKeys = {
  session: (tenantKey: string) => ['session', tenantKey] as const,
  sessionList: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'session-list'] as const,
  methods: (tenantKey: string | null) => ['methods', tenantKey ?? '__root__'] as const,
  signupProof: () => ['signup', 'proof'] as const,
  discoveryPage: (cursor: string) => ['workspaces', 'discovery', cursor] as const,
  profile: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'profile'] as const,
  credentialsPrefix: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'credentials'] as const,
  credentials: (tenantKey: string, viewerId: string, after: string | null) =>
    ['tenant', tenantKey, viewerId, 'credentials', after ?? ''] as const,
};

/** Selected workspace session (`GET /auth/browser/session?tenant=<key>`). */
export function selectedSessionQueryOptions(tenantKey: string) {
  return queryOptions({
    queryKey: queryKeys.session(tenantKey),
    queryFn: async ({ signal }): Promise<BrowserSessionView | null> => {
      const result = await getBrowserSessions({ tenant: tenantKey }, signal);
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
  return queryOptions({
    queryKey: queryKeys.methods(tenantKey),
    queryFn: ({ signal }): Promise<LoginMethodsResponse> =>
      getLoginMethods(tenantKey === null ? {} : { tenant: tenantKey }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Live signup proof metadata (`GET /auth/signup/proof`) with cancellation and transient retry. */
export function signupProofQueryOptions() {
  return queryOptions({
    queryKey: queryKeys.signupProof(),
    queryFn: ({ signal }): Promise<SignupProofResponse> => fetchSignupProof(signal),
    staleTime: 0,
    gcTime: 0,
  });
}

/** Next page of workspace discovery (`GET /auth/browser/workspaces?cursor=...`) with cancellation and bounded retries. */
export function discoveryPageQueryOptions(cursor: string) {
  return queryOptions({
    queryKey: queryKeys.discoveryPage(cursor),
    queryFn: ({ signal }): Promise<DiscoveryPage> => fetchDiscoveryPage(cursor, signal),
    staleTime: Number.POSITIVE_INFINITY,
    gcTime: 300_000,
  });
}

/** Authenticated viewer's profile (`GET /v1/tenants/{tenantKey}/principals/me`). Shared by shell and Account. */
export function profileQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.profile(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<CurrentUserProfile> => getCurrentUserProfile(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One page of the viewer's own personal API keys (`GET /v1/tenants/{tenantKey}/principals/{viewerId}/credentials`). */
export function credentialsQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  return queryOptions({
    queryKey: queryKeys.credentials(tenantKey, viewerId, after),
    queryFn: ({ signal }): Promise<CredentialListResponse> =>
      listPrincipalCredentials(
        tenantKey,
        viewerId,
        after ? { limit: 50, cursor: after } : { limit: 50 },
        signal,
      ),
    ...CACHE_TIERS.settings,
  });
}

/** Live session enumeration for Account's workspace switcher (`GET /auth/browser/session`). */
export function sessionListQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.sessionList(tenantKey, viewerId),
    queryFn: async ({ signal }): Promise<readonly BrowserSessionView[]> => {
      const result = await getBrowserSessions({}, signal);
      return result.sessions;
    },
    ...CACHE_TIERS.settings,
  });
}

/** Invalidate only the specified viewer's personal credential pages without touching profile, sessions, or other viewers. */
export function invalidateViewerCredentials(
  queryClient: QueryClient,
  tenantKey: string,
  viewerId: string,
): Promise<void> {
  return queryClient.invalidateQueries({
    queryKey: queryKeys.credentialsPrefix(tenantKey, viewerId),
  });
}

/** Issue a personal API key through the single HTTP owner and invalidate only that viewer's credential pages. */
export async function issueViewerCredential(
  queryClient: QueryClient,
  tenantKey: string,
  viewerId: string,
  body: CreateUserCredentialRequest,
): Promise<IssuedCredential> {
  const issued = await postCreateUserCredential(tenantKey, viewerId, body);
  await invalidateViewerCredentials(queryClient, tenantKey, viewerId);
  return issued;
}

/** Revoke a personal API key through the single HTTP owner and invalidate only that viewer's credential pages. */
export async function revokeViewerCredential(
  queryClient: QueryClient,
  tenantKey: string,
  viewerId: string,
  credentialId: string,
): Promise<void> {
  await deleteUserCredential(tenantKey, viewerId, credentialId);
  await invalidateViewerCredentials(queryClient, tenantKey, viewerId);
}
