---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009]
depends_on: [TASK-003A, TASK-003B]
---

# Publish experiment results and sample hardware from all SDKs

A scientist uses an explicit Run handle in Python, Rust or TypeScript to record
parameters/metrics, publish plots/tables and link Cards. Managed cleanup preserves
training errors and optional hardware observation works through the shared client.

Maintainer direction: the current Python and TypeScript integrations are rejected
until they follow Wyrd's SDK conventions. Complete
[TASK-004A](TASK-004A-standard-sdk-projections.md) before accepting this task or
using those SDK projections as a delivered dependency. Existing results below
remain historical execution evidence, not approval of the rejected API shape.

Maintainer direction (2026-11-24): log_table remains rejected until
[the revised R2](../review/task-004-r1-fc92e09b2-20261124/TASK-004-R2-preserve-partial-table-failure.md)
implements the agreed shared ingestion design, extracts pure dtype mappings into
existing wyrd-types, removes the rejected language-specific implementations and
passes the required stale-logic source sweep. Reuse/extend existing tests; passing
historical journeys alone does not establish deletion or shared ownership. This
is approved implementation direction under the existing behavior contract.

## Flow and owners

This handoff consumes TASK-003A under approved spec revision 10.
TASK-003B supplies the verified authorization-parent integration baseline before
this recording work resumes; it adds no tracking behavior or spec prerequisite.

Follow [the tracking interface](../spec.md#public-tracking-interface-appendix),
[publication design](../design/experiment-public-interface.md#artifacts-plots-and-tables)
and [hardware baseline](../spec.md#hardware-fields-and-sampling-reuse).
TASK-003A supplies revised Run handles, writer/lifecycle, query/server contracts
and the native log_table registration/Arrow-ingest core. Project that core through
Python/TypeScript here; do not reimplement registration or completeness.
Extend wyrd-client with publication helpers using existing Cards declaration,
serialization, upload/download and storage activation. Add portable sampling here,
not in each wrapper. OpsML's inspected HardwareMetricLogger and HardwareQueue are
source references for portable sysinfo behavior; adapt to Wyrd, no legacy dependency
or alias. Process resident memory/disk interval I/O are required additions.

Project shared behavior through sdks/wyrd-sdk-python (all six PyO3/export/stub
layers), sdks/wyrd-sdk-ts native/public wrappers and the Rust SDK. Concrete immutable
Metric/Parameter values and dictionary/object input convenience normalize to the
same validation. Use the existing runtime bridge and native error path; no wrapper-
owned durable state or ad hoc Tokio runtimes. Include SDK examples/docs and affected
fixture/schema projections. Python-only framework conversion stays at that edge;
Rust/TS have no log_model. Their log_card links exact Models.

Open server-facing handles through the existing `WyrdClient` and pass the same
client to Cards/storage/Bifrost consumers; do not add SDK-owned credentials or
token/renewal logic. Authorization and tenant checks remain with those resource
owners. Role fixtures use resource/action operations, with object scope on the
binding rather than embedded in a role operation. Preserve the integrated
tenant-wide editor/admin experiment access; per-Experiment authorization is a
separate follow-up, not part of this SDK task.

Inputs are TASK-003A's writer/table-output core, ordinary Cards/exact references
and local files, rendered image bytes or supported typed tabular inputs. Outputs
are ordinary exact Artifact/Model/Data references, native resolved Bifrost table
references, queued Run associations and queryable tracking/hardware history
consumed by TASK-005/006/008. No public flush, raw model auto-construction,
per-Run result table or GPU collector.

## Acceptance scenarios, in implementation order

Append actual assertion locations, exact commands, RED/GREEN and limitations.

1. **Managed typed recording reads back** (REQ-001–005). Using TASK-003A's real
   server/core, open a Python context and TS withRun, log typed Parameter/Metric
   values, then return normally and read the finished Run. Enter creates no second
   Run; read-only results open no writer. Run the equivalent explicit awaited Rust
   flow. Add singular field dictionaries/plural sequences/mappings and TS bigint
   edges; values/readback agree, competing batch options/unknown fields/invalid
   values fail before enqueue. Tier 1 in each SDK's native language plus type/export
   checks. Missing wrappers should be the first RED, not a fake Rust emulation of
   Python/Node lifetime.
   - Evidence. Python: `tests/integration/test_experiment_tracking.py::test_a_managed_trial_records_typed_and_dictionary_values`.
     TS: `tests/integration/experiment-tracking.test.ts` "a managed trial records typed and object values" (bigint int, bigint step, unsafe-number→float).
     Rust: existing `experiment_tracking::{trial_records_and_reads_back, refused_records_leave_history_unchanged}` (19/19, /tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/exp-regression2.log).
     RED: Python `ModuleNotFoundError: No module named 'wyrd.experiment'` (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/py-red.log); TS `Cannot read properties of undefined (reading 'withRun')` and
     "does not provide an export named 'Metric'" (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/ts-red.log). GREEN: Python 7 passed (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/py-ex.log); TS 7 passed (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/ts-ex.log).
     Exports/types: `tests/unit/test_public_exports.py`, `py:lints`/`py:typecheck`, `ts:typecheck`, `ts:napi:check`, `codegen:check` PASS.
2. **Publish and immediately use an association** (REQ-003, REQ-006–007).
   On a live handle, log a Data Card/exact reference and immediately record a
   Run-scoped Metric before analytical visibility. Log a plot,
   native table, text, JSON, a file/directory and an existing Artifact; link exact
   input/output Cards/context. Existing attachment does not upload again; helpers
   return ordinary exact Card references or the native table's resolved Bifrost
   reference, readable through TASK-003A's recorded-result queries and Oracle.
   Python log_model uses existing Card serialization; other SDKs link via log_card.
   Tier 1 three-SDK scientist journeys, including supported dataframe/Matplotlib
   conversions in Python only. Table values/nulls preserve their typed schema;
   unsupported framework/object values require explicit conversion.
   - Evidence. Rust `experiment_tracking::a_trial_publishes_outputs_and_links_cards`: RED `unwrap_failed` on the missing helper (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/s2-red.log), GREEN (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/s2-green.log).
     Python `test_a_trial_publishes_outputs_and_links_cards` (Matplotlib figure, pandas/polars/pyarrow tables, log_model, typed nulls read via Bifrost SQL).
     TS "a trial publishes outputs and links Cards" (authored `verify.Data`, Arrow Table/RecordBatch, Int64/Float64 nulls read via Bifrost SQL).
     Python/TS GREEN as scenario 1. TS has no log_model; logCard links exact Cards.
3. **Snapshots and publication failure remain usable** (REQ-004, REQ-006).
   Reuse a logical path with changed content: current output changes, exact prior
   history remains. Reject unsafe paths/invalid table/image representations without
   publishing malformed outputs. If publication succeeds and association fails,
   expose its exact reference; retry attaches it without rollback deletion or
   duplicate publication. Tier 1 readback/storage journey plus Tier 2 fault paths.
   - Evidence. Rust `experiment_tracking::a_published_output_survives_a_refused_association` RED/GREEN (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/s2-red.log, /tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/s2-green.log);
     `incompatible_table_outputs_are_refused_without_forks`. Python/TS publication journeys assert changed text at the same path, prior history
     (`listArtifacts(..., {history: true})`), same reference for unchanged content and existing Artifacts, and `WYRD_EXPERIMENT_422_INVALID_INPUT` for
     `../` paths, non-image bytes, a mismatched image extension and non-`.json` paths.
4. **Cleanup and resume preserve the application** (REQ-001–005).
   Raise a training/callback error after logging; cleanup attempts drain and failed
   end, preserves the original error and exposes cleanup failure (TS AggregateError
   for both). Explicit cancellation ends killed. Failed drain cannot claim finished;
   sequential resume preserves accepted history but not unsent lost buffer. Test
   sampler/writer shutdown in Python and Node, Rust explicit end separately.
   Tier 1 SDK lifetime journeys plus deterministic delivery-fault integration.
   - Evidence. Python `test_a_training_error_ends_the_run_failed_and_keeps_the_error`, `test_a_failed_drain_keeps_the_run_open_and_resume_continues_it`
     (cleanup error attached as a note), `test_an_unended_sampling_handle_lets_python_exit`. TS "a callback error…", "a failed drain…"
     (`AggregateError` [callback, `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT`], Run stays `running`, resume finishes it), "an unended sampling handle
     lets Node exit" (child process). AbortError ends `killed`. Rust `experiment_tracking::stopped_trial_resumes_and_ends_once`. The delivery fault is a
     deterministic parameter conflict at final drain.
5. **Observe portable hardware honestly** (REQ-005, REQ-008–009). Enable sampling
   on the producing client, perform ordinary work and read observations before/end.
   Assert baseline CPU/per-core, host memory, network interval-byte meanings and
   process resident memory/disk additions with producer/scope/unit/resource/elapsed
   metadata. Hardware-disabled start adds no sampler; resume without sampling does
   not hide old hardware. Insufficient baseline/unavailable measurements produce
   limitations, never invented zero; sampler errors do not fail training, while
   publication failure remains explicit. Stop attempts a meaningful final sample
   before drain and cannot leave a sampler alive. Tier 2 sampler/counter tests plus
   real Tier 1 SDK readback on macOS arm64/Linux x86_64/Linux arm64; no synthetic
   host load. Capture actual platform coverage rather than assuming source reuse
   proves it. Hardware points use TASK-003A's separate hardware table and total.
   Read samples through the shared bounded Bifrost query API, preserving exact
   Run/Experiment, time bounds, producer/resource series and observed_at/sequence/
   ordinal continuation. HardwareRecording remains enabled/limitation metadata.
   - Evidence. Rust `experiment_tracking::a_trial_samples_its_hardware`: RED, Run stays Pending with `hardware.enabled: false` (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/s5-red.log), GREEN (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/s5-green.log).
     Tier 2 `wyrd-client` `experiments::hardware::tests::{a_sample_too_soon_reports_cpu_unavailable_never_zero,
     a_sample_over_an_interval_accounts_for_every_portable_field, a_resumed_sampler_keeps_recorded_limitations}`
     (`cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(/experiments/)'`). Python/TS "samples its hardware" journeys read
     `bifrost.experiments.hardware` and assert unsampled Runs read `{enabled: false}`.
     Platform coverage: run on Linux x86_64. The maintainer accepted the reused OpsML sysinfo sampling for macOS arm64 and Linux arm64 without a separate platform run.

## Commands, deviations and TDD

- Python: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -x -m integration tests/integration/test_experiment_tracking.py"`.
- TS: `… -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts"`.
- Rust SDK: `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^experiment_tracking::/)'` under the same wrapper.
- Docs example: `examples/track-an-experiment/train.{py,rs,ts}` embedded by `build-and-verify/observe/track-an-experiment.md`. Journeys:
  `wyrd-rust-examples::track_an_experiment track_an_experiment_records_a_run` (/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/ex-rust.log), Python `test_the_guide_program_records_a_run`,
  TS "the guide program records a Run". `mise run docs:check` PASS.
- Checks PASS: `fmt`, clippy `-D warnings` (wyrd-client, wyrd-sdk-python, wyrd-sdk-ts, wyrd-rust-examples), `check:deps`, `codegen:check`,
  `py:format:check`, `py:lints`, `py:typecheck`, `check:py-wheel-no-testing`, `ts:build`, `ts:typecheck`, `ts:lints`, `ts:format:check`,
  `ts:napi:check` (after commit), `git diff --check`.
- Mechanical deviations: png/jpeg-decoder dependencies validate plot bytes; Python declares Card holders before the queue reservation, while Rust
  reserves first; Python `start_run` options cross PyO3 as one mapping (no `too_many_arguments`); matplotlib is a dev dependency; Python/TS
  parameter readback keeps the tagged wire shape; TS reads unsafe integers back as `bigint` and treats a non-safe-integer `number` as a float;
  TS record classes do not validate on construction; validation happens when a record is logged. Experiment wire types were added to the TS
  generator's `WIRE_ROOTS`.
- TDD: Python and TypeScript each recorded one RED, from the missing wrapper, before any production code. Their scenarios 1–5 were then
  implemented together, so no per-scenario RED exists for them. Rust scenarios 2/3 and 5 recorded per-scenario RED. This is a partial TDD
  process violation, recorded here.
- Commits: 5862ec754, a0dfda4d5, 8dd667a39, 9b9015f92, 0e0e6b6a4.

## Verification owners and runners

Use `mise run test:rust-sdk:journey`, `mise run py:test:integration`,
`mise run ts:test:integration`, and focused shared-client sampler/writer tests.
Register new journeys in existing owners and record their actual focused selectors
before RED. Run Rust format/lints/check:deps/codegen:check; Python format/lints/
typecheck and production-wheel boundary check; TS build/typecheck/ts:napi:check.
Use existing platform SDK jobs for actual supported-platform sampling/lifetime
proof; report any unavailable platform rather than claiming parity from one host.
