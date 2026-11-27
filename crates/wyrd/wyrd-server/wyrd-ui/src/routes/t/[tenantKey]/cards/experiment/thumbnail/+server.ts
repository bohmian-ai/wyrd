import { reject } from '$lib/server/auth/session';
import type { RequestHandler } from './$types';

/**
 * One stored image's first page as the Artifact reader bounds it, for a
 * Plots thumbnail: `card` is the Card UID and `path` the file's Card-relative
 * path. It is a plain image URL so the browser loads it lazily, only once the
 * thumbnail is near the viewport. The reader authorizes and bounds the
 * derivative; the bytes leave as the reader's declared image type, never
 * sniffed, under a sandbox that runs nothing the image might carry.
 */
export const GET: RequestHandler = async ({ locals, url }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const preview = await session.api('POST', '/cards/preview', {
    card_uid: url.searchParams.get('card') ?? '',
    relative_path: url.searchParams.get('path') ?? '',
    selection: { image: { page: 1 } }
  });
  if (!preview.ok) return new Response(await preview.text(), { status: preview.status, headers: { 'content-type': 'application/problem+json', ...GUARD } });
  const { media } = (await preview.json()) as { media?: { mime_type: string; data: string } | null };
  if (!media?.mime_type.startsWith('image/')) return new Response(null, { status: 204, headers: GUARD });
  return new Response(Buffer.from(media.data, 'base64'), { headers: { 'content-type': media.mime_type, 'cache-control': 'private, max-age=300', ...GUARD } });
};

const GUARD = { 'x-content-type-options': 'nosniff', 'content-security-policy': "sandbox; default-src 'none'" };
