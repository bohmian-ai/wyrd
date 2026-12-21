/**
 * Session-owned TanStack Query configuration implementing the approved RT-4
 * freshness, inactive retention, and retry policies.
 */
import { QueryClient } from '@tanstack/react-query';
import { isAbortError, SpaHttpError } from './problems';

/** Exact RT-4 freshness (`staleTime`) and inactive retention (`gcTime`) tiers. */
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

/** Maximum automatic retries for transient read failures (RT-4). */
export const MAX_TRANSIENT_READ_RETRIES = 2;

/**
 * Determine whether a failed query read may retry automatically under RT-4.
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

/** Exponential backoff with cap for transient read retries. */
export function retryDelay(attemptIndex: number): number {
  return Math.min(250 * 2 ** attemptIndex, 2_000);
}

/**
 * Construct a fresh QueryClient owned by a single active session.
 * Disables focus/reconnect probing; disposes entirely on identity change.
 */
export function createSessionQueryClient(): QueryClient {
  return new QueryClient({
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
