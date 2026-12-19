/**
 * Safe browser-side problem model and HTTP error classification for the SPA.
 * Never imports server modules, secrets, or Node APIs.
 */

export type WyrdProblem = {
  type: string;
  title: string;
  status: number;
  detail: string;
  code: string;
  details: unknown;
  remediation: string;
};

/** Safe subset of a problem shown in notices and banners. */
export type ShownProblem = {
  readonly code?: string;
  readonly title: string;
  readonly detail?: string;
  readonly remediation?: string;
  readonly status?: number;
  readonly details?: unknown;
};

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

export function fallbackProblem(status: number): WyrdProblem {
  if (status === 400) {
    return {
      type: 'about:blank',
      status: 400,
      code: 'WYRD_SPEC_400_VALIDATION',
      title: 'Invalid request',
      detail: '',
      details: null,
      remediation: 'Check the submitted fields and try again.',
    };
  }
  if (status === 401) {
    return {
      type: 'about:blank',
      status: 401,
      code: 'WYRD_AUTH_401_INVALID_TOKEN',
      title: 'Authentication required',
      detail: '',
      details: null,
      remediation: 'Sign in again to continue.',
    };
  }
  if (status === 403) {
    return {
      type: 'about:blank',
      status: 403,
      code: 'WYRD_AUTH_403_DENIED',
      title: 'Access denied',
      detail: '',
      details: null,
      remediation: 'Ask a workspace administrator for access.',
    };
  }
  if (status === 404) {
    return {
      type: 'about:blank',
      status: 404,
      code: 'WYRD_SPEC_404_NOT_FOUND',
      title: 'Not found',
      detail: '',
      details: null,
      remediation: 'Check the link and try again.',
    };
  }
  if (status === 409) {
    return {
      type: 'about:blank',
      status: 409,
      code: 'WYRD_SPEC_409_CONFLICT',
      title: 'Conflict',
      detail: '',
      details: null,
      remediation: 'Refresh and try again.',
    };
  }
  return {
    type: 'about:blank',
    status: status >= 500 ? status : 503,
    code: 'WYRD_SPEC_503_SERVICE_UNAVAILABLE',
    title: 'Service unavailable',
    detail: '',
    details: null,
    remediation: 'Please try again later.',
  };
}

/** Parse a server error body into a safe `WyrdProblem` without inventing internal details. */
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
  if (status === 401) return 'unauthenticated';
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

export function retryAfterSeconds(problem: ShownProblem): number | undefined {
  const details = problem.details;
  if (typeof details !== 'object' || details === null || !('retry_after_seconds' in details)) return undefined;
  const value = (details as { retry_after_seconds?: unknown }).retry_after_seconds;
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0 ? value : undefined;
}

/** Human-readable guidance for a problem, including throttle wait time when present. */
export function problemGuidance(problem: ShownProblem): string | undefined {
  const wait = retryAfterSeconds(problem);
  if (wait) {
    const mins = Math.ceil(wait / 60);
    return `Too many attempts. Try again in about ${mins === 1 ? '1 minute' : `${mins} minutes`}.`;
  }
  return problem.remediation || problem.detail || undefined;
}
