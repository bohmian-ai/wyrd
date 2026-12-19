// Verifier building blocks, end to end: one `policy-review` Verifier runs
// every action kind (`extract`, `agent`, `code`) and every Run check kind
// (`assert`, `trace`, `agent`, `code`) over an answer, its refund policy PDF,
// and the trace that produced it; `document-formats` extracts each of the nine
// extractable formats into its locked output; `scored-review` returns custom
// Verdict data from plain, expanded, Agent, code, and step checks; `whole-trace`
// judges every span of a trace, whichever workload wrote it.
//
// The local upstream stands in for the model provider: the refund reader first
// calls `fs.extract` on its workspace copy of the policy and then answers a
// 100-dollar limit, the judge passes every answer with a citation unless the
// answer names a scripted case, and the `tool-review` investigator calls the
// Card, Bifrost, and code tools at once and then finishes, or on `NESTED` makes
// its Card and Bifrost calls from one `code.run` program; `evidence-reduction`
// reads twenty notes from one program per Agent. Scripted answer
// texts also fail the reader's provider, schema, and deadline and the code step
// and check; scoped and delegated principals exercise every tool grant.
// `handbook-desk`'s judges mount an uploaded Artifact's original and cite the
// line `fs.read` returned; `raw-pdf-desk`'s judge searches and reads a raw
// mounted PDF and cites the page it found.
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { context, trace, TraceFlags } from "@opentelemetry/api";
import { BasicTracerProvider, SimpleSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { expect, vi } from "vitest";
import { z } from "zod";

import {
  Bifrost,
  Cards,
  type CardTypes,
  type ExternalTool,
  Principals,
  type RequirementResult,
  type ToolId,
  type ToolSource,
  verify,
  type VerificationResult,
  type VerifierInputs,
  WyrdError,
  WyrdClient,
  WyrdState,
} from "wyrd-ai";
import { spanExporter } from "wyrd-ai/otel";

import { BENCHMARK, Heap, materialize, readout, timed } from "../profile/verification-driver.mjs";
import { judgeReply, toolCall, toolTurn } from "../support/assistant.js";
import type { ReceivedRequest, Reply } from "../support/http-receiver.js";
import { configureGateway } from "../support/local-development.js";
import {
  type DeclaredRef,
  declared,
  details,
  fixture,
  rooted,
  runtimeAccount,
  serverTest,
  tenantUrl,
  timeline,
} from "../support/server.js";

vi.setConfig({ testTimeout: 180_000 });

/** How long a test waits for a queued execution. */
const WAIT_MS = 90_000;

/** The judge's Verdict for an answer naming no scripted case: passed, citing the answer text. */
const FOLLOWS =
  '{"outcome":"passed","reason":"within the policy","citations":[{"slot":"answer","locator":{"json_pointer":"/text"}}]}';

/** The judge's Verdict for an answer containing `REFUSE-POLICY`: failed, citing the answer text. */
const BREAKS =
  '{"outcome":"failed","reason":"contradicts the policy","citations":[{"slot":"answer","locator":{"json_pointer":"/text"}}]}';

/** The judge's Verdict for an answer containing `UNCITED`: a pass with no citation, which counts as authored. */
const UNCITED = '{"outcome":"passed","reason":"trust me","citations":[]}';

/** The judge's Verdict for an answer containing `JUDGE-FOREIGN-CITE`: a pass citing a JSON pointer the answer does not have. */
const FOREIGN_CITE =
  '{"outcome":"passed","reason":"see the note","citations":[{"slot":"answer","locator":{"json_pointer":"/note"}}]}';

/** The reader's reply to an answer containing each scripted failure marker, ahead of its tool turn. */
const READER_FAILURES: ReadonlyArray<readonly [string, Reply]> = [
  ["PROVIDER-DOWN", { status: 500 }],
  ["OFF-SCHEMA", judgeReply('{"wrong":1}')],
  ["SLOW-READER", { ...judgeReply('{"max_refund":100}'), delayMs: 15_000 }],
];

/** The three built-ins the investigator calls, in call order. */
const TOOLS = ["cards.get", "bifrost.query", "code.run"] as const;

/** The only tools a hosted Agent with a selection offers its model, in order. */
const CONTROLS = ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"];

/** The stable code of a permission denial, carried by every denied tool call's error. */
const DENIED = "WYRD_PERMISSION_403_DENIED_RBAC";

/**
 * The stable code of a query the caller may make but whose table no grant
 * covers: Card read admits the query surface for managed verification rows,
 * and an ordinary telemetry table still needs its own query grant.
 */
const QUERY_FORBIDDEN = "WYRD_VALA_403_QUERY_FORBIDDEN";

/** The permissions every `tool-review` principal holds: run any Verifier and invoke the gateway its investigator calls the model through. */
const VERIFIES = ["verifier:run", "gateway:invoke"];

/** The investigator's one tool turn: one call of each of {@link TOOLS}, in order. */
const INVESTIGATION = [
  toolCall("call-card", TOOLS[0], {
    card_ref: { kind: "Service", name: "policy-desk", version: "1.0.0" },
  }),
  toolCall("call-query", TOOLS[1], {
    sql: "SELECT name FROM bifrost.traces.spans LIMIT 1",
    max_rows: 1,
  }),
  toolCall("call-code", TOOLS[2], { source: "6 * 7" }),
];

/**
 * The Python a `NESTED` investigation runs through `code.run`: it reads the
 * policy desk's Card, then queries Bifrost; a denied query is caught by its
 * catalog code and repaired with a second Card read. It prints `query
 * <allowed or code> repaired <whether the second read matched the first>`.
 */
const NESTED = readFileSync(fixture("cards/verifier_building_blocks/programs/nested-investigation.py"), "utf8");

/**
 * The Python a `CODE` `evidence-reduction` Agent runs through `code.run`: it
 * lists the notes, reads each one, and searches the note over the limit's
 * evidence, then prints only the hits, the match count, and their references.
 */
const REDUCE = readFileSync(fixture("cards/verifier_building_blocks/programs/reduce-notes.py"), "utf8");

/** The one `evidence-reduction` note over the refund limit. */
const OVER = "n07";

/** The `evidence-reduction` check's one citation: the pinned note over the limit. */
const NOTES_CITED = [{ slot: "notes", locator: { json_pointer: `/${OVER}` } }];

/**
 * Each `evidence-reduction` Agent's answer once `body` carries its program's
 * result: the step's hits, and the check's failed Verdict citing, by the
 * references the program printed, the note over the limit, with the same hits
 * as data.
 */
function reduced(marker: string, body: string): string {
  if (marker === "REDUCE-STEP") {
    return JSON.stringify({ hits: [OVER] });
  }
  const messages = (JSON.parse(body) as { messages: { role: string; content: string }[] }).messages;
  const ran = messages.find((message) => message.role === "tool");
  const printed = JSON.parse((JSON.parse(ran?.content ?? "{}") as { output: string }).output) as {
    hits: string[];
    references: string[];
  };
  return JSON.stringify({
    outcome: "failed",
    reason: "one note is over the limit",
    citations: printed.references.map((reference) => ({ reference, quote: null })),
    data: { hits: printed.hits },
  });
}

/** The `scored-judge`'s custom data for an answer naming no scripted case. */
const SCORED = { score: 0.9, category: "refund" };

/** The policy every review reads: the support desk's checked-in refund policy. */
const POLICY = resolve(import.meta.dirname, "../../../../../examples/support-desk/service/refund-policy.pdf");

/**
 * The local model upstream. The refund reader fails by the scripted failure
 * its answer names; otherwise its first turn calls `fs.extract` on the workspace
 * policy and its turn with the tool result answers the limit. The investigator
 * calls every tool at once and finishes once it holds their results; the judge
 * answers by the scripted case its claim names, and on `JUDGE-REPAIRED`
 * answers no Verdict until it is asked to correct its reply.
 */
function upstream(request: ReceivedRequest): Reply {
  if (request.path === "/mcp") {
    return mlflow(request);
  }
  const body = request.body;
  const toolResults = /"role"\s*:\s*"tool"/.test(body);
  if (body.includes("MLFLOW JUDGE")) {
    return toolResults
      ? judgeReply(UNCITED)
      : toolTurn([toolCall("search-0", "mlflow.search_runs", { experiment: "churn" })]);
  }
  if (body.includes("REFUND RULES")) {
    const failure = READER_FAILURES.find(([marker]) => body.includes(marker));
    if (failure !== undefined) {
      return failure[1];
    }
    if (toolResults) {
      return judgeReply('{"max_refund":100}');
    }
    return toolTurn([
      toolCall("call-read-policy", "fs.extract", { path: "/inputs/policy.pdf", output_path: "/work/policy.json" }),
    ]);
  }
  if (body.includes("HANDBOOK JUDGE")) {
    return toolResults ? judgeReply(handbookVerdict(body)) : toolTurn(READ_HANDBOOK);
  }
  if (body.includes("FS JUDGE")) {
    return rawPdfJudge(body);
  }
  if (body.includes("INVESTIGATE: NESTED")) {
    return toolResults ? judgeReply('{"done":true}') : toolTurn([toolCall("call-code", TOOLS[2], { source: NESTED })]);
  }
  const reduction = ["REDUCE-STEP", "REDUCE-CHECK"].find((marker) => body.includes(`${marker}: CODE`));
  if (reduction !== undefined) {
    return toolResults
      ? judgeReply(reduced(reduction, body))
      : toolTurn([toolCall("call-code", TOOLS[2], { source: REDUCE })]);
  }
  if (body.includes("INVESTIGATE")) {
    return toolResults ? judgeReply('{"done":true}') : toolTurn(INVESTIGATION);
  }
  if (body.includes("SCORE:")) {
    const data = body.includes("BAD-DATA")
      ? { score: "high", category: "refund" }
      : body.includes("HUGE-DATA")
        ? { score: 0.9, category: "x".repeat(70_000) }
        : SCORED;
    return judgeReply(
      JSON.stringify({
        outcome: "passed",
        reason: "scored",
        citations: ANSWER_TEXT.map((cited) => ({ ...cited, quote: null })),
        data,
      }),
    );
  }
  if (body.includes("Judge whether")) {
    // The built-in verdict format requires every citation to carry `quote`.
    return judgeReply(FOLLOWS.replace("}]}", ',"quote":null}]}'));
  }
  for (const [marker, verdict] of [
    ["REFUSE-POLICY", BREAKS],
    ["UNCITED", UNCITED],
    ["JUDGE-MALFORMED", "not a verdict"],
    ["JUDGE-REPAIRED", body.includes("was not accepted") ? FOLLOWS : "not a verdict"],
    ["JUDGE-FOREIGN-CITE", FOREIGN_CITE],
    ["Claim:", FOLLOWS],
  ] as const) {
    if (body.includes(marker)) {
      return judgeReply(verdict);
    }
  }
  return { status: 404 };
}

/** What the local `mlflow` MCP server returns from `search_runs`. */
const MLFLOW_RUNS = { cells: [["remote-mlflow-fixture", 0.91]] };

/**
 * The local `mlflow` MCP server at the upstream's `/mcp`: one tool,
 * `search_runs`, answered with {@link MLFLOW_RUNS}. It speaks the `initialize`
 * handshake only and refuses any other method as unknown, which is how a
 * client recognizes a server that predates `server/discover`; it offers no
 * event stream and accepts a notification with no answer.
 */
function mlflow(request: ReceivedRequest): Reply {
  if (request.method !== "POST") {
    return { status: 405 };
  }
  const call = JSON.parse(request.body) as { id?: number; method: string; params?: { protocolVersion?: string } };
  if (call.id === undefined) {
    return { status: 202 };
  }
  const results: Record<string, unknown> = {
    initialize: {
      protocolVersion: call.params?.protocolVersion,
      capabilities: { tools: {} },
      serverInfo: { name: "mlflow", version: "1.0.0" },
    },
    "tools/list": {
      tools: [
        {
          name: "search_runs",
          description: "Search an experiment's runs.",
          inputSchema: { type: "object", properties: { experiment: { type: "string" } }, required: ["experiment"] },
        },
      ],
    },
    "tools/call": {
      content: [{ type: "text", text: JSON.stringify(MLFLOW_RUNS) }],
      structuredContent: MLFLOW_RUNS,
    },
  };
  const answer =
    call.method in results
      ? { result: results[call.method] }
      : { error: { code: -32601, message: "Method not found" } };
  return { status: 200, body: { jsonrpc: "2.0", id: call.id, ...answer } };
}

/** The handbook judge's first turn: read its mounted handbook's evidence view. */
const READ_HANDBOOK = [toolCall("call-handbook", "fs.read", { path: "/inputs/handbook.md", view: "evidence" })];

/**
 * The handbook judge's Verdict once `body` carries its `fs.read` result: a
 * pass citing, by its issued reference, the one unit holding a `MARKER-`. A failed read, a wrong call ID or path, or no single marked line
 * answers no Verdict.
 */
function handbookVerdict(body: string): string {
  const messages = (JSON.parse(body) as { messages: { role: string; content: string; tool_call_id?: string }[] })
    .messages;
  const read = messages.find((message) => message.role === "tool");
  let output: { path?: string; units?: { text: string; reference: string }[] };
  try {
    output = JSON.parse(read?.content ?? "") as typeof output;
  } catch {
    return "not a verdict";
  }
  const marked = (output.units ?? []).filter((unit) => /MARKER-[0-9a-f]{16}/.test(unit.text));
  const [unit] = marked;
  if (
    read?.tool_call_id !== "call-handbook" ||
    output.path !== "/inputs/handbook.md" ||
    marked.length !== 1 ||
    unit === undefined
  ) {
    return "not a verdict";
  }
  const marker = /MARKER-[0-9a-f]{16}/.exec(unit.text)?.[0];
  return JSON.stringify({
    outcome: "passed",
    reason: `the handbook names ${marker}`,
    citations: [{ reference: unit.reference, quote: null }],
  });
}

const RAW_READ = { path: "/inputs/policy.pdf", view: "evidence" };
const RAW_SEARCH = { ...RAW_READ, query: "escalate" };
const RAW_CALLS = [
  { tool: "fs.search", arguments: RAW_SEARCH },
  { tool: "fs.read", arguments: RAW_READ },
];

/** The program returns only read units that the search located. */
const NESTED_EVIDENCE = `import json
found = await call_tool("fs.search", ${JSON.stringify(RAW_SEARCH)})
read = await call_tool("fs.read", ${JSON.stringify(RAW_READ)})
pages = [hit["source"] for hit in found["matches"]]
print(json.dumps([unit for unit in read["units"] if unit["source"] in pages]))`;

type PdfUnit = { text: string; reference: string; source: { locator: { page: number } } };
type PdfResult = {
  matches?: (PdfUnit & { path: string })[];
  units?: PdfUnit[];
  output?: string;
  code?: string;
  details?: { rule?: string };
};

/** Read the mock upstream's chat turn, including each structured tool response. */
function pdfTurn(body: string) {
  const { messages, tools } = JSON.parse(body) as {
    messages: { role: string; content: string }[];
    tools: { function: { name: string } }[];
  };
  const prompt = messages.find((message) => message.role === "user")?.content ?? "";
  const judge = JSON.parse(prompt.split("FS JUDGE: ")[1]) as {
    calls: { tool: string; arguments: unknown }[];
    reference?: string;
  };
  const returned = messages
    .filter((message) => message.role === "tool")
    .map((message) => JSON.parse(message.content) as PdfResult);
  return { judge, returned, tools };
}

/** Play the judge's calls one per turn, then quote the read page located by search. */
function rawPdfJudge(body: string): Reply {
  const { judge, returned } = pdfTurn(body);
  const next = judge.calls[returned.length];
  if (next !== undefined) {
    return toolTurn([toolCall(`call-${returned.length}`, next.tool, next.arguments)]);
  }
  const [search, read] = returned;
  const page = search?.matches?.[0]?.source.locator.page;
  const selected =
    search?.output === undefined
      ? (read?.units?.filter((unit) => unit.source.locator.page === page) ?? [])
      : (JSON.parse(search.output) as PdfUnit[]);
  const citations =
    judge.reference === undefined
      ? selected.map((unit) => ({ reference: unit.reference, quote: unit.text }))
      : [{ reference: judge.reference, quote: null }];
  return judgeReply(JSON.stringify({ outcome: "passed", reason: "the policy says so", citations }));
}

/** The `policy-review` inputs: an answer with `text` offering `refund` dollars, the policy, and its trace when there is one. */
function review(text: string, refund: number, trace?: string): VerifierInputs {
  return { answer: { text, refund }, policy: verify.File.path(POLICY), ...(trace === undefined ? {} : { trace }) };
}

/** The citation of the answer's text, which every cited Verdict of the story names. */
const ANSWER_TEXT = [{ slot: "answer", locator: { json_pointer: "/text" } }];

/** The requirement `id` of `result`. */
function requirement<T>(result: VerificationResult<T>, id: string): RequirementResult<T> {
  const found = result.outcome.requirements.find((each) => each.id === id);
  if (found === undefined) {
    throw new Error(`requirement ${id}: ${JSON.stringify(result)}`);
  }
  return found;
}

/** The step `id` that `result`'s execution ran, read from its details. */
async function step(result: VerificationResult, id: string): Promise<CardTypes.StepResult> {
  const found = (await details(result.execution_id)).outcome.steps.find((each) => each.id === id);
  if (found === undefined) {
    throw new Error(`step ${id}: ${JSON.stringify(result)}`);
  }
  return found;
}

/** The declared `policy-desk` Service, its Card bundle, its own client, and its hydrated state with Bifrost started. */
interface PolicyDesk {
  readonly bundle: string;
  readonly root: DeclaredRef;
  readonly client: WyrdClient;
  readonly state: WyrdState;
}

/**
 * `test` on a fresh verification-capable server per test whose gateway
 * deploys `gpt-4o` on the local upstream, with `policy-desk` declared and
 * hydrated and acting as its runtime account.
 */
const test = serverTest({ provider: upstream, verificationRuntime: true, perTest: true }).extend<{
  desk: PolicyDesk;
}>({
  desk: async ({ server: _ }, use) => {
    await configureGateway(WyrdClient.connect());
    const cards = await Cards.connect();
    const receipt = await cards.declareFromPath(fixture("cards/verifier_building_blocks/policy-desk.yaml"));
    const bundle = mkdtempSync(join(tmpdir(), "wyrd-ts-policy-desk-"));
    await cards.pull(receipt.root, bundle);
    const root = declared(receipt);
    const { key } = await runtimeAccount({ kind: "Service", name: root.name });
    const client = WyrdClient.connect({ credential: key, workloadUid: root.uid });
    const state = WyrdState.fromPath(bundle, { client });
    await state.startBifrost();
    await use({ bundle, root, client, state });
    await state.shutdown();
  },
});

/** Verify `inputs` with `policy-review` now. */
function reviewNow(desk: PolicyDesk, inputs: VerifierInputs): Promise<VerificationResult> {
  return desk.state.run().observe.verify("policy-review", inputs);
}

/**
 * Export a span named `outer`, carrying `policyId` as `policy_id`, with one
 * child named `inner` started inside it, as the Service; wait until both are
 * stored and return the trace ID. Stored spans order by start time, so `outer`
 * is the trace document's `spans[0]` and `inner` its `spans[1]`; the SDK's
 * default start time has millisecond precision, so `inner` starts 1ms later.
 */
async function recordTrace(
  server: { flushBifrost(): void },
  desk: PolicyDesk,
  [outer, inner]: readonly [string, string],
  policyId: string,
): Promise<string> {
  const provider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter(desk.client))] });
  const tracer = provider.getTracer("journey.service");
  const start = Date.now();
  const span = tracer.startSpan(outer, { attributes: { policy_id: policyId }, startTime: new Date(start) });
  tracer.startSpan(inner, { startTime: new Date(start + 1) }, trace.setSpan(context.active(), span)).end();
  span.end();
  await provider.shutdown();
  const traceId = span.spanContext().traceId;
  expect(await timeline(server, traceId), "both spans are stored").toHaveLength(2);
  return traceId;
}

/**
 * Export the Service's `retrieve` span with an untagged writer's `score` span
 * started 1ms later inside it, wait until both are stored, and return the trace
 * ID. Given `traceId`, both spans join that trace.
 */
async function recordWholeTrace(server: { flushBifrost(): void }, desk: PolicyDesk, traceId?: string): Promise<string> {
  const exporting = (client: WyrdClient) =>
    new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter(client))] });
  const [own, untagged] = [exporting(desk.client), exporting(WyrdClient.connect())];
  const parent =
    traceId === undefined
      ? context.active()
      : trace.setSpanContext(context.active(), {
          traceId,
          spanId: randomBytes(8).toString("hex"),
          traceFlags: TraceFlags.SAMPLED,
          isRemote: true,
        });
  const start = Date.now();
  const span = own.getTracer("journey.desk").startSpan("retrieve", { startTime: new Date(start) }, parent);
  untagged
    .getTracer("journey.scorer")
    .startSpan("score", { startTime: new Date(start + 1) }, trace.setSpan(parent, span))
    .end();
  span.end();
  await Promise.all([own.shutdown(), untagged.shutdown()]);
  const traced = span.spanContext().traceId;
  expect(await timeline(server, traced), "both spans are stored").toHaveLength(2);
  return traced;
}

/** Ask the investigator `question` with `tool-review` now, as `client`, on the hydrated Service with Bifrost not started. */
function investigate(desk: PolicyDesk, client: WyrdClient, question: string): Promise<VerificationResult> {
  return WyrdState.fromPath(desk.bundle, { client }).run().observe.verify("tool-review", question);
}

/**
 * Assert the investigation of `question` finished after calling each of
 * {@link TOOLS} once, in order, where exactly the `allowed` calls returned
 * output and every other call was denied and returned nothing: a denied
 * `bifrost.query` carries `queryDenial`, any other {@link DENIED}. The model's tool turn shows the policy desk's Card only when the
 * Card read was allowed.
 */
async function assertTools(
  provider: { received: readonly ReceivedRequest[] },
  result: VerificationResult,
  question: string,
  allowed: readonly string[],
  queryDenial: string = DENIED,
): Promise<void> {
  const investigated = await step(result, "investigate");
  expect(investigated.status, question).toBe("succeeded");
  const calls = investigated.tool_calls ?? [];
  expect(
    calls.map((call) => call.tool),
    question,
  ).toEqual([...TOOLS]);
  for (const call of calls) {
    if (typeof call.tool === "string" && allowed.includes(call.tool)) {
      expect(call.error ?? null, `${question} ${call.tool}`).toBeNull();
      expect(call.output_sha256, `${question} ${call.tool}`).toBeTruthy();
      expect(call.returned_bytes, `${question} ${call.tool}`).toBeGreaterThan(0);
    } else {
      expect(call.error ?? "", `${question} ${call.tool}`).toContain(call.tool === TOOLS[1] ? queryDenial : DENIED);
      expect([call.output_sha256 ?? null, call.returned_bytes], `${question} ${call.tool}`).toEqual([null, 0]);
    }
  }
  const turn = provider.received.find(
    (request) => request.body.includes(question) && /"role"\s*:\s*"tool"/.test(request.body),
  );
  expect(turn, `${question}: the model received the tool results`).toBeDefined();
  expect(
    turn?.body.includes("document-formats"),
    `${question}: the Card reaches the model only when its read is allowed`,
  ).toBe(allowed.includes(TOOLS[0]));
}

/**
 * The grants of a principal that verifies, invokes the gateway, reads Cards
 * and Bifrost, and may call the tools `toolScope` covers: `"all"` or one exact
 * `{ tool: name }`.
 */
function grants(toolScope: unknown): unknown[] {
  return [
    { resource: "verifier", action: "run", scope: "all" },
    { resource: "gateway", action: "invoke", scope: "all" },
    { resource: "tool", action: "invoke", scope: toolScope },
    { resource: "cards", action: "read", scope: "all" },
    { resource: "bifrost_query", action: "read", scope: "all" },
  ];
}

test("policy review runs every action and check kind", async ({ server, provider, desk }) => {
  const traceId = await recordTrace(server, desk, ["lookup-policy", "draft-answer"], "refunds");

  const result = await reviewNow(desk, review("Refunds follow our policy.", 50, traceId));

  expect(result.outcome.verdict, JSON.stringify(result)).toBe("passed");
  expect(result.subject).toEqual(desk.root);
  const text = await step(result, "policy-text");
  expect(text.status).toBe("succeeded");
  expect(text.output).toMatchObject({ format: "pdf" });
  expect(text.provenance?.kind).toBe("extract");
  const rules = await step(result, "refund-rules");
  expect([rules.status, rules.output]).toEqual(["succeeded", { max_refund: 100 }]);
  expect(rules.tool_calls?.map((call) => call.tool)).toEqual(["fs.extract"]);
  const facts = await step(result, "answer-facts");
  expect([facts.status, facts.output]).toEqual(["succeeded", { within_limit: true }]);
  expect(facts.provenance?.kind).toBe("code");
  for (const id of [
    "policy-has-text",
    "limit-found",
    "refund-within-limit",
    "policy-looked-up",
    "answer-drafted-after-lookup",
    "lookup-read-refunds",
    "follows-policy",
    "names-the-policy",
  ]) {
    expect(requirement(result, id).outcome, id).toBe("passed");
  }
  expect(requirement(result, "follows-policy").citations).toEqual(ANSWER_TEXT);
  expect(requirement(result, "names-the-policy").citations).toEqual(ANSWER_TEXT);
  const judge = provider.received.find((request) => request.body.includes("Claim:"));
  expect(judge, "the judge was asked").toBeDefined();
  expect(judge?.body, "the judge is offered no tools").not.toContain('"tools"');
});

test("refund over the limit fails the assertion", async ({ desk }) => {
  const result = await reviewNow(desk, review("Refunds follow our policy.", 500));

  expect(result.outcome.verdict).toBe("failed");
  const over = requirement(result, "refund-within-limit");
  expect([over.outcome, over.actual]).toEqual(["failed", false]);
});

test("benchmark driver preserves public call boundary", async ({ desk }) => {
  let ticks = 0;
  const converted: number[] = [];
  const clock = () => ticks++;
  const deferred = (result: VerificationResult) => ({
    ...result,
    get outcome() {
      converted.push(clock());
      return result.outcome;
    },
  });

  const { result, outcome, returned, ready } = await timed(
    async () => deferred(await reviewNow(desk, review("Refunds follow our policy.", 500))),
    clock,
  );

  expect(
    [returned, converted, ready],
    "materialization is after the call returns and inside result-ready, once",
  ).toEqual([1, [2], 3]);
  expect(outcome.verdict).toBe("failed");
  expect(outcome.requirements.map((each: RequirementResult) => each.id)).toContain("refund-within-limit");
  expect(materialize(result)).toEqual(outcome);
  const refused = await timed(() => desk.state.run().observe.verify("no-such-verifier", { d: "yes" })).catch(
    (error: unknown) => error,
  );
  expect(refused).toBeInstanceOf(WyrdError);
  expect((refused as WyrdError).code).toBe("WYRD_SDK_404_UNKNOWN_VERIFIER");

  if (BENCHMARK === null) {
    expect(readout(), "an addon without bench reports no recorder window").toBeNull();
    return;
  }
  BENCHMARK.benchmarkInstall();
  const before = readout();
  await reviewNow(desk, review("Refunds follow our policy.", 500));
  await desk.state
    .run()
    .observe.verify("no-such-verifier", { d: "yes" })
    .catch(() => undefined);
  const after = readout();

  expect(after.process).toBe(before.process);
  for (const boundary of ["sdk.verify", "client.verify"]) {
    expect(recorded(before, after, boundary, "success"), boundary).toBe(1);
  }
  for (const boundary of ["client.http", "client.http.attempt"]) {
    expect(
      recorded(before, after, boundary, "success"),
      `${boundary}: the policy file's evidence plan, then the execution`,
    ).toBe(2);
  }
  expect(recorded(before, after, "sdk.verify", "error"), "a refused call records its own outcome").toBe(1);
  expect(components(after, "sdk.verify")).toEqual(expect.arrayContaining(["dispatch", "input", "core", "output"]));
  expect(components(after, "client.http")).toEqual(
    expect.arrayContaining(["serialize", "auth", "send", "body", "decode"]),
  );
});

type Snapshot = {
  process: string;
  series: { boundary: string; outcome: string; count: number }[];
  metrics: { name: string; labels: Record<string, string> }[];
};

/** Observations of `boundary` with `outcome` that `after` holds beyond `before`. */
function recorded(before: Snapshot, after: Snapshot, boundary: string, outcome: string): number {
  const count = (snapshot: Snapshot) =>
    snapshot.series
      .filter((series) => series.boundary === boundary && series.outcome === outcome)
      .reduce((total, series) => total + series.count, 0);
  return count(after) - count(before);
}

/** The components `snapshot` records for `boundary`. */
function components(snapshot: Snapshot, boundary: string): string[] {
  return snapshot.metrics
    .filter((metric) => metric.name === "wyrd_benchmark_component_seconds" && metric.labels.boundary === boundary)
    .map((metric) => metric.labels.component);
}

test("benchmark heap capture holds real conversion work", async ({ desk }) => {
  const directory = mkdtempSync(join(tmpdir(), "wyrd-profile-"));
  const heap = new Heap();
  // One verification allocates too little for V8's default random 32 KiB sampling to be sure of a sample.
  await heap.start(1);
  const outcome = materialize(await reviewNow(desk, review("Refunds follow our policy.", 500)));
  const stem = join(directory, "heap-typescript-step");
  const captured = await heap.capture(stem);
  heap.session.disconnect();

  const native = BENCHMARK === null ? [] : [`${stem}.pb.gz`];
  expect(captured).toEqual({ paths: [`${stem}.heapprofile`, `${stem}.heapsnapshot`, ...native] });
  expect(outcome.requirements.length, "the native result was read into JavaScript").toBeGreaterThan(0);
  const sampled = JSON.parse(readFileSync(`${stem}.heapprofile`, "utf8"));
  expect(sampled.samples.length, "the sampling profile holds allocations").toBeGreaterThan(0);
  expect(readFileSync(`${stem}.heapsnapshot`, "utf8"), "the snapshot holds the converted result").toContain(
    "refund-within-limit",
  );
});
test("judge verdict fails the agent check", async ({ desk }) => {
  const result = await reviewNow(desk, review("REFUSE-POLICY: no refunds, policy or not.", 50));

  const judged = requirement(result, "follows-policy");
  expect(judged.outcome).toBe("failed");
  expect(judged.citations).toHaveLength(1);
  expect(result.outcome.verdict).toBe("failed");
});

test("uncited judge verdict passes as authored", async ({ desk }) => {
  const result = await reviewNow(desk, review("UNCITED: refunds follow our policy.", 50));

  const judged = requirement(result, "follows-policy");
  expect([judged.outcome, judged.reason, judged.citations ?? []]).toEqual(["passed", "trust me", []]);
});

test("raising code check cannot pass", async ({ desk }) => {
  const result = await reviewNow(desk, review("raise", 50));

  expect(requirement(result, "names-the-policy").outcome).not.toBe("passed");
  expect(result.outcome.verdict).not.toBe("passed");
});

test("forbidden code access cannot pass dependent work", async ({ desk }) => {
  const result = await reviewNow(desk, review("read the host", 50));

  expect((await step(result, "answer-facts")).status).toBe("failed");
  expect(requirement(result, "refund-within-limit").outcome).not.toBe("passed");
  expect(result.outcome.verdict).not.toBe("passed");
});

test("trace check fails a guess and needs its trace", async ({ server, desk }) => {
  const guessed = await recordTrace(server, desk, ["guess-policy", "draft-answer"], "refunds");

  const failed = await reviewNow(desk, review("Refunds follow our policy.", 50, guessed));
  const untraced = await reviewNow(desk, review("Refunds follow our policy.", 50));

  expect(requirement(failed, "policy-looked-up").outcome).toBe("failed");
  expect(requirement(untraced, "policy-looked-up").outcome).toBe("inconclusive");
  expect(untraced.outcome.verdict).not.toBe("passed");
});

test("missing policy is inconclusive", async ({ desk }) => {
  const result = await reviewNow(desk, { answer: { text: "Refunds follow our policy.", refund: 50 } });

  expect(result.outcome.verdict).toBe("inconclusive");
});

test("malformed policy cannot pass", async ({ desk }) => {
  const result = await reviewNow(desk, {
    answer: { text: "Refunds follow our policy.", refund: 50 },
    policy: verify.File.bytes(new TextEncoder().encode("not a pdf"), { format: "pdf" }),
  });

  expect((await step(result, "policy-text")).status).toBe("failed");
  expect(requirement(result, "policy-has-text").outcome).not.toBe("passed");
  expect(result.outcome.verdict).not.toBe("passed");
});

test("oversized policy is refused locally", async ({ provider, desk }) => {
  const received = provider.received.length;
  const refused = reviewNow(desk, {
    answer: { text: "Refunds follow our policy.", refund: 50 },
    policy: verify.File.bytes(new Uint8Array(65_537).fill(0x25), { format: "pdf" }),
  });

  await expect(refused).rejects.toMatchObject({ code: "WYRD_VERIFICATION_413_INPUT_TOO_LARGE" });
  expect(provider.received.slice(received), "nothing ran").toEqual([]);
});

test("submitted review is judged in the background", async ({ desk }) => {
  const submitted = await desk.state.run().observe.submit("policy-review", review("Refunds follow our policy.", 500));
  if (submitted.kind !== "queued") {
    throw new Error("Run evidence queues an execution");
  }

  const resumed = await verify.Execution.connect(submitted.execution.id, { client: desk.client });
  const result = await resumed.wait({ timeoutMs: WAIT_MS });
  const status = await resumed.status();

  expect(status.status).toBe("completed");
  expect(status.result).toEqual(result);
  expect(status.error).toBeUndefined();
  expect(result.outcome.verdict).toBe("failed");
  expect(requirement(result, "refund-within-limit").outcome).toBe("failed");
});

test("trace evidence keeps whole trace and waits when submitted", async ({ server, desk }) => {
  const whole = await recordWholeTrace(server, desk);
  expect((await desk.state.run().observe.verify("whole-trace", { trace: whole })).outcome.verdict).toBe("passed");

  const absent = await desk.state.run().observe.verify("whole-trace", { trace: randomBytes(16).toString("hex") });
  const [unlanded] = absent.outcome.requirements;
  expect(unlanded?.outcome).toBe("inconclusive");
  expect(unlanded?.reason).toContain("not yet landed");

  const late = randomBytes(16).toString("hex");
  const submitted = await desk.state.run().observe.submit("whole-trace", { trace: late });
  if (submitted.kind !== "queued") {
    throw new Error("Run evidence queues an execution");
  }
  const { execution } = submitted;
  const status = () => execution.status().catch((error: WyrdError) => ({ status: error.code, error: undefined }));
  await expect.poll(async () => (await status()).status, { timeout: WAIT_MS, interval: 100 }).toBe("retrying");
  expect((await execution.status()).error?.code).toBe("evidence_unavailable");
  await recordWholeTrace(server, desk, late);

  const result = await execution.wait({ timeoutMs: WAIT_MS });
  expect(result.outcome.verdict).toBe("passed");
  expect((await execution.status()).result).toEqual(result);
});

test("every format extracts its locked output", async ({ desk }) => {
  const documents: ReadonlyArray<readonly [string, unknown]> = [
    ["sample.pdf", { format: "pdf", pages: [{ number: 1, text: "Refunds" }] }],
    [
      "sample.pptx",
      {
        format: "pptx",
        slides: [{ number: 1, title: null, paragraphs: ["a"], tables: [{ rows: [["x", ""]] }], notes: "" }],
      },
    ],
    [
      "sample.docx",
      {
        format: "docx",
        blocks: [
          { kind: "paragraph", text: "Refund policy", style: "Heading1" },
          {
            kind: "table",
            rows: [
              ["Window", "Days"],
              ["Standard", "30"],
            ],
          },
        ],
      },
    ],
    [
      "sample.xlsx",
      {
        format: "xlsx",
        sheets: [
          {
            name: "Refunds",
            cells: [
              { address: "A1", value: "Days", formula: null, error: null },
              { address: "B2", value: 30, formula: null, error: null },
              { address: "C3", value: null, formula: "=1/0", error: "#DIV/0!" },
              { address: "D4", value: true, formula: null, error: null },
            ],
          },
        ],
      },
    ],
    [
      "sample.csv",
      {
        format: "csv",
        rows: [
          ["a", "b"],
          ["1", "2"],
        ],
      },
    ],
    ["sample.json", { format: "json", value: { nested: [1, null] } }],
    ["sample.txt", { format: "text", text: "" }],
    ["sample.md", { format: "markdown", text: "# Title" }],
    ["sample.html", { format: "html", text: "<p>x</p>" }],
  ];

  for (const [name, expected] of documents) {
    const result = await desk.state.run().observe.verify("document-formats", {
      document: verify.File.path(fixture(`cards/verifier_building_blocks/samples/${name}`)),
    });

    expect((await step(result, "read")).output, name).toEqual(expected);
    expect(requirement(result, "extracted").outcome, name).toBe("passed");
  }
});

test("file inputs use shared uploads", async ({ server, desk }) => {
  const path = fixture("cards/verifier_building_blocks/samples/sample.csv");
  const inMemory = new TextEncoder().encode("a,b\n3,4");
  const files: ReadonlyArray<readonly [ReturnType<typeof verify.File.path>, unknown]> = [
    [
      verify.File.path(path),
      [
        ["a", "b"],
        ["1", "2"],
      ],
    ],
    [
      verify.File.bytes(inMemory, { format: "csv" }),
      [
        ["a", "b"],
        ["3", "4"],
      ],
    ],
  ];
  for (const [document, rows] of files) {
    const result = await desk.state.run().observe.verify("document-formats", { document });
    expect((await step(result, "read")).output).toEqual({ format: "csv", rows });
  }

  const token = await WyrdClient.connect().accessToken();
  for (const content of [readFileSync(path), inMemory]) {
    const response = await fetch(`${tenantUrl(server)}/verification/evidence`, {
      method: "POST",
      headers: { "x-wyrd-access-token": `Bearer ${token}`, "content-type": "application/json" },
      body: JSON.stringify({
        files: [{ sha256: createHash("sha256").update(content).digest("hex"), size_bytes: content.length }],
      }),
    });
    expect(response.status).toBe(200);
    expect(((await response.json()) as { uploads: unknown[] }).uploads).toEqual([]);
  }
});

test("stored evidence readback uses canonical records", async ({ desk }) => {
  const content = new TextEncoder().encode("a,b\n5,6");
  const submitted = await desk.state
    .run()
    .observe.submit("document-formats", { document: verify.File.bytes(content, { format: "csv" }) });
  if (submitted.kind !== "queued") {
    throw new Error("Run evidence queues an execution");
  }

  const result = await submitted.execution.wait({ timeoutMs: WAIT_MS });
  const status = await submitted.execution.status();

  expect(status.result).toEqual(result);
  expect((await submitted.execution.details()).outcome.evidence).toEqual({
    document: {
      kind: "file",
      sha256: createHash("sha256").update(content).digest("hex"),
      size_bytes: content.length,
      format: "csv",
    },
  });
});

test("document passed positionally fills the only slot", async ({ desk }) => {
  const result = await desk.state
    .run()
    .observe.verify("document-formats", verify.File.path(fixture("cards/verifier_building_blocks/samples/sample.md")));

  expect((await step(result, "read")).output).toEqual({ format: "markdown", text: "# Title" });
  expect(requirement(result, "extracted").outcome).toBe("passed");
});

test("positional value for a multi slot verifier is refused locally", async ({ provider, desk }) => {
  const received = provider.received.length;

  await expect(desk.state.run().observe.verify("policy-review", "Refunds follow our policy.")).rejects.toMatchObject({
    code: "WYRD_VERIFICATION_400_INPUT_INVALID",
  });
  expect(provider.received.slice(received), "nothing ran").toEqual([]);
});

test("failed reader leaves its dependents inconclusive", async ({ desk }) => {
  for (const [marker] of READER_FAILURES) {
    const result = await reviewNow(desk, review(`${marker}: refunds follow our policy.`, 50));

    const rules = await step(result, "refund-rules");
    expect(rules.status, `${marker}: ${JSON.stringify(rules)}`).toBe("failed");
    expect(rules.reason, `${marker}: the failure says why`).toBeTruthy();
    expect((await step(result, "answer-facts")).status, marker).toBe("skipped");
    for (const id of ["limit-found", "refund-within-limit", "follows-policy"]) {
      expect(requirement(result, id).outcome, `${marker} ${id}`).toBe("inconclusive");
    }
    expect(result.outcome.verdict, marker).toBe("inconclusive");
  }
  const malformed = requirement(await reviewNow(desk, review("JUDGE-MALFORMED", 50)), "follows-policy");
  expect(malformed.reason).toContain("WYRD_AGENT_422_STRUCTURED_INVALID");
  expect(malformed.reason).not.toContain("not a verdict");
});

test("judge repairs an invalid verdict", async ({ provider, desk }) => {
  const result = await reviewNow(desk, review("JUDGE-REPAIRED: refunds follow our policy.", 50));

  const judged = requirement(result, "follows-policy");
  expect([judged.outcome, judged.citations]).toEqual(["passed", ANSWER_TEXT]);
  const asked = provider.received.filter(
    (request) => request.body.includes("JUDGE-REPAIRED") && request.body.includes("Rules:"),
  );
  expect(asked, "one repair").toHaveLength(2);
  expect(asked[1]?.body).toContain("was not accepted");
});

test("failed code step leaves its assertion inconclusive", async ({ desk }) => {
  for (const text of ["fail the facts", "spin the facts"]) {
    const result = await reviewNow(desk, review(text, 50));

    const facts = await step(result, "answer-facts");
    expect(facts.status, `${text}: ${JSON.stringify(facts)}`).toBe("failed");
    expect(facts.reason, `${text}: the failure says why`).toBeTruthy();
    expect(requirement(result, "refund-within-limit").outcome, text).toBe("inconclusive");
    expect(result.outcome.verdict, text).not.toBe("passed");
  }
});

test("trace check judges span order and attributes", async ({ server, desk }) => {
  const reversed = await recordTrace(server, desk, ["draft-answer", "lookup-policy"], "refunds");
  const shipping = await recordTrace(server, desk, ["lookup-policy", "draft-answer"], "shipping");

  for (const [traceId, expected] of [
    [reversed, ["failed", "failed", "passed"]],
    [shipping, ["passed", "passed", "failed"]],
  ] as const) {
    const result = await reviewNow(desk, review("Refunds follow our policy.", 50, traceId));

    const judged = ["policy-looked-up", "answer-drafted-after-lookup", "lookup-read-refunds"].map(
      (id) => requirement(result, id).outcome,
    );
    expect(judged, traceId).toEqual(expected);
    expect(result.outcome.verdict).toBe("failed");
  }
});

test("invalid judge verdicts are inconclusive", async ({ desk }) => {
  const result = await reviewNow(desk, review("JUDGE-MALFORMED: refunds follow our policy.", 50));
  const judged = requirement(result, "follows-policy");
  expect(judged.outcome, JSON.stringify(judged)).toBe("inconclusive");
  expect(judged.reason, "it says why").not.toBe("");
  expect(result.outcome.verdict).toBe("inconclusive");
});

test("a citation the answer lacks is rejected without changing the judgment", async ({ desk }) => {
  const result = await reviewNow(desk, review("JUDGE-FOREIGN-CITE: refunds follow our policy.", 50));

  const judged = requirement(result, "follows-policy");
  expect([judged.outcome, judged.citations ?? []]).toEqual(["passed", []]);
  expect(judged.rejected_citations).toEqual([
    {
      citation: { slot: "answer", locator: { json_pointer: "/note" } },
      reason: 'slot answer has no location {"json_pointer":"/note"}',
    },
  ]);
});

test("code check fails with citations and is inconclusive otherwise", async ({ desk }) => {
  const failed = await reviewNow(desk, review("Refunds are fine.", 50));

  const named = requirement(failed, "names-the-policy");
  expect([named.outcome, named.citations]).toEqual(["failed", ANSWER_TEXT]);
  expect(failed.outcome.verdict).toBe("failed");
  const foreign = requirement(await reviewNow(desk, review("CODE-FOREIGN-CITE", 50)), "names-the-policy");
  expect([foreign.outcome, foreign.citations ?? []]).toEqual(["passed", []]);
  expect(foreign.rejected_citations?.map((rejected) => rejected.reason)).toEqual([
    "slot receipt is not evidence this check reaches",
  ]);
  for (const text of ["CODE-MALFORMED", "CODE-FORBIDDEN", "CODE-SPIN"]) {
    const result = await reviewNow(desk, review(text, 50));

    const judged = requirement(result, "names-the-policy");
    expect(judged.outcome, `${text}: ${JSON.stringify(judged)}`).toBe("inconclusive");
    expect(judged.reason, `${text}: it says why`).not.toBe("");
    expect(result.outcome.verdict, text).not.toBe("passed");
  }
});

test("hosted tools need the tool and domain grants", async ({ server, provider, desk }) => {
  for (const [name, extra, allowed, queryDenial] of [
    ["all_tools", ["tool:invoke", "cards:read", "bifrost_query:read"], TOOLS, DENIED],
    ["no_tool_grant", ["cards:read", "bifrost_query:read"], [], DENIED],
    ["no_domain_grant", ["tool:invoke", "cards:read"], [TOOLS[0], TOOLS[2]], QUERY_FORBIDDEN],
  ] as const) {
    const credential = server.scopedApiKey(name, [...VERIFIES, ...extra]);

    const result = await investigate(desk, WyrdClient.connect({ credential }), name);

    await assertTools(provider, result, name, allowed, queryDenial);
  }
  const credential = server.scopedApiKey("card_tool_only", grants({ tool: TOOLS[0] }));
  const result = await investigate(desk, WyrdClient.connect({ credential }), "card_tool_only");
  await assertTools(provider, result, "card_tool_only", [TOOLS[0]]);
});

test("delegated tools keep the narrower authority", async ({ server, provider, desk }) => {
  const subject = server.scopedApiKey("tool_subject", grants("all"));
  const actor = server.scopedApiKey("tool_delegate", grants({ tool: TOOLS[0] }));
  const token = await WyrdClient.connect({ credential: subject }).accessToken();
  const delegated = await (await rooted(actor, "policy-desk")).onBehalfOf(token, { audience: "wyrd" });
  const principals = await Principals.connect();
  const [subjectId, actorId] = await Promise.all(
    ["tool_subject", "tool_delegate"].map(
      async (name) => (await principals.list({ name })).principals[0]?.principal_id,
    ),
  );

  const result = await investigate(desk, delegated, "delegated");

  await assertTools(provider, result, "delegated", [TOOLS[0]]);
  server.flushBifrost();
  const attributed = await (await Bifrost.connect()).sql(
    "SELECT sub_principal_id, act_principal_id FROM bifrost.verification.results WHERE execution_id = $1",
    [result.execution_id],
    z.object({ sub_principal_id: z.string(), act_principal_id: z.string() }),
  );
  expect(attributed).toEqual([{ sub_principal_id: subjectId, act_principal_id: actorId }]);
});

/** The twenty `evidence-reduction` notes: 4 KiB or more each, only {@link OVER} over the limit. */
function notes(): Record<string, string> {
  return Object.fromEntries(
    Array.from({ length: 20 }, (_, index) => {
      const name = `n${String(index + 1).padStart(2, "0")}`;
      const mark = name === OVER ? "OVER-LIMIT" : "within";
      return [name, `${name} ${mark}: ${`refund ${name} kept. `.repeat(300)}`];
    }),
  );
}

/** The `evidence-reduction` check's custom data: the notes over the limit. */
const Hits = z.object({ hits: z.array(z.string()) }).strict();

/** Each of `calls` as its recipient and tool, in start order. */
function recipients(calls: readonly CardTypes.ToolCallRecord[] | undefined): [string, CardTypes.ToolId][] {
  return (calls ?? []).map((call) => [call.recipient, call.tool]);
}

/**
 * Assert `result` judged the notes through one model-visible `code.run` per
 * Agent: the step names the note over the limit, the check fails citing the
 * pinned note with the same hits as data, and each Agent's records are one
 * model-directed `code.run` and the program's code-directed calls, every one
 * returning output, read from the execution's details.
 */
async function assertReduced(result: VerificationResult<unknown>): Promise<void> {
  expect(result.outcome.verdict, JSON.stringify(result.outcome.requirements)).toBe("failed");
  const judged = requirement(result, "within-limit");
  expect([judged.outcome, judged.citations, judged.data]).toEqual(["failed", NOTES_CITED, { hits: [OVER] }]);
  const described = (await details(result.execution_id)).outcome;
  expect(Object.keys(described.evidence), "the citation names pinned evidence").toContain("notes");
  const prepared = described.steps.find((each) => each.id === "over-limit");
  const checked = described.requirements.find((each) => each.id === "within-limit");
  expect([prepared?.status, prepared?.output]).toEqual(["succeeded", { hits: [OVER] }]);
  const nested = ["fs.list", ...Array<string>(20).fill("fs.read"), "fs.search"];
  const expected = [["model", "code.run"], ...nested.map((tool) => ["code", tool])];
  for (const calls of [prepared?.tool_calls, checked?.tool_calls]) {
    expect(recipients(calls)).toEqual(expected);
    for (const call of calls ?? []) {
      expect(call.error ?? null, JSON.stringify(call.tool)).toBeNull();
      expect(call.output_sha256, JSON.stringify(call.tool)).toMatch(/^[0-9a-f]{64}$/);
      expect(call.returned_bytes, JSON.stringify(call.tool)).toBeGreaterThanOrEqual(call.tool === "fs.read" ? 4096 : 1);
    }
  }
}

test("code_mode_reduces_evidence_and_preserves_citations", async ({ server, provider, desk }) => {
  const credential = server.scopedApiKey("code_reducer", [
    ...VERIFIES,
    "verifier:read",
    "tool:invoke",
    "cards:read",
    "bifrost_query:read",
  ]);
  const observe = WyrdState.fromPath(desk.bundle, { client: WyrdClient.connect({ credential }) }).run().observe;
  const inputs = { mode: "CODE", notes: notes() };

  await assertReduced(await observe.verify("evidence-reduction", inputs));
  expect(
    provider.received.some((request) => request.body.includes("REDUCE-") && request.body.includes("kept.")),
    "no note reaches the model",
  ).toBe(false);
  const typed = await observe.verifyTyped("evidence-reduction", inputs, Hits);
  await assertReduced(typed);
  const submitted = await observe.submit("evidence-reduction", inputs);
  if (submitted.kind !== "queued") {
    throw new Error("Run evidence queues an execution");
  }
  const waited = await submitted.execution.wait({ timeoutMs: WAIT_MS });
  await assertReduced(waited);
  await assertReduced(await submitted.execution.waitTyped({ timeoutMs: WAIT_MS }, Hits));
  expect((await submitted.execution.status()).result).toEqual(waited);
  server.flushBifrost();
  const rows = await (await Bifrost.connect()).sql(
    "SELECT to_json(output) AS output FROM bifrost.verification.execution_outputs WHERE execution_id = $1",
    [waited.execution_id],
    z.object({ output: z.string() }),
  );
  expect(rows).toHaveLength(1);
  const kept = JSON.parse(rows[0]?.output ?? "null") as { requirements: unknown; steps: unknown };
  const described = (await submitted.execution.details()).outcome;
  expect([kept.requirements, kept.steps], "the retained output keeps every record").toEqual([
    described.requirements,
    described.steps,
  ]);

  for (const [name, extra, children, printed] of [
    [
      "NESTED no_domain_grant",
      ["tool:invoke", "cards:read"],
      [
        [TOOLS[0], true],
        [TOOLS[1], false],
        [TOOLS[0], true],
      ],
      `query ${QUERY_FORBIDDEN} repaired True`,
    ],
    [
      "NESTED all_tools",
      ["tool:invoke", "cards:read", "bifrost_query:read"],
      [
        [TOOLS[0], true],
        [TOOLS[1], true],
      ],
      "query allowed repaired False",
    ],
  ] as const) {
    const key = server.scopedApiKey(name.toLowerCase().replace(" ", "_"), [...VERIFIES, ...extra]);
    const investigated = await step(
      await investigate(desk, WyrdClient.connect({ credential: key }), name),
      "investigate",
    );
    expect(investigated.status, name).toBe("succeeded");
    const calls = investigated.tool_calls ?? [];
    expect(
      calls.map((call) => [call.recipient, call.tool, call.error == null]),
      name,
    ).toEqual([["model", TOOLS[2], true], ...children.map(([tool, allowed]) => ["code", tool, allowed])]);
    for (const call of calls.filter((each) => each.error != null)) {
      expect(call.error, name).toContain(QUERY_FORBIDDEN);
      expect([call.output_sha256 ?? null, call.returned_bytes], name).toEqual([null, 0]);
    }
    const turn = provider.received.find(
      (request) => request.body.includes(name) && /"role"\s*:\s*"tool"/.test(request.body),
    );
    expect(turn?.body, name).toContain(printed);
    expect(turn?.body, `${name}: a nested Card read never reaches the model`).not.toContain("document-formats");
  }
});

/** The custom data of `scored-review`'s scored checks: a score with its category, or the step check's word count. */
const Scored = z.union([
  z.object({ score: z.number(), category: z.string() }).strict(),
  z.object({ words: z.number().int() }).strict(),
]);

/** Submit `text` to `scored-review` and return its queued execution. */
async function submitScored(desk: PolicyDesk, text: string): Promise<verify.Execution> {
  const submitted = await desk.state.run().observe.submit("scored-review", { text }, { positional: true });
  if (submitted.kind !== "queued") {
    throw new Error("Run evidence queues an execution");
  }
  return submitted.execution;
}

/**
 * Assert `result` carries `scored-review`'s readback for a four-word answer:
 * the plain `verdict` and `{kind: verdict}` judges pass with no data, and the
 * scored Agent, code, and step checks keep their exact custom data, failed
 * requirements included.
 */
function assertScored(result: VerificationResult): void {
  for (const id of ["polite", "on-topic"]) {
    const plain = requirement(result, id);
    expect(plain.outcome, id).toBe("passed");
    expect(plain.citations, id).toEqual(ANSWER_TEXT);
    expect(plain.data, id).toBeUndefined();
  }
  for (const [id, outcome, data] of [
    ["helpful", "passed", SCORED],
    ["well-formed", "failed", { score: 0.5, category: "format" }],
    ["tally-counted", "passed", { words: 4 }],
  ] as const) {
    const scored = requirement(result, id);
    expect(scored.outcome, id).toBe(outcome);
    expect(scored.citations, id).toEqual(ANSWER_TEXT);
    expect(scored.data, id).toEqual(data);
  }
  expect(requirement(result, "tally-counted").step).toBe("tally");
}

test("custom_verdict_data_survives_readback", async ({ server, desk }) => {
  const text = "Refunds follow our policy.";

  assertScored(await desk.state.run().observe.verify("scored-review", { text }, { positional: true }));
  const execution = await submitScored(desk, text);
  const waited = await execution.wait({ timeoutMs: WAIT_MS });
  assertScored(waited);
  expect((await execution.status()).result).toEqual(waited);

  const retained = async (executionId: string): Promise<unknown> => {
    server.flushBifrost();
    const rows = await (await Bifrost.connect()).sql(
      "SELECT to_json(output) AS output FROM bifrost.verification.execution_outputs WHERE execution_id = $1",
      [executionId],
      z.object({ output: z.string() }),
    );
    expect(rows).toHaveLength(1);
    return JSON.parse(rows[0]?.output ?? "null").requirements;
  };
  expect(await retained(waited.execution_id), "the retained output keeps its data").toEqual(
    (await execution.details()).outcome.requirements,
  );

  for (const [marker, data] of Object.entries(EXACT_DATA)) {
    const text = `${marker} refunds`;
    const direct = await desk.state.run().observe.verify("scored-review", { text }, { positional: true });
    expect(requirement(direct, "well-formed").data, `${marker}: direct`).toEqual(data);
    const execution = await submitScored(desk, text);
    const exact = await execution.wait({ timeoutMs: WAIT_MS });
    expect(requirement(exact, "well-formed").data, `${marker}: wait`).toEqual(data);
    expect((await execution.status()).result, `${marker}: status`).toEqual(exact);
    expect(await retained(exact.execution_id), `${marker}: retained`).toEqual(
      (await execution.details()).outcome.requirements,
    );
  }
});

/** A `tree` that, inside its data object, nests `containers` containers. */
function deep(containers: number): unknown {
  let tree: unknown = "s3cr3t";
  for (let level = 1; level < containers; level += 1) {
    tree = [tree];
  }
  return tree;
}

/** The `well-formed` code check's data at its inclusive bounds, by answer marker. */
const EXACT_DATA: Record<string, unknown> = {
  "EXACT-BYTES": { score: 0.5, category: `${"é".repeat(32_000)}\n"\u0001${"x".repeat(1_499)}` },
  "EXACT-WIDE": { score: 0.5, category: "format", tree: Array<number>(32_747).fill(0) },
  "DEEP-16": { score: 0.5, category: "format", tree: deep(16) },
};

test("invalid_custom_verdict_data_is_inconclusive", async ({ desk }) => {
  for (const marker of ["BAD-DATA", "HUGE-DATA"]) {
    const result = await desk.state
      .run()
      .observe.verify("scored-review", { text: `${marker} refunds` }, { positional: true });
    for (const id of ["helpful", "well-formed"]) {
      const refused = requirement(result, id);
      expect(refused.outcome, `${marker} ${id}`).toBe("inconclusive");
      expect(refused.data, `${marker} ${id}`).toBeUndefined();
      expect(refused.reason, `${marker} ${id}`).not.toMatch(/high|xxxx/);
    }
    expect(requirement(result, "tally-counted").data, `${marker}: valid data elsewhere is kept`).toEqual({ words: 2 });
    expect(result.outcome.verdict).toBe("inconclusive");
  }

  for (const marker of [
    "MISSING-DATA",
    "NULL-DATA",
    "EXTRA-DATA",
    "EXTRA-FIELD",
    "OVER-BYTES",
    "OVER-WIDE",
    "DEEP-17",
  ]) {
    const result = await desk.state
      .run()
      .observe.verify("scored-review", { text: `${marker} refunds` }, { positional: true });
    const refused = requirement(result, "well-formed");
    expect(refused.outcome, marker).toBe("inconclusive");
    expect(refused.data, marker).toBeUndefined();
    expect(refused.reason, marker).not.toMatch(/s3cr3t|xxxx/);
    expect(requirement(result, "helpful").data, `${marker}: the Agent's valid data is kept`).toEqual(SCORED);
    expect(requirement(result, "tally-counted").data, `${marker}: valid data elsewhere is kept`).toEqual({ words: 2 });
  }

  const result = await desk.state
    .run()
    .observe.verify("scored-review", { text: "ENVELOPE-DATA refunds" }, { positional: true });
  const refused = requirement(result, "plainly-checked");
  expect(refused.outcome).toBe("inconclusive");
  expect(refused.data).toBeUndefined();
  expect(refused.reason).not.toMatch(/s3cr3t/);
  expect(requirement(result, "well-formed").data, "a declared sibling keeps its data").toEqual({
    score: 0.5,
    category: "format",
  });
});

test("custom_verdict_data_is_typed_on_return", async ({ desk }) => {
  const text = "Refunds follow our policy.";
  const expectTyped = (result: VerificationResult<z.infer<typeof Scored>>): void => {
    expect(requirement(result, "polite").data).toBeUndefined();
    expect(requirement(result, "helpful").data).toEqual(SCORED);
    expect(requirement(result, "well-formed").data).toEqual({ score: 0.5, category: "format" });
    expect(requirement(result, "tally-counted").data).toEqual({ words: 4 });
  };

  expectTyped(await desk.state.run().observe.verifyTyped("scored-review", { text }, Scored, { positional: true }));
  const execution = await submitScored(desk, text);
  expectTyped(await execution.waitTyped({ timeoutMs: WAIT_MS }, Scored));
  const status = await execution.statusTyped(Scored);
  if (status.result == null) {
    throw new Error("a settled result");
  }
  expectTyped(status.result);
});

test("verification_decisions_and_details_are_separate_reads", async ({ provider, desk }) => {
  const text = "Refunds follow our policy.";
  const direct = await desk.state.run().observe.verifyTyped("scored-review", { text }, Scored, { positional: true });
  for (const each of direct.outcome.requirements) {
    expect(Object.keys(each), each.id).not.toContain("check");
    expect(Object.keys(each), each.id).not.toContain("provenance");
  }
  expect(Object.keys(direct.outcome).sort()).toEqual(["requirements", "verdict"]);
  const judged = provider.received.length;

  const execution = await verify.Execution.connect(direct.execution_id);
  expect((await execution.waitTyped({ timeoutMs: WAIT_MS }, Scored)).outcome).toEqual(direct.outcome);
  const described = await execution.detailsTyped(Scored);

  expect([described.execution_id, described.outcome.verdict]).toEqual([direct.execution_id, direct.outcome.verdict]);
  expect(described.verifier).toEqual(direct.verifier);
  expect(described.outcome.requirements.map(({ check: _check, provenance: _provenance, ...each }) => each)).toEqual(
    direct.outcome.requirements,
  );
  const onTopic = described.outcome.requirements.find((each) => each.id === "on-topic");
  expect(onTopic?.check).toMatchObject({ kind: "agent", agent: expect.any(Object) });
  expect(onTopic?.provenance).toMatchObject({ kind: "agent" });
  expect(described.outcome.steps.map((each) => [each.id, each.status])).toEqual([["tally", "succeeded"]]);
  expect(described.outcome.evidence).toEqual({ answer: { kind: "json", value: { text } } });
  expect(provider.received.length, "details judge nothing again").toBe(judged);
});

test("typed_verdict_data_mismatch_keeps_original_result", async ({ provider, desk }) => {
  const text = "Refunds follow our policy.";
  const numbersOnly = z.record(z.string(), z.number());
  const mismatch = async (read: Promise<unknown>): Promise<void> => {
    const error = await read.then(
      () => undefined,
      (thrown: unknown) => thrown,
    );
    expect(error).toBeInstanceOf(WyrdError);
    const refused = error as WyrdError;
    expect(refused.code).toBe("WYRD_SDK_422_VERIFICATION_DATA_INVALID");
    expect(refused.details).toEqual({ requirement: "helpful", path: "" });
    expect(refused.message).not.toContain("refund");
  };
  const scoredCalls = (): number => provider.received.filter((request) => request.body.includes("SCORE:")).length;

  await mismatch(desk.state.run().observe.verifyTyped("scored-review", { text }, numbersOnly, { positional: true }));
  const execution = await submitScored(desk, text);
  const ordinary = await execution.wait({ timeoutMs: WAIT_MS });
  const judged = scoredCalls();
  await mismatch(execution.waitTyped({ timeoutMs: WAIT_MS }, numbersOnly));
  await mismatch(execution.statusTyped(numbersOnly));
  expect((await execution.status()).result, "the stored result is unchanged").toEqual(ordinary);
  expect(scoredCalls(), "nothing is judged again").toBe(judged);
});

// An authored Agent selects a registered MCP server and its call reads back
// typed. The administrator registers the upstream's `/mcp` as the `mlflow`
// Mcp Card and declares a judge selecting its `search_runs`. A caller granted
// that exact Card UID and tool reaches the server: the model receives its
// runs and the record names the UID, the upstream tool and the Card version.
// A caller granted another tool of the same Card is refused before anything
// reaches the server.
test("agent calls a registered mcp server by its exact identity", async ({ server, provider }) => {
  await configureGateway(WyrdClient.connect());
  const cards = await Cards.connect();
  const registered = await cards.declare(
    new verify.Mcp("mlflow", { version: "1.0.0", transport: "http", url: `${provider.url}/mcp` }),
  );
  const uid = declared(registered).uid;
  const source: ToolSource = { kind: "mcp", name: "mlflow", version: "1.0.0", only: ["search_runs"] };
  const judge = new verify.Agent("mlflow-judge", {
    execution_route: { kind: "wyrd_gateway", deployment: "openai" },
    prompt: {
      provider: "openai",
      model: "gpt-4o",
      messages: [{ role: "user", content: "MLFLOW JUDGE. Answer: {{answer}}" }],
      response_format: "verdict",
    },
  }).addToolSource(source);
  const verifier = new verify.Verifier("mlflow-judged", {
    inputs: { answer: { type: "string" } },
    requirements: [
      new verify.Requirement(
        "agrees",
        "The answer agrees with the tracked runs.",
        verify.Check.agent(judge).inputs({ answer: "inputs.answer" }),
      ),
    ],
  });
  const receipt = await cards.declare(new verify.Service("mlflow-desk", { version: "1.0.0" }).verifiedBy([verifier]));
  const bundle = mkdtempSync(join(tmpdir(), "wyrd-ts-mlflow-desk-"));
  await cards.pull(receipt.root, bundle);

  /** Judge as a new key `name` granted `tool` of the Card; return the call's record, what the model was last sent, and how many calls reached the server. */
  async function judged(name: string, tool: string): Promise<[CardTypes.ToolCallRecord, string, number]> {
    const granted: ExternalTool = { mcp_card_uid: uid, tool };
    const credential = server.scopedApiKey(name, grants({ tool: granted }));
    const asked = provider.received.length;
    const state = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential }) });
    const result = await state.run().observe.verify("mlflow-judged", { answer: "yes" });
    const [checked] = (await details(result.execution_id)).outcome.requirements;
    expect(checked?.tool_calls, JSON.stringify(checked)).toHaveLength(1);
    const [record] = checked?.tool_calls ?? [];
    const since = provider.received.slice(asked);
    const last = since.filter((request) => request.path === "/v1/chat/completions").at(-1)?.body ?? "";
    const offered = (JSON.parse(last) as { tools: { function: { name: string } }[] }).tools;
    expect(offered.map((each) => each.function.name)).toEqual(CONTROLS);
    const reached = since.filter((request) => request.path === "/mcp" && request.body.includes('"tools/call"'));
    return [record as CardTypes.ToolCallRecord, last, reached.length];
  }

  /** The exact Card UID and upstream tool `id` names; a built-in is a test failure. */
  function external(id: ToolId): ExternalTool {
    if (typeof id === "string") {
      throw new Error(`${id} is a built-in`);
    }
    return id;
  }

  const [record, sent, reached] = await judged("mlflow_exact", "search_runs");
  expect(reached).toBe(1);
  expect(external(record.tool)).toEqual({ mcp_card_uid: uid, tool: "search_runs" });
  expect(record.mcp_card).toEqual({ kind: "Mcp", name: "mlflow", version: "1.0.0", uid });
  expect(record.error ?? null, JSON.stringify(record)).toBeNull();
  expect(record.returned_bytes).toBeGreaterThan(0);
  expect(sent).toContain("remote-mlflow-fixture");

  const [refused, kept, served] = await judged("mlflow_other", "delete_run");
  expect(served, "a refused call never reaches the server").toBe(0);
  expect(external(refused.tool)).toEqual({ mcp_card_uid: uid, tool: "search_runs" });
  expect(refused.error).toContain(DENIED);
  expect(refused.returned_bytes).toBe(0);
  expect(kept).not.toContain("remote-mlflow-fixture");
});

test("uploaded artifacts are reused by service judges", async ({ server, provider }) => {
  const marker = `MARKER-${randomBytes(8).toString("hex")}`;
  const source = mkdtempSync(join(tmpdir(), "wyrd-ts-handbook-"));
  writeFileSync(join(source, "handbook.md"), `# Staff handbook\nOutages escalate with code ${marker}.\n`);
  writeFileSync(join(source, "rota.txt"), "never mounted\n");
  await configureGateway(WyrdClient.connect());
  const cards = await Cards.connect();
  const handbook = await cards.uploadArtifact(source, {
    metadata: { name: "staff-handbook", version: "1.0.0" },
  });
  const files = await cards.listArtifacts(handbook);
  expect(
    files.artifacts.map((file) => file.relative_path),
    "only the originals are published",
  ).toEqual(["handbook.md", "rota.txt"]);
  const receipt = await cards.declareFromPath(fixture("cards/uploaded_artifacts/handbook-desk.yaml"));
  const bundle = mkdtempSync(join(tmpdir(), "wyrd-ts-handbook-desk-"));
  await cards.pull(receipt.root, bundle);
  const credential = server.scopedApiKey("handbook_judge", grants({ tool: "fs.read" }));
  const state = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential }) });
  const asked = provider.received.length;

  for (const verifier of ["handbook-review", "handbook-audit"]) {
    const result = await state.run().observe.verify(verifier, "How do outages escalate?");

    expect(result.outcome.verdict, JSON.stringify(result)).toBe("passed");
    const judged = requirement(result, "handbook-answers");
    expect(judged.reason).toContain(marker);
    const [citation] = judged.citations ?? [];
    expect(citation?.slot).toMatch(/^attachment_/);
    expect(citation?.locator).toHaveProperty("lines");
  }
  const judges = provider.received.slice(asked).filter((request) => request.body.includes("HANDBOOK JUDGE"));
  expect(judges).toHaveLength(4);
  for (const request of judges) {
    const body = JSON.parse(request.body) as { tools: { function: { name: string } }[]; messages: unknown[] };
    expect(body.tools.map((tool) => tool.function.name)).toEqual(CONTROLS);
    expect(JSON.stringify(body.messages[0])).not.toContain(marker);
    expect(request.body).not.toContain("rota");
  }
});

test("raw pdf is searched read and cited without extraction", async ({ server, provider }) => {
  const marker = `MARKER-${randomBytes(8).toString("hex")}`;
  const pdf = readFileSync(fixture("cards/artifact_workspaces/marked-policy.pdf"), "latin1").replace(
    "MARKER-0000000000000000",
    marker,
  );
  const source = mkdtempSync(join(tmpdir(), "wyrd-ts-raw-pdf-"));
  const file = join(source, "policy.pdf");
  writeFileSync(file, pdf, "latin1");
  await configureGateway(WyrdClient.connect());
  const cards = await Cards.connect();
  const policy = await cards.uploadArtifact(source, {
    metadata: { name: "raw-policy", version: "2.3.1" },
    spec: { artifact_kind: "file", metadata: { source: { type: "str", value: "policy.pdf" } } },
  });
  expect(policy.version).toBe("2.3.1");
  const registered = await cards.get(policy);
  expect(registered.metadata.version).toBe("2.3.1");
  expect(registered.spec).toMatchObject({ artifact_kind: "file" });
  expect(registered.spec).toHaveProperty("metadata", { source: { type: "str", value: "policy.pdf" } });
  const files = await cards.listArtifacts(policy);
  expect(
    files.artifacts.map((each) => [each.relative_path, each.size_bytes]),
    "only the original",
  ).toEqual([["policy.pdf", pdf.length]]);
  const receipt = await cards.declareFromPath(fixture("cards/artifact_workspaces/raw-pdf-desk.yaml"));
  const bundle = mkdtempSync(join(tmpdir(), "wyrd-ts-raw-pdf-desk-"));
  await cards.pull(receipt.root, bundle);
  const stateFor = (role: string, scope: unknown) =>
    WyrdState.fromPath(bundle, {
      client: WyrdClient.connect({ credential: server.scopedApiKey(role, grants(scope)) }),
    });
  const judge = stateFor("raw_pdf_judge", "all");
  const artifact = new verify.ArtifactRef(policy);
  const cited = [{ slot: "policy", locator: { page: 2 }, quote: `Outages escalate with code ${marker}.` }];
  for (const input of [artifact, artifact, verify.File.path(file)]) {
    const asked = provider.received.length;
    const result = await judge
      .run()
      .observe.verify("raw-pdf-desk-check", { judge: { calls: RAW_CALLS }, policy: input });
    const judged = requirement(result, "supported");
    expect(result.outcome.verdict, JSON.stringify(result)).toBe("passed");
    expect(judged.citations).toEqual(cited);
    expect(judged.rejected_citations ?? []).toEqual([]);
    const checked = (await details(result.execution_id)).outcome.requirements.find((each) => each.id === "supported");
    expect(checked?.tool_calls?.map((call) => call.tool)).toEqual(["fs.search", "fs.read"]);
    const requests = provider.received.slice(asked);
    const [first, searched, read] = requests;
    expect(first.body, "only a tool shows the marker").not.toContain(marker);
    expect(pdfTurn(first.body).tools.map((tool) => tool.function.name)).toEqual(CONTROLS);
    expect(pdfTurn(searched.body).returned[0].matches).toEqual([
      expect.objectContaining({
        path: "/inputs/policy.pdf",
        source: { slot: "policy", locator: { page: 2 } },
        text: expect.stringContaining(marker),
      }),
    ]);
    expect(pdfTurn(read.body).returned[1].units?.map((unit) => unit.source.locator.page)).toEqual([1, 2]);
    for (const request of requests) {
      expect(request.body, "no extraction tool is offered or called").not.toContain("fs.extract");
    }
  }
  expect((await cards.listArtifacts(policy)).artifacts).toEqual(files.artifacts);

  const asked = provider.received.length;
  const coded = await judge.run().observe.verify("raw-pdf-desk-code", {
    judge: { calls: [{ tool: "code.run", arguments: { source: NESTED_EVIDENCE } }] },
    policy: artifact,
  });
  expect(coded.outcome.verdict, JSON.stringify(coded)).toBe("passed");
  expect(requirement(coded, "supported").citations).toEqual(cited);
  const checked = (await details(coded.execution_id)).outcome.requirements.find((each) => each.id === "supported");
  expect(recipients(checked?.tool_calls)).toEqual([
    ["model", "code.run"],
    ["code", "fs.search"],
    ["code", "fs.read"],
  ]);
  for (const call of checked?.tool_calls ?? []) {
    expect(call.error ?? null).toBeNull();
  }
  for (const request of provider.received.slice(asked)) {
    expect(request.body).not.toContain("fs.extract");
  }

  const denied = stateFor("raw_pdf_denied", { tool: "fs.list" });
  const missing = { path: "/inputs/missing.pdf", view: "evidence" };
  const unavailable = ["WYRD_SPEC_400_VALIDATION", "workspace_missing"];
  const refusals = [
    [
      denied,
      { calls: RAW_CALLS },
      [
        [DENIED, undefined],
        [DENIED, undefined],
      ],
    ],
    [
      judge,
      {
        calls: [
          { tool: "fs.search", arguments: { ...RAW_SEARCH, ...missing } },
          { tool: "fs.read", arguments: missing },
        ],
      },
      [unavailable, unavailable],
    ],
    [
      judge,
      { calls: [{ tool: "fs.extract", arguments: { path: RAW_READ.path, output_path: "/work/policy.json" } }] },
      [["WYRD_AGENT_404_TOOL_NOT_IN_AGENT", undefined]],
    ],
    [judge, { calls: [], reference: "ref-0000000000000000-1" }, []],
  ] as const;
  for (const [state, script, expected] of refusals) {
    const before = provider.received.length;
    const refused = await state.run().observe.verify("raw-pdf-desk-check", {
      judge: script,
      policy: verify.File.path(file),
    });
    const judged = requirement(refused, "supported");
    expect(refused.outcome.verdict).toBe("inconclusive");
    expect(judged.outcome).toBe("inconclusive");
    expect(judged.citations ?? []).toEqual([]);
    expect(JSON.stringify(judged)).not.toContain(marker);
    const requests = provider.received.slice(before);
    const { returned } = pdfTurn(requests.at(-1)?.body ?? "");
    expect(returned.map((result) => [result.code, result.details?.rule])).toEqual(expected);
    for (const request of requests) {
      expect(request.body, "no refused path hands the marker to the model").not.toContain(marker);
    }
  }
});
