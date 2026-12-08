# Bulk ownership and lifecycle source review

Subject: both `WORKING_TREE` candidates pinned in `subject.json`. This report
validates the bulk boundary of `FIND-R12-01`, the bulk portion of
`FIND-R12-09`, and the prior structural closure of original items 3 and 12.
No production files were edited and no builds, tests or benchmarks were run.

## Authority and navigation

Read Wyrd root `AGENTS.md`, `agent_docs/index.md`, Rust and maintainer guides,
`TESTING.md`, the task-review skill, original remediation items 2, 3, 6 and 12,
and `structural-plan.md` Phases 1–2. The structural plan explicitly supersedes
the older revision/experiment plans. Architecture ownership is
`architecture/bifrost-design.md` lines 209–220 (bounded sorted bulk writes,
immutable table identity, disjoint files) and “Admission and memory”
(one shared governed root; charges last for the actual retained lifetime).
No nested AGENTS files exist in the assigned Wyrd bulk/server trees. Vortex
root `AGENTS.md` applies to its writer and layout owners; its verification is
opt-in. This is a static review, not authority to execute checks there.

CodeGraph was consulted first for Wyrd source and the sibling fork. Vortex is
not indexed, so its source was inspected directly. Actual Wyrd diffs from HEAD
were inspected for `bulk/ipc.rs`, `bulk/writer.rs`, `bulk/mod.rs`; the complete
new untracked `bulk/cluster_sort.rs` is candidate source. Vortex's writer is an
unchanged dependency at this candidate, and its behavior was traced directly.

Caller flow:

`BulkIngest` → IPC `ReservedBatch` → `BulkWriterState::write_batch` → schema
conformance/stamping/partitioning → `PartitionSortBuffer` → Direct slices or
spill/run merge → `StreamingSealer` / parallel merge sealer →
`BifrostVortexWriter::write` → `vortex_file::Writer::push` → Vortex queue and
layout buffering → sink. On error, `BulkIngest` awaits its writer before
deleting known-uncommitted objects.

## FIND-R12-01: CONFIRMED, INCORRECT

Requirement: original remediation items 2 and 6, structural plan Phase 1
memory/concurrency rules and Phase 2 bounded run merge. Starting condition is
a supported sorted or unsorted bulk load with retained Arrow batches,
variable-width payloads, queued encoding, or overlapping runs under a finite
pool. The expected result is admission before allocation and a charge that
survives every alias, queue and consumer until the allocation is released.

The defect is broader than reservation transfer between two Wyrd structs:

* `bulk/writer.rs:283` calls `drop(reserved)` immediately after
  `BifrostVortexWriter::write`. That method (`vortex/mod.rs:1678–1707`)
  converts Arrow arrays and awaits `Writer::push`; Vortex
  `vortex-file/src/writer.rs:709–730` returns once the array is enqueued.
  Queue acceptance does not mean the input has been encoded or released.
  `BufferedBytesReservation` is a size-estimator counter, not the Wyrd
  governed pool reservation (`vortex-layout/src/strategy.rs:45–89`,
  `vortex-file/src/size_estimator.rs:74–76`). It cannot replace that charge.
* `bulk/ipc.rs:96–100` makes zero-copy Arrow slices and splits the charge by
  row count. Drop the large half while retaining one small half: the small
  half still retains the original buffers, yet almost all charge disappears.
* The same ownership mistake occurs inside the merge: at
  `bulk/cluster_sort.rs:1266–1286`, pending zero-copy slices receive a
  proportional charge. `advance_key`/`clear_current_block` can then release
  the original block reservation at `:1494–1503` while those pending slices
  still retain its backing buffers. Changing only `ReservedBatch::split_at`
  leaves this consumer broken.
* `bulk/writer.rs:769–814` applies conformance, stamps managed columns and
  partitions before `replace_batch` or fresh slice reservations at `:824`
  and `:829`. A later refusal cannot undo the earlier allocation peak.
* `SortKeySpec::inspect_batch_order` allocates converted keys at
  `bulk/cluster_sort.rs:188`; cursor conversion at `:1568` and owned boundary
  keys also allocate outside retained block accounting. `sort_batch_reserved`
  and concat reserve estimates, then grow to actual output after allocation
  (`:249–257`, `:943–955`); the estimate must be a demonstrated upper bound,
  not merely a plausible average.
* Spill writers compute `est_bytes` from average bytes per row at
  `bulk/cluster_sort.rs:809–816` and `:849–856`; `write_block_indexed_run`
  retains only their maximum at `:1006`. An 8,192-row block containing the
  large strings can exceed that estimate. `BlockRunCursor::advance_key`
  reserves the estimate at `:1535`, decodes at `:1546`, and only then grows
  to actual size at `:1557–1563`. The extra allocation has already happened.

Consequence: `pool.reserved() == 0` after completion can coexist with an
unbounded uncharged peak during valid work. Concurrent workers compound the
gap, so neither lazy cursor counts nor final-zero assertions prove the
contract.

### Smallest correction boundary

Keep the existing `ReservedBatch`, sort-buffer/cursor owners, shared
`MemoryPool` and Vortex writer pipeline. Correct the ownership contract once:
one charge for each actual retained allocation must be shared by every
zero-copy alias and survive downstream queue/layout retention. Transferring
or cloning a view must neither release the charge nor reserve the whole
backing allocation again. New transformed allocations need their own
pre-admission while source charges stay alive through the overlap. Do not
retain all input charges until the whole file seals as a substitute for
tracking release: that creates false pressure and defeats bounded streaming.

Extend the existing Vortex retention boundary only as necessary to carry or
associate that lifetime with queued/layout-held arrays; size-estimator
counters and a successful `push` are not release notifications. Cover Direct,
unsorted, spill and merge paths through that same contract. Preserve existing
encoding concurrency, cancellation, atomic publication and cleanup ordering.

For transformation/key/concat/decode allocations, acquire a trustworthy
conservative bound before allocation, then reconcile downward to actual
retained allocation size. Use existing IPC metadata or recorded per-block
decoded-size information if sufficient; a row-average estimate is insufficient
for variable-width blocks. If a trustworthy bound cannot be obtained, bound
the production step itself before it allocates. The private mechanism remains
implementation-owned; decode-then-grow is not closure. Count cursor payloads,
converted/owned keys and merge output workspace against the same pool across
concurrent workers. Refusal must occur before the governed allocation, with
existing typed capacity behavior and cancellation cleanup.

### Observable closure at the cheapest credible tier

1. At the shared backing owner, retain a tiny zero-copy slice, drop its
   sibling/source, and show the allocation's full single charge remains;
   retain several slices and show it is not charged several times; last
   release returns it. Include the merge pending-slice path, not just a
   wrapper-only test.
2. At the real Wyrd→Vortex writer seam, pause downstream consumption with
   real queued arrays. Show charges remain after `write`/enqueue returns,
   remain while layout buffering retains the data, and release as consumption
   drops it. Test normal drain and cancellation/error; a stubbed synchronous
   writer cannot establish this boundary.
3. Exercise a skewed variable-width spill block whose decoded bytes exceed
   the former row-average estimate, plus transformation/converted-key
   workspace pressure. Under a fitting pool the result remains exact; under
   a refusing pool the allocation-producing step is not entered. Assert
   retained peak charges during the operation and final zero on refusal and
   cancellation. Fixed-width-only fixtures and final-zero-only assertions
   cannot falsify this bug.
4. Keep the existing depth-one disjoint-run and overlapping-run merge tests;
   run overlapping shards concurrently against one finite pool to prove
   payload+key+output admission composes. Do not introduce a benchmark for
   this functional memory property.

Existing owning runner for inline tests is
`mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E
'test(=<actual module::test>)'`. Confirm and record the actual test names and
positive selection before execution. A real Vortex seam can remain an inline
Wyrd test because it uses the installed Vortex dependency; use a separate
integration binary only if the repository's tier rule requires one. No new
runner is needed.

## FIND-R12-09, bulk fixtures: CONFIRMED, INCORRECT

`bulk/writer.rs:1578` and `:1723` call `DataTenantId::new_random`, which does
not exist. `:1586` and `:1731` call `RequestId::new` with non-UUID-v7 labels,
which also does not exist. Domain owners provide `DataTenantId::new_v7`
(`wyrd-spec/src/ids.rs:204`) and `RequestId::now_v7`
(`wyrd-spec/src/request_id.rs:19`); parsed explicit request IDs must be valid
UUID v7. Reuse these constructors rather than adding compatibility APIs or
relaxing domain validation.

Both added bulk tests are therefore unavailable as execution evidence until
the library test target compiles. Source proves this mismatch independently
of deferred Gate 1; this report does not claim a compiler run. Run both exact
focused tests after correcting setup, as well as the new memory assertions.
The existing cancel test (`:1706`) cancels before `run_bulk_writer` begins;
it proves early cancellation cleanup only, despite its “mid-stream” docstring.
In-flight cancellation evidence must retain actual queued/buffered work.

## Carried closure: original items 3 and 12

**Item 3: structural PASS carried, execution unestablished.**
`MergeWorkerGuard::join_oldest` cancels and joins remaining handles on worker
error/panic (`bulk/writer.rs:372–394`), and `Drop` covers early `?` exits
(`:399–404`). `BulkWriterState::finish` registers spawned handles before
continuing and the guard is scoped inside the parallel merge arm
(`:916–959`). Existing streaming-sealer Drop handling settles its workers
(`:984–1000`). `BulkIngest` awaits the writer before object cleanup
(`bulk/mod.rs:700–720`). The assertion-bearing guard test checks sibling
completion and drained handles (`writer.rs:1459–1511`). No new repair scope
is justified; execute its focused test on the repaired candidate and keep
this ordering invariant during memory changes.

**Item 12: structural PASS carried, execution unestablished.**
`write_direct_sorted_batches` records a roll boundary and retires only at a
strict key change (`bulk/writer.rs:688–750`); a group spanning batches stays
in the same file. Tiny roll targets and equal-key groups are asserted in the
new test beginning `:1560`, which currently has the setup errors above.
The production server journey has physical order/disjointness assertions at
`pg_bifrost_bulk_load_journeys.rs:2037` per the earlier audit; this review
does not independently re-establish that whole journey. Reuse that focused
journey when repairing this seam, through the existing Postgres-owning
`test:bifrost:integration:server` lane, with an exact named selector under its
setup wrapper for targeted iteration. Do not weaken strict disjointness to
accommodate a memory-owner change.

## Convergence assessment

The memory repair is incomplete, not a new expectation: the original packet
already required reservations through actual retention and before allocation.
Current helpers improve local transfer but keep treating a logical batch,
row fraction, or enqueue completion as ownership of physical storage. That
single mismatch explains repeated guards and remaining failures across
Direct slicing, merge buffering and Vortex queues. The next bounded scope is
the allocation-lifetime owner and its active consumers, followed by
pre-allocation bounds at allocation-producing operations. New tests need to
observe the retained peak and real downstream owner, not only final cleanup.
Worker cleanup and sorted rollover are existing corrected behavior to retain,
not reasons to restart those implementations. No trustworthy historical TDD
RED, candidate-bound test execution, performance gate result, or intermediate
prior-candidate diff is available in the supplied re-audit; do not infer them.
