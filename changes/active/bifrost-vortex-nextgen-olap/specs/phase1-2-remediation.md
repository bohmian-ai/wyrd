# Phase 1–2 Blocking Remediation Spec (Pre-Phase 3 Gate)

**Revision 2.** Records the maintainer's agreed source-snapshot replacement for
item 11. Items 1–10 and 12–14 retain their required behavior. The executable
closure packet is [Phase 1–2 complete remediation](../review/phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md).
The earlier audits remain evidence of their reviewed candidates, not the
definition of this revised snapshot behavior.

The maintainer selected [Iceberg-style bulk orphan cleanup](phase1-2-bulk-orphan-cleanup.md)
with a bounded bulk-write lifetime. The linked draft records the proposed
12-hour lifetime, minimum 24-hour grace, short publication fence and
maintenance extension for approval. Crash reclamation remains a Phase 2 gate.


> **Status: BLOCKING BEFORE PHASE 3.** Every finding below was verified by read-only source audit (Codex Sol `gpt-6.1-sol`) against uncommitted Phase 1–2 work in `wyrd-vortex` and `/home/thorrester/Documents/GitHub/vortex`. Do **NOT** begin Phase 3 until all 14 items are fixed and Phase 1–2 hard gates are empirically demonstrated.

---

## P0 — Blockers (Correctness, Memory Safety & Lifecycle)

### 1. Front-coded dictionaries return corrupted strings on V2 scans
- **Defect:** Writer front-codes dictionary values (`vortex/vortex-layout/src/layouts/dict/writer.rs:543`). Legacy V1 decodes them (`dict/reader.rs:124`), but V2 `new_plan()` constructs a plain `TakePlan` over raw front-coded bytes (`dict/mod.rs:145`), reached via `scan/v2/mod.rs:74`. Wyrd enables V2 at `crates/vala/vala-bifrost-redux/src/oracle/vortex_scan.rs:939`.
- **Required Fix:**
  - Implement front-code decoding in V2 `DictLayout` lowering/execution (`vortex-layout/src/layouts/dict/mod.rs` and V2 plan/operator) so both projections and pushed-down predicates observe exact original strings.
  - Add differential parity tests proving identical projections and `=`/`LIKE`/`ORDER BY` predicates across V1, V2, and the full Wyrd SDK query path on front-coded `WYRD_2026_12_0` files.

### 2. Bulk buffering releases memory reservations while retaining batches
- **Defect:** `ReservedBatch` holds the pool reservation (`bulk/ipc.rs:29`), but `bulk/writer.rs:596` releases it after handing `RecordBatch` to `cluster_sort.rs:531` or sealer channels (`bulk/writer.rs:250`). Sorting, concatenation, and IPC merge decoding also allocate without reservations.
- **Required Fix:**
  - Transfer ownership of the `MemoryReservation` with every retained `RecordBatch` across sort buffers and sealer channels; release only when the batch is dropped/encoded.
  - Reserve transformation, concatenation, and merge workspace via `try_grow` **before** allocation; verify `pool.reserved() == 0` on both normal completion and error/abort paths.

### 3. Failed parallel merge leaks running upload threads after cleanup
- **Defect:** Merge worker handles live locally in `finish()` (`bulk/writer.rs:638`). On first error, `bulk/writer.rs:662` returns early without joining sibling handles; `BulkWriterState::drop` (`bulk/writer.rs:717`) only joins streaming-sealer handles. Caller `bulk/mod.rs:709` then drains and deletes uploaded objects while sibling merge workers are still running.
- **Required Fix:**
  - Wrap all merge workers in a cancellation-and-join guard (`Drop` or explicit settle before return) that signals cancellation and joins **every** worker before returning any error or releasing permits/running object cleanup.

---

## P1 — Shortcuts & Missing Contract Behavior

### 4. Wire `ImmutableFileCache` into production reads & remove Pco/Zstd bypass
- **Defect:** `ImmutableFileCache` is constructed at `storage/mod.rs:186` and exposed at `storage/mod.rs:237`, but `oracle/vortex_scan.rs:1050` still passes only legacy footer/range caches; its namespace admission methods have zero production callers. Meanwhile `storage/range_cache.rs:1865` still excludes `Pco`/`Zstd`, so post-unwrap Layer-1 segment caching is inactive.
- **Required Fix:**
  - Pass `Arc<ImmutableFileCache>` through `oracle/vortex_scan.rs` into the production read path for Layer-1 unwrapped segments, prepared footer/granule stats, and `FlatDict` lookups.
  - Replace array-tree hashing with stable file/segment identity `(DataTenantId, ObjectIdentity, SegmentId)` so `Pco`/`Zstd` segments and compressed dictionaries are cached cleanly after Layer-1 unwrap.

### 5. Fix `ImmutableFileCache` in-flight admission race & uncancellable `Condvar`
- **Defect:** `storage/file_cache.rs:792` checks only `resident_bytes` (incremented only after build at `file_cache.rs:919`), allowing concurrent distinct keys to blow past the namespace ceiling; charges trust `estimated_bytes` instead of actual retained size; single-flight waiters block on an uncancellable `Condvar` (`file_cache.rs:590`).
- **Required Fix:**
  - Track `in_flight_bytes + resident_bytes` atomically at admission time and reconcile with actual retained size on insert (evicting or refusing if over ceiling).
  - Replace the uncancellable `Condvar` wait with a cancellation-aware wait (checking query cancellation token / async notify) so aborted queries never hang.
- **Maintainer-Approved Architectural Override:** `ImmutableFileCache` uses **one unified single-budget CLOCK + `RwLock` cache** sized to `managed_memory_bytes / 2` in `storage/mod.rs` (zero static `%` splits, zero per-shard byte walls, full `MemoryPool` governance, two-tenant key isolation, borrower-held reservations, `evict_bytes(target)` reclamation, and zero-copy pre-validated `FlatDict` `VarBinArray` views on warm hits).

### 6. Fix merge residency calculation vs. actual open cursors
- **Defect:** `bulk/cluster_sort.rs:579` reduces runs only when max interval overlap exceeds fan-in, yet `cluster_sort.rs:804` eagerly opens and decodes an initial block for **every** run intersecting a shard (even depth-1 disjoint runs). `cluster_sort.rs:359` also forces `fan_in >= 2` even when 2 blocks exceed budget.
- **Required Fix:**
  - Activate run cursors lazily along the interval frontier (opening a run only when its `min_key` enters the active window and dropping it immediately on exhaustion), and bound simultaneous open cursors + workspace across all concurrent workers under the memory pool.

### 7. Implement the actual Two-Layer Disk-Only `Zstd-3` Wrapper
- **Defect:** `with_compact()` (`vortex-btrblocks/src/builder.rs:197`) only runs competing BtrBlocks schemes with `after < before` (`cascade.rs:441`) and per-call Zstd compressor construction (`encodings/zstd/src/array/mod.rs:984`). It does **not** Zstd-3-wrap logically-encoded FastLanes/FOR/Dict segments with pooled contexts and a `≥20%` win gate.
- **Required Fix:**
  - Implement a pooled-context `Zstd-3` disk-only wrapper layer (thread-local or pooled `ZSTD_CCtx`/`ZSTD_DCtx`, `≥20%` shrink gate for wrapper, `≥10%` shrink gate for logical numeric schemes) wrapping serialized Layer-1 (`FastLanes`/`FOR`/`Delta`/`Dict`) segments and front-coded `Dict.values`.
  - Unwrap the disk-only wrapper **once** on segment open into `ImmutableFileCache`'s Layer-1 unwrapped segment cache so hot scans never touch Zstd.

### 8. Make dictionary admission exact per 1M-row slice
- **Defect:** `vortex/mod.rs:1484` probes only 65,536 rows for 1,048,576-row slices (`dict/writer.rs:193`), and slice finalization (`dict/writer.rs:531`) never rechecks exact NDV/row ratio.
- **Required Fix:**
  - Re-evaluate exact `unique_count / row_count <= 0.65` at slice finalization (and guard against early-aborting beneficial slices with a unique prefix), falling back cleanly to disk-wrapped flat strings when the slice fails admission.

### 9. Uniform `65,536`-row segment alignment on the time column override
- **Defect:** `vortex/mod.rs:1558` routes the time column through `no_dict_leaf` (`vortex/mod.rs:855, 876`), which still uses byte-target coalescing instead of `with_data_block_target_bytes(None)` + fixed `65,536`-row (8 × `8,192`-row granule) segments.
- **Required Fix:**
  - Apply the identical `65,536`-row aligned-segment geometry to `no_dict_leaf` and all column overrides; add a test asserting identical segment row boundaries across numeric, time, dictionary, and parent-row nested columns.

### 10. Persist `i128` integer `SumV2` partials (not 64-bit)
- **Defect:** Upstream `SumV2` (`zoned/writer.rs:123`, `file_stats.rs:590`) stores `Int64`/`UInt64` partials (`sum_v2/mod.rs:143`, `sum/mod.rs:117`), while `GranuleStats::sum_i128` (`file_cache.rs:144`) is unwired.
- **Required Fix:**
  - Persist exact `i128` integer sum partials (with `is_overflow` / `exact` flags) in `WYRD_2026_12_0` zone & file stats so `Q03`'s `SUM(UserID)` and multi-granule sums never overflow 64-bit accumulators, and wire `PreparedFileIndex` to populate `GranuleStats::sum_i128`.

### 11. Acquire authoritative per-statement source snapshots
- **Defect:** Cached negative proofs cannot establish absence of new writable
  data. The local pending-count/never-registered-generation shortcut can also
  omit a first acknowledged small batch before it freezes. TLS currently
  prevents direct local capture, and empty local captures do not establish the
  participant's writer fence before returning.
- **Required Fix:**
  - Remove the persisted-only epoch/roster/empty-table proof caches and unsafe
    `has_no_live_data_fast`/`has_no_active_routes_fast` shortcuts. Retain the
    genuinely empty frozen-roster path and normal persisted-cut cache.
  - Each statement selects its pinned published cut plus actual Scribe
    writable/immutable/staged captures, retaining publication-revision
    validation and existing repinning, refreeze, deadline and terminal rules.
  - Route each verified co-located participant through the existing guarded
    in-process capture owner regardless of TLS. Validate node and writer
    fence before capture, including empty results. Mixed rosters use direct
    capture for matching local participants and the existing authenticated
    transport for remote participants.
  - Empty captures still report their publication revision for cut validation
    and retain no capture ID or expiry task. Nonempty captures keep existing
    retention/release ownership. Capture failure never becomes an empty proof.
  - Preserve remote frozen-roster capture and existing explicit degraded/error
    behavior. No stale-read concession, new write barrier, empty-table lease,
    source mode, or per-query control-plane statement is introduced.
  - The `Q00`/`Q06 ≤ 0.6 ms` full-SDK gate uses the structural plan's declared
    single-node ClickBench topology. The same production local path works with
    TLS; distributed live-source correctness remains mandatory, with existing
    remote capture RPCs. This does not claim a new latency guarantee across
    arbitrary network hops or waive any other phase/final target.

### 12. Preserve equal-key groups across file boundaries in `Direct` sorted path
- **Defect:** Small sorted loads take `Direct` (`cluster_sort.rs:557`) and roll by byte target (`bulk/writer.rs:488, 625`) without inspecting boundary keys, while still stamping `sort_order_id` (`bulk/writer.rs:983`) — splitting equal keys across sibling files.
- **Required Fix:**
  - Never cut a sorted output file in the middle of an equal-key run; advance the roll point to the next key change so sibling files have strictly disjoint `[min_key, max_key]` ranges.

---

## P2 — Remaining Gaps & Required Verification Tests

### 13. Finish warm-dispatch floor removal
- Gate `QueryProfile` allocation at `oracle/mod.rs:1868` behind an `Option<QueryProfile>` when profiling is disabled.
- Bypass the per-frame `async_stream::stream!` wrapper (`wyrd-server/src/query/service.rs:253`) when a single-batch query has already settled, and extend lane-wrapper bypass (`oracle/mod.rs:2372, 2414`) to single-batch/metadata-only analytical queries.

### 14. Complete missing rustdoc
- Add required rustdoc (intent, invariants, `# Errors`, `# Panics`) to all new/changed items (including `StepTimer::record` at `profile.rs:76` and `BlockRunCursor` methods at `cluster_sort.rs:940`).

### Mandatory Verification Evidence Before Phase 3 Starts
- **V2 front-coded dictionary parity test** (V1 vs V2 vs SDK projections & predicates, replacing the V1-only check in `edition/tests.rs:382`).
- **Physical sort-order & strict file-disjointness journey test** in `pg_bifrost_bulk_load_journeys.rs:1070` (verifying actual row order inside files AND zero key-range overlap between sibling files, including equal-key boundary splits).
- **Phase 1 hard gate:** `Q00`/`Q06 ≤ 0.6 ms` full-SDK; two-tenant cache isolation, `pool.reserved() == 0` OOM, and cancellation-aware single-flight tests PASS.
- **Phase 2 hard gate:** 100M durable ClickBench load: **Disk `≤ 7.0 GiB`** (`0 B` dead), **Load `≤ 75 s`**, `WYRD_2026_11_0` backward read + `Struct`/`List`/`Map`/`WyrdVariant`/`WyrdBloom` round-trips PASS.
