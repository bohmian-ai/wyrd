import { data, redirect, type MiddlewareFunction } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { browserSessions, type BrowserSession } from '$lib/server/auth/browser-sessions';
import { problem, retryAfter, safeProblem, type WyrdProblem } from '$lib/server/problem';
import { createCookieJar, forgetRequestReads, oncePerRequest, withRequestScope } from './cookies';

type CookieJar = ReturnType<typeof createCookieJar>;

/** The tenant's selected session, resolved by Rust once per request however many loaders ask. */
function selectedSession(tenantKey: string, url: URL, jar: CookieJar): Promise<BrowserSession | null> {
  return oncePerRequest(`session:${tenantKey}`, () => browserSessions.read(tenantKey, url, jar.cookies));
}

/** The tenant's live session for this request, or `null`; a lookup the server refuses throws its `HttpError`. */
export function tenantSession(tenantKey: string, request: Request): Promise<BrowserSession | null> {
  return selectedSession(tenantKey, new URL(request.url), createCookieJar(request));
}

/** The tenant's live session and this request's cookie jar; a refused lookup is the upstream `HttpError`. */
async function readSession(tenantKey: string, request: Request): Promise<{ session: BrowserSession; url: URL; jar: CookieJar }> {
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  const session = await selectedSession(tenantKey, url, jar);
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

/** Methods that never change state; every other request is a mutation. */
const reads = new Set(['GET', 'HEAD', 'OPTIONS']);

/**
 * The root middleware every request passes. A mutation from another origin is
 * refused before any session is read or anything is forwarded with the
 * trusted one; `/auth/*` is Rust's own authorization server and judges its
 * own requests. Everything after shares one request scope, so the selected
 * session is read once and every cookie Rust sets or clears reaches the
 * response, a redirect or refusal included.
 */
export const requestGate: MiddlewareFunction<Response> = async ({ request }, next) => {
  if (!reads.has(request.method) && !new URL(request.url).pathname.startsWith('/auth/') && !sameOrigin(request)) return refuse(problem('originRefused'));
  return withRequestScope(request, next);
};

/**
 * The tenant's live session for a resource route. Without one the response is
 * the unauthenticated problem, never a login redirect, since a fetch reads it.
 * `requestGate` has already refused a mutation from another origin, and a
 * session lookup that fails upstream is its safe problem, never a bare 500.
 */
export async function requireApiSession(tenantKey: string | undefined, request: Request): Promise<BrowserSession> {
  let session: BrowserSession | null;
  try {
    session = await selectedSession(tenantKey ?? '', new URL(request.url), createCookieJar(request));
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
 * redirect passes through. `jar` is the request's, so every cookie an auth
 * operation answers reaches the response. The action may end or change the
 * session, so the loaders that render its answer read the session again.
 */
export async function tenantAction<T>(tenantKey: string | undefined, request: Request, run: (form: FormData, session: BrowserSession, url: URL, jar: CookieJar) => Promise<T>) {
  try {
    const { session, url, jar } = await readSession(tenantKey ?? '', request);
    return await run(await request.formData(), session, url, jar);
  } catch (cause) {
    return refusedAction(cause);
  } finally {
    forgetRequestReads();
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
 * `requestGate` has already refused a post from another origin, and a
 * refusal `run` throws is returned as `{ problem }` under its status, as
 * `tenantAction` does. `jar` is the request's, so every cookie an auth
 * operation answers reaches the response.
 */
export async function publicAction<T>(request: Request, run: (form: FormData, url: URL, jar: CookieJar) => Promise<T>) {
  try {
    return await run(await request.formData(), new URL(request.url), createCookieJar(request));
  } catch (cause) {
    return refusedAction(cause);
  }
}
