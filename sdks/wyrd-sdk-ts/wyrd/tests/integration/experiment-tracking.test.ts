import { execFile } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { promisify } from "node:util";

import { Field, Float64, Int64, type RecordBatch, Schema, Table, Utf8, vectorFromArray } from "apache-arrow";
import { expect, vi } from "vitest";
import { z } from "zod";
import {
  Bifrost,
  type ExperimentRun,
  Metric,
  Parameter,
  type RunRecord,
  TableData,
  verify,
  WyrdClient,
  WyrdError,
} from "wyrd-ai";

import { serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 120_000 });

const test = serverTest();

const INVALID = "WYRD_EXPERIMENT_422_INVALID_INPUT";

/** A one-pixel PNG. */
const PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
  "base64",
);

/** Read the Run until `ready` holds, failing after a minute. */
async function readUntil(runId: string, ready: (record: RunRecord) => boolean): Promise<RunRecord> {
  const experiments = WyrdClient.connect().experiments;
  const deadline = Date.now() + 60_000;
  for (;;) {
    const record = await experiments.getRun(runId).catch((error: { code?: string }) => {
      if (error.code === "WYRD_EXPERIMENT_404_RUN_NOT_FOUND") {
        return undefined;
      }
      throw error;
    });
    if (record !== undefined && ready(record)) {
      return record;
    }
    expect(Date.now(), `Run ${runId} never reached the expected state`).toBeLessThan(deadline);
    await sleep(250);
  }
}

/** Whether the read Run's recording is a complete terminal cut. */
const complete = (record: RunRecord) => record.recording === "complete";

test("a managed trial records typed and object values", async () => {
  const experiments = WyrdClient.connect().experiments;
  let handle: ExperimentRun | undefined;
  const runId = await experiments.withRun(
    { experiment: "ts-churn", runName: "typed", labels: { team: "growth" } },
    (run) => {
      handle = run;
      run.logParameter(new Parameter("seed", 42));
      run.logParameter({ name: "learning_rate", value: 0.05 });
      run.logParameters({
        max_depth: 3,
        large: 2n ** 62n,
        largest: 2n ** 63n - 1n,
        smallest: -(2n ** 63n),
        unsafe: Number.MAX_SAFE_INTEGER + 1,
        huge: 2 ** 60,
        options: { layers: [64, 32], count: Number.MAX_SAFE_INTEGER },
      });
      run.logParameters([new Parameter("optimizer", "adam"), { name: "shuffle", value: true }]);
      run.logParameter(new Parameter("seed", 42));
      run.logMetric(new Metric("loss", 0.5, { step: 1 }));
      run.logMetric({ name: "loss", value: 0.4, step: 2n });
      run.logMetrics({ auc: 0.8, f1: 0.7 }, { step: 2 });
      run.logMetrics([new Metric("auc", 0.9, { step: 3 }), { name: "loss", value: 0.3, step: 3 }]);
      run.logMetric(new Metric("epoch", 1, { step: 2n ** 63n - 1n }));
      run.setLabel("stage", "tuning");
      run.setLabels({ owner: "ml" });
      run.setDescription("depth 3, seed 42");

      for (const refused of [
        () => run.logMetrics([new Metric("auc", 0.1)], { step: 1 }),
        () => run.logMetric({ name: "loss", value: 0.2, model: "m" } as never),
        () => run.logMetric({ name: "loss" } as never),
        () => run.logParameter({ name: "seed", value: 1, unit: "x" } as never),
        () => run.logMetric(new Metric("loss", Number.NaN)),
        () => run.logMetric(new Metric("loss", 0.1, { step: -1 })),
        () => run.logMetric(new Metric("loss", 0.1, { timestamp: "2026-01-01T00:00:00" })),
        () => run.logParameter(new Parameter("too_large", 2n ** 63n)),
        () => run.logParameter(new Parameter("too_small", -(2n ** 63n) - 1n)),
        () => run.logMetric(new Metric("loss", 0.1, { step: 2n ** 63n })),
        () => run.logMetric(new Metric("loss", 0.1, { step: 1.5 })),
      ]) {
        expect(refused).toThrow(expect.objectContaining({ code: INVALID }));
      }
      // A JSON value is checked by the SDK's exact-JSON snapshot, shared with Cards and logJson.
      expect(() => run.logParameter(new Parameter("nested", { count: 2 ** 60 }))).toThrow(
        expect.objectContaining({
          code: "WYRD_SPEC_400_VALIDATION",
          details: { field: "parameters.nested", path: "$.count", reason: "is an integer beyond the safe range" },
        }),
      );
      return run.runId;
    },
  );

  expect(handle?.status).toBe("finished");
  const record = await readUntil(runId, complete);
  expect(record).toMatchObject({
    status: "finished",
    run_name: "typed",
    experiment_ref: { name: "ts-churn" },
    labels: { team: "growth", stage: "tuning", owner: "ml" },
    description: "depth 3, seed 42",
  });
  expect(record.parameters).toEqual({
    seed: { type: "int", value: 42 },
    learning_rate: { type: "float", value: 0.05 },
    max_depth: { type: "int", value: 3 },
    large: { type: "int", value: 2n ** 62n },
    largest: { type: "int", value: 2n ** 63n - 1n },
    smallest: { type: "int", value: -(2n ** 63n) },
    unsafe: { type: "float", value: Number.MAX_SAFE_INTEGER + 1 },
    huge: { type: "float", value: 2 ** 60 },
    options: { type: "json", value: { layers: [64, 32], count: Number.MAX_SAFE_INTEGER } },
    optimizer: { type: "str", value: "adam" },
    shuffle: { type: "bool", value: true },
  });
  const latest = Object.fromEntries(record.metrics.map((metric) => [metric.name, [metric.value, metric.step]]));
  expect(latest).toEqual({ loss: [0.3, 3], auc: [0.9, 3], f1: [0.7, 2], epoch: [1, 2n ** 63n - 1n] });
  expect(typeof record.parameters.seed?.value).toBe("number");
  expect(typeof record.parameters.learning_rate?.value).toBe("number");
  expect(record).not.toHaveProperty("parent_run_id");
  expect(record).not.toHaveProperty("source");
  const found = await experiments.searchRuns({ experiment: "ts-churn", run_ids: [runId] });
  expect(found.items.map((summary) => summary.run_id)).toEqual([runId]);
  expect(found.items[0]?.parameters).toEqual(record.parameters);
  const epoch = await experiments.getMetricHistory(runId, "epoch");
  expect(epoch.items.map((point) => point.step)).toEqual([2n ** 63n - 1n]);
  const history = await experiments.getMetricHistory(runId, "loss");
  expect(history.items.map((point) => [point.step, point.value])).toEqual([
    [1, 0.5],
    [2, 0.4],
    [3, 0.3],
  ]);
  expect(() => handle?.logMetric(new Metric("loss", 0.1))).toThrow(
    expect.objectContaining({ code: "WYRD_EXPERIMENT_409_RUN_CLOSED" }),
  );
});

test("a trial publishes outputs and links Cards", async () => {
  const experiments = WyrdClient.connect().experiments;
  const directory = mkdtempSync(join(tmpdir(), "wyrd-experiment-"));
  const report = join(directory, "report.csv");
  writeFileSync(report, "step,auc\n1,0.9\n");
  const outputs = join(directory, "outputs");
  mkdirSync(join(outputs, "by-step"), { recursive: true });
  writeFileSync(join(outputs, "a.txt"), "a");
  writeFileSync(join(outputs, "by-step", "b.txt"), "b");
  const training = new verify.Data("ts-training", {
    interface: { kind: "Parquet", meta: { compression: "Snappy" } },
    schema: { columns: [{ name: "x", dtype: "float64" }] },
    stats: {
      row_count: 1,
      col_count: 1,
      byte_count: 1,
      sha256: "c4f7700b380aff2662e88d034154d1890c33d3c12c8dda1a0ca9481f43bb9906",
    },
  });
  const predictions = (actual: (bigint | null)[], probability: (number | null)[]) =>
    new Table({
      actual: vectorFromArray(actual, new Int64()),
      probability: vectorFromArray(probability, new Float64()),
    });

  const published = await experiments.withRun({ experiment: "ts-churn", runName: "published" }, async (run) => {
    const trainingRef = await run.logData(training, { role: "input", context: "training" });
    expect(trainingRef).toMatchObject({ kind: "Data", name: "ts-training", uid: expect.any(String) });
    run.logMetric(new Metric("auc", 0.9, { step: 1 }));
    expect(await run.logCard(trainingRef, { role: "input", context: "evaluation" })).toEqual(trainingRef);

    const plot = await run.logPlot(PNG, { path: "plots/loss.png" });
    const plotFile = join(directory, "loss.png");
    writeFileSync(plotFile, PNG);
    expect(await run.logPlot(plotFile, { path: "plots/loss.png" })).toEqual(plot);
    const curveFile = await run.logPlot(plotFile, { path: "plots/curve.png" });
    expect(curveFile).toMatchObject({ kind: "Artifact", uid: expect.any(String) });
    const textFile = join(directory, "text.png");
    writeFileSync(textFile, "not an image");
    const text = await run.logText("first", { path: "notes/summary.txt" });
    const json = await run.logJson({ auc: 0.9, classes: [0, 1] }, { path: "metrics/final.json" });
    const file = await run.logArtifact(report);
    const tree = await run.logArtifact(outputs, { path: "outputs" });
    expect(await run.logArtifact(file, { path: "reports/again.csv" })).toEqual(file);
    const changed = await run.logText("second", { path: "notes/summary.txt" });
    expect(changed).not.toEqual(text);
    expect(await run.logText("second", { path: "notes/summary.txt" })).toEqual(changed);
    await expect(run.logData(file)).rejects.toMatchObject({ code: INVALID });

    for (const refused of [
      () => run.logText("x", { path: "../escape.txt" }),
      () => run.logPlot(Buffer.from("not an image"), { path: "plots/bad.png" }),
      () => run.logPlot(PNG, { path: "plots/bad.jpg" }),
      () => run.logPlot(plotFile, { path: "plots/mislabeled.jpg" }),
      () => run.logPlot(textFile, { path: "plots/text.png" }),
      () => run.logPlot(join(directory, "missing.png"), { path: "plots/missing.png" }),
      () => run.logJson({ a: 1 }, { path: "metrics/final.txt" }),
    ]) {
      await expect(refused()).rejects.toMatchObject({ code: INVALID });
    }

    const table = await run.logTable(predictions([1n, 0n, null], [0.9, 0.2, 0.4]), { name: "predictions" });
    const batch = predictions([1n], [null]).batches[0] as RecordBatch;
    expect(await run.logTable(batch, { name: "predictions" })).toEqual(table);
    const chunked = predictions([0n], [0.6]).concat(predictions([null], [null]));
    expect(chunked.batches).toHaveLength(2);
    expect(await run.logTable(chunked, { name: "predictions" })).toEqual(table);
    const empty = await run.logTable(predictions([], []), { name: "holdout" });
    expect(empty.table_name).not.toEqual(table.table_name);
    return { runId: run.runId, trainingRef, plot, curveFile, json, file, tree, text, changed, table };
  });

  for (const ref of [published.plot, published.json, published.file, published.tree]) {
    expect(ref).toMatchObject({ kind: "Artifact", uid: expect.any(String) });
  }
  const record = await readUntil(published.runId, complete);
  expect(record.status).toBe("finished");
  expect(record.cards).toEqual(
    expect.arrayContaining([
      { card: published.trainingRef, role: "input", context: "training" },
      { card: published.trainingRef, role: "input", context: "evaluation" },
    ]),
  );
  expect(published.table).not.toHaveProperty("expected_rows");
  expect(record.table_outputs.map((output) => [output.name, output.expected_rows]).sort()).toEqual([
    ["holdout", 0],
    ["predictions", 6],
  ]);
  const current = Object.fromEntries(
    (await experiments.listArtifacts(published.runId)).items.map((item) => [item.path, item.card.uid]),
  );
  expect(current).toMatchObject({
    "plots/loss.png": published.plot.uid,
    "plots/curve.png": published.curveFile.uid,
    "notes/summary.txt": published.changed.uid,
    "report.csv": published.file.uid,
    "reports/again.csv": published.file.uid,
    outputs: published.tree.uid,
  });
  const history = await experiments.listArtifacts(published.runId, { path: "notes/summary.txt", history: true });
  expect(new Set(history.items.map((item) => item.card.uid))).toEqual(
    new Set([published.text.uid, published.changed.uid]),
  );

  const rows = await (await Bifrost.connect()).sql(
    `SELECT actual, probability FROM ${published.table.table_name} WHERE run_id = $1 ORDER BY probability NULLS FIRST`,
    [published.runId],
    z.object({ actual: z.bigint().nullable(), probability: z.number().nullable() }),
  );
  expect(rows).toEqual([
    { actual: 1n, probability: null },
    { actual: null, probability: null },
    { actual: 0n, probability: 0.2 },
    { actual: null, probability: 0.4 },
    { actual: 0n, probability: 0.6 },
    { actual: 1n, probability: 0.9 },
  ]);

  const notes = (...values: (string | null)[]) => new Table({ note: vectorFromArray(values, new Utf8()) });
  const bifrost = await Bifrost.connect();

  // The same values at other chunk boundaries append in order to one output.
  const chunked = await experiments.startRun({ experiment: "ts-churn", runName: "chunked" });
  const whole = await chunked.logTable(notes("a", "b", null), { name: "notes" });
  expect(await chunked.logTable(notes("a").concat(notes(), notes("b", null)), { name: "notes" })).toEqual(whole);
  await chunked.end();
  const chunkedRecord = await readUntil(chunked.runId, complete);
  expect(chunkedRecord.table_outputs.map((output) => [output.name, output.expected_rows])).toEqual([["notes", 6]]);
  const chunkedRows = await bifrost.sql(
    `SELECT note FROM ${whole.table_name} WHERE run_id = $1 ORDER BY note NULLS FIRST`,
    [chunked.runId],
    z.object({ note: z.string().nullable() }),
  );
  expect(chunkedRows.map((row) => row.note)).toEqual([null, null, "a", "a", "b", "b"]);

  // A row over the frame ceiling is refused. Rows accepted before it in the
  // same call stay, exactly once, and the Run can no longer finish; a refusal
  // before anything was accepted leaves the Run recording.
  const oversized = "x".repeat(5 * 1024 * 1024);
  for (const [data, accepted] of [
    [notes("accepted").concat(notes(oversized)), ["accepted"]],
    [notes("first", "second", oversized), ["first", "second"]],
    [notes(oversized).concat(notes("never sent")), []],
  ] as const) {
    const run = await experiments.startRun({ experiment: "ts-churn", runName: "partial" });
    const output = await run.logTable(notes(), { name: "notes" });
    await expect(run.logTable(data, { name: "notes" })).rejects.toMatchObject({
      code: "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE",
    });
    const landed = await bifrost.sql(
      `SELECT note FROM ${output.table_name} WHERE run_id = $1 ORDER BY note`,
      [run.runId],
      z.object({ note: z.string() }),
    );
    expect(landed.map((row) => row.note)).toEqual([...accepted].sort());
    if (accepted.length > 0) {
      await expect(run.end()).rejects.toMatchObject({ code: "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE" });
      const record = await experiments.getRun(run.runId);
      expect(record.status).toBe("running");
      expect(record.table_outputs.map((bound) => bound.name)).toEqual(["notes"]);
    } else {
      await run.logTable(notes("recovered"), { name: "notes" });
      expect((await run.end()).status).toBe("finished");
    }
  }
});

test("portable rows record a typed table", async () => {
  const experiments = WyrdClient.connect().experiments;
  const typed = new Schema([new Field("note", new Utf8(), true), new Field("weight", new Float64(), true)]);
  const logged = await experiments.withRun({ experiment: "ts-portable", runName: "rows" }, async (run) => {
    const refusals = {
      "a repeated column": [new TableData(["a", "a"], []), INVALID],
      "a short row": [new TableData(["a", "b"], [[1]]), INVALID],
      "a NaN cell": [new TableData(["a"], [[Number.NaN]]), "WYRD_SPEC_400_VALIDATION"],
      "an infinite cell": [new TableData(["a"], [[Number.POSITIVE_INFINITY]]), "WYRD_SPEC_400_VALIDATION"],
      "an untyped all-null column": [new TableData(["a"], [[null]]), INVALID],
      "untyped empty rows": [new TableData(["a"], []), INVALID],
      "a column of mixed kinds": [new TableData(["a"], [["x"], [1]]), INVALID],
    } as const;
    for (const [name, [data, code]] of Object.entries(refusals)) {
      const error = await run.logTable(data, { name: "scores" }).catch((caught: unknown) => caught);
      expect(error, name).toBeInstanceOf(WyrdError);
      expect((error as WyrdError).code, name).toBe(code);
    }
    const scores = await run.logTable(
      new TableData(
        ["label", "actual", "probability", "kept"],
        [
          ["a", 1, 0.5, true],
          [null, -(2 ** 52), 1, null],
          ["c", null, null, false],
        ],
      ),
      { name: "scores" },
    );
    const held = await run.logTable(new TableData(["note", "weight"], [[null, null]], { schema: typed }), {
      name: "held",
    });
    const empty = await run.logTable(new TableData(["note", "weight"], [], { schema: typed }), { name: "empty" });
    expect(new Set([scores.table_name, held.table_name, empty.table_name]).size).toBe(3);
    return { runId: run.runId, scores, held };
  });

  const record = await readUntil(logged.runId, complete);
  expect(Object.fromEntries(record.table_outputs.map((output) => [output.name, output.expected_rows]))).toEqual({
    scores: 3,
    held: 1,
    empty: 0,
  });
  const bifrost = await Bifrost.connect();
  const rows = await bifrost.sql(
    `SELECT label, actual, probability, kept FROM ${logged.scores.table_name} WHERE run_id = $1 ORDER BY label NULLS FIRST`,
    [logged.runId],
    z.object({
      label: z.string().nullable(),
      actual: z.bigint().nullable(),
      probability: z.number().nullable(),
      kept: z.boolean().nullable(),
    }),
  );
  expect(rows).toEqual([
    { label: null, actual: -(2n ** 52n), probability: 1, kept: null },
    { label: "a", actual: 1n, probability: 0.5, kept: true },
    { label: "c", actual: null, probability: null, kept: false },
  ]);
  const heldRows = await bifrost.sql(
    `SELECT note, weight FROM ${logged.held.table_name} WHERE run_id = $1`,
    [logged.runId],
    z.object({ note: z.string().nullable(), weight: z.number().nullable() }),
  );
  expect(heldRows).toEqual([{ note: null, weight: null }]);
});

test("a recorded Artifact downloads current and earlier bytes", async ({ server }) => {
  const experiments = WyrdClient.connect().experiments;
  const directory = mkdtempSync(join(tmpdir(), "wyrd-download-"));
  const outputs = join(directory, "outputs");
  mkdirSync(join(outputs, "by-step"), { recursive: true });
  writeFileSync(join(outputs, "a.txt"), "a");
  writeFileSync(join(outputs, "by-step", "b.txt"), "bb");
  const logged = await experiments.withRun({ experiment: "ts-downloads", runName: "snapshots" }, async (run) => ({
    runId: run.runId,
    first: await run.logText("first", { path: "notes/summary.txt" }),
    second: await run.logText("second take", { path: "notes/summary.txt" }),
    tree: await run.logArtifact(outputs, { path: "outputs" }),
  }));
  const before = await readUntil(logged.runId, complete);

  const current = join(directory, "current");
  expect(await experiments.downloadArtifact(logged.runId, "notes/summary.txt", current)).toEqual({ bytes_written: 11 });
  expect(readFileSync(join(current, "summary.txt"), "utf8")).toBe("second take");
  const earlier = join(directory, "earlier");
  expect(
    await experiments.downloadArtifact(logged.runId, "notes/summary.txt", earlier, { artifact: logged.first }),
  ).toEqual({ bytes_written: 5 });
  expect(readFileSync(join(earlier, "summary.txt"), "utf8")).toBe("first");
  await experiments.downloadArtifact(logged.runId, "notes/summary.txt", earlier, { artifact: logged.second });
  expect(readFileSync(join(earlier, "summary.txt"), "utf8")).toBe("second take");
  const tree = join(directory, "tree");
  expect(await experiments.downloadArtifact(logged.runId, "outputs", tree)).toEqual({ bytes_written: 3 });
  expect(readFileSync(join(tree, "by-step", "b.txt"), "utf8")).toBe("bb");

  const refused = join(directory, "refused");
  const foreign = WyrdClient.connect({
    credential: server.bootstrapServiceInTenant(server.seedTenant("ts-download-other"), ["admin"], "ts-download-other"),
  }).experiments;
  const denied = WyrdClient.connect({ credential: server.scopedApiKey("ts_download_denied", []) }).experiments;
  const refusals = {
    "a path without an output": [() => experiments.downloadArtifact(logged.runId, "notes/x.txt", refused), INVALID],
    "a prefix of a recorded path": [() => experiments.downloadArtifact(logged.runId, "notes", refused), INVALID],
    "an Artifact recorded at another path": [
      () => experiments.downloadArtifact(logged.runId, "notes/summary.txt", refused, { artifact: logged.tree }),
      INVALID,
    ],
    "an unknown Run": [
      () => experiments.downloadArtifact("01900000-0000-7000-8000-000000000000", "notes/summary.txt", refused),
      "WYRD_EXPERIMENT_404_RUN_NOT_FOUND",
    ],
    "another tenant": [
      () => foreign.downloadArtifact(logged.runId, "notes/summary.txt", refused),
      "WYRD_EXPERIMENT_404_RUN_NOT_FOUND",
    ],
  } as const;
  for (const [name, [download, code]] of Object.entries(refusals)) {
    const error = await download().catch((caught: unknown) => caught);
    expect(error, name).toBeInstanceOf(WyrdError);
    expect((error as WyrdError).code, name).toBe(code);
  }
  const forbidden = await denied
    .downloadArtifact(logged.runId, "notes/summary.txt", refused)
    .catch((caught: unknown) => caught);
  expect((forbidden as WyrdError).code).toMatch(/_403_/);
  expect(existsSync(refused)).toBe(false);
  expect((await experiments.getRun(logged.runId)).cards).toEqual(before.cards);
});

test("a callback error ends the Run failed and keeps the error", async () => {
  const experiments = WyrdClient.connect().experiments;
  let runId = "";
  await expect(
    experiments.withRun({ experiment: "ts-churn", runName: "diverged" }, (run) => {
      runId = run.runId;
      run.logMetric(new Metric("loss", 9, { step: 1 }));
      throw new Error("diverged");
    }),
  ).rejects.toThrow("diverged");
  const failed = await readUntil(runId, complete);
  expect(failed.status).toBe("failed");
  expect(failed.metrics.map((metric) => metric.name)).toEqual(["loss"]);

  const abort = new AbortController();
  await expect(
    experiments.withRun({ experiment: "ts-churn", runName: "cancelled" }, (run) => {
      runId = run.runId;
      abort.abort();
      abort.signal.throwIfAborted();
    }),
  ).rejects.toMatchObject({ name: "AbortError" });
  expect((await readUntil(runId, complete)).status).toBe("killed");

  await experiments.withRun({ experiment: "ts-churn", runName: "ended-early" }, async (run) => {
    runId = run.runId;
    await run.end("killed");
  });
  expect((await readUntil(runId, complete)).status).toBe("killed");
});

test("ending a handle again returns the same Run", async () => {
  const experiments = WyrdClient.connect().experiments;
  const run = await experiments.startRun({ experiment: "ts-churn", runName: "ended-twice" });
  run.logMetric(new Metric("loss", 0.5, { step: 1 }));
  const first = await run.end();
  const again = await run.end("finished");
  expect([again.run_id, again.status, again.ended_at]).toEqual([first.run_id, "finished", first.ended_at]);

  await expect(run.end("failed")).rejects.toMatchObject({ code: "WYRD_EXPERIMENT_409_STATUS_CONFLICT" });
  expect(() => run.logMetric(new Metric("loss", 0.1, { step: 2 }))).toThrow(
    expect.objectContaining({ code: "WYRD_EXPERIMENT_409_RUN_CLOSED" }),
  );
  expect(run.status).toBe("finished");
  const record = await readUntil(run.runId, complete);
  expect([record.status, record.ended_at]).toEqual(["finished", first.ended_at]);
  const history = await experiments.getMetricHistory(run.runId, "loss");
  expect(history.items.map((point) => [point.step, point.value])).toEqual([[1, 0.5]]);
});

test("a failed drain keeps the Run open and resume continues it", async () => {
  const experiments = WyrdClient.connect().experiments;
  const seeded = (record: RunRecord) => record.parameters.seed?.value === 1;
  let runId = "";
  const both = await experiments
    .withRun({ experiment: "ts-churn", runName: "conflicting" }, async (run) => {
      runId = run.runId;
      run.logParameter(new Parameter("seed", 1));
      await readUntil(runId, seeded);
      run.logParameter(new Parameter("seed", 2));
      throw new Error("training failed");
    })
    .catch((error: unknown) => error);
  expect(both).toBeInstanceOf(AggregateError);
  const [training, cleanup] = (both as AggregateError).errors;
  expect(training).toMatchObject({ message: "training failed" });
  expect(cleanup).toMatchObject({ code: "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT" });
  const open = await experiments.getRun(runId);
  expect(open.status).toBe("running");

  const resumed = await experiments.resumeRun(runId, { recordHardware: true });
  expect([resumed.runId, resumed.experimentRef]).toEqual([runId, open.experiment_ref]);
  resumed.logParameter(new Parameter("seed", 1));
  resumed.logMetric(new Metric("loss", 0.2, { step: 1 }));
  expect(await resumed.end()).toMatchObject({ run_id: runId, status: "finished" });
  const record = await readUntil(runId, complete);
  expect(record.status).toBe("finished");
  expect(record.parameters).toEqual({ seed: { type: "int", value: 1 } });
  expect(record.hardware.enabled).toBe(true);
  expect(record.hardware.measurements).toContain("memory.total_memory");

  await expect(
    experiments.withRun({ experiment: "ts-churn", runName: "conflict-at-exit" }, async (run) => {
      runId = run.runId;
      run.logParameter(new Parameter("seed", 1));
      await readUntil(runId, seeded);
      run.logParameter(new Parameter("seed", 2));
    }),
  ).rejects.toMatchObject({ code: "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT" });
  expect((await experiments.getRun(runId)).status).toBe("running");

  const refused = await experiments.resumeRun(runId);
  refused.logParameter(new Parameter("seed", 2));
  await expect(refused.end()).rejects.toMatchObject({ code: "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT" });
  await expect(refused.end()).rejects.toMatchObject({ code: "WYRD_EXPERIMENT_409_RUN_CLOSED" });
  expect((await experiments.getRun(runId)).status).toBe("running");
});

/** A Node program that starts a sampling Run and exits without ending it. */
const ABANDONED = `
import { Metric, WyrdClient } from "wyrd-ai";
const run = await WyrdClient.connect().experiments.startRun({ experiment: "ts-churn", runName: "abandoned", recordHardware: true });
run.logMetric(new Metric("loss", 1, { step: 1 }));
console.log(run.runId);
`;

test("an unended sampling handle lets Node exit", async () => {
  const { stdout } = await promisify(execFile)(process.execPath, ["--input-type=module", "-e", ABANDONED], {
    cwd: import.meta.dirname,
    env: process.env,
    timeout: 60_000,
  });
  const runId = stdout.trim();

  await readUntil(runId, (record) => record.status === "running");
  const resumed = await WyrdClient.connect().experiments.resumeRun(runId);
  resumed.logMetric(new Metric("loss", 0.5, { step: 2 }));
  await resumed.end();
  expect((await readUntil(runId, complete)).status).toBe("finished");
});

test("a trial samples its hardware", async () => {
  const experiments = WyrdClient.connect().experiments;
  const runId = await experiments.withRun(
    { experiment: "ts-churn", runName: "sampled", recordHardware: true },
    async (run) => {
      await sleep(500);
      run.logMetric(new Metric("loss", 0.5, { step: 1 }));
      return run.runId;
    },
  );
  const record = await readUntil(runId, complete);
  expect(record.hardware.enabled).toBe(true);
  expect(record.hardware.measurements).toEqual(
    expect.arrayContaining(["cpu.cpu_percent_utilization", "memory.total_memory", "process.resident_memory"]),
  );
  const rows = await (await Bifrost.connect()).sql(
    "SELECT DISTINCT name, unit, scope FROM bifrost.experiments.hardware " +
      "WHERE run_id = $1 AND scope <> 'core' AND scope <> 'interface' ORDER BY name",
    [runId],
    z.object({ name: z.string(), unit: z.string(), scope: z.string() }),
  );
  expect(rows).toEqual(
    expect.arrayContaining([
      { name: "process.resident_memory", unit: "bytes", scope: "process" },
      { name: "memory.total_memory", unit: "bytes", scope: "host" },
    ]),
  );

  const plain = await experiments.withRun({ experiment: "ts-churn", runName: "unsampled" }, (run) => {
    run.logMetric(new Metric("loss", 0.5, { step: 1 }));
    return run.runId;
  });
  expect((await readUntil(plain, complete)).hardware).toEqual({ enabled: false });
});

test("the guide program records a Run", async () => {
  const program = join(import.meta.dirname, "../../../../../examples/track-an-experiment/train.ts");
  const { stdout } = await promisify(execFile)(process.execPath, [program], { env: process.env, timeout: 60_000 });
  const [status, runId = ""] = stdout.trim().split(": Run ");
  expect(status).toBe("finished");

  const record = await readUntil(runId, complete);
  expect(record.experiment_ref.name).toBe("churn-training");
  expect(record.parameters).toEqual({
    learning_rate: { type: "float", value: 0.05 },
    max_depth: { type: "int", value: 3 },
  });
  const experiments = WyrdClient.connect().experiments;
  const history = await experiments.getMetricHistory(runId, "loss");
  expect(history.items.map((point) => [point.step, point.value])).toEqual([
    [1, 0.52],
    [2, 0.41],
    [3, 0.33],
  ]);
  expect((await experiments.listArtifacts(runId)).items.map((item) => item.path)).toEqual(["notes/summary.txt"]);
});
