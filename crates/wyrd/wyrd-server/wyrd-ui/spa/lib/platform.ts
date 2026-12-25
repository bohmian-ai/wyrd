/**
 * Platform console query options, routes and the credential-free messages its
 * windows exchange. Platform identity is separate from every workspace session,
 * so nothing here reads or changes `SessionController`.
 */
import { queryOptions } from '@tanstack/react-query';
import type { PlatformPrincipalQuery, TenantListQuery } from '@spa/generated/contracts';
import {
  getMailSettings,
  getPlatformAdmins,
  getPlatformMethods,
  getPlatformOverview,
  getPlatformSession,
  getPlatformTenants,
  getSocialProviders,
  getTenantResources,
} from './http';
import { SpaHttpError } from './problems';
import { CACHE_TIERS } from './query';

export const PLATFORM_HOME = '/platform/ui';
export const PLATFORM_LOGIN = `${PLATFORM_HOME}/login`;
export const PLATFORM_TENANTS = `${PLATFORM_HOME}/tenants`;
export const PLATFORM_PERFORMANCE = `${PLATFORM_HOME}/performance`;

/** Rows in one directory page. */
export const DIRECTORY_PAGE = 50;

export const platformKeys = {
  methods: ['platform', 'methods'],
  session: ['platform', 'session'],
  overview: ['platform', 'overview'],
  tenants: ['platform', 'tenants'],
  resources: ['platform', 'resources'],
  admins: ['platform', 'admins'],
  providers: ['platform', 'providers'],
  mail: ['platform', 'mail'],
  telemetry: ['platform', 'telemetry'],
} as const;

export const platformMethodsOptions = queryOptions({
  queryKey: platformKeys.methods,
  queryFn: ({ signal }) => getPlatformMethods(signal),
  ...CACHE_TIERS.settings,
});

export const platformSessionOptions = queryOptions({
  queryKey: platformKeys.session,
  queryFn: ({ signal }) => getPlatformSession(signal),
  ...CACHE_TIERS.immutable,
});

export const platformOverviewOptions = queryOptions({
  queryKey: platformKeys.overview,
  queryFn: ({ signal }) => getPlatformOverview(signal),
  ...CACHE_TIERS.progress,
});

export const platformTenantsOptions = (query: TenantListQuery) =>
  queryOptions({
    queryKey: [...platformKeys.tenants, query],
    queryFn: ({ signal }) => getPlatformTenants(query, signal),
    ...CACHE_TIERS.progress,
  });

export const tenantResourcesOptions = (tenantId: string) =>
  queryOptions({
    queryKey: [...platformKeys.resources, tenantId],
    queryFn: ({ signal }) => getTenantResources(tenantId, signal),
    ...CACHE_TIERS.progress,
  });

export const platformAdminsOptions = (query: PlatformPrincipalQuery) =>
  queryOptions({
    queryKey: [...platformKeys.admins, query],
    queryFn: ({ signal }) => getPlatformAdmins(query, signal),
    ...CACHE_TIERS.progress,
  });

export const socialProvidersOptions = queryOptions({
  queryKey: platformKeys.providers,
  queryFn: ({ signal }) => getSocialProviders(signal),
  ...CACHE_TIERS.settings,
});

export const mailSettingsOptions = queryOptions({
  queryKey: platformKeys.mail,
  queryFn: ({ signal }) => getMailSettings(signal),
  ...CACHE_TIERS.settings,
});

/** Whether the server wants the administrator to prove who they are again before this change. */
export function needsConfirmation(cause: unknown): boolean {
  return cause instanceof SpaHttpError && cause.problem.code === 'WYRD_AUTH_403_RECENT_LOGIN_REQUIRED';
}

/**
 * What one platform window tells the others. Messages are hints that carry no
 * credential: a receiver re-reads its session from the server before acting.
 */
export type PlatformMessage =
  | { readonly kind: 'session-changed' }
  /** Sent by the server's own page once a shared provider's sign-in test passed. */
  | { readonly kind: 'provider-tested' }
  | { readonly kind: 'proof'; readonly state: string; readonly accepted: boolean };

/** This window's one end of the channel: posting through it never reaches this window's own listeners. */
let channel: BroadcastChannel | undefined;
const platformChannel = () => (channel ??= new BroadcastChannel('wyrd-platform'));

/** Tell this browser's other platform windows about `message`. */
export function announcePlatform(message: PlatformMessage): void {
  platformChannel().postMessage(message);
}

/** Hear the other platform windows until the returned function is called. */
export function onPlatformMessage(listener: (message: PlatformMessage) => void): () => void {
  const hear = (event: MessageEvent<PlatformMessage>) => listener(event.data);
  platformChannel().addEventListener('message', hear);
  return () => platformChannel().removeEventListener('message', hear);
}

const LOGIN_STATE = 'wyrd-platform-login';

/** Remember that this window left to sign in, by the opaque state its return will carry. */
export function rememberPlatformLogin(state: string): void {
  sessionStorage.setItem(LOGIN_STATE, state);
}

/** Whether a provider return finishes this window's own sign-in rather than another window's confirmation. */
export function isPlatformLogin(state: string): boolean {
  return sessionStorage.getItem(LOGIN_STATE) === state;
}
