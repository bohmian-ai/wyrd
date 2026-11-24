import { tableFromArrays } from "apache-arrow";
import { expect, test } from "vitest";

import { WyrdClient } from "wyrd-ai";

type NativeWyrdClient = Parameters<typeof WyrdClient.fromNative>[0];

const MAX = "9223372036854775807";
const MIN = "-9223372036854775808";
const UNSAFE = "9007199254740993";

/** One metric sample as the shared client serializes it, at the largest step. */
const POINT = `{"name": "loss", "value": 3, "step": ${MAX}, "timestamp": "2026-11-23T00:00:00Z", "recorded_at": "2026-11-23T00:00:00Z"}`;

/** Summary fields as the shared client serializes them, with integers at the signed 64-bit bounds. */
const SUMMARY_FIELDS = `
  "run_id": "01a20b4a-0000-7000-8000-000000000001",
  "experiment_ref": {"kind": "Experiment", "name": "bounds", "version": "1.0.0"},
  "status": "finished",
  "started_at": "2026-11-23T00:00:00Z",
  "labels": {},
  "parameters": {
    "largest": {"type": "int", "value": ${MAX}},
    "smallest": {"type": "int", "value": ${MIN}},
    "seed": {"type": "int", "value": 42},
    "rate": {"type": "float", "value": 1e300},
    "whole": {"type": "float", "value": 2.0},
    "shuffle": {"type": "bool", "value": true},
    "options": {"type": "json", "value": {"count": ${UNSAFE}, "step": ${MAX}, "type": "int", "value": ${MAX}}}
  },
  "metrics": [${POINT}],
  "recording": "complete"`;
const SUMMARY = `{${SUMMARY_FIELDS}}`;
const OUTPUT = `{"name": "predictions", "table_uid": "t", "table_name": "bifrost.experiments.p", "expected_rows": ${UNSAFE}}`;
const RECORD = `{${SUMMARY_FIELDS}, "cards": [], "hardware": {"enabled": false}, "table_outputs": [${OUTPUT}]}`;

/** A client whose native experiment handles answer the fixtures above. */
function client(): WyrdClient {
  const run = {
    runId: "01a20b4a-0000-7000-8000-000000000001",
    runName: null,
    experimentRefJson: '{"kind": "Experiment", "name": "bounds", "version": "1.0.0"}',
    async logTable() {
      return { valueJson: OUTPUT };
    },
    async end() {
      return { valueJson: SUMMARY };
    },
  };
  const experiments = {
    async startRun() {
      return { handle: run, error: null };
    },
    async getRun() {
      return { valueJson: RECORD };
    },
    async searchRuns() {
      return { valueJson: `{"items": [${SUMMARY}], "recording": "complete"}` };
    },
    async getMetricHistory() {
      return {
        valueJson: `{"items": [${POINT}], "next_cursor": "c", "recording": "pending"}`,
      };
    },
  };
  return WyrdClient.fromNative({ experiments: () => experiments } as unknown as NativeWyrdClient);
}

/** What every summary read must carry: exact signed 64-bit ints, numbers elsewhere. */
function expectExact(summary: { parameters: object; metrics: readonly { step: unknown; value: unknown }[] }): void {
  expect(summary.parameters).toEqual({
    largest: { type: "int", value: BigInt(MAX) },
    smallest: { type: "int", value: BigInt(MIN) },
    seed: { type: "int", value: 42 },
    rate: { type: "float", value: 1e300 },
    whole: { type: "float", value: 2 },
    shuffle: { type: "bool", value: true },
    options: { type: "json", value: { count: Number(UNSAFE), step: Number(MAX), type: "int", value: Number(MAX) } },
  });
  expect(summary.metrics.map((point) => [point.step, point.value])).toEqual([[BigInt(MAX), 3]]);
}

// Internal: fake native results carry bounds no real Run reaches cheaply, such
// as an output count past 2^53, so the read projection is proven exactly.
test("tracking reads keep signed 64-bit integers exact and JSON values JSON", async () => {
  const experiments = client().experiments;

  const record = await experiments.getRun("01a20b4a-0000-7000-8000-000000000001");
  expectExact(record);
  expect(record.table_outputs.map((output) => output.expected_rows)).toEqual([BigInt(UNSAFE)]);
  expectExact((await experiments.searchRuns()).items[0] as never);
  const history = await experiments.getMetricHistory(record.run_id, "loss");
  expect([history.items.map((point) => point.step), history.next_cursor, history.recording]).toEqual([
    [BigInt(MAX)],
    "c",
    "pending",
  ]);

  const run = await experiments.startRun({ experiment: "bounds" });
  const output = await run.logTable(tableFromArrays({ x: Float64Array.from([1]) }), { name: "predictions" });
  expect(output.expected_rows).toBe(BigInt(UNSAFE));
  expectExact(await run.end());
});
