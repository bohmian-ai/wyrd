import { isHttpError } from '@sveltejs/kit';
import { problem, safeProblem } from '$lib/server/problem';
import { accessActions, rolePage } from '../access.server';
import type { PageServerLoad } from './$types';

/**
 * One server page of the tenant's Roles for the URL's name search `q` and
 * continuation `after`, each with its description and member count. The Role
 * named by `?edit=` or `?delete=` is read by its exact name alongside, so its
 * overlay opens whichever page lists it.
 */
export const load: PageServerLoad = async ({ locals, url }) => {
  const session = locals.browserSession;
  if (!session) return { roles: null, next: null, target: null, problem: problem('upstream') };
  const q = url.searchParams.get('q')?.trim() || null;
  const target = url.searchParams.get('edit') ?? url.searchParams.get('delete');
  try {
    const [listed, exact] = await Promise.all([rolePage(session, { q, after: url.searchParams.get('after') }), target ? rolePage(session, { name: target }) : null]);
    return { roles: listed.roles, next: listed.next_cursor ?? null, target: exact?.roles[0] ?? null, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { roles: null, next: null, target: null, problem: safeProblem(cause) };
  }
};

export const actions = accessActions;
