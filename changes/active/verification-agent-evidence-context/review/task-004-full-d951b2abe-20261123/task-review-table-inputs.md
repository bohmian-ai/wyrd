# Focused independent table-input check

Subject: `cebcf868973965e9d22880b7dfc973dd32711fcb...d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
HEAD and reviewed source remained the candidate. This is a focused independent
check of the validator's additional REQ-006 coverage question, not a second full
review. No earlier TASK-004/004A review conclusions were used.

## Decision

**CONFIRMED, MISSING:** the approved portable table-input branch is absent.
**REVISED:** do not describe this as missing schema validation on every SDK.
Python has an explicit schema argument; Rust RecordBatch inputs already carry
their explicit typed schema. TypeScript lacks the separately documented optional
schema input, which becomes material when completing the portable untyped branch.

The candidate revision-9 spec and current approved revision-11 spec contain the
same REQ-006 table promises. Current `spec.md:211–235` requires inferred or explicit
types and says portable TableData retains ordered unique columns, equal-width
rows, scalar/null cells and finite numbers. The public method appendix at
`:757` includes optional schema/layout. This is distinct from the adjacent
promise to preserve supported typed Arrow and Python dataframe inputs. It does
not require inventing a new wire/storage format or duplicating table ingestion.

## Independent trace

CodeGraph was consulted before source exploration. Root/SDK AGENTS, the task
review skill, original TASK-004, REQ-006/public appendix and the owning Experiment
table contract were applied. Targeted reads filled omitted CodeGraph ranges.

- Shared `ExperimentRun::log_table`,
  `crates/shared/wyrd-client/src/experiments/mod.rs:827–832`, takes only a typed
  Arrow `RecordBatch`, plus layout. It correctly derives schema in
  `register_output` at `:935–980`; there is no portable columns/rows input branch.
- Python `PyExperimentRun::log_table`,
  `sdks/wyrd-sdk-python/src/experiment.rs:1473–1499`, calls `table_ipc`, then the
  shared owner. `python/wyrd/experiment/_convert.py:50–85` accepts only pyarrow
  RecordBatch/Table and already-imported pandas/polars DataFrames. Every other
  representation raises TypeError. It does support `table.cast(schema)`.
  The authored native stub at `experiment.pyi:587–612` documents this restricted
  set, not the approved portable input.
- TS `ExperimentRun.logTable`,
  `sdks/wyrd-sdk-ts/wyrd/src/index.ts:4749–4756`, accepts only Arrow
  `RecordBatch | Table`; options include only name/layout. Its native projection
  at `native/src/experiments.rs:554–572` receives IPC and passes a RecordBatch to
  the shared owner. There is no portable columns/rows conversion or explicit
  schema option at this boundary.
- An exact `TableData` search across Rust, Python, stubs and TypeScript under
  `crates/` and `sdks/` returned no symbol. This corroborates the closed accepted
  input dispatch above; absence of a particular type name alone is not the
  defect. Existing publication journeys exercise Arrow/dataframe inputs and
  cannot establish the omitted branch.

## Supported-use consequence and correction

A scientist with an ordered small result matrix of JSON scalar/null cells
cannot log that approved portable input through any shipped surface. Requiring
the scientist to first construct an Arrow/dataframe object changes the promised
input contract. An empty or all-null portable column also needs the approved
explicit-type path rather than guesswork.

Complete this input conversion at the existing owner/boundary, reusing Arrow
schema conversion and shared `ExperimentRun::log_table` registration/append.
Project it through all three SDKs; preserve typed Arrow/dataframe behavior,
protected-column checks, layout defaults, batching, partial-failure semantics and
ordinary Bifrost output references. The contract does not justify a second
ingestion engine or mandate a specific private helper/type spelling.

Focused closure journeys should log a portable matrix and read exact values,
nulls and column order through Bifrost; reject duplicate names, unequal row
widths and nonfinite cells; require explicit types for ambiguous empty/all-null
input and permit the typed form to register. Test the actual optional schema
projection on surfaces that accept untyped portable data. Existing typed
RecordBatch construction is sufficient evidence of explicit schema on Rust's
already-typed branch; do not add an unnecessary parallel schema argument there
merely for syntactic parity.

No executable checks or builds were run for this bounded absence/dispatch audit.
Risk: portable input and its explicit typing remain unimplemented; exact public
representation mechanics are implementation-owned within the approved contract.
