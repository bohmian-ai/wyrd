import type { LoaderFunctionArgs } from 'react-router';
import { mountedPath } from 'wyrd-ai-ui/node';
import { isHttpError } from '$lib/server/http';
import { problem, safeProblem } from '$lib/server/problem';
import { MEDIA_MAX, TEXT_MAX, previewOf } from '~/lib/artifacts';
import { refuse, requireApiSession } from '~/server/session';

/** Answer with the server's own problem and status. */
const relay = async (response: Response) =>
  new Response(await response.text(), { status: response.status, headers: { 'content-type': 'application/problem+json', 'x-content-type-options': 'nosniff' } });

/** Bytes as an attachment the browser must not sniff or render, whatever type their store names. */
const attachment = (body: BodyInit | null, path: string, length: string | null) =>
  new Response(body, {
    headers: {
      'content-type': 'application/octet-stream',
      'content-disposition': `attachment; filename*=UTF-8''${encodeURIComponent(path.split('/').pop() || 'download')}`,
      'x-content-type-options': 'nosniff',
      ...(length ? { 'content-length': length } : {}),
    },
  });

/** The most bytes the shared preview policy reads inline for `path`; undefined for a type it never previews. */
function previewLimit(path: string): number | undefined {
  const allowed = previewOf(path, 0).kind;
  return allowed === 'blocked' ? undefined : allowed === 'text' ? TEXT_MAX : MEDIA_MAX;
}

/**
 * One file's preview bytes read from its storage plan, so a bucket without
 * CORS still previews: the page reads this origin, never the bucket. The
 * plan's own redirects are not followed, and no cookie or credential of this
 * session is sent. The URL is the server's signed plan, never one the caller
 * names.
 */
async function storagePreview(location: string, path: string, limit: number, signal: AbortSignal): Promise<Response> {
  const target = URL.canParse(location) ? new URL(location) : undefined;
  if (!target || (target.protocol !== 'https:' && target.protocol !== 'http:')) return refuse(problem('validation'));
  const content = await fetch(target, { redirect: 'error', signal: AbortSignal.any([signal, AbortSignal.timeout(30_000)]) }).catch(() => undefined);
  if (!content?.ok) return refuse(problem('upstream'));
  return bounded(content, path, limit);
}

/** `content` as an attachment of at most `limit` bytes: the read stops at that bound whatever length its source declares. */
async function bounded(content: Response, path: string, limit: number): Promise<Response> {
  if (!content.body) return refuse(problem('upstream'));
  const reader = content.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = Number(content.headers.get('content-length') ?? 0) > limit ? Infinity : 0;
  while (size <= limit) {
    const { done, value } = await reader.read();
    if (done) {
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          for (const chunk of chunks) controller.enqueue(chunk);
          controller.close();
        },
      });
      return attachment(body, path, String(size));
    }
    chunks.push(value);
    size += value.length;
  }
  void reader.cancel();
  return refuse(problem('validation'));
}

/**
 * Download one artifact file of an exact Card version, named by its UID and
 * relative path, as the tenant's browser session. The existing artifact
 * download operation authorizes and plans it; a server-relative plan is
 * streamed through this session, and a storage URL is followed by the
 * browser. With `inline=1` either plan is read here for the page's own
 * preview: only a type the shared preview policy allows, and only within its
 * size bound. Bytes always leave as an attachment the browser must not sniff
 * or render, and a refusal is the server's own problem and status; a tenant
 * product call that cannot be made is its safe problem, never a bare 500. Every
 * answer, the redirect included, is `private, no-store` by the root
 * middleware.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const url = new URL(request.url);
  const relative_path = url.searchParams.get('path') ?? '';
  const api = async (method: string, path: string, body?: unknown) => {
    try {
      return await session.api(method, path, body, request.signal);
    } catch (cause) {
      if (!isHttpError(cause)) throw cause;
      throw refuse(safeProblem(cause));
    }
  };
  const planned = await api('POST', '/cards/download/init', { card_uid: url.searchParams.get('uid') ?? '', relative_path });
  if (!planned.ok) return relay(planned);
  const { plan } = (await planned.json()) as { plan: { get_url: string } };
  const inline = url.searchParams.get('inline') === '1';
  const limit = inline ? previewLimit(relative_path) : undefined;
  if (inline && limit === undefined) return refuse(problem('validation'));
  const mounted = mountedPath(plan.get_url);
  if (mounted === undefined) {
    if (limit !== undefined) return storagePreview(plan.get_url, relative_path, limit, request.signal);
    return new Response(null, { status: 303, headers: { location: plan.get_url } });
  }
  const content = await api('GET', mounted);
  if (!content.ok) return relay(content);
  if (limit !== undefined) return bounded(content, relative_path, limit);
  return attachment(content.body, relative_path, content.headers.get('content-length'));
}
