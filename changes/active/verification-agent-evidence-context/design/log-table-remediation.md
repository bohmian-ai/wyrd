# One shared log_table ingestion path

Status: exploring the preparation-memory refinement below. The maintainer agreed the prior design and the wyrd-types
extraction on 2026-11-24, and requested the existing remediation packet be
revised with required deletion and a stale-logic review sweep. Research baseline:
`fc92e09b240376abe909276141663b95d487f7b2`.

## Problem and desired outcome

A scientist supplies an Arrow table, a supported Python dataframe or portable
TableData and logs one native table output. Today each language adapts that
operation differently: TS loops over batches, Python combines chunks, and the
shared experiment client independently slices for transport size. Calling
canonical delivery at the bottom does not make these complete workflows shared.
The TS path can accept a first batch, refuse a second and then finish the Run
successfully because the shared operation does not see the complete call.

All SDKs must delegate the entire operation to wyrd-client. The same input and
failure position must produce the same bindings, accepted rows and completion
behavior regardless of language or original Arrow chunk boundaries. Framework
recognition/conversion must reuse existing Data interface ownership; delivery
must reuse and extend the existing Bifrost/queue owners.

## Agreed constraints and preserved contract

These constraints come from the maintainer's current request:

- wyrd-client is the source of truth for validation, table operation flow,
  correlation, acknowledgement accounting and completion. The Rust SDK and TS
  SDK are thin wrappers; Python adds only necessary framework/runtime adaptation.
- Extend and abstract existing owners rather than maintain alternative
  implementations. Separate per-language batching, retry or completion logic
  and failure to reuse existing logic reject the implementation.

Existing approved REQ-006/009 and the locked table design remain in force:
one destination per Experiment name/output across versions and Runs; optional
schema/layout; protected Experiment/Run/sequence columns and identity Blooms;
native queryable rows rather than Data Cards or Artifact files; typed values and
nulls; typed empty registration; accepted row totals and close fencing. Calls
append, transport retries deduplicate, partial calls are non-atomic and retain
accepted rows, and partial failure cannot become successful finished completion.
No new public flush, destination override, durable table or storage protocol.

## Existing owners and the specific gaps

| Existing owner | Reuse | Required extension or deletion |
|---|---|---|
| DataInterfaceHandle / Python boundary | Existing framework detection and current supported pandas/polars/Arrow recognition | Add the missing Arrow export at the Python SDK boundary using the detected existing interface. Remove experiment-local framework detection. Do not add another registry. |
| Existing wyrd-types | Existing ownership of declared column types and Arrow/schema mappings | Extract pure source-dtype normalization from wyrd-interfaces::data::dtype into this existing client-safe crate; route existing Data interface callers and SDK/client callers through it. Move the mapping tests and delete the old implementation. No new crate or PyO3 feature. |
| Shared experiments::TableData | Existing portable scalar/null validation and type inference | Route all portable wrappers through it and the same table operation; remove language-side semantic validation/casting that duplicates shared decisions. Necessary language extraction checks remain. |
| Shared ExperimentRun | Existing registration, bindings, identity columns, sequence, acknowledged-count reporting and writer failure/end semantics | Make one shared operation span every source batch, keeping partial-acceptance state until the complete call succeeds or fails. Remove transport slicing and hardcoded 2 MiB policy from this owner. |
| Bifrost facade / WriterPool | Existing table resolution, authenticated sink, direct-send admission, byte budget and Arrow delivery | Add bounded Arrow delivery through this owner, exposing acknowledgement progress to the shared experiment operation. Keep existing single-batch verbatim write_batch behavior intact. |
| wyrd-queue SealedBatchSender and existing frame/budget helpers | Existing capped encoding, limits, admission guards, stable sealed identity and same-identity retry | Extend this owner to deliver size-bounded Arrow slices; reuse its existing send/settlement rather than implement another sender or retry loop. Share equivalent oversize-subdivision policy with the existing row path rather than copy it into another owner. |
| SDK Arrow IPC bridges | Existing Arrow library serialization and native buffer/error/runtime bridges | Carry all source batches in order and delegate once. Shared Rust decoding/iteration replaces TS table_batches/delivery loop and Python combine_chunks. |

DataCard save/materialization is not the ingestion entry point: it writes dataset
files and metadata. Reuse its framework capabilities without creating a Data
Card, writing Parquet or invoking declaration/upload for native table output.

## Proposed connected flow

1. **Adapt the input without writing.** Rust passes native Arrow batches or the
   existing portable TableData. TS wraps its Arrow/TableData values without
   choosing append units or interpreting completion. Python uses existing Data
   interface recognition for the already-supported dataframe sources, performs
   only framework-to-Arrow conversion, and passes Arrow/schema material to Rust.
   RecordBatch remains a one-batch source; a Table retains its ordered batches.
   Frameworks outside the currently supported set still require conversion.

2. **Enter one shared experiment operation.** Extend the existing ExperimentRun
   method to accept a schema-bearing, fallible sequence of RecordBatches. Keep
   its existing single-batch entry point as a delegation to the same operation.
   Reuse TableData validation/inference for portable inputs; inference and
   optional schema validation/casting occur in shared Rust. An input source
   carries its schema even with no rows. Use Arrow's existing readers/casts;
   do not invent a dataframe conversion engine or convert typed Arrow to JSON.

3. **Bind and correlate once.** The shared operation validates the logical output
   and protected columns, resolves/registers through existing TableConfig and
   Bifrost registration, preserves base Blooms/defaults, and serializes through
   existing output/writer ownership. Bind the zero-row output when appropriate.
   Reuse or narrowly extract the existing shared stamping code; preserve user
   column buffers and append managed identity/sequence columns. Do not recreate
   registration or correlation in an SDK.

4. **Deliver through canonical Bifrost/queue.** Feed correlated Arrow batches to
   the existing writer's bounded-delivery extension. Queue configuration and
   existing byte admission determine frame sizes; delete the independent
   experiment OUTPUT_BATCH_BYTES target and retry-on-413 loop. Arrow slices
   reuse column buffers. Before any send, capped encoding can subdivide an
   oversized unsent slice; an oversized singleton is refused. Once a slice is
   sealed/submitted, its identity and bytes remain unchanged on retry. Never
   split or regenerate an ambiguously accepted batch.

5. **Account for acknowledgements while delivering.** Expose each existing
   durable acknowledgement incrementally to ExperimentRun. Reuse the current
   count-report request and idempotency/sequence behavior before advancing to the
   next slice. Do not buffer all receipts until whole-table success: a later
   failure must not erase accepted-prefix accounting. Bifrost/queue receives no
   Run-specific count/storage logic and no Python/JS objects.

6. **Complete or retain failure in the same owner.** Shared ExperimentRun tracks
   whether any part of this logical table call was accepted and whether outcome
   is uncertain. A definitive pre-acceptance refusal preserves existing
   recoverability. A later refusal, late decoding/conversion failure, ambiguous
   delivery or failed count report uses the existing shared failure/end path.
   End cannot return successful finished completion for the partial call.
   Existing close coordination must account for an in-progress table operation;
   cancellation cannot erase a potentially accepted write. No SDK-local flag,
   rollback, writer reopening or new Run state machine is introduced.

7. **Return the existing output result.** Successful calls return the same native
   RunTableOutput/resolved Bifrost identity. Existing Run metadata and Bifrost
   reads remain the consumers; terminal accepted totals remain server-owned.
   Reads and resume retain existing behavior and eventual visibility semantics.

## Boundary mechanics and costs

The canonical shared operation works on Rust Arrow readers/iterators and a known
schema, not Python/V8 objects. The existing Rust SDK is a re-export/wrapper.
Python and TS keep their existing native runtime bridges and IPC representation.
For this remediation, a table's IPC stream may retain its source batch structure;
shared Rust decodes it incrementally instead of collecting all decoded batches
or combining them. Necessary serialization is language wrapping, not permission
to perform delivery loops in the wrapper.

This proposal does not claim end-to-end zero-copy or bounded total input memory:
framework conversion, casting and the existing IPC bridge can allocate and retain
an input-sized payload. It removes forced coalescing, duplicate serialization and
unnecessary decoded-batch collections; transport slices share Arrow buffers.
Queue budgets/limits still bound delivery work. Source row order and the
partial-failure invariant are shared; non-atomic calls do not promise identical
transport frame boundaries or a new whole-call replay identity across different
input chunk layouts. Replacing IPC with a new Arrow
FFI or pull-callback protocol is outside this correction and not required for
shared ownership. Do not add that machinery speculatively.

The existing queue material helpers (retained_bytes and checked Arrow/IPC
reservation plans) must be inspected/reused where their accounting applies.
They account for material memory; they are not an existing multi-batch ingestion
API. Avoid inventing an alternative budgeting model or claiming these helpers
already deliver table batches.

The new capability is justified by the actual missing bounded Arrow delivery
operation. Extend the existing owning structs with inherent methods and existing
acknowledgement/error types. No new sink, batching service, single-implementation
trait, durable receipt log, runtime, dependency, configuration knob or callback
framework is justified. A private iterator/callback for incremental acknowledgements
may be used within the existing owners; its signature is implementation-owned.

Potentially expensive normalization and encoding use the existing runtime's
blocking-work facilities. Keep Python/V8 object access at the language boundary;
do not add ad hoc runtimes or make an async worker perform whole-table CPU work.

## Python placement and dependency boundaries

Agreed refinement following the maintainer's extraction question: use the
existing shared wyrd-types crate as the owner of pure dtype-token normalization,
including its current validation/error behavior. It already owns canonical
declared-type/Arrow mappings and is already a dependency of wyrd-client and the
Python SDK. A new mapping-only crate is not justified. Keep wyrd-spec's durable
dtype grammar separate from source-library spelling normalization; do not add
Arrow or framework logic to wyrd-spec.

The dependency direction becomes wyrd-interfaces → wyrd-types and
wyrd-client → wyrd-types; shared client/queue code never depends on
wyrd-interfaces. Pure normalization has no Python objects, IO or transport.
Existing DataCard/interface call sites must use the extracted implementation,
not preserve a second table or compatibility alias. Object inspection and
framework conversion remain Python-boundary work. The Python SDK already uses
wyrd-interfaces for other existing capabilities; this does not promise removal
of that package-wide dependency or require an unrelated full adapter migration.

Reuse existing DataInterfaceHandle detection rather than repeat isinstance
dispatch. New PyO3 Arrow export/binding code belongs in the Python
SDK, consuming the existing detected interface; it does not expand legacy owner
crates' Python implementation or introduce PyO3 into wyrd-client/queue/spec.
Existing DataCard schema/materialization calls continue to use their current
owner. Framework adaptation returns Arrow plus source schema; shared Rust alone
decides table typing compatibility, layout, delivery and completion.

No new framework support or DataCard serialization migration is required. A small
SDK-local extension at this existing boundary is the missing Arrow export, not
a second framework-adapter hierarchy. Hold the GIL only for Python object work;
the shared async operation receives Rust-owned material. Node handles likewise
remain outside awaits in reusable Rust code.

## Observable proof and implementation sequence

Reuse and extend existing test cases and fixtures; do not recommend additional
tests where those cases can express the behavior. Move dtype tests with their
owner instead of copying them. The revised remediation task names existing
selectors and exact commands. Source review and the mandatory stale-logic sweep
establish ownership/deletion claims; no duplicate test framework or new scanner.

Implement and verify by owner, with one connected negative journey driving the
change. The following are behavior scenarios, not fixed future test names:

1. **Canonical Arrow delivery.** In existing queue/Bifrost tests, exercise a batch
   exceeding one frame but containing individually valid rows. Assert bounded
   slices, exact row order/counts, unchanged retry identity, budget release and
   oversized-singleton refusal. Existing write_batch must still send exactly one
   caller-built batch and preserve its refusal contract. No alternate sender.
2. **One shared table operation.** Test the full source sequence in the existing
   ExperimentRun owner: bind once, preserve protected columns/layout, register
   typed empty output, report every accepted slice and retain a later failure.
   Definitive first refusal remains recoverable; acknowledgement/report failure
   and interruption cannot become successful finished completion.
3. **Three real SDK journeys.** Each language logs equivalent values split across
   different original Arrow batch boundaries, including nulls and explicit empty/
   all-null types. Read identical schema, values, Run/Experiment correlation,
   single binding and terminal totals through Bifrost. Existing portable TableData
   scenarios exercise the same core. Python additionally exercises the existing
   pandas/polars adapters and a chunked Arrow Table without forced coalescing.
4. **Partial failure on every shipped surface.** Accept a first batch, refuse a
   later oversized singleton, catch the error and attempt normal end. Assert
   accepted rows remain exactly once and finished success is refused. Vary the
   failure position within one input batch and across source batch boundaries;
   language and chunking must not alter the invariant.
5. **Reuse and regression proof.** Existing Data interface inference/serialization,
   Bifrost single-batch and buffered-row writing, queue retry/backpressure, Run
   end/resume and table schema/layout compatibility remain green. Source review
   verifies no SDK delivery loops, whole-table coalescing, duplicated framework
   dispatch/type tables or experiment-owned frame splitter remains. Compiler and
   behavior tests do not establish that architectural ownership by themselves.

Use existing owners/runners through mise, exact focused selectors and the normal
RED/GREEN discipline. Extend actual language journeys against WyrdTestServer and
repository-managed dependencies; a shared unit test cannot stand in for wrapper
proof. Run affected Rust/Python/TS format/lint/type/dependency and native
declaration/package/wheel checks; regenerate only artifacts whose owner changes.
No new benchmark or synthetic host load is authorized. Source-based allocation/
wait checks remain required; performance claims need explicit measurement.

## Evidence and rationale

Inspected on the research baseline:

- Shared experiment operation and independent slicer:
  `crates/shared/wyrd-client/src/experiments/mod.rs:945–1046`.
- TS native outer loop and collected batch decoder:
  `sdks/wyrd-sdk-ts/native/src/experiments.rs:57–72,669–677`.
- Python framework dispatch and forced coalescing:
  `sdks/wyrd-sdk-python/python/wyrd/experiment/_convert.py:50–85`.
- Existing Data detection/schema ownership:
  `crates/wyrd/wyrd-interfaces/src/data/interfaces/handle.rs:81,223` and
  `data/dtype.rs`; existing materialization saves files, not Bifrost rows.
- Canonical verbatim Arrow entry:
  `wyrd-client/src/bifrost/facade.rs:729–773`, writer `handle.rs:277–287`.
- Existing queue sender/identity/retry/capped encoder:
  `wyrd-queue/src/sealed_sender.rs`; row size subdivision:
  `wyrd-queue/src/queue.rs:592–651`; material accounting: `bounded_arrow.rs`.
- Original reuse requirement: TASK-003A steps 4/5; TASK-004 flow/owners;
  approved spec REQ-006 and REQ-009 and the locked public interface.
- Independently reproduced current defect:
  `../review/task-004-r1-fc92e09b2-20261124/findings-validation.md`.

These are inspected implementation facts. The owner extensions and flow above
are proposals, not implemented or performance-verified behavior. No production
code or consequential experiment was run during this design work.

## Decisions, alternatives and standards

Rejected: patching only TS failure state, moving its loop without addressing
canonical delivery, retaining Python coalescing to satisfy a one-batch decoder,
making every SDK call its own Bifrost facade as a second orchestrator, converting
Arrow to row JSON, or using DataCard file publication for native outputs.

Selected proposal: extend existing Data adaptation, shared ExperimentRun and
canonical Bifrost/queue owners. The cost is a bounded canonical Arrow capability
and incremental acknowledgement plumbing, paid once rather than in every SDK.
Existing single-batch semantics remain intact. No architecture/dependency
exception is proposed; Python-only code remains at the allowed boundary.

## Open questions and handoff

The preparation-memory refinement is proposed in
[shared preparation memory](shared-preparation-memory.md). Its concrete proposal keeps headroom and configuration unchanged; the retained
ledger versus bounded transient-scratch clarification awaits maintainer agreement; the previously agreed shared ownership,
SDK wrapping and deletion requirements remain settled. Method names, private
iterator/callback signatures, file splits and local helpers are implementation
choices, provided the stated reuse and failure invariants hold.

The agreed design is carried into
[the revised existing R2](../review/task-004-r1-fc92e09b2-20261124/TASK-004-R2-preserve-partial-table-failure.md).
Keep the prior six closures as evidence where valid; the rejected table
implementation must satisfy the full cross-language reuse correction, not only
the earlier TS partial-failure patch. All replaced language-specific logic,
duplicate mappings and experiment-owned transport slicing must be deleted along
with obsolete callers/declarations. Later review must sweep final source, diff
and consumers for equivalent renamed copies as well as old symbols. Green tests
cannot substitute for this required source review. This is explicit maintainer
scope, not a newly invented review finding. The approved behavioral contract is
unchanged; no spec or architecture rewrite is needed to restate these private
implementation constraints. Finalized design/planning does not implement code.
