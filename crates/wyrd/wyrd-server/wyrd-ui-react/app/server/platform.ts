/**
 * The platform console's server side. Rust owns every console session and
 * cookie; this resolves the session once per request, refuses a mutation from
 * another origin before anything is read, relays the cookies Rust answers and
 * turns a refusal into its safe problem. A session never leaves the server:
 * pages receive only its safe `view`.
 */
import { createContext, data, redirect, type ActionFunctionArgs, type LoaderFunctionArgs, type MiddlewareFunction } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { platformConsole, type PlatformSession } from '$lib/server/auth/platform-sessions';
import { reject } from '$lib/server/auth/session';
import { problem, safeProblem, type WyrdProblem } from '$lib/server/problem';
import { createCookieJar } from './cookies';
import { refuse, sameOrigin } from './session';

type CookieJar = ReturnType<typeof createCookieJar>;

/** What a console form action answers when Rust refuses it: nothing changed. */
export type Refused = { problem: WyrdProblem };

/** The request's live console session, set by `consoleGate` and read by every route under it. */
const consoleContext = createContext<PlatformSession>();

/** `response` carrying every cookie Rust set or cleared during this request. */
export function relayed(response: Response, jar: CookieJar): Response {
  if (!jar.setCookies.length) return response;
  // A redirect or relayed answer has immutable headers, so the response is rebuilt rather than edited.
  const headers = new Headers(response.headers);
  jar.applyTo(headers);
  return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}

/**
 * The middleware of every `/platform/ui` page. A mutation from another
 * origin is refused before any session is read. Without a live session a page
 * load goes to `/platform` and anything else is the unauthenticated problem.
 * The session is read from Rust once per request, whatever number of loaders
 * and actions run under it.
 */
export const consoleGate: MiddlewareFunction<Response> = async ({ request, context }, next) => {
  const reads = request.method === 'GET' || request.method === 'HEAD';
  if (!reads && !sameOrigin(request)) return refuse(problem('originRefused'));
  const jar = createCookieJar(request);
  let session: PlatformSession | null;
  try {
    session = await platformConsole.read(new URL(request.url), jar.cookies);
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    const refusal = safeProblem(cause);
    throw data(refusal, { status: refusal.status });
  }
  if (!session) {
    if (reads) return relayed(redirect('/platform', 303), jar);
    const refusal = problem('unauthenticated');
    throw data(refusal, { status: refusal.status });
  }
  context.set(consoleContext, session);
  return relayed(await next(), jar);
};

/** The console session `consoleGate` resolved for this request; a route outside the gate has none and throws. */
export function consoleSession({ context }: Pick<LoaderFunctionArgs, 'context'>): PlatformSession {
  return context.get(consoleContext);
}

/**
 * Run one console page's form action as the request's session. A refusal is
 * returned as `{ problem }` under its status with nothing assumed changed; a
 * stale proof is `WYRD_AUTH_403_RECENT_LOGIN_REQUIRED`, which the page answers
 * by asking the operator to confirm it is them and submitting the form again.
 * `consoleGate` has already refused another origin and a missing session.
 */
export async function consoleAction<T>(args: ActionFunctionArgs, run: (form: FormData, session: PlatformSession) => Promise<T>) {
  try {
    return await run(await args.request.formData(), consoleSession(args));
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    const refusal = safeProblem(cause);
    return data<Refused>({ problem: refusal }, { status: refusal.status });
  }
}

/** `consoleAction` running the change the form's `intent` names; an unknown intent is a validation refusal. */
export function consoleIntents<T>(args: ActionFunctionArgs, intents: Readonly<Record<string, (form: FormData, session: PlatformSession) => Promise<T>>>) {
  return consoleAction(args, (form, session) => {
    const intent = form.get('intent');
    if (typeof intent !== 'string' || !Object.hasOwn(intents, intent)) reject('validation');
    return intents[intent](form, session);
  });
}

/**
 * Run one console page's read as the request's session. A refusal is thrown
 * as its safe problem under its status, which the error boundary renders; it
 * is never a bare 500.
 */
export async function consoleRead<T>(args: LoaderFunctionArgs, read: (session: PlatformSession, url: URL) => Promise<T>): Promise<T> {
  try {
    return await read(consoleSession(args), new URL(args.request.url));
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    const refusal = safeProblem(cause);
    throw data(refusal, { status: refusal.status });
  }
}

/** The `Set-Cookie` headers of every cookie Rust set or cleared during this request, for a `data` or `redirect` answer. */
export function cookieHeaders(jar: CookieJar): Headers {
  const headers = new Headers();
  jar.applyTo(headers);
  return headers;
}

/**
 * Answer one console resource POST that a script reads: from this origin
 * only, as the live session, with Rust's cookies relayed. Another origin, a
 * missing session and a refusal are each the safe problem as JSON under its
 * status, never a redirect.
 */
export async function consoleApi(request: Request, answer: (session: PlatformSession, url: URL, jar: CookieJar) => Promise<Response>): Promise<Response> {
  if (!sameOrigin(request)) return refuse(problem('originRefused'));
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  try {
    const session = await platformConsole.read(url, jar.cookies);
    return relayed(session ? await answer(session, url, jar) : refuse(problem('unauthenticated')), jar);
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return relayed(refuse(safeProblem(cause)), jar);
  }
}
