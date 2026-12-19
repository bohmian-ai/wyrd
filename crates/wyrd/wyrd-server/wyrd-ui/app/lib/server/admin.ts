/**
 * The calls every tenant Settings section makes as the signed-in principal.
 * The server authorizes each one; a refusal becomes its safe problem, and an
 * action's refusal is returned to the form with nothing assumed changed.
 */
import { isHttpError } from '$lib/server/http';
import { reject } from '$lib/server/auth/session';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { safeProblem, upstreamProblem, type WyrdProblem } from '$lib/server/problem';

/** Call a tenant product operation as the signed-in principal; a non-2xx answer becomes its safe problem. */
export async function call(session: BrowserSession, method: string, path: string, body?: unknown): Promise<Response> {
  const response = await session.api(method, path, body);
  if (!response.ok) reject(await upstreamProblem(response));
  return response;
}

/** Read one tenant product JSON answer as the signed-in principal. */
export const read = async <T>(session: BrowserSession, path: string) => (await (await call(session, 'GET', path)).json()) as T;

/** A refused read as its safe problem; anything else is rethrown. */
export async function settle<T>(read: Promise<T>): Promise<T | { problem: WyrdProblem }> {
  try {
    return await read;
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { problem: safeProblem(cause) };
  }
}

/** A path segment, encoded. */
export const id = (value: string) => encodeURIComponent(value);
