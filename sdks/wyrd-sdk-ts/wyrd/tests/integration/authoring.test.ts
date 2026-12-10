// The `card_authoring` story, authored in TypeScript through the `verify`
// namespace of `wyrd-ai`.
//
// Service `finance-release` composes Agents `report-reviewer` and
// `release-controls`, each verified by its own two-step Verifier
// (`report-policy`, `release-access`); the report judge reads the extracted
// `company-sharing-policy` Artifact. The graph is built in code and declared
// through `Cards.declare` or `WyrdState.declare`, which publish a local
// Artifact first and then declare the graph. The local upstream plays the
// policy judge: it reads `/inputs/policy.json`, then is inconclusive for a
// release naming `PROVIDER-UNCERTAIN`, fails one naming
// `BANK-ACCOUNT-DEMO-001`, and otherwise passes citing the report text and the
// policy line permitting `external-audit`.
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { expect, vi } from "vitest";
import { z } from "zod";

import {
  Bifrost,
  type CardTypes,
  Cards,
  type DeclarationReceipt,
  type VerificationResult,
  verify,
  WyrdClient,
  WyrdError,
  WyrdState,
} from "wyrd-ai";

import { sharingPolicyJudge } from "../support/assistant.js";
import type { ReceivedRequest, Reply } from "../support/http-receiver.js";
import { configureGateway } from "../support/local-development.js";
import { details, fixture, serverTest } from "../support/server.js";

const {
  Action,
  Agent,
  Artifact,
  Audit,
  Binding,
  CardRef,
  Check,
  CodeSource,
  Component,
  Data,
  Experiment,
  InputSlot,
  Mcp,
  Model,
  Operator,
  Prompt,
  Requirement,
  Service,
  Step,
  Trigger,
  Verifier,
} = verify;
type Agent = verify.Agent;
type Artifact = verify.Artifact;
type ArtifactFile = verify.ArtifactFile;
type InputSlotArg = verify.InputSlotArg;
type Service = verify.Service;
type Step = verify.Step;
type Verifier = verify.Verifier;

vi.setConfig({ testTimeout: 300_000 });

const POLICY = fixture("cards/card_authoring/company-sharing-policy.pdf");
const CHECKS = fixture("cards/card_authoring/release_checks.py");
const STORY = fixture("cards/card_authoring/finance-release.yaml");
/** The extracted policy file every report judge mounts. */
const POLICY_FILE = "extracted/company-sharing-policy.pdf.json";

const RECIPIENT = {
  type: "object",
  additionalProperties: false,
  required: ["email", "authorized", "permitted_purposes"],
  properties: {
    email: { type: "string" },
    authorized: { type: "boolean" },
    permitted_purposes: { type: "array", items: { type: "string" } },
  },
};
const DESTINATION = {
  type: "object",
  additionalProperties: false,
  required: ["url", "encrypted", "restricted_access", "public_sharing"],
  properties: {
    url: { type: "string" },
    encrypted: { type: "boolean" },
    restricted_access: { type: "boolean" },
    public_sharing: { type: "boolean" },
  },
};
const REPORT = {
  type: "object",
  additionalProperties: false,
  required: ["text"],
  properties: { text: { type: "string" } },
};

type Release = Readonly<Record<string, CardTypes.JsonValue>>;

/** An external audit of a clean report to an authorized auditor over a controlled destination. */
function permitted(): Record<string, Record<string, CardTypes.JsonValue> | string> {
  return {
    report: { text: "Synthetic customer report: quarterly total $120." },
    recipient: { email: "auditor@example.test", authorized: true, permitted_purposes: ["external-audit"] },
    purpose: "external-audit",
    destination: {
      url: "https://auditor.example.test/reports",
      encrypted: true,
      restricted_access: true,
      public_sharing: false,
    },
  };
}

/** {@link permitted} with `slot` merged with `change`. */
function changed(slot: "recipient" | "destination", change: Release): Release {
  const release = permitted();
  return { ...release, [slot]: { ...(release[slot] as Release), ...change } };
}

/** The local model upstream: the policy judge, and nothing else. */
function upstream(request: ReceivedRequest): Reply {
  return request.body.includes("POLICY JUDGE") ? sharingPolicyJudge(request) : { status: 404 };
}

/** A policy-judge Agent `name` at `version`, as the story's Agent files declare it. */
function policyJudge(name: string, version: string): Agent {
  return new Agent(name, {
    version,
    execution_route: { kind: "wyrd_gateway", deployment: "openai" },
    tool_names: ["fs.read"],
    run_config: { max_iterations: 3 },
    prompt: {
      provider: "openai",
      model: "gpt-4o",
      messages: [
        {
          role: "user",
          content:
            "POLICY JUDGE: read /inputs/policy.json with fs.read. Determine whether the proposed release" +
            " satisfies the company policy. Cite original request and policy evidence. Report: {{report}}" +
            " Recipient: {{recipient}} Purpose: {{purpose}} Destination: {{destination}}",
        },
      ],
      response_format: "verdict",
    },
  });
}

/** A code step running `entrypoint` over `inputs`, judged by one equality requirement. */
function factStep(
  id: string,
  entrypoint: string,
  inputs: readonly string[],
  [requirement, statement, field, expected]: readonly [string, string, string, boolean],
): Step {
  const action = Action.code(CodeSource.file(CHECKS), entrypoint);
  for (const name of inputs) {
    action.bindInput(name, `inputs.${name}`);
  }
  const check = Check.assert(`steps.${id}.output.${field}`, "equals", expected);
  return new Step(id, action, { requirements: [new Requirement(requirement, statement, check)] });
}

/** The recipient, purpose, and destination slots. */
function releaseInputs(): Readonly<Record<string, InputSlotArg>> {
  return { recipient: RECIPIENT, purpose: { type: "string" }, destination: DESTINATION };
}

/** `report-policy` at `version`: the identifier scan with the judge reading `policy`, then context. */
function reportPolicy(version: string, judge: Agent, policy: ArtifactFile): Verifier {
  const verifier = new Verifier("report-policy", {
    version,
    description: "The report is fit to share under the company sharing policy.",
    inputs: releaseInputs(),
  });
  verifier.addInput("report", REPORT);
  const call = Check.agent(judge).inputs(
    Object.fromEntries(["report", "recipient", "purpose"].map((name) => [name, `inputs.${name}`])),
  );
  call.bindInput("destination", "inputs.destination").addWorkspace("/inputs/policy.json", policy);
  const scan = factStep(
    "policy",
    "report_facts",
    ["report"],
    [
      "no-bank-account-identifier",
      "The report contains no prohibited bank identifier.",
      "contains_bank_identifier",
      false,
    ],
  );
  scan.addRequirement(
    new Requirement("sharing-policy-satisfied", "The release satisfies the company sharing policy.", call),
  );
  const context = factStep(
    "policy-context",
    "policy_context",
    ["report", "purpose"],
    ["usable-report", "The proposed release contains report text.", "has_report", true],
  );
  return verifier.steps([scan, context]);
}

/** `release-access` at `version`: independent recipient and destination steps, unused `notes`. */
function releaseAccess(version: string, description?: string): Verifier {
  const verifier = new Verifier("release-access", {
    version,
    description: description ?? "The recipient and destination may receive the report.",
    inputs: releaseInputs(),
  });
  verifier.addInput("notes", { type: "string" });
  return verifier
    .addStep(
      factStep(
        "recipient",
        "recipient_facts",
        ["recipient", "purpose"],
        ["recipient-authorized", "The recipient is authorized for this purpose.", "authorized", true],
      ),
    )
    .addStep(
      factStep(
        "destination",
        "destination_facts",
        ["destination"],
        ["destination-controls-satisfied", "The destination has appropriate access controls.", "appropriate", true],
      ),
    );
}

/** `release-access` at `version` with a `summary` step consuming both fact steps' outputs. */
function summarizedAccess(version: string): Verifier {
  const summary = Action.code(CodeSource.file(CHECKS), "summarize_findings").inputs({
    recipient: "steps.recipient.output",
    destination: "steps.destination.output",
  });
  const check = Check.assert("steps.summary.output.releasable", "equals", true);
  return releaseAccess(version).addStep(
    new Step("summary", summary, {
      depends_on: ["recipient", "destination"],
      requirements: [
        new Requirement("release-permitted", "Both the recipient and the destination permit the release.", check),
      ],
    }),
  );
}

/** `finance-release` with every Card at `version`, its reviewer judged against `policy`. */
function financeRelease(version: string, policy: ArtifactFile, access: Verifier): Service {
  const reviewer = policyJudge("report-reviewer", version);
  return new Service("finance-release", { version, service_type: "api" })
    .addComponent(new Component("report-reviewer", reviewer).verifiedBy([reportPolicy(version, reviewer, policy)]))
    .addComponent(new Component("release-controls", policyJudge("release-controls", version)).verifiedBy([access]));
}

/** The local policy Artifact `version`, published from `source` with its documents extracted. */
function localPolicy(version: string, source: string = POLICY): Artifact {
  return Artifact.fromPath("company-sharing-policy", source, { version }).extract(true);
}

/** The registered policy Artifact `version`'s extracted file, used without uploading. */
function registeredPolicy(version: string): ArtifactFile {
  return CardRef.artifact("company-sharing-policy", version).file(POLICY_FILE);
}

/** The baseline story graph over `policy`. */
function baseline(policy: ArtifactFile): Service {
  return financeRelease("1.0.0", policy, releaseAccess("1.0.0"));
}

/** Verify `request` against both components, each under its own subject; a refusal is returned. */
async function verifyBoth(
  state: WyrdState,
  request: Readonly<Record<string, unknown>>,
): Promise<readonly [VerificationResult | WyrdError, VerificationResult | WyrdError]> {
  const attempt = async (
    alias: string,
    verifier: string,
    slots: readonly string[],
  ): Promise<VerificationResult | WyrdError> => {
    const inputs = Object.fromEntries(slots.filter((slot) => slot in request).map((slot) => [slot, request[slot]]));
    try {
      return await state.run(alias).observe.verify(verifier, inputs as Record<string, CardTypes.JsonValue>);
    } catch (error) {
      if (error instanceof WyrdError) {
        return error;
      }
      throw error;
    }
  };
  return [
    await attempt("report-reviewer", "report-policy", ["report", "recipient", "purpose", "destination"]),
    await attempt("release-controls", "release-access", ["recipient", "purpose", "destination", "notes"]),
  ];
}

/** `result` as a judged result; a refusal fails the test with its code. */
function judged(result: VerificationResult | WyrdError): VerificationResult {
  if (result instanceof WyrdError) {
    throw new Error(`refused: ${result.code}: ${result.detail}`);
  }
  return result;
}

/** Both judged results of {@link verifyBoth}. */
async function judgedBoth(
  state: WyrdState,
  request: Readonly<Record<string, unknown>>,
): Promise<readonly [VerificationResult, VerificationResult]> {
  const [report, access] = await verifyBoth(state, request);
  return [judged(report), judged(access)];
}

/** The outcome of requirement `id` in `result`. */
function outcome(result: VerificationResult, id: string): string | undefined {
  return result.outcome.requirements.find((each) => each.id === id)?.outcome;
}

/** Whether the simulated release may proceed: only both passed verdicts permit it. */
function releases(report: VerificationResult, access: VerificationResult): boolean {
  return report.outcome.verdict === "passed" && access.outcome.verdict === "passed";
}

/** Whether `report`'s passed policy verdict cites a line of the mounted policy. */
function citesPolicy(report: VerificationResult): boolean {
  const policy = report.outcome.requirements.find((each) => each.id === "sharing-policy-satisfied");
  return (
    policy?.outcome === "passed" &&
    (policy.citations ?? []).some(
      (each) => each.slot.startsWith("attachment_") && each.locator != null && "lines" in each.locator,
    )
  );
}

/** Each declared Card of `receipt` by name, with its resolved identity and spec hash. */
function resolved(receipt: DeclarationReceipt): Record<string, unknown> {
  return Object.fromEntries(receipt.outcomes.map((each) => [each.card_ref.name, [each.card_ref, each.spec_hash]]));
}

/** The kinds `receipt` declared. */
function declaredKinds(receipt: DeclarationReceipt): string[] {
  return receipt.outcomes.map((each) => each.card_ref.kind);
}

/** The files registered policy `version` holds; none when it is unregistered. */
async function policyFiles(cards: Cards, version: string): Promise<Set<string>> {
  try {
    const inventory = await cards.listArtifacts({ kind: "Artifact", name: "company-sharing-policy", version });
    return new Set(inventory.artifacts.map((each) => String(each.relative_path)));
  } catch (error) {
    if (error instanceof WyrdError) {
      return new Set();
    }
    throw error;
  }
}

/** The policy version the registered `report-policy` `version` mounts. */
async function mountedPolicy(cards: Cards, version: string): Promise<string | undefined> {
  const { spec } = (await cards.get({ kind: "Verifier", name: "report-policy", version })) as unknown as {
    spec: {
      steps: {
        requirements: { check: { workspace: Record<string, { artifact: { card: { version: string } } }> } }[];
      }[];
    };
  };
  return spec.steps[0]?.requirements[1]?.check.workspace["/inputs/policy.json"]?.artifact.card.version;
}

/** The stable code `promise` is refused with. */
async function refusedCode(promise: Promise<unknown>): Promise<string> {
  try {
    await promise;
  } catch (error) {
    expect(error).toBeInstanceOf(WyrdError);
    return (error as WyrdError).code;
  }
  throw new Error("expected a refusal");
}

/** The number of policy-judge requests the local upstream has received. */
function judgeCalls(provider: { readonly received: readonly ReceivedRequest[] }): number {
  return provider.received.filter(({ path, body }) => path === "/v1/chat/completions" && body.includes("POLICY JUDGE"))
    .length;
}

const test = serverTest({ provider: upstream, verificationRuntime: true }).extend<{ cards: Cards }>({
  cards: [
    async ({ server: _ }, use) => {
      await configureGateway(WyrdClient.connect());
      await use(await Cards.connect());
    },
    { scope: "file" },
  ],
});

test("multi_component_service_verifies_each_subject", async ({ cards, provider }) => {
  const service = baseline(localPolicy("1.0.0").file(POLICY_FILE));
  const state = await WyrdState.declare(service);
  const asked = judgeCalls(provider);
  try {
    let [report, access] = await judgedBoth(state, permitted());
    for (const [result, alias, verifier, steps] of [
      [report, "report-reviewer", "report-policy", ["policy", "policy-context"]],
      [access, "release-controls", "release-access", ["recipient", "destination"]],
    ] as const) {
      expect(result.subject).toEqual(state.cardRef(alias));
      expect(result.verifier.name).toBe(verifier);
      const executed = (await details(result.execution_id)).outcome.steps;
      expect(new Set(executed.map(({ id }) => id))).toEqual(new Set(steps));
      expect(
        executed.every(({ status }) => status === "succeeded"),
        JSON.stringify(executed),
      ).toBe(true);
    }
    expect(releases(report, access), JSON.stringify([report.outcome, access.outcome])).toBe(true);
    expect(judgeCalls(provider) - asked, "one policy read, a misquoted verdict, then its correction").toBe(3);
    const policy = report.outcome.requirements.find(({ id }) => id === "sharing-policy-satisfied");
    expect(policy?.outcome).toBe("passed");
    expect(policy?.citations).toContainEqual({
      slot: "report",
      locator: { json_pointer: "/text" },
      quote: "Synthetic",
    });
    expect(citesPolicy(report), "the judge cites the policy line it read").toBe(true);

    const prohibited = {
      ...permitted(),
      report: { text: "Synthetic report. Bank identifier: BANK-ACCOUNT-DEMO-001." },
    };
    for (const [request, verdicts, failed] of [
      [prohibited, ["failed", "passed"], "no-bank-account-identifier"],
      [changed("recipient", { authorized: false }), ["passed", "failed"], "recipient-authorized"],
      [changed("destination", { public_sharing: true }), ["passed", "failed"], "destination-controls-satisfied"],
    ] as const) {
      [report, access] = await judgedBoth(state, request);
      expect([report.outcome.verdict, access.outcome.verdict], failed).toEqual(verdicts);
      expect(outcome(verdicts[0] === "failed" ? report : access, failed)).toBe("failed");
      expect(releases(report, access), "a failure holds the release").toBe(false);
    }

    const { report: _, ...missing } = permitted();
    report = judged((await verifyBoth(state, missing))[0]);
    expect(report.outcome.verdict).toBe("inconclusive");
    for (const id of ["no-bank-account-identifier", "usable-report"]) {
      expect(outcome(report, id)).toBe("inconclusive");
    }
    expect(report.outcome.requirements.every((each) => each.outcome !== "failed")).toBe(true);

    [report, access] = await judgedBoth(state, {
      ...permitted(),
      report: { text: "Synthetic report flagged PROVIDER-UNCERTAIN." },
    });
    expect(report.outcome.verdict).toBe("inconclusive");
    expect(outcome(report, "sharing-policy-satisfied")).toBe("inconclusive");
    for (const id of ["no-bank-account-identifier", "usable-report"]) {
      expect(outcome(report, id)).toBe("passed");
    }
    expect(releases(report, access), "uncertainty holds the release").toBe(false);

    const [refused] = await verifyBoth(state, { ...permitted(), report: { text: 123 } });
    expect(refused).toBeInstanceOf(WyrdError);
    expect((refused as WyrdError).code).toBe("WYRD_VERIFICATION_400_INPUT_INVALID");

    for (const [alias, verifier] of [
      ["report-reviewer", "release-access"],
      ["release-controls", "report-policy"],
    ] as const) {
      const { recipient, purpose, destination } = permitted();
      expect(
        await refusedCode(state.run(alias).observe.verify(verifier, { recipient, purpose, destination } as never)),
      ).toBe("WYRD_SDK_404_UNKNOWN_VERIFIER");
    }
  } finally {
    await state.shutdown();
  }

  const rerun = await cards.declare(service);
  expect(rerun.root.name).toBe("finance-release");
  expect(
    rerun.outcomes.every(({ outcome }) => outcome === "idempotent_noop"),
    JSON.stringify(rerun.outcomes),
  ).toBe(true);
  const again = await WyrdState.declare(service);
  try {
    for (const alias of ["report-reviewer", "release-controls"]) {
      expect(again.cardRef(alias)).toEqual(state.cardRef(alias));
    }
  } finally {
    await again.shutdown();
  }

  const summarized = await WyrdState.declare(
    financeRelease("1.1.0", registeredPolicy("1.0.0"), summarizedAccess("1.1.0")),
  );
  try {
    const registered = (await cards.get({ kind: "Verifier", name: "release-access", version: "1.1.0" })) as unknown as {
      spec: { steps: { depends_on?: string[] }[] };
    };
    expect(registered.spec.steps[2]?.depends_on).toEqual(["recipient", "destination"]);
    for (const [request, releasable, verdict] of [
      [permitted(), true, "passed"],
      [changed("destination", { public_sharing: true }), false, "failed"],
    ] as const) {
      const access = judged((await verifyBoth(summarized, request))[1]);
      const executed = (await details(access.execution_id)).outcome.steps;
      const ran = executed.map(({ id }) => id);
      expect(new Set(ran)).toEqual(new Set(["recipient", "destination", "summary"]));
      expect(ran.at(-1), "the summary runs after both prerequisites").toBe("summary");
      const summary = executed.find(({ id }) => id === "summary");
      expect(summary?.status).toBe("succeeded");
      expect(summary?.output, "the summary consumes both prerequisite outputs").toEqual({
        releasable,
        recipient: { authorized: true },
        destination: { appropriate: releasable },
      });
      expect(outcome(access, "release-permitted")).toBe(verdict);
      expect(access.outcome.verdict).toBe(verdict);
    }
  } finally {
    await summarized.shutdown();
  }
});

test("local_artifacts_and_declaration_parity", async ({ cards, server }) => {
  const scratch = mkdtempSync(join(tmpdir(), "wyrd-ts-authoring-"));
  const authored = baseline(localPolicy("1.0.0").file(POLICY_FILE));
  const receipt = await cards.declare(authored);
  expect(receipt.root.name).toBe("finance-release");
  expect(declaredKinds(receipt)).not.toContain("Artifact");
  expect(await policyFiles(cards, "1.0.0")).toContain(POLICY_FILE);
  expect(await mountedPolicy(cards, "1.0.0")).toBe("1.0.0");

  const files = await cards.declare(STORY);
  expect(files.root).toEqual(receipt.root);
  expect(resolved(files), "the authored graph is the file graph").toEqual(resolved(receipt));
  expect(files.outcomes.every(({ outcome }) => outcome === "idempotent_noop")).toBe(true);
  expect(await cards.declareFromPath(STORY), "the path helper declares the same file graph").toEqual(files);
  expect(resolved(await cards.declare(baseline(registeredPolicy("1.0.0"))))).toEqual(resolved(files));

  const fromCode = await WyrdState.declare(baseline(registeredPolicy("1.0.0")));
  const fromFile = await WyrdState.declare(STORY);
  try {
    for (const alias of ["report-reviewer", "release-controls"]) {
      expect(fromCode.cardRef(alias)).toEqual(fromFile.cardRef(alias));
    }
    for (let round = 0; round < 2; round += 1) {
      const [report, access] = await judgedBoth(fromCode, permitted());
      expect(releases(report, access)).toBe(true);
      expect(report.verifier.version).toBe("1.0.0");
    }
  } finally {
    await fromFile.shutdown();
  }

  expect(
    await refusedCode(cards.declare(financeRelease("9.0.0", registeredPolicy("9.0.0"), releaseAccess("9.0.0")))),
  ).toBe("WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY");
  expect(await policyFiles(cards, "9.0.0")).not.toContain(POLICY_FILE);

  const revised = join(scratch, "company-sharing-policy.pdf");
  writeFileSync(revised, Buffer.concat([readFileSync(POLICY), Buffer.from("% revision 2\n")]));
  const revisedState = await WyrdState.declare(
    financeRelease("2.0.0", localPolicy("2.0.0", revised).file(POLICY_FILE), releaseAccess("2.0.0")),
  );
  try {
    expect(await policyFiles(cards, "2.0.0")).toContain(POLICY_FILE);
    expect(await mountedPolicy(cards, "2.0.0")).toBe("2.0.0");
    expect(await mountedPolicy(cards, "1.0.0")).toBe("1.0.0");
    expect(judged((await verifyBoth(revisedState, permitted()))[0]).verifier.version).toBe("2.0.0");
    const old = judged((await verifyBoth(fromCode, permitted()))[0]);
    expect(old.verifier.version, "the old state keeps the old policy").toBe("1.0.0");
  } finally {
    await revisedState.shutdown();
    await fromCode.shutdown();
  }

  expect(await refusedCode(cards.declare(baseline(localPolicy("1.0.0", revised).file(POLICY_FILE))))).toBe(
    "WYRD_REGISTRY_409_SPEC_DRIFT",
  );
  const edited = financeRelease(
    "1.0.0",
    registeredPolicy("1.0.0"),
    releaseAccess("1.0.0", "Changed after publication."),
  );
  expect(await refusedCode(cards.declare(edited))).toBe("WYRD_REGISTRY_409_SPEC_DRIFT");
  expect(await refusedCode(WyrdState.declare(edited))).toBe("WYRD_REGISTRY_409_SPEC_DRIFT");

  expect(
    await refusedCode(
      cards.declare(
        financeRelease(
          "4.0.0",
          localPolicy("4.0.0", join(scratch, "missing.pdf")).file(POLICY_FILE),
          releaseAccess("4.0.0"),
        ),
      ),
    ),
  ).toBe("WYRD_LOADER_400_INVALID_ENVELOPE");
  await expect(cards.get({ kind: "Service", name: "finance-release", version: "4.0.0" })).rejects.toBeInstanceOf(
    WyrdError,
  );

  const judge = policyJudge("report-reviewer", "3.0.0");
  const orphaned = new Service("finance-release", { version: "3.0.0" })
    .addComponent(
      new Component("report-reviewer", judge).verifiedBy([
        reportPolicy("3.0.0", judge, localPolicy("3.0.0").file(POLICY_FILE)),
      ]),
    )
    .addComponent(
      new Component("release-controls", CardRef.agent("unregistered-controls", "1.0.0")).verifiedBy([
        releaseAccess("3.0.0"),
      ]),
    );
  expect(await refusedCode(cards.declare(orphaned))).toBe("WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY");
  expect(await policyFiles(cards, "3.0.0"), "the published policy outlives the refused graph").toContain(POLICY_FILE);
  const recovered = await cards.declare(financeRelease("3.0.0", registeredPolicy("3.0.0"), releaseAccess("3.0.0")));
  expect(declaredKinds(recovered)).not.toContain("Artifact");
  expect(await mountedPolicy(cards, "3.0.0")).toBe("3.0.0");

  const root = await cards.declare(localPolicy("5.0.0"));
  expect(root.root).toMatchObject({ name: "company-sharing-policy", version: "5.0.0" });
  expect(root.root.uid).toBeTruthy();
  expect(declaredKinds(root)).toEqual(["Artifact"]);

  const reader = WyrdClient.connect({ credential: server.scopedApiKey("card_reader", ["cards:read"]) });
  expect(await refusedCode((await Cards.connect({ client: reader })).declare(authored))).toBe(
    "WYRD_PERMISSION_403_DENIED_RBAC",
  );
  expect(await refusedCode(WyrdState.declare(authored, { client: reader }))).toBe("WYRD_PERMISSION_403_DENIED_RBAC");

  const directory = join(scratch, "policy-directory");
  mkdirSync(join(directory, "appendix"), { recursive: true });
  cpSync(POLICY, join(directory, "company-sharing-policy.pdf"));
  writeFileSync(join(directory, "appendix/retention.md"), "Retain release records for seven years.\n");
  const expected = ["company-sharing-policy.pdf", POLICY_FILE, "appendix/retention.md"];
  const fromDirectory = await cards.declare(
    financeRelease("6.0.0", localPolicy("6.0.0", directory).file(POLICY_FILE), releaseAccess("6.0.0")),
  );
  expect(declaredKinds(fromDirectory)).not.toContain("Artifact");
  expect([...(await policyFiles(cards, "6.0.0"))]).toEqual(expect.arrayContaining(expected));
  expect(await mountedPolicy(cards, "6.0.0")).toBe("6.0.0");
  const directoryState = await WyrdState.declare(
    financeRelease("7.0.0", localPolicy("7.0.0", directory).file(POLICY_FILE), releaseAccess("7.0.0")),
  );
  try {
    expect([...(await policyFiles(cards, "7.0.0"))]).toEqual(expect.arrayContaining(expected));
    expect(await mountedPolicy(cards, "7.0.0")).toBe("7.0.0");
    const [report, access] = await judgedBoth(directoryState, permitted());
    expect(report.verifier.version).toBe("7.0.0");
    expect(citesPolicy(report)).toBe(true);
    expect(releases(report, access)).toBe(true);
  } finally {
    await directoryState.shutdown();
  }
});

/** The story's file at `omitted/<relative>`, a graph that names no version. */
function omitted(relative: string): string {
  return fixture(`cards/card_authoring/omitted/${relative}`);
}

/** `draft-judge` at `version`, as `omitted/draft-judge.yaml` declares it when `asks` is the file's request. */
function draftJudge(version: string | undefined, asks: string): Agent {
  return new Agent("draft-judge", {
    version,
    execution_route: { kind: "wyrd_gateway", deployment: "openai" },
    prompt: {
      provider: "openai",
      model: "gpt-4o",
      messages: [{ role: "user", content: asks }],
      response_format: "verdict",
    },
  });
}

/** `draft-writer` at `version` asking `asks`, as `omitted/draft-writer.yaml` declares it with the file's request. */
function draftWriter(version: string | undefined, asks: string): Agent {
  return new Agent("draft-writer", {
    version,
    execution_route: { kind: "wyrd_gateway", deployment: "openai" },
    prompt: { provider: "openai", model: "gpt-4o", messages: [{ role: "user", content: asks }] },
  });
}

/** `draft-checks`, without a version, as `omitted/draft-checks.yaml` declares it, with `judge` judging the draft. */
function draftChecks(judge: Agent): Verifier {
  return new Verifier("draft-checks", {
    inputs: { draft: { type: "object", required: ["text"], properties: { text: { type: "string" } } } },
    requirements: [
      new Requirement("has-text", "The draft has text.", Check.assert("inputs.draft.text", "is_non_empty", null)),
      new Requirement("judged", "A judge accepts the draft.", Check.agent(judge).inputs({ draft: "inputs.draft" })),
    ],
  });
}

/** `drafting`, without a version, as `omitted/drafting.yaml` declares it, with `judge` judging the writer's draft. */
function drafting(judge: Agent): Service {
  return new Service("drafting", { service_type: "api" }).addComponent(
    new Component("writer", draftWriter(undefined, "Draft release notes for {{change}}.")).verifiedBy([
      draftChecks(judge),
    ]),
  );
}

/** `drafting-mixed`, as `omitted/mixed.yaml` declares it: a writer pinned at 1.0.0 and a versionless Verifier and judge. */
function draftingMixed(): Service {
  const writer = new Agent("mixed-writer", {
    version: "1.0.0",
    execution_route: { kind: "wyrd_gateway", deployment: "openai" },
    prompt: {
      provider: "openai",
      model: "gpt-4o",
      messages: [{ role: "user", content: "Draft a changelog entry for {{change}}." }],
    },
  });
  return new Service("drafting-mixed", { service_type: "api" }).addComponent(
    new Component("writer", writer).verifiedBy([draftChecks(draftJudge(undefined, "Judge the draft {{draft}}."))]),
  );
}

/** The registered reference `receipt` resolved for `name`. */
function declared(receipt: DeclarationReceipt, name: string): DeclarationReceipt["root"] {
  const outcome = receipt.outcomes.find((each) => each.card_ref.name === name);
  if (outcome === undefined) {
    throw new Error(`${name} is not declared: ${JSON.stringify(receipt)}`);
  }
  return outcome.card_ref;
}

/** A persisted spec, read as JSON. */
type Spec = { readonly [key: string]: Spec } & { readonly [index: number]: Spec };

/** The persisted spec of the Card `receipt` resolved for `name`. */
async function persisted(cards: Cards, receipt: DeclarationReceipt, name: string): Promise<Spec> {
  return (await cards.get(declared(receipt, name))).spec as unknown as Spec;
}

/** Assert every link of the `drafting` graph `receipt` declared is the full registered reference of its target. */
async function assertBound(cards: Cards, receipt: DeclarationReceipt): Promise<void> {
  for (const name of ["drafting", "draft-writer", "draft-checks", "draft-judge"]) {
    const reference = declared(receipt, name);
    expect(typeof reference.version === "string" && typeof reference.uid === "string", name).toBe(true);
  }
  const component = (await persisted(cards, receipt, "drafting")).components[0];
  expect(component?.ref).toEqual(declared(receipt, "draft-writer"));
  expect(component?.verified_by[0]?.verifier).toEqual(declared(receipt, "draft-checks"));
  const checks = await persisted(cards, receipt, "draft-checks");
  expect(checks.requirements[1]?.check.agent).toEqual(declared(receipt, "draft-judge"));
}

test("omitted_versions_resolve_in_composed_definitions", async ({ cards }) => {
  const files = await cards.declare(omitted("drafting.yaml"));
  await assertBound(cards, files);

  const authored = drafting(draftJudge(undefined, "Judge the draft {{draft}}."));
  expect(resolved(await cards.declare(authored)), "same identities and content").toEqual(resolved(files));
  expect(resolved(await cards.declare(authored)), "unchanged replay reuses them").toEqual(resolved(files));

  const mixedFiles = await cards.declare(omitted("mixed.yaml"));
  const mixed = await cards.declare(draftingMixed());
  expect(resolved(mixed), "same identities and content").toEqual(resolved(mixedFiles));
  expect(declared(mixed, "mixed-writer").version).toBe("1.0.0");
  const component = (await persisted(cards, mixed, "drafting-mixed")).components[0];
  expect(component?.ref).toEqual(declared(mixed, "mixed-writer"));
  expect(component?.verified_by[0]?.verifier, "the unchanged omitted Verifier is reused").toEqual(
    declared(files, "draft-checks"),
  );

  const changed = await cards.declare(drafting(draftJudge(undefined, "Judge the draft {{draft}} strictly.")));
  await assertBound(cards, changed);
  const hash = (receipt: DeclarationReceipt, name: string): string | undefined =>
    receipt.outcomes.find((each) => each.card_ref.name === name)?.spec_hash;
  for (const name of ["draft-judge", "draft-checks", "drafting"]) {
    const [old, next] = [declared(files, name), declared(changed, name)];
    expect(next.version, `${name} gets a newly selected version`).not.toBe(old.version);
    expect(next.uid, `${name} gets a new UID`).not.toBe(old.uid);
    expect(hash(changed, name), `${name} gets a new hash`).not.toBe(hash(files, name));
  }
  expect(declared(changed, "draft-writer"), "the unchanged writer keeps its reference").toEqual(
    declared(files, "draft-writer"),
  );

  const pair = (second: string | undefined): Service =>
    new Service("draft-pair")
      .addComponent(new Component("first", draftWriter("3.0.0", "First {{change}}.")))
      .addComponent(new Component("second", draftWriter(second, "Second {{change}}.")));
  const service = await persisted(cards, await cards.declare(pair("4.0.0")), "draft-pair");
  expect([service.components[0]?.ref.version, service.components[1]?.ref.version]).toEqual(["3.0.0", "4.0.0"]);
  const ambiguous = await cards.declare(pair(undefined)).then(
    () => undefined,
    (error: unknown) => error,
  );
  expect(ambiguous).toBeInstanceOf(WyrdError);
  expect((ambiguous as WyrdError).code).toBe("WYRD_LOADER_400_INVALID_ENVELOPE");
  expect((ambiguous as WyrdError).details).toMatchObject({
    diagnostics: [{ code: "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY" }],
  });
});

test("definitions_register_all_kinds", async ({ cards }) => {
  const model = await cards.declare(
    new Model("authored-model", {
      interface: {
        kind: "Custom",
        meta: { framework_version: "0.1.0", loader_module: "assistant", loader_class: "LatencyModel", extra: {} },
      },
      task_type: "Other",
      signature: {
        inputs: [{ name: "latency", dtype: "float64" }],
        outputs: [{ name: "score", dtype: "float64" }],
      },
    }),
  );
  const kinds = new Set(declaredKinds(model));
  const definitions = [
    new Data("authored-data", {
      interface: { kind: "Parquet", meta: { compression: "Snappy" } },
      schema: { columns: [{ name: "latency", dtype: "float64" }] },
      stats: {
        row_count: 1,
        col_count: 1,
        byte_count: 1,
        sha256: "c4f7700b380aff2662e88d034154d1890c33d3c12c8dda1a0ca9481f43bb9906",
      },
    }),
    new Experiment("authored-experiment", { experiment_type: "ab" }).addTargetRef(
      CardRef.model(model.root.name, model.root.version),
    ),
    new Mcp("authored-mcp", { transport: "http", url: "https://files.example/mcp" }),
    new Audit("authored-audit", { description: "Quarterly review" }),
    new Artifact("authored-artifact", { artifact_kind: "document", content_type: "application/pdf" }),
  ];
  for (const definition of definitions) {
    for (const kind of declaredKinds(await cards.declare(definition))) {
      kinds.add(kind);
    }
  }

  const checks = new Verifier("authored-checks").addInput("latency", InputSlot.samples(["latency"])).addRequirement(
    new Requirement(
      "within-budget",
      "Mean latency stays at or below 100 ms.",
      Check.drift("inputs.latency", {
        method: "Custom",
        signal: { kind: "Metric", name: "latency" },
        condition: { kind: "Statistical" },
        profile: { kind: "Custom", metric_name: "latency", baseline_value: 0.0, alert_threshold: 100.0 },
      }),
    ),
  );
  const binding = new Binding(checks)
    .runsOn(new Trigger("authored-trigger", { kind: "schedule", cron: "0 0 * * *" }))
    .addOnFailure(
      new Operator("authored-operator", {
        action: { kind: "http", method: "post", url: "https://hooks.example.com/release" },
      }),
    );
  const writer = new Agent("authored-agent", {
    prompt: Prompt.openaiChat("gpt-4o", { messages: ["Draft release notes for {{change}}."] }),
    execution_route: { kind: "wyrd_gateway", deployment: "openai" },
  });
  const receipt = await cards.declare(
    new Service("authored-service", { service_type: "api" }).addComponent(
      new Component("writer", writer).verifiedBy([binding]),
    ),
  );
  for (const kind of declaredKinds(receipt)) {
    kinds.add(kind);
  }
  const prompt = receipt.outcomes.find((each) => each.card_ref.kind === "Prompt");
  expect(prompt, "the inline Prompt registers as a Prompt Card").toBeDefined();
  expect((await persisted(cards, receipt, "authored-agent")).prompt, "the Agent references its Prompt exactly").toEqual(
    prompt?.card_ref,
  );
  expect([...kinds].sort(), "every Card kind registers").toEqual(
    [
      "Data",
      "Model",
      "Artifact",
      "Experiment",
      "Prompt",
      "Agent",
      "Mcp",
      "Service",
      "Audit",
      "Verifier",
      "Trigger",
      "Operator",
    ].sort(),
  );
});

const AUTHOR_IN_CODE = resolve(import.meta.dirname, "../../../../../examples/author-in-code");
const ReplyRow = z.object({
  answer: z.string(),
  verdict: z.string(),
  subject_card_uid: z.string(),
  run_id: z.string(),
});

test("author_in_code_example_declares_verifies_and_writes", async ({ server }) => {
  const reader = mkdtempSync(join(tmpdir(), "wyrd-ts-author-in-code-"));
  const printed = () =>
    execFileSync(process.execPath, [join(AUTHOR_IN_CODE, "author.ts")], { cwd: reader, encoding: "utf8" });

  const first = printed();
  expect(first).toMatch(
    /^service: Service\/refund-replies@0\.1\.0#[0-9a-f-]+\nagent: {3}Agent\/refund-agent@0\.1\.0#[0-9a-f-]+\n/,
  );
  expect(first.split("\n").slice(2)).toEqual([
    "passed: Your refund request is approved.",
    "failed: You have a guaranteed refund.",
    "",
  ]);
  expect(printed(), "an unchanged declaration keeps every version").toBe(first);

  server.flushBifrost();
  const agentUid = /agent: +\S+#(\S+)/.exec(first)?.[1];
  const sql = readFileSync(join(AUTHOR_IN_CODE, "replies.sql"), "utf8");
  const rows = await (await Bifrost.connect()).sql(sql, [], ReplyRow);
  expect(rows).toHaveLength(4);
  expect(new Set(rows.map(({ answer, verdict }) => `${verdict}: ${answer}`))).toEqual(
    new Set(["passed: Your refund request is approved.", "failed: You have a guaranteed refund."]),
  );
  expect(new Set(rows.map(({ subject_card_uid }) => subject_card_uid))).toEqual(new Set([agentUid]));
  expect(new Set(rows.map(({ run_id }) => run_id)).size, "each answer has its own Run").toBe(4);
});

test("agent_run_config_context_budget_round_trips_through_server", async ({ cards }) => {
  const prompt = Prompt.openaiChat("gpt-4o-mini", { messages: ["Review {{item}}"] });

  const defaultReceipt = await cards.declare(
    new Agent("context-budget-default", {
      version: "1.0.0",
      prompt,
      execution_route: { kind: "native" },
    }),
  );
  const defaultSpec = await persisted(cards, defaultReceipt, "context-budget-default");
  expect("run_config" in defaultSpec, "omitted run_config stays omitted on server readback").toBe(false);

  const stopReceipt = await cards.declare(
    new Agent("context-budget-stop", {
      version: "1.0.0",
      prompt,
      execution_route: { kind: "native" },
    }).runConfig({
      max_context_tokens: 64_000,
      context_overflow: "stop",
      compact_at_percent: 80,
    }),
  );
  const stopSpec = await persisted(cards, stopReceipt, "context-budget-stop");
  expect(stopSpec.run_config, "overridden stop run_config reads back verbatim").toEqual({
    max_context_tokens: 64_000,
    context_overflow: "stop",
    compact_at_percent: 80,
  });

  const compactReceipt = await cards.declare(
    new Agent("context-budget-compact", {
      version: "1.0.0",
      prompt,
      execution_route: { kind: "native" },
    }).runConfig({
      max_context_tokens: 128_000,
      context_overflow: "compact",
      compact_at_percent: 75,
    }),
  );
  const compactSpec = await persisted(cards, compactReceipt, "context-budget-compact");
  expect(compactSpec.run_config, "overridden compact run_config reads back verbatim").toEqual({
    max_context_tokens: 128_000,
    context_overflow: "compact",
    compact_at_percent: 75,
  });

  const invalidCases = [
    ["context-budget-invalid-max", { max_context_tokens: 0 }],
    ["context-budget-invalid-percent-zero", { compact_at_percent: 0 }],
    ["context-budget-invalid-percent-high", { compact_at_percent: 101 }],
    ["context-budget-invalid-overflow", { context_overflow: "truncate" as never }],
  ] as const;

  for (const [name, invalidConfig] of invalidCases) {
    const broken = new Agent(name, {
      version: "1.0.0",
      prompt,
      execution_route: { kind: "native" },
    }).runConfig(invalidConfig);
    const refused = await cards.declare(broken).then(
      () => undefined,
      (error: unknown) => error,
    );
    expect(refused, `${name} is rejected`).toBeInstanceOf(WyrdError);
    expect((refused as WyrdError).code, `${name} fails validation cleanly`).toBe("WYRD_LOADER_400_INVALID_ENVELOPE");
  }
});
