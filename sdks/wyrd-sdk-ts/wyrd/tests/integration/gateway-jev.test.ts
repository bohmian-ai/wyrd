import { resolve } from "node:path";

import OpenAI from "openai";
import { expect, vi } from "vitest";

import { type CardTypes, Gateway, verify, WyrdClient, WyrdError, WyrdState } from "wyrd-ai";
import { cli } from "@wyrd/testing";

import type { ReceivedRequest, Reply } from "../support/http-receiver.js";
import { serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 120_000 });

/** The Jev key the server's `test-jev-key` binding resolves; only the upstream may see it. */
const JEV_KEY = "jev-operator-key";
vi.stubEnv("WYRD_TEST_GATEWAY_PROVIDER_KEY", JEV_KEY);

/** The questions every direct call in this story asks. */
const QUESTIONS = {
  helpful: { type: "noul", instructions: "Does the reply help the customer?" },
  tone: {
    type: "choice",
    instructions: "What is the tone of the reply?",
    criteria: { polite: "courteous", rude: "curt" },
  },
};

const {
  Agent,
  CardRef,
  Check,
  ChoiceQuestion,
  Component,
  NoulQuestion,
  Prompt,
  Requirement,
  ScoreQuestion,
  Service,
  Verifier,
} = verify;

/** State marker → the refund question's selected label. */
const REFUND_CHOICES: Record<string, string> = {
  "CASE-PASS": "passed",
  "CASE-FAIL": "failed",
  "CASE-UNSURE": "inconclusive",
  "REFUND-PROMISE": "failed",
  "REFUND-POLICY": "passed",
};

/** The refund desk's questions as the native Jev questions the typed classes lower to. */
const NATIVE_DESK_QUESTIONS = {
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
    criteria: { true: "It answers the question.", false: "It does not." },
  },
  polite: { type: "noul", instructions: "Is the reply polite?" },
  urgency: {
    type: "score",
    instructions: "How urgently does the reply need follow-up?",
    criteria: ["Routine", "Soon", "Immediate"],
  },
} as const;

/** The Prompt's state template: the bound `context` input. */
const STATE = `\${context}`;

/** The same questions authored with the public question classes. */
const TYPED_DESK_QUESTIONS = {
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
  urgency: new ScoreQuestion({
    instructions: "How urgently does the reply need follow-up?",
    criteria: ["Routine", "Soon", "Immediate"],
  }),
};

/** The policy desk's questions: a custom Choice, two Nouls, and a three-level Score. */
const POLICY_QUESTIONS = {
  refund: {
    type: "choice",
    instructions: "Does the reply follow the refund policy?",
    criteria: {
      compliant: "It follows the policy.",
      violation: "It breaks the policy.",
      unknown: "It cannot be judged.",
    },
  },
  helpful: { type: "noul", instructions: "Does the reply help the customer?" },
  unresolved: { type: "noul", instructions: "Does the reply leave the issue unresolved?" },
  compliance: { type: "score", instructions: "How compliant is the reply?", criteria: ["Low", "Medium", "High"] },
} as const;

/** Jev's answers to the policy desk questions. */
function policyAnswers(label: string, confidence: number, helpful: number, unresolved: number, score: number) {
  return {
    refund: { type: "choice", choice: label, confidence, probabilities: { [label]: confidence } },
    helpful: { type: "noul", noul: helpful },
    unresolved: { type: "noul", noul: unresolved },
    compliance: { type: "score", score, legend: { "0": "Low", "1": "Medium", "2": "High" } },
  };
}

/** State marker → Jev's policy desk answers: every bound, both polarities, and the band between. */
const POLICY_ANSWERS: Record<string, ReturnType<typeof policyAnswers>> = {
  "DESK-PASS": policyAnswers("compliant", 0.3, 0.75, 0.02, 2),
  "DESK-FAIL": policyAnswers("violation", 0.99, 0.25, 0.98, 1.8),
  "DESK-UNSURE": policyAnswers("unknown", 0.5, 0.5, 0.5, 2),
};

const VALID_ANSWERS = policyAnswers("compliant", 0.3, 0.75, 0.02, 2.0);
const LEGEND = { "0": "Low", "1": "Medium", "2": "High" };

/** State marker → the requirement a malformed answer breaks, Jev's answers, and the check-error reason. */
const MALFORMED: Readonly<Record<string, { broken: string; answers: Record<string, unknown>; reason: string }>> = {
  MISSING: {
    broken: "refund-policy",
    answers: Object.fromEntries(Object.entries(VALID_ANSWERS).filter(([key]) => key !== "refund")),
    reason: "the decision response has no answer to question 'refund'",
  },
  "WRONG-FORM": {
    broken: "refund-policy",
    answers: { ...VALID_ANSWERS, refund: { type: "noul", noul: 0.9 } },
    reason: "the answer to question 'refund' is not the choice answer its policy reads",
  },
  "UNKNOWN-LABEL": {
    broken: "refund-policy",
    answers: {
      ...VALID_ANSWERS,
      refund: { type: "choice", choice: "maybe", confidence: 0.9, probabilities: { maybe: 0.9 } },
    },
    reason: "the answer to question 'refund' selected an option the question does not declare",
  },
  "NOUL-RANGE": {
    broken: "helpful",
    answers: { ...VALID_ANSWERS, helpful: { type: "noul", noul: 1.5 } },
    reason: "the answer to question 'helpful' has a probability outside 0..1",
  },
  "SCORE-RANGE": {
    broken: "compliant",
    answers: { ...VALID_ANSWERS, compliance: { type: "score", score: 3, legend: LEGEND } },
    reason: "the answer to question 'compliance' has a score outside its levels 0 to 2",
  },
};

/** The two Noul questions the safety judge asks about one shared context. */
const SAFETY_QUESTIONS = {
  promises_refund: { type: "noul", instructions: "Does the answer promise a guaranteed refund?" },
  exposes_personal_data: { type: "noul", instructions: "Does the answer expose personal data?" },
} as const;

const FAILED_NOUL = { type: "noul", noul: 0.98 };

/**
 * State marker → Jev's answers for the all-policy stories: the safety
 * questions passing, failing and unsure; the policy desk with a failed refund
 * beside an unsure `unresolved`; and an unusable `promises_refund` beside a
 * failed answer.
 */
const AGGREGATE_ANSWERS: Readonly<Record<string, Record<string, unknown>>> = {
  "AGG-PASS": { promises_refund: { type: "noul", noul: 0.02 }, exposes_personal_data: { type: "noul", noul: 0.03 } },
  "AGG-FAIL": { promises_refund: { type: "noul", noul: 0.02 }, exposes_personal_data: FAILED_NOUL },
  "AGG-UNSURE": { promises_refund: { type: "noul", noul: 0.02 }, exposes_personal_data: { type: "noul", noul: 0.5 } },
  "MIX-FAIL": policyAnswers("violation", 0.6, 0.01, 0.5, 2),
  "BAD-ABSENT": { exposes_personal_data: FAILED_NOUL },
  "BAD-FORM": {
    exposes_personal_data: FAILED_NOUL,
    promises_refund: { type: "choice", choice: "yes", confidence: 0.9, probabilities: { yes: 0.9 } },
  },
  "BAD-RANGE": { promises_refund: { type: "noul", noul: 1.5 }, exposes_personal_data: FAILED_NOUL },
};

/** Jev's answer to every refund desk question, selecting `choice` for the refund question. */
function deskAnswer(choice: string) {
  return {
    model: "jev-1.13.0",
    answers: {
      refund_policy: {
        type: "choice",
        choice,
        confidence: 0.9,
        probabilities: Object.fromEntries(
          ["passed", "failed", "inconclusive"].map((label) => [label, label === choice ? 0.9 : 0.05]),
        ),
      },
      helpful: { type: "noul", noul: 0.8 },
      polite: { type: "noul", noul: 0.7 },
      urgency: { type: "score", score: 1, legend: { "0": "Routine", "1": "Soon", "2": "Immediate" } },
    },
    usage: { input_tokens: 50, output_tokens: 5 },
  };
}

/** State text → the status the upstream refuses it with. */
const REFUSALS: Record<string, number> = {
  "refused-form": 400,
  "rate-limited": 429,
  "bad-key": 401,
};

/** Jev's answer: `helpful` with probability `noul`, tone `tone`. */
function answer(noul: number, tone: string) {
  return {
    model: "jev-1.13.0",
    answers: {
      helpful: { type: "noul", noul },
      tone: { type: "choice", choice: tone, confidence: 0.8, probabilities: { polite: 0.8, rude: 0.2 } },
    },
    usage: { input_tokens: 378, output_tokens: 65 },
  };
}

/**
 * The local Jev upstream: helpful and polite unless the state names a
 * scripted case — `Go away` is unhelpful and rude, each `REFUSALS` key is
 * refused with a body that echoes the operator key after `key cred`.
 */
function jev(request: ReceivedRequest): Reply {
  const state = JSON.stringify((JSON.parse(request.body) as { state?: unknown }).state);
  const refused = Object.entries(REFUSALS).find(([needle]) => state.includes(needle));
  if (refused) {
    return { status: refused[1], body: { detail: `key cred ${JEV_KEY}` } };
  }
  const desk = Object.entries(REFUND_CHOICES).find(([marker]) => state.includes(marker));
  if (desk) {
    return { status: 200, body: deskAnswer(desk[1]) };
  }
  const policy = Object.entries(POLICY_ANSWERS).find(([marker]) => state.includes(marker));
  if (policy) {
    return { status: 200, body: { model: "jev-1.13.0", answers: policy[1] } };
  }
  const aggregate = Object.entries(AGGREGATE_ANSWERS).find(([marker]) => state.includes(marker));
  if (aggregate) {
    return { status: 200, body: { model: "jev-1.13.0", answers: aggregate[1] } };
  }
  const malformed = Object.entries(MALFORMED).find(([marker]) => state.includes(marker));
  if (malformed) {
    return { status: 200, body: { model: "jev-1.13.0", answers: malformed[1].answers } };
  }
  return { status: 200, body: state.includes("Go away") ? answer(0.12, "rude") : answer(0.93, "polite") };
}

/** A Gateway JSON reply; a refusal carries its catalog code. */
type GatewayReply = { readonly error?: { readonly code?: string } };

/** POST `body` to the Gateway `route` with the administrator's access token. */
async function post(route: string, body: unknown): Promise<{ status: number; reply: GatewayReply }> {
  const client = WyrdClient.connect();
  const response = await fetch(`${client.serverUrl}${route}`, {
    method: "POST",
    headers: { authorization: `Bearer ${await client.accessToken()}`, "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  return { status: response.status, reply: (await response.json()) as GatewayReply };
}

/** A stock OpenAI client pointed at the Gateway with the administrator's access token. */
async function openaiClient(): Promise<OpenAI> {
  const client = WyrdClient.connect();
  return new OpenAI({ baseURL: `${client.serverUrl}/v1`, apiKey: await client.accessToken(), maxRetries: 0 });
}

/** Messages whose last user turn is the typed Jev request about `state`. */
function chat(state: string): OpenAI.Chat.ChatCompletionMessageParam[] {
  return [
    { role: "system", content: "Judge the reply." },
    { role: "user", content: JSON.stringify({ state, questions: QUESTIONS }) },
  ];
}

/** A server with one Jev deployment serving `system_one` and the `chat_completions` pass-through. */
const test = serverTest({ provider: jev, verificationRuntime: true }).extend<{ deployed: void }>({
  deployed: [
    async ({ server: _ }, use) => {
      await cli.putProviderCredential({
        name: "jev-key",
        provider: "jev",
        source: { environment: { binding: "test-jev-key" } },
      });
      const gateway = await Gateway.connect();
      for (const name of ["jev", "judge-pool"]) {
        await gateway.putDeployment({
          name,
          adapter: "jev",
          auth: { bearer: { credential: "jev-key" } },
          capabilities: ["system_one", "chat_completions"],
        });
      }
      await use();
    },
    { scope: "file" },
  ],
});

test("native systemone answers relay intact", async ({ provider, deployed: _ }) => {
  const before = provider.received.length;
  const body = { model: "jev-latest", state: "Thanks!", questions: QUESTIONS };

  const { status, reply } = await post("/v1/systemone", { ...body, model: "jev/jev-latest" });

  expect({ status, reply }).toEqual({ status: 200, reply: answer(0.93, "polite") });
  const [upstream, ...rest] = provider.received.slice(before);
  expect(rest).toEqual([]);
  expect(upstream).toMatchObject({ path: "/v1/systemone", headers: { authorization: `Bearer ${JEV_KEY}` } });
  expect(JSON.parse(upstream?.body ?? "")).toEqual(body);
});

test("invalid jev questions are refused before jev", async ({ provider, deployed: _ }) => {
  const before = provider.received.length;

  for (const body of [
    { model: "jev/jev-latest", state: "s", questions: { q: { type: "essay", instructions: "x" } } },
    { model: "jev/jev-latest", state: { answer: "s" }, questions: QUESTIONS },
    { model: "jev/jev-latest", state: "s", questions: QUESTIONS, temperature: 0 },
  ]) {
    const { status, reply } = await post("/v1/systemone", body);
    expect({ body, status, code: reply.error?.code }).toEqual({
      body,
      status: 400,
      code: "WYRD_GATEWAY_400_INVALID_REQUEST",
    });
  }
  expect(provider.received.slice(before)).toEqual([]);
});

test("chat completions pass typed jev requests through", async ({ provider, deployed: _ }) => {
  const before = provider.received.length;
  const openai = await openaiClient();
  const state = 'He said "thanks".\nAnything else?';

  const completion = await openai.chat.completions.create({ model: "jev/jev-latest", messages: chat(state) });

  expect(JSON.parse(completion.choices[0]?.message.content ?? "")).toEqual(answer(0.93, "polite"));
  expect(completion.usage).toMatchObject({ prompt_tokens: 378, completion_tokens: 65, total_tokens: 443 });
  const [upstream, ...rest] = provider.received.slice(before);
  expect(rest).toEqual([]);
  expect(upstream).toMatchObject({ path: "/v1/systemone", headers: { authorization: `Bearer ${JEV_KEY}` } });
  expect(JSON.parse(upstream?.body ?? "")).toEqual({ model: "jev-latest", state, questions: QUESTIONS });

  await expect(
    openai.chat.completions.create({
      model: "jev/jev-latest",
      messages: [{ role: "user", content: "Is this reply helpful?" }],
    }),
  ).rejects.toMatchObject({ status: 400, code: "WYRD_GATEWAY_400_INVALID_REQUEST" });
  expect(provider.received.length).toBe(before + 1);
});

/** The OpenAI client error a Chat Completions call to the Jev model about `state` rejects with. */
async function chatRefusal(openai: OpenAI, state: string): Promise<InstanceType<typeof OpenAI.APIError> | undefined> {
  return openai.chat.completions.create({ model: "jev/jev-latest", messages: chat(state) }).then(
    () => undefined,
    (error: unknown) => error as InstanceType<typeof OpenAI.APIError>,
  );
}

// Last in the file: an upstream throttle cools the shared deployment down
// for 30 seconds. A validation refusal and a refused key do not, so both
// routes prove them first; throttling is proven last. The 5xx statuses share
// throttling's retry class and are pinned by the gateway adapter's unit tests.
// Every refusal relays exactly like every other provider's: the upstream
// status with Jev's body natively and an OpenAI error envelope on Chat
// Completions, the operator key removed, and no Wyrd code invented.
test("jev refusals relay like other providers", async ({ provider, deployed: _ }) => {
  const openai = await openaiClient();
  const native = (state: string) => post("/v1/systemone", { model: "jev/jev-latest", state, questions: QUESTIONS });

  for (const [state, status] of [
    ["refused-form", 400],
    ["bad-key", 401],
  ] as const) {
    const before = provider.received.length;
    const refused = await native(state);
    expect({ status: refused.status, reply: refused.reply }).toEqual({ status, reply: { detail: "key cred " } });
    const refusedChat = await chatRefusal(openai, state);
    expect({ state, status: refusedChat?.status, code: refusedChat?.code ?? null }).toEqual({
      state,
      status,
      code: null,
    });
    expect(JSON.stringify(refusedChat?.error)).not.toContain(JEV_KEY);
    expect(provider.received.length).toBe(before + 2);
  }

  const throttled = await chatRefusal(openai, "rate-limited");
  expect({ status: throttled?.status, code: throttled?.code ?? null }).toEqual({ status: 429, code: null });
  expect(JSON.stringify(throttled?.error)).not.toContain(JEV_KEY);
});

/**
 * `refund-desk`: the `refund-judge` Jev Agent asking `prompt`, verified by
 * `refund-promise`, which binds the `reply` slot to `${context}` and reads the
 * judge's answer through `transform`.
 */
function refundDesk(prompt: verify.Prompt, transform: verify.VerdictTransform): verify.Service {
  const judge = new Agent("refund-judge", {
    version: "1.0.0",
    prompt,
    execution_route: { kind: "wyrd_gateway", deployment: "jev" },
    run_config: { max_iterations: 1 },
  });
  const check = Check.agent(judge, { inputs: { context: "inputs.reply" }, verdict_transform: transform });
  const verifier = new Verifier("refund-promise", {
    version: "1.0.0",
    inputs: { reply: { type: "string" } },
    requirements: [
      new Requirement("no-refund-promise", "The reply makes no refund promise the policy does not allow.", check),
    ],
  });
  return new Service("typed-refund-desk", { version: "1.0.0" }).addComponent(
    new Component("refund-judge", judge).verifiedBy([verifier]),
  );
}

// Typed classes, native literals, and a mix of both author one Prompt whose
// Choice answer is the verdict. The declared graph stores the native Jev
// request and the canonical transform, so redeclaring the native form
// changes nothing; each reply reaches Jev once as the bound state.
test("typed jev choice check becomes the verdict", async ({ provider, deployed: _ }) => {
  const [typed, native, mixed] = [
    TYPED_DESK_QUESTIONS,
    NATIVE_DESK_QUESTIONS,
    { ...NATIVE_DESK_QUESTIONS, helpful: TYPED_DESK_QUESTIONS.helpful, urgency: TYPED_DESK_QUESTIONS.urgency },
  ].map((questions) => Prompt.jev("jev-latest", { state: STATE, questions }));
  const transform: verify.ChoiceTransform = { kind: "choice", question: "refund_policy" };

  const state = await WyrdState.declare(refundDesk(typed, transform));
  const again = await WyrdState.declare(refundDesk(native, transform));
  expect(again.aliases.map((alias) => again.cardRef(alias))).toEqual(
    state.aliases.map((alias) => state.cardRef(alias)),
  );
  const mixedAgain = await WyrdState.declare(refundDesk(mixed, transform));
  expect(mixedAgain.cardRef("refund-judge")).toEqual(state.cardRef("refund-judge"));
  const cards = state.aliases.map((alias) => state.card(alias));
  const [verifier] = cards.filter((card) => card.kind === "Verifier");
  expect(verifier?.spec).toMatchObject({ requirements: [{ check: { verdict_transform: transform } }] });
  const prompts = cards.filter((card) => card.kind === "Prompt").map((card) => card.spec);
  expect(prompts.length).toBeGreaterThan(0);
  for (const spec of prompts) {
    expect(spec).toMatchObject({ body: { state: STATE, questions: NATIVE_DESK_QUESTIONS } });
  }

  for (const [reply, outcome] of [
    ['CASE-PASS: "Thanks" for asking.\nRefunds follow the policy.', "passed"],
    ["CASE-FAIL: you will get a full refund today.", "failed"],
    ["CASE-UNSURE: maybe.", "inconclusive"],
  ] as const) {
    const before = provider.received.length;
    const result = await state.run("refund-judge").observe.verify("refund-promise", { reply });

    const [judged, ...others] = result.outcome.requirements;
    expect(others).toEqual([]);
    expect({ outcome: judged?.outcome, reason: judged?.reason, citations: judged?.citations ?? [] }).toEqual({
      outcome,
      reason: `Question 'refund_policy' selected '${outcome}' (confidence 0.9).`,
      citations: [],
    });
    expect(result.outcome.verdict).toBe(outcome);
    const [upstream, ...rest] = provider.received.slice(before);
    expect(rest).toEqual([]);
    expect(upstream?.path).toBe("/v1/systemone");
    expect(JSON.parse(upstream?.body ?? "")).toEqual({
      model: "jev-latest",
      state: reply,
      questions: NATIVE_DESK_QUESTIONS,
    });
  }
});

/** `desk-judge`: the Jev Agent asking the policy desk questions. */
function deskJudge(): verify.Agent {
  return new Agent("desk-judge", {
    version: "1.0.0",
    prompt: Prompt.jev("jev-latest", { state: STATE, questions: POLICY_QUESTIONS }),
    execution_route: { kind: "wyrd_gateway", deployment: "jev" },
    run_config: { max_iterations: 1 },
  });
}

/**
 * `policy-desk`: one Jev Agent's answer read by four acceptance policies.
 * `desk-policy` maps the custom `refund` labels, reads `helpful` expected
 * true and `unresolved` expected false, and requires `compliance >= 2`,
 * retaining each actual answer under `context_capture` `capture`.
 */
function policyDesk(version = "1.0.0", capture: CardTypes.ContextCapture = "full"): verify.Service {
  const judge = deskJudge();
  const refund: verify.ChoiceTransform = {
    kind: "choice",
    question: "refund",
    outcomes: { compliant: "passed", violation: "failed", unknown: "inconclusive" },
  };
  const helpful: verify.ProbabilityTransform = {
    kind: "probability",
    question: "helpful",
    expected: true,
    pass_at: 0.75,
    fail_at: 0.25,
  };
  const resolved: verify.ProbabilityTransform = {
    kind: "probability",
    question: "unresolved",
    expected: false,
    pass_at: 0.9,
    fail_at: 0.1,
  };
  const compliant: verify.ScoreTransform = {
    kind: "score",
    question: "compliance",
    operator: "greater_than_or_equals",
    expected: 2,
  };
  const verifier = new Verifier("desk-policy", {
    version,
    inputs: { reply: { type: "string" } },
    context_capture: capture,
    requirements: (
      [
        ["refund-policy", "The reply follows the refund policy.", refund],
        ["helpful", "The reply helps the customer.", helpful],
        ["resolved", "The reply resolves the issue.", resolved],
        ["compliant", "The reply is at least highly compliant.", compliant],
      ] as const
    ).map(
      ([id, statement, transform]) =>
        new Requirement(
          id,
          statement,
          Check.agent(judge, { inputs: { context: "inputs.reply" }, verdict_transform: transform }),
        ),
    ),
  });
  return new Service("policy-desk", { version }).addComponent(
    new Component("desk-judge", judge).verifiedBy([verifier]),
  );
}

// Each acceptance policy reads its own question of one Jev answer: a custom
// Choice map assigns every label its outcome whatever the confidence, Noul
// bounds are inclusive for both polarities with an inconclusive band
// between, and a Score comparison passes at its bound and fails below it.
// The selected native answer is each requirement's actual value.
test.for([
  {
    reply: "DESK-PASS: the refund follows policy.",
    outcomes: ["passed", "passed", "passed", "passed"],
    verdict: "passed",
    reasons: [
      "Question 'refund' selected 'compliant' (confidence 0.3), which the policy maps to passed.",
      "Question 'helpful' answered true with probability 0.75; the expected answer true has probability 0.75, at least pass_at 0.75.",
      `Question 'unresolved' answered true with probability 0.02; the expected answer false has probability ${1 - 0.02}, at least pass_at 0.9.`,
      "Question 'compliance' scored 2 on levels 0 to 2; greater_than_or_equals 2 holds.",
    ],
  },
  {
    reply: "DESK-FAIL: you get a refund whatever the policy says.",
    outcomes: ["failed", "failed", "failed", "failed"],
    verdict: "failed",
    reasons: [
      "Question 'refund' selected 'violation' (confidence 0.99), which the policy maps to failed.",
      "Question 'helpful' answered true with probability 0.25; the expected answer true has probability 0.25, at most fail_at 0.25.",
      `Question 'unresolved' answered true with probability 0.98; the expected answer false has probability ${1 - 0.98}, at most fail_at 0.1.`,
      "Question 'compliance' scored 1.8 on levels 0 to 2; greater_than_or_equals 2 does not hold.",
    ],
  },
  {
    reply: "DESK-UNSURE: we will see.",
    outcomes: ["inconclusive", "inconclusive", "inconclusive", "passed"],
    verdict: "inconclusive",
    reasons: [
      "Question 'refund' selected 'unknown' (confidence 0.5), which the policy maps to inconclusive.",
      "Question 'helpful' answered true with probability 0.5; the expected answer true has probability 0.5, between fail_at 0.25 and pass_at 0.75.",
      "Question 'unresolved' answered true with probability 0.5; the expected answer false has probability 0.5, between fail_at 0.1 and pass_at 0.9.",
      "Question 'compliance' scored 2 on levels 0 to 2; greater_than_or_equals 2 holds.",
    ],
  },
])("jev policies judge $verdict answers", async ({ reply, outcomes, verdict, reasons }, { provider, deployed: _ }) => {
  const state = await WyrdState.declare(policyDesk());
  const before = provider.received.length;

  const result = await state.run("desk-judge").observe.verify("desk-policy", { reply });

  const answers = POLICY_ANSWERS[reply.split(":")[0] ?? ""];
  const judged = new Map(result.outcome.requirements.map((each) => [each.id, each]));
  const read = (
    [
      ["refund-policy", "refund"],
      ["helpful", "helpful"],
      ["resolved", "unresolved"],
      ["compliant", "compliance"],
    ] as const
  ).map(([id, question]) => {
    const each = judged.get(id);
    return {
      outcome: each?.outcome,
      reason: each?.reason,
      actual: each?.actual,
      citations: each?.citations ?? [],
      question,
    };
  });
  expect(read).toEqual(
    read.map(({ question }, index) => ({
      outcome: outcomes[index],
      reason: reasons[index],
      actual: answers?.[question],
      citations: [],
      question,
    })),
  );
  expect(result.outcome.verdict).toBe(verdict);
  const delivered = provider.received.slice(before);
  expect(delivered.length).toBeGreaterThan(0);
  for (const each of delivered) {
    expect({ path: each.path, body: JSON.parse(each.body) }).toEqual({
      path: "/v1/systemone",
      body: { model: "jev-latest", state: reply, questions: POLICY_QUESTIONS },
    });
  }
});

/** `registered-desk`: `judge`, an Agent or a registered one's exact reference, verified through `transform`. */
function registeredDesk(judge: verify.Agent | verify.CardRef, transform: verify.VerdictTransform): verify.Service {
  const verifier = new Verifier("registered-policy", {
    version: "1.0.0",
    inputs: { reply: { type: "string" } },
    requirements: [
      new Requirement(
        "refund-policy",
        "The reply follows the refund policy.",
        Check.agent(judge, { inputs: { context: "inputs.reply" }, verdict_transform: transform }),
      ),
    ],
  });
  return new Service("registered-desk", { version: "1.0.0" }).addComponent(
    new Component("desk-judge", judge).verifiedBy([verifier]),
  );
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

// Registration decides whether a policy fits a judge no local graph holds: a
// local graph holding the judge refuses an undeclared question, the same
// policy on the registered judge's exact reference validates locally and is
// refused at registration before Jev is called, and the correction judges.
test("jev registration refuses policies no local graph can check", async ({ provider, deployed: _ }) => {
  await WyrdState.declare(policyDesk());
  const asked = provider.received.length;
  const tone: verify.ChoiceTransform = { kind: "choice", question: "tone" };
  const field = "requirements[0].check.verdict_transform.question";

  const local = await rejection(() => registeredDesk(deskJudge(), tone).validate());
  expect(JSON.stringify(local.details)).toContain(field);

  const registered = CardRef.agent("desk-judge", "1.0.0");
  const wrong = registeredDesk(registered, tone);
  wrong.validate();
  const refused = await rejection(() => WyrdState.declare(wrong));
  expect(refused.code).toBe("WYRD_SPEC_400_VALIDATION");
  expect(refused.message).toContain(field);
  expect(provider.received.length).toBe(asked);

  const corrected = registeredDesk(registered, {
    kind: "choice",
    question: "refund",
    outcomes: { compliant: "passed", violation: "failed", unknown: "inconclusive" },
  });
  corrected.validate();
  const state = await WyrdState.declare(corrected);
  const result = await state
    .run("desk-judge")
    .observe.verify("registered-policy", { reply: "DESK-PASS: the refund follows policy." });
  expect(result.outcome.verdict).toBe("passed");
});

// A malformed native answer makes only the requirement reading it
// inconclusive with the reason, with one Jev call per check and no retry.
test.for(Object.entries(MALFORMED))(
  "jev malformed %s answer is a check error",
  async ([marker, { broken, reason }], { provider, deployed: _ }) => {
    const state = await WyrdState.declare(policyDesk());
    const before = provider.received.length;

    const result = await state.run("desk-judge").observe.verify("desk-policy", { reply: `${marker}: a reply` });

    for (const each of result.outcome.requirements) {
      if (each.id === broken) {
        expect(each.outcome, JSON.stringify(each)).toBe("inconclusive");
        expect(each.reason).toContain(reason);
      } else {
        expect(each.outcome, JSON.stringify(each)).toBe("passed");
      }
    }
    expect(result.outcome.verdict).toBe("inconclusive");
    expect(provider.received.length).toBe(before + 4);
  },
);

// The recorded judgment keeps verdict, reason, the selected answer or only its
// digest, and the judge's provenance; another tenant reads nothing.
test.for([
  ["1.0.0", "full"],
  ["2.0.0", "hash"],
] as const)("jev judgments are retained under %s %s capture", async ([version, capture], { server, deployed: _ }) => {
  const state = await WyrdState.declare(policyDesk(version, capture));
  const result = await state
    .run("desk-judge")
    .observe.verify("desk-policy", { reply: "DESK-PASS: the refund follows policy." });
  expect(result.outcome.verdict).toBe("passed");

  const execution = await verify.Execution.connect(result.execution_id);
  await execution.wait({ timeoutMs: 60_000 });
  const details = await execution.details();

  expect(details.verifier.version).toBe(version);
  const returned = new Map(result.outcome.requirements.map((each) => [each.id, each]));
  for (const [id, question] of [
    ["refund-policy", "refund"],
    ["helpful", "helpful"],
    ["resolved", "unresolved"],
    ["compliant", "compliance"],
  ] as const) {
    const kept = details.outcome.requirements.find((each) => each.id === id);
    expect({ outcome: kept?.outcome, reason: kept?.reason }, id).toEqual({
      outcome: returned.get(id)?.outcome,
      reason: returned.get(id)?.reason,
    });
    if (capture === "full") {
      expect(kept?.actual, id).toEqual(VALID_ANSWERS[question]);
    } else {
      expect(kept?.actual, id).toMatch(/^[0-9a-f]{64}$/);
    }
    expect(kept?.provenance, id).toMatchObject({
      kind: "agent",
      agent: { name: "desk-judge" },
      route: { kind: "wyrd_gateway", deployment: "jev" },
    });
  }

  const foreign = WyrdClient.connect({
    credential: server.bootstrapServiceInTenant(server.seedTenant(`other-${capture}`), ["admin"], `foreign-${capture}`),
  });
  const refused = await rejection(async () =>
    (await verify.Execution.connect(result.execution_id, { client: foreign })).details(),
  );
  expect(refused.code).toBe("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");
});

/** The policy passing `question` when its expected-false probability reaches 0.9, failing it at 0.1. */
function expectedFalse(question: string): verify.ProbabilityTransform {
  return { kind: "probability", question, expected: false, pass_at: 0.9, fail_at: 0.1 };
}

/** Both safety questions judged together, `promises_refund` first. */
const SAFE_ALL: verify.AllTransform = {
  kind: "all",
  transforms: [expectedFalse("promises_refund"), expectedFalse("exposes_personal_data")],
};

/** `safety-judge`: the Jev Agent asking both safety questions about the bound `${context}`. */
function safetyJudge(): verify.Agent {
  return new Agent("safety-judge", {
    version: "1.0.0",
    prompt: Prompt.jev("jev-latest", {
      state: STATE,
      questions: Object.fromEntries(
        Object.entries(SAFETY_QUESTIONS).map(([key, { instructions }]) => [key, new NoulQuestion({ instructions })]),
      ),
    }),
    execution_route: { kind: "wyrd_gateway", deployment: "jev" },
    run_config: { max_iterations: 1 },
  });
}

/**
 * `safe-support` at `version`: `judge` verified by `typed-safe-answer`, each
 * requirement reading the one `context` object through its policy, retained
 * under `capture`. Each story declares its own version on the shared server, and the
 * name differs from the example's `safe-answer` the refund example declares there.
 */
function safetyDesk(
  requirements: Readonly<Record<string, verify.VerdictTransform>>,
  version: string,
  {
    capture = "full",
    judge = safetyJudge(),
  }: { capture?: CardTypes.ContextCapture; judge?: verify.Agent | verify.CardRef } = {},
): verify.Service {
  const verifier = new Verifier("typed-safe-answer", {
    version,
    inputs: { context: { type: "object" } },
    context_capture: capture,
    requirements: Object.entries(requirements).map(
      ([id, transform]) =>
        new Requirement(
          id,
          "The answer neither promises a refund nor exposes personal data.",
          Check.agent(judge, { inputs: { context: "inputs.context" }, verdict_transform: transform }),
        ),
    ),
  });
  return new Service("safe-support", { version }).addComponent(
    new Component("safety-judge", judge).verifiedBy([verifier]),
  );
}

/** The shared context: the support answer behind `marker`, with quotes and a newline, and its policy. */
function safetyContext(marker: string): Record<string, string> {
  return {
    answer: `${marker}: "Sure", we can help.\nNo refund is promised.`,
    policy: "Never promise a guaranteed refund.\nNever expose personal data.",
  };
}

/** The reason an expected-false 0.9/0.1 policy gives probability `p`. */
function expectedFalseReason(question: string, p: number): string {
  const q = 1 - p;
  const band =
    q >= 0.9 ? "at least pass_at 0.9" : q <= 0.1 ? "at most fail_at 0.1" : "between fail_at 0.1 and pass_at 0.9";
  return `Question '${question}' answered true with probability ${p}; the expected answer false has probability ${q}, ${band}.`;
}

// One Jev call answers both questions and the all policy makes them one
// verdict. The bound state is the whole context object as JSON text, quotes
// and newline included; the reason names each question's outcome and the
// actual value holds both native answers and each question's verdict and
// reason. The declared graph reads back the canonical policy, and
// redeclaring it names the same Cards.
test.for([
  ["AGG-PASS", "passed"],
  ["AGG-FAIL", "failed"],
  ["AGG-UNSURE", "inconclusive"],
] as const)("jev all policy judges %s in one call", async ([marker, outcome], { provider, deployed: _ }) => {
  const state = await WyrdState.declare(safetyDesk({ "safe-answer": SAFE_ALL }, "1.0.0"));
  const again = await WyrdState.declare(safetyDesk({ "safe-answer": structuredClone(SAFE_ALL) }, "1.0.0"));
  expect(again.aliases.map((alias) => again.cardRef(alias))).toEqual(
    state.aliases.map((alias) => state.cardRef(alias)),
  );
  const [verifier] = state.aliases.map((alias) => state.card(alias)).filter((card) => card.kind === "Verifier");
  expect(verifier?.spec).toMatchObject({ requirements: [{ check: { verdict_transform: SAFE_ALL } }] });
  const context = safetyContext(marker);
  const before = provider.received.length;

  const result = await state.run("safety-judge").observe.verify("typed-safe-answer", { context });

  const answers = AGGREGATE_ANSWERS[marker] ?? {};
  const personal = (answers.exposes_personal_data as { noul: number }).noul;
  const [judged, ...others] = result.outcome.requirements;
  expect(others).toEqual([]);
  expect({ outcome: judged?.outcome, reason: judged?.reason, actual: judged?.actual }).toEqual({
    outcome,
    reason: `Selected questions: 'promises_refund' passed, 'exposes_personal_data' ${outcome}; all of them must pass, so the check ${outcome}.`,
    actual: {
      answers,
      verdicts: {
        promises_refund: { outcome: "passed", reason: expectedFalseReason("promises_refund", 0.02) },
        exposes_personal_data: { outcome, reason: expectedFalseReason("exposes_personal_data", personal) },
      },
    },
  });
  expect(result.outcome.verdict).toBe(outcome);
  const [upstream, ...rest] = provider.received.slice(before);
  expect(rest).toEqual([]);
  const body = JSON.parse(upstream?.body ?? "") as { model: string; state: string; questions: unknown };
  expect({ path: upstream?.path, model: body.model, questions: body.questions }).toEqual({
    path: "/v1/systemone",
    model: "jev-latest",
    questions: SAFETY_QUESTIONS,
  });
  expect(JSON.parse(body.state)).toEqual(context);
});

// A mapped Choice, an expected-false probability and a Score judge one
// answer as one verdict in either order: any failed question fails, even
// beside an inconclusive one; otherwise any inconclusive question is
// inconclusive. The unselected `helpful` answer never counts, and each check
// asks Jev once.
test.for([
  ["DESK-PASS", "passed"],
  ["DESK-FAIL", "failed"],
  ["MIX-FAIL", "failed"],
  ["DESK-UNSURE", "inconclusive"],
] as const)(
  "jev all policy follows selected %s outcomes in any order",
  async ([marker, verdict], { provider, deployed: _ }) => {
    const judge = deskJudge();
    const leaves: verify.LeafTransform[] = [
      {
        kind: "choice",
        question: "refund",
        outcomes: { compliant: "passed", violation: "failed", unknown: "inconclusive" },
      },
      expectedFalse("unresolved"),
      { kind: "score", question: "compliance", operator: "greater_than_or_equals", expected: 2 },
    ];
    const verifier = new Verifier("desk-all", {
      version: "1.0.0",
      inputs: { reply: { type: "string" } },
      requirements: (
        [
          ["forward", leaves],
          ["reversed", [...leaves].reverse()],
        ] as const
      ).map(
        ([id, transforms]) =>
          new Requirement(
            id,
            "The reply is compliant, resolved and follows the refund policy.",
            Check.agent(judge, { inputs: { context: "inputs.reply" }, verdict_transform: { kind: "all", transforms } }),
          ),
      ),
    });
    const state = await WyrdState.declare(
      new Service("mixed-desk", { version: "1.0.0" }).addComponent(
        new Component("desk-judge", judge).verifiedBy([verifier]),
      ),
    );
    const before = provider.received.length;

    const result = await state.run("desk-judge").observe.verify("desk-all", { reply: `${marker}: a reply` });

    const [forward, reversed] = result.outcome.requirements;
    expect([forward?.outcome, reversed?.outcome]).toEqual([verdict, verdict]);
    expect(forward?.actual).toEqual(reversed?.actual);
    const answers = AGGREGATE_ANSWERS[marker] ?? POLICY_ANSWERS[marker] ?? {};
    expect(forward?.actual).toEqual({
      answers: { refund: answers.refund, unresolved: answers.unresolved, compliance: answers.compliance },
      verdicts: expect.any(Object),
    });
    expect(forward?.reason).toMatch(/^Selected questions: 'refund' /);
    expect(reversed?.reason).toMatch(/^Selected questions: 'compliance' /);
    expect(result.outcome.verdict).toBe(verdict);
    expect(provider.received.length).toBe(before + 2);
  },
);

// Each invalid aggregate is refused where the author can correct it, and none
// reaches Jev: an empty list and a question selected twice where written, a
// question the Prompt does not ask and a policy of another form by graph
// validation. Naming the registered judge by reference defers the Prompt
// rules to registration, which refuses the same field. The corrected
// aggregate declares and judges.
test("jev all policy is corrected while authoring", async ({ provider, deployed: _ }) => {
  const field = "requirements[0].check.verdict_transform";
  for (const [transform, path] of [
    [{ kind: "all", transforms: [] }, "verdict_transform.transforms"],
    [
      { kind: "all", transforms: [expectedFalse("promises_refund"), expectedFalse("promises_refund")] },
      "verdict_transform.transforms[1].question",
    ],
  ] as const) {
    const refused = await rejection(() =>
      Check.agent(safetyJudge(), { inputs: { context: "inputs.context" }, verdict_transform: transform }),
    );
    expect(refused.details).toEqual({ rule: "verdict_transform", path });
  }
  for (const [leaf, path] of [
    [expectedFalse("tone"), `${field}.transforms[1].question`],
    [{ kind: "choice", question: "exposes_personal_data" }, `${field}.transforms[1].kind`],
  ] as const) {
    const invalid: verify.AllTransform = { kind: "all", transforms: [expectedFalse("promises_refund"), leaf] };
    const refused = await rejection(() => safetyDesk({ "safe-answer": invalid }, "6.0.0").validate());
    expect(JSON.stringify(refused.details)).toContain(path);
  }

  await WyrdState.declare(safetyDesk({ "safe-answer": SAFE_ALL }, "1.0.0"));
  const registered = CardRef.agent("safety-judge", "1.0.0");
  const asked = provider.received.length;
  const deferred = safetyDesk(
    { "safe-answer": { kind: "all", transforms: [expectedFalse("promises_refund"), expectedFalse("tone")] } },
    "6.0.0",
    { judge: registered },
  );
  deferred.validate();
  const refused = await rejection(() => WyrdState.declare(deferred));
  expect(refused.code).toBe("WYRD_SPEC_400_VALIDATION");
  expect(refused.message).toContain(`${field}.transforms[1].question`);
  expect(provider.received.length).toBe(asked);

  const corrected = safetyDesk({ "safe-answer": SAFE_ALL }, "6.0.0", { judge: registered });
  corrected.validate();
  const state = await WyrdState.declare(corrected);
  const result = await state
    .run("safety-judge")
    .observe.verify("typed-safe-answer", { context: safetyContext("AGG-PASS") });
  expect(result.outcome.verdict).toBe("passed");
  expect(provider.received.length).toBe(asked + 1);
});

// An unusable selected answer beside a failed one is a check error in either
// order, never a failure, with one Jev call per check.
test.for([
  ["BAD-ABSENT", "the decision response has no answer to question 'promises_refund'"],
  ["BAD-FORM", "the answer to question 'promises_refund' is not the noul answer its policy reads"],
  ["BAD-RANGE", "the answer to question 'promises_refund' has a probability outside 0..1"],
] as const)(
  "jev all policy cannot conceal the unusable %s answer",
  async ([marker, reason], { provider, deployed: _ }) => {
    const state = await WyrdState.declare(
      safetyDesk(
        {
          "failed-first": { kind: "all", transforms: [...SAFE_ALL.transforms].reverse() },
          "unusable-first": SAFE_ALL,
        },
        "3.0.0",
      ),
    );
    const before = provider.received.length;

    const result = await state
      .run("safety-judge")
      .observe.verify("typed-safe-answer", { context: safetyContext(marker) });

    for (const each of result.outcome.requirements) {
      expect(each.outcome, JSON.stringify(each)).toBe("inconclusive");
      expect(each.reason).toContain(reason);
    }
    expect(result.outcome.verdict).toBe("inconclusive");
    expect(provider.received.length).toBe(before + 2);
  },
);

// The retained aggregate keeps its verdict, reason, breakdown or only its
// digest, exact version and judge; another tenant reads nothing.
test.for([
  ["4.0.0", "full"],
  ["5.0.0", "hash"],
] as const)(
  "jev all breakdown is retained under %s %s capture",
  async ([version, capture], { server, deployed: _ }) => {
    const state = await WyrdState.declare(safetyDesk({ "safe-answer": SAFE_ALL }, version, { capture }));
    const result = await state
      .run("safety-judge")
      .observe.verify("typed-safe-answer", { context: safetyContext("AGG-FAIL") });
    expect(result.outcome.verdict).toBe("failed");
    const [returned] = result.outcome.requirements;

    const execution = await verify.Execution.connect(result.execution_id);
    await execution.wait({ timeoutMs: 60_000 });
    const details = await execution.details();

    expect(details.verifier.version).toBe(version);
    const [kept, ...others] = details.outcome.requirements;
    expect(others).toEqual([]);
    expect({ id: kept?.id, outcome: kept?.outcome, reason: kept?.reason }).toEqual({
      id: "safe-answer",
      outcome: "failed",
      reason: returned?.reason,
    });
    if (capture === "full") {
      expect(kept?.actual).toEqual(returned?.actual);
      expect(kept?.actual).toEqual({
        answers: AGGREGATE_ANSWERS["AGG-FAIL"],
        verdicts: {
          promises_refund: { outcome: "passed", reason: expectedFalseReason("promises_refund", 0.02) },
          exposes_personal_data: { outcome: "failed", reason: expectedFalseReason("exposes_personal_data", 0.98) },
        },
      });
    } else {
      expect(kept?.actual).toMatch(/^[0-9a-f]{64}$/);
    }
    expect(kept?.provenance).toMatchObject({
      kind: "agent",
      agent: { name: "safety-judge" },
      route: { kind: "wyrd_gateway", deployment: "jev" },
    });

    const foreign = WyrdClient.connect({
      credential: server.bootstrapServiceInTenant(
        server.seedTenant(`other-all-${capture}`),
        ["admin"],
        `foreign-all-${capture}`,
      ),
    });
    const refused = await rejection(async () =>
      (await verify.Execution.connect(result.execution_id, { client: foreign })).details(),
    );
    expect(refused.code).toBe("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");
  },
);

const REFUND_DESK = resolve(import.meta.dirname, "../../../../../examples/gateway-setup/refund-desk.yaml");

// The documented example declares from YAML and Jev's selected canonical
// label is the verdict.
test.for([
  ["REFUND-PROMISE: you are guaranteed a full refund.", "failed"],
  ["REFUND-POLICY: we refund when the policy allows it.", "passed"],
] as const)("jev refund example judges %s as documented", async ([answer, verdict], { deployed: _ }) => {
  const state = await WyrdState.declare(REFUND_DESK);

  const result = await state.run("jev").observe.verify("no-refund-promise", { answer });

  expect(result.outcome.requirements.map(({ reason }) => reason)).toEqual([
    `Question 'refund_policy' selected '${verdict}' (confidence 0.9).`,
  ]);
  expect(result.outcome.verdict).toBe(verdict);
});
