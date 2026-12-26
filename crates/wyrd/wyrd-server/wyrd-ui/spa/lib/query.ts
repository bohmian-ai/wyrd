/**
 * Session-owned TanStack Query configuration owning freshness, inactive
 * retention, retry, and resource-refusal policy.
 */
import { MutationCache, QueryCache, QueryClient, matchQuery, type Query, type QueryKey } from '@tanstack/react-query';
import { isAbortError, isWithdrawn, SpaHttpError } from './problems';

/** Exact freshness (`staleTime`) and inactive retention (`gcTime`) tiers. */
export const CACHE_TIERS = {
  /** Active execution and job progress reads: 1m fresh, 5m inactive retention. */
  progress: { staleTime: 60_000, gcTime: 300_000 },
  /** Analytical searches, traces, spans, logs, and metrics: 5m fresh, 5m inactive retention. */
  analytical: { staleTime: 300_000, gcTime: 300_000 },
  /** Definitions and settings (including Account): 1h fresh, 1h inactive retention. */
  settings: { staleTime: 3_600_000, gcTime: 3_600_000 },
  /** Immutable application configuration (e.g. permission catalog): session lifetime. */
  immutable: { staleTime: Number.POSITIVE_INFINITY, gcTime: Number.POSITIVE_INFINITY },
} as const;

/** Maximum automatic retries for transient read failures. */
export const MAX_TRANSIENT_READ_RETRIES = 2;

/**
 * Determine whether a failed query read may retry automatically.
 * Retries transient 5xx / network errors up to twice; never retries cancelled
 * requests, malformed replies, 4xx refusals, authentication failures, or conflicts.
 */
export function shouldRetryRead(failureCount: number, error: unknown): boolean {
  if (failureCount >= MAX_TRANSIENT_READ_RETRIES) return false;
  if (isAbortError(error)) return false;
  if (error instanceof SpaHttpError) {
    return error.kind === 'unavailable' || error.kind === 'network';
  }
  return true;
}

/**
 * A read's answer while it still stands. A failed reread keeps the earlier data
 * in the cache, but what it says may no longer be true, so it counts as unknown.
 */
export function currentData<T>(read: { readonly data: T | undefined; readonly isError: boolean }): T | undefined {
  return read.isError ? undefined : read.data;
}

/** Exponential backoff with cap for transient read retries. */
export function retryDelay(attemptIndex: number): number {
  return Math.min(250 * 2 ** attemptIndex, 2_000);
}

/**
 * Drop what a now-withdrawn resource (`401`, `403` or `404`) previously disclosed,
 * for that exact key only, so a later failure of another kind cannot show it again.
 *
 * The entry stays in its error state instead of being removed: an observed query
 * that disappears is rebuilt and refetched by its observer, which would be
 * refused again without end. Siblings and dependents are untouched unless they
 * rest on the same permission ([`SessionQueryClientOptions.sharedPermissions`]).
 */
function suppressRefusedResource(error: unknown, query: Query<unknown, unknown, unknown>): void {
  if (!isWithdrawn(error) || query.state.data === undefined) return;
  query.setState({ data: undefined, dataUpdatedAt: 0, status: 'error', error });
}

/** Options for [`createSessionQueryClient`]. */
export interface SessionQueryClientOptions {
  /** Invoked when a protected query or mutation fails with confirmed authentication expiry (`401`). */
  readonly onUnauthenticated?: () => void;
  /**
   * Key prefixes whose reads all rest on one permission. A `403` on any of them
   * withdraws the rest: their reads are cancelled and their answers dropped, on
   * screen or not, so each must be authorized again before it shows anything.
   */
  readonly sharedPermissions?: readonly QueryKey[];
}

/**
 * Construct a fresh QueryClient owned by a single active session.
 * Disables focus/reconnect probing; disposes entirely on identity change.
 */
export function createSessionQueryClient(options: SessionQueryClientOptions = {}): QueryClient {
  const queryCache: QueryCache = new QueryCache({
    onError(error, query) {
      suppressRefusedResource(error, query);
      if (error instanceof SpaHttpError && error.status === 403) {
        for (const queryKey of options.sharedPermissions ?? []) {
          if (!matchQuery({ queryKey }, query)) continue;
          for (const sibling of queryCache.findAll({ queryKey })) if (sibling !== query) sibling.reset();
        }
      }
      if (error instanceof SpaHttpError && error.kind === 'unauthenticated') {
        options.onUnauthenticated?.();
      }
    },
  });
  return new QueryClient({
    queryCache,
    mutationCache: new MutationCache({
      onError(error) {
        if (error instanceof SpaHttpError && error.kind === 'unauthenticated') options.onUnauthenticated?.();
      },
    }),
    defaultOptions: {
      queries: {
        refetchOnWindowFocus: false,
        refetchOnReconnect: false,
        retry: shouldRetryRead,
        retryDelay,
        ...CACHE_TIERS.analytical,
      },
      mutations: {
        retry: false,
      },
    },
  });
}
