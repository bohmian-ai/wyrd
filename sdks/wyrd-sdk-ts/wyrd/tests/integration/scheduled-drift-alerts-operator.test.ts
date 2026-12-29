import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

import { expect, vi } from "vitest";

import {
  Bifrost,
  Cards,
  OperatorConnections,
  type DeclarationReceipt,
  type VerificationResult,
  WyrdClient,
  type WyrdError,
  WyrdState,
} from "wyrd-ai";
import type { NativeWyrdTestServer } from "@wyrd/testing";
import { z } from "zod";

import { Receiver } from "../support/http-receiver.js";
import { binding, declared, details, fixture, runtimeAccount, scheduledResult, serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 240_000 });

/** The bearer token the `on-call-hooks` connection sends to the hook. */
const ON_CALL_TOKEN = "on-call-hook-token";

/** How long the story waits for the baseline to fit, for the result, and for the alert. */
const WAIT_MS = 90_000;

/** How long the story listens for an alert that must not arrive. */
const QUIET_MS = 5_000;

/**
 * Create the `on-call-hooks` connection that gives a path-only reaction an
 * origin, register the baseline and the story's `service` Card after it, and
 * unless `fitted` is false (a Custom Verifier has no baseline) wait for the
 * real fitter to fit its scheduled `verifier`'s baseline.
 */
async function startWatch(
  server: NativeWyrdTestServer,
  hooks: Receiver,
  cards: Cards,
  service: string,
  verifier: string,
  fitted = true,
): Promise<DeclarationReceipt> {
  await (await OperatorConnections.connect()).create({
    provider: "http",
    name: "on-call-hooks",
    origin: hooks.url,
    auth: { scheme: "bearer", token: ON_CALL_TOKEN },
  });
  await cards.declareFromPath(fixture("cards/latency_baseline/latency-baseline.yaml"));
  const watch = await cards.declareFromPath(fixture(`cards/scheduled_drift_alerts_operator/${service}`));
  if (fitted) {
    server.waitForBaseline(declared(watch, verifier).uid, WAIT_MS);
  }
  return watch;
}

/**
 * The latency watch Service on a fresh server per test, so each window is
 * judged alone, declared after its baseline and after the `on-call-hooks`
 * connection, with the `latency-shift` baseline already fitted by the real
 * fitter.
 */
const test = serverTest({ verificationRuntime: true, perTest: true }).extend<{
  hooks: Receiver;
  cards: Cards;
  watch: DeclarationReceipt;
}>({
  hooks: async ({}, use) => {
    const hooks = await Receiver.start(() => ({ status: 200 }));
    await use(hooks);
    await hooks.close();
  },
  cards: async ({ server: _ }, use) => use(await Cards.connect()),
  watch: async ({ server, hooks, cards }, use) =>
    use(await startWatch(server, hooks, cards, "latency-watch.yaml", "latency-shift")),
});

/** Submit every latency to `verifier` as the Service through {@link record}. */
async function submit(
  server: NativeWyrdTestServer,
  cards: Cards,
  watch: DeclarationReceipt,
  latencies: number[],
  verifier = "latency-shift",
) {
  await record(
    server,
    cards,
    watch,
    latencies.map((latency) => ({ latency })),
    verifier,
  );
}

/**
 * Submit every sample, a map of slot to value, to `verifier` as the Service,
 * assert each was recorded for the schedule rather than judged, and drain
 * the samples.
 */
async function record(
  server: NativeWyrdTestServer,
  cards: Cards,
  watch: DeclarationReceipt,
  samples: Record<string, number>[],
  verifier: string,
) {
  const bundle = mkdtempSync(join(tmpdir(), "wyrd-ts-latency-watch-"));
  await cards.pull(watch.root, bundle);
  const watchKey = await runtimeAccount({ kind: "Service", name: watch.root.name });
  const state = WyrdState.fromPath(bundle, { client: WyrdClient.connect({ credential: watchKey.key }) });
  await state.startBifrost();
  const run = state.run();
  for (const sample of samples) {
    expect(await run.observe.submit(verifier, sample)).toEqual({ kind: "recorded" });
  }
  await state.shutdown();
  server.flushBifrost();
}

/** Make the Service's one binding due and read back the result the real scheduler, queue, and runner retain. */
async function judge(
  server: NativeWyrdTestServer,
  cards: Cards,
  watch: DeclarationReceipt,
): Promise<VerificationResult> {
  const id = await binding(cards, watch.root);
  server.makeBindingDue(id);
  return scheduledResult(server, id, WAIT_MS);
}

/** Assert the hook receives nothing for {@link QUIET_MS}. */
async function assertQuiet(hooks: Receiver, already = 0): Promise<void> {
  await sleep(QUIET_MS);
  expect(hooks.received.slice(already)).toEqual([]);
}

test("failed schedule alerts on the connection origin", async ({ server, hooks, cards, watch }) => {
  await submit(
    server,
    cards,
    watch,
    Array.from({ length: 100 }, () => 99),
  );
  expect(hooks.received, "submitting alone runs no check and alerts no one").toEqual([]);

  const result = await judge(server, cards, watch);

  expect(result.outcome.verdict).toBe("failed");
  expect(result.subject).toEqual(watch.root);
  expect(result.verifier.name).toBe("latency-shift");
  expect(result.run_id ?? null, "a scheduled execution has no Run").toBeNull();
  expect(result.outcome.requirements).toHaveLength(1);
  const [requirement] = result.outcome.requirements;
  expect([requirement?.id, requirement?.outcome]).toEqual(["latency-unshifted", "failed"]);
  const [described] = (await details(result.execution_id)).outcome.requirements;
  expect(described?.provenance).toMatchObject({ kind: "drift", window: { start: expect.any(String) } });
  expect(described?.check).toMatchObject({ signal: { baseline_ref: { name: "latency-baseline" } } });
  const latency = requirement?.detail?.drift.features.latency;
  expect(latency?.score ?? 0).toBeGreaterThan(0.25);

  const [alert] = await hooks.requests(1);
  expect(alert).toMatchObject({
    method: "POST",
    path: "/hooks/latency-shift",
    headers: { authorization: `Bearer ${ON_CALL_TOKEN}` },
  });
  expect(alert?.body, "the alert names the failed execution").toContain(result.execution_id);
  await assertQuiet(hooks, 1);
});

test("passing window alerts no one", async ({ server, hooks, cards, watch }) => {
  await submit(
    server,
    cards,
    watch,
    Array.from({ length: 100 }, (_, row) => (row * 37) % 100),
  );

  const result = await judge(server, cards, watch);

  expect(result.outcome.verdict).toBe("passed");
  const [requirement] = result.outcome.requirements;
  expect(requirement?.detail?.drift.features.latency?.score).toEqual(expect.any(Number));
  const records = await (await Bifrost.connect()).sql(
    "SELECT origin FROM bifrost.verification.execution_history WHERE kind = 'input' AND execution_id = $1",
    [result.execution_id],
    z.object({ origin: z.string() }),
  );
  expect(records.map((record) => record.origin)).toEqual(["schedule"]);
  await assertQuiet(hooks);
});

test("empty window is inconclusive and alerts no one", async ({ server, hooks, cards, watch }) => {
  // The Service authenticates, so its binding is active, but submits nothing.
  await submit(server, cards, watch, []);
  const result = await judge(server, cards, watch);

  expect(result.outcome.verdict).toBe("inconclusive");
  await assertQuiet(hooks);
});

test("ready spc baseline charts a scheduled window", async ({ server, hooks, cards }) => {
  const steady = await startWatch(server, hooks, cards, "latency-steady.yaml", "latency-control");
  await submit(
    server,
    cards,
    steady,
    Array.from({ length: 20 }, () => 99),
    "latency-control",
  );

  const result = await judge(server, cards, steady);

  expect(result.outcome.verdict).toBe("failed");
  expect(result.verifier.name).toBe("latency-control");
  expect(result.outcome.requirements).toHaveLength(1);
  const [requirement] = result.outcome.requirements;
  expect([requirement?.id, requirement?.outcome]).toEqual(["latency-in-control", "failed"]);
  const [described] = (await details(result.execution_id)).outcome.requirements;
  expect(described?.check).toMatchObject({ method: "Spc" });
  const latency = requirement?.detail?.drift.features.latency;
  expect([latency?.score, latency?.threshold], JSON.stringify(latency)).toEqual([4, 0]);
  expect(latency?.evidence).toMatchObject({
    Spc: { subgroup_size: 5, subgroups: 4, x_bar: { center: 49.5, signals: 4 }, s: { signals: 0 } },
  });
});

test("path only reaction without connection is refused", async ({ server: _ }) => {
  const cards = await Cards.connect();
  await expect(
    cards.declareFromPath(fixture("invalid/reaction-path-without-connection/service.yaml")),
  ).rejects.toMatchObject({
    code: "WYRD_SPEC_400_INVALID_OPERATOR",
  });
});

test.for([
  ["scheduled-binding-empty-inputs.yaml", "verified_by[0].inputs", "Service", "budget-with-empty-inputs"],
  ["scheduled-binding-exact-inputs.yaml", "verified_by[0].inputs", "Service", "budget-with-exact-inputs"],
  ["optional-samples-slot.yaml", "inputs.latency", "Verifier", "optional-latency"],
])("scheduled binding rejects redundant inputs (%s)", async ([file, field, kind, name], { cards }) => {
  const refused: unknown = await cards.declareFromPath(fixture(`invalid/${file}`)).then(
    () => undefined,
    (error: unknown) => error,
  );
  expect(JSON.stringify((refused as WyrdError | undefined)?.details)).toContain(field);
  await expect(cards.resolveLatest(kind, name)).rejects.toMatchObject({
    code: "WYRD_REGISTRY_404_CARD_NOT_FOUND",
  });
});

test.for([
  [
    { latency: 120, error_rate: 0.01 },
    "failed",
    { "latency-within-budget": "failed", "error-rate-within-budget": "passed" },
  ],
  [{ latency: 80 }, "inconclusive", { "latency-within-budget": "passed", "error-rate-within-budget": "inconclusive" }],
] as const)(
  "scheduled binding scores every requirement (%o)",
  async ([sample, verdict, outcomes], { server, hooks, cards }) => {
    const budget = await startWatch(server, hooks, cards, "latency-budget.yaml", "latency-error-budget", false);
    await record(
      server,
      cards,
      budget,
      Array.from({ length: 10 }, () => ({ ...sample })),
      "latency-error-budget",
    );

    const result = await judge(server, cards, budget);

    expect(result.outcome.verdict).toBe(verdict);
    expect(result.subject).toEqual(budget.root);
    expect(result.verifier.name).toBe("latency-error-budget");
    expect(
      Object.fromEntries(result.outcome.requirements.map((requirement) => [requirement.id, requirement.outcome])),
    ).toEqual(outcomes);
    for (const requirement of (await details(result.execution_id)).outcome.requirements) {
      expect(requirement.provenance).toMatchObject({ kind: "drift", window: { start: expect.any(String) } });
    }
  },
);
