# Phase 3 Spec: Prepared `1,024`-Tile Reader & Safe-Rust Fused Granule Engine

> **Mandatory Contract:** Every implementing agent MUST satisfy all API boundaries, clean-room algorithm invariants, and per-query acceptance budgets below before Gate 3 review. Zero `unsafe` in `wyrd-vortex`; zero Cranelift JIT; zero AGPL code copied.

---

## 1. Vortex Prepared Reader Contract (`vortex-file/src/prepared.rs`, `encodings/fastlanes/src/chunk_unpack.rs`)

### Architecture Boundary (No Parallel Custom I/O Stack)
- Resolve wrappers (`Zoned`, `Chunked`, `Dict`, `Shared`, `Slice`) and encoding dispatch **once during segment preparation**, retaining a borrowed typed descriptor + `MetadataReservation` over the cached Layer-1 segment `ArrayRef` from `ImmutableFileCache`.
- **Storage & pruning boundary:** `8,192` rows (granule) inside `65,536`-row aligned segments.
- **Compute tile boundary:** **`1,024` values (`FL_CHUNK_SIZE`)** — `[u64; 8192]` is 64 KiB and exceeds L1D cache. Each `8,192`-row granule executes as 8 × `1,024`-value tiles.

### Required API
```rust
/// Borrowed, validated descriptor for one aligned 65,536-row segment (8 granules).
/// Resolved once per segment; holds backing Layer-1 segment Arc + reservation.
pub struct PreparedSegment { /* codec enum, typed buffer slices, validity, patches, dict handle */ }

/// Unpacks one 1,024-value tile (or partial final tile) into caller-owned L1 scratch.
/// Zero heap allocations per tile. Preserves logical and ancestor validity masks.
pub fn decode_tile_into<T: FastLanesTileType>(
    seg: &PreparedSegment,
    granule_in_seg: usize, // 0..8
    tile_in_granule: usize, // 0..8
    out: &mut [T; 1024],
    validity_out: &mut [u64; 16], // 1,024 validity bits
) -> VortexResult<usize>; // returns valid row count (<= 1024)
```
- Must reuse `encodings/fastlanes/src/chunk_unpack.rs:62` (`BitPacked`, `BitPackedV2`, `FoR`, `RLE`, `Constant`, `Primitive`, sparse patches, and slices).
- Any unsupported/nested encoding (`List`, `Map`, `Struct`, unshredded `Variant`, `Pco` fallback) dispatches cleanly to the generic Arrow decoder or retains DataFusion's physical subtree **during planning** (never silent mid-execution fallback after output escapes).

---

## 2. Fused Execution Engine (`crates/vala/vala-bifrost-redux/src/oracle/fused/`)

Wired behind the existing `VortexAggregateExec` / `fuse_vortex_plans` seam (`oracle/mod.rs:3023, 3191`, `oracle/follower.rs:1023`, `oracle/exec.rs:462`), keeping DataFusion physical execution as the general fallback (joins, windows, grouping sets, volatile expressions, `List` ops, unshredded `Variant`, Scribe Parquet tail).

### Module Ownership & Soft LOC Budget (`~9–11k LOC` total, `<= 800 LOC`/file)
- `plan.rs`: Typed DataFusion expression/aggregate lowering (never SQL-text or query-number matching). Preserves partitioning, distributed `Partial` states, spill hooks, and `reset_state()`.
- `scan.rs`: Morsel-driven bounded compute workers over contiguous `(file, band)` ranges with **explicit cancellation checks between `8,192`-row granules** (never unabortable `spawn_blocking`).
- `sorted.rs`: Sorted-order exploits driven by stamped Iceberg `SortOrder`.
- `dict_ops.rs`: `FlatDict` code-domain filtering, `code.front_light`, `countwalk` + deferred `MIN`, and O(1) sorted-dict Top-K.
- `agg.rs` & `radix.rs`: Orthogonal group tables (`Empty`, `DirectArray`, `FixedU32`, `FixedU64`, `FixedU128`, `RowBytes`) + 2-level L2-resident radix partitioning (`16 → 256` with `MemoryPool::try_grow` accounting).
- `two_pass.rs`: Costed exact two-pass scalar-key candidate admission (`Q32`, `Q18`).
- `distinct.rs`: Deduplicated `(group, distinct_val)` pairs with aggregate riders (`Q09`, `Q08`, `Q13`).
- `top_k.rs`: 2-phase late-materialization Top-K (`ZoneWalk`) + 1-granule unordered `LIMIT` (`Q17`, `Q23–Q26`).

### Required Sorted-Order Query Exploits (Driven by Stamped Iceberg `SortOrder`)
1. **Strictly disjoint file pruning:** Range/equality predicates on leading `sort_keys` prune non-overlapping files in `O(log F)`.
2. **In-register sorted RLE collapse:** When leading grouping/distinct key(s) match the stamped `SortOrder` prefix, consecutive identical keys accumulate in local registers before touching any hash/dense table (`Q04`, `Q08`, `Q09`, `Q15`, `Q16`, `Q18`, `Q32`).
3. **Sub-granule binary search:** Inside boundary `8,192`-row granules for sorted prefix equality/range predicates (`CounterID = 62` on `Q36–Q42`), binary-search the sorted column to narrow execution to `[lo, hi)` instead of scanning all 8,192 rows.
4. **Monotonic `ZoneWalk` early-stop:** For `ORDER BY sort_or_correlated_col [ASC|DESC] LIMIT K` (`Q24`, `Q26`), priority-queue qualifying `8,192`-row granules by `[zone_min, zone_max]` and terminate as soon as `K` surviving rows tighten the cutoff past all remaining granules.

### Required Clean-Room Safe-Rust Execution Algorithms
1. **`code.front_light` (`Q33`, `Q34`, `Q12`, `Q14`):**
   - Per-part/slice dense `u32` counter array indexed by local dict code; track touched codes whose count transitions `0 → 1`.
   - At slice end, emit **one full key-image record per touched code**: `(fp128_lo, fp128_hi, count, file_slice_code_locator)` using a process-seeded 128-bit SipHash-2-4 fingerprint; the locator is the group's independent output representative.
   - Merge across slices/files by routing hash, resolving routing collisions by complete key-image comparison: both fingerprint words for eligible dictionary strings, with no probe-time representative decompression, and exact byte equality for non-fingerprinted byte-valued keys. SQL NULL stays distinct from every non-null image, and local dictionary codes never establish cross-dictionary identity.
   - Fingerprint equality defines group identity for eligible keys (spec REQ-003). This supersedes the earlier exact byte-equality requirement and claims no mathematically exact byte identity.
   - Materialize UTF-8 strings only for the surviving final `LIMIT K` groups.
2. **`countwalk` + `HAVING`-Deferred `MIN(str)` (`Q28`, `Q27`):**
   - Pass over codes: increment dense `u32` source-code counts (no regex or string length work per row).
   - Walk only live (`count > 0`) dict codes once per slice: evaluate nonempty predicate, `octet_length` (`offsets[code+1] - offsets[code]`), and anchored `REGEXP_REPLACE` domain extraction once per live code; fold `multiplicity` and `multiplicity × length` into derived-domain groups while retaining `(file_slice, min_code)` locators.
   - Apply `HAVING` count floor **before** rendering/comparing textual `MIN(str)` across files.
3. **Costed Exact Two-Pass Scalar-Key Candidate Admission (`Q32`, `Q18`):**
   - Eligible for multi-key `GROUP BY (k0, k1, ...) ORDER BY COUNT(*) DESC LIMIT K` when cost model predicts high-NDV singletons.
   - **Pass 1:** Scan only one scalar grouping column (`k0`), collapse sorted runs, identify repeated keys (`count >= 2`), and retain `K` singleton tie candidates (handling `NULL` keys explicitly) to form an **exact candidate superset**.
   - **Pass 2:** Execute full composite aggregation (including any `SUM`/`AVG`) **only** for rows whose `k0` is in the admitted superset.
   - **Fallback:** When estimated admitted fraction exceeds profitability threshold, execute ordinary adaptive T1 home-pair + 2-level L2 radix aggregation.
4. **Deduplicated `(group, distinct_val)` Pairs with Aggregate Riders (`Q09`, `Q08`, `Q13`):**
   - Emit `(group_key, distinct_val) → (rider_sum, rider_count, rider_avg_state)` so repeated pairs fold ordinary aggregate state without losing row multiplicity.
   - After pair deduplication, increment `COUNT(DISTINCT)` by 1 per non-null unique pair and fold rider states into the group accumulator (bounded dense array when group domain fits L2/L3).
5. **Top-K & Unordered `LIMIT` (`Q17`, `Q23–Q26`):**
   - `Q25` (`ORDER BY SearchPhrase LIMIT 10`): read `is_sorted == true` `DictLayoutMetadata` → take first `K` non-empty codes per slice in `O(K)` and merge.
   - `Q23`, `Q24`, `Q26`: 2-phase late materialization (Phase 1 scans filter + sort key only; Phase 2 gathers payload columns for the winning `K` row IDs).
   - `Q17` (unordered grouped `LIMIT K`): pilot first granule(s) to lock `K` groups, then push `IN (locked_keys)` + `[min, max]` bounds as a dynamic filter to remaining granules.

---

## 3. Falsifiable 43-Query Acceptance Allocation (9950X, ms)

*Allocation sum = `1,261.8 ms`, Geomean = `7.39 ms` (`≤ 1.39 s` / `≤ 8.7 ms` final target). **Critical falsifiers:** `Q19 ≤ 0.5 ms` full-SDK, `Q28 ≥ 24×` (`≤ 25 ms`), `Q32–Q34 ≥ 5×` (`≤ 125–150 ms`).*

| Q | `E2-Rev4` | Budget | Q | `E2-Rev4` | Budget | Q | `E2-Rev4` | Budget |
|---|---:|---:|---|---:|---:|---|---:|---:|
| Q00 | 0.9 | **0.6** | Q15 | 112.3 | **75.0** | Q30 | 119.8 | **18.0** |
| Q01 | 5.9 | **0.8** | Q16 | 260.2 | **90.0** | Q31 | 134.2 | **35.0** |
| Q02 | 46.8 | **0.8** | Q17 | 59.2 | **12.0** | Q32 | 604.3 | **125.0** |
| Q03 | 38.8 | **0.7** | Q18 | 461.2 | **135.0** | Q33 | 749.6 | **150.0** |
| Q04 | 87.5 | **25.0** | Q19 | 8.6 | **0.5** | Q34 | 718.6 | **150.0** |
| Q05 | 113.9 | **25.0** | Q20 | 72.2 | **1.0** | Q35 | 100.0 | **12.0** |
| Q06 | 0.6 | **0.6** | Q21 | 60.8 | **6.0** | Q36 | 16.2 | **1.5** |
| Q07 | 7.1 | **1.8** | Q22 | 92.3 | **8.0** | Q37 | 7.0 | **1.5** |
| Q08 | 168.5 | **80.0** | Q23 | 137.0 | **8.0** | Q38 | 8.9 | **1.5** |
| Q09 | 302.0 | **95.0** | Q24 | 14.4 | **1.5** | Q39 | 90.0 | **5.0** |
| Q10 | 45.9 | **12.0** | Q25 | 73.3 | **1.0** | Q40 | 6.1 | **1.5** |
| Q11 | 61.6 | **15.0** | Q26 | 35.1 | **2.0** | Q41 | 7.0 | **1.5** |
| Q12 | 128.9 | **20.0** | Q27 | 177.6 | **25.0** | Q42 | 18.8 | **1.5** |
| Q13 | 296.2 | **55.0** | Q28 | 606.1 | **25.0** | **Sum** | **6,304** | **1,262** |
| Q14 | 217.2 | **35.0** | Q29 | 32.1 | **0.5** | **Geo** | **55.3** | **7.39** |

---

## 4. Mandatory Phase 3 Tests
- Prepared `1,024`-tile reader parity across `BitPacked`/`BitPackedV2`/`FoR`/`RLE`/`Constant`/nulls/patches/slices + zero per-tile heap allocation assertion.
- Forced routing-hash collision test for `code.front_light` proving that distinct values stay distinct: eligible dictionary strings by comparing both 128-bit fingerprint words without decompressing a representative, non-fingerprinted byte keys by exact byte equality, and NULL apart from every non-null image.
- Two-pass scalar candidate admission tests covering: exact ties at `LIMIT K`, `NULL` keys, `HAVING` interaction, and unprofitable fallback to ordinary radix agg.
- Inter-granule cancellation test proving cancelled queries abort cleanly within 1 granule.
- `43/43 --verify` DataFusion parity on `--files 1` and `--files 5` + all-43 `samply` profile.
