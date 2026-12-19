import { isHttpError } from './http';
import {
  problem,
  problemKindByCode,
  problemKindByStatus,
  retryAfterSeconds,
  type ProblemKind,
  type ShownProblem,
  type WyrdProblem,
} from '../problems';

export { problem, retryAfterSeconds as retryAfter, type ShownProblem, type WyrdProblem };

/** Throttles whose positive whole `retry_after_seconds` the person needs to know when to try again. */
const throttles: ReadonlySet<ProblemKind> = new Set(['passwordAttempts', 'signInAttempts']);

/**
 * The structural details an analytics or RUM refusal's remediation names:
 * the current revision to merge onto, the definition or request field to fix
 * and the dependency ids to share. None carries SQL, values or another tenant's data.
 */
const kept: Partial<Record<ProblemKind, readonly string[]>> = {
  analyticsConflict: ['current_revision'],
  analyticsInvalid: ['field'],
  analyticsPrivateDependency: ['dependencies'],
  rumInvalid: ['field'],
};

/**
 * Preserve known canonical metadata, never arbitrary upstream diagnostics.
 * The details kept are a throttle's positive whole `retry_after_seconds` and
 * the structural details an analytics or RUM refusal names.
 */
export function safeProblem(cause: unknown): WyrdProblem {
  const body: unknown = isHttpError(cause) ? cause.body : cause;
  if (typeof body === 'object' && body !== null && 'code' in body && typeof body.code === 'string') {
    const kind = problemKindByCode(body.code);
    if (kind) {
      const value = problem(kind);
      const wait = throttles.has(kind) ? retryAfterSeconds(body) : undefined;
      if (wait) value.details = { retry_after_seconds: wait };
      const names = kept[kind];
      const details = 'details' in body && typeof body.details === 'object' && body.details !== null ? (body.details as Record<string, unknown>) : {};
      if (names) value.details = Object.fromEntries(names.filter((name) => name in details).map((name) => [name, details[name]]));
      return value;
    }
  }
  return problem('internal');
}

/**
 * Relay a Wyrd `/v1` operation's answer to the browser: its JSON body on
 * success, else the server's stable code, title and detail with its status,
 * as `fallback` when the body is not a problem.
 */
export async function relayAnswer(response: Response, fallback: string): Promise<Response> {
  const body = (await response.json().catch(() => null)) as { code?: unknown; title?: unknown; detail?: unknown } | null;
  if (response.ok) return Response.json(body);
  return Response.json(
    {
      code: typeof body?.code === 'string' ? body.code : problem('internal').code,
      title: typeof body?.title === 'string' ? body.title : fallback,
      status: response.status,
      ...(typeof body?.detail === 'string' ? { detail: body.detail } : {}),
    },
    { status: response.status, headers: { 'content-type': 'application/problem+json' } },
  );
}

/** Map a Wyrd problem response to its safe problem: by code, then by status. */
export async function upstreamProblem(response: Response): Promise<WyrdProblem> {
  const known = safeProblem(await response.json().catch(() => null));
  if (known.code !== problem('internal').code) return known;
  return problem(problemKindByStatus(response.status));
}
