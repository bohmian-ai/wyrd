import type { ActionFunctionArgs } from 'react-router';
import { safeProblem } from '$lib/server/problem';
import { refuse, requireApiSession } from '~/server/session';

/** Relay the server's answer: its body on success, else its stable problem. */
async function relay(response: Response, title: string): Promise<Response> {
  const body = (await response.json().catch(() => null)) as { code?: unknown; title?: unknown; detail?: unknown } | null;
  if (response.ok) return Response.json(body);
  return refuse({
    code: typeof body?.code === 'string' ? body.code : 'WYRD_SPEC_500_INTERNAL',
    title: typeof body?.title === 'string' ? body.title : title,
    status: response.status,
    ...(typeof body?.detail === 'string' ? { detail: body.detail } : {}),
  });
}

/**
 * The tenant's GitHub connection as the browser session, from this origin
 * only. `POST` begins connecting through the server's connect operation and
 * answers the GitHub URL the browser continues at; GitHub returns to the
 * server's own setup and callback, so this host holds no App secret and
 * completes nothing. `DELETE` disconnects and relays the connection as it now
 * reads. A server that cannot be reached is its safe problem.
 */
export async function action({ params, request }: ActionFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  try {
    if (request.method === 'POST') return await relay(await session.api('POST', '/integrations/github/connect', {}), 'Connect failed');
    if (request.method === 'DELETE') return await relay(await session.api('DELETE', '/integrations/github'), 'Disconnect failed');
  } catch (cause) {
    return refuse(safeProblem(cause));
  }
  return new Response(null, { status: 405, headers: { allow: 'POST, DELETE' } });
}
