# Wyrd Bifrost + Vortex Next-Gen OLAP — Structural Plan (DataFusion + Vortex Fork)

> **Status:** Selected roadmap. The [versioned specification](spec.md) and its
> three task files govern Phases 3–5 once the applicable spec revision is
> approved. Earlier gate names, per-query targets and phase companion
> documents below are historical where they differ from the versioned packet.
> The Phase 1–2 remediation remains mandatory. [revision-plan.md](revision-plan.md)
> and [plan.md](plan.md) are experimental provenance.
>
> - **Pre-Phase 3 Blocking Remediation (Findings 1–14):** [specs/phase1-2-remediation.md](specs/phase1-2-remediation.md) — **BLOCKING BEFORE PHASE 3**
> - **Current Phase 1–2 Execution Packet:** [complete remediation](review/phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md) — closes all original items and retained Codex findings, with the agreed per-statement snapshot mechanism.
> - **Phase 3 (Prepared `1,024`-Tile Reader, Fused Engine & 43-Query Budget):** [specs/phase3-prepared-reader-and-fused-engine.md](specs/phase3-prepared-reader-and-fused-engine.md)
> - **Phase 4 (4-Stage Short-Circuit, Separated Caches & SQL-Safe `SumV2` Matrix):** [specs/phase4-caches-and-sql-safe-sumv2.md](specs/phase4-caches-and-sql-safe-sumv2.md)
> - **Phase 5 (Legacy `oracle/vortex_engine/` 25-File Retirement Map):** [specs/phase5-vortex-engine-retirement-map.md](specs/phase5-vortex-engine-retirement-map.md)
>
> **Why This Plan Supersedes `revision-plan.md` (Hard Empirical Evidence):**
> 1. **Apples-to-apples local ClickHouse `26.12` benchmark on this exact 9950X (`16t / 32 GiB`, same 100 `hits_*.parquet` files):**
>    - ClickHouse `26.12` ran **`4.41 s` Hot Sum / `25.1 ms` Hot Geomean / `8.78 GiB` Active Disk / `180.04 s` Sorted Load** vs. live `c6a.4xlarge` (`9.51 s / 46.2 ms / 8.78 GiB / 164 s`), establishing the exact host scaling factor: **`2.16×` Hot Sum, `1.84×` Hot Geomean, `1.00×` Disk Size**.
>    - Wyrd `E2-Rev4` (`6.30 s / 55.3 ms / 10.73 GiB / 83.32 s`) projects to **`~13.61 s` Hot Sum / `~103.2 ms` Hot Geomean on `c6a.4xlarge`** — behind ClickHouse on Hot Sum, Geomean, AND Size (`+1.95 GiB`), and ~5× behind live #1 `pgrust` (`2.73 s / 14.5 ms / 6.90 GiB / 115 s`).
>    - `revision-plan.md`'s targets (`<= 2.0 s` sum-only on 9950X, `<= 11.6–12.2 GiB` disk, `<= 120 s` load) were internal-only, ignored Geomean, and left Bifrost ~1.8× larger than leaders.
> 2. **3-way adversarial review (Claude Opus medium, Gemini Neon medium, Codex Sol medium) + clean-room study of `pgrust`'s actual proven code (`malisper/pgrust`, algorithms only — zero AGPL code copied):**
>    - **Both DataFusion and Vortex STAY** — neither fork has an architectural blocker, and keeping Vortex preserves `Struct`, `List`, `Map`, adaptive `Variant` shredding (`WyrdVariant`), `WyrdBloom`, Iceberg field-ID schema evolution, and `WYRD_2026_11_0` seals.
>    - **Root causes of our gap:** (a) warm dispatch floor (`discover_live_routes`, `datafusion_proto` protobuf round-trip, redundant `fuse_vortex_plans`, 3× `TenantTableBinding`, 2× SHA-256 digest, per-frame `StreamAuthority` wrapper on cache hits); (b) no two-layer disk-only `Zstd-3` wrapper + post-unwrap Layer-1 segment cache; (c) ~2,000 tiny `2 MiB / u16` chunk-scoped dictionaries instead of sorted `u32` dicts per ~1M-row slice; (d) coarse `65,536`-row zones without `SumV2` metadata stats; (e) `BulkIngest` rejecting `sort_keys` with `422` (preventing stamped Iceberg `SortOrder` and sorted-order query exploits); and (f) `39,503 LOC` of `oracle/vortex_engine/` workarounds compensating for bad physical layout.

---

## 1. Targets & Non-Negotiable Rules

### Hard Acceptance Contract (100M ClickBench, `tuned = no`, `43/43 --verify`, 16t / 32 GiB 9950X, 100% Durable & Tenant-Isolated)

| Metric | `E2-Rev4` Baseline (9950X) | Local ClickHouse `26.12` (9950X) | Intermediate Stop/Go Gate (9950X) | Final Acceptance Target (9950X, ≤10% of `pgrust`) | Projected `c6a.4xlarge` (`×2.16` Sum / `×1.84` Geo) |
|---|---:|---:|---:|---:|---:|
| **Hot Query Sum** | `6.30 s` | `4.41 s` | **`≤ 2.00 s`** | **`≤ 1.39 s`** | **`≤ 3.00 s`** *(vs `pgrust` `2.73 s`, `elosdb` `3.89 s`, CH `9.51 s`)* |
| **Hot Geomean** | `55.3 ms` | `25.1 ms` | **`≤ 14.0 ms`** | **`≤ 8.7 ms`** | **`≤ 16.0 ms`** *(vs `pgrust` `14.5 ms`, `elosdb` `27.9 ms`, CH `46.2 ms`)* |
| **Total Measured Storage** | `10.73 GiB` | `8.78 GiB` | **`≤ 7.0 GiB`** | **`≤ 7.0 GiB`** (`0 B` dead data) | **`≤ 7.0 GiB`** *(beats CH `8.78 GiB`)* |
| **Durable Sorted Load** | `83.32 s` *(unsorted)* | `180.04 s` | **`≤ 75 s`** | **`≤ 75 s`** | **`< 164 s`** *(beats CH `164 s`)* |
| **Legacy `vortex_engine/` LOC** | `39,503` | — | Replacing behind seam | **`0 LOC` remaining** | Net `~20–30k LOC` smaller |

* **Honest Acceptance vs. Forecast:** `≤ 1.39 s / ≤ 8.7 ms` (`43/43 --verify`) is an **unproven acceptance requirement, not a guaranteed forecast**. Early falsifiers — **`Q19 ≤ 0.5 ms` full-SDK**, **`Q28 ≥ 24×`**, **`Q32–Q34 ≥ 5×`** — are tested as soon as their owning phases land. Missing the intermediate `≤ 2.00 s / ≤ 14.0 ms` gate halts work for a human decision rather than allowing silent threshold drift or query-specific hacks.
* **Multi-Tenant & L1 Parity:** `mise run verify:bifrost` PASS, `mise run benchmark:l1:bifrost-reads` **complete current sweep on Vortex**, `mise run benchmark:l1:bifrost-writes` (complete current sweep on Vortex) PASS with full tenant isolation & `MemoryPool` invariants intact.
* **Scope Boundary:** Agent execution stops after Phase 5 + L1 Closeout. **`E5` (AWS `c6a.4xlarge`) is manual-only by the user — never run AWS steps.**

### Non-Negotiable Engineering & Process Rules
1. **Zero `unsafe` in `wyrd-vortex`**, zero `cfg(target_os)`, zero `#[allow]`/`#[expect]`, complete rustdoc (`# Errors`, `# Panics`). **No Cranelift JIT** (100% safe Rust; hardware SIMD lives strictly in `vortex` behind runtime feature detection with portable scalar/NEON fallbacks).
2. **100% Durable:** Never drop WAL/fsync/atomic Iceberg+Postgres fences (`UNLOGGED` is strictly forbidden).
3. **Zero hacks, zero query-specific shortcuts, zero AGPL code copying:** All algorithms from our leader study are implemented clean-room in idiomatic safe Rust over typed DataFusion expressions/aggregates.
4. **No monoliths** (soft cap `~500–800 LOC` per implementation file; clean module boundaries across `wyrd-vortex`, `vortex`, `datafusion`).
5. **Strict `mise` Discipline:** Every build, test, and benchmark runs through `mise` (`mise run fmt && mise run lints`, `mise run bench:build`, `mise run benchmark:bifrost:clickbench`, `mise run test:vala`, `mise run verify:bifrost`). Never override `CARGO_TARGET_DIR`, never invoke `benchmarks/clickbench/benchmark.sh` directly in local dev, never parse profiles with ad-hoc Python scripts when `capacity profile` is available.
6. **Live Leaderboard Verification:** Always compare every 100M run via `python3 benchmarks/clickbench/leaderboard.py --top 3 --compare <result.json> --local-baseline <local-ch.json>`.
7. **Local Commits Only (When Asked):** Never commit or push without explicit user approval; zero attribution footers ever. Before any push, replace local `file://` DataFusion/Vortex git pins with pushed fork revisions.

---

## 2. Explicit Disposition Ledger: KEEP vs. DROP

| Item | Decision | Concrete Action |
|---|---|---|
| **DataFusion (`wyrd-vortex-ws/datafusion`)** | **KEEP** | Keep SQL parser, logical optimizer (including `E4a` `FoldSumConstant` + `EliminateGroupByConstant` at `95ef4d645`), `ExecutionPlan` host (`fuse_vortex_plans` seam), distributed coordinator/follower, and general fallback (joins, windows, `List` ops, unshredded `Variant`, Scribe live tail). |
| **Vortex (`GitHub/vortex`)** | **KEEP & EXTEND (`WYRD_2026_12_0`)** | Keep `WYRD_2026_11_0` frozen for backward reads; preserve `Struct`, `List`, `Map`, `WyrdVariant` adaptive shredding, `WyrdBloom`, Iceberg field-ID adaptation, and tenant file seals. Add two-layer disk-only Zstd-3, sorted `u32` `DictLayout` per ~1M-row slice, aligned `8,192`-row granules in `65,536`-row segments, `SumV2` stats, and prepared `1,024`-tile reader. |
| **`E1.5` Atomic Bulk Load (`bulk/`) & `RangeCache` 32-shard LRU** | **KEEP & EXTEND** | Extend `BulkIngest` with `sort_keys` + stamped Iceberg `SortOrder` (amend `architecture/bifrost-design.md:209-217`); evolve `RangeCache` into the single tenant-isolated `ImmutableFileCache` owner. |
| **`E2-Rev4` uncommitted engine/Vortex edits** | **FROZEN REFERENCE ONLY** | Archived in `results/E2-Rev/` and `ledger.jsonl`; do not maintain as a second production engine. Keep `benchmarks/clickbench/leaderboard.py`, `mise.toml`, `AGENTS.md`, `benchmarks/AGENTS.md`, `clickbench.rs`. |
| **`E4a` paused edits** | **PARTIAL KEEP** | Keep `datafusion@95ef4d645` (`FoldSumConstant`, `EliminateGroupByConstant`) and `1,024`-value scratch ownership; drop `E4a`'s `OnPair` `LIKE` / `octet_length` workarounds. |
| **`E4b` & `revision-plan.md`** | **DROP / SUPERSEDE** | Superseded by Phases 1–5 below. |
| **Legacy `oracle/vortex_engine/` (`39,503 LOC`)** | **INCREMENTAL REPLACE → DELETE** | Replace behind `VortexAggregateExec` / `fuse_vortex_plans`; delete each superseded module once its replacement passes `43/43 --verify` + budgets; **hard Phase 5 gate: `0 LOC` of legacy `vortex_engine/` remains**. |

---

## 3. Architecture & 5-Phase Implementation Plan

> **Current Gate Status (Pre-Phase 3):** Initial Phase 1 & Phase 2 code landed in the working tree, but independent read-only Codex Sol audit returned **`FIX_REQUIRED`** (3 `P0` blockers, 9 `P1` shortcuts, 2 `P2` gaps). **All 14 items in [specs/phase1-2-remediation.md](specs/phase1-2-remediation.md) MUST be closed and verified through Phase 1–2 hard gates before Phase 3 begins.**

### Phase 1: Unified Tenant Cache Owner & Warm Dispatch Floor Elimination

Eliminates the warm dispatch floor and establishes the single `DataTenantId`-keyed, `MemoryPool`-bounded immutable-file cache owner (including the post-Zstd-unwrap Layer-1 segment cache required by Phase 2).

1. **New `crates/vala/vala-bifrost-redux/src/storage/file_cache.rs` (`ImmutableFileCache`):**
   - **Maintainer-Approved Architectural Override (Unified Single-Budget Cache):** Replaces the earlier 5-namespace static percentage (`60/22/8/5/5`) 32-shard `ShardedLru` split with **one unified CLOCK + `RwLock` cache** governed by **one shared byte budget** (`managed_memory_bytes / 2` in `storage/mod.rs`, `~15.5 GiB` on 32 GiB and `~31 GiB` on 64 GiB, 100% bounded by `MemoryPool`) with **zero per-shard byte walls** so `68 MiB` flat dictionaries, `30 MiB` prepared indexes, and `100 KiB` unwrapped segments share the full ceiling seamlessly. Every key remains strictly scoped by `(DataTenantId, ObjectIdentity, ...)` across all five entry classes (`UnwrappedSegment`, `PreparedFileIndex`, `FlatDict`, `DictEvalEntry`, `ConditionEntry`), and `FlatDict` caches pre-validated zero-copy `VarBinArray` views per nullability so warm hits return an `Arc` clone with zero `VortexSession::empty()`, zero `simdutf8`, and zero monotonic-offset re-validation.
   - **Memory & Concurrency Rules:** Reserve via `MemoryPool::try_grow` **before** allocation (never infallible `grow`); single-flight coalescing on concurrent misses; borrower-held reservations across CLOCK eviction; `evict_bytes(target)` reclamation; fallback to uncached execution on refusal.
2. **Eliminate Warm Dispatch Floor (`oracle/mod.rs`, `oracle/planner.rs`, `catalog/bifrost_catalog.rs`, `wyrd-server/src/query/service.rs`):**
   - Cache the **already-fused** physical plan inside `PhysicalPlanTemplate` (`oracle/planner.rs:218-232`) and rebind `VortexSource` in-memory via `clone_with_fresh_metrics` — eliminating `datafusion_proto` protobuf deserialization (`oracle/mod.rs:3881-3886`) and redundant `fuse_vortex_plans` (`oracle/mod.rs:3023`) on cache hits.
   - Acquire an authoritative source snapshot per statement: pinned published cut plus existing guarded Scribe captures and publication-revision validation. Use direct in-process capture for verified local participants regardless of TLS, no retained ID/timer for empty captures, and existing authenticated frozen-roster capture for remote participants. Remove cached empty-route/epoch proofs and unsafe pending-count emptiness shortcuts. Preserve cut repinning, participant fences, explicit degraded results and error/deadline behavior. See revision 2 of remediation item 11 for the selected contract; no new write barrier or stale-read policy is introduced.
   - Resolve `TenantTableBinding` once per attempt (3× → 1×), compute `scoped_permission_digest` once (2× → 1×), gate `QueryProfile::new()` on profiling enabled, bypass `laned_batches` on single-batch/metadata-only plans, and use a lock-free `Arc::ptr_eq` `StreamAuthority` fast path in `wyrd-server/src/query/service.rs:237-270`.
- **Phase 1 Hard Gate:** `Q00`/`Q06` `≤ 0.6 ms` full-SDK on the declared single-node ClickBench topology; the same local capture path is used with TLS. Two-tenant cache isolation, `pool.reserved() == 0` OOM, cancellation-aware concurrent single-flight, and local/TLS/distributed source-snapshot correctness tests PASS. Remote Scribe capture retains its existing RPC/freshness contract; the local latency gate does not assert a bound across arbitrary network hops. All other phase and final acceptance targets remain unchanged.

---

### Phase 2: Vortex `WYRD_2026_12_0` Two-Layer Storage & Sorted `BulkIngest`

Delivers `≤ 7.0 GiB` disk, `≤ 75 s` durable sorted load, aligned `8,192`-row granules, `SumV2` stats, and stamped Iceberg `SortOrder`.

1. **Contract Amendment & Sorted `BulkIngest` (`architecture/bifrost-design.md`, `bulk/writer.rs`, `bulk/sealer.rs`, `bulk/cluster_sort.rs`):**
   - Amend `bifrost-design.md` to allow `BulkIngest` to honor declared `sort_keys` and stamp Iceberg `SortOrder` on independently sorted immutable Vortex parts whose key ranges may overlap (Forge consolidation is independent maintenance), removing the `422` rejection, fixing the custom `time_column` policy bug, and registering immutable edition `WYRD_2026_12_0`.
   - **Verified Monotonic & Single-Wraparound Streaming (`O(N)` verify-only, zero `/tmp` spill):** Verifies full cluster-key order on every incoming batch (`PrimitiveSortColumn` zero-alloc scan + boundary `RowConverter`), streams monotonic runs directly into concurrent `BifrostVortexWriter` sealers rolling into balanced parts (`~8–16` parts on 100M rows), and splits `SingleWraparound` batches cleanly across part boundaries with zero sort and zero EOF rewrite.
   - **In-Memory Sorted Parts for Unsorted Streams (zero `/tmp` spill):** Buffers genuinely unsorted batches up to a `MemoryPool`-scaled chunk budget, sorts each admitted chunk in memory via `sort_batch_reserved` on `effective_cpu`-scaled concurrent workers, and writes each chunk directly as an independently sorted immutable Vortex part.
   - Declare ClickHouse's primary key `(CounterID, EventDate, UserID, EventTime, WatchID)` in ClickBench default (`tuned = no`) mode.
2. **Vortex Fork (`WYRD_2026_12_0`, keeping `WYRD_2026_11_0` backward read):**
   - **Sorted `u32` `DictLayout` per ~1M-row slice** (`vortex-layout/src/layouts/dict/{writer,mod}.rs`, `vortex-file/src/strategy.rs`): strings only (bulk & Forge; Scribe streaming unchanged); widen `DictLayoutConstraints::max_len: u16 → u32`; admit on exact NDV/row ratio (`<= 0.65`, never on high-NDV ints); sort values lexicographically on slice close (`is_sorted: bool`); compress `Dict.values` via **front-coding (every 32) + optional OnPair + Zstd-3**; keep `Dict.codes` as **FastLanes bitpacked `u32`**.
   - **Two-Layer Disk-Only `Zstd-3` Wrapper:** Pooled Zstd-3 contexts (`≥20%` win gate) + `with_compact()` / `Pco` on high-entropy numerics (`≥10%` win gate), unwrapping once into Phase 1's Layer-1 segment cache so hot scans never touch Zstd.
   - **Aligned `8,192`-Row Storage Granules Inside `65,536`-Row Segments:** `with_data_block_target_bytes(None)` (`strategy.rs:189`) with fixed `65,536`-row (8-granule) aligned segments across all primitive/string/dict columns (parent-row aligned for `List`/`Map`).
   - **Extended Granule & File Stats:** Enable `vortex.sum_v2` (`i128` sum), `min`, `max`, `null_count`, `nan_count`, `exact` flag, and per-granule dict code `[min_code, max_code]` in `ZonedStrategy` and `file_stats.rs`.
   - **Full Bifrost Types Preserved:** `Struct`, `List`, `Map`, `WyrdVariant` adaptive shredding, selective `WyrdBloom` (`UserID`/`URLHash`/`RefererHash`), Iceberg field-ID adaptation.
**Bulk crash recovery.** The maintainer selected Iceberg-style delayed orphan
cleanup with a bounded bulk-write lifetime. The
[cleanup amendment](specs/phase1-2-bulk-orphan-cleanup.md) specifies the draft
publication, maintenance and rollout contract for the precommit crash gate.

- **Phase 2 Hard Gate:** 100M durable ClickBench load: **Total measured storage `≤ 7.0 GiB`** (including metadata; `0 B` dead data-object bytes), **Load `≤ 75 s`**, `WYRD_2026_11_0` backward read + `Struct`/`List`/`Map`/`WyrdVariant`/`WyrdBloom` + `pg_bifrost_bulk_load_journeys` (sorted, custom `time_column`, crash-before-commit orphan GC) PASS.

---

### Phase 3: Prepared `1,024`-Tile Reader & Safe-Rust Fused Granule Engine

> **Full Contract & 43-Query Acceptance Allocation:** [specs/phase3-prepared-reader-and-fused-engine.md](specs/phase3-prepared-reader-and-fused-engine.md) (mandatory — read in full before implementing).

Builds the clean `~9–11k LOC` safe-Rust fused engine in `crates/vala/vala-bifrost-redux/src/oracle/fused/` behind the existing `fuse_vortex_plans` seam (keeping DataFusion fallback intact).

1. **Vortex Prepared Reader (`vortex-file/src/prepared.rs`, `encodings/fastlanes/src/chunk_unpack.rs`):**
   - Resolve wrappers & encoding dispatch **once during preparation** (retaining borrowed typed descriptors + reservation over cached Layer-1 segment `ArrayRef`s — no custom parallel I/O stack).
   - Expose `decode_tile_into<T>(&PreparedSegment, tile_idx: usize, out: &mut [T; 1024])` reusing `chunk_unpack.rs:62`'s zero-alloc `1,024`-value FastLanes scratch (preserving logical and ancestor validity). Storage/pruning/cancellation boundary remains `8,192` rows (8 tiles).
2. **Morsel Workers & Sorted-Order Query Exploits (`oracle/fused/`):**
   - Bounded compute workers with explicit inter-granule cancellation (never unabortable `spawn_blocking`).
   - **4 Sorted-Order Exploits (using stamped Iceberg `SortOrder`):** (a) per-part `[min_key, max_key]` bound pruning across independently sorted parts, (b) **in-register sorted RLE collapse** on consecutive identical leading keys (`Q04`, `Q08`, `Q09`, `Q15`, `Q16`, `Q18`, `Q32`), (c) **sub-granule binary search** to `[lo, hi)` on boundary granules (`Q36–Q42`), (d) **bound-aware `ZoneWalk` early-stop** across per-part bounds for `ORDER BY ... LIMIT K` (`Q24`, `Q26`).
3. **Clean-Room Safe-Rust Execution Algorithms (`oracle/fused/`):**
   - **`code.front_light` (`Q33`, `Q34`, `Q12`, `Q14`):** Dense `u32` counter per local dict code → emit 1 compact record per touched code `(value_hash, count, locator)` → merge across parts by value hash with exact byte-equality collision check → materialize strings only for final `LIMIT K`.
   - **`countwalk` + `HAVING`-Deferred `MIN(str)` (`Q28`, `Q27`):** Count source dict codes first → fold weighted `REGEXP_REPLACE` domain / `offsets[code+1] - offsets[code]` length once per live dict code → apply `HAVING` floor BEFORE rendering/comparing `MIN(Referer)`.
   - **Costed Exact Two-Pass Scalar-Key Candidate Admission (`Q32`, `Q18`):** Pass 1 scans one scalar key (`WatchID` or `ClientIP`), collapses runs, builds an exact tie-safe, nullable-safe candidate superset; Pass 2 runs composite agg only on admitted rows (adaptive T1 / 2-level L2 radix fallback when unprofitable).
   - **Deduplicated `(group, distinct_val)` Pairs with Aggregate Riders (`Q09`, `Q08`, `Q13`):** Combines `SUM`/`COUNT`/`AVG` rider state during pair dedup.
   - **Sorted-Dict O(1) Top-K (`Q25`), 2-Phase Late-Materialization Top-K (`Q23–Q26`), and 1-Granule Unordered `LIMIT` (`Q17`).**
- **Phase 3 Hard Gate:** `43/43 --verify` PASS; zero per-tile heap allocs; falsifiers verified (`Q28 ≥ 24×`, `Q32–Q34 ≥ 5×`, `Q09`); forced hash-collision & two-pass tie/nullability tests PASS.

---

### Phase 4: `dict_filter_cache`, `condition_cache`, & SQL-Safe `SumV2` Metadata Answers

> **Full Contract, 4-Stage Cascade & SQL-Safe `SumV2` Proof Matrix:** [specs/phase4-caches-and-sql-safe-sumv2.md](specs/phase4-caches-and-sql-safe-sumv2.md) (mandatory — read in full before implementing).

1. **Separated `dict_filter_cache` & `condition_cache` (`oracle/fused/scan.rs`):**
   - `dict_filter_cache`: single-flight per-dict `BitVec` (sorted-code intervals, contiguous SIMD `memchr::memmem`, or per-entry eval; infallible expressions only).
   - `condition_cache`: consulted **before** Bloom/granule decode; returns `part_total()` for filtered `COUNT(*)` (`Q01`, `Q20`) and granule `None`/`All`/`Mixed` for `Q19`, `Q21–Q23`, `Q36–Q42`; populates `None` on Bloom misses.
2. **Strict SQL-Safe `SumV2` Metadata Eligibility (`vortex/evidence.rs`, `oracle/fused/plan.rs`):**
   - Eligible **for integer columns ONLY** when: (a) `is_overflow == false`, (b) every contributing granule is `All` with zero deletes, (c) `i128` sum fits DataFusion's return type (`Int64`/`UInt64`), and (d) ancestor validity is exact.
   - Any overflowed/partial granule falls back to scanning that granule with DataFusion's wrapping accumulation.
   - **Float and Decimal `SUM` are NEVER answered from metadata** (Vortex `SumV2` skips NaNs and FP summation order differs from DataFusion).
- **Phase 4 Hard Gate:** Exact DataFusion parity tests on `i64` overflow, negative wrap, all-null, NaN floats, deleted rows, and nullable struct ancestors; `Q19 ≤ 0.5 ms`, `Q02/Q03/Q29 ≤ 1.0 ms`, `Q20–Q23 ≤ 5–10 ms`.

---

### Phase 5: Gates, Legacy `vortex_engine` Deletion & Multi-Tenant Closeout

> **Full 25-File Retirement Map & Closeout Checklist:** [specs/phase5-vortex-engine-retirement-map.md](specs/phase5-vortex-engine-retirement-map.md) (mandatory — `0 LOC` of legacy `oracle/vortex_engine/` remaining at exit).

1. **Delete All Legacy `vortex_engine/` Modules (`-39,503 LOC`):** Remove `crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/**` completely once `oracle/fused/` passes `43/43 --verify` and performance gates (net `~20–30k LOC` smaller).
2. **Quiet-Host 100M `dist` Evaluation:** Run back-to-back `mise run benchmark:bifrost:clickbench -- --runs 3 --verify --allow-dirty` + `leaderboard.py --compare ... --local-baseline ...`; verify intermediate (`≤ 2.00 s / ≤ 14.0 ms`) and evaluate final (`≤ 1.39 s / ≤ 8.7 ms`) gates; record in `experiment-log.md`, `results/ledger.jsonl`, and `results/Structural/`.
3. **Full Bifrost & L1 Closeout:** `mise run verify:bifrost`, `mise run benchmark:l1:bifrost-reads` (complete current sweep on Vortex), `mise run benchmark:l1:bifrost-writes` (complete current sweep on Vortex). Verify physical read/write format on the final candidate. Stop before `E5` (AWS `c6a.4xlarge` manual-only by user).

---

## 4. Mandatory 6-Gate Protocol (Every Phase)

1. **Gate 1:** `mise run fmt && mise run lints` + `mise run test:vala` + targeted `cargo nextest` unit/parity/OOM (`pool.reserved() == 0`) / tenant-isolation tests.
2. **Gate 2a:** `mise run benchmark:bifrost:clickbench -- --files 1 --runs 2 --verify --allow-dirty` (`43/43` DataFusion parity).
3. **Gate 2b:** `mise run benchmark:bifrost:clickbench -- --files 5 --reuse-state ... --runs 1 --profile cpu --allow-dirty` across **ALL 43 queries**, inspected via `target/profiling/dist/capacity profile`.
4. **Gate 3:** Independent Codex review (`gpt-6.1-sol`) with Gate 1 + Gate 2a + Gate 2b attached before any `dist` milestone run.
5. **Gate 4:** `mise run bench:build` + quiet-host 100M `dist` `mise run benchmark:bifrost:clickbench -- --runs 3 --verify --allow-dirty` + `python3 benchmarks/clickbench/leaderboard.py --top 3 --compare <result.json> --local-baseline <local-ch.json>`.
6. **Gate 5:** `mise run verify:bifrost` + L1 Closeout (`benchmark:l1:bifrost-reads` 7/7 + `benchmark:l1:bifrost-writes` 50-tenant) at Phase 5.
