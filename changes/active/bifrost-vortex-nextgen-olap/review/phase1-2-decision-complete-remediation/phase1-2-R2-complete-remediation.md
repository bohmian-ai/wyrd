---
id: phase1-2-R2-complete-remediation
status: selected cleanup pattern; exact contract draft for approval
contract: remediation revision 2; structural Phases 1–2; Iceberg-style bulk orphan cleanup draft revision 1
implementation: not started by this authoring task
---

# Complete Phase 1–2 remediation

Finish the production paths and prove every Phase 1–2 obligation before
Phase 3. A bulk load must retain its memory charges until the actual buffers
are released. Queries must consume the prepared representations they cache,
and select persisted and live sources correctly on every statement. A helper,
cache insertion, final-zero assertion or nearby test is insufficient when the
real consumer still bypasses the behavior.

This is the current decision-complete remediation handoff. It replaces the earlier
[R2 proposal](../phase1-2-root-cause-remediation/phase1-2-R2-production-closure.md),
without claiming another implementation round occurred. It closes all fourteen
original items and retained `FIND-R12-01`–`FIND-R12-11`. The maintainer selected
the snapshot replacement; it is recorded at its contract owners, not left as
a future decision or optional optimization.

## Authority, inputs and finish line

- [Remediation revision 2](../../specs/phase1-2-remediation.md) defines the
  original fourteen obligations, with item 11 replaced by the agreed snapshot
  behavior. [Structural plan](../../structural-plan.md) owns phase sequencing,
  geometry, code representation and measured acceptance.
- [Codex re-audit](../codex-phase1-2-reaudit.md) and its
  [source validation](../phase1-2-root-cause-remediation/findings-validation.md)
  establish the retained gaps. [Snapshot validation](snapshot-validation.md)
  reconciles AGY against complete current source;
  [coverage validation](coverage-validation.md) checks original/final scope.
- [Subject identities](subject.json) record the Wyrd and Vortex source/build
  state used for authoring. At implementation handoff, record both actual
  repository identities and ensure Wyrd resolves the edited Vortex content;
  the current local path patches matter as well as git pins.
- Preserve Bifrost architecture's tenant, field-ID, cut/revision, durability,
  resource, permission, terminal and recovery boundaries. No new PostgreSQL
  tables, query source mode, write barrier, negative-proof lease, memory root,
  dependency/feature union, or query-specific shortcut is required.

The maintainer selected [Iceberg-style bulk orphan cleanup](../../specs/phase1-2-bulk-orphan-cleanup.md)
with a bounded bulk-write lifetime. Existing Forge maintenance will reclaim
aged, unreferenced bulk objects. The proposed policy is a fixed 12-hour
publication lifetime and at least 24 hours of retention. The linked draft
specifies the short publication fence, the migration, and the rollout
precondition. It replaces the rejected upload-spanning session design.

**Phase 1–2 completion requires functional closure and measurements:** full-SDK
Q00/Q06 ≤0.6 ms on the declared single-node topology; 100M durable load ≤75 s;
total measured storage ≤7.0 GiB; zero dead data-object bytes; all 43 results
verified; required type/backward, sort/custom-time, recovery, isolation,
bounded-memory and cancellation proof; required format/lint/owner checks.
Previous audit-time execution deferral does not defer these completion gates.

The whole plan still owes its final ≤1.39 s hot sum, ≤8.7 ms hot geomean,
leaderboard comparison under the declared method, production closeout and
legacy retirement in their owning phases. This packet completes their Phase
1–2 prerequisites; it neither implements Phase 3–5 now nor lowers their targets.
No actual implementation, execution result or acceptance PASS is asserted here.

## Execution sequence and ownership

Keep one cohesive task. First repair unusable fixtures, then execute the
owner-complete sections below; memory ownership precedes callers that retain
new representations, writer metadata precedes preparation consumers, and
snapshot selection precedes warm-path measurement. Evidence-only work can use
already-correct producers. One scenario at a time, establish the expected
behavioral failure before correcting missing behavior; compilation/setup
failure is not RED. Do not manufacture historical RED or change correct code
merely to recreate it. Record assertion locations and results in the scenarios.

### A. Make the existing proof executable

**Findings 09/11; original items 2/3/11/12/14.** In bulk writer tests, replace
invented `DataTenantId::new_random`/`RequestId::new` with existing valid domain
construction (`new_v7`/`now_v7`, or valid explicit identities). In tail fixtures,
remove `.expect()` from infallible `NodeId::new`, construct the explicit Scribe
capability variant and use the binding owner's existing checked facts/
resolution APIs. Do not create compatibility constructors or weaken identity
checks to accommodate tests.

Preserve the regression assertions. The current cancellation fixture cancels
before work begins; retain early-abort coverage but supply actual in-flight
coverage in B. Document all new/materially changed items, including fields,
private/test helpers and applicable errors/panics. Repair the named tail and
edition helper omissions; do not expand into unrelated documentation cleanup.

### B. Fix physical allocation ownership once across the bulk pipeline

**Finding 01; original items 2/6.** Extend the existing `ReservedBatch`/IPC,
sort-buffer, cursor and sealer owners. The selected mechanism attaches one
shared governed charge to the actual immutable backing allocation, so zero-copy
Arrow views and Vortex conversion/queues/layout buffering keep it alive.
Dropping a batch wrapper or returning from `Writer::push` is not release.

Use the installed safe ownership chain: `bytes::Bytes::from_owner` can retain
an original Arrow `Buffer` plus its shared charge; Arrow `Buffer::from(Bytes)`
retains that owner, and Vortex's `from_arrow_owner` retains the Arrow buffer.
Rebuild the necessary Arrow buffer/validity/child views through safe builders,
preserving offsets, dtype and logical values without copying payloads. Reuse
the original allocation's charge across aliases; deduplicate backing ownership
before attaching it. Charge retained backing capacity, not a slice's row
fraction. This requires no unsafe Wyrd code or Vortex enqueue-ack side channel.
Private wrapper/helper signatures remain implementation-owned.

Every newly allocated transform output needs its own admitted charge while the
source stays charged through overlap. Cover conformance, managed-column
stamping, partitioning, sort/interleave/concat, converted/owned keys, merge
output, IPC encode/read/decompress workspace. Reserve a checked conservative upper bound before
the allocation-producing operation, attach the retained portion to output and
release unused workspace afterwards. Derive key bounds from the actual typed
sort encoding and input lengths; do not allocate keys and then measure them.

The current spill format is **LZ4_FRAME Arrow IPC**. At the existing spill
writer, record a conservative decoded bound for each actual block from its
serialized metadata and validated uncompressed-length prefixes; reuse
`bulk/ipc.rs`'s existing decoded-size inspectors. Include alignment, encoded
body/metadata read buffers, retained dictionary values/frames and key/output
workspace. Compressed descriptor lengths and row-average estimates are not
decoded bounds. Admit reader initialization/dictionaries **before**
`FileReader::try_new`, and block decode before reading/decompressing it. This
is private scratch metadata, not a new durable file edition or public API.

Keep lazy interval-frontier cursor activation and drop exhausted cursors.
Pending merge slices retain the original backing charge after cursor advance.
Budget simultaneous payloads, keys and output across all workers against the
same shared pool; no forced fan-in of two when two inputs do not fit. Existing
capacity errors occur before allocation. Holding every input charge until
whole-file seal or charging the full allocation per alias is not a solution.

Preserve `MergeWorkerGuard` cancellation/join/Drop and streaming-sealer drain:
all workers settle before cleanup, permit release and known-uncommitted object
deletion, including error, panic and early return. Preserve sorted Direct
rollover at strict key changes and atomic bulk publication. These already
corrected mechanisms need execution proof, not a new worker framework.

### C. Complete the current-edition physical writer contract

**Findings 06/08/10; original items 1/7/8/9/10/12.** Keep
`WYRD_2026_11_0` frozen/readable and scope new writing to `WYRD_2026_12_0`
bulk/Forge strategies; Scribe streaming retains its selected policy.

- At the shared numeric compressor acceptance owner, require at least 10%
  reduction for every affected logical-numeric candidate, not only Pco.
  Classify real scheme/type information rather than a `.pco` name exception.
  The separate pooled Zstd-3 wrapper requires at least 20% reduction over
  serialized Layer-1, including front-coded dictionary values. Preserve pooled
  contexts; never replace the two-layer format with competing whole-array
  compression or use one layer's win to pass the other's threshold.
- Admitted string dictionary slices use exact final NDV/rows ≤0.65 across the
  whole approximately 1,048,576-row slice. Preserve a beneficial unique prefix,
  lexicographically sorted values/`is_sorted`, every-32 front coding and
  current V1/V2 decoding. Keep logical **U32 codes and actual FastLanes
  bitpacking**, including small NDV. U8/U16 narrowing violates the contract.
  Rejected slices fall back to exact flat strings, with disk wrapping subject
  to its win gate. High-NDV integer dictionaries remain excluded.
- All overrides, including time/no-dict leaves, use aligned 65,536-parent-row
  segments and 8,192-row granules. Nested List/Map element counts can differ;
  compare parent-row boundaries, with N+1 offsets for N parents and correct
  terminal offsets. Preserve null/empty and partial-final semantics.
- Persist real file and per-granule min/max, non-null/null/NaN counts, exact
  i128 integer sum partials with `is_overflow`/`exact`, and dictionary code
  bounds. Keep field/slice identity and ancestor-validity meaning. Overflowed
  or unknown values must not masquerade as exact; no fabricated zero sum for
  missing old-edition metadata. Phase 4 SQL metadata answers remain separate.
- Preserve `Struct`, `List`, `Map`, `WyrdVariant`, functional `WyrdBloom`,
  Iceberg field-ID adaptation and tenant file seals. Retain actual physical
  order, stamped SortOrder and strictly disjoint sibling ranges; an equal-key
  group spanning batches stays in one output file even past its byte target.

### D. Cache the representation that real consumers use

**Findings 02/03/04/07; original items 4/5/7/10.** Reuse
`ImmutableFileCache`, the Vortex flat-segment open/decode owner, Wyrd's reader
factory and shared dictionary registry. Do not create parallel caches or a
custom I/O stack.

V1 and V2, including follower-bound sources, must call the same preparation
boundary that understands the disk wrapper. Cache **post-wrapper Layer-1**
bytes/arrays with stable `(DataTenantId, ObjectIdentity, SegmentId)` provenance;
dictionary identities also retain the real field and slice. Raw source bytes
stored as `UnwrappedSegment` do not satisfy this. Remove old Pco/Zstd
tree-hash bypasses for these identified immutable segments/dictionaries.
Do not put wrapper interpretation into a raw `SegmentCache::put` hook.

Reserve the uncompressed retained size before unwrap. Every returned view,
buffer clone and borrowed dictionary/index must pin its charged owner until
the last borrower releases it, even after LRU eviction. Existing
`CachedSegments::get` cloning only the inner ByteBuffer loses that owner;
retain the charge in the actual backing owner/view. Preserve tenant separation,
the shared root, single-flight, namespace resident+in-flight ceilings, actual
size reconciliation and disabled/zero-ceiling behavior.

The shared dictionary owner must return a charged lookup view backed by the
retained contiguous FlatDict to actual code→bytes, length and predicate
consumers. Admit offsets/payload **before construction**, use actual field/
slice identity rather than column zero, and replace duplicate effective
ownership for this representation at the shared boundary. Populating FlatDict
while returning only the legacy decoded array is incomplete. Preserve legacy,
nullable/empty-string and uncached execution.

Prepare `PreparedFileIndex` from the opened file's zoned auxiliary statistics
as well as footer totals. Populate actual 8,192-parent-row ranges including the
partial final granule, stable field-ID mapping across projection/reorder,
all counts/bounds and persisted i128 flags from C. Repair missing required
writer metadata at its existing owner; do not synthesize granules from footer
totals or code ranges from string min/max. The actual preparation consumer
must retain/expose this index. Old metadata remains unavailable/inexact and
scan-correct. No Phase 3 tile engine or Phase 4 SUM/AVG planner is needed here.

Carry the **real attempt** cancellation context through segment, dictionary
and index preparation. Async callers await the existing async single-flight
path; synchronous CPU work uses its token-aware counterpart. Remove production
selection of uncancellable wrappers. A cancelled follower exits while a leader
is still blocked, does not start uncached work, and does not cancel a leader
serving another query. Preserve leader error/panic wakeups and later retry.

Cache admission refusal preserves correct uncached execution; namespace
refusal is not a query error. Execution allocations still obey their existing
governed capacity behavior. No refused cache path may retain uncharged bytes.

### E. Select authoritative sources per statement, including warm plans

**Finding 05; revised original item 11.** Reuse the published cut owner,
`LiveCapture::take`, registry staging/revision selection and
`RegistryTailStreamDiscovery`. No separate snapshot service is needed.

Retire the **current** cross-statement negative-proof mechanism: the discovery
fast-empty/epoch methods and `PersistedOnlyEpoch`/`PersistedOnlyProof`/
`PersistedOnlyProofCache`; Oracle's proof field, construction, warm/cold record
and validity branches; catalog `all_tables_have_no_live_routes`/
`mark_no_live_routes`; cut-cache `no_live_routes` bookkeeping; and
`has_no_live_data_fast`. Delete token-only tests with the retired mechanism,
replacing their behavior coverage with actual source-selection regressions.
Remove subordinate flags only when their consumers are gone. Preserve real
cut caching, listened generations, reconnect/fill fencing, stale-cut eviction,
physical templates and in-memory source rebinding. Do not edit a historical
`A || (B && A)` expression that is no longer present.

Apply this flow on cold planning **and** physical-template hits:

1. Pin the published cut and freeze the participant roster as today. A truly
   empty frozen Scribe roster needs no captures. A bulk snapshot or empty hot
   file list does not prove remote Scribe emptiness.
2. Dispatch each frozen participant. Same node as the trusted local Scribe
   handle and matching writer fence uses direct capture, regardless of TLS;
   same node with wrong fence returns `StaleIdentity` before capture, even
   when empty; other nodes use existing authenticated transport. Mixed rosters
   retain both paths, bounded concurrency, roster-order failure precedence,
   tenant binding, query identity and the same deadline. Release routes to
   the owner that retained each capture, also regardless of TLS.
3. Local selection holds every shard's writable/immutable read guards through
   staged-source/revision selection, excludes published/superseded generations
   and then releases guards. Reuse this current ordering. Publication refusal
   is already tenant/table-scoped; its global Notify only wakes retries.
   Preserve notify-before-check and deadline-bounded retry; do not add a new
   per-table notification subsystem or treat unrelated publication as a stall.
4. Use existing `LiveCapture::is_empty` and `capture_active_streams`: an empty
   capture returns its publication revision and no retained ID/timer. `admit`
   records that revision before inspecting its optional capture ID. Preserve
   this already-correct behavior. A successful empty snapshot applies to this
   statement only. Nonempty sources retain existing query-owned leases/charges.
5. Compare **all** answering revisions, including empty captures, with the
   pinned cut. A newer publication revision discards/releases selection,
   evicts the stale cut and repins/rebuilds under the **same deadline**. This
   existing publication-cut loop is deadline-bounded, not a new one-retry cap.
6. Preserve the distinct roster-failure contract: first `StaleIdentity`
   refreezes once; still-stale/unavailable listings follow existing
   `listing_lost`/explicit degraded terminal behavior. Deadline remains
   `QueryTimeout`, authorization/binding remains `QueryPeerSecurity`, other
   state/protocol faults remain `QueryExecutionFailed`. Never turn an error
   into complete-success empty, introduce Analytical retry after selection,
   or stop a shared service for one failed peer.
7. A validated empty route set can restore the existing persisted physical
   template. Nonempty routes invalidate that template and feed real planning;
   reuse the capture when required scopes match instead of listing twice.
   Every retry, refusal, cancellation and terminal releases owned captures and
   staged leases through existing cleanup. Restarted Scribes restore their
   publication revisions before serving.

The Phase 1 measurement remains the declared single-node full-SDK topology.
This ordinary local path works with TLS and non-TLS. Distributed source
freshness/terminals remain unchanged; remote captures can require RPCs. There
is no asserted lower bound on RTT and no new universal remote latency promise.

### F. Preserve the actual warm-dispatch and terminal behavior

**Finding 10; original item 13.** Keep already-fused template reuse, in-memory
rebinding, single binding resolution and permission digest. Disabled profiling
avoids per-query profile/timer/fold allocation; installed production recording
still emits its required terminal profile after descendants settle.

The real eligible single-batch/metadata analytical path bypasses lane wrapping,
and a settled single-batch stream bypasses redundant per-frame authority
wrapping. Prove actual dispatch branch selection and returned frames/terminal
results; calling a helper directly is insufficient. Pending/revoked authority,
multi-batch results, cancellation and errors retain their required checks and
ownership. No fabricated single-batch hint, disabled permission check or
elapsed-time unit-test threshold is allowed.

### G. Reclaim bulk crash residue through existing maintenance

**Phase 2 crash/orphan gate and OC-1–OC-6.** After a process crash, uploaded
bulk files can outlive the request's key list. The existing Forge collector
considers only Forge outputs. Extend the bounded maintenance owner with a
distinct canonical bulk candidate class and reuse its retained-reference
protection, listing budgets and retries.

BulkIngest fixes one PostgreSQL-derived deadline at admission. Carry it through
upload, retry and publication. In the existing short catalog transaction,
acquire the maintenance and catalog-reference locks, then check expiry using
fresh PostgreSQL time before the reference CAS. Keep the fence through
transaction settlement. A forward migration owns this change. An expired
attempt cannot publish its old files, and same-key retries retain the existing
lineage and receipt rules.

Cleanup applies the bulk grace floor and refreshes protected references under
the existing exclusive table-maintenance authority before deleting exact aged
bulk candidates. Preserve active and retained references and defer deletion
when protection evidence is incomplete. Repeat bounded passes for late uploads
and uncertain deletes. Enable bulk candidates only after draining pre-policy
writers and upgrading maintenance workers. The current algorithm and migration
boundaries are specified in OC-1–OC-6.

## Connected closure scenarios and execution record

Each scenario names its existing obligations once. Add actual assertion
locations, positive test selection, focused command, RED where applicable,
GREEN result and material limits below that scenario during implementation.
Carry sufficient existing evidence instead of adding duplicate tests. A source
PASS for worker/rollover structure does not replace required execution.

| Scenario: real starting state → action → required observation | Requirement / finding coverage | Proof boundary |
|---|---|---|
| **S1. Retained memory:** retain a tiny source slice after its siblings drop; cross merge cursor advance and real Vortex queue/layout retention. One full backing charge survives until last release, without duplicate alias charges. Concurrent overlapping and depth-one runs with skewed strings include payload/key/output costs; insufficient capacity refuses before allocation. Normal drain, worker error/panic and actual in-flight cancellation settle workers before cleanup and return reservations to zero. | Original 2/3/6; FIND 01/09 | Shared allocation owner and real bulk→Vortex seam, with deterministic paused consumers and retained-peak assertions. Final-zero-only, a synchronous fake writer, or pre-cancel-only proof cannot pass. |
| **S2. Written representation and parity:** write current-edition real files. Assert numeric below/at-10% selection; preserve sufficient pooled-wrapper 20% proof. Inspect actual sorted dictionary U32/FastLanes codes, front-code values and exact admission with beneficial unique prefix and final ratio below/exactly/above 0.65; rejected output reads exactly. V1/V2 and the real SDK return expected projections, equality, LIKE and actual ORDER BY output. | Original 1/7/8; Phase 2 codes; FIND 06/08/10 | Compressor/dict owner plus real VortexWriteOptions/BifrostVortexWriter file seam and focused SDK/server query journey. TestSegments/layout-ID-only and `>=` do not prove the contract. |
| **S3. Cached consumers:** production V1/V2/follower bindings read an actual wrapped file repeatedly/concurrently. Each admitted segment unwraps once; actual code/length/predicate users consume retained FlatDict without rebuilding. Distinct fields/slices and two tenants with matching object labels stay separate. Eviction with a live borrower keeps its charge; last release frees it. Namespace refusal executes correctly uncached; concurrent distinct admissions never exceed resident+in-flight ceilings and actual-size reconciliation. | Original 4/5/7; FIND 02/03 | Shared cache owner for mechanics, real production factory/registry seam for wiring. Cache existence or object-store hit counters alone are inadequate. |
| **S4. Real cancellation propagation:** hold a leader at a real segment/dictionary/index preparation boundary, start followers using actual attempt contexts and cancel one while the leader remains held. The cancelled follower exits without uncached work; another follower still receives the result; leader failure/panic wakes waiters and later retry works. All ownership settles. | Original 5; FIND 04 | Common single-flight tests once; focused tests for materially different production token-propagation paths. |
| **S5. Geometry and prepared metadata:** write multiple full/partial parent-row granules with numeric/custom-time/dict/Struct/List/Map/Variant values, empty/null children, integer sums outside 64-bit but inside i128, all-null/NaN cases and actual dict code bounds. Real factory preparation exposes exact row ranges, counts, sums/flags and field IDs after reorder/projection. Compare decoded complex values, correct N+1 offsets and segment boundaries. Old-edition unknown metadata remains scan-correct; retain functional Bloom/seal/field-ID proof. | Original 9/10; Phase 2 preserved types; FIND 07/10 | Real writer→opened layout→prepared consumer plus edition value/geometry tests. Synthetic prepared structs, footer totals and primitive-only assertions cannot pass. No Phase 4 SQL SUM implementation is required. |
| **S6. Statement sources:** warm a persisted template, acknowledge the first small writable batch before freeze/publication, then query via SDK under TLS and non-TLS. Return eligible rows. An empty capture at revision R+1 against cut R preserves the revision, retains no ID/timer, repins and returns published rows exactly once. Race append/freeze/stage/publication across shards; unrelated table publication does not refuse this table. | Revised original 11; FIND 05 | Existing guarded source owners plus connected SDK/server journey. Assert template-hit selection, real data and release; synthetic epoch values are insufficient. |
| **S7. Mixed and failed peers:** a TLS roster with local and remote Scribes uses direct verified local capture and remote authenticated capture. Wrong local fence fails even for empty data. Restart/refreeze, stale cut, unreachable peer, deadline and security cases preserve their specific error/degraded terminals and release all successful captures. Retrying never widens authority or silently claims completeness. | Revised original 11; production invariants; FIND 05 | Existing Oracle WyrdTestCluster journey and focused discovery routing tests; use existing failure-matrix assertions rather than a new outage framework. |
| **S8. Durable sorted bulk:** real SDK bulk-loads both Direct sorted and general unsorted inputs with equal-key groups spanning batches and tiny roll targets. Inspect physical row order, SortOrder and strictly disjoint sibling ranges. A distinct declared custom time column controls policy/partition choice and persisted/query values. | Original 12; Phase 2 custom time; carried original 3; FIND 09/10 | Existing physical bulk server journey and custom-time extension, against managed Postgres; use actual file contents, not metadata stamps alone. |
| **S9. Interrupted publication:** kill a process after uploads and before final CAS. No partial rows publish. Young files survive cleanup. Eligible unreferenced files are reclaimed after grace. An expired writer, including one delayed by locks, cannot commit reclaimed files. A commit that won the fence is visible to the collector's refreshed protection set. Retained and indeterminate references, late PUTs, unknown timestamps and interrupted deletion follow OC-1–OC-6. | Phase 2 precommit crash/orphan gate; original 3; OC-1–OC-6 | Real Postgres publication/maintenance race tests and a process restart journey with controlled fixture timestamps. Assert actual deletion and retained-file survival. |
| **S10. Warm dispatch:** with no active profile sink/debug mode, no per-query profile allocation; enabled recorder emits once after descendants settle. Actual eligible analytical single-batch/metadata and settled authority paths bypass redundant work while pending/revoked/multibatch/error paths preserve rows, frames, checks and terminal ownership. | Original 13; FIND 10 | Profile/dispatch/server service owner tests, with actual branch-wiring proof and enabled-sink assertions. |
| **S11. Executable/documented candidate:** corrected fixtures compile and their assertions execute; new/changed items have required meaningful rustdoc. All actual named tests select positively, affected owner lanes/checks pass, and fork resolution identifies the code just tested. | Original 14; FIND 09/11; repository rules | Owner compilation/execution, source/doc review and required checks. No fictional selectors, weakened assertions or lint suppressions. |

### Implementation execution record (Phase 1–2 R2 remediation)

- **Wyrd candidate ref:** `wyrd-vortex` @ `afc54adb782cc51022e9d4f0387dc4fb94037797` (plus this evidence commit)
- **Vortex fork ref:** `wyrd-vortex` @ `3c00e313d5899f68481240d7953f823089529244` (path-patched via `[patch]` in `Cargo.toml`)
- **Maintainer-approved process decisions recorded:**
  - **Section G SQL schema:** Edited `crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql` in place rather than adding a new migration file (nothing shipped since v0.4.1; `migrations_apply_and_are_idempotent` verified GREEN).
  - **Gate 2a / Gate 2b runner:** Added `--debug` flag to `mise run benchmark:bifrost:clickbench` / `benchmark:bifrost:clickbench:32c64g` (`bench:build:debug`) and audited/simplified `benchmarks/clickbench/benchmark.sh` so Gate 2a/2b run fast debug builds while preserving standalone GitHub-release download and default `dist` LTO builds for Gate 3/4.

| Scenario | Assertion / test locations | Focused command & result | TDD compliance (separate from behavior) |
|---|---|---|---|
| **S1** | `crates/vala/vala-bifrost-redux/src/bulk/ipc.rs` (`tiny_slice_retains_full_backing_charge_without_alias_duplication`, `vortex_conversion_retains_governed_charge_after_reserved_batch_drops`), `crates/vala/vala-bifrost-redux/src/bulk/cluster_sort.rs` (`skewed_string_spill_bounds_refuse_before_allocation_and_retain_charges`), `crates/vala/vala-bifrost-redux/src/bulk/writer.rs` (`direct_sorted_path_preserves_equal_key_runs_across_file_roll_boundaries`, `in_flight_cancellation_settles_sealer_and_releases_reservations`) | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/bulk::/)'` — 30/30 PASS (0 warnings); also fixed Vortex `DictStrategy::write_exact_ndv_slices` `SequenceId::collapse()` deadlock (`90c0f02ac`). | **FOLLOWED** — RED observed on `tiny_slice_retains_full_backing_charge_without_alias_duplication` (`278 != 277004`) and `vortex_conversion_retains_governed_charge_after_reserved_batch_drops` (`reserved=0`), then GREEN (`b0d888f9e`). |
| **S2** | `crates/vala/vala-bifrost-redux/src/vortex/edition/tests.rs` (`test_wyrd_2026_12_0_s2_u32_fastlanes_dict_threshold_and_numeric_10pct_gate`, `test_wyrd_2026_12_0_two_layer_compact_dict_sumv2_and_complex_types`), Vortex `vortex-compressor/src/compressor/cascade.rs` + `vortex-layout/src/layouts/dict/writer.rs` (`c9fdbd327`) | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/vortex::edition::tests::/)'` — 8/8 PASS (0 warnings). | **FOLLOWED** — RED observed on `<10%` 30-bit U32 numeric acceptance (`before=32768, after=30720`), then GREEN (`c9fdbd327` / `b498da362`). |
| **S3** | `crates/vala/vala-bifrost-redux/src/oracle/vortex_scan.rs` (`s3_post_wrapper_layer1_cache_pins_charge_across_eviction_and_isolates_tenants`), `crates/vala/vala-bifrost-redux/src/storage/range_cache.rs` (`stable_segment_identity_caches_decoded_dict_and_populates_flat_dict`), `crates/vala/vala-bifrost-redux/src/storage/file_cache.rs` | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=oracle::vortex_scan::tests::s3_post_wrapper_layer1_cache_pins_charge_across_eviction_and_isolates_tenants) \| test(=storage::range_cache::tests::stable_segment_identity_caches_decoded_dict_and_populates_flat_dict)'` — PASS (`3c00e313d` / `0f5c66dcd` / `b8614d67d`). | **FOLLOWED** — post-wrapper `SegmentUnwrapCache`, borrower-pinned `ChargedUnwrapped`, and shared `FlatDict` admission verified RED→GREEN. |
| **S4** | `crates/vala/vala-bifrost-redux/src/storage/file_cache.rs` (`s4_cancelled_follower_exits_while_leader_serves_sibling_follower`) | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=storage::file_cache::tests::s4_cancelled_follower_exits_while_leader_serves_sibling_follower)'` — PASS (`0f5c66dcd`). | **FOLLOWED** — real token-aware single-flight cancellation verified GREEN. |
| **S5** | `crates/vala/vala-bifrost-redux/src/oracle/vortex_scan.rs` (`s5_prepared_file_index_populates_real_granules_nan_sum_i128_and_dict_code_ranges`), `crates/vala/vala-bifrost-redux/src/vortex/edition/tests.rs` | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=oracle::vortex_scan::tests::s5_prepared_file_index_populates_real_granules_nan_sum_i128_and_dict_code_ranges)'` — PASS (`0f5c66dcd`). | **FOLLOWED** — real 8,192-row + partial final granule `ZonedLayout` extraction, `PARQUET:field_id`, NaN/null, `sum_i128`, and dict code ranges verified GREEN. |
| **S6** | `crates/vala/vala-bifrost-redux/src/scribe/tail_rpc.rs` (`active_rollover_during_capture_is_read_once`), `crates/wyrd/wyrd-testing/tests/oracle/` (`published::tls_node_selects_local_sources_per_statement`) | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=scribe::tail_rpc::tests::active_rollover_during_capture_is_read_once)'` — PASS; TLS journey `published::tls_node_selects_local_sources_per_statement` — PASS (`657563e3b`). | **VIOLATED** (production Section E code preceded tests in prior session; behaviorally verified GREEN after fixing single-node TLS template caching). |
| **S7** | `crates/wyrd/wyrd-server/src/oracle/tail_discovery.rs` (`the_local_participant_is_routed_by_identity_and_fence`, `a_stalled_release_settles_by_the_query_deadline`), `crates/wyrd/wyrd-testing/tests/oracle/` (`published::tls_node_selects_local_sources_per_statement`) | `mise exec -- cargo nextest run --locked -p wyrd-server --features test-support --lib -E 'test(=oracle::tail_discovery::tests::the_local_participant_is_routed_by_identity_and_fence) \| test(=oracle::tail_discovery::tests::a_stalled_release_settles_by_the_query_deadline)'` — PASS (`657563e3b`). | **VIOLATED** (production Section E code preceded tests in prior session; behaviorally verified GREEN). |
| **S8** | `crates/wyrd/wyrd-server/tests/integration/pg_bifrost_bulk_load_journeys.rs` (`bulk_load_physical_sort_order_and_strict_file_disjointness`, `bulk_load_custom_time_column_controls_partitions_and_query_values`) | `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --features test-support --test integration -E 'test(=pg_bifrost_bulk_load_journeys::bulk_load_physical_sort_order_and_strict_file_disjointness) \| test(=pg_bifrost_bulk_load_journeys::bulk_load_custom_time_column_controls_partitions_and_query_values)'"` — 2/2 PASS (`ded88adeb`). | **FOLLOWED** — existing physical sort/disjointness journey + new custom-time partition/query journey both PASS against managed Postgres. |
| **S9** | `crates/vala/vala-bifrost-redux/src/forge/orphan_gc.rs` (`s9_bulk_output_identity_and_grace_floor_contract`), `crates/vala/vala-bifrost-redux/tests/integration/forge/orphan_cleanup.rs` (`s9_bulk_orphan_cleanup_grace_floor_and_sql_publication_deadline_fence`) | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=forge::orphan_gc::tests::s9_bulk_output_identity_and_grace_floor_contract)'` — PASS; `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p vala-bifrost-redux --features test-support --test integration -E 'test(=forge::orphan_cleanup::s9_bulk_orphan_cleanup_grace_floor_and_sql_publication_deadline_fence)'"` — PASS (`a5cc9d4e9`). | **FOLLOWED** — OC-1..OC-6 unit and real-Postgres lock-wait/expiry/grace-floor tests PASS. |
| **S10** | `crates/vala/vala-bifrost-redux/src/oracle/profile.rs` (`s10_disabled_profile_avoids_allocation_and_enabled_emits_once_after_settlement`), `crates/vala/vala-bifrost-redux/src/oracle/mod.rs` (`s10_single_batch_dispatch_bypasses_per_batch_lane_wrapping_while_multi_batch_stays_laned`), `crates/wyrd/wyrd-server/src/query/service.rs` (`s10_revalidated_bypasses_settled_single_batch_and_enforces_pending_revoked_and_multibatch`) | Redux lib S10 tests — 2/2 PASS; Server lib S10 test under managed Postgres — PASS (`6c1130687`). | **FOLLOWED** — RED caught a real production bug in `metrics_recorder_installed()` (`&NOOP_RECORDER` vs `&NoopRecorder` ZST address mismatch always returning `true`), fixed and verified GREEN. |
| **S11** | Workspace rustdoc, formatting, clippy (`-D warnings`), and full Vala lane | `mise run fmt` — clean; `mise run lints` (`cargo clippy --locked --workspace --all-features --all-targets -- -D warnings` + `--bin wyrd-server`) — PASS (0 warnings, `945902430`); `mise run test:vala` — PASS (1619/1619 passed, `b8614d67d`). | **FOLLOWED**. |

### Mandatory phase gate execution evidence (Gates 1, 2a, 2b)

- **Gate 1 (Functional / format / lints):**
  - `mise run fmt` — PASS (clean).
  - `mise run lints` — PASS (0 warnings across `--workspace --all-features --all-targets` and `wyrd-server --bin wyrd-server`).
  - `mise run test:vala` — PASS (`1619/1619` passed across `vala-sql`, `vala-bifrost-redux`, `vala-verify`, `vala-drift`, `vala-ingest`).
- **Gate 2a (1-file ClickBench verification, `--debug`, all 43 queries, `tuned: no`):**
  - Command: `mise run benchmark:bifrost:clickbench -- --debug --files 1 --runs 2 --verify --allow-dirty`
  - Result: **43/43 OK**, `DataFusion verified: true`, `1,000,000` rows, `Live vortex size: 0.06 GiB (1 object)`, `Total disk footprint: 0.06 GiB` (0 dead data bytes).
  - Artifacts: `target/benchmarks/clickbench/20261208t202416619z/result.json`, `target/benchmarks/clickbench/20261208t202416619z/summary.md`.
- **Gate 2b (Fresh 5-file ClickBench load + 1-run CPU profile, `--debug`, all 43 queries):**
  - Commands:
    - `mise run benchmark:bifrost:clickbench -- --debug --files 5 --load-only --keep-state "$PWD/target/benchmarks/clickbench/gate2b-state-5f" --allow-dirty` (`5,000,000` rows, `0.41 GiB` live / `0.41 GiB` total disk, 1 Vortex object, 0 dead bytes).
    - `mise run benchmark:bifrost:clickbench -- --debug --files 5 --reuse-state "$PWD/target/benchmarks/clickbench/gate2b-state-5f" --runs 1 --profile cpu --allow-dirty` (**43/43 OK**, post-query `COUNT(*) = 5,000,000`).
    - `mise exec -- target/debug/capacity profile target/benchmarks/clickbench/20261208t202803088z/profiles/queries/cpu-server-693170.json.gz`
  - Profile active-path evidence (`197,262` server samples): `74.3%` inclusive in `<vortex_scan::execution::pipeline::scan::Scan>::step`, `73.0%` inclusive in `decode_front_coded_utf8`, `51.6%` inclusive in `<vortex_pco::array::PcoData>::decompress`; top self-time `read_full_ans_symbols<u16>` (`7.4%`) and `onpair::decompress_into<WideDictionaryView>` (`7.0%`).
  - Artifacts: `target/benchmarks/clickbench/20261208t202803088z/result.json`, `target/benchmarks/clickbench/20261208t202803088z/summary.md`, `target/benchmarks/clickbench/20261208t202803088z/profiles/queries/cpu-server-693170.json.gz`.
- **Gate 3 / Gate 4:** Not self-launched; returned to maintainer for independent task review (Gate 3) and measured 100-file release run (Gate 4).

## Runners and mandatory phase gate sequence

Discover owning tasks with `mise tasks ls --hidden`. Run Cargo checks
sequentially. New test names are private implementation choices: record each
actual fully qualified selector before behavioral RED, and execute every test
named in the implementation record. Do not claim a zero-selected command.

For credential-free inline redux tests use
`mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E
'test(=<actual fully qualified test>)'`. Use the server package/required
features for server-owned units. PG/process tests keep the existing managed
setup/migrations, package, binary, profile and feature contract; do not run
them through a bare nextest command without that environment.

Existing owning lanes are `test:bifrost:integration:redux`,
`test:bifrost:integration:server`, `test:bifrost:journey:sdk` and
`test:bifrost:journey:oracle`. Use their focused selectors during iteration;
run affected owner lanes for closure, not every surface's full journey suite.
Actual existing source/journey names and runner contracts are recorded in
[snapshot validation](snapshot-validation.md) and
[coverage validation](coverage-validation.md). For example, existing physical
bulk proof runs through the server lane's Postgres/migration wrapper:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --features test-support --test integration -E 'test(=pg_bifrost_bulk_load_journeys::bulk_load_physical_sort_order_and_strict_file_disjointness)'"
```

Execute named existing snapshot owner tests with exact positive selectors;
one such existing command is:

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=scribe::tail_rpc::tests::active_rollover_during_capture_is_read_once)'
```

The user-selected full Phase 1–2 closure includes the following **existing**
experimental gates. This authoring task runs none. Do not add L1 or a new
benchmark family to this remediation. A miss remains a failed requirement;
fix/diagnose it at its owner or return the exact material blocker, never
silently change a target or mark unfinished work complete.

1. **Functional/format Gate 1:** execute S1–S11 proof and affected owner lanes;
   `mise run fmt`, `mise run lints`, `mise run test:vala`, and the exact named
   targeted tests. Run affected boundary/generated checks only where their
   contracts change. Vortex verification remains scoped to affected owners
   under its repository rules and the selected verification scope; Wyrd's
   real-file seams must use the edited fork. No new upstream workspace gate.
2. **Gate 2a:** `mise run benchmark:bifrost:clickbench -- --files 1 --runs 2
   --verify --allow-dirty`, all 43 queries, default `tuned = no`.
3. **Gate 2b:** create a fresh **five-file** candidate state with
   `mise run benchmark:bifrost:clickbench -- --files 5 --load-only --keep-state
   <fresh-five-file-state> --allow-dirty`, then
   `mise run benchmark:bifrost:clickbench -- --files 5 --reuse-state
   <fresh-five-file-state> --runs 1 --profile cpu --allow-dirty`, all 43 queries.
   Do not reuse the one-file state or pre-remediation files. Inspect the actual
   profile using the existing `capacity profile` reader through `mise exec --`;
   record real artifact paths and active-path evidence, not ad hoc parsing.
4. **Gate 3:** maintainer-initiated independent task review with Gate 1/2a/2b
   evidence and both repository identities. Implementation returns evidence
   to the maintainer; it does not self-launch review. Resolve findings and
   refresh affected evidence before the full-scale milestone run. The owning
   mini-run task already builds dist binaries; this gate does not prohibit
   its prerequisite build or invent an unsupported debug runner.
5. **Gate 4 / measured hard gates:** on the declared quiet 16-vCPU/32-GiB
   single-node host, run `mise run bench:build` and
   `mise run benchmark:bifrost:clickbench -- --runs 3 --verify --allow-dirty`
   for a **fresh 100-file durable load**, all 43 queries. The task already
   depends on `bench:build`; preserve its flags/features/environment and use
   no ad hoc cargo build or `CARGO_TARGET_DIR`. Reused state cannot prove load
   time. Unprofiled full-SDK warm Q00/Q06 must each be ≤0.6 ms; load ≤75 s;
   total measured storage, including metadata within the runner's storage
   root, ≤7.0 GiB; dead data-object bytes zero. Report live data bytes,
   total storage, metadata and measurement boundaries separately—metadata
   is included in size but is not dead data. Assert all functional hard gates
   too; a verified benchmark alone is insufficient.
6. **Retain and compare evidence:** run
   `mise exec -- python3 benchmarks/clickbench/leaderboard.py --top 3 --compare
   <result.json> --local-baseline <local-ch.json>` for the 100M result. Follow
   the existing experiment pre-registration/ledger/summary protocol and record
   candidate/fork identities, dataset, resource envelope, load/size/cold/hot
   axes, all-query verification and profile conclusions. Local comparator
   output is not public #1 proof. The current managed runner uses dist with
   its declared `bench` feature; normal untuned execution must retain ordinary
   production semantics and its actual environment must be recorded, not
   described as a different binary.

Full `verify:bifrost`, scheduled L1 reads/writes, final performance targets and
legacy retirement remain their structural Phase 5 closeout gates. This does
not defer a Phase 1–2 obligation. AWS E5 remains maintainer-only. No commit or
push is authorized by this packet; later fork pin/codec updates follow actual
approved commit identities, not invented revisions.

## Completion and review handoff

Complete means every mapped behavior and required Phase 1–2 execution gate has
candidate-bound evidence, all eleven findings are closed and no source remains
on the superseded negative-proof path. No `PARTIAL` finding is accepted as task
completion. Preserve source-correct worker cleanup, geometry and rollover by
proof rather than gratuitous rewrites. Record TDD/process history separately
from behavioral acceptance.

The implementer returns the completed scenario record, exact code/assertion
locations, commands/results, both repository identities, gate artifacts and
any concrete remaining blocker. The maintainer initiates review; independent
`PASS` plus the measured phase gates permits Phase 3. No result in this packet
itself claims those checks have run or those gates have passed.
