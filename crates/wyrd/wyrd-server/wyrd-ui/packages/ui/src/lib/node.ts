/**
 * The Node executor: runs each read through the `wyrd-ai` SDK as the client's
 * principal or forwarded browser session. Server-only; the client holds the credential.
 */
import { Bifrost, Cards, GithubConnection, WyrdError, verify, type WyrdClient } from 'wyrd-ai';
import { wyrdProblem, type CardRead, type Executor, type Problem, type WireRequest, type WireResult } from './contract.js';

/** A `/v1` response that refused the read, carrying its problem. */
class Refused extends Error {
  constructor(readonly problem: Problem) {
    super(problem.code);
  }
}

/** Project an SDK failure or a refused response onto a stable problem; anything else is rethrown. */
function problem(error: unknown): Problem {
  if (error instanceof Refused) return error.problem;
  if (error instanceof WyrdError) return { code: error.code, title: error.title, status: error.status, detail: error.detail };
  throw error;
}

/** Share one in-flight or successful connection; a failed one is dropped so the next read connects again. */
function retained<T>(connect: () => Promise<T>): () => Promise<T> {
  let handle: Promise<T> | undefined;
  return () =>
    (handle ??= connect().catch((error) => {
      handle = undefined;
      throw error;
    }));
}

/** The stable problem a refused `/v1` response carries, or an upstream failure when it carries none. */
async function refusal(response: Response): Promise<Problem> {
  const body = (await response.json().catch(() => null)) as Partial<Problem> | null;
  if (typeof body?.code === 'string') return { code: body.code, title: body.title ?? response.statusText, status: response.status, detail: body.detail };
  return wyrdProblem('upstream', `The server answered ${response.status}`);
}

/**
 * One tenant product call as the executor's principal: method, path relative
 * to the principal's `/v1/tenants/{tenantKey}` mount (such as `/cards`) and
 * optional JSON body.
 */
export type V1Call = (method: 'GET' | 'POST', path: string, body?: unknown) => Promise<Response>;

/**
 * The mount-relative part of a server-minted `/v1/tenants/{tenantKey}/…`
 * download URL, read as the same principal; `undefined` for a storage URL,
 * which carries its own grant.
 */
export const mountedPath = (url: string): string | undefined => /^\/v1\/tenants\/[^/?#]+(\/.*)$/.exec(url)?.[1];

/** A tenant route key, as the server mints it. */
const TENANT_KEY = /^[a-z0-9][a-z0-9_-]{0,62}$/;

/**
 * `client`'s own tenant product calls under `/v1/tenants/{tenant}`. A host
 * that knows the tenant passes it and no discovery runs; otherwise the key is
 * read once from `GET /auth/tenant`, concurrent first calls share that one
 * read, and a refused, malformed or failed read is discarded, so the next
 * call asks again.
 */
export function clientCall(client: WyrdClient, tenant?: string): V1Call {
  const mounted = (key: unknown) => {
    if (typeof key !== 'string' || !TENANT_KEY.test(key)) throw new Refused(wyrdProblem('upstream', 'The server named no valid tenant route key'));
    return `${client.serverUrl}/v1/tenants/${key}`;
  };
  const discover = async () => {
    const response = await client.httpAuth(`${client.serverUrl}/auth/tenant`);
    if (!response.ok) throw new Refused(await refusal(response));
    return mounted(((await response.json().catch(() => null)) as { tenant?: unknown } | null)?.tenant);
  };
  let mount: Promise<string> | undefined = tenant === undefined ? undefined : Promise.resolve(mounted(tenant));
  return async (method, path, body) => {
    mount ??= discover().catch((cause: unknown) => {
      mount = undefined;
      throw cause;
    });
    return client.httpAuth(`${await mount}${path}`, body === undefined ? { method } : { method, headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
  };
}

/** `call`'s JSON answer, or its refusal as a stable problem. */
async function answered(call: Promise<Response>): Promise<unknown> {
  const response = await call;
  if (!response.ok) throw new Refused(await refusal(response));
  return response.json();
}

/** `query`'s set fields as URL search params; nested values are not query fields. */
function search(query: object): URLSearchParams {
  return new URLSearchParams(Object.entries(query).flatMap(([key, value]) => (value == null ? [] : [[key, String(value)]])));
}

/**
 * Build an executor over one SDK client.
 *
 * `api` calls one tenant product path as the same principal, for the reads the SDK has
 * no method for or whose SDK values (such as 64-bit integers as `bigint`)
 * cannot cross a JSON boundary. A host whose client forwards a browser
 * session passes its session's own call; absent, the client's authenticated
 * fetch is used.
 */
export function nodeExecutor(client: WyrdClient, api: V1Call = clientCall(client)): Executor {
  const get = (path: string) => api('GET', path);
  const cards = retained(() => Cards.connect({ client }));
  const bifrost = retained(() => Bifrost.connect({ client }));
  const github = retained(() => GithubConnection.connect({ client }));
  const execution = (id: string) => verify.Execution.connect(id, { client });

  async function read(request: WireRequest, signal?: AbortSignal): Promise<unknown> {
    switch (request.op) {
      case 'cards.get_by_ref': {
        // The exact read's response, whose registration time the SDK's Card envelope drops.
        const { kind, name, version, uid } = request.card_ref;
        const response = await get(`/cards/by-ref?${new URLSearchParams({ kind, name, version })}`);
        if (!response.ok) throw new Refused(await refusal(response));
        const read = (await response.json()) as CardRead;
        if (uid && read.card.metadata.uid !== uid) throw new Refused(wyrdProblem('notFound', `${kind}/${name}@${version} is not the Card ${uid}`));
        return read;
      }
      case 'cards.list': {
        const { op: _, ...query } = request;
        return (await cards()).list(query, { signal });
      }
      case 'cards.list_artifacts':
        return (await cards()).listArtifacts(request.card_ref);
      case 'bifrost.query': {
        // Cancelled while the query starts, the SDK closes its request and throws.
        const stream = await (await bifrost()).stream(request.sql, request.params ?? [], { deadlineMs: request.deadline_ms, profile: request.profile, rowLimit: request.row_limit, signal });
        const abort = () => void stream.return();
        // Cancelled as the stream arrived: close it before reading anything.
        if (signal?.aborted) abort();
        signal?.throwIfAborted();
        signal?.addEventListener('abort', abort, { once: true });
        try {
          const result = await stream.collect({ maxRows: request.max_rows, maxBytes: request.max_bytes });
          // Rows that arrive after cancellation are never a result.
          signal?.throwIfAborted();
          return result;
        } finally {
          signal?.removeEventListener('abort', abort);
        }
      }
      case 'bifrost.query_profile':
        return (await bifrost()).profile(request.request_id);
      case 'bifrost.list_tables': {
        const { op: _, ...query } = request;
        return { tables: (await (await bifrost()).listTables(query)).map(({ namespace, name, status }) => ({ namespace, name, status })) };
      }
      case 'bifrost.describe_table': {
        // The SDK widens the version to a bigint; the wire keeps the JSON-safe decimal string.
        const { table_version, ...table } = await (await bifrost()).describeTable(request.namespace, request.name);
        return { ...table, table_version: String(table_version) };
      }
      case 'bifrost.validate_predicate':
        return { expression: await (await bifrost()).validatePredicate(request.namespace, request.name, request.expression) };
      case 'verification.get_execution':
        return (await execution(request.execution_id)).status();
      case 'github.get_connection':
        return (await github()).get();
      case 'cards.get_by_uid': {
        const response = await get(`/cards/by-uid/${request.kind}/${encodeURIComponent(request.card_uid)}`);
        if (!response.ok) throw new Refused(await refusal(response));
        return ((await response.json()) as { card: unknown }).card;
      }
      case 'cards.inventory':
        return (await cards()).inventory();
      case 'cards.lookup': {
        const { op: _, ...lookup } = request;
        return (await cards()).lookup(lookup);
      }
      case 'cards.related': {
        const { op: _, ...related } = request;
        return (await cards()).related(related);
      }
      case 'cards.repositories': {
        const { op: _, ...query } = request;
        return (await cards()).repositories(query);
      }
      case 'verification.get_execution_details':
        return (await execution(request.execution_id)).details();
      case 'verification.get_finding_feedback': {
        const { op: _, execution_id, ...query } = request;
        return answered(get(`/verification/executions/${encodeURIComponent(execution_id)}/feedback?${search(query)}`));
      }
      case 'experiments.search_runs': {
        const { op: _, ...query } = request;
        return answered(api('POST', '/experiments/runs/search', query));
      }
      case 'experiments.get_run':
        return answered(get(`/experiments/runs/${encodeURIComponent(request.run_id)}`));
      case 'experiments.metric_history': {
        const { op: _, run_id, name, ...query } = request;
        return answered(get(`/experiments/runs/${encodeURIComponent(run_id)}/metrics/${encodeURIComponent(name)}?${search(query)}`));
      }
      case 'experiments.run_files': {
        const { op: _, run_id, ...query } = request;
        return answered(get(`/experiments/runs/${encodeURIComponent(run_id)}/files?${search(query)}`));
      }
      case 'cards.preview_file': {
        const { op: _, ...preview } = request;
        return answered(api('POST', '/cards/preview', preview));
      }
      case 'verification.list_invocations':
        return (await execution(request.execution_id)).invocations({ cursor: request.cursor, limit: request.limit });
      case 'verification.list_publications':
        return (await execution(request.execution_id)).publications({ cursor: request.cursor, limit: request.limit });
      case 'verification.get_publication':
        return (await execution(request.execution_id)).publication(request.step_id, request.name, {
          attempt: request.attempt,
          item_index: request.item_index,
          iteration_index: request.iteration_index,
          path: request.path
        });
      case 'verification.read_publication_text': {
        const { op: _, execution_id, step_id, name, max_bytes, ...selector } = request;
        const { plan } = await (await execution(execution_id)).download(step_id, name, selector);
        // A server-relative plan is read as this principal; a storage URL carries its own grant.
        const mounted = mountedPath(plan.get_url);
        const response = mounted === undefined ? await fetch(plan.get_url, { signal }) : await get(mounted);
        if (!response.ok) throw new Refused(await refusal(response));
        // ponytail: the whole body is buffered; loaders ask only for files within the preview bound. Stream and stop at max_bytes if that changes.
        const bytes = new Uint8Array(await response.arrayBuffer());
        const truncated = bytes.length > max_bytes;
        try {
          const text = new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, max_bytes), { stream: truncated });
          return { text: text.includes('\0') ? null : text, truncated };
        } catch {
          return { text: null, truncated };
        }
      }
    }
  }

  return {
    async run(requests, signal) {
      return Promise.all(
        requests.map(async (request) => {
          signal?.throwIfAborted();
          try {
            return { ok: true, value: await read(request, signal) } as WireResult;
          } catch (error) {
            signal?.throwIfAborted();
            return { ok: false, problem: problem(error) } as WireResult;
          }
        })
      ) as never;
    }
  };
}
