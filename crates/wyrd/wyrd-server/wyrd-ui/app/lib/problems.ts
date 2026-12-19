/**
 * Browser-safe owner of the generated Wyrd problem catalog projection,
 * canonical fallback lookup, retry extraction, and user-facing guidance.
 * Authority remains in `wyrd-spec`; `packages/ui/src/lib/problems.json` is
 * generated verbatim from `crates/wyrd-spec/schemas/ui_problem_examples.json`.
 */
import examples from '../../packages/ui/src/lib/problems.json';

/** Safe problem projection shared by SSR and SPA hosts. */
export type WyrdProblem = {
  type: string;
  title: string;
  status: number;
  detail: string;
  code: string;
  details: unknown;
  remediation: string;
};

/** Safe subset of a problem rendered in notices and banners. */
export type ShownProblem = {
  readonly code?: string;
  readonly title: string;
  readonly detail?: string;
  readonly remediation?: string;
  readonly status?: number;
  readonly details?: unknown;
};

export type ProblemKind = keyof typeof examples;

const kindByStatus: Partial<Record<number, ProblemKind>> = {
  400: 'validation',
  401: 'unauthenticated',
  403: 'denied',
  404: 'notFound',
  409: 'conflict',
};

/** Return a fresh canonical problem example generated from the Rust `WyrdError` catalog. */
export function problem(kind: ProblemKind): WyrdProblem {
  return structuredClone(examples[kind]);
}

/** Return the canonical problem kind mapped to an HTTP status code. */
export function problemKindByStatus(status: number): ProblemKind {
  return kindByStatus[status] ?? (status >= 500 || status === 0 ? 'upstream' : 'internal');
}

/** Return the canonical fallback problem for an HTTP status code. */
export function fallbackProblem(status: number): WyrdProblem {
  const value = problem(problemKindByStatus(status));
  if (status >= 500) value.status = status;
  return value;
}

/** Return the matching canonical catalog kind for a wire error code, if known. */
export function problemKindByCode(code: string): ProblemKind | undefined {
  for (const kind of Object.keys(examples) as ProblemKind[]) {
    if (examples[kind].code === code) return kind;
  }
  return undefined;
}

/** Extract a positive whole `details.retry_after_seconds` value, if present. */
export function retryAfterSeconds(value: unknown): number | undefined {
  const details = typeof value === 'object' && value !== null && 'details' in value ? value.details : null;
  const wait = typeof details === 'object' && details !== null && 'retry_after_seconds' in details ? details.retry_after_seconds : null;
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
