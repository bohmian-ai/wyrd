/**
 * Single browser owner of Wyrd problem catalog lookup, untrusted server error
 * narrowing, HTTP failure classification, retry-after extraction, and
 * user-facing guidance. Consumes generated `PROBLEM_EXAMPLES`, `WyrdProblem`,
 * and `WyrdErrorCode` directly from `@spa/generated/contracts`.
 *
 * Local browser-only failures (`aborted`, `network`, `malformed`) carry a
 * presentation-only `ShownProblem` with no synthetic Wyrd error code and
 * `serverProblem = null`.
 */
import {
  PROBLEM_EXAMPLES,
  type JsonValue,
  type ProblemKind,
  type WyrdErrorCode,
  type WyrdProblem,
} from '@spa/generated/contracts';

export { PROBLEM_EXAMPLES, type ProblemKind, type WyrdErrorCode, type WyrdProblem };

/** Safe presentation-only failure shape rendered in notices and banners. */
export type ShownProblem = {
  readonly code?: string;
  readonly title: string;
  readonly detail?: string;
  readonly remediation?: string;
  readonly status?: number;
  readonly details?: JsonValue;
};

/** High-level disposition used by session teardown and query retry logic. */
export type ErrorKind =
  | 'aborted'
  | 'network'
  | 'malformed'
  | 'unauthenticated'
  | 'ambiguous'
  | 'refused'
  | 'client'
  | 'unavailable';

/** Typed error thrown by the single HTTP boundary (`@spa/lib/http`). */
export class SpaHttpError extends Error {
  readonly status: number;
  readonly problem: ShownProblem;
  readonly kind: ErrorKind;
  readonly serverProblem: WyrdProblem | null;

  constructor(
    status: number,
    problem: ShownProblem,
    kind: ErrorKind,
    serverProblem: WyrdProblem | null = null,
  ) {
    super(problem.title);
    this.name = 'SpaHttpError';
    this.status = status;
    this.problem = problem;
    this.kind = kind;
    this.serverProblem = serverProblem;
  }
}

const kindByStatus: Partial<Record<number, ProblemKind>> = {
  400: 'validation',
  401: 'unauthenticated',
  403: 'denied',
  404: 'notFound',
  409: 'conflict',
};

/** Return a canonical safe problem example generated from `wyrd_spec::error::WyrdError`. */
export function problem(kind: ProblemKind): WyrdProblem {
  return structuredClone(PROBLEM_EXAMPLES[kind]);
}

/** Return the canonical problem example key mapped to an HTTP error status code. */
export function problemKindByStatus(status: number): ProblemKind {
  return kindByStatus[status] ?? (status >= 500 || status === 0 ? 'upstream' : 'internal');
}

/** Return the canonical fallback `WyrdProblem` for a server HTTP error status. */
export function fallbackProblem(status: number): WyrdProblem {
  const base = problem(problemKindByStatus(status));
  return status >= 500 ? { ...base, status } : base;
}

/** Return the matching canonical catalog key for a wire error code, if known. */
export function problemKindByCode(code: string): ProblemKind | undefined {
  for (const kind of Object.keys(PROBLEM_EXAMPLES) as ProblemKind[]) {
    if (PROBLEM_EXAMPLES[kind].code === code) return kind;
  }
  return undefined;
}

/** Presentation state for browser-only failures that never fabricate a server `WyrdProblem`. */
export function localFailureDisplay(kind: 'aborted' | 'network' | 'malformed'): ShownProblem {
  switch (kind) {
    case 'aborted':
      return { title: 'Request cancelled' };
    case 'network':
      return {
        title: 'Unable to reach Wyrd',
        remediation: 'Check your connection and try again.',
      };
    case 'malformed':
      return {
        title: 'Unexpected server response',
        remediation: 'Reload the page or try again later.',
      };
  }
}

/** What to show for a failed request: the server's own problem, or that Wyrd could not be reached. */
export function shownProblem(cause: unknown): ShownProblem {
  return cause instanceof SpaHttpError ? cause.problem : localFailureDisplay('network');
}

/** Whether the server refused `cause` because no live session came with it. */
export function isEnded(cause: unknown): boolean {
  return cause instanceof SpaHttpError && cause.kind === 'unauthenticated';
}

/** Whether a failed refresh withdraws what is already on screen; any other failure keeps it. */
export function isWithdrawn(cause: unknown): boolean {
  return cause instanceof SpaHttpError && [401, 403, 404].includes(cause.status);
}

/** Return whether `cause` represents a cancelled fetch or aborted `SpaHttpError`. */
export function isAbortError(cause: unknown): boolean {
  if (cause instanceof SpaHttpError) return cause.kind === 'aborted';
  if (typeof DOMException !== 'undefined' && cause instanceof DOMException && cause.name === 'AbortError') return true;
  return typeof cause === 'object' && cause !== null && 'name' in cause && (cause as { name?: unknown }).name === 'AbortError';
}

function isJsonValue(value: unknown): value is JsonValue {
  if (value === null) return true;
  const kind = typeof value;
  if (kind === 'string' || kind === 'number' || kind === 'boolean') return true;
  if (Array.isArray(value)) return value.every(isJsonValue);
  if (kind === 'object') {
    return Object.values(value as Record<string, unknown>).every(isJsonValue);
  }
  return false;
}

/**
 * Narrow an untrusted server error response body into a safe `WyrdProblem`.
 * Preserves any valid server-provided code string (including unfamiliar codes
 * from a newer server) without inventing local codes or leaking unsafe values.
 */
export function parseProblem(status: number, raw: unknown): WyrdProblem {
  const fallback = fallbackProblem(status);
  if (typeof raw === 'object' && raw !== null && !Array.isArray(raw)) {
    const obj = raw as Record<string, unknown>;
    const details: JsonValue = isJsonValue(obj.details) ? obj.details : null;
    return {
      type: typeof obj.type === 'string' && obj.type ? obj.type : fallback.type,
      status: typeof obj.status === 'number' && Number.isInteger(obj.status) ? obj.status : status,
      code: typeof obj.code === 'string' && obj.code ? obj.code : fallback.code,
      title: typeof obj.title === 'string' && obj.title ? obj.title : fallback.title,
      detail: typeof obj.detail === 'string' ? obj.detail : '',
      details,
      remediation: typeof obj.remediation === 'string' ? obj.remediation : fallback.remediation,
    };
  }
  return fallback;
}

/** Classify a server HTTP error status and narrowed problem for RT-4 handling. */
export function classifyHttpError(status: number, issue: WyrdProblem): ErrorKind {
  if (status === 401) {
    // An incorrect current password is a correctable form refusal on a live session, not expiry.
    if (issue.code === 'WYRD_AUTH_401_PASSWORD_INVALID') return 'client';
    return 'unauthenticated';
  }
  if (status === 400) {
    const reason =
      typeof issue.details === 'object' &&
      issue.details !== null &&
      !Array.isArray(issue.details) &&
      'reason' in issue.details
        ? issue.details.reason
        : undefined;
    if (reason === 'browser_session_ambiguous') return 'ambiguous';
    return 'client';
  }
  if (status === 403 || status === 404) return 'refused';
  if (status >= 400 && status < 500) return 'client';
  return 'unavailable';
}

/** Extract a positive whole `details.retry_after_seconds` value, if present. */
export function retryAfterSeconds(value: unknown): number | undefined {
  const details = typeof value === 'object' && value !== null && 'details' in value ? value.details : null;
  const wait =
    typeof details === 'object' && details !== null && 'retry_after_seconds' in details
      ? (details as { retry_after_seconds?: unknown }).retry_after_seconds
      : null;
  return typeof wait === 'number' && Number.isSafeInteger(wait) && wait > 0 ? wait : undefined;
}

/**
 * Human-readable guidance for a problem: preserves exact seconds for short
 * throttle waits under one minute, rounds longer waits up to minutes, and
 * otherwise falls back to remediation or detail.
 */
export function problemGuidance(issue: ShownProblem): string {
  const wait = retryAfterSeconds(issue);
  if (!wait) return issue.remediation || issue.detail || '';
  const minutes = Math.ceil(wait / 60);
  return `Try again in ${wait < 60 ? `${wait} seconds` : `${minutes} minute${minutes === 1 ? '' : 's'}`}.`;
}
