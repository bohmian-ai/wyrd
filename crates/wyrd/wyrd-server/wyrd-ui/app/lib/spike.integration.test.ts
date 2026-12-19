/**
 * Worker-backed journeys on a running `mise run dev:full`: its wyrd-server on
 * 127.0.0.1:8080 with verification workers, its local GitHub App serving pull
 * request #1, and its MockServer on 127.0.0.1:1080. This file never starts
 * that stack. It starts the production BFF behind the board's recording proxy
 * to that server, maps Chromium's `127.0.0.1:3000` (the printed UI origin) to
 * it, and signs in through the development User form. Setup runs a temporary
 * Python fixture over the public SDK with the stack's development credential.
 *
 * Skipped unless `WYRD_UI_INTEGRATION=1`; run one title at a time on a fresh stack:
 *
 *     WYRD_UI_INTEGRATION=1 mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/spike.integration.test.ts -t '^running approval publication and cursor$'
 */
import { spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { request as forward } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { Browser, BrowserContext, Page, Request } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { executionsById } from 'wyrd-ai-ui/schemas';
import { browserContext, kind, launch, type Bff, type RecordingProxy, type Upstream } from './board-test-support';

const live = process.env.WYRD_UI_INTEGRATION === '1';
const SERVER = 'http://127.0.0.1:8080';
const ORIGIN = 'http://127.0.0.1:3000';
const MOCKSERVER = 'http://127.0.0.1:1080';
const TENANT = 'dev';
/** The dev tenant's product routes, under the server's tenant mount. */
const V1 = `/v1/tenants/${TENANT}`;
const REPOSITORY = 'wyrd-example-py';
/** Readiness waits: workers, the local GitHub App and Bifrost settle on their own time. */
const READY = 300_000;
const timeout = 2 * READY + 120_000;
const ROOT = fileURLToPath(new URL('../../../../../../', import.meta.url));
const PYTHON = 'target/dev/wyrd-example-py-venv/bin/python';

/** Poll `read` until its assertion passes, for longer than a navigation that discovers routes first takes. */
const eventually = <T>(read: () => T | Promise<T>, options?: { timeout?: number }) => expect.poll(read, { timeout: 30_000, interval: 200, ...options });
/** Poll a worker-backed readiness condition, outside any counted interval. */
const ready = <T>(read: () => T | Promise<T>) => expect.poll(read, { timeout: READY, interval: 1_000 });

let proxy: RecordingProxy;
let bff: Bff;
let chrome: Browser;
let fixtureDir: string;

/**
 * The setup and read fixture over the public SDK. `setup` declares the given
 * Verifier files, the next Repository revision bound to exactly those on
 * `pull_request`, checks the selected version and bound UIDs, then reviews
 * local pull request #1 under a fresh key. The other commands are independent
 * server reads of one execution; `viewer` creates a tenant-wide viewer User.
 */
const FIXTURE = String.raw`
import json
import sys
import tempfile
from pathlib import Path

from wyrd.cards import Cards
from wyrd.client import WyrdClient
from wyrd.github import GithubConnection
from wyrd.verify import Execution

REPOSITORY = "bohmian-ai/wyrd-example-py"


def setup(spec):
    github = GithubConnection()
    view = github.get()
    entry = next(e for e in view["repositories"] if e["full_name"].lower() == REPOSITORY)
    cards = Cards()
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        for name, text in spec["files"].items():
            (folder / name).write_text(text)
        verifiers = [cards.get(cards.declare_from_path(folder / name).root).card_ref for name in spec["verifiers"]]
        card = {
            "apiVersion": "wyrd/v1",
            "kind": "Repository",
            "metadata": {"name": "wyrd-example-py"},
            "spec": {
                "host": view["host"],
                "repository_id": entry["repository_id"],
                "verified_by": [
                    {"verifier": {"kind": "Verifier", "name": v.name, "version": v.version}, "runs_on": {"kind": "pull_request"}}
                    for v in verifiers
                ],
            },
        }
        (folder / "repository.yaml").write_text(json.dumps(card))
        root = cards.declare_from_path(folder / "repository.yaml").root
    declared = cards.get(root)
    selection = (declared.status or {}).get("repository") or {}
    uids = {(v.name, v.version): v.uid for v in verifiers}
    bound = sorted(
        (b["verifier"].get("name"), b["verifier"].get("version"), b["verifier"].get("uid", uids.get((b["verifier"].get("name"), b["verifier"].get("version")))))
        for b in declared.spec.get("verified_by", [])
        if b.get("runs_on") == {"kind": "pull_request"}
    )
    expected = sorted((v.name, v.version, v.uid) for v in verifiers)
    if selection.get("selected") is not True or selection.get("selected_version") != root.version or bound != expected:
        raise RuntimeError(f"{root} is not selected with exactly the declared Verifiers: {selection} {bound}")
    answer = github.review_pull_request(
        host=view["host"], repository_id=str(entry["repository_id"]), number=1, idempotency_key=spec["idempotency_key"]
    )
    return {
        "host": view["host"],
        "repository_id": str(entry["repository_id"]),
        "repository_version": root.version,
        "generation": answer["generation"],
        "executions": answer["executions"],
        "verifiers": [{"kind": "Verifier", "name": v.name, "version": v.version, "uid": v.uid} for v in verifiers],
    }


def viewer(username, password):
    import urllib.request
    import uuid

    client = WyrdClient()
    body = {"username": username, "password": password, "assignments": [{"role": "viewer", "scope": "all"}]}
    request = urllib.request.Request(
        f"{client.server_url}/v1/tenants/${TENANT}/principals/users",
        data=json.dumps(body).encode(),
        method="POST",
        headers={"content-type": "application/json", "x-wyrd-access-token": f"Bearer {client.access_token()}", "idempotency-key": str(uuid.uuid4())},
    )
    with urllib.request.urlopen(request) as reply:
        return json.load(reply)


command, *arguments = sys.argv[1:]
if command == "setup":
    out = setup(json.load(sys.stdin))
elif command == "viewer":
    out = viewer(arguments[0], arguments[1])
elif command == "status":
    out = Execution.connect(arguments[0]).status()
elif command == "invocations":
    out = Execution.connect(arguments[0]).invocations(int(arguments[1]), arguments[2] if len(arguments) > 2 else None)
elif command == "publications":
    out = Execution.connect(arguments[0]).publications(200)
elif command == "publication":
    out = Execution.connect(arguments[0]).publication(json.loads(arguments[1]), arguments[2])
else:
    raise SystemExit(f"unknown command {command}")
print(json.dumps(out, default=str))
`;

/** Run the SDK fixture's `command` from the repository root under mise; its last stdout line is the JSON answer. */
function python<T>(command: string, args: readonly string[] = [], input?: unknown): Promise<T> {
  return new Promise((resolve, reject) => {
    const child = spawn('mise', ['exec', '--', PYTHON, join(fixtureDir, 'fixture.py'), command, ...args], { cwd: ROOT, stdio: ['pipe', 'pipe', 'inherit'] });
    const chunks: Buffer[] = [];
    child.stdout.on('data', (chunk: Buffer) => chunks.push(chunk));
    child.once('error', reject);
    child.once('exit', (code) => {
      const lines = Buffer.concat(chunks).toString().trim().split('\n');
      if (code !== 0) return reject(new Error(`the SDK fixture's ${command} exited with ${code}`));
      resolve(JSON.parse(lines.at(-1) ?? 'null') as T);
    });
    child.stdin.end(input === undefined ? '' : JSON.stringify(input));
  });
}

type Producer = { step_id: string; item_index?: number | null; iteration_index?: number | null; attempt: number };
type Approval = { approval_id: string; step_id: string; status: string; reason: string | null; actor_id: string | null };
type Status = { execution_id: string; status: string; result?: { outcome: { verdict: string } }; approvals?: Approval[] };
type Invocation = { producer: Producer; state: string };
type Page_<T> = { items: T[]; next_cursor: string | null };
type Publication = { name: string; kind: string; producer: Producer; manifest?: { files: { path: string; sha256: string; size_bytes: number }[] } };
type Setup = { host: string; repository_id: string; repository_version: string; generation: string; executions: string[]; verifiers: { kind: 'Verifier'; name: string; version: string; uid: string }[] };

const status = (id: string) => python<Status>('status', [id]);
const invocations = (id: string, limit: number, cursor?: string) => python<Page_<Invocation>>('invocations', [id, String(limit), ...(cursor ? [cursor] : [])]);
const publications = (id: string) => python<Page_<Publication>>('publications', [id]);
const TERMINAL = ['completed', 'cancelled', 'timed_out', 'errored'];

beforeAll(async () => {
  if (!live) return;
  fixtureDir = await mkdtemp(join(tmpdir(), 'wyrd-spike-'));
  await writeFile(join(fixtureDir, 'fixture.py'), FIXTURE);
  ({ proxy, bff, chrome } = await launch({ server: SERVER, origin: ORIGIN }));
}, 120_000);

afterAll(async () => {
  await chrome?.close();
  bff?.stop();
  proxy?.server.close();
  if (fixtureDir) await rm(fixtureDir, { recursive: true, force: true });
});

/** A page signed in to the dev tenant as its development User, recording BFF data requests; `idle` waits for half a second with nothing in flight. */
type Session = { context: BrowserContext; page: Page; requests: string[]; idle: () => Promise<void> };

async function signedIn(username = 'development', password = 'development-local'): Promise<Session> {
  const context = await chrome.newContext(browserContext);
  const page = await context.newPage();
  page.setDefaultTimeout(30_000);
  await page.goto(`${ORIGIN}/t/${TENANT}/login`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password').fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  await page.waitForURL((url) => url.pathname === `/t/${TENANT}`);
  const requests: string[] = [];
  const flying = new Set<Request>();
  let last = Date.now();
  context.on('request', (request) => {
    if (request.isNavigationRequest()) for (const each of flying) if (each.frame() === request.frame()) flying.delete(each);
    const url = new URL(request.url());
    if (!url.pathname.startsWith('/__manifest') && !url.pathname.startsWith('/assets/')) flying.add(request);
    last = Date.now();
    if (url.origin === ORIGIN && (url.pathname.endsWith('.data') || url.pathname.endsWith('/support'))) requests.push(url.pathname + url.search);
  });
  const done = (request: Request) => {
    flying.delete(request);
    last = Date.now();
  };
  context.on('requestfinished', done);
  context.on('requestfailed', done);
  const idle = () =>
    expect
      .poll(() => (Date.now() - last >= 500 ? [...flying].map((request) => request.url()) : ['busy']), { timeout: 30_000, interval: 100 })
      .toEqual([])
      .then(() => undefined);
  return { context, page, requests, idle };
}

/** POST `body` to the BFF at `path` with `context`'s cookies from the public origin. */
async function post(context: BrowserContext, path: string, body: string) {
  const cookie = (await context.cookies(ORIGIN)).map(({ name, value }) => `${name}=${value}`).join('; ');
  return new Promise<{ status: number; text: string }>((resolve, reject) => {
    const sent = forward(`${bff.url}${path}`, { method: 'POST', headers: { host: new URL(ORIGIN).host, origin: ORIGIN, cookie, 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) } }, (reply) => {
      const chunks: Buffer[] = [];
      reply.on('data', (chunk: Buffer) => chunks.push(chunk));
      reply.on('end', () => resolve({ status: reply.statusCode ?? 0, text: Buffer.concat(chunks).toString() }));
    });
    sent.on('error', reject);
    sent.end(body);
  });
}

/** Run `sql` with `params` through the Query workbench's authorized run operation, outside any counted interval: its rows by column name. */
async function rows(context: BrowserContext, sql: string, params: readonly unknown[] = []) {
  const { status: code, text } = await post(context, `/t/${TENANT}/query/api/run`, JSON.stringify({ sql, params: JSON.stringify(params), limit: '1000' }));
  expect(code, text).toBe(200);
  const { result } = JSON.parse(text) as { result: { columns: { name: string }[]; rows: unknown[][] } };
  return result.rows.map((row) => Object.fromEntries(result.columns.map((column, index) => [column.name, row[index]])));
}

const since = (mark: number) => proxy.seen.slice(mark);
const calls = (entries: readonly Upstream[]) => entries.map((entry) => `${entry.method} ${entry.path}`);
const where = (producer: Producer) => [producer.item_index == null ? '' : `item ${producer.item_index}`, producer.iteration_index == null ? '' : `iteration ${producer.iteration_index}`, `attempt ${producer.attempt}`].filter(Boolean).join(' · ');
const sha256 = (bytes: Buffer) => ({ hex: createHash('sha256').update(bytes).digest('hex'), base64: createHash('sha256').update(bytes).digest('base64') });

// ---------------------------------------------------------------------------
// MockServer: one marker-specific OpenAI chat expectation answered by a test callback.
// ---------------------------------------------------------------------------

type MockRequest = { headers?: Record<string, string[]> | { name: string; values: string[] }[]; body?: unknown };
type ChatRequest = { messages: { role: string; content?: unknown; tool_call_id?: string }[]; tools?: { function?: { name?: string } }[] };

const headerOf = (request: MockRequest, name: string) => {
  const headers = request.headers ?? {};
  const values = Array.isArray(headers) ? headers.find((each) => each.name.toLowerCase() === name.toLowerCase())?.values : Object.entries(headers).find(([key]) => key.toLowerCase() === name.toLowerCase())?.[1];
  return values?.[0];
};

const chatOf = (body: unknown): ChatRequest => {
  if (typeof body === 'string') return JSON.parse(body) as ChatRequest;
  const typed = body as { json?: unknown; string?: string };
  if (typed.json !== undefined) return (typeof typed.json === 'string' ? JSON.parse(typed.json) : typed.json) as ChatRequest;
  return JSON.parse(typed.string ?? '{}') as ChatRequest;
};

/**
 * Register a priority-100 expectation for chat requests whose user message
 * names `marker`, answered over MockServer's callback WebSocket by `answer`.
 * `clear` removes only this expectation and closes the socket.
 */
async function mockChat(marker: string, answer: (chat: ChatRequest) => Promise<unknown>) {
  const socket = new WebSocket(`${MOCKSERVER.replace(/^http/, 'ws')}/_mockserver_callback_websocket`);
  const clientId = await new Promise<string>((resolve, reject) => {
    socket.addEventListener('error', () => reject(new Error('the MockServer callback socket failed')));
    socket.addEventListener('message', (event) => {
      const message = JSON.parse(String(event.data)) as { type: string; value: string };
      if (message.type.endsWith('WebSocketClientIdDTO')) return resolve((JSON.parse(message.value) as { clientId: string }).clientId);
      if (!message.type.endsWith('HttpRequest')) return;
      const request = JSON.parse(message.value) as MockRequest;
      void answer(chatOf(request.body)).then((body) => {
        const headers: Record<string, string[]> = { 'content-type': ['application/json'] };
        const correlation = headerOf(request, 'WebSocketCorrelationId');
        if (correlation) headers.WebSocketCorrelationId = [correlation];
        socket.send(JSON.stringify({ type: 'org.mockserver.model.HttpResponse', value: JSON.stringify({ statusCode: 200, headers, body: JSON.stringify(body) }) }));
      });
    });
  });
  const id = `spike-${marker}`;
  const expectation = {
    id,
    priority: 100,
    httpRequest: {
      method: 'POST',
      path: '/v1/chat/completions',
      body: { type: 'JSON', json: { model: 'gpt-4o', messages: [{ role: 'user', content: `\${json-unit.regex}(?s).*${marker}.*` }] }, matchType: 'ONLY_MATCHING_FIELDS' },
    },
    httpResponseObjectCallback: { clientId },
  };
  const put = await fetch(`${MOCKSERVER}/mockserver/expectation`, { method: 'PUT', body: JSON.stringify([expectation]) });
  expect(put.status, await put.text()).toBe(201);
  return {
    clear: async () => {
      await fetch(`${MOCKSERVER}/mockserver/clear?type=EXPECTATIONS`, { method: 'PUT', body: JSON.stringify({ id }) });
      socket.close();
    },
  };
}

/** One chat completion in the installed fixtures' envelope: a final text, or tool calls. */
function completion(content: string | null, calls: { id: string; name: string; arguments: unknown }[] = []) {
  return {
    id: 'chatcmpl-spike',
    object: 'chat.completion',
    created: 1,
    model: 'gpt-4o',
    choices: [
      {
        index: 0,
        finish_reason: calls.length ? 'tool_calls' : 'stop',
        message: { role: 'assistant', content, ...(calls.length ? { tool_calls: calls.map((call) => ({ id: call.id, type: 'function', function: { name: call.name, arguments: JSON.stringify(call.arguments) } })) } : {}) },
      },
    ],
    usage: { prompt_tokens: 5, completion_tokens: 3, total_tokens: 8 },
  };
}

/** A tool call as the request's tool list offers it: Wyrd's one `wyrd_tool` envelope, else the named function itself. */
function toolCall(chat: ChatRequest, id: string, tool: string, args: unknown) {
  const offered = (chat.tools ?? []).map((each) => each.function?.name ?? '');
  if (offered.includes('wyrd_tool')) return { id, name: 'wyrd_tool', arguments: { tool, arguments: args } };
  return { id, name: offered.find((name) => name.replace(/[^a-z]/gi, '') === tool.replace(/[^a-z]/gi, '')) ?? tool, arguments: args };
}

// ---------------------------------------------------------------------------
// Verifier and Agent YAML.
// ---------------------------------------------------------------------------

const APPROVED = `    - id: approved
      statement: A person approved the change
      check: {kind: assert, path: steps.signoff.output.status, operator: equals, expected: approved}
`;

const drafter = (name: string, marker: string) => `apiVersion: wyrd/v1
kind: Agent
metadata:
  name: ${name}
  version: 1.0.0
spec:
  execution_route: {kind: wyrd_gateway, deployment: openai}
  tool_names: [fs.write, publish]
  prompt:
    provider: openai
    model: gpt-4o
    messages:
      - role: user
        content: |
          ${marker}
          {{pr}}
`;

const signedDraft = (name: string, agentFile: string) => `apiVersion: wyrd/v1
kind: Verifier
metadata:
  name: ${name}
  version: 1.0.0
spec:
  description: The pull request changes source, an Agent drafts a report, and a person signs off.
  steps:
    - id: pr
      action: {kind: extract, extractor: pull_request}
    - id: signoff
      action: {kind: approval, message: Ship this change?}
    - id: draft
      depends_on: [pr]
      action:
        kind: agent
        agent: ./${agentFile}
        inputs: {pr: steps.pr.output.pr}
  requirements:
    - id: changes
      statement: The reviewed change touches a file
      check: {kind: assert, path: steps.pr.output.changes.files, operator: is_non_empty}
${APPROVED}`;

const signoffOnly = (name: string) => `apiVersion: wyrd/v1
kind: Verifier
metadata:
  name: ${name}
  version: 1.0.0
spec:
  description: A person signs off.
  steps:
    - id: signoff
      action: {kind: approval, message: Ship this change?}
  requirements:
${APPROVED}`;

// ---------------------------------------------------------------------------
// FIND-TASK-001-1
// ---------------------------------------------------------------------------

test.skipIf(!live)('running approval publication and cursor', async () => {
  const tag = randomUUID().slice(0, 8);
  const marker = `SPIKE-DRAFT-${tag}`;
  const name = `spike-run-${tag}`;
  const reason = `spike approval ${tag}`;
  const report = Buffer.from('spike-report', 'utf8');
  const ids = { write: `call_${tag}_write`, publish: `call_${tag}_publish` };
  let arrive!: () => void;
  let release!: () => void;
  const arrived = new Promise<void>((resolve) => (arrive = resolve));
  const released = new Promise<void>((resolve) => (release = resolve));
  // Sequenced by the tool results the request carries, so a retried request gets the same answer by its tool call IDs.
  const mock = await mockChat(marker, async (chat) => {
    const answered = new Set(chat.messages.filter((message) => message.role === 'tool').map((message) => message.tool_call_id));
    if (!answered.has(ids.write)) {
      arrive();
      await released;
      return completion(null, [toolCall(chat, ids.write, 'fs.write', { path: '/work/report.md', content: report.toString('utf8') })]);
    }
    if (!answered.has(ids.publish)) return completion(null, [toolCall(chat, ids.publish, 'publish', { name: 'report', path: '/work/report.md' })]);
    return completion('{}');
  });
  const session = await signedIn();
  const { page, context } = session;
  try {
    const setup = await python<Setup>('setup', [], { files: { [`${name}-drafter.yaml`]: drafter(`${name}-drafter`, marker), [`${name}.yaml`]: signedDraft(name, `${name}-drafter.yaml`) }, verifiers: [`${name}.yaml`], idempotency_key: `spike-run-${tag}` });
    console.info(`spike run: repository ${setup.repository_id}@${setup.host} version ${setup.repository_version}, generation ${setup.generation}, executions ${setup.executions.join(', ')}, verifiers ${setup.verifiers.map((each) => `${each.name}@${each.version}#${each.uid}`).join(', ')}`);
    expect(setup.executions).toHaveLength(1);
    const [execution] = setup.executions;
    const base = `/t/${TENANT}/verify/executions/${execution}`;

    // Draft's first model call is held, so the execution is running with signoff pending.
    let timer: ReturnType<typeof setTimeout> | undefined;
    await Promise.race([arrived, new Promise((_, reject) => (timer = setTimeout(() => reject(new Error('draft never called the model')), READY)))]).finally(() => clearTimeout(timer));
    await ready(async () => {
      const now = await status(execution);
      return [now.status, now.approvals?.filter((each) => each.step_id === 'signoff').map((each) => each.status)];
    }).toEqual(['running', ['pending']]);
    const occurrence = (await status(execution)).approvals!.find((each) => each.step_id === 'signoff')!;

    await page.goto(`${ORIGIN}${base}`, { waitUntil: 'load' });
    await eventually(() => page.getByRole('region', { name: 'Execution', exact: true }).innerText()).toContain('running');
    const list = page.getByRole('tablist', { name: 'Pipeline view' }).getByRole('tab', { name: 'List' });
    if (await list.count()) await list.click();
    await page.getByRole('listbox', { name: 'Pipeline nodes' }).getByRole('option', { name: /^signoff\b/ }).click();
    const approval = page.locator(`[data-approval="${occurrence.approval_id}"]`);
    await eventually(() => approval.count()).toBe(1);
    expect(await page.locator('[data-approval]').evaluateAll((all) => all.map((each) => each.getAttribute('data-approval')))).toEqual([occurrence.approval_id]);
    expect(await approval.locator('[data-approval-status]').innerText()).toContain('pending');

    // Release draft; wait for its real retained report, then approve once with a unique reason.
    release();
    await ready(async () => (await publications(execution)).items.map((each) => each.name)).toContain('report');
    await session.idle();

    // A tenant viewer's decision on the same occurrence is refused upstream and changes nothing.
    const viewerName = `spike-viewer-${tag}`;
    const viewerPassword = `spike-viewer-${randomUUID()}`;
    await python('viewer', [viewerName, viewerPassword]);
    const viewer = await signedIn(viewerName, viewerPassword);
    let mark = proxy.seen.length;
    try {
      const refused = await post(viewer.context, `${base}/approvals/${encodeURIComponent(occurrence.approval_id)}`, JSON.stringify({ decision: 'approved', reason }));
      expect(refused.status, refused.text).toBe(403);
      const tried = since(mark).filter((entry) => entry.method === 'POST' && entry.path.includes('/approvals/'));
      expect(tried.map((entry) => [entry.path, entry.status])).toEqual([[`${V1}/verification/executions/${execution}/approvals/${occurrence.approval_id}`, 403]]);
    } finally {
      await viewer.context.close();
    }
    const untouched = (await status(execution)).approvals!.filter((each) => each.approval_id === occurrence.approval_id);
    expect(untouched.map((each) => [each.status, each.reason, each.actor_id])).toEqual([['pending', null, null]]);

    mark = proxy.seen.length;
    await approval.getByLabel('Reason (optional)').fill(reason);
    await approval.getByRole('button', { name: 'Approve' }).click();
    await ready(async () => (await status(execution)).approvals?.find((each) => each.approval_id === occurrence.approval_id)?.status).toBe('approved');
    await session.idle();
    const decisions = calls(since(mark)).filter((call) => call.startsWith('POST ') && call.includes('/approvals/'));
    expect(decisions).toEqual([`POST ${V1}/verification/executions/${execution}/approvals/${occurrence.approval_id}`]);
    await page.reload({ waitUntil: 'load' });
    await session.idle();
    expect(new URL(page.url()).pathname).toBe(base);
    const decided = (await status(execution)).approvals!.filter((each) => each.approval_id === occurrence.approval_id);
    expect(decided.map((each) => [each.status, each.reason])).toEqual([['approved', reason]]);
    await eventually(() => page.locator(`[data-approval="${occurrence.approval_id}"]`).innerText()).toContain(reason);
    expect(await page.locator(`[data-approval="${occurrence.approval_id}"] [data-approval-status]`).innerText()).toContain('approved');

    // Artifacts & Outputs: follow report to its producer, which names the actual publication's exact attempt.
    const [published] = (await publications(execution)).items.filter((each) => each.name === 'report');
    await page.getByRole('tab', { name: /^Artifacts & Outputs/ }).click();
    const artifact = page.locator('[data-artifact="report"]').first();
    await eventually(() => artifact.count()).toBe(1);
    await artifact.getByRole('button', { name: 'Producer step →' }).click();
    await eventually(() => new URL(page.url()).searchParams.get('output')).toBe('report');
    const producerUrl = new URL(page.url());
    expect(producerUrl.pathname).toBe(base);
    expect(Object.fromEntries(['node', 'item', 'iteration', 'attempt', 'output'].map((key) => [key, producerUrl.searchParams.get(key)]))).toEqual({
      node: `step:${published.producer.step_id}`,
      item: published.producer.item_index == null ? null : String(published.producer.item_index),
      iteration: published.producer.iteration_index == null ? null : String(published.producer.iteration_index),
      attempt: String(published.producer.attempt),
      output: 'report',
    });
    expect(published.producer.step_id).toBe('draft');

    // Reload that URL and download through the real file link: the exact UTF-8 bytes and their digest.
    await page.reload({ waitUntil: 'load' });
    await session.idle();
    const file = page.locator('[data-file]').first();
    await eventually(() => file.count()).toBe(1);
    const [download] = await Promise.all([page.waitForEvent('download'), file.getByRole('link', { name: 'Download' }).click()]);
    const bytes = await readFile((await download.path())!);
    expect(bytes.equals(report)).toBe(true);
    const digest = sha256(bytes);
    const manifest = await python<Publication>('publication', [execution, JSON.stringify(published.producer), 'report']);
    expect(manifest.manifest?.files.map((each) => [each.size_bytes, [digest.hex, digest.base64].includes(each.sha256)])).toEqual([[report.length, true]]);
    expect([digest.hex, digest.base64]).toContain(await file.locator('.filecard-head span[title]').last().getAttribute('title'));

    // Continuation only: the BFF asks for 200 invocations, every page of this execution is forwarded at 1.
    const invocationsPath = new RegExp(`^${V1}/verification/executions/${execution}/invocations\\?`);
    proxy.rewrite = (path) => (invocationsPath.test(path) ? path.replace(/([?&])limit=200(?=&|$)/, '$1limit=1') : path);
    try {
      const firstPage = await invocations(execution, 1);
      expect(firstPage.next_cursor).toBeTruthy();
      const [first] = firstPage.items;
      const firstNode = `${first.state === 'requirement' ? 'req' : 'step'}:${first.producer.step_id}`;
      const declaration = (step: string) => page.getByRole('tablist', { name: `Step ${step}`, exact: true }).getByRole('tab', { name: 'Declaration' });
      const row = (step: string, producer: Producer) => page.getByRole('region', { name: `Invocations of ${step}`, exact: true }).locator(`tr[data-producer="${where(producer)}"]`);
      mark = proxy.seen.length;
      await page.goto(`${ORIGIN}${base}?node=${encodeURIComponent(firstNode)}`, { waitUntil: 'load' });
      await session.idle();
      await declaration(first.producer.step_id).click();
      await eventually(() => row(first.producer.step_id, first.producer).count()).toBe(1);
      const narrowed = since(mark).filter((entry) => invocationsPath.test(entry.path));
      expect(narrowed.length).toBeGreaterThan(0);
      for (const entry of narrowed) {
        expect(new URLSearchParams(entry.path.split('?')[1]).get('limit')).toBe('200');
        expect(new URLSearchParams(entry.forwarded!.split('?')[1]).get('limit')).toBe('1');
      }
      const original = page.url();

      await page.getByRole('button', { name: 'Next page of recorded progress' }).click();
      await eventually(() => new URL(page.url()).searchParams.get('invocations')).toBeTruthy();
      const cursor = new URL(page.url()).searchParams.get('invocations')!;
      expect(cursor).toBe(firstPage.next_cursor);
      await session.idle();
      const paged = page.url();
      expect(since(mark).some((entry) => invocationsPath.test(entry.path) && new URLSearchParams(entry.forwarded!.split('?')[1]).get('cursor') === cursor)).toBe(true);
      const [next] = (await invocations(execution, 1, cursor)).items;
      expect(next).toBeTruthy();
      await page.getByRole('listbox', { name: 'Pipeline nodes' }).getByRole('option', { name: new RegExp(`^${next.producer.step_id}\\b`) }).click();
      await declaration(next.producer.step_id).click();
      await eventually(() => row(next.producer.step_id, next.producer).count()).toBe(1);
      expect(new URL(page.url()).searchParams.get('invocations')).toBe(cursor);

      await page.goBack();
      await page.goBack();
      await eventually(() => page.url()).toBe(paged);
      mark = proxy.seen.length;
      await page.goBack();
      await eventually(() => page.url()).toBe(original);
      await eventually(() => row(first.producer.step_id, first.producer).count()).toBe(1);
      await session.idle();
      const restored = since(mark).filter((entry) => invocationsPath.test(entry.path));
      expect(restored).toHaveLength(1);
      expect(new URLSearchParams(restored[0].forwarded!.split('?')[1]).has('cursor')).toBe(false);
      expect(page.url()).toBe(original);
    } finally {
      proxy.rewrite = undefined;
    }

    // Normal budget: one page of 200 forwarded as asked, holding every invocation, so no continuation is offered.
    mark = proxy.seen.length;
    await page.goto(`${ORIGIN}${base}?node=step:draft`, { waitUntil: 'load' });
    await session.idle();
    const normal = since(mark).filter((entry) => invocationsPath.test(entry.path));
    expect(normal).toHaveLength(1);
    expect(normal[0].forwarded).toBeUndefined();
    expect(new URLSearchParams(normal[0].path.split('?')[1]).get('limit')).toBe('200');
    expect(await page.getByRole('button', { name: 'Next page of recorded progress' }).count()).toBe(0);
  } finally {
    release();
    proxy.rewrite = undefined;
    proxy.releaseAll();
    await mock.clear();
    await context.close();
  }
}, timeout);

// ---------------------------------------------------------------------------
// FIND-TASK-001-2
// ---------------------------------------------------------------------------

/** Whether `entry` is the pull request's review history query. */
const isHistory = (entry: Upstream) => entry.path.startsWith(`${V1}/query`) && (entry.sql ?? '').startsWith('SELECT generation, observed_at, head_sha, title, full_name, admission_cause FROM bifrost.github.pull_request_reviews');

test.skipIf(!live)('latest and pinned member cursors', async () => {
  const names = Array.from({ length: 51 }, (_, index) => `review-page-${String(index + 1).padStart(2, '0')}`);
  const session = await signedIn();
  const { page, context, requests } = session;
  try {
    const setup = await python<Setup>('setup', [], { files: Object.fromEntries(names.map((name) => [`${name}.yaml`, signoffOnly(name)])), verifiers: names.map((name) => `${name}.yaml`), idempotency_key: `spike-page-${randomUUID()}` });
    console.info(`spike paging: repository ${setup.repository_id}@${setup.host} version ${setup.repository_version}, generation ${setup.generation}, ${setup.executions.length} executions`);
    expect(new Set(setup.executions).size).toBe(51);
    expect(setup.verifiers.map((each) => each.name).sort()).toEqual(names);
    const all = new Set(setup.executions);
    const placeholders = setup.executions.map((_, index) => `$${index + 1}`).join(', ');
    await ready(async () => (await rows(context, `SELECT DISTINCT execution_id FROM bifrost.verification.execution_inputs WHERE execution_id IN (${placeholders})`, setup.executions)).length).toBe(51);
    await ready(async () =>
      (await rows(context,
        'SELECT DISTINCT execution_id FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND generation = $4',
        [setup.host, setup.repository_id, 1, setup.generation],
      )).length
    ).toBe(51);

    const pull = `/t/${TENANT}/repositories/${REPOSITORY}/pulls/1?host=${encodeURIComponent(setup.host)}&repository_id=${encodeURIComponent(setup.repository_id)}`;
    const reviews = page.getByRole('navigation', { name: 'Reviews of #1' });
    const members = page.getByRole('region', { name: /^Members of review / });
    const shown = () => members.locator('tbody tr td:first-child a[title]').evaluateAll((links) => links.map((link) => link.getAttribute('title') ?? ''));
    const childReads = (from: number) => requests.slice(from).filter((path) => /\/pulls\/1\.data\?/.test(path)).map((path) => new URLSearchParams(path.split('?')[1]));

    for (const pinned of [false, true]) {
      const url = pinned ? `${pull}&set=${encodeURIComponent(setup.generation)}` : pull;
      await page.goto(`${ORIGIN}${url}`, { waitUntil: 'load' });
      await session.idle();
      expect(await reviews.getByRole('link').first().locator('span[title]').first().getAttribute('title')).toBe(setup.generation);
      await eventually(() => shown().then((ids) => ids.length)).toBe(50);
      const first = await shown();
      expect(new Set(first).size).toBe(50);
      for (const id of first) expect(all.has(id)).toBe(true);
      const expectedSet = pinned ? setup.generation : null;
      expect(new URL(page.url()).searchParams.get('set')).toBe(expectedSet);

      // The cursor is the last shown row's [Verifier name, version, UID, execution ID].
      const lastRow = members.locator('tbody tr').nth(49);
      const lastName = (await lastRow.innerText()).match(/review-page-\d{2}/)?.[0];
      const lastVerifier = setup.verifiers.find((each) => each.name === lastName)!;
      expect(lastVerifier).toBeTruthy();

      let mark = proxy.seen.length;
      let from = requests.length;
      await page.getByRole('link', { name: 'More members' }).click();
      await eventually(shown).toEqual([...all].filter((id) => !first.includes(id)));
      await session.idle();
      expect(since(mark).filter(isHistory)).toEqual([]);
      expect(new URL(page.url()).searchParams.get('set')).toBe(expectedSet);
      const more = childReads(from);
      expect(more).toHaveLength(1);
      expect(more[0].get('set')).toBe(setup.generation);
      expect(JSON.parse(more[0].get('members') ?? 'null')).toEqual([lastVerifier.name, lastVerifier.version, lastVerifier.uid, first[49]]);

      mark = proxy.seen.length;
      from = requests.length;
      await page.getByRole('link', { name: 'First members' }).click();
      await eventually(shown).toEqual(first);
      await session.idle();
      expect(since(mark).filter(isHistory)).toEqual([]);
      expect(new URL(page.url()).searchParams.get('set')).toBe(expectedSet);
      // The latest review reuses the document's first page; the pinned one reads exactly its first member batch.
      const firstAgain = childReads(from);
      if (!pinned) expect(firstAgain).toEqual([]);
      else {
        expect(firstAgain).toHaveLength(1);
        expect(firstAgain[0].get('set')).toBe(setup.generation);
        expect(firstAgain[0].get('members')).toBeNull();
      }
    }
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}, timeout);

// ---------------------------------------------------------------------------
// TASK-001 steps 3 and 5: dev:full's completed pull request, its feedback, and Verify's plans.
// ---------------------------------------------------------------------------

/** Answer rows as sorted JSON, for statements whose row order is not part of the answer. */
const unordered = (answer: Record<string, unknown>[]) => answer.map((row) => JSON.stringify(row)).sort();

/** The plan text of an EXPLAIN answer. */
const planOf = (answer: Record<string, unknown>[]) => answer.map((row) => Object.values(row).join(' ')).join('\n');

/** One plan type's operator lines from an EXPLAIN answer, top-down, each with its indentation depth. */
type PlanLine = { depth: number; text: string };
const planLines = (answer: Record<string, unknown>[], type: 'logical_plan' | 'physical_plan'): PlanLine[] =>
  answer
    .map((row) => Object.values(row).map(String))
    .filter(([kind]) => kind === type)
    .flatMap(([, plan]) => plan.split('\n'))
    .filter((line) => line.trim())
    .map((line) => ({ depth: line.search(/\S/), text: line.trim() }));

/** The predicate a Filter applies or a scan pushes down; empty for every other operator, so projections and sorts never match. */
const isScan = ({ text }: PlanLine) => /^(?:TableScan:|\w*(?:Scan|Source)\w*Exec:|ParquetExec:)/.test(text);
const predicateOf = (line: PlanLine) => {
  if (/^Filter(?:Exec)?:/.test(line.text)) return line.text;
  const pushed = /\b(?:full_filters|partial_filters|filters|predicate)\s*[:=]/.exec(line.text);
  return isScan(line) && pushed ? line.text.slice(pushed.index) : '';
};
const isAggregate = ({ text }: PlanLine) => /^Aggregate(?:Exec)?:/.test(text);
const isJoin = ({ text }: PlanLine) => /^(?:\w+ )*Join:|^\w*JoinExec:/.test(text);
/** Each windowed table's time column; the logical plan qualifies it by table, the physical plan names it with an `@index`. */
const TIME_BOUNDS = [
  { table: 'execution_inputs', column: 'recorded_at' },
  { table: 'execution_events', column: 'occurred_at' },
  { table: 'results', column: 'ended_at' },
] as const;
/** The window every plan applies: inputs on both sides, events and results from its start. */
const REQUIRED_BOUNDS = ['execution_inputs.recorded_at lower', 'execution_inputs.recorded_at upper', 'execution_events.occurred_at lower', 'results.ended_at lower'];
/**
 * The sides on which a predicate bounds `column`, in either operand order and with or without an `@index` suffix:
 * lower for `column >= x`, `column > x`, `x <= column` or `x < column`; upper for their mirror images. `<>` bounds neither.
 */
const sidesOf = (predicate: string, column: string) => {
  const name = `\\b${column.replace('.', '\\.')}(?:@\\d+)?\\b`;
  return {
    lower: new RegExp(`${name}\\s*>|<(?!>)=?\\s*[\\w.]*${name}`).test(predicate),
    upper: new RegExp(`${name}\\s*<(?!>)|(?<!<)>=?\\s*[\\w.]*${name}`).test(predicate),
  };
};
/** Every `table.column side` time bound some filter or scan predicate in a plan applies. */
const boundsIn = (lines: PlanLine[], type: 'logical_plan' | 'physical_plan') =>
  TIME_BOUNDS.flatMap(({ table, column }) => {
    const name = type === 'logical_plan' ? `${table}.${column}` : column;
    return (['lower', 'upper'] as const).filter((side) => lines.some((line) => sidesOf(predicateOf(line), name)[side])).map((side) => `${table}.${column} ${side}`);
  });
/** The required time bounds a plan does not apply; empty when the whole window is bounded. */
const missingBounds = (lines: PlanLine[], type: 'logical_plan' | 'physical_plan') => REQUIRED_BOUNDS.filter((bound) => !boundsIn(lines, type).includes(bound));
/** Scans whose pushed predicate has no lower time bound, so read from the start of history. */
const unboundedScans = (lines: PlanLine[]) => lines.filter((line) => isScan(line) && !TIME_BOUNDS.some(({ column }) => sidesOf(predicateOf(line), column).lower)).length;
/** The input window's lower bound as both plans print it, for stripping from a live plan. */
const INPUT_LOWER_BOUND = /[\w.]*\brecorded_at(?:@\d+)?\s*>=?\s*(?:TimestampMicrosecond\(\d+, (?:None|Some\("[^"]*"\))\)|\d+)/g;
/** A plan with every input lower bound replaced by `TRUE`, as if the query dropped `recorded_at >= from`. */
const withoutInputLowerBound = (lines: PlanLine[]) => lines.map((line) => ({ ...line, text: line.text.replace(INPUT_LOWER_BOUND, 'TRUE') }));

test('the time-bound check needs both input bounds and each lower bound, in either operand order', () => {
  const plan = (...texts: string[]) => texts.map((text, depth) => ({ depth, text }));
  const logical = (inputs: string) =>
    plan(
      `Filter: ${inputs}`,
      'TableScan: bifrost.verification.execution_events projection=[occurred_at], partial_filters=[bifrost.verification.execution_events.occurred_at >= TimestampMicrosecond(1, None)]',
      'Filter: TimestampMicrosecond(1, None) <= bifrost.verification.results.ended_at',
    );
  const physical = (inputs: string) =>
    plan(`DataSourceExec: file_groups={1 group}, file_type=vortex, predicate: ${inputs}`, 'FilterExec: occurred_at@6 > 1', 'DataSourceExec: file_groups={1 group}, predicate: 1 < ended_at@3');
  const both = 'bifrost.verification.execution_inputs.recorded_at >= TimestampMicrosecond(1, None) AND TimestampMicrosecond(2, None) > bifrost.verification.execution_inputs.recorded_at';
  expect(missingBounds(logical(both), 'logical_plan')).toEqual([]);
  expect(missingBounds(physical('1 <= recorded_at@5 AND recorded_at@5 <= 2'), 'physical_plan')).toEqual([]);
  expect(missingBounds(logical('bifrost.verification.execution_inputs.recorded_at < TimestampMicrosecond(2, None)'), 'logical_plan')).toEqual(['execution_inputs.recorded_at lower']);
  expect(missingBounds(physical('recorded_at@5 < 2'), 'physical_plan')).toEqual(['execution_inputs.recorded_at lower']);
  expect(missingBounds(physical('2 > recorded_at@5 AND recorded_at@5 <> 1'), 'physical_plan')).toEqual(['execution_inputs.recorded_at lower']);
  expect(missingBounds(physical('recorded_at@5 >= 1'), 'physical_plan')).toEqual(['execution_inputs.recorded_at upper']);
  expect(missingBounds(withoutInputLowerBound(logical(both)), 'logical_plan')).toEqual(['execution_inputs.recorded_at lower']);
  expect(missingBounds(plan('FilterExec: recorded_at@5 >= 1 AND recorded_at@5 < 2 AND occurred_at@6 < 3 AND 4 >= ended_at@3'), 'physical_plan')).toEqual([
    'execution_events.occurred_at lower',
    'results.ended_at lower',
  ]);
  expect(unboundedScans(physical('recorded_at@5 < 2'))).toBe(1);
  expect(unboundedScans(physical('recorded_at@5 >= 1 AND recorded_at@5 < 2'))).toBe(0);
});
/** Line `at`'s ancestors in an indented top-down plan tree. */
const ancestorsOf = (lines: PlanLine[], at: number) => {
  const found: PlanLine[] = [];
  let depth = lines[at].depth;
  for (let k = at - 1; k >= 0; k--) if (lines[k].depth < depth) (found.push(lines[k]), (depth = lines[k].depth));
  return found;
};
/** Line `at`'s descendants in an indented top-down plan tree. */
const descendantsOf = (lines: PlanLine[], at: number) => {
  const end = lines.findIndex((line, k) => k > at && line.depth <= lines[at].depth);
  return lines.slice(at + 1, end < 0 ? undefined : end);
};

test.skipIf(!live)('completed PR feedback and verify explain control', async () => {
  const session = await signedIn();
  const { page, context, requests } = session;
  const tag = randomUUID().slice(0, 8);
  const note = `spike feedback ${tag}`;
  const name = `spike-pr-review-${tag}`;
  try {
    // A fresh review of #1 by the two-finding pull request reviewer, its report step named `report`.
    const template = await readFile(join(ROOT, 'fixtures/cards/repository_declaration/pull-request-review.yaml'), 'utf8');
    const verifier = template.replace('name: pull-request-review\n', `name: ${name}\n`).replace('    - id: review\n', '    - id: report\n');
    expect(verifier).toContain(`name: ${name}\n`);
    expect(verifier).toContain('    - id: report\n');
    const setup = await python<Setup>('setup', [], { files: { [`${name}.yaml`]: verifier }, verifiers: [`${name}.yaml`], idempotency_key: `spike-pr-${tag}` });
    expect(setup.executions).toHaveLength(1);
    const { generation } = setup;
    const [execution] = setup.executions;
    await ready(async () => (await rows(context, 'SELECT DISTINCT execution_id FROM bifrost.github.pull_request_reviews WHERE generation = $1', [generation])).map((row) => String(row.execution_id))).toEqual([execution]);
    await ready(async () => TERMINAL.includes((await status(execution)).status)).toBe(true);
    const settled = await status(execution);
    expect(settled.status).toBe('completed');
    const verdict = settled.result?.outcome.verdict;
    expect(verdict).toBeTruthy();
    let resultId = '';
    await ready(async () => (resultId = String((await rows(context, `SELECT result_id FROM ${executionsById('$1')}`, [execution]))[0]?.result_id ?? ''))).toBeTruthy();
    console.info(`spike PR control: generation ${generation}, execution ${execution}, result ${resultId}, verdict ${verdict}`);

    // The real pull link: preview the member's report (one explicit report read, one details call), then close (nothing).
    await page.goto(`${ORIGIN}/t/${TENANT}/repositories/${REPOSITORY}/pulls/1?set=${encodeURIComponent(generation)}`, { waitUntil: 'load' });
    await session.idle();
    const members = page.getByRole('region', { name: /^Members of review / });
    const member = members.locator('tbody tr', { has: page.locator(`a[title="${execution}"]`) });
    await eventually(() => member.count()).toBe(1);
    let mark = proxy.seen.length;
    requests.length = 0;
    await member.getByRole('button', { name: 'Preview report' }).click();
    const drawer = page.getByRole('dialog', { name: 'Review report' });
    await eventually(() => drawer.locator('[data-finding]').count()).toBeGreaterThan(0);
    await session.idle();
    const openFinding = await drawer.locator("[data-finding][aria-current='true']").getAttribute('data-finding');
    expect(openFinding).toBeTruthy();
    expect(requests).toHaveLength(2);
    expect(requests.filter((path) => new RegExp(`^/t/${TENANT}/verify/executions/${execution}\\.data\\?.*\\bnode=report\\b`).test(path))).toHaveLength(1);
    const feedbackReads = requests.filter((path) => path.startsWith(`/t/${TENANT}/verify/executions/${execution}/feedback.data?`));
    expect(feedbackReads).toHaveLength(1);
    const feedbackQuery = new URLSearchParams(feedbackReads[0].split('?')[1]);
    expect(feedbackQuery.get('step')).toBe('report');
    expect(feedbackQuery.get('finding')).toBe(openFinding);
    expect(calls(since(mark)).filter((call) => call.startsWith(`GET ${V1}/verification/executions/${execution}/details`))).toHaveLength(1);
    expect(calls(since(mark)).filter((call) => call.startsWith(`GET ${V1}/verification/executions/${execution}/feedback`))).toHaveLength(1);
    expect(since(mark).filter((entry) => /\/(invocations|publications)\b/.test(entry.path))).toEqual([]);
    mark = proxy.seen.length;
    requests.length = 0;
    await drawer.getByRole('button', { name: 'Close' }).click();
    await eventually(() => drawer.count()).toBe(0);
    await session.idle();
    expect(requests).toEqual([]);
    expect(since(mark)).toEqual([]);

    // The execution page's report: one feedback read for the finding it opens on, one more per finding the reader
    // then selects, and no invocation or publication read; then save feedback once; it persists across reload.
    const feedbackFor = () => requests.filter((path) => path.startsWith(`/t/${TENANT}/verify/executions/${execution}/feedback.data?`)).map((path) => new URLSearchParams(path.split('?')[1]).get('finding'));
    const reportMark = proxy.seen.length;
    mark = reportMark;
    requests.length = 0;
    await member.getByRole('link', { name: 'Open review report' }).click();
    await eventually(() => new URL(page.url()).searchParams.get('node')).toBe('report');
    expect(new URL(page.url()).pathname).toBe(`/t/${TENANT}/verify/executions/${execution}`);
    await session.idle();
    expect(calls(since(mark)).filter((call) => call.startsWith(`GET ${V1}/verification/executions/${execution}/details`))).toHaveLength(1);
    const findings = page.getByRole('navigation', { name: 'Findings' });
    const opened = await findings.locator("[data-finding][aria-current='true']").getAttribute('data-finding');
    expect(opened).toBeTruthy();
    expect(feedbackFor()).toEqual([opened]);
    // Change to a finding other than the one the report opened on: exactly one more feedback read and nothing else.
    expect(await findings.locator('[data-finding]').count(), 'the report has a second finding to change to').toBeGreaterThanOrEqual(2);
    const finding = findings.locator("[data-finding]:not([aria-current='true'])").first();
    const findingId = (await finding.getAttribute('data-finding'))!;
    expect(findingId).not.toBe(opened);
    const selectMark = proxy.seen.length;
    const selectFrom = requests.length;
    await finding.click();
    await eventually(() => new URL(page.url()).searchParams.get('finding')).toBe(findingId);
    await eventually(() => findings.locator("[data-finding][aria-current='true']").getAttribute('data-finding')).toBe(findingId);
    await session.idle();
    const selectRequests = requests.slice(selectFrom);
    expect(selectRequests, 'changing finding reads only its feedback').toHaveLength(1);
    expect(new URLSearchParams(selectRequests[0].split('?')[1]).get('finding')).toBe(findingId);
    expect(selectRequests.filter((path) => path.startsWith(`/t/${TENANT}/verify/executions/${execution}.data`)), 'no second node read').toEqual([]);
    expect(feedbackFor()).toEqual([opened, findingId]);
    expect(calls(since(selectMark)).filter((call) => call.startsWith(`GET ${V1}/verification/executions/${execution}/feedback`))).toHaveLength(1);
    expect(calls(since(selectMark)).filter((call) => call.startsWith(`GET ${V1}/verification/executions/${execution}/details`))).toEqual([]);
    expect(since(selectMark).filter((entry) => /\/(invocations|publications)\b/.test(entry.path))).toEqual([]);
    expect(calls(since(reportMark)).filter((call) => call.startsWith(`GET ${V1}/verification/executions/${execution}/feedback`))).toHaveLength(2);
    expect(since(reportMark).filter((entry) => /\/(invocations|publications)\b/.test(entry.path))).toEqual([]);
    const form = page.locator('[data-feedback-form]');
    const change = page.getByRole('button', { name: 'Change feedback' });
    await eventually(() => form.or(change).count()).toBe(1);
    if (await change.isVisible()) await change.click();
    await eventually(() => form.count()).toBe(1);
    await form.locator('input[type="radio"]').first().check();
    await form.getByLabel('Note (optional)').fill(note);
    mark = proxy.seen.length;
    await form.getByRole('button', { name: 'Submit feedback' }).click();
    await eventually(() => page.locator('[data-feedback-saved] [data-feedback-note]').innerText()).toBe(note);
    await session.idle();
    expect(calls(since(mark)).filter((call) => call.startsWith('PUT ') && call.includes('/feedback'))).toEqual([expect.stringMatching(new RegExp(`^PUT ${V1}/verification/executions/${execution}/feedback`))]);
    await page.reload({ waitUntil: 'load' });
    await session.idle();
    expect(new URL(page.url()).searchParams.get('finding')).toBe(findingId);
    await eventually(() => page.locator('[data-feedback-saved] [data-feedback-note]').innerText()).toBe(note);
    console.info(`spike PR control: finding ${findingId} feedback saved and reloaded`);

    // Verify at a fixed range covering that execution: unfiltered, then filtered to its ID, then grouped.
    const [input] = await rows(context, 'SELECT recorded_at FROM bifrost.verification.execution_inputs WHERE execution_id = $1', [execution]);
    const window = `from=${new Date(Date.parse(String(input.recorded_at)) - 3_600_000).toISOString()}&to=${new Date(Date.now() + 300_000).toISOString()}`;
    const queries = (from: number) => since(from).filter((entry) => entry.path.startsWith(`${V1}/query`) && entry.status === 200);
    mark = proxy.seen.length;
    await page.goto(`${ORIGIN}/t/${TENANT}/verify?${window}&group=pull_request`, { waitUntil: 'load' });
    await session.idle();
    const unfilteredGrouped = queries(mark);
    mark = proxy.seen.length;
    await page.goto(`${ORIGIN}/t/${TENANT}/verify?${window}`, { waitUntil: 'load' });
    await session.idle();
    const unfiltered = queries(mark);
    const expression = `execution_id = '${execution}'`;
    mark = proxy.seen.length;
    await page.getByLabel('WHERE').fill(expression);
    await page.getByRole('button', { name: 'Apply', exact: true }).click();
    await eventually(() => new URL(page.url()).searchParams.get('where_sql')).toBe(expression);
    await eventually(() => page.locator('main tbody tr').count()).toBe(1);
    await session.idle();
    const filtered = queries(mark);
    expect(await page.locator('main tbody tr').first().innerText()).toContain(verdict!);
    mark = proxy.seen.length;
    await page.getByRole('group', { name: 'Group by' }).getByRole('button', { name: 'pull request', exact: true }).click();
    await eventually(() => new URL(page.url()).searchParams.get('group')).toBe('pull_request');
    await session.idle();
    const grouped = queries(mark).filter((entry) => !kind(entry).startsWith('facet:'));
    expect(grouped.filter((entry) => kind(entry) === 'list')).toHaveLength(1);
    // The pull request group, read independently of the board: this one pull request, holding exactly this one execution.
    const [pr] = await rows(
      context,
      "SELECT full_name, pr_number, repository_policy_ref['name'] || '#' || CAST(pr_number AS VARCHAR) AS heading, count(DISTINCT execution_id) AS members FROM bifrost.github.pull_request_reviews WHERE execution_id = $1 GROUP BY full_name, pr_number, repository_policy_ref['name']",
      [execution],
    );
    expect([pr.full_name, Number(pr.pr_number), Number(pr.members)]).toEqual(['bohmian-ai/wyrd-example-py', 1, 1]);
    // The board renders that truth: one pull request heading, its tally, and exactly its member rows beneath it.
    const board = page.locator('main tbody');
    await eventually(() => board.locator('th[colspan]').allInnerTexts()).toEqual([expect.stringContaining(String(pr.heading))]);
    const heading = board.locator('th[colspan]');
    expect(await heading.locator('strong').innerText(), 'rendered pull request heading').toBe(String(pr.heading));
    expect(await heading.locator('span.font-mono').innerText(), 'rendered group tally').toBe(`${Number(pr.members)} execution · ${Number(pr.members)} ${verdict}`);
    const memberRows = board.locator('tr:has(td)');
    expect(await memberRows.count(), 'rendered pull request membership').toBe(Number(pr.members));
    const memberRow = memberRows.first();
    expect(await memberRow.innerText()).toContain(verdict!);
    expect(await memberRow.innerText()).toContain(String(pr.heading));
    const titles = await memberRow.locator('span[title]').evaluateAll((spans) => spans.map((span) => span.getAttribute('title') ?? ''));
    expect(titles.map(Date.parse), 'the member row is this execution').toContain(Date.parse(String(input.recorded_at)));
    const plans = [...filtered.map((entry) => ({ label: kind(entry), entry })), ...grouped.map((entry) => ({ label: 'group', entry }))];
    expect(plans.map((each) => each.label).filter((label) => label === 'chart')).toHaveLength(2);
    expect(plans.map((each) => each.label)).toEqual(expect.arrayContaining(['list', 'facet:verdict', 'group']));
    for (const { entry } of plans) {
      expect(entry.sql).not.toContain(execution);
      expect(entry.params).toContain(execution);
    }

    // Replay each generated plan; then with a newer opposite-verdict copy of the selected result beside it.
    const opposite = verdict === 'passed' ? 'failed' : 'passed';
    const RESULTS = 'LEFT JOIN bifrost.verification.results r ON';
    const CHECKPOINT = "(i.origin = 'direct' OR r.result_id = s.result_id)";
    const decoy = `decoy-${randomUUID()}`;
    const withDecoy = (sql: string, params: readonly unknown[]) => {
      const at = params.length;
      const union = `LEFT JOIN (SELECT execution_id, result_id, verdict, started_at, ended_at, window_start, window_end FROM bifrost.verification.results UNION ALL SELECT execution_id, $${at + 1} AS result_id, $${at + 2} AS verdict, started_at, ended_at + INTERVAL '1 minute' AS ended_at, window_start, window_end FROM bifrost.verification.results WHERE result_id = $${at + 3}) r ON`;
      return { sql: sql.replaceAll(RESULTS, union), params: [...params, decoy, opposite, resultId] };
    };
    const candidates = withDecoy(`SELECT r.result_id, r.verdict FROM bifrost.verification.execution_inputs i ${RESULTS} r.execution_id = i.execution_id WHERE i.execution_id = $1`, [execution]);
    expect((await rows(context, candidates.sql, candidates.params)).map((row) => [row.result_id, row.verdict]).sort()).toEqual([[decoy, opposite], [resultId, verdict]].sort());
    for (const { label, entry } of plans) {
      expect(entry.sql!.includes(RESULTS), label).toBe(true);
      const answer = await rows(context, entry.sql!, entry.params ?? []);
      const replay = withDecoy(entry.sql!, entry.params ?? []);
      expect(unordered(await rows(context, replay.sql, replay.params)), `${label}: the unselected newer result never counts`).toEqual(unordered(answer));
      if (label === 'list') {
        expect(answer.map((row) => [row.execution_id, row.verdict])).toEqual([[execution, verdict]]);
        const unjoined = withDecoy(entry.sql!.replaceAll(CHECKPOINT, 'TRUE'), entry.params ?? []);
        expect(unordered(await rows(context, unjoined.sql, unjoined.params)), 'removing the checkpoint join admits the decoy').not.toEqual(unordered(answer));
      }
      if (label === 'facet:verdict') expect(answer.map((row) => [row.value, Number(Object.values(row)[1])])).toEqual([[verdict, 1]]);
      if (label === 'chart') expect(answer.reduce((sum, row) => sum + Number(row.executions ?? 0), 0)).toBe(1);
      if (label === 'group' && kind(entry) === 'list') expect(answer.map((row) => [row.execution_id, Number(row.pr_number)]), 'the pull request group holds exactly this execution').toEqual([[execution, Number(pr.pr_number)]]);
    }

    // EXPLAIN each filtered and grouped SELECT beside its unfiltered counterpart, outside every counted interval: every
    // scan is bounded, the selected checkpoint joins by result_id, and the expression is applied at a filter or scan.
    const planKey = (entry: Upstream) => {
      const label = kind(entry);
      if (label !== 'chart') return label;
      return entry.sql!.includes('AS place') ? 'chart:verifier' : 'chart:verdict';
    };
    const sorts = (plan: string) => (plan.match(/\b(?:Sort|SortExec|SortPreservingMergeExec):/g) ?? []).length;
    for (const { label, entry } of plans) {
      const baseline = label === 'group' ? unfilteredGrouped : unfiltered;
      const plain = baseline.find((each) => planKey(each) === planKey(entry));
      expect(plain, `${label} has an unfiltered counterpart`).toBeTruthy();
      const [narrow, wide] = await Promise.all([rows(context, `EXPLAIN ${entry.sql}`, entry.params ?? []), rows(context, `EXPLAIN ${plain!.sql}`, plain!.params ?? [])]);
      const [narrowPlan, widePlan] = [planOf(narrow), planOf(wide)];
      console.info(`spike EXPLAIN ${label} filtered:\n${narrowPlan}\nunfiltered:\n${widePlan}`);
      for (const type of ['logical_plan', 'physical_plan'] as const) {
        const [lines, wideLines] = [planLines(narrow, type), planLines(wide, type)];
        expect(lines.length, `${label} ${type}: EXPLAIN returned this plan`).toBeGreaterThan(0);
        const expressionAt = lines.flatMap((line, at) => (predicateOf(line).includes(execution) && /execution_id/.test(predicateOf(line)) ? [at] : []));
        const checkpoint = lines.filter((line) => (isJoin(line) || /^Filter(?:Exec)?:/.test(line.text)) && /result_id/.test(line.text));
        const summary = [
          `bounds: ${boundsIn(lines, type).join(', ')}; unfiltered ${boundsIn(wideLines, type).join(', ')}`,
          `expression: ${expressionAt.map((at) => lines[at].text).join(' | ')}`,
          `aggregates: ${lines.filter(isAggregate).map((line) => line.text).join(' | ')}`,
          `checkpoint: ${checkpoint.map((line) => line.text).join(' | ')}`,
          `unbounded scans: ${unboundedScans(lines)} filtered, ${unboundedScans(wideLines)} unfiltered`,
        ].join('\n');
        const why = (claim: string) => `${label} ${type}: ${claim}\n${summary}`;
        expect(missingBounds(lines, type), why('both input bounds and each event and result lower bound are filter or scan comparisons')).toEqual([]);
        expect(boundsIn(lines, type), why('bounds at least the unfiltered plan does')).toEqual(expect.arrayContaining(boundsIn(wideLines, type)));
        expect(unboundedScans(lines), why('no full-history scan beyond the unfiltered plan')).toBeLessThanOrEqual(unboundedScans(wideLines));
        const stripped = withoutInputLowerBound(lines);
        expect(missingBounds(stripped, type), why('this plan without only its input lower bound is rejected')).toEqual(['execution_inputs.recorded_at lower']);
        expect(unboundedScans(stripped), why('this plan without only its input lower bound reads input history')).toBeGreaterThan(unboundedScans(lines));
        expect(expressionAt.length, why('the expression is applied at a filter or scan')).toBeGreaterThan(0);
        for (const at of expressionAt) expect(descendantsOf(lines, at).filter(isAggregate), why('the expression is never applied above aggregation')).toEqual([]);
        if (lines.some(isAggregate)) expect(expressionAt.some((at) => ancestorsOf(lines, at).some(isAggregate)), why('the expression is pushed below aggregation')).toBe(true);
        expect(checkpoint.length, why('the selected checkpoint joins by result_id')).toBeGreaterThan(0);
      }
      expect(sorts(narrowPlan), `${label}: no added sort`).toBeLessThanOrEqual(sorts(widePlan));
    }
  } finally {
    proxy.releaseAll();
    await context.close();
  }
}, timeout);
