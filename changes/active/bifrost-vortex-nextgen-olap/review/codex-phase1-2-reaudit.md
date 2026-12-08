**Verdict: FIX_REQUIRED.** Of 14 items, **2 PASS, 8 PARTIAL, and 4 FAIL**. Independent discovery reviewers covered bulk lifecycle, Vortex layouts/readers, cache concurrency, and dispatch/repository requirements; a fresh validator checked their findings against source.

Gate 1/2/4 execution was intentionally deferred and is **not a blocking finding**. Removing `MAX_SORT_KEYS` entirely is accepted as explicitly approved. No files were changed.

In the table, Wyrd paths are relative to `crates/vala/vala-bifrost-redux/src/` unless stated otherwise; Vortex paths belong to `/home/thorrester/Documents/GitHub/vortex`.

| Item | Status | Exact source and coverage evidence |
|---|---|---|
| **#1 Front-coded V2 parity** | **PARTIAL** | V2 decoding is implemented in Vortex [`dict/mod.rs:148`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/layouts/dict/mod.rs:148). Wyrd [`edition/tests.rs:707`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/vortex/edition/tests.rs:707) covers V1/V2 projections, equality and LIKE. Required SDK and actual `ORDER BY` parity are absent; line 723 tests `>=`. |
| **#2 Bulk reservations** | **FAIL** | [`bulk/writer.rs:283`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/bulk/writer.rs:283) releases charges after enqueue; transformations precede admission at `:769–829`. [`bulk/ipc.rs:96`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/bulk/ipc.rs:96) divides charges between slices that retain shared backing buffers. |
| **#3 Merge-worker cleanup** | **PASS** | [`bulk/writer.rs:372`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/bulk/writer.rs:372) cancels and joins siblings on failure/panic; `Drop` at `:399` covers early returns. Assertions at `:1494–1511` check cancellation, drained handles and sibling completion. |
| **#4 Production immutable cache** | **PARTIAL** | Plumbing exists, but [`vortex_scan.rs:338`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/oracle/vortex_scan.rs:338) caches compressed bytes as `UnwrappedSegment`. [`range_cache.rs:1795`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/storage/range_cache.rs:1795) populates FlatDict without consuming its value. |
| **#5 Admission and cancellation** | **PARTIAL** | In-flight/resident accounting and reconciliation exist at [`file_cache.rs:975`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/storage/file_cache.rs:975). Production uses the noncancellable wrapper at `:1327`, reaching `Condvar.wait` at `:693`. |
| **#6 Merge residency** | **PARTIAL** | Lazy frontier activation and cursor release exist at [`cluster_sort.rs:1182`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/bulk/cluster_sort.rs:1182) and `:1280`. Key allocations at `:188/:1568` remain uncharged; decode occurs before actual-size reconciliation at `:1546–1563`. |
| **#7 Two-layer Zstd wrapper** | **FAIL** | Pooled Zstd-3 and the 20% gate exist in Vortex [`flat/mod.rs:216`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/layouts/flat/mod.rs:216). Hot reads still unwrap after cache retrieval. The numeric 10% gate applies only to Pco at [`cascade.rs:441`](/home/thorrester/Documents/GitHub/vortex/vortex-compressor/src/compressor/cascade.rs:441). |
| **#8 Exact dictionary admission** | **PARTIAL** | Prefix probing is bypassed for exact admission at Vortex [`dict/writer.rs:189`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/layouts/dict/writer.rs:189); full-slice ratio and fallback exist at `:400/:484`. Unique-prefix, threshold and rejected-slice fallback assertions are missing. |
| **#9 Segment alignment** | **PARTIAL** | Time/no-dict geometry is corrected at [`vortex/mod.rs:1476`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/vortex/mod.rs:1476). The new test compares raw List offsets with parent rows at [`edition/tests.rs:422`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/vortex/edition/tests.rs:422) and `:584`, violating the required N+1 offsets representation. |
| **#10 i128 partials** | **PARTIAL** | i128 partials and flags persist through Vortex [`sum_i128.rs:202`](/home/thorrester/Documents/GitHub/vortex/vortex-array/src/aggregate_fn/fns/sum_i128.rs:202), [`zoned/writer.rs:124`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/layouts/zoned/writer.rs:124) and [`file_stats.rs:591`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/layouts/file_stats.rs:591). Prepared indexes still contain `dict_code_range: None` and `granules: Vec::new()` at [`vortex_scan.rs:1615`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/oracle/vortex_scan.rs:1615). |
| **#11 Distributed persisted-only proof** | **FAIL** | [`tail_discovery.rs:102`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/oracle/tail_discovery.rs:102) produces an epoch only when the existing fast proof succeeds. Production [`server/oracle/tail_discovery.rs:297`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/wyrd/wyrd-server/src/oracle/tail_discovery.rs:297) still supports only local non-TLS/no-Scribe cases. |
| **#12 Equal-key file boundaries** | **PASS** | [`bulk/writer.rs:688`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/bulk/writer.rs:688) defers rollover until a strictly greater key. Physical order and strict sibling-range assertions exist in [`pg_bifrost_bulk_load_journeys.rs:2037`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/wyrd/wyrd-server/tests/integration/pg_bifrost_bulk_load_journeys.rs:2037). |
| **#13 Warm-dispatch floor** | **PARTIAL** | Optional/shared-disabled profiling exists at [`profile.rs:175`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/oracle/profile.rs:175); lane bypasses at [`oracle/mod.rs:2384`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/oracle/mod.rs:2384) and `:2426`; settled-frame bypass at [`query/service.rs:278`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/wyrd/wyrd-server/src/query/service.rs:278). New branches lack focused regression assertions. |
| **#14 Rustdoc** | **FAIL** | Original named omissions are repaired. New helpers remain undocumented at [`tail_discovery.rs:273`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/oracle/tail_discovery.rs:273), `:283`, and fallible [`edition/tests.rs:227`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/vortex/edition/tests.rs:227). |

**Validated findings**

1. **FIND-R12-01 — P0, incorrect memory accounting (#2/#6).**  
   Charges disappear while retained allocations remain alive. Vortex [`writer.rs:709`](/home/thorrester/Documents/GitHub/vortex/vortex-file/src/writer.rs:709) returns after channel enqueue, so Wyrd’s subsequent reservation drop is premature. Proportional slice charges also undercount shared backing allocations. Transformation, key and skewed-block decode allocations can precede sufficient reservation.  
   **Required fix:** retain charges through actual Vortex release, share backing-allocation charges across slices, and reserve transformation/key/decode workspace before allocation. Test retained peak charges, refusal, cancellation and eventual zero reservations.

2. **FIND-R12-02 — P1, hot scans still decompress Zstd (#4/#7).**  
   Cached compressed bytes are unwrapped on every execution at Vortex [`segment_scan/execute.rs:32`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/lowering/segment_scan/execute.rs:32) and [`flat/reader.rs:79`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/layouts/flat/reader.rs:79). Unwrapping also creates an untagged buffer, losing stable provenance.  
   **Required fix:** cache the post-unwrap Layer-1 representation at the shared decode owner, preserving identity and reservation. Prove repeated scans unwrap once.

3. **FIND-R12-03 — P1, FlatDict wiring is incomplete (#4).**  
   `range_cache.rs:1795–1799` only checks existence and populates; production readers keep using the legacy decoded dictionary. Construction allocates offsets/bytes at [`range_cache.rs:2378`](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex/crates/vala/vala-bifrost-redux/src/storage/range_cache.rs:2378) before admission.  
   **Required fix:** reserve before construction and serve real dictionary lookups from the retained FlatDict.

4. **FIND-R12-04 — P1, production single-flight remains uncancellable (#5).**  
   Production callers select the `None` cancellation wrapper at `file_cache.rs:1327`. Cancellation cannot release a follower blocked behind an unfinished leader.  
   **Required fix:** propagate query cancellation through production admission and test that actual caller path.

5. **FIND-R12-05 — P1, distributed epoch proof has no production owner (#11).**  
   Remote/TLS persisted-only queries still discover routes on every warm attempt. The new test supplies synthetic epoch values without exercising publication/cut invalidation.  
   **Required fix:** implement the production epoch and invalidation wiring; verify warm skipping and revocation after publication/cut changes.

6. **FIND-R12-06 — P1, numeric compression threshold is incomplete (#7).**  
   `cascade.rs:441–445` accepts any reduction for non-Pco schemes despite the explicit ≥10% logical-numeric requirement.  
   **Required fix:** apply the approved threshold to affected numeric schemes and test immediately below/at the boundary.

7. **FIND-R12-07 — P1, prepared granule metadata is missing (#10/Phase 1).**  
   `vortex_scan.rs:1615–1618` leaves every prepared index without granules or dictionary code bounds. Persisting i128 file statistics does not close this requirement.  
   **Required fix:** populate real granule statistics and test sums beyond i64, flags, bounds and field identity through the prepared-index consumer.

8. **FIND-R12-08 — P1, dictionary-code contract drift (Phase 2).**  
   Vortex [`dict/writer.rs:713`](/home/thorrester/Documents/GitHub/vortex/vortex-layout/src/layouts/dict/writer.rs:713) selects U8/U16; `:756–765` emits those widths. Phase 2 requires FastLanes-bitpacked `u32` codes.  
   **Required fix:** preserve the contracted codes type and assert actual dtype and physical encoding.

9. **FIND-R12-09 — P1, new regression fixtures cannot compile.**  
   `bulk/writer.rs:1578/:1723` calls nonexistent `DataTenantId::new_random`; `:1586/:1731` calls nonexistent `RequestId::new`. `oracle/tail_discovery.rs:275` calls `.expect()` on an infallible constructor; `:279` uses nonexistent `ClusterCapabilities::default`; `:284` uses nonexistent `TenantTableBinding::from_table_ref`.  
   **Required fix:** use existing domain constructors and binding APIs. These are source-visible defects independent of deferred Gate 1.

10. **FIND-R12-10 — P2, required coverage remains missing or invalid.**  
    Required additions/corrections are:
    - SDK/front-coded projection, equality, LIKE and actual `ORDER BY` parity.
    - Exact-NDV unique-prefix, 0.65 boundary and rejected-slice fallback tests.
    - Correct List parent-boundary assertions; N parents require N+1 offsets.
    - Complex-type value roundtrips: `edition/tests.rs:378–390` checks layout IDs and primitive ID/URL values only.
    - Custom-time bulk journey: layout literals at `pg_bifrost_bulk_load_journeys.rs:1037/:1080/:2147` all use `time_column: None`.
    - Disabled-profile, true lane-bypass and settled/pending authority-wrapper tests.

11. **FIND-R12-11 — P2, required rustdoc remains incomplete (#14).**  
    Document the new helpers identified in row #14, including applicable invariants and `# Errors`.

**Phase 1–2 alignment**

Already-fused template caching, in-memory plan rebinding, binding reuse and the single permission digest align with Phase 1. Sorted rollover, sort-order stamping, lazy merge cursors, exact-slice admission and persisted i128 partials are implemented. Full alignment fails on the validated cache, memory, distributed-proof, prepared-metadata, compression and code-width findings above.

Both working trees remained unchanged throughout review. Reviewed HEADs were Wyrd `57448e8f80db17c5e0c61e89e9fab1d5166e1595` and Vortex `06d8267928d3e5f179d555926ede2752cb470acd`; tracked and untracked checksums were unchanged. Test execution and TDD history were not established by this static re-audit.

**Final verdict: FIX_REQUIRED.**