/**
 * Shared TanStack Query options for entry, session, shell, and Account reads.
 * Route loaders and components share these exact option objects so preloads
 * and re-renders never trigger duplicate requests.
 */
import { queryOptions } from '@tanstack/react-query';
import { CACHE_TIERS } from './query';
import {
  sameOriginJson,
  type BrowserSessionView,
  type CredentialListResponse,
  type LoginMethods,
  type ProfileView,
} from './session';

/** Normalized query keys: always scoped by tenant, viewer (when known), operation, and normalized inputs. */
export const queryKeys = {
  session: (tenantKey: string) => ['session', tenantKey] as const,
  sessionList: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'session-list'] as const,
  methods: (tenantKey: string | null) => ['methods', tenantKey ?? '__root__'] as const,
  profile: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'profile'] as const,
  credentials: (tenantKey: string, viewerId: string, after: string | null) =>
    ['tenant', tenantKey, viewerId, 'credentials', after ?? ''] as const,
};

/** Selected workspace session (`GET /auth/browser/session?tenant=<key>`). */
export function selectedSessionQueryOptions(tenantKey: string) {
  return queryOptions({
    queryKey: queryKeys.session(tenantKey),
    queryFn: async ({ signal }): Promise<BrowserSessionView | null> => {
      const result = await sameOriginJson<{ sessions: BrowserSessionView[] }>(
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

/** Authenticated viewer's profile (`GET /v1/tenants/{tenantKey}/principals/me`). Shared by shell and Account. */
export function profileQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.profile(tenantKey, viewerId),
    queryFn: ({ signal }) =>
      sameOriginJson<ProfileView>(`/v1/tenants/${encodeURIComponent(tenantKey)}/principals/me`, { signal }),
    ...CACHE_TIERS.settings,
  });
}

/** One page of the viewer's own personal API keys (`GET /v1/tenants/{tenantKey}/principals/{viewerId}/credentials`). */
export function credentialsQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  const cursor = after ? `&cursor=${encodeURIComponent(after)}` : '';
  return queryOptions({
    queryKey: queryKeys.credentials(tenantKey, viewerId, after),
    queryFn: ({ signal }) =>
      sameOriginJson<CredentialListResponse>(
        `/v1/tenants/${encodeURIComponent(tenantKey)}/principals/${encodeURIComponent(viewerId)}/credentials?limit=50${cursor}`,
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
      const result = await sameOriginJson<{ sessions: BrowserSessionView[] }>('/auth/browser/session', { signal });
      return result.sessions;
    },
    ...CACHE_TIERS.settings,
  });
}
