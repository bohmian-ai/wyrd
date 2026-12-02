import { isHttpError, json } from '@sveltejs/kit';
import { reject } from '$lib/server/auth/session';
import { safeProblem } from '$lib/server/problem';
import { rolePage } from '../access.server';
import type { RequestHandler } from './$types';

/**
 * One page of the tenant's Roles for a Role picker, as this session: the
 * first page, the page after `after`, the names starting with `q`, or exactly
 * `name`. A refusal is answered as its safe problem, never an empty page.
 */
export const GET: RequestHandler = async ({ locals, url }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const param = (key: string) => url.searchParams.get(key);
  try {
    return json(await rolePage(session, { q: param('q'), after: param('after'), name: param('name') }));
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    const problem = safeProblem(cause);
    return json(problem, { status: problem.status, headers: { 'content-type': 'application/problem+json' } });
  }
};
