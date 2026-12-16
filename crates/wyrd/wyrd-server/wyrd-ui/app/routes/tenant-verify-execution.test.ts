import { beforeEach, expect, test, vi } from 'vitest';
import type { WireRequest, WireResult } from 'wyrd-ai-ui/contract';

/** Every read the page asked the server for, in order; a Bifrost query by what its SQL reads. */
const recorded: string[] = [];
/** What the server answers, by operation; a test replaces one part to refuse or empty it. */
let answers: Record<string, (request: WireRequest) => WireResult>;

vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ session: { client: () => ({}), api: async () => new Response() }, url: new URL(request.url) }),
}));
vi.mock('wyrd-ai-ui/node', () => ({
  nodeExecutor: () => ({
    run: async (requests: readonly WireRequest[]) =>
      requests.map((request) => {
        const name = request.op === 'bifrost.query' ? bifrostRead(request.sql) : request.op;
        recorded.push(request.op === 'verification.list_invocations' || request.op === 'verification.list_publications' ? `${name}${request.cursor ? `@${request.cursor}` : ''}` : name);
        return (answers[name] ?? answers[request.op])(request);
      }),
  }),
}));

const route = await import('./tenant-verify-execution');

const bifrostRead = (sql: string) =>
  sql.includes('to_json(inputs)') ? 'inputs' : sql.includes('binding_id, result_id') ? 'drift' : sql.includes('to_json(o.output') ? 'drift history' : sql.includes('pull_request_reviews') ? 'review' : sql.includes('SELECT execution_id, status, verdict') ? 'members' : sql.includes('verifier_card_uid') ? 'verifier uid' : sql;
const ok = (value: unknown): WireResult => ({ ok: true, value }) as WireResult;
const refused = (status: number, code: string): WireResult => ({ ok: false, problem: { code, title: `refused ${status}`, status } }) as WireResult;
const rows = (...values: unknown[][]) => ok({ columns: [], rows: values });

const ID = 'ex-1';
const verifier = { kind: 'Verifier', name: 'quality', version: '1.0.0', uid: 'uid-1' };
const cohort = Array.from({ length: 60 }, (_, index) => `member-${index}`);
/** The compact status the server returns for a completed direct execution: its result, no details. */
const completed = {
  execution_id: ID,
  status: 'completed',
  dispatches: [],
  group: { sources: { cohort: { execution_ids: cohort, reference: 'executions' } } },
  result: {
    execution_id: ID,
    verifier,
    outcome: {
      verdict: 'passed',
      requirements: [
        { id: 'accuracy', outcome: 'passed' },
        { id: 'tone', outcome: 'passed' },
        { id: 'shift', outcome: 'passed', detail: { drift: { features: {} } } },
      ],
    },
  },
};
const pull = { host: 'github.com', repository_id: 'r-1', number: 7, base: { sha: 'b' }, head: { sha: 'h' } };

beforeEach(() => {
  recorded.length = 0;
  answers = {
    'verification.get_execution': () => ok(completed),
    'cards.get_by_ref': () => ok({ card: { kind: 'Verifier', metadata: verifier, spec: { inputs: {}, steps: [] } } }),
    'verification.list_invocations': () => ok({ items: [], next_cursor: null }),
    'verification.list_publications': () => ok({ items: [], next_cursor: null }),
    'verification.get_execution_details': () => ok({ outcome: { verdict: 'passed', requirements: [], steps: [], evidence: {} }, review: null }),
    'verification.get_publication': () => ok({ kind: 'json', value: { text: 'spike-report' } }),
    inputs: () => rows([JSON.stringify({ prompt: { kind: 'json', value: 'hello' } })]),
    members: (request) => rows(...((request as unknown as { params: string[] }).params.map((id) => [id, 'completed', 'passed']))),
    drift: () => rows(['binding-1', 'result-1', null, null, '2026-12-01T00:00:00Z']),
    'drift history': () => rows(),
    review: () => rows(['policy', 'gen-1']),
  };
});

const page = (search: string, path = ID) => new URL(`http://ui.test/t/dev/verify/executions/${path}${search}`);

/** Load `search` as the browser would, returning the loader data and the reads it issued after the compact status. */
async function load(search: string) {
  recorded.length = 0;
  const data = await route.loader({ params: { tenantKey: 'dev', executionId: ID }, request: new Request(page(search)), context: {} } as never);
  return { data, reads: recorded.filter((name) => name !== 'verification.get_execution' && name !== 'cards.get_by_ref').sort() };
}

/** Whether moving from `from` to `to` reads again, after the page drew `from`'s data. */
async function rereads(from: string, to: string) {
  const { data } = await load(from);
  route.rememberExecution(data);
  return route.shouldRevalidate({ currentUrl: page(from), nextUrl: page(to), defaultShouldRevalidate: true } as never);
}

test('execution selections fetch their first missing part', async () => {
  // A compact open reads the status and the exact Verifier, nothing the reader did not ask for.
  const opened = await load('');
  expect(recorded).toEqual(['verification.get_execution', 'cards.get_by_ref']);
  expect(opened.data.result?.state).toBe('populated');

  // Step and outputs read the publication page; a step reads its attempts too.
  expect((await load('?node=step:draft')).reads).toEqual(['verification.list_invocations', 'verification.list_publications']);
  expect((await load('?node=outputs')).reads).toEqual(['verification.list_publications']);
  // A producer and output read that exact publication.
  expect((await load('?node=step:draft&attempt=1&output=report')).reads).toEqual(['verification.get_publication', 'verification.list_invocations', 'verification.list_publications']);
  // A selected group input reads its member page; a plain input its accepted value.
  expect((await load('?node=input:cohort&members=50')).reads).toEqual(['members']);
  expect((await load('?node=input:prompt')).reads).toEqual(['inputs']);
  // A drift requirement reads its history; explicit details read the evidence.
  expect((await load('?node=req:shift')).reads).toEqual(['drift', 'drift history']);
  expect((await load('?details=1')).reads).toEqual(['verification.get_execution_details']);
  // Cursors continue their own page.
  expect((await load('?node=step:draft&invocations=c2&publications=p2')).reads).toEqual(['verification.list_invocations@c2', 'verification.list_publications@p2']);
  // The finding and its feedback cursor are the report's own read, never the page's.
  expect((await load('?node=report&finding=f1&feedback=x')).reads).toEqual(['verification.get_execution_details']);

  // The first selection of each part reads it; nothing is read before it.
  for (const [from, to] of [
    ['', '?node=step:draft'],
    ['', '?node=input:cohort'],
    ['?node=input:cohort', '?node=input:cohort&members=50'],
    ['', '?node=input:prompt'],
    ['?node=input:prompt', '?node=input:other'],
    ['', '?node=req:shift'],
    ['', '?details=1'],
    ['?node=outputs', '?node=step:draft'],
    ['?node=step:draft', '?node=step:draft&attempt=1&output=report'],
    ['?node=step:draft', '?node=step:draft&invocations=c2'],
    ['?node=step:draft&invocations=c2', '?node=step:draft'],
    ['?node=outputs', '?node=outputs&publications=p2'],
    ['?node=req:shift', '?node=report'],
  ])
    expect(await rereads(from, to), `${from} → ${to}`).toBe(true);

  // A visual-only change, or a part already read, reads nothing again.
  for (const [from, to] of [
    ['', '?tab=requirements'],
    ['', '?node=req:accuracy'],
    ['?node=req:accuracy', '?node=req:tone'],
    ['?node=step:draft', '?node=step:review&attempt=1'],
    ['?node=step:draft', '?node=outputs'],
    ['?node=step:draft&attempt=1&output=report', '?node=step:draft&attempt=1&output=report&tab=pipeline&view=artifacts'],
    ['?node=report', '?node=report&finding=f1'],
    ['?node=report&finding=f1', '?node=report&finding=f2&feedback=x'],
    ['?details=1', '?details=1&node=req:tone'],
    ['', '?node=none'],
  ])
    expect(await rereads(from, to), `${from} → ${to}`).toBe(false);

  // Refresh, a write and another execution keep the router's default.
  expect(await rereads('?node=step:draft', '?node=step:draft')).toBe(true);
  route.rememberExecution((await load('')).data);
  expect(route.shouldRevalidate({ currentUrl: page(''), nextUrl: page('?tab=requirements'), formMethod: 'POST', defaultShouldRevalidate: true } as never)).toBe(true);
  expect(route.shouldRevalidate({ currentUrl: page(''), nextUrl: page('', 'ex-2'), defaultShouldRevalidate: true } as never)).toBe(true);

  // A refused part is attempted: shown as refused, and selecting around it reads it no more.
  answers['verification.get_execution_details'] = () => refused(403, 'WYRD_AUTH_403_FORBIDDEN');
  const denied = await load('?details=1');
  expect(denied.data.result?.state === 'populated' && denied.data.result.data.details?.state).toBe('denied');
  expect(await rereads('?details=1', '?details=1&tab=requirements')).toBe(false);

  // Without a readable definition the recorded progress names the steps.
  answers['cards.get_by_ref'] = () => refused(404, 'WYRD_CARDS_404_CARD_NOT_FOUND');
  expect((await load('')).reads).toEqual(['verification.list_invocations']);
});

test('a running execution reads its progress and a failed one opens its first failure', async () => {
  answers['verification.get_execution'] = () => ok({ execution_id: ID, status: 'running', dispatches: [] });
  answers['cards.get_by_uid'] = () => ok({ kind: 'Verifier', metadata: verifier, spec: { steps: [] } });
  answers['verifier uid'] = () => rows(['uid-1']);
  expect((await load('')).reads).toContain('verification.list_invocations');

  answers['verification.get_execution'] = () =>
    ok({ ...completed, result: { ...completed.result, outcome: { verdict: 'failed', requirements: [{ id: 'shift', outcome: 'failed', detail: { drift: { features: {} } } }] } } });
  // The first failed requirement is the selection, its evidence read in the same load.
  expect((await load('')).reads).toEqual(['drift', 'drift history']);
  // An explicit deselection opens nothing and reads nothing.
  expect((await load('?node=none')).reads).toEqual([]);
});

test('a pull request execution opens its report unless the link chose otherwise', async () => {
  answers['verification.get_execution'] = () => ok({ ...completed, pull_request: pull });
  const opened = await load('');
  expect(opened.reads).toEqual(['review', 'verification.get_execution_details']);
  expect(opened.data.input?.node).toBe('report');
  for (const search of ['?tab=pipeline', '?details=0', '?node=req:tone', '?node=report&details=0']) expect((await load(search)).reads, search).toEqual(['review']);
  expect(await rereads('?node=report&details=0', '?node=report')).toBe(true);
});

test('details=0 survives both codecs', async () => {
  const { readExecution, writeExecution } = await import('$lib/verify-host');
  const read = readExecution(ID, new URLSearchParams('details=0&node=step:a'));
  expect(read).toEqual({ executionId: ID, node: 'step:a', details: false });
  expect(writeExecution(read as never)).toBe('?node=step%3Aa&details=0');
  expect(readExecution(ID, new URLSearchParams('details=1')).details).toBe(true);
});

test('a link to the Artifacts tab reads the retained outputs at once', async () => {
  expect((await load('?tab=artifacts')).reads).toEqual(['verification.list_publications']);
  expect((await load('?tab=artifacts&node=step:draft')).reads).toEqual(['verification.list_invocations', 'verification.list_publications']);
  expect(await rereads('', '?tab=artifacts')).toBe(true);
  expect(await rereads('?node=outputs', '?tab=artifacts')).toBe(false);
});

test('Back to details=0 hides the details an earlier link read', async () => {
  const { executionShown } = await import('$lib/verify-host');
  const { data } = await load('?details=1');
  expect(await rereads('?details=1', '?details=0')).toBe(false);
  const read = data.result?.state === 'populated' ? data.result.data : undefined;
  expect(read?.details).toBeDefined();
  expect(executionShown(read!, false).details).toBeUndefined();
  expect(executionShown(read!, undefined)).toBe(read);
});
