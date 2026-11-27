import { redirect } from '@sveltejs/kit';
import { reject } from '$lib/server/auth/session';
import type { RequestHandler } from './$types';

/**
 * Download one stored Card file's original as the tenant's browser session:
 * `card` is the Card UID and `path` the file's Card-relative path. The
 * existing download operation authorizes and plans it from the object
 * inventory; a server-relative plan is streamed through this session and a
 * storage URL is followed by the browser. Bytes always leave as an
 * attachment the browser must not sniff or render, whatever the file holds.
 */
export const GET: RequestHandler = async ({ locals, url }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const path = url.searchParams.get('path') ?? '';
  const planned = await session.api('POST', '/cards/download/init', { card_uid: url.searchParams.get('card') ?? '', relative_path: path });
  if (!planned.ok) return relay(planned);
  const { plan } = (await planned.json()) as { plan: { get_url: string } };
  if (!plan.get_url.startsWith('/v1/')) redirect(303, plan.get_url);
  const content = await session.api('GET', plan.get_url.slice('/v1'.length));
  if (!content.ok) return relay(content);
  return new Response(content.body, {
    headers: {
      'content-type': 'application/octet-stream',
      'content-disposition': `attachment; filename*=UTF-8''${encodeURIComponent(path.split('/').pop() || 'download')}`,
      'x-content-type-options': 'nosniff',
      ...(content.headers.has('content-length') ? { 'content-length': content.headers.get('content-length') as string } : {})
    }
  });
};

/** Answer with the server's own problem and status. */
const relay = async (response: Response) =>
  new Response(await response.text(), { status: response.status, headers: { 'content-type': 'application/problem+json', 'x-content-type-options': 'nosniff' } });
