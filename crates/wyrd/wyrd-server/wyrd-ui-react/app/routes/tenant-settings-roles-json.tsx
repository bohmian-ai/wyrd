import type { LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { safeProblem } from '$lib/server/problem';
import { rolePage } from '~/server/access';
import { refuse, requireApiSession } from '~/server/session';

/**
 * One page of the tenant's Roles for a Role picker, as this session: the
 * first page, the page after `after`, the names starting with `q`, or exactly
 * `name`. A refusal is answered as its safe problem, never an empty page.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const query = new URL(request.url).searchParams;
  try {
    return Response.json(await rolePage(session, { q: query.get('q'), after: query.get('after'), name: query.get('name') }));
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return refuse(safeProblem(cause));
  }
}
