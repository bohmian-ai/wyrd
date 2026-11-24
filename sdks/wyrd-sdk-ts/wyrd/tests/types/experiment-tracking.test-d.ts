// Compile-only: `mise run ts:typecheck` fails when an assertion here breaks.
import { expectTypeOf } from "vitest";

import type {
  CardRef,
  ExperimentRun,
  Experiments,
  JsonValue,
  MetricInput,
  MetricPoint,
  Page,
  ParameterInputValue,
  ParameterValue,
  RunArtifact,
  RunCardAssociation,
  RunRecord,
  RunSummary,
  RunTableOutput,
} from "wyrd-ai";

// Reads return the overlaid records, paged where the read pages.
expectTypeOf<Experiments["getRun"]>().returns.resolves.toEqualTypeOf<RunRecord>();
expectTypeOf<Experiments["searchRuns"]>().returns.resolves.toEqualTypeOf<Page<RunSummary>>();
expectTypeOf<Experiments["getMetricHistory"]>().returns.resolves.toEqualTypeOf<Page<MetricPoint>>();
expectTypeOf<Experiments["listArtifacts"]>().returns.resolves.toEqualTypeOf<Page<RunArtifact>>();
expectTypeOf<ExperimentRun["end"]>().returns.resolves.toEqualTypeOf<RunSummary>();
expectTypeOf<ExperimentRun["logTable"]>().returns.resolves.toEqualTypeOf<RunTableOutput>();
expectTypeOf<ExperimentRun["logCard"]>().returns.resolves.toEqualTypeOf<CardRef>();
expectTypeOf<RunRecord["table_outputs"][number]>().toEqualTypeOf<RunTableOutput>();
expectTypeOf<RunRecord["cards"][number]>().toEqualTypeOf<RunCardAssociation>();
expectTypeOf<RunRecord["metrics"][number]>().toEqualTypeOf<MetricPoint>();
expectTypeOf<Page<MetricPoint>["next_cursor"]>().toEqualTypeOf<string | undefined>();

// Signed 64-bit integers outside the safe range read as `bigint`; floats stay numbers.
expectTypeOf<MetricPoint["step"]>().toEqualTypeOf<number | bigint>();
expectTypeOf<MetricPoint["value"]>().toEqualTypeOf<number>();
expectTypeOf<RunTableOutput["expected_rows"]>().toEqualTypeOf<number | bigint | undefined>();
expectTypeOf<Extract<ParameterValue, { type: "int" }>["value"]>().toEqualTypeOf<number | bigint>();
expectTypeOf<Extract<ParameterValue, { type: "float" }>["value"]>().toEqualTypeOf<number>();
expectTypeOf<Extract<ParameterValue, { type: "bool" }>["value"]>().toEqualTypeOf<boolean>();
expectTypeOf<Extract<ParameterValue, { type: "str" }>["value"]>().toEqualTypeOf<string>();
expectTypeOf<Extract<ParameterValue, { type: "json" }>["value"]>().toEqualTypeOf<JsonValue>();
expectTypeOf<ParameterValue["type"]>().toEqualTypeOf<"int" | "float" | "bool" | "str" | "json">();

// Fields the server omits when unset are optional and never null.
expectTypeOf<RunSummary["run_name"]>().toEqualTypeOf<string | undefined>();
expectTypeOf<RunSummary["ended_at"]>().toEqualTypeOf<string | undefined>();
expectTypeOf<RunSummary["description"]>().toEqualTypeOf<string | undefined>();
expectTypeOf<RunRecord["parent_run_id"]>().toEqualTypeOf<RunSummary["run_id"] | undefined>();
expectTypeOf<RunCardAssociation["context"]>().toEqualTypeOf<string | undefined>();

// Exact integers may be written as `bigint`.
expectTypeOf<bigint>().toMatchTypeOf<ParameterInputValue>();
expectTypeOf<bigint>().toMatchTypeOf<NonNullable<MetricInput["step"]>>();
