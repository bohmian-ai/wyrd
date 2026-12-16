import { isHttpError } from './http';
import examples from '../../../../../../wyrd-spec/schemas/ui_problem_examples.json';

/** Safe BFF problem projection. Error authority remains in wyrd-spec. */
export type WyrdProblem = {
  type: string;
  title: string;
  status: number;
  detail: string;
  code: string;
  details: unknown;
  remediation: string;
};

/** Return a fresh safe example generated from the Rust WyrdError projection. */
export function problem(kind: keyof typeof examples): WyrdProblem {
  return structuredClone(examples[kind]);
}

/** Throttles whose positive whole `retry_after_seconds` the person needs to know when to try again. */
const throttles: ReadonlySet<string> = new Set(['passwordAttempts', 'signInAttempts']);

/**
 * The structural details an analytics or RUM refusal's remediation names:
 * the current revision to merge onto, the definition or request field to fix
 * and the dependency ids to share. None carries SQL, values or another tenant's data.
 */
const kept: Partial<Record<keyof typeof examples, readonly string[]>> = {
  analyticsConflict: ['current_revision'],
  analyticsInvalid: ['field'],
  analyticsPrivateDependency: ['dependencies'],
  rumInvalid: ['field']
};

/**
 * Preserve known canonical metadata, never arbitrary upstream diagnostics.
 * The details kept are a throttle's positive whole `retry_after_seconds` and
 * the structural details an analytics or RUM refusal names.
 */
export function safeProblem(cause: unknown): WyrdProblem {
  const body: unknown = isHttpError(cause) ? cause.body : cause;
  if (typeof body === 'object' && body !== null && 'code' in body) {
    for (const kind of Object.keys(examples) as (keyof typeof examples)[]) {
      if (examples[kind].code !== body.code) continue;
      const value = problem(kind);
      const wait = throttles.has(kind) ? retryAfter(body) : undefined;
      if (wait) value.details = { retry_after_seconds: wait };
      const names = kept[kind];
      const details = 'details' in body && typeof body.details === 'object' && body.details !== null ? (body.details as Record<string, unknown>) : {};
      if (names) value.details = Object.fromEntries(names.filter((name) => name in details).map((name) => [name, details[name]]));
      return value;
    }
  }
  return problem('internal');
}

/** The positive whole `details.retry_after_seconds` of `body`, if any. */
export function retryAfter(body: unknown): number | undefined {
  const details = typeof body === 'object' && body !== null && 'details' in body ? body.details : null;
  const wait = typeof details === 'object' && details !== null && 'retry_after_seconds' in details ? details.retry_after_seconds : null;
  return Number.isSafeInteger(wait) && (wait as number) > 0 ? (wait as number) : undefined;
}

type ProblemKind = keyof typeof examples;
const kindByStatus: Record<number, ProblemKind> = {
  400: 'validation',
  401: 'unauthenticated',
  403: 'denied',
  404: 'notFound',
  409: 'conflict'
};

/**
 * Relay a Wyrd `/v1` operation's answer to the browser: its JSON body on
 * success, else the server's stable code, title and detail with its status,
 * as `fallback` when the body is not a problem.
 */
export async function relayAnswer(response: Response, fallback: string): Promise<Response> {
  const body = (await response.json().catch(() => null)) as { code?: unknown; title?: unknown; detail?: unknown } | null;
  if (response.ok) return Response.json(body);
  return Response.json(
    { code: typeof body?.code === 'string' ? body.code : 'WYRD_SPEC_500_INTERNAL', title: typeof body?.title === 'string' ? body.title : fallback, status: response.status, ...(typeof body?.detail === 'string' ? { detail: body.detail } : {}) },
    { status: response.status, headers: { 'content-type': 'application/problem+json' } }
  );
}

/** Map a Wyrd problem response to its safe problem: by code, then by status. */
export async function upstreamProblem(response: Response): Promise<WyrdProblem> {
  const known = safeProblem(await response.json().catch(() => null));
  if (known.code !== problem('internal').code) return known;
  return problem(kindByStatus[response.status] ?? 'upstream');
}
