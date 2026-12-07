import { redirect, type ActionFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { platformConsole } from '$lib/server/auth/platform-sessions';
import { problem, safeProblem } from '$lib/server/problem';
import { createCookieJar } from '~/server/cookies';
import { relayed } from '~/server/platform';
import { refuse, sameOrigin } from '~/server/session';

/**
 * Sign out, from this origin only: Rust revokes only this console session
 * and clears its cookie. A session Rust no longer knows is already signed
 * out; any other refusal is reported.
 */
export async function action({ request }: ActionFunctionArgs) {
  if (!sameOrigin(request)) return refuse(problem('originRefused'));
  const jar = createCookieJar(request);
  try {
    await platformConsole.logout(new URL(request.url), jar.cookies);
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    if (cause.status !== 401) return refuse(safeProblem(cause));
  }
  return relayed(redirect('/platform?ended=1', 303), jar);
}
