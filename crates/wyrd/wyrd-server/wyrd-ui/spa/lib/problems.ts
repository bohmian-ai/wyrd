/**
 * SPA HTTP error classification and parsing layered on the shared browser-safe
 * problem owner (`$lib/problems`). Zero server modules, secrets, or Node APIs.
 */
import {
  fallbackProblem,
  problemGuidance,
  retryAfterSeconds,
  type ShownProblem,
  type WyrdProblem,
} from '$lib/problems';

export { fallbackProblem, problemGuidance, retryAfterSeconds, type ShownProblem, type WyrdProblem };

/** High-level disposition used by session teardown and query retry logic. */
export type ErrorKind = 'aborted' | 'unauthenticated' | 'ambiguous' | 'refused' | 'client' | 'unavailable';

/** Typed error thrown by same-origin SPA fetches. */
export class SpaHttpError extends Error {
  readonly status: number;
  readonly problem: WyrdProblem;
  readonly kind: ErrorKind;

  constructor(status: number, problem: WyrdProblem, kind: ErrorKind) {
    super(problem.title);
    this.name = 'SpaHttpError';
    this.status = status;
    this.problem = problem;
    this.kind = kind;
  }
}

export function isAbortError(cause: unknown): boolean {
  if (cause instanceof SpaHttpError) return cause.kind === 'aborted';
  if (typeof DOMException !== 'undefined' && cause instanceof DOMException && cause.name === 'AbortError') return true;
  return typeof cause === 'object' && cause !== null && 'name' in cause && (cause as { name?: unknown }).name === 'AbortError';
}

/** Parse a server error body into a safe `WyrdProblem` without inventing internal details or error codes. */
export function parseProblem(status: number, raw: unknown): WyrdProblem {
  if (typeof raw === 'object' && raw !== null) {
    const obj = raw as Record<string, unknown>;
    const fallback = fallbackProblem(status);
    const details = typeof obj.details === 'object' && obj.details !== null ? obj.details : null;
    return {
      type: typeof obj.type === 'string' ? obj.type : fallback.type,
      status: typeof obj.status === 'number' ? obj.status : status,
      code: typeof obj.code === 'string' ? obj.code : fallback.code,
      title: typeof obj.title === 'string' && obj.title ? obj.title : fallback.title,
      detail: typeof obj.detail === 'string' ? obj.detail : '',
      details,
      remediation: typeof obj.remediation === 'string' ? obj.remediation : fallback.remediation,
    };
  }
  return fallbackProblem(status);
}

/** Classify an HTTP status and parsed problem body for RT-4 lifecycle handling. */
export function classifyHttpError(status: number, problem: WyrdProblem): ErrorKind {
  if (status === 401) {
    // An incorrect current password is a correctable form refusal on a live session, not expiry.
    if (problem.code === 'WYRD_AUTH_401_PASSWORD_INVALID') return 'client';
    return 'unauthenticated';
  }
  if (status === 400) {
    const reason =
      typeof problem.details === 'object' && problem.details !== null && 'reason' in problem.details
        ? (problem.details as { reason?: unknown }).reason
        : undefined;
    if (reason === 'browser_session_ambiguous') return 'ambiguous';
    return 'client';
  }
  if (status === 403 || status === 404) return 'refused';
  if (status >= 400 && status < 500) return 'client';
  return 'unavailable';
}
