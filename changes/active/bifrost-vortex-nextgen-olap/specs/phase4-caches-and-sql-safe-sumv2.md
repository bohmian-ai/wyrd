# Phase 4 Spec: Separated Immutable-File Caches & SQL-Safe `SumV2` Metadata Answers

> **Mandatory Contract:** Governs `dict_filter_cache`, `condition_cache`, the 4-stage short-circuit cascade, and SQL-safe `SumV2` metadata shortcuts. All caches are owned by `ImmutableFileCache` (`storage/file_cache.rs`), strictly keyed by `DataTenantId`, bounded via `MemoryPool::try_grow`, and cache **selections/dict-bitsets only — never query results**.

---

## 1. Four-Stage Short-Circuit Cascade (Inside `oracle/fused/scan.rs`)

For every immutable `.vortex` file in the pinned snapshot cut, evaluate in strict order before decoding any data column:

1. **Stage 1 — File-Level Zone Pruning & File-Level Stats (`PartStep`):**
   - Read `PreparedFileIndex` from `ImmutableFileCache` (resident in RAM; zero file opens).
   - Prune entire files whose `[file_min, file_max]` contradict predicates.
   - If the entire file is proven `All` (unfiltered or predicate subsumed by `[file_min, file_max]`), has zero deletes, and every requested aggregate is metadata-eligible (§3), accumulate file stats directly and skip the file.
2. **Stage 2 — Unfiltered `COUNT(*)` (`count_only`, `Q00`):**
   - Return `file_row_count - deleted_rows` directly from manifest/footer metadata — zero segment opens, zero column decodes.
3. **Stage 3 — `condition_cache` Whole-File Hit (`whole_part_hit`, `Q01`, `Q20`, `Q19`):**
   - Consult `condition_cache` **before** Bloom filters or granule decode.
   - If a cached `ConditionEntry` exists for `(DataTenantId, FileId, CanonicalPredicateHash, VisibilityEpoch)`:
     - For `COUNT(*)` (`Q01`, `Q20`): return `entry.file_total()` immediately (zero lane decodes).
     - For `AllNone` files (`Q19` Bloom-absent files): skip the file immediately.
4. **Stage 4 — Granule-Level `V_ALL` Metadata Answer (`Q02`, `Q03`, `Q06`, `Q29`):**
   - For each surviving `8,192`-row granule proven `All` (zero deletes) where all requested aggregates are metadata-eligible (§3), fold `GranuleStats` directly without decoding any tiles.

---

## 2. Separated `dict_filter_cache` vs. `condition_cache` Contracts

| Cache | Exact Key Tuple | Stored Value | Population & Safety Rules |
|---|---|---|---|
| **`dict_filter_cache`** | `(DataTenantId, ObjectIdentity, ColId, DictSliceId, CanonicalExprHash)` | `Arc<DictEvalEntry>`: `BitVec` (1 bit/code) for predicates (`LIKE`, `NOT LIKE`, `=`, `<> ''`, `IN`), or `Vec<u32>` transform IDs (`PrefixDelimExtractor` / `octet_length`) | **Infallible expressions ONLY** (respecting `vortex-layout/src/layouts/dict/reader.rs:150` — never evaluate fallible casts/regexes over dict entries excluded by row filters). Single-flight build across workers; `LIKE` uses sorted-code intervals, contiguous payload SIMD `memchr::memmem`, or per-entry eval. |
| **`condition_cache`** | `(DataTenantId, ObjectIdentity, CanonicalPredicateHash, VisibilityEpoch)` | `Arc<ConditionEntry>`: per-granule `None \| All \| Mixed(bitmap + sparse u16 survivor list)` + per-granule counts + `file_total: u64` | Single-table immutable predicates only (`Volatility::Immutable`; never query-stable `NOW()`). Consulted **before** Bloom/granule scan; Bloom-absent granules explicitly publish `None` so warm point lookups (`Q19`, `Q40–41`) hit `whole_part_hit`. |

### Mandatory Invariants
- **Tenant isolation:** `DataTenantId` is the leading key component; two tenants never share an entry even on identical bytes.
- **Bounded memory:** `MemoryPool::try_grow` (with atomic `in_flight + resident` accounting) BEFORE allocation; reservation refusal falls back cleanly to uncached execution.
- **Cancellation-aware single-flight:** Waiters on an in-flight miss must wake and abort cleanly if their query is cancelled.

---

## 3. Strict SQL-Safe `SumV2` Metadata Eligibility Matrix

Because Vortex `SumV2` skips NaNs and returns `NULL` on overflow (`vortex-array/src/aggregate_fn/fns/sum_v2/mod.rs:61`), whereas DataFusion `SUM` propagates NaNs and uses wrapping integer accumulation (`datafusion/functions-aggregate/src/sum.rs:228, 517`):

| Input Type | Metadata `SUM` / `AVG` Allowed? | Exact Conditions | Fallback Behavior |
|---|---|---|---|
| **Signed / Unsigned Integer** (`Int8..64`, `UInt8..64`) | **YES** *(covers `Q02`, `Q03`, `Q29`)* | ALL of: (1) `exact == true` and `is_overflow == false`, (2) granule/file is `All` with **zero deletes**, (3) ancestor validity is exact (no nullable parent struct masking rows), (4) accumulated `i128` sum fits DataFusion's exact return type (`Int64`/`UInt64`). If `non_null_count == 0`, return SQL `NULL` for `SUM`/`AVG` and `0` for `COUNT`. | Any granule with `is_overflow == true`, partial selection (`Mixed`), deletes, or `i128` exceeding return type falls back to scanning **that granule** with DataFusion's wrapping accumulator. |
| **Float (`Float32`, `Float64`)** | **NEVER** | Forbidden even if `nan_count == 0`: floating-point addition is non-associative, so per-granule sums can differ from scan order, and NaN propagation differs from `SumV2`. | Always scan. |
| **Decimal (`Decimal128/256`)** | **NEVER** | Forbidden due to precision/scale overflow semantics. | Always scan. |
| **`COUNT(DISTINCT)`** | **NEVER** | Never answered from stats. | Always scan. |

*(Note: `Q29` `SUM(ResolutionWidth + 85)` reaches this path via `datafusion@95ef4d645`'s `FoldSumConstant` algebraic rewrite `SUM(x) + 85 * COUNT(x)`.)*

---

## 4. Mandatory Phase 4 Differential Parity & Gate Tests
- **Differential `SumV2` vs. DataFusion scan tests:** (1) `i64` positive overflow wrap, (2) `i64` negative overflow wrap, (3) all-null granule/file (`SUM = NULL`, `AVG = NULL`, `COUNT = 0`), (4) `f64` containing `NaN` and `±Inf` (proving scan path runs and NaN propagates), (5) table with row deletes (proving metadata shortcut disables), (6) integer leaf inside a nullable `Struct` with null parent rows (proving ancestor-validity guard).
- **Cache tests:** Two-tenant isolation test on both `dict_filter_cache` and `condition_cache`; OOM refusal fallback test (`pool.reserved() == 0`); fallible-expression rejection test on `dict_filter_cache`; Bloom-miss `None` publication test (`Q19`).
- **Performance falsifiers:** `Q19 ≤ 0.5 ms` full-SDK, `Q02/Q03/Q29 ≤ 1.0 ms`, `Q20–Q23 ≤ 1–8 ms`.
