/**
 * Resource route behind the execution page. Writes (cancel, approval
 * decisions, finding feedback) and the publication download relay the
 * existing `/v1` operation as the tenant's browser session. Reads the page
 * fetches on demand (one publication, one node's own evidence, one finding's
 * feedback) answer as plain parts, so a refusal is a value the page shows
 * beside the control and never a thrown response.
 */
import type { ActionFunctionArgs, LoaderFunctionArgs } from 'react-router';
import type { CardTypes } from 'wyrd-ai';
import { failed, type Executor, type Problem, type PublicationText } from 'wyrd-ai-ui/contract';
import type { DriftContext, Part, SessionMembers } from 'wyrd-ai-ui/execution';
import { loadPanel, type VerificationExecutionProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { z } from 'zod';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { problem, relayAnswer, upstreamProblem } from '$lib/server/problem';
import { MEDIA_MAX, TEXT_MAX, inlineTypeOf, isInlineType, previewOf } from '~/lib/artifacts';
import { createCookieJar } from '~/server/cookies';

/** One publication's body or manifest, and the text of the file asked for when the preview policy allows reading it. */
export interface PublicationRead {
  readonly publication: Part<CardTypes.Publication>;
  readonly text?: Part<PublicationText>;
}

/** What one selected node reads beyond the execution itself: an input's accepted value or session members, or a drift requirement's history. */
export interface NodeRead {
  readonly inputs?: Part<unknown>;
  readonly drift?: Part<DriftContext>;
  readonly members?: SessionMembers;
  readonly problem?: Problem;
}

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

const whole = (value: string | null) => (value !== null && /^\d+$/.test(value) ? Number(value) : undefined);

/**
 * One publication of one producer attempt. A JSON publication is its value; a
 * file or directory is its manifest plus the text of the one file asked for
 * (`path`, else a file publication's only file) when {@link previewOf} allows
 * reading it. Nothing larger than the text bound is ever read here.
 */
async function readPublication(executor: Executor, execution_id: string, query: URLSearchParams, signal: AbortSignal): Promise<PublicationRead> {
  const attempt = whole(query.get('attempt'));
  if (attempt === undefined) return { publication: failed(problem('validation')) };
  const [item_index, iteration_index] = [whole(query.get('item')), whole(query.get('iteration'))];
  const selector = { execution_id, step_id: query.get('step') ?? '', name: query.get('name') ?? '', attempt, ...(item_index === undefined ? {} : { item_index }), ...(iteration_index === undefined ? {} : { iteration_index }) };
  const [read] = await executor.run([{ op: 'verification.get_publication', ...selector }], signal);
  if (!read.ok) return { publication: failed(read.problem) };
  const publication = { state: 'populated', data: read.value } as const;
  if (read.value.kind === 'json') return { publication };
  const files = read.value.manifest.files;
  const path = query.get('path');
  const file = path === null ? (files.length === 1 ? files[0] : undefined) : files.find((each) => each.path === path);
  if (!file || previewOf(file.path, file.size_bytes).kind !== 'text') return { publication };
  const [text] = await executor.run([{ op: 'verification.read_publication_text', ...selector, ...(read.value.kind === 'directory' ? { path: file.path } : {}), max_bytes: TEXT_MAX }], signal);
  return { publication, text: text.ok ? { state: 'populated', data: text.value } : failed(text.problem) };
}

/** What `node` reads beyond the execution: the shared loader's own selection reads, nothing recomputed here. */
async function readNode(executor: Executor, executionId: string, query: URLSearchParams, signal: AbortSignal): Promise<NodeRead> {
  const members = whole(query.get('members'));
  const loaded = await loadPanel('VerificationExecution', { executionId, node: query.get('node') ?? '', ...(members ? { members } : {}) }, { executor, signal });
  if ('code' in loaded) return { problem: loaded as Problem };
  const result = (loaded as VerificationExecutionProps).result;
  if (result.state === 'denied' || result.state === 'error') return { problem: result.problem };
  if (result.state !== 'populated') return {};
  const { inputs, drift, members: page } = result.data;
  return { ...(inputs && { inputs }), ...(drift && { drift }), ...(page && { members: page }) };
}

/** The first {@link TEXT_MAX} bytes of `content` as UTF-8 text; `text` is null when they are not UTF-8. The rest of the body is never read. */
async function boundedText(content: Response): Promise<PublicationText> {
  const reader = content.body?.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  while (reader && size <= TEXT_MAX) {
    const { done, value } = await reader.read();
    if (done) break;
    chunks.push(value);
    size += value.length;
  }
  const truncated = size > TEXT_MAX;
  if (truncated) void reader?.cancel();
  try {
    // A cut may split a character; streaming mode drops that partial tail instead of refusing the whole text.
    return { text: new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks).subarray(0, TEXT_MAX), { stream: truncated }), truncated };
  } catch {
    return { text: null, truncated };
  }
}

/**
 * Retained bytes as a response the browser must not sniff: an attachment,
 * unless `inline` names the image or PDF type they are served as alone.
 * `file` names the download; without it the link's own `download` name applies.
 */
function serve(content: Response, inline: string | undefined, file?: string): Response {
  return new Response(content.body, {
    headers: {
      'content-type': inline ?? 'application/octet-stream',
      'content-disposition': `${inline ? 'inline' : 'attachment'}${file ? `; filename*=UTF-8''${encodeURIComponent(file)}` : ''}`,
      'x-content-type-options': 'nosniff',
      // Retained bytes never change, so one preview is one fetch; an image renders with no access to this origin.
      ...(inline ? { 'cache-control': 'private, max-age=3600' } : {}),
      ...(inline?.startsWith('image/') ? { 'content-security-policy': "default-src 'none'; sandbox" } : {}),
      ...(content.headers.has('content-length') ? { 'content-length': content.headers.get('content-length') as string } : {}),
    },
  });
}

/**
 * `GET publication | node | feedback`: one on-demand read as a plain part.
 * `GET download`: one retained publication file. A server-relative plan is
 * streamed through this session and a storage URL is followed by the browser.
 * Bytes leave as an attachment the browser must not sniff or render, except
 * `inline=1` for an image or PDF, which is served as that type alone.
 * `GET input-download | input-text` (`slot`): one execution input file, as
 * the same guarded bytes or as its first 256 KiB of UTF-8 text. The type is
 * the one the server declares for the file, never one the caller names.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  if (params.approvalId) return refuse('notFound');
  const query = new URL(request.url).searchParams;
  const executionId = params.executionId ?? '';
  if (params.operation === 'publication' || params.operation === 'node' || params.operation === 'feedback') {
    const session = await sessionOf(params.tenantKey ?? '', request);
    if (!session) return params.operation === 'publication' ? ({ publication: failed(problem('unauthenticated')) } satisfies PublicationRead) : params.operation === 'node' ? ({ problem: problem('unauthenticated') } satisfies NodeRead) : failed(problem('unauthenticated'));
    const executor = nodeExecutor(session.client(), (path) => session.api('GET', path));
    if (params.operation === 'publication') return readPublication(executor, executionId, query, request.signal);
    if (params.operation === 'node') return readNode(executor, executionId, query, request.signal);
    const item = whole(query.get('item'));
    const cursor = query.get('cursor');
    const [read] = await executor.run(
      [{ op: 'verification.get_finding_feedback', execution_id: executionId, step: query.get('step') ?? '', finding: query.get('finding') ?? '', ...(item === undefined ? {} : { item }), ...(cursor ? { cursor } : {}) }],
      request.signal,
    );
    return (read.ok ? { state: 'populated', data: read.value } : failed(read.problem)) satisfies Part<CardTypes.FindingFeedbackPage>;
  }
  if (params.operation === 'input-download' || params.operation === 'input-text') {
    const text = params.operation === 'input-text';
    const session = await sessionOf(params.tenantKey ?? '', request);
    if (!session) return text ? (failed(problem('unauthenticated')) satisfies Part<PublicationText>) : refuse('unauthenticated');
    const content = await session.api('GET', `/verification/executions/${encodeURIComponent(executionId)}/inputs/${encodeURIComponent(query.get('slot') ?? '')}/download`, undefined, request.signal);
    if (text) return (content.ok ? { state: 'populated', data: await boundedText(content) } : failed(await upstreamProblem(content))) satisfies Part<PublicationText>;
    if (!content.ok) return relay(content);
    const type = content.headers.get('content-type')?.split(';')[0].trim() ?? '';
    const inline = query.get('inline') === '1' && isInlineType(type) && Number(content.headers.get('content-length') ?? 0) <= MEDIA_MAX;
    return serve(content, inline ? type : undefined);
  }
  if (params.operation !== 'download') return refuse('notFound');
  const session = await sessionOf(params.tenantKey ?? '', request);
  if (!session) return refuse('unauthenticated');
  const selector = new URLSearchParams();
  for (const [from, to] of [['attempt', 'attempt'], ['item', 'item_index'], ['iteration', 'iteration_index'], ['path', 'path']] as const) {
    const value = query.get(from);
    if (value !== null) selector.set(to, value);
  }
  const publication = `/verification/executions/${encodeURIComponent(executionId)}/publications/${encodeURIComponent(query.get('step') ?? '')}/${encodeURIComponent(query.get('name') ?? '')}`;
  const planned = await session.api('POST', `${publication}/download?${selector}`);
  if (!planned.ok) return relay(planned);
  const { plan } = (await planned.json()) as { plan: { get_url: string } };
  if (!plan.get_url.startsWith('/v1/')) return new Response(null, { status: 303, headers: { location: plan.get_url } });
  const content = await session.api('GET', plan.get_url.slice('/v1'.length));
  if (!content.ok) return relay(content);
  const file = (query.get('path') ?? query.get('name') ?? 'download').split('/').pop() as string;
  const inline = query.get('inline') === '1' ? inlineTypeOf(file) : undefined;
  return serve(content, inline, file);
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
