---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 8
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009]
depends_on: [TASK-003A, TASK-003B]
---

# Publish experiment results and sample hardware from all SDKs

A scientist uses an explicit Run handle in Python, Rust or TypeScript to record
parameters/metrics, publish plots/tables and link Cards. Managed cleanup preserves
training errors and optional hardware observation works through the shared client.

## Flow and owners

This handoff consumes TASK-003A and draft spec revision 8. Owning architecture is
updated; explicit approval of revision 8 remains prerequisite to implementation.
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
3. **Snapshots and publication failure remain usable** (REQ-004, REQ-006).
   Reuse a logical path with changed content: current output changes, exact prior
   history remains. Reject unsafe paths/invalid table/image representations without
   publishing malformed outputs. If publication succeeds and association fails,
   expose its exact reference; retry attaches it without rollback deletion or
   duplicate publication. Tier 1 readback/storage journey plus Tier 2 fault paths.
4. **Cleanup and resume preserve the application** (REQ-001–005).
   Raise a training/callback error after logging; cleanup attempts drain and failed
   end, preserves the original error and exposes cleanup failure (TS AggregateError
   for both). Explicit cancellation ends killed. Failed drain cannot claim finished;
   sequential resume preserves accepted history but not unsent lost buffer. Test
   sampler/writer shutdown in Python and Node, Rust explicit end separately.
   Tier 1 SDK lifetime journeys plus deterministic delivery-fault integration.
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

## Verification owners and runners

Use `mise run test:rust-sdk:journey`, `mise run py:test:integration`,
`mise run ts:test:integration`, and focused shared-client sampler/writer tests.
Register new journeys in existing owners and record their actual focused selectors
before RED. Run Rust format/lints/check:deps/codegen:check; Python format/lints/
typecheck and production-wheel boundary check; TS build/typecheck/ts:napi:check.
Use existing platform SDK jobs for actual supported-platform sampling/lifetime
proof; report any unavailable platform rather than claiming parity from one host.
