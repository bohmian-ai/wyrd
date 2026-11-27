---
id: TASK-004-R2
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 11
requirements: [REQ-006, REQ-009]
depends_on: [TASK-004-R1]
parent_task: TASK-004
remediates: [FIND-TASK-004-3]
---

# Replace divergent log_table paths with shared canonical ingestion

A scientist logs a table through Rust, Python or TypeScript and gets the same
shared Rust validation, native output binding, delivery and completion behavior.
A partially accepted table remains explicitly failed at completion. Existing
framework adaptation and canonical Bifrost/queue machinery do the work; every
rejected language-specific implementation is removed rather than left dormant.

## Authority, approval and subject

- Approved spec revision 11, REQ-006/009; public tracking/table appendix and
  existing Experiment/Bifrost ownership contracts. Public outcomes, stored
  columns, destination identity and native output semantics remain unchanged.
- Original TASK-004, preceding TASK-003A shared table core, and
  [TASK-004-R1](../task-004-full-d951b2abe-20261123/TASK-004-R1-complete-recording-contract.md).
- Reviewed baseline: `fc92e09b240376abe909276141663b95d487f7b2`; original prior
  candidate `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
- Retained finding: FIND-TASK-004-3 in [validation](findings-validation.md), with
  [independent confirmation](focused-multibatch-validation.md). The real native
  TS/server reproduction accepted batch one, refused batch two with 413, and
  then returned finished from end. That diagnosis remains valid.
- On 2026-11-24 the maintainer rejected the broader implementation, agreed the
  [full remediation design](../../design/log-table-remediation.md), including
  extraction into existing wyrd-types, and requested this revised task. This
  broader reuse/deletion scope is explicit maintainer direction, not a new
  independently discovered finding. It replaces the earlier narrow R2 approach.
- The invoked wyrd-plan normally excludes review remediation; the maintainer's
  explicit instruction here authorizes revising this existing packet. No
  separate task/spec, readiness gate, implementation or commit is requested.

This is one cohesive correction across an existing connected flow. The six other
closed findings retain their source-backed evidence where dependencies remain
valid; nothing here authorizes removing working supported inputs, weakening
negative assertions or reopening unrelated recording features. Record the actual
implementation starting commit and preserve unrelated dirty work.

## Required implementation and owners

The agreed flow is language representation → shared Arrow/table operation in
wyrd-client → canonical Bifrost/queue delivery → existing acknowledgement/count
reporting → shared Run completion. Calling a reusable leaf sender inside another
SDK-owned orchestration does not satisfy reuse.

### 1. Extract pure dtype mapping into the existing type owner

Move the pure source-token normalization in
`crates/wyrd/wyrd-interfaces/src/data/dtype.rs` (normalize_dtype, its pandas,
polars, Arrow, NumPy and Torch normalization/parsing helpers and their tests) into
`crates/shared/wyrd-types`. Keep one implementation and preserve existing values,
unknown-dtype errors and canonical dtype grammar compatibility. Reuse the
existing declared-type/Arrow conversions in wyrd-types; do not add another map
for experiment inputs. Keep wyrd-spec's IO-free durable grammar in place.

Update every existing Data/interface consumer to call the extracted owner;
remove the old mapping tables/parsers and obsolete imports. The resulting edges
are wyrd-interfaces → wyrd-types and wyrd-client → wyrd-types; SDKs consume their
existing allowed boundary/re-exports. Add only the required existing-workspace
edge, not a new crate, dependency family, Cargo feature or compatibility facade.
Pure normalization contains no Python objects, IO, transport or Run state.

### 2. Reuse framework adaptation at the Python boundary

Reuse DataInterfaceHandle/source detection and existing schema/dtype operations
for already-supported pandas, polars and Arrow inputs. Extend the existing
Python SDK adaptation boundary to export Arrow using the detected interface;
new or materially relocated PyO3 code stays in sdks/wyrd-sdk-python/src under
its existing boundary feature. Do not add Python features to shared crates.

Delete the experiment-local isinstance/framework registry, dtype mappings and
whole-table combine_chunks conversion. Schema compatibility/casting is shared
Rust work, not an independent Python or TS decision. Necessary extraction and
representation conversion remain language wrapping; preserve installed-framework
behavior and current supported inputs without broadening to new frameworks.
DataCard save/declaration is not part of native table ingestion: no Parquet
materialization, upload or Data Card creation. Existing unrelated DataCard
materialization continues to use the shared extracted mappings.

### 3. Own one complete table operation in wyrd-client

Extend existing ExperimentRun::log_table ownership to consume a known schema
and an ordered fallible source of Rust Arrow batches. The existing single-batch
entry point delegates to that same operation. Keep the existing shared TableData
validation/inference and route portable inputs through it; remove corresponding
semantic implementations from language wrappers. All three SDKs use this owner.

Use installed Arrow readers/casts and existing shared schema mappings. Preserve
field order, nulls, exact supported Arrow types, explicit typing for ambiguous
portable empty/all-null columns, and protected-column refusal. Decode IPC in the
shared Rust path incrementally; delete the TS collected batch decoder and outer
append loop and the Python forced one-batch/coalescing path. No new FFI protocol,
callback framework, ad hoc runtime or whole-table JSON conversion is required.
Existing IPC may retain an input-sized payload; do not claim zero-copy end to end.

Reuse current output synchronization, TableConfig registration/layout/defaults,
stable Experiment-name/output destination, initial binding/report and existing
stamping/correlation owner. Retain identity Blooms and managed Run/Experiment/
sequence columns. Bind typed empty output with zero accepted rows. No caller
routing override, per-Run table or parallel registration/completeness path.

Track accepted or potentially accepted work across the entire source sequence,
not separately inside each source RecordBatch. Stream existing durable
acknowledgements into existing row-count/report sequence updates before advancing
past the corresponding acknowledged slice. Do not postpone accounting until the
whole call succeeds. Reuse existing writer failure/end behavior for later
refusal, late input decoding/conversion errors, ambiguous delivery or failed
count reporting. Successful end must account for pending output work; cancellation
cannot erase a potentially accepted write. Preserve definitive pre-acceptance
refusal recoverability and existing failed-drain/resume behavior.

### 4. Extend canonical bounded Arrow delivery, once

Use existing `wyrd-client/src/bifrost/{facade,handle}.rs` and
`wyrd-queue/src/{sealed_sender,queue,bounded_arrow}.rs` owners. Add bounded Arrow
delivery through the existing Bifrost writer/SealedBatchSender using accepted
queue configuration, byte admission, retained-material accounting, capped IPC
encoding, BatchSink, durable acknowledgements and same-identity settlement.

Extract/reuse equivalent existing size subdivision policy at the queue owner;
keep representation-specific row projection there. Delete experiment
OUTPUT_BATCH_BYTES and its estimate/slice/halve-on-413 transport loop. There must
not be another transport-size implementation in an SDK or experiment owner.
Keep existing public Bifrost::write_batch behavior: one caller-built batch,
verbatim, awaited durability, existing oversize refusal. The bounded capability
extends that owner without silently changing the old method's contract.

Only unsent oversized material can be divided. Slice Arrow buffers without
coalescing column data; refuse an oversized singleton. Once submitted, retry
the same sealed bytes/identity through existing settlement. Never split or
mint a replacement identity for an ambiguously accepted frame. Expose incremental
existing acknowledgements to ExperimentRun, without putting Run/storage logic
in the queue or copying a full receipt list to an SDK. Reuse existing runtime
blocking-work support for expensive encoding/normalization; no framework objects
or borrowed Python/V8 handles cross the Rust async boundary.

Keep extension methods on existing owners. Names, private iterator/callback
signatures, file splits and minimal local helpers remain implementation-owned;
new single-implementation traits, sink/retry engines, configuration knobs,
receipt stores, runtimes or dependency packages are outside this correction.

### 5. Replace bindings and remove the rejected paths

Rust SDK re-exports/wraps the shared owner. TS and Python wrappers convert
representation, invoke one shared operation and project existing typed results
and errors. They do not sequence durable writes, choose frames, infer shared
semantics, count accepted rows or maintain alternate completion flags.

Replace affected binding/native methods and regenerate their native declarations
through the existing generator. Update Python registration/exports/authored
stubs and affected type tests/docs/examples if signatures change internally or
projections need correction. Preserve public supported inputs/results, unrelated
plot conversion, native read types and the six previously closed findings.

Mandatory deletion scope (inspect callers before removing; no stale aliases):

| Rejected logic | Required final state |
|---|---|
| TS native experiments.rs table_batches collecting all input and log_table outer delivery loop | Shared Rust decode/iteration/operation owns all batches; adapter only wraps representation. Remove obsolete helper/callers/imports and native declarations. |
| Python experiment/_convert.py table_ipc framework dispatch, schema casting and combine_chunks | Existing framework boundary exports Arrow; shared Rust owns typing/iteration. Delete replaced table/schema helpers and imports when unused; retain unrelated working plot adaptation. |
| Rust experiments/mod.rs OUTPUT_BATCH_BYTES and transport slicing/413 subdivision | Canonical Bifrost/queue bounded writer owns this policy; shared experiment retains only correlation/accounting/completion. |
| wyrd-interfaces pure dtype tables/parsers and copied versions elsewhere | One extracted wyrd-types implementation; all existing consumers and moved tests point to it. No delegating compatibility alias under the old owner. |
| Per-language TableData typing, schema compatibility, partial-write state or accepted-count implementations | Shared Rust owns semantics; only necessary language extraction/encoding/result projection remains. |
| Obsolete imports, dependency edges/features, private/public declarations, exports, comments, docs/examples and fixtures tied solely to deleted paths | Remove or update with the implementation. Generate generated artifacts; keep valid shared fixtures and required public wrappers. |

Deleting stale implementation is required work, not optional cleanup after the
behavioral fix. This does not authorize deleting supported behavior, tests,
canonical Bifrost single-batch/row APIs or unrelated framework adapters.

## Acceptance scenarios and implementation evidence

Use and extend existing tests first. Do not create parallel test files, fixtures,
boundary-check scripts or test cases when an existing scenario can express the
assertions. Move mapping tests with their implementation rather than copying
them. A passing refactor/static claim needs verification, not manufactured RED.
Record actual assertions, exact commands, RED/GREEN and limits under each item.

1. **A partial table never finishes successfully** (REQ-006/009;
   FIND-TASK-004-3). Extend the existing publication journey in each language:
   start a fresh Run, log one table with an accepted short first portion and a
   later oversized singleton, catch the append error, then attempt normal end.
   The accepted prefix remains queryable exactly once; end cannot claim finished
   success. Exercise failure across original batches and within a split input,
   then preserve a definitive first refusal with no accepted rows as recoverable.
   These actual SDK → shared operation → canonical writer → server → Bifrost
   reads are the first observable RED; use the already demonstrated 413 path,
   not a new production fault hook. Reuse the existing publication fixtures and
   nearby failed-drain assertions; do not add another journey binary.
   - Evidence:
     Starting commit `fc92e09b2`; candidate `67861a593` (commits ae0dd580c, dc2e31e67,
     2fba87ab3, bbb9e04aa, c1624826e, 0601689dc, 67861a593). Each publication journey runs
     three cases on a fresh Run after an empty `notes` binding: an accepted chunk followed by an
     oversized 5 MiB chunk, one chunk holding two short rows and then the oversized one, and an
     oversized first chunk. Each case asserts the 413, reads the accepted rows from Bifrost exactly
     once, and checks that `end` rejects with 413 while the Run is still `running`. The
     oversized-first case logs again and ends `finished`. Locations:
     TS `experiment-tracking.test.ts:293`, Rust `experiment_tracking.rs:3992`, Python
     `test_experiment_tracking.py:439`.
     RED (TS, against baseline native code): `promise resolved "{ …status: finished }" instead of
     rejecting` at `experiment-tracking.test.ts:298`. Rust and Python could not show RED for the
     cross-batch case at baseline: Rust had no multi-batch API, and Python's `combine_chunks` turned
     the case into the within-batch case R1 already fixed. Python passed against the pre-change
     wheel. GREEN: all three journey commands in this task pass (Rust 2/2, Python 2 passed, TS 2
     passed). Behaviour: `ExperimentRun::log_table_batches` (`experiments/mod.rs:996`) owns
     `TableCall` (`:1379`). That struct stops the Run when a write fails after any row may be
     durable, and when a later decode, cast, stamp or report fails. Its `Drop` (`:1405`) also stops
     the Run if a call is dropped after a write began. A definitive refusal of the first frame clears
     `sending` and leaves the Run recording. Limit: no journey cancels mid-call. The Drop path is
     source-inspected only.
2. **Equivalent supported inputs use the same path** (REQ-006/009 and approved
   reuse direction). Extend the same publication/portable journeys in all three
   SDKs with equivalent ordered typed values/nulls under different Arrow chunk
   boundaries. Read matching schema/correlation, one binding and exact terminal
   totals. Reuse existing empty/all-null/layout/incompatible/protected-column
   assertions. Python additionally drives existing pandas/polars/Arrow inputs
   through Data adaptation without forced coalescing. Portable values use the
   same shared converter and type/error behavior. Successful calls remain
   append-only; existing retry and negative assertions are preserved.
   - Evidence:
     Rust `experiment_tracking.rs:3939`: `log_table_batches` receives the same three rows as one
     batch and as [1 row, empty, 2 rows]. Both return the same output, the terminal total is
     `[("chunks", 6)]`, and the labels read back in order. Python `test_experiment_tracking.py:417`:
     the same rows go through as a whole pyarrow table, a chunked table with an empty chunk, a
     pandas `string` frame, and an un-rechunked polars concat. All return the same output, the
     single binding has `expected_rows == 12`, and the nulls and values read back. TS
     `experiment-tracking.test.ts:279`: a whole table and a 3-chunk table give one binding of 6
     rows in order. The existing empty, all-null, layout, incompatible and protected-column
     assertions in both journeys still pass. Path: every SDK now ends in the shared
     `log_table_batches`. Rust calls it directly. TS `logTable` passes the whole IPC stream to
     `log_table_ipc` (`native/src/experiments.rs`). Python `log_table` detects pandas, polars and
     Arrow with `wyrd_interfaces::data::dtype::detect_data_source`, writes each chunk to IPC
     (`PyExperimentRun::table_stream`) and calls `log_table_ipc` with the optional schema.
     `log_table_ipc` decodes the stream incrementally and casts it with `table::cast_batch`
     (`table.rs:218`). Portable `TableData` still goes through the shared `TableData::to_batch`.
     Behaviour change: a Python value that does not cast to `schema` now raises the shared
     `WYRD_EXPERIMENT_422_INVALID_INPUT` instead of a pyarrow exception. The stub documents this.
3. **Existing owners remain authoritative** (root/SDK reuse and dependency
   rules; REQ-006/009). Move existing dtype normalization tests to wyrd-types and
   run the existing DataCard dtype/interface regression files. Extend existing
   queue oversize/admission/retry tests and existing shared Bifrost direct-write
   tests for the bounded path: exact row order, unchanged retry identities,
   singleton refusal and budget release. Keep single-batch verbatim writes and
   prepared-row behavior unchanged. Exercise shared output report/end failures
   using existing fixtures/assertions where applicable. Builds/dependency checks
   establish no new interfaces/PyO3 dependency from client or queue.
   - Evidence:
     wyrd-types dtype: `mise exec -- cargo nextest run --locked -p wyrd-types --lib -E 'test(/^dtype::tests::/)'`
     → 7 passed. These are the moved tests plus new `|S4`→binary, `<U4`→utf8, `<u4` refused, and
     nested-list assertions. The old interfaces selector now matches nothing and is not used.
     `cargo nextest run --locked -p wyrd-interfaces --lib` → 19 passed. The DataCard regression
     files → 36 passed. Queue: the task's three-test selector → 3 passed, and the full queue lib →
     65 passed. `oversize_split_preserves_rows` adds `send_leading` cases: 1-row acks in order
     [1,2,3,4], budget 0 afterwards, and an oversized singleton refused with nothing sent.
     `an_ambiguous_retry_resends_the_same_producer_contexts` adds a `send_leading` resend that
     keeps the same batch id. The Bifrost handle test → 1 passed; it also covers late
     `write_leading` refusal after shutdown. Full `wyrd-client --features internal --lib` → 312
     passed. `write_batch` is unchanged and still sends one batch verbatim; `write_leading` is a
     separate method (`bifrost/handle.rs:308`). Shared sizing `frame_leading` (`queue.rs:709`) is
     used by both `seal` and `SealedBatchSender::send_leading`. Checks run: `fmt`, `lints`,
     `check:deps`, `py:format`, `py:lints`, `py:typecheck`, `check:py-wheel-no-testing`,
     `ts:format`, `ts:lints`, `ts:typecheck`, `ts:napi:check`, `ts:pack:check`, and
     `git diff --check`. All passed. Dependency note: `scripts/checks/deps.sh` adds `wyrd-types` to
     the Skald foundation allowlist, because skald-prompt depends on wyrd-interfaces and that now
     reaches wyrd-types (and therefore Arrow). wyrd-client and wyrd-queue gained no interfaces or
     PyO3 edge. TDD: VIOLATED for the dtype fixes and for `frame_leading`/`send_leading`, where
     production code came before the tests. The remaining scenarios were written test-first.
4. **Stale-logic sweep is required for acceptance** (explicit maintainer
   direction). Inspect final source plus the complete diff, remaining callers,
   declarations/generated outputs and affected docs/tests across Rust, Python,
   TS, Data interfaces, wyrd-types, Bifrost and queue. For every deletion row
   above, record its removed location and the existing authoritative owner that
   now handles it. Search symbol names and equivalent behavior: a renamed copy
   is still stale duplication. Confirm one connected call path per SDK and no
   old aliases, dead branches, imports or second implementations remain. Record
   this compact sweep result here; the later independent review must repeat the
   sweep. Test passes alone cannot establish source ownership. No new automated
   scanner is requested for a property needing source review.
   - Evidence:
     Sweep (ripgrep over wyrd-client, TS native and src, Python src and package, wyrd-interfaces
     and docs, plus diff review):
     - TS `table_batches` and the `log_table` outer loop: removed from
       `native/src/experiments.rs`, now owned by `ExperimentRun::log_table_ipc`.
       `log_table_rows` reads its schema with `StreamReader`. `index.d.ts` was regenerated and
       only its docs changed.
     - Python `_convert.table_ipc`, its framework dispatch, cast and `combine_chunks`: removed,
       along with the `sys` import. Detection now goes through `detect_data_source`; casting and
       iteration are in shared `log_table_ipc`. `plot_image` and `schema_ipc` stay because they
       are still used.
     - `OUTPUT_BATCH_BYTES` and the halve-on-413 loop: removed from `experiments/mod.rs`, now
       owned by `frame_leading` and `send_leading` in wyrd-queue, reached through
       `Bifrost::write_leading`. The unused `WyrdQueueError` and `BifrostClientError` imports were
       removed.
     - wyrd-interfaces dtype tables: only `crates/shared/wyrd-types/src/dtype.rs` defines
       `normalize_*`. Interfaces import `wyrd_types::dtype::normalize_dtype`, with no alias.
     - Per-language typing, partial state and counting: none remain in TS or Python. Both only
       convert representation and project results.
     Searches for `table_batches`, `table_ipc`, `OUTPUT_BATCH_BYTES` and `combine_chunks(`
     return no matches outside test assertions. Each SDK has one call path into
     `log_table_batches`.

## Existing tests and exact focused runners

The following are existing owners/selectors, not new test recommendations.
Extend assertions in them; keep scenario evidence above rather than creating
another obligations ledger. Run commands through mise; discover owning tasks
in mise.toml first. Coordinate all Cargo-backed operations sequentially.

Existing real Rust journeys, one repository-managed lifecycle:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards) | test(=experiment_tracking::portable_rows_record_a_typed_table)'"
```

Existing real Python publication and portable journeys, after `mise run py:setup`:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards tests/integration/test_experiment_tracking.py::test_portable_rows_record_a_typed_table'
```

Existing real TS cases, after the existing affected native/testing builds:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^(a trial publishes outputs and links Cards|portable rows record a typed table)$"'
```

Existing canonical queue tests to extend:

```sh
mise exec -- cargo nextest run --locked -p wyrd-queue --lib -E 'test(=queue::tests::oversize_split_preserves_rows) | test(=queue::tests::arrow_sealing_reserves_the_encoding_overlap_first) | test(=queue::tests::an_ambiguous_retry_resends_the_same_producer_contexts)'
```

Existing shared writer admission/completion regression:

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=bifrost::handle::tests::shutdown_waits_for_admitted_direct_write)'
```

Existing mapping tests before extraction (record the actual new owner selector
when moved; do not preserve duplicate tests under the old owner):

```sh
mise exec -- cargo nextest run --locked -p wyrd-interfaces --lib -E 'test(/^data::dtype::tests::normalize/) | test(=data::dtype::tests::normalized_dtypes_are_accepted_by_spec_predicate)'
```

Existing Python DataCard regression files:

```sh
mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q tests/unit/cards/data/test_datacard_dtype.py tests/unit/cards/data/test_datacard_interface.py tests/unit/cards/data/test_datacard_interfaces_explicit.py
```

If an existing selector moves during consolidation, record its new exact owner
and command before using it; do not leave a zero-test selector as evidence.
If an assertion genuinely cannot fit an existing test, explain that specific
limitation in the implementation evidence before introducing minimal new proof.
The default and current proposal use existing tests and fixtures.

Run affected `fmt`/`lints`, `check:deps`, Python format/lint/type/export and
`check:py-wheel-no-testing`, TS format/lint/type/`ts:napi:check`/`ts:pack:check`.
Use `codegen:check` when generated contract projections change and the existing
regenerator for changed generated outputs. Run the moved normalization tests in
wyrd-types plus affected existing shared-client/TableData tests; select exact
names from source after moving. No gate aggregate, full journey-suite rerun,
benchmark, synthetic host load, paid provider or new validation script is added.

## Handoff and exclusions

Implementer returns the actual source/candidate identities, scenario evidence,
mandatory stale-logic sweep and actual platform coverage. Later review must
check complete owner reuse and repeat the sweep; it cannot accept a local TS
failure patch or green journeys while duplicated implementations remain.
Historical TDD violations remain recorded. Use test-first extension of existing
scenarios for remaining behavioral work; do not manufacture historical RED.

No wire/storage schema, DataCard registration, unrelated SDK migration or new
framework support. No rollback/atomic whole-table guarantee, whole-call replay,
new transport/auth path, receipt store, per-Run table, runtime, feature or crate.
No production changes, review, merge, staging or commit are performed by this
planning revision. The maintainer decides the next implementation/review action.
