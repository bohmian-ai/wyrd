import { data, redirect } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { browserSessions, type BrowserSession } from '$lib/server/auth/browser-sessions';
import { problem, retryAfter, safeProblem, type WyrdProblem } from '$lib/server/problem';
import { createCookieJar } from './cookies';

type CookieJar = ReturnType<typeof createCookieJar>;

/** The tenant's live session and this request's cookie jar; a refused lookup is the upstream `HttpError`. */
async function readSession(tenantKey: string, request: Request): Promise<{ session: BrowserSession; url: URL; jar: CookieJar }> {
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  const session = await browserSessions.read(tenantKey, url, jar.cookies);
  if (!session) {
    throw redirect(`/t/${encodeURIComponent(tenantKey)}/login`);
  }
  return { session, url, jar };
}

/**
 * Resolve the tenant's live `BrowserSession` from the incoming Request cookies.
 * Redirects to `/t/:tenantKey/login` when unauthenticated. A lookup the server
 * refuses, or cannot answer, is thrown as its safe problem under the problem's
 * status, which the root error boundary renders; it is never a bare 500.
 */
export async function requireTenantSession(tenantKey: string, request: Request): Promise<{ session: BrowserSession; url: URL; jar: CookieJar }> {
  try {
    return await readSession(tenantKey, request);
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    const refusal = safeProblem(cause);
    throw data(refusal, { status: refusal.status });
  }
}

/**
 * `response` marked as the signed-in reader's own: never stored, never shared.
 * The root route's middleware applies it to every document, loader, action
 * and resource response, so no route sets it itself. A response that already
 * names its caching (an inline artifact) keeps it.
 */
export function withPrivateCache(response: Response): Response {
  if (response.headers.has('cache-control')) return response;
  // A relayed upstream response has immutable headers, so the answer is rebuilt rather than edited.
  const headers = new Headers(response.headers);
  headers.set('cache-control', 'private, no-store');
  return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}

/** Safe problem shape rendered by UI banners and returned by form actions. */
export interface ShownProblem {
  readonly code?: string;
  readonly title: string;
  readonly detail?: string;
  readonly remediation?: string;
  readonly status?: number;
  /** The server's machine-readable particulars, such as a throttle's `retry_after_seconds`. */
  readonly details?: unknown;
}

/** Answer a refused resource read with its stable problem under the problem's status. */
export function refuse(refusal: { readonly status?: number; readonly code?: string; readonly title?: string; readonly detail?: string; readonly remediation?: string }): Response {
  return Response.json(refusal, { status: refusal.status ?? 400, headers: { 'content-type': 'application/problem+json' } });
}

/** A mutation must come from this public origin, before any session is read. */
export const sameOrigin = (request: Request) => request.headers.get('origin') === new URL(request.url).origin;

/**
 * The tenant's live session for a resource route. Without one the response is
 * the unauthenticated problem, never a login redirect, since a fetch reads it.
 * A mutation from another origin is refused before the session is read, and
 * a session lookup that fails upstream is its safe problem, never a bare 500.
 */
export async function requireApiSession(tenantKey: string | undefined, request: Request): Promise<BrowserSession> {
  if (request.method !== 'GET' && request.method !== 'HEAD' && !sameOrigin(request)) throw refuse(problem('originRefused'));
  let session: BrowserSession | null;
  try {
    session = await browserSessions.read(tenantKey ?? '', new URL(request.url), createCookieJar(request).cookies);
  } catch (cause) {
    throw refuse(safeProblem(cause));
  }
  if (!session) throw refuse(problem('unauthenticated'));
  return session;
}

/**
 * Run one page form action as the tenant's session. A refusal thrown by the
 * session lookup or a `/v1` call is returned as `{ problem }` under its status
 * with nothing assumed changed, and a throttle names when to retry; a thrown
 * redirect passes through. `jar` holds the cookies an auth operation answers,
 * for the redirect that relays them.
 */
export async function tenantAction<T>(tenantKey: string | undefined, request: Request, run: (form: FormData, session: BrowserSession, url: URL, jar: CookieJar) => Promise<T>) {
  if (!sameOrigin(request)) return data({ problem: problem('originRefused') }, { status: 403 });
  try {
    const { session, url, jar } = await readSession(tenantKey ?? '', request);
    return await run(await request.formData(), session, url, jar);
  } catch (cause) {
    return refusedAction(cause);
  }
}

/** A refused form action's answer: its safe problem under its status, naming a throttle's wait. Anything else rethrows. */
function refusedAction(cause: unknown) {
  if (!isHttpError(cause)) throw cause;
  const refusal: WyrdProblem = safeProblem(cause);
  const wait = retryAfter(refusal);
  return data({ problem: refusal }, { status: refusal.status, headers: wait ? { 'retry-after': String(wait) } : undefined });
}

/**
 * Run one signed-out page's form action: invitation signup, password reset.
 * A post from another origin is refused before the form is read, and a
 * refusal `run` throws is returned as `{ problem }` under its status, as
 * `tenantAction` does. `jar` holds the cookies an auth operation answers,
 * for the redirect that relays them.
 */
export async function publicAction<T>(request: Request, run: (form: FormData, url: URL, jar: CookieJar) => Promise<T>) {
  if (!sameOrigin(request)) return data({ problem: problem('originRefused') }, { status: 403 });
  try {
    return await run(await request.formData(), new URL(request.url), createCookieJar(request));
  } catch (cause) {
    return refusedAction(cause);
  }
}
