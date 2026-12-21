> **STATUS: SUPERSEDED** by [../plan.md](../plan.md) (preserved intact for paper provenance and historical record).

# Wyrd Bifrost Orthogonal OLAP Engine — Finalized Implementation & Experimentation Plan

> **Status: APPROVED & LOCKED (Decisions A1–A4 finalized).**
> **Design Philosophy:** ClickBench is only the measurement output — never the design target. We are building a **high-throughput, large-volume, general-purpose OLAP engine** where correctness is **structural (by construction / orthogonal decomposition)**, never patched with fragile runtime guards or query-specific shapes.
> **Experiment Log:** [experiment_log.md](file:///home/thorrester/.gemini/antigravity-cli/brain/02087dc6-977e-4909-b48d-65f5bde515ec/experiment_log.md) holds the Wave 1–17 history, current state checkpoint, and all measured results.

---

## 1. Starting Point & Targets

- **Current Confirmed Record (Wave 17, `wyrd-vortex@1970dd9b9e`, `vortex@01d730951`, `datafusion@0426ac5bb`):**
  - ClickBench 100M Best-Hot: **`12.87 s`** (Cold `17.81 s`, Geomean `75.9 ms`, 43/43 strict `--verify` PASS)
  - Active 100M State: `/home/thorrester/Documents/GitHub/.dev-data/clickbench-state-100-v2` (`10.95 GiB`, 6 files)
  - L1 `benchmark:l1:bifrost-reads`: **7/7 sweep over Parquet** (must hold at every milestone)
- **Targets (16-vCPU / 32-GiB Ryzen 9 9950X, 100M unsorted `tuned = no`, 43/43 strict `--verify`):**
  - Milestone 1: **`< 10.0 s`** *(beat ClickHouse `9.55 s` — DONE)*
  - Milestone 2: **`<= 7.0 s`** *(DONE — `5.96 s` achieved at `f10cdcfbe`)*
  - Milestone 3 (Phase 2 Pure-Engine): **`< 4.5 s`** *(beat CedarDB/Umbra `5.31 s`)*
  - **Official North Star (Phase 3 Unsorted):** **`2.0–2.5 s`** *(fastest single-node DB)*
- **Non-Negotiable Engineering Rules:**
  - Zero `unsafe` in `wyrd-vortex` (`unsafe_code = "deny"`), zero `cfg(target_os)` gating, rustdoc on every new/changed item.
  - Zero query-specific enums, zero `allowed_in_prod` allowlists, zero fragile runtime "correctness guards" (correctness by type/structure).
  - Clean, well-structured, understandable modules across `wyrd-vortex`, `datafusion`, and `vortex` (soft cap ~500–800 lines per implementation file; no monoliths or god objects).
  - Both single-node and distributed Oracle deployments benefit equally (`Final` + `Partial` modes, zero wire/proto breaks) and `CORE_2026_08_3` Vortex format compatibility.
  - Never set global `CARGO_TARGET_DIR`, never run `cargo test --release`, build `dist` only via `mise run benchmark:bifrost:clickbench`, quiet host before every measured run, commit locally per repo (no attribution footers, never push without user approval).

### Mandatory Implementation & Review Rules (Every Implementor & Reviewer Must Follow)
1. **No monoliths:** All code must be modular, well-structured, and maintainable (soft cap ~500–800 lines per implementation file; clean module boundaries across `wyrd-vortex`, `datafusion`, and `vortex`).
2. **Reusable zero-cost abstractions:** Follow Rust best practices for zero-cost abstractions, generic composition, and reusability — never duplicate logic across key/value/column shapes.
3. **Research when in doubt:** Whenever uncertain about an architectural trade-off, alternative design, or lingering bottleneck, spawn a **Gemini Neon researcher** (`research` subagent, `Model: inherit`) to deep-dive into the code, profiles, and alternatives before implementing.
4. **Zero runtime guards:** Guards are a code smell for bad architecture. Reference predecessors (ClickHouse, CedarDB/Umbra, DuckDB) do not rely on fragile runtime guards, and neither should we — enforce invariants structurally by type and architecture.
5. **Mandatory Codex review + profiled mini-benchmark before official `dist` runs:** Every implementation must pass an independent **Codex review** (`gpt-6.1-sol`, medium reasoning) for correctness and potential bottlenecks AND be confirmed active via both an unprofiled (`--verify`) and profiled (`--profile cpu`) 1-file mini-benchmark run before running an official 100M `dist` benchmark.
6. **Log every hypothesis & result:** Record every hypothesis, measured result, root cause, and lesson learned in [experiment_log.md](file:///home/thorrester/.gemini/antigravity-cli/brain/02087dc6-977e-4909-b48d-65f5bde515ec/experiment_log.md) so we maintain a running record of state and learnings to review and build on.
7. **Consult predecessor DBs for inspiration:** Regularly consult and compare against reference OLAP engines (**ClickHouse, CedarDB/Umbra, DuckDB**) when designing optimizations or investigating why a query family is slower than expected.
8. **Gemini Neon review before discarding a tested implementation:** Before officially discarding or reverting a tested optimization that underperformed, have a **Gemini Neon reviewer/researcher** inspect the implementation for correctness/wiring bugs first so we never throw away a sound idea due to a subtle implementation bug.

---

## 2. Evidence vs. Hypotheses

| Item | Evidence Level | Ground Truth |
|---|---|---|
| Wave 17 `12.87 s`; `VortexScanBatch::Vortex` 100% active; `Q33` Phase 1 spends `38.4% memcpy` + `29.7% push_count_bytes`; `Q22` spends `9.6%` in `ZSTD_decompressSequences_bmi2` | **MEASURED** | Wave 17 `summary.md` & `samply` profiles (`target/benchmarks/clickbench/20261205t194528071z/`). |
| `vortex_agg.rs` is **18,412 lines** of combinatorial `KeyShape × AggMode × ScatterLayout` sprawl (7 bespoke hash tables, hardcoded `TimestampSecondsMinute`, `allowed_in_prod` allowlist) | **CODE-VERIFIED** | Direct inspection of `crates/vala/vala-bifrost-redux/src/oracle/vortex_agg.rs`. |
| `run_phase1` spawns **32 tasks** (16 producers + 16 workers) over one MPMC `async_channel`, bouncing batches across cores and breaking `DictValuesCache` & sort-order RLE | **CODE-VERIFIED** | `vortex_agg.rs` `run_phase1`. Exact ms win is a **hypothesis** until profiled. |
| `FixedPhase1Shard::Scattered` writes to **`1,024` simultaneous `Vec`s** (`16 × 32 × 2`) vs Linux x86_64/arm64 64-entry L1D-TLB, and Phase 2 allocates `8.4 MiB × 16 = 134 MiB > 64 MiB` L3 | **CODE-VERIFIED** | `FIXED_SUB_BUCKETS = 32`, 16 partitions, `32 B/row`. Exact ms win is a **hypothesis**. |
| `onpair-0.4.1` `Parser::train_rows` + `Parser::parse_rows` is public and **greedy-deterministic per row** | **CODE-VERIFIED** | Verified in `onpair-0.4.1/src/encoding/parser.rs`. Exact ms win is a **hypothesis**. |
| `LONG_TEXT_MIN_VALUE_BYTES = 64` pushes non-dict 65–90 B strings (`Title`/`URL`) to Zstd | **CODE-VERIFIED** | `crates/vala/vala-bifrost-redux/src/vortex/mod.rs:123`. Exact ms win is a **hypothesis**. |
| `vortex-datafusion` already provides `row_index()` and `VortexAccessPlan::with_selection(IncludeByIndex)` | **CODE-VERIFIED** | `vortex-datafusion/src/row_index.rs:19` & `persistent/access_plan.rs:46`. |

---

## 3. Clean Orthogonal Engine Architecture (`oracle/vortex_engine/`)

Replace the 18,412-line monolithic `crates/vala/vala-bifrost-redux/src/oracle/vortex_agg.rs` with **~4–5K lines** of modular, 100% safe Rust under `crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/` (soft cap ~500–800 lines per module, struct-centered per `AGENTS.md`):

```text
crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/
├── mod.rs             # Public entry: fuse_vortex_plans(plan) (local + follower), VortexAggregateExec
├── planner.rs         # Generic physical matcher: Scan + optional Projection -> Aggregate (Final | Partial)
│                      # (+ TopK / Limit); handles both SingleDistinctToGroupBy & mixed is_distinct()
├── morsel.rs          # Work-stealing contiguous-morsel scheduler (16 workers, per-worker local deques
│                      # of contiguous sub-ranges; steals on drain to eliminate sorted-filter skew)
├── vector.rs          # Unified VortexColumn abstraction over VortexScanBatch::Vortex:
│                      # Primitive | Dict { codes, values, dict_id } | Constant | ArrowFallback
│                      # Common-refinement Chunked/Slice peeling ONCE via (offset, len) windows (no re-slice)
├── dict_eval.rs       # Generic Dict-Lifted Expression Evaluator:
│                      # Evaluates ANY non-volatile PhysicalExpr once on Dict.values() + Vortex native kernels;
│                      # safe fallback on unreferenced-entry Err & sparse post-filter batches;
│                      # exact null-code mapping for COALESCE/IS NULL; L1 code_counts (capped at D <= 32,768)
├── key_layout.rs      # 7 orthogonal width-driven physical key layouts + KeyEncoder:
│                      # Empty | FixedU32 | FixedU64 | FixedU128 | GermanStr | FixedPlusStr | RowBytes
├── german_str.rs      # 16-byte GermanStringRef (len: u32, prefix4: [u8; 4], payload: u64)
│                      # Zero-copy over Arc<VarBinViewArray>, shared-dict OnPairCompressedView, or bump arena
├── agg_state.rs       # Orthogonal composable accumulators (Count, Sum, Avg, Min, Max, MinBytes, MaxBytes)
│                      # with BOTH emit_final() AND emit_partial() (for distributed followers!)
│                      # + SoA native-width TypedScatterCol (Vec<i16>/i32/i64/f64/GermanStr + lazy nulls)
├── radix_agg.rs       # Core 2-level cache-aware radix coordinator (16 -> adaptive 64/32 L2-resident):
│                      # 1-hop FlatTagTable<Slot>, 1-register RLE, adaptive L2 pre-agg -> 16-way L1 scatter
│                      # -> stream-freed 64/32-way L2-resident probe
├── count_distinct.rs  # Unified CountDistinct<K> (i64, i32, GermanStr): 1-register RLE + radix dedup
│                      # (isolated from non-distinct SUM/COUNT/AVG streams on mixed queries like Q08)
├── top_k.rs           # Streaming Top-K heap + output batch emission (Final & Partial schemas)
├── unordered_limit.rs # Morsel-0 semi-join pilot + Arc<LockedKeys> broadcast (exact counts; skips HAVING/Sort)
└── late_mat.rs        # Generic VortexTakeExec + 2-stage row_idx late materialization for wide Top-K
```

### Key Structural Invariants (Zero Fragile Guards)

1. **Single-Boundary Common-Refinement Peeling (`vector.rs`):** Peel outer and per-column `vortex.chunked` and `vortex.slice` **once** at batch ingestion by computing the common refinement of chunk boundaries across all projected columns and slicing via `(offset, len)` windows (never calling `VortexArray::slice()`, which re-wraps in `SliceArray`). Unwrap `vortex.shared` on `Dict.values` so `dict_id` keys on underlying buffer identity.
2. **Distributed + Single-Node Parity (`mod.rs`, `agg_state.rs`, `follower.rs`, `exec.rs`):** `VortexAggregateExec` supports `output_mode: Final | Partial`. Single-node coordinator plans fuse `Final`; distributed follower pods fuse `AggregateMode::Partial` inside `follower.rs::PhysicalPlanFollower::decode`, emitting DataFusion's standard intermediate accumulator state arrays with **zero wire/proto changes**. Wire `OracleQueryScanStats::visit` (`oracle/exec.rs:456`) for both `VortexAggregateExec` and `VortexTakeExec`.
3. **SoA Native-Width Scatter (`agg_state.rs`):** Phase 1 scatters `keys: Vec<K>` (no redundant 8 B hash — recomputed in ~3 cycles), optional `run_len: Vec<u16>`, and deduplicated native-width `TypedScatterCol` (`Vec<i16>`, `Vec<i32>`, `Vec<i64>`, `Vec<f64>`, `Vec<GermanStr>` with lazy `Option<NullBufferBuilder>`). `COUNT(*)` scatters `0 B/row`. Every narrow-width query automatically gets minimal DRAM traffic without shape-specific packed structs or fallback guards.
4. **Generic Dict-Lifted Expressions (`dict_eval.rs`):** For any non-volatile (`!is_volatile`) single-column `Arc<dyn PhysicalExpr>` over a `Dict` column:
   - Prefer native Vortex `ScalarFn` kernel when available (`ByteLength` directly on `Shared(OnPair)` with zero decompression), otherwise evaluate DataFusion's own `expr.evaluate()` once per unique dict (cached by `(dict_id, expr_id)` on each worker).
   - **SQL Soundness by Construction:** (a) If full-dict `evaluate()` returns `Err`, fall back to unique active codes (never fail on a filtered-out dict entry); (b) gate full-dict eval on sparsity (`batch_len` vs `values.len()`); (c) map null codes directly to the 1-row `NULL` evaluation result so `COALESCE`/`IS NULL` stay exact; (d) cap dense L1 `code_counts` at `values.len() <= 32_768`.
5. **Orthogonal Key Layouts × Composable Accumulators (`key_layout.rs`, `german_str.rs`, `agg_state.rs`, `count_distinct.rs`):**
   - Key layout chosen strictly by total key byte width (`Empty`, `FixedU32`, `FixedU64`, `FixedU128`, `GermanStr`, `FixedPlusStr`, `RowBytes` fallback).
   - `FixedPlusStr` normalizes column order with output permutation, separates `str IS NULL` (`GermanStr::NULL`) from `str == ""` structurally, and lazily allocates the empty-varlen table only when `""` is observed.
   - `CountDistinct<K>` uses the exact same `KeyLayout` + 1-register consecutive-run dedup + radix scatter across `i64`, `i32`, and `GermanStr` (excluding `NULL`, including `""`), and keeps its pair-dedup stream strictly isolated from co-occurring `SUM`/`COUNT`/`AVG` accumulators.
6. **Work-Stealing Pinned Morsels & Adaptive `16 → 64/32` L2-Resident Radix (`morsel.rs`, `radix_agg.rs`):**
   - 16 workers total (no 32-task MPMC channel): each worker owns a local deque of contiguous sub-ranges from its `file_group` (100% cache/dict/RLE locality when balanced) and **work-steals** contiguous sub-ranges when drained (saturating all 16 cores under sorted-column filter skew).
   - Phase 1: 1 L2-resident `FlatTagTable` (`<= 16,384` entries) + 1-register RLE; on overflow, scatter into **`16` L1/TLB-resident partition streams**.
   - Phase 2: per partition `p ∈ 0..16`, probe directly if `<= 32K` rows, else split into **adaptive `64` (`<= 2` scatter cols) or `32` (`> 2` scatter cols) L2-resident sub-buckets** (`~1.0 MiB` table per core, matching Linux x86_64/arm64 64-entry L1D-TLB sweet spot) while **stream-freeing** Phase 1 worker chunks to avoid 2× peak RAM.
7. **Memory Accounting (`MemoryReservation`):** All worker tables, scatter columns, `SharedBorrowedDicts`, and Phase 2 tables charge `TaskContext::memory_pool()` at `1 MiB` sync granularity, returning clean `ResourcesExhausted` on OOM with `pool.reserved() == 0` on drop.

---

## 4. Wave-by-Wave Buildout & Cutover Plan (Locked Decisions A1–A4)

### Pre-Wave Cleanup (DONE — Locked: A2)
- Reverted uncommitted Wave 18 `vortex_agg.rs` WIP (`+2.6K` lines) back to clean `HEAD` (`1970dd9b9e`), keeping `datafusion@0426ac5bb` pinned. Keep existing `vortex_agg.rs` intact until Wave B beats Wave 17 (`12.87 s`) across all 43 queries, then delete `vortex_agg.rs`.

### Wave A — Core Orthogonal Engine (Local + Distributed `Partial`) + Work-Stealing Morsels + Adaptive `16 → 64/32` Radix
- **Target Hypothesis:** `~6.5–7.5 s` (breaks `< 10.0 s` Milestone 1).
- **Scope:**
  1. Build `oracle/vortex_engine/{mod,planner,morsel,vector,key_layout,german_str,agg_state,radix_agg,count_distinct,top_k,unordered_limit}.rs` with both `Final` (single-node) and `Partial` (distributed follower) output modes.
  2. Wire `oracle/mod.rs` (local), `oracle/follower.rs` (distributed follower `Partial`), and `oracle/exec.rs:456` (`OracleQueryScanStats`).
- **Verification:** Full Gates 1–5 (including distributed `Partial` parity unit tests, Gate 2b `--profile cpu` wiring check, Gate 4b 100M `samply` slicing, `verify:bifrost`, and 7/7 L1 Parquet sweep).

### Wave B — Generic Dict-Lifted Expression & Native Kernel Evaluation + Delete `vortex_agg.rs`
- **Target Hypothesis:** `~5.0–5.8 s` (breaks `<= 7.0 s` Milestone 2).
- **Scope:**
  1. Build `oracle/vortex_engine/dict_eval.rs` (generic non-volatile `PhysicalExpr` lifting over `Dict.values()`, native Vortex `ByteLength` zero-decompression fast path, same-dict co-pre-aggregation, sparse/error/null-code soundness).
  2. Verify `vortex_engine` beats Wave 17 (`12.87 s`) across all 43 queries and **delete `vortex_agg.rs` completely**.
- **Verification:** Gates 1–4b + per-query `samply` slicing.

### Wave C — Per-Job Shared `OnPair` Symbol Table + Compressed-Domain `GROUP BY` + `512 B` Zstd Threshold
- **Target Hypothesis:** `~3.6–4.3 s` (breaks `< 4.5 s` Stretch Goal).
- **Scope:**
  1. `vortex` (`vortex-onpair` + `vortex-btrblocks` `CompressorContext`): add `onpair_compress_with_parser` and thread an optional pre-trained `Arc<onpair::Parser>` cleanly through `CompressorContext` so BtrBlocks keeps full cost-based selection between `Dict(OnPair)` and raw `OnPair` (100% `CORE_2026_08_3` compatible). Update `ORACLE_VORTEX_REVISION` in `oracle/codec.rs`.
  2. `wyrd-vortex/src/vortex/mod.rs`: raise `LONG_TEXT_MIN_VALUE_BYTES` `64 → 512` B; train **one `Arc<onpair::Parser>` per `Utf8` column per Forge compaction job** on the first `~256 KiB` sample (shared across all files emitted by that compaction run).
  3. `oracle/vortex_engine/german_str.rs`: enable compressed-token `GermanStr` over `OnPairCompressedView` for equality/hashing (`GROUP BY`, `COUNT(DISTINCT)`) when `dict_fingerprint` matches across chunks (with automatic minority-dict decode on mixed tables, and decode before any `MIN`/`MAX`/`ORDER BY` string comparison).
  4. Re-compact once into `/home/thorrester/Documents/GitHub/.dev-data/clickbench-state-100-v3` (keeping `v2` & `tuned` intact for A/B); report compaction speed and on-disk size delta.
- **Verification:** Full Gates 1–5 (confirm 7/7 L1 Parquet sweep on new layout).

### Wave D — Generic Two-Stage `row_idx` Late Materialization + Profile-Driven Tail Polish
- **Target Hypothesis:** `~3.4–4.0 s`.
- **Scope:**
  1. Build `oracle/vortex_engine/late_mat.rs`: rewrite `SortExec(fetch=K, DataSourceExec(VortexSource))` (wide projection) → narrow scan `[filter, sort, __file_id, row_index()]` → `TopK` → `VortexTakeExec` (using existing `vortex_datafusion::row_index()` and `VortexAccessPlan::with_selection(IncludeByIndex)`, stripping `file.range` and `predicate` in Stage 2 and sorting `row_idx` ascending per file). Wire `OracleQueryScanStats` in `oracle/exec.rs`. Zero `vortex` fork changes needed.
  2. Slice Wave C `samply` profiles on any remaining query `> 80 ms` and fix measured bottlenecks only.
- **Verification:** Full Gates 1–5, back-to-back quiet-host 100M confirmation (`< 4.5 s`, 43/43 `--verify`), `mise run verify:bifrost`, and `mise run benchmark:l1:bifrost-reads` (7/7 sweep over Parquet).

---

## 5. Mandatory 6-Gate Experimentation & Verification Protocol

1. **Gate 1 — Unit, Parity, Distributed `Partial`, OOM & Clippy:** `cargo test --locked -p vala-bifrost-redux --lib vortex_engine` + `cargo clippy --locked -p vala-bifrost-redux --tests -- -D warnings`. Assert zero-decompression / fast-path invariants and `pool.reserved() == 0` on OOM.
2. **Gate 2a — 1-File Mini-ClickBench `debug` 43/43 `--verify` (~25 s):** Fast end-to-end SQL parity, panic, and memory check on `clickbench-state-1file`.
3. **Gate 2b — 1-File `debug` `--profile cpu` Wiring Proof (~10 s):** Profile target queries on 1-file `debug` and verify new `vortex_engine` symbols appear in top frames **before** spending 12 min on a `dist` LTO build.
4. **Gate 3 — Independent Code Review & Remediation:** Review diff for structural soundness, SQL edge cases, and memory accounting; fix all findings and re-run Gates 1–2.
5. **Gate 4a & 4b — Quiet-Host 100M-Row ClickBench (`dist`, `--verify`) + Immediate `samply` Slicing:** Commit locally first, verify quiet host, run 100M `--verify` (back-to-back on milestone breaks), slice per-query `samply` profiles, and log results + lessons in [experiment_log.md](file:///home/thorrester/.gemini/antigravity-cli/brain/02087dc6-977e-4909-b48d-65f5bde515ec/experiment_log.md).
6. **Gate 5 — Regression & L1 Parquet Sweep:** `mise run verify:bifrost` + `mise run benchmark:l1:bifrost-reads` (7/7 over Parquet).


---

## 6. Phase 1 Completion & Approved Phase 2 Deep Optimization Plan (Waves F–H)

### Phase 1 Status (Waves A–D Complete; Wave E Tail Polish Finishing)
- **Completed:** Modular `oracle/vortex_engine/` (`Final` + distributed `Partial`), generic `dict_eval.rs`, native Vortex `ByteLength`, compressed-token `OnPair` `GermanStr`, parallel `COUNT(DISTINCT)` Phase 2, hoisted same-dict co-pre-agg, monomorphized scatter, legacy `vortex_agg.rs` (18,412 lines) deleted.
- **Confirmed Record:** **`11.56 s`** Best-Hot (`14.17 s` Cold, 43/43 `--verify` PASS on `clickbench-state-100-v2`).
- **Falsified & Reverted Hypotheses (Do Not Repeat):** `DirectMappedL2Cache`, first-256 KiB `SharedOnPairParsers`, `512 B` Zstd threshold, and 2-stage `VortexTakeExec` (`late_mat.rs`).
- **Wave E (finishing Codex fixes → 100M `v2` benchmark):** Chunked `8,192`-row zero-realloc Phase 1 scatter, `+6%` Phase 2 sub-bucket headroom, hoisted `ptype()` loops (zero-`memset` col 0), worker-scoped `redecode_dirty_workers`. Target: **`~9.5–10.0 s`** (M1).

### Phase 2 — Deep Engine, Vortex & Storage Waves (Grounded in Wave D `samply` Audit)

#### Wave F — Pure-Engine Structural Wins (`wyrd-vortex` Only, Zero Re-Compaction)
- **Target:** **`~7.5–7.8 s`** (`-1.9 to -2.3 s` vs Wave E)
- **Scope:**
  1. **Non-null key packing + 1-slot `NULL` side accumulator (`key_layout.rs`, `phase1.rs`, `phase2.rs`):** Stop Iceberg `nullable = true` from doubling key widths (`Q15`/`Q16` `empty_str`/`Q14` `u128→u64`, `Q08/Q09` `u64→u32`, `Q35` `RowBytes→FixedU128`).
  2. **Vectorized segment-resolved L2 updates (`phase1.rs`, `agg_state.rs`):** Eliminate `31.4%` per-row `VortexColumn`/`PType`/`DictCache` dispatch in low-cardinality L2 mode (`Q08/Q09`, `Q27`, `Q30/Q31`, `Q02/Q03`).
  3. **Generic `HAVING` predicate pushdown + specialized numeric `StreamingTopK` (`planner.rs`, `phase2.rs`, `top_k.rs`):** Push post-aggregate `FilterExec` into Phase 2 before `decode_keys` (`-160 ms` on `Q28`) and fast-path single numeric TopK rejection (`-55 ms` on `Q32`).
  4. **`Q17` locked-key `FixedPlusStr` fixed-first short-circuit (`phase1.rs`, `unordered_limit.rs`):** Match locked `fixed` keys before decoding `SearchPhrase` (`-205 ms`).
  5. **Eliminate `Q28` double `OnPair` decompression & `HashedGermanStr` duplicate `hashes: Vec<u64>` (`dict_eval.rs`, `vector.rs`, `count_distinct.rs`):** Share decoded `VarBinViewArray` between `DictEvalCache` and `DictValuesCache`, and set `HashedGermanStr::STORES_HASH = false`.
  6. **Chunked `DistinctWorkerStream` + skew-free `pair_hash(k, v) & 15` 2-stage `COUNT(DISTINCT)` (`count_distinct.rs`):** Eliminate `20.8%` reallocs and Moscow `RegionID = 229` 40% partition skew (`-450 ms` across `Q08/Q09/Q13/Q04/Q05`).
  7. **Native primitive temporal kernel (`dict_eval.rs`) + vectorized `FixedPlusStr` batch RLE scatter (`phase1.rs`):** Eliminate Arrow `RecordBatch` round-trip on `Q18` (`extract(minute FROM to_timestamp_seconds(col))`) and per-row `ingest_row` on `Q16/Q18/Q14`.

#### Wave G — L2-Resident Phase 2 + Compact Accumulators + Streaming `FastLanes` (`wyrd-vortex` + `vortex`)
- **Target:** **`~5.8–6.1 s`** (**breaks `<= 7.0 s` M2**)
- **Scope:**
  1. **Adaptive 2-pass `16 → 16` L2-resident Phase 2 (`phase2.rs`):** For partitions `> 512K` rows (`Q32`, `Q18`, `Q33/Q34`), recursively split `16 → 16` (`256` leaf buckets, `<= 24K` groups/leaf ≈ `~1 MiB`, 100% L2-resident, 16 L1D-TLB entries per pass).
  2. **Compact native-width accumulator layout (`agg_state.rs`):** Pack `CountStar`/`Count`/`SumNonNull` in `8 B` and share non-null `COUNT`/`AVG` count (`Q32`: `48 B → 24 B/group`), plus 1-pass L1 micro-batch (`2,048` rows) Phase 1 packing+scatter.
  3. **Streaming L1 `FastLanes` dict-code histogram (`vortex/encodings/fastlanes/src/chunk_unpack.rs:91`, `vector.rs`, `phase1.rs`):** Stream 1,024-element L1 chunks directly into `dict_counts` instead of allocating `200 MB` unpacked `PrimitiveArray`s.
  4. **URL-selective `GermanStr` prefix/suffix (`german_str.rs`):** Eliminate `0%`-selectivity `"http"` prefix misses in `StrStore::eq` and `AccSlot::update_minmax_bytes`.

#### Wave H — Stratified-Sampled Global `OnPair` + `4 MiB` Dicts + Shared `ContainsScan` DFA (`vortex` + Forge)
- **Target:** **`~4.4–4.6 s`** (**reaches `< 4.5 s` Stretch**)
- **Scope:**
  1. **Stratified reservoir-sampled global `OnPair` parser (`~4 KiB`/file across all input files in Forge):** Zero compression bloat (fixes Wave C's first-256 KiB single-`CounterID` overfit) while unlocking 100% single-dictionary `CompressedOnPairDict` zero-decode grouping on `Q33/Q34/Q12–Q14/Q16/Q18/Q05`.
  2. **Raise `VORTEX_DICT_MAX_BYTES` `2 MiB → 4 MiB` and `LONG_TEXT_MIN_VALUE_BYTES` `64 → 256 B`:** Halves dictionary count (~3,000 → ~1,500) and keeps `Title`/`URL` off Zstd without Wave C's `512 B` bloat.
  3. **Cache `OnPair::ContainsScan` DFA by `dict_fingerprint` (`vortex/encodings/onpair/src/array/mod.rs:787`):** Share 1 DFA across all chunks on `Q20–Q23`.
- **Verification:** Full Gates 1–5 (including 7/7 L1 Parquet sweep on the new layout).


---

## Phase 3 — Wyrd-Compatible Next-Gen Storage & Compute (Post-`< 4.5 s`, Target `~2.0–2.5 s`)

*Added from [sub_2s_architecture_research.md](file:///home/thorrester/.gemini/antigravity-cli/brain/02087dc6-977e-4909-b48d-65f5bde515ec/sub_2s_architecture_research.md). Starts only after Phase 2 (`R1`–`R5`) completes and passes all gates (`< 4.5 s` Best-Hot, 43/43 `--verify`, `verify:bifrost`, L1 7/7). All Phase 2 (`R1`–`R5`) work carries forward with zero throwaway code.*

### Adopted (100% Portable, Iceberg-Immutable, Multi-Tenant Compatible)
1. **File-Scoped Lexicographically Sorted Dictionaries (Forge + Vortex `v5`):**
   - Emit 1 lexicographically sorted dictionary per compacted file (instead of ~2,000 tiny 2 MiB local dicts) while keeping every Iceberg file 100% immutable and self-contained.
   - Enables integer-ID `GROUP BY string`, `MIN`/`MAX(string)` via `MIN`/`MAX(u32)` (zero `memcmp`), and `O(1)` `ORDER BY string LIMIT K` within each file, reconciling strings only once across files.
2. **Automatic Trigram Bloom Zone Maps (Vortex `v5`):**
   - Tiny `< 0.5%` disk trigram bloom bitset per string dictionary / row-block in optional `wyrd2026.11.0` layout (gracefully ignored by `CORE_2026_08_3` readers) to prune `LIKE '%...%'` before `ContainsScan`.
3. **Dense Bitset `COUNT(DISTINCT)`:**
   - L2/L3-resident dense bitsets over bounded/file-scoped dictionary IDs instead of hash deduplication.
4. **Algebraic Planner Rewrites (DataFusion Optimizer):**
   - `SUM(x + k) → SUM(x) + k * COUNT(x)` and functionally dependent `GROUP BY` key elimination.
5. **Optional Hardware-Accelerated Scatter (Isolated in `vortex` Only):**
   - Only if needed after items 1–4: runtime-dispatched AVX-512 / non-temporal SWWC stores (`is_x86_feature_detected!` + portable scalar/NEON fallback; zero `cfg(target_os)`), keeping `wyrd-vortex` 100% `unsafe`-free.

### Explicitly Excluded (Incompatible with Wyrd Architecture or Unjustified Complexity)
- Table-wide mutable global dictionaries (breaks Iceberg immutability & distributed compaction).
- Embedded `mmap` engine bypassing HTTP/Auth/Audit (violates Wyrd client/server, tenancy, and audit invariants).
- Ingest-time `UNIQUE` tracking on arbitrary columns (prohibitive write amplification).
- Cranelift JIT pipeline codegen (deferred due to complexity/maintenance surface).
