/**
 * Resource route behind the execution page: cancel, approval decisions,
 * finding feedback and publication download, each relayed as the tenant's
 * browser session through the existing `/v1` operation. Same URLs and bodies
 * as the Svelte host's `+server.ts` endpoints.
 */
import type { ActionFunctionArgs, LoaderFunctionArgs } from 'react-router';
import { z } from 'zod';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { problem, relayAnswer } from '$lib/server/problem';
import { createCookieJar } from '~/server/cookies';

/** The decision body the existing operation takes; nothing else is forwarded. */
const Decision = z.object({ decision: z.enum(['approved', 'rejected']), reason: z.string().min(1).max(4096).optional() }).strict();

/** The save body the existing feedback operation takes; nothing else is forwarded. */
const Save = z
  .object({
    target: z.object({ step: z.string().min(1), item: z.number().int().nonnegative().optional(), finding: z.string().min(1).max(512) }).strict(),
    assessment: z.enum(['correct', 'incorrect', 'not_actionable']),
    note: z.string().max(2000).optional(),
    expected_revision: z.number().int().positive().optional(),
  })
  .strict();

const refuse = (kind: Parameters<typeof problem>[0]) => {
  const value = problem(kind);
  return Response.json(value, { status: value.status, headers: { 'content-type': 'application/problem+json' } });
};

/** Answer with the server's own problem and status. */
const relay = async (response: Response) =>
  new Response(await response.text(), { status: response.status, headers: { 'content-type': 'application/problem+json', 'x-content-type-options': 'nosniff' } });

/** The tenant's live browser session; a fetch gets a problem, never a login redirect. */
const sessionOf = (tenantKey: string, request: Request) => browserSessions.read(tenantKey, new URL(request.url), createCookieJar(request).cookies);

/**
 * Download one retained publication file. A server-relative plan is streamed
 * through this session and a storage URL is followed by the browser. Bytes
 * always leave as an attachment the browser must not sniff or render.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  if (params.operation !== 'download' || params.approvalId) return refuse('notFound');
  const session = await sessionOf(params.tenantKey ?? '', request);
  if (!session) return refuse('unauthenticated');
  const query = new URL(request.url).searchParams;
  const selector = new URLSearchParams();
  for (const [from, to] of [['attempt', 'attempt'], ['item', 'item_index'], ['iteration', 'iteration_index'], ['path', 'path']] as const) {
    const value = query.get(from);
    if (value !== null) selector.set(to, value);
  }
  const publication = `/verification/executions/${encodeURIComponent(params.executionId ?? '')}/publications/${encodeURIComponent(query.get('step') ?? '')}/${encodeURIComponent(query.get('name') ?? '')}`;
  const planned = await session.api('POST', `${publication}/download?${selector}`);
  if (!planned.ok) return relay(planned);
  const { plan } = (await planned.json()) as { plan: { get_url: string } };
  if (!plan.get_url.startsWith('/v1/')) return new Response(null, { status: 303, headers: { location: plan.get_url } });
  const content = await session.api('GET', plan.get_url.slice('/v1'.length));
  if (!content.ok) return relay(content);
  const file = (query.get('path') ?? query.get('name') ?? 'download').split('/').pop() as string;
  return new Response(content.body, {
    headers: {
      'content-type': 'application/octet-stream',
      'content-disposition': `attachment; filename*=UTF-8''${encodeURIComponent(file)}`,
      'x-content-type-options': 'nosniff',
      ...(content.headers.has('content-length') ? { 'content-length': content.headers.get('content-length') as string } : {}),
    },
  });
}

/** `POST cancel`, `POST approvals/:approvalId`, `PUT feedback`: relay the operation's answer or the server's stable problem. */
export async function action({ params, request }: ActionFunctionArgs) {
  // A JSON content type cannot be sent cross-origin without a preflight, so another site cannot drive these with the session cookie.
  if (!request.headers.get('content-type')?.startsWith('application/json')) return refuse('validation');
  const session = await sessionOf(params.tenantKey ?? '', request);
  if (!session) return refuse('unauthenticated');
  const execution = `/verification/executions/${encodeURIComponent(params.executionId ?? '')}`;
  const route = `${request.method} ${params.operation}${params.approvalId ? '/:id' : ''}`;
  if (route === 'POST cancel') return relayAnswer(await session.api('POST', `${execution}/cancel`), 'Cancel failed');
  if (route === 'POST approvals/:id') {
    const body = Decision.safeParse(await request.json().catch(() => null));
    if (!body.success) return refuse('validation');
    return relayAnswer(await session.api('POST', `${execution}/approvals/${encodeURIComponent(params.approvalId as string)}`, body.data), 'Decision failed');
  }
  if (route === 'PUT feedback') {
    const body = Save.safeParse(await request.json().catch(() => null));
    if (!body.success) return refuse('validation');
    return relayAnswer(await session.api('PUT', `${execution}/feedback`, body.data), 'Feedback failed');
  }
  return refuse('notFound');
}
