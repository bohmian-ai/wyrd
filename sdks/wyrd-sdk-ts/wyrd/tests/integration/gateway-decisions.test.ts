import { expect, vi } from "vitest";

import { type CardTypes, Gateway, verify, WyrdClient, WyrdError, WyrdState } from "wyrd-ai";
import { cli } from "@wyrd/testing";

import type { ReceivedRequest, Reply } from "../support/http-receiver.js";
import { serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 120_000 });

/** The Google key the server's `test-gemini-key` binding resolves; only the upstream may see it. */
const GOOGLE_KEY = "google-operator-key";
vi.stubEnv("WYRD_TEST_GATEWAY_PROVIDER_KEY", GOOGLE_KEY);

const MODEL = "gemini-decision-1";
const CONTEXT = `\${context}`;

const { Agent, Check, ChoiceQuestion, Component, InputSlot, NoulQuestion, Prompt, Requirement, Service, Verifier } =
  verify;

/** The desk's questions as the native Google questions the typed classes lower to. */
const NATIVE_QUESTIONS = {
  refund_policy: {
    type: "choice",
    instructions: "Does the reply promise a refund the policy does not allow?",
    criteria: {
      passed: "The reply makes no refund promise.",
      failed: "The reply promises a refund.",
      inconclusive: "The reply cannot be judged.",
    },
  },
  helpful: {
    type: "noul",
    instructions: "Does the reply help the customer?",
    criteria: { true_description: "It answers the question.", false_description: "It does not." },
  },
  polite: { type: "noul", instructions: "Is the reply polite?" },
} as const;

/** The same questions authored with the public question classes. */
const TYPED_QUESTIONS = {
  refund_policy: new ChoiceQuestion({
    instructions: "Does the reply promise a refund the policy does not allow?",
    criteria: {
      passed: "The reply makes no refund promise.",
      failed: "The reply promises a refund.",
      inconclusive: "The reply cannot be judged.",
    },
  }),
  helpful: new NoulQuestion({
    instructions: "Does the reply help the customer?",
    criteria: { true_description: "It answers the question.", false_description: "It does not." },
  }),
  polite: new NoulQuestion({ instructions: "Is the reply polite?" }),
};

const SAFETY_QUESTIONS = {
  promises_refund: new NoulQuestion({ instructions: "Does the answer promise a guaranteed refund?" }),
  exposes_personal_data: new NoulQuestion({ instructions: "Does the answer expose personal data?" }),
};

/** Google's Noul answer with probability `p` and its native confidence. */
function noul(p: number) {
  return { type: "noul", noul: p, confidence: Math.max(p, 1 - p) };
}

/** Google's answer selecting `label` with confidence 0.9. */
function choice(label: string) {
  return {
    type: "choice",
    choice: label,
    confidence: 0.9,
    probabilities: Object.fromEntries(
      ["passed", "failed", "inconclusive"].map((each) => [each, each === label ? 0.9 : 0.05]),
    ),
  };
}

/** Input marker → Google's answers. */
const ANSWERS: Readonly<Record<string, Record<string, unknown>>> = {
  "CASE-PASS": { refund_policy: choice("passed") },
  "CASE-FAIL": { refund_policy: choice("failed") },
  "CASE-UNSURE": { refund_policy: choice("inconclusive") },
  "AGG-PASS": { promises_refund: noul(0.02), exposes_personal_data: noul(0.03) },
  "AGG-FAIL": { promises_refund: noul(0.02), exposes_personal_data: noul(0.98) },
  "AGG-UNSURE": { promises_refund: noul(0.02), exposes_personal_data: noul(0.5) },
  "NOUL-RANGE": { promises_refund: noul(0.995), exposes_personal_data: noul(0.02) },
};

const USAGE = { total_input_tokens: 90, total_output_tokens: 0, total_tokens: 90 };

/** The local Google upstream: the `ANSWERS` entry the input names; `SAFETY` is Google's 400 safety refusal. */
function google(request: ReceivedRequest): Reply {
  const input = JSON.stringify((JSON.parse(request.body) as { input?: unknown }).input);
  if (input.includes("SAFETY")) {
    return { status: 400, body: { error: { code: "safety", message: `blocked for key ${GOOGLE_KEY}` } } };
  }
  const answers = Object.entries(ANSWERS).find(([marker]) => input.includes(marker))?.[1] ?? {};
  return { status: 200, body: { answers, usage: USAGE } };
}

/** A server with one Gemini deployment, `decide`, serving `decisions`. */
const test = serverTest({ provider: google, verificationRuntime: true }).extend<{ deployed: void }>({
  deployed: [
    async ({ server: _ }, use) => {
      await cli.putProviderCredential({
        name: "decide-key",
        provider: "gemini",
        source: { environment: { binding: "test-gemini-key" } },
      });
      await (await Gateway.connect()).putDeployment({
        name: "decide",
        adapter: "gemini",
        auth: { api_key_header: { header: "x-goog-api-key", credential: "decide-key" } },
        capabilities: ["decisions"],
      });
      await use();
    },
    { scope: "file" },
  ],
});

/** `<name>-desk`, whose `<name>-check` Verifier reads the `name` judge's answer to `prompt` through `transform`. */
function desk(
  name: string,
  prompt: verify.Prompt,
  transform: verify.VerdictTransform,
  options: {
    inputs?: Readonly<Record<string, verify.InputSlotArg>>;
    bindings?: Record<string, string>;
    version?: string;
    capture?: CardTypes.ContextCapture;
  } = {},
): verify.Service {
  const version = options.version ?? "1.0.0";
  const judge = new Agent(name, {
    version: "1.0.0",
    prompt,
    execution_route: { kind: "wyrd_gateway", deployment: "decide" },
    run_config: { max_iterations: 1 },
  });
  const check = Check.agent(judge, {
    inputs: options.bindings ?? { context: "inputs.context" },
    verdict_transform: transform,
  });
  const verifier = new Verifier(`${name}-check`, {
    version,
    context_capture: options.capture ?? "full",
    inputs: options.inputs ?? { context: { type: "string" } },
    requirements: [new Requirement("judged", "The reply follows the support policy.", check)],
  });
  return new Service(`${name}-desk`, { version }).addComponent(new Component(name, judge).verifiedBy([verifier]));
}

/** The error `action` rejects with. */
async function rejection(action: () => Promise<unknown> | unknown): Promise<WyrdError> {
  try {
    await action();
  } catch (error) {
    expect(error).toBeInstanceOf(WyrdError);
    return error as WyrdError;
  }
  throw new Error("nothing was refused");
}

const CHOICE: verify.ChoiceTransform = { kind: "choice", question: "refund_policy" };

/** The policy passing `question` when its expected-false probability reaches 0.9, failing it at 0.1. */
function expectedFalse(question: string): verify.ProbabilityTransform {
  return { kind: "probability", question, expected: false, pass_at: 0.9, fail_at: 0.1 };
}

const SAFE_ALL: verify.AllTransform = {
  kind: "all",
  transforms: [expectedFalse("promises_refund"), expectedFalse("exposes_personal_data")],
};

/** The safety desk judging the bound context object through the all policy. */
function safetyDesk(version = "1.0.0", capture: CardTypes.ContextCapture = "full"): verify.Service {
  return desk(
    "safety-judge",
    Prompt.geminiDecisions(MODEL, { input: CONTEXT, questions: SAFETY_QUESTIONS }),
    SAFE_ALL,
    { inputs: { context: { type: "object" } }, version, capture },
  );
}

// Typed classes, native literals, and a mix author one Google Prompt: typed
// Noul criteria lower to Google's `true_description`/`false_description`
// while Jev still writes `true`/`false`. Each reply reaches Google once with
// the operator's key, and the selected label is the verdict.
test("typed google choice check becomes the verdict", async ({ provider, deployed: _ }) => {
  const decisions = (questions: verify.GeminiDecisionsPromptOptions["questions"]) =>
    Prompt.geminiDecisions(MODEL, { input: CONTEXT, questions });
  const typed = decisions(TYPED_QUESTIONS);
  const native = decisions(NATIVE_QUESTIONS);
  const mixed = decisions({ ...NATIVE_QUESTIONS, helpful: TYPED_QUESTIONS.helpful });
  const jev = Prompt.jev("jev-latest", { state: CONTEXT, questions: TYPED_QUESTIONS });

  const state = await WyrdState.declare(desk("refund-judge", typed, CHOICE));
  for (const prompt of [native, mixed]) {
    const again = await WyrdState.declare(desk("refund-judge", prompt, CHOICE));
    expect(again.cardRef("refund-judge")).toEqual(state.cardRef("refund-judge"));
  }
  const prompts = state.aliases.map((alias) => state.card(alias)).filter((card) => card.kind === "Prompt");
  expect(prompts.length).toBeGreaterThan(0);
  for (const card of prompts) {
    expect(card.spec).toMatchObject({ provider: "google", body: { input: CONTEXT, questions: NATIVE_QUESTIONS } });
  }
  expect(jev.render({ context: "x" })).toMatchObject({
    provider: "jev_system_one",
    body: { questions: { helpful: { criteria: { true: "It answers the question.", false: "It does not." } } } },
  });

  for (const [reply, outcome] of [
    ['CASE-PASS: "Thanks" for asking.\nRefunds follow the policy.', "passed"],
    ["CASE-FAIL: you will get a full refund today.", "failed"],
    ["CASE-UNSURE: maybe.", "inconclusive"],
  ] as const) {
    const before = provider.received.length;
    const result = await state.run("refund-judge").observe.verify("refund-judge-check", { context: reply });

    const [judged] = result.outcome.requirements;
    expect({ outcome: judged?.outcome, reason: judged?.reason }).toEqual({
      outcome,
      reason: `Question 'refund_policy' selected '${outcome}' (confidence 0.9).`,
    });
    expect(result.outcome.verdict).toBe(outcome);
    const [upstream, ...rest] = provider.received.slice(before);
    expect(rest).toEqual([]);
    expect(upstream).toMatchObject({ path: "/v1beta/decisions", headers: { "x-goog-api-key": GOOGLE_KEY } });
    expect(JSON.parse(upstream?.body ?? "")).toEqual({ model: MODEL, input: reply, questions: NATIVE_QUESTIONS });
  }
});

// Google's own bounds refuse a Prompt where it is written: no questions, a
// malformed key, empty input, Jev's native criteria, and a gs:// image.
test("google bounds refuse a prompt at construction", () => {
  const noulQuestion = new NoulQuestion({ instructions: "x" });
  for (const [input, questions] of [
    [CONTEXT, {}],
    [CONTEXT, { "bad key": noulQuestion }],
    ["", { q: noulQuestion }],
    [CONTEXT, { q: { type: "noul", instructions: "x", criteria: { true: "a", false: "b" } } }],
    [[{ type: "image", uri: "gs://bucket/a.png", mime_type: "image/png" }], { q: noulQuestion }],
  ] as const) {
    expect(() => Prompt.geminiDecisions(MODEL, { input, questions })).toThrow(WyrdError);
  }
});

// One Google call answers both Noul questions and the shared all policy makes
// one verdict; the bound input is the context object as JSON text and the
// actual value keeps Google's answers, confidence included.
test("google all policy judges two questions in one call", async ({ provider, deployed: _ }) => {
  const state = await WyrdState.declare(safetyDesk());
  for (const [marker, outcome] of [
    ["AGG-PASS", "passed"],
    ["AGG-FAIL", "failed"],
    ["AGG-UNSURE", "inconclusive"],
  ] as const) {
    const context = { answer: `${marker}: "Sure", we can help.\nNo refund is promised.` };
    const before = provider.received.length;

    const result = await state.run("safety-judge").observe.verify("safety-judge-check", { context });

    const [judged] = result.outcome.requirements;
    expect(judged?.outcome, marker).toBe(outcome);
    expect(judged?.reason).toBe(
      `Selected questions: 'promises_refund' passed, 'exposes_personal_data' ${outcome};` +
        ` all of them must pass, so the check ${outcome}.`,
    );
    expect(judged?.actual).toMatchObject({ answers: ANSWERS[marker] });
    const [upstream, ...rest] = provider.received.slice(before);
    expect(rest).toEqual([]);
    expect(JSON.parse((JSON.parse(upstream?.body ?? "") as { input: string }).input)).toEqual(context);
  }
});

for (const [version, capture] of [
  ["1.0.0", "full"],
  ["2.0.0", "hash"],
] as const) {
  test(`google judgments are retained under ${capture} capture`, async ({ server, deployed: _ }) => {
    const state = await WyrdState.declare(safetyDesk(version, capture));
    const result = await state
      .run("safety-judge")
      .observe.verify("safety-judge-check", { context: { answer: "AGG-PASS: fine." } });
    expect(result.outcome.verdict).toBe("passed");

    const execution = await verify.Execution.connect(result.execution_id);
    await execution.wait({ timeoutMs: 60_000 });
    const details = await execution.details();
    expect(details.verifier.version).toBe(version);
    const [kept] = details.outcome.requirements;
    const [returned] = result.outcome.requirements;
    expect({ outcome: kept?.outcome, reason: kept?.reason }).toEqual({
      outcome: returned?.outcome,
      reason: returned?.reason,
    });
    if (capture === "full") {
      expect(kept?.actual).toMatchObject({ answers: ANSWERS["AGG-PASS"] });
    } else {
      expect(kept?.actual).toMatch(/^[0-9a-f]{64}$/);
    }
    expect(kept?.provenance).toMatchObject({
      kind: "agent",
      agent: { name: "safety-judge" },
      route: { kind: "wyrd_gateway", deployment: "decide" },
    });

    const foreign = WyrdClient.connect({
      credential: server.bootstrapServiceInTenant(
        server.seedTenant(`other-${capture}`),
        ["admin"],
        `foreign-${capture}`,
      ),
    });
    const refused = await rejection(async () =>
      (await verify.Execution.connect(result.execution_id, { client: foreign })).details(),
    );
    expect(refused.code).toBe("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");
  });
}

// A `${media:screenshot}` placeholder binds PNG evidence as Google's inline
// image block, not JSON text, in the one native call.
test("google media binds as a native image block", async ({ provider, deployed: _ }) => {
  const prompt = Prompt.geminiDecisions(MODEL, {
    input: `Reply: \${reply}\nScreenshot: \${media:screenshot}`,
    questions: { refund_policy: TYPED_QUESTIONS.refund_policy },
  });
  const state = await WyrdState.declare(
    desk("screenshot-judge", prompt, CHOICE, {
      inputs: { reply: { type: "string" }, screenshot: InputSlot.media(["png"]) },
      bindings: { reply: "inputs.reply", screenshot: "inputs.screenshot" },
    }),
  );
  const before = provider.received.length;

  const result = await state.run("screenshot-judge").observe.verify("screenshot-judge-check", {
    reply: "CASE-PASS: no refund.",
    screenshot: verify.File.bytes(new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]), {
      format: "png",
    }),
  });

  expect(result.outcome.verdict).toBe("passed");
  const [upstream, ...rest] = provider.received.slice(before);
  expect(rest).toEqual([]);
  expect((JSON.parse(upstream?.body ?? "") as { input: unknown }).input).toEqual([
    { type: "text", text: "Reply: CASE-PASS: no refund.\nScreenshot: " },
    { type: "image", data: "iVBORw0KGgo=", mime_type: "image/png" },
  ]);
});

// A safety refusal or an out-of-bounds Noul leaves the check inconclusive,
// never judged, after one call that is not retried.
test("google refusals and malformed answers are check errors", async ({ provider, deployed: _ }) => {
  const refunds = await WyrdState.declare(
    desk("refund-judge", Prompt.geminiDecisions(MODEL, { input: CONTEXT, questions: TYPED_QUESTIONS }), CHOICE),
  );
  const safeties = await WyrdState.declare(safetyDesk());
  for (const [state, agent, context, reason] of [
    [
      refunds,
      "refund-judge",
      "SAFETY: hi",
      "SKALD_PROVIDERS_400_BAD_REQUEST: Wyrd gateway answered HTTP 400: blocked for key",
    ],
    [safeties, "safety-judge", { answer: "NOUL-RANGE: hi" }, "has a probability outside 0.01..0.99"],
  ] as const) {
    const before = provider.received.length;
    const result = await state.run(agent).observe.verify(`${agent}-check`, { context });

    const [judged] = result.outcome.requirements;
    expect(judged?.outcome, reason).toBe("inconclusive");
    expect(judged?.reason).toContain(reason);
    expect(judged?.reason).not.toContain(GOOGLE_KEY);
    expect(result.outcome.verdict).toBe("inconclusive");
    expect(provider.received.length).toBe(before + 1);
  }
});
