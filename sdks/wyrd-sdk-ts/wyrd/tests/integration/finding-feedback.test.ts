/**
 * A person assesses one finding of a completed execution's code review
 * report: details name the selected report and its finding; a principal
 * holding `executions:write` saves, replays, and revises its assessment
 * under the revision it read, and a stale change is refused. A viewer reads
 * it as another author's and cannot save.
 */
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { expect, vi } from "vitest";
import { Cards, type FindingTarget, WyrdClient, WyrdError, WyrdState, verify } from "wyrd-ai";

import { declared, fixture, runtimeAccount, serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 120_000 });

/** A deployment hosting Python Verifiers, with one completed `reports-findings` execution. */
const test = serverTest({ verificationRuntime: true, perTest: true }).extend<{ executionId: string }>({
  executionId: async ({ server: _ }, use) => {
    const cards = await Cards.connect();
    const receipt = await cards.declareFromPath(fixture("cards/finding_feedback/review-desk.yaml"));
    const bundle = mkdtempSync(join(tmpdir(), "wyrd-ts-review-desk-"));
    await cards.pull(receipt.root, bundle);
    const root = declared(receipt);
    const { key } = await runtimeAccount({ kind: "Service", name: root.name });
    const state = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: key, workloadUid: root.uid }) });
    await state.startBifrost();
    const result = await state.run("agent").observe.verify("reports-findings", { answer: 2 });
    expect(result.outcome.verdict).toBe("passed");
    await use(result.execution_id);
    await state.shutdown();
  },
});

/** The stable code `promise` is refused with. */
async function refusal(promise: Promise<unknown>): Promise<string> {
  const error = await promise.catch((caught: unknown) => caught);
  expect(error).toBeInstanceOf(WyrdError);
  return (error as WyrdError).code;
}

test("a_person_assesses_a_finding_of_the_selected_report", async ({ server, executionId }) => {
  const assessor = await verify.Execution.connect(executionId);
  const review = (await assessor.details()).review;
  expect(review).toMatchObject({ state: "selected", source: { step: "review" } });
  const target: FindingTarget = { step: "review", finding: "F-1" };

  const first = await assessor.saveFindingFeedback({ target, assessment: "incorrect", note: "Working is shown." });
  expect([first.revision, first.assessment]).toEqual([1, "incorrect"]);
  expect(await assessor.saveFindingFeedback({ target, assessment: "incorrect", note: "Working is shown." })).toEqual(first);
  expect(await refusal(assessor.saveFindingFeedback({ target, assessment: "correct" }))).toBe(
    "WYRD_VERIFICATION_409_FEEDBACK_CONFLICT",
  );
  const revised = await assessor.saveFindingFeedback({ target, assessment: "correct", expected_revision: 1 });
  expect(revised.revision).toBe(2);
  expect(await refusal(assessor.saveFindingFeedback({ target, assessment: "not_actionable", expected_revision: 1 }))).toBe(
    "WYRD_VERIFICATION_409_FEEDBACK_CONFLICT",
  );
  expect(await refusal(assessor.findingFeedback({ step: "review", finding: "F-9" }))).toBe(
    "WYRD_VERIFICATION_404_FINDING_NOT_FOUND",
  );
  expect(await assessor.findingFeedback(target)).toEqual({ mine: revised, others: [] });

  const viewer = await verify.Execution.connect(executionId, {
    client: WyrdClient.connect({ credential: server.bootstrapService(["viewer"], "feedback_viewer") }),
  });
  expect(await viewer.findingFeedback(target)).toEqual({ others: [revised] });
  expect(await refusal(viewer.saveFindingFeedback({ target, assessment: "correct" }))).toBe(
    "WYRD_PERMISSION_403_DENIED_RBAC",
  );
});
