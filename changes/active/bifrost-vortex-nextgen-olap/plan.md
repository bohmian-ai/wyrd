# Wyrd Bifrost + Vortex Next-Gen OLAP — Authoritative Redesign & Experimentation Plan

> **Status: SUPERSEDED BY [revision-plan.md](revision-plan.md)** *(preserved intact for experimental provenance after `E2a`/`E2b`/`E3` rolling Zstd-3 `SortedDict` was falsified on 100M `dist` ClickBench; see [revision-plan.md](revision-plan.md) for the active authoritative plan).*
>
> *(Previously superseded [research/superseded-orthogonal-engine-plan.md](research/superseded-orthogonal-engine-plan.md) and [research/superseded-roadmap-4-5s.md](research/superseded-roadmap-4-5s.md), both preserved intact for paper provenance).*
>
> **Design Philosophy:** ClickBench is only the measurement output — never the design target. We are building a **high-throughput, large-volume, general-purpose, multi-tenant OLAP engine** where correctness is **structural (by construction / orthogonal decomposition)**, never patched with fragile runtime guards or query-specific shapes.
>
> **Governing Experimental Standard:** Every stage follows [agent_docs/experimental-design-implementation.md](../../../agent_docs/experimental-design-implementation.md) (controlled `E0`→`E5` ablation ladder, 8 Mandatory Rules, 6-Gate Protocol, pre-registered hypotheses in [experiment-log.md](experiment-log.md), and machine-readable ledger in [results/ledger.jsonl](results/ledger.jsonl)).
>
> **Paper Provenance & Companion Records:**
> - Experiment Log (Waves 1–17, Waves A–L, Structural Cleanup, R1–R4.5, all commit SHAs, `samply` profiles, and falsified hypotheses): [experiment-log.md](experiment-log.md)
> - 3-Agent Executive Redesign Audit (2026-12-06): [research/executive-audit-2026-12-06.md](research/executive-audit-2026-12-06.md)
> - Hardware Roofline & Sub-2.0 s Physics Study: [research/sub-2s-roofline-study.md](research/sub-2s-roofline-study.md)
> - Superseded Plans (preserved for historical record): [research/superseded-orthogonal-engine-plan.md](research/superseded-orthogonal-engine-plan.md), [research/superseded-roadmap-4-5s.md](research/superseded-roadmap-4-5s.md)

---

## 1. Targets & Baseline

> **Targets (100M Unsorted ClickBench, `tuned = no`, 43/43 strict `--verify`, 100% Iceberg-immutable, zero query-specific hacks):**
> - **Query (Best-Hot, 16-vCPU / 32-GiB Ryzen 9 9950X):** **`<= 2.0 s`** *(projects to `~2.7–3.3 s` on AWS `c6a.4xlarge` — #1 fastest single-node DB, beating CedarDB `5.31 s`)*
> - **Load Time (single-pass atomic bulk load, zero post-load compaction wait):** **`<= 120 s`** *(target `~40–75 s` — beating ClickHouse `300 s` and DuckDB `120 s`)*
> - **Data Size (Live Snapshot AND Total on Disk):** **`<= 10–11 GB`** *(target `~8.0–9.5 GB` — smaller than ClickHouse `14.2 GiB` and Parquet `14.7 GiB`)*
> - **ClickBench `tuned = no` Compliance (Ordinary Wyrd Category):** Targets the ordinary ClickBench `tuned = no` category (`README.md:139`, `README.md:157`) — zero explicit post-load `OPTIMIZE` / `VACUUM` / Forge compaction triggers or waits, zero table-specific sort keys or manual Bloom indexes, only default product behavior and automatic encodings/indexes. (Note: Wyrd's mandatory time-partitioning and SQL catalog differ from the separate REST-catalog unpartitioned `lib/iceberg` category.) Harness guardrails fixed in `E1.5`: (1) move `count_hits_rows()` after `execute_queries()` so post-`drop_caches` `Q00` is genuinely cold, (2) eliminate `publish_scribe()` and `WYRD_METRICS_BENCHMARK_SNAPSHOT=1` on normal ClickBench runs so official runs use a vanilla production binary without `--features bench`, (3) start `load_started` **before** table registration, and (4) emit `total_disk_bytes` as ClickBench's top-level `data_size` (matching `du -sb`) while keeping `live_data_bytes` in Wyrd metadata.
> - **Codebase Simplification:** **`~8,300+ LOC` deleted** (removing local-dict workaround machinery across `vortex_engine`, `range_cache`, `vortex/mod.rs`, and `forge/`), with clean cross-tier consolidation across `wyrd-vortex`, `vortex`, and `datafusion`.
> - **Multi-Tenant & L1 Parity:** `mise run verify:bifrost` PASS, `mise run benchmark:l1:bifrost-reads` **7/7 sweep over Parquet**, and `mise run benchmark:l1:bifrost-writes` (50-tenant write benchmark) PASS with full multi-tenant isolation & fair-eviction invariants intact.

### Executive Diagnosis: Why All Three Metrics Missed on Baseline (`v4b` / `f10cdcfbe`)

| Metric | Baseline (`v4b` / `f10cdcfbe`) | Target | Root Cause (Verified on Disk & in Source) |
|---|---:|---:|---|
| **Data Size** | **`23.74 GiB`** (`25.49 GB`, 237 files) | **`<= 10 GB`** (`~8.0–9.5 GB`) | **1)** `11.10 GiB` (229 files, **46.8%**) are **dead superseded Scribe files** never expired/GC'd and double-counted by `clickbench.rs:1447` (live Forge snapshot is 6 files = `12.64 GiB`). **2)** Forge actually **inflated** data by **`+1.54 GiB` (`+13.8%`)** over Scribe via `SharedOnPairParsers` (`256 KiB` global sample → `1.8–2.9 B/token`, `+1.49 GiB`), raw uncompressed `OnPair` child bypass (`145.6 MiB`), `7,115` tiny `2 MiB` dicts (`dict_values = 6.2 GiB` = 10.1× `dict_codes`), `HID` dict thrashing (`36.7 bits/row`), `0 B` of Zstd on strings, and permuted `_row_id` (`+200 MiB`). |
| **Load + Compact** | **`563.89 s`** (`177K rows/s`) | **`<= 120 s`** (`~60–90 s`) | **1)** `45–55%` (~250–310 s): Single-threaded `BifrostVortexWriter` (`CurrentThreadRuntime`, `vortex/mod.rs:1286`) running full BtrBlocks trial sampling + `OnPair::train_rows` on every 1 MiB chunk across 105 cols. **2)** `15–20%` (~85–115 s): Re-encoding 120 GiB to ZSTD-1 Arrow IPC for WAL + walking 105 arrays for XXH3-128 on only **4 ingress threads**. **3)** `10–15%` (~55–85 s): ~60,000+ unary gRPC RPCs (`2,048 rows / 2 MiB` uncompressed IPC), 1 Parquet file at a time + `frame.clone()`. **4)** `8–12%` (~45–65 s): Unnecessary `lexsort_to_indices` + 105-col `interleave_record_batch` copy on unsorted tables + SHA-256 over 25.5 GB. **5)** `5–8%` (~30–45 s): `DEFAULT_SHARD_COUNT = 1` + 237 small flushes/commits. |
| **Query Speed** | **`5.96 s`** (9950X; `~9.5 s` `c6a`) | **`<= 2.0 s`** (`~1.65 s`) | **1)** `7,115` tiny unsorted `2 MiB` local dicts force `PendingDictPreAgg` (`25–31%` CPU), `memcmp` across dicts (`15.3%` Q33), 5.7× redundant `dict_eval` (`Q28`), and `~8,300 LOC` of workaround machinery. **2)** `mi_page_free_list_extend` (`10–13%` #1 self-CPU) from `Canonical::execute` across 12,200 8K-row blocks + unpooled radix slabs. **3)** No trigram zone maps (`Q20–23`), no 2-phase late-mat `TopK` (`Q23`), no file-scoped int dicts (`UserID`/`ClientIP`), no pooled 2 MiB THP / AVX-512 NT-SWWC (`Q32`). |

---

## 2. Non-Negotiable Engineering Rules & Mandatory Process

### Non-Negotiable Engineering Rules
- Zero `unsafe` in `wyrd-vortex` (`unsafe_code = "deny"`), zero `cfg(target_os)` gating, rustdoc on every new/changed item. Any hardware SIMD/THP intrinsics live strictly isolated inside `vortex` behind runtime `is_x86_feature_detected!` dispatch with portable scalar/NEON fallbacks.
- Zero query-specific enums, zero `allowed_in_prod` allowlists, zero fragile runtime "correctness guards" (correctness by type/structure).
- Clean, well-structured, understandable modules across `wyrd-vortex`, `datafusion`, and `vortex` (soft cap ~500–800 lines per implementation file; no monoliths or god objects).
- Both single-node and distributed Oracle deployments benefit equally (`Final` + `Partial` modes, zero wire/proto breaks) and `CORE_2026_08_3` Vortex format compatibility (optional `wyrd2026.11.0` layouts with graceful fallback).
- **Multi-Tenant Isolation & Fair-Eviction Invariants:** Time-based and global-memory-pressure flush triggers stay intact; zero cross-tenant sharing of caches, dictionaries, buffers, or metadata.
- Never set global `CARGO_TARGET_DIR`, never run `cargo test --release`, build `dist` only via `mise run benchmark:bifrost:clickbench` (or the official `benchmarks/clickbench/benchmark.sh`), quiet host before every measured run, commit locally per repo (no attribution footers, never push without user approval).

### Mandatory Implementation & Review Rules (Every Implementor & Reviewer Must Follow)
1. **No monoliths:** All code must be modular, well-structured, and maintainable (soft cap ~500–800 lines per implementation file; clean module boundaries across `wyrd-vortex`, `datafusion`, and `vortex`).
2. **Reusable zero-cost abstractions:** Follow Rust best practices for zero-cost abstractions, generic composition, and reusability — never duplicate logic across key/value/column shapes.
3. **Research when in doubt:** Whenever uncertain about an architectural trade-off, alternative design, or lingering bottleneck, spawn a **Gemini Neon researcher** (`research` subagent, `Model: inherit`) to deep-dive into the code, profiles, and alternatives before implementing.
4. **Zero runtime guards:** Guards are a code smell for bad architecture. Reference predecessors (ClickHouse, CedarDB/Umbra, DuckDB) do not rely on fragile runtime guards, and neither should we — enforce invariants structurally by type and architecture.
5. **Mandatory Codex review + profiled mini-benchmark before official `dist` runs:** Every implementation must pass an independent **Codex review** (`gpt-6.1-sol`, medium reasoning) for correctness and potential bottlenecks AND be confirmed active via both an unprofiled (`--verify`) and profiled (`--profile cpu`) 1-file mini-benchmark run before running an official 100M `dist` benchmark.
6. **Log every hypothesis & result:** Record every hypothesis, measured result, root cause, and lesson learned in [experiment-log.md](experiment-log.md) so we maintain a running record of state and learnings to review and build on.
7. **Consult predecessor DBs for inspiration:** Regularly consult and compare against reference OLAP engines (**ClickHouse, CedarDB/Umbra, DuckDB**) when designing optimizations or investigating why a query family is slower than expected.
8. **Gemini Neon review before discarding a tested implementation:** Before officially discarding or reverting a tested optimization that underperformed, have a **Gemini Neon reviewer/researcher** inspect the implementation for correctness/wiring bugs first so we never throw away a sound idea due to a subtle implementation bug.

---

## 3. Unified Co-Design Architecture (Subsystem Reference — See Section 5 for Execution Order)

All 5 pillars are **100% general-purpose**, **`tuned: no`**, **Iceberg-immutable**, **multi-tenant safe**, and **zero runtime guards**.

### Pillar 1a — Fast Streaming Scribe Ingest (`E1`, Real-Time Multi-Tenant Path)
1. **Large-batch LZ4 Arrow IPC:** `32K` rows / `16 MiB` frames, eliminate `frame.clone()` in `gate/mod.rs`, and pipeline concurrent client readers/senders.
2. **Zero-reencode LZ4 WAL:** `WAL_IPC_COMPRESSION = LZ4_FRAME` in `scribe/material_plan.rs`.
3. **Multi-shard Scribe + worker scaling:** `DEFAULT_SHARD_COUNT = (cpu/4).clamp(1, 8)` (= 4 on 16 vCPU) and `ScribeWorkers` scaled to `(cpu * 3 / 4).max(1)` while strictly preserving per-tenant isolation, `max_age` flush triggers, and 7/8 global-memory-pressure fair eviction.
4. **Skip unnecessary unsorted work:** Zero-allocation `classify_batch_order` skipping `lexsort_to_indices` + 105-col `interleave_record_batch` (`scribe/parquet_writer.rs`) when `sort_keys()` is empty.

### Pillar 1b — Atomic Parallel Bulk Load (`E1.5`, Single-Pass Bulk Ingest Path)
Separates bulk dataset loading from the row-by-row streaming WAL (matching DuckDB, CedarDB, StarRocks `_stream_load`, and Snowflake `COPY INTO`), while sharing the exact same `BifrostVortexWriter`, Iceberg catalog, and Forge maintenance lifecycle:
1. **Synchronous Streaming Contract, Owner & `wyrd-spec` Wire Surface:**
   - **Owner:** New `BulkIngest` capability owned by `vala-bifrost-redux` (attached beside `Gate`/`Scribe` in `wyrd-server`; API-only pods dispatch through the same `Bifrost` table authority/catalog path; graceful shutdown drains or aborts in-flight loads cleanly).
   - **Wire contract (`wyrd-spec::vala::api`):** `POST /v1/bifrost/tables/{namespace}/{name}/bulk-load` (`Content-Type: application/vnd.apache.arrow.stream`, optional LZ4-compressed IPC batches, required caller/client-generated `Idempotency-Key` / `bulk_op_id` UUID, optional `expected_table_version` query param) + `wyrd_client::Bifrost::bulk_load(...)` over `HttpTransport::request_stream` (Rust SDK first; Python/TS projections follow the same wire contract).
   - **Synchronous lifecycle:** The HTTP connection stays open end-to-end. Batches are validated, stamped, and encoded inline as they arrive (propagating TCP backpressure). At stream EOF, the server seals the final Vortex file(s), commits **1 atomic Iceberg snapshot**, emits `NOTIFY bifrost_cut`, and returns `200 OK` with `BulkLoadReceipt { bulk_op_id, snapshot_id, table_version, rows_loaded, files_written, bytes_written }`. If the client disconnects before EOF, the server cancels writers, cleans up uncommitted objects, and commits nothing. Stable `WyrdError` codes cover auth/RBAC, invalid/oversized IPC, version mismatch (`409`), unsupported table policy, and indeterminate commit (`503`/reconcile).
2. **Replacement Streaming Bounds, Security & Complete Table-Definition Policy:**
   - Exempt `/bulk-load` from full-body RAM buffering in `WyrdBodyLimitService` (`body_limit.rs`) and register staged hand-off in `EdgeTimeoutLayer` (`edge_timeout.rs`), **explicitly replacing them with**: (a) per-stream idle-read timeout (kills stalled clients without killing healthy long transfers), (b) hard cap on decompressed IPC frame size, (c) bounded async→sync batch channel (`2 × W` batches) with `MemoryPool` pre-reservation before allocation so backpressure flows to TCP, (d) process-wide concurrent bulk-load permit, (e) cap on open partition writers, and (f) running synchronous `BifrostVortexWriter::write` off Tokio HTTP workers (`spawn_blocking` / `VortexEncodeRuntime`).
   - Reuse Gate's exact `BifrostRecord` `Write` RBAC check, system-table refusal, and nonblocking Scribe outbox audit. Bind tenant strictly from `Caller.data_tenant_id`, stamp all 7 `MANAGED_COLUMNS` + PG-anchored `wyrd_ingested_at` once, reject caller-supplied `wyrd_*`/managed columns, and bind immutable table identity + `table_version` (`expected_table_version` → `409`).
   - **Complete writer-policy compliance (`bifrost-design.md:144`):** Honor the pinned table definition's field IDs, partition spec `(spec_id, time_partition, extra_dims)`, and Bloom settings. For tables declaring non-empty `sort_keys`, either apply bounded per-file sorting during bulk write or explicitly return a stable `WyrdError` (rejecting sorted bulk loads in `E1.5` until sorted bulk write is added — never silently writing unsorted data with a sorted table's `sort_order_id`). Recheck immutable table identity and `table_version` before every commit attempt; only unchanged-definition data commits may rebase.
3. **Single-Writer-Per-Partition Rolling & Forge Alignment (Zero Redundant Fan-Out):**
   - Default to **1 `BifrostVortexWriter` per active physical partition** (with a cap on concurrent open partitions), sharing the process-wide `VortexEncodeRuntime` across all cores. Do not add same-partition writer fan-out unless measurements prove a single writer under-saturates CPU — extra same-partition writers multiply dictionary RAM and contend with Scribe/Forge without adding encoder capacity.
   - **Single source of truth for rolling file size:** Roll each partition writer sequentially when `writer.estimated_size() >= target_file_size_bytes * 7 / 8` (`~1.75 GiB` on Forge's `2 GiB` default, safely above Forge's `75%` / `1.5 GiB` small-file threshold). Full-sized bulk files (`~5–7` files on ClickBench) are skipped by Forge (absent delete files); undersized/remainder files (`< 75%` of target) enter Forge's normal auto-compaction pull cycle once the table accumulates `>= 5` small files (`policy.rs:490`).
   - Stream directly to object storage (eliminating `SpillWriteSink` double disk I/O), commit 1 atomic Iceberg `Transaction::fast_append()` snapshot (with 0-byte Iceberg v3 manifest `first_row_id` inheritance), and emit **`NOTIFY bifrost_cut`** so Oracle's `CutCache` sees the new snapshot immediately.
4. **Uncertain-Commit Reconciliation & Cleanup Boundary (Option A — Zero New Postgres Tables):**
   - **Stable `bulk_op_id` reconciliation (`bifrost-design.md:182, 2029`):** Embed `bulk_op_id` in both the object path (`{table}/data/bulk/{table_version}/{bulk_op_id}/...`) and the Iceberg snapshot summary (`wyrd.bulk_op_id`). Check snapshot lineage for an existing committed `wyrd.bulk_op_id` **on admission (replay), on every refreshed CAS head before retrying a definite conflict, and after any ambiguous/lost-response commit error** — returning the existing committed receipt without re-appending or deleting live data. Retry `fast_append` with the same `DataFile`s *only* on a definite CAS conflict after confirming `bulk_op_id` is absent and `table_version` is unchanged; if an error remains indeterminate, leave objects intact and return an indeterminate error.
   - **Cleanup boundary matching Scribe (`orphan_gc.rs:265-273`):** On stream error, client disconnect, or confirmed-uncommitted failure, Bulk Load deletes its own tracked uploaded keys immediately (`object_store.delete()`). Leave Forge `orphan_gc` strictly scoped to `ForgeOutputIdentity` (matching Scribe's existing boundary — zero new Postgres tables, zero migrations, zero `orphan_gc` race against active/uncertain bulk loads).
5. **Authority Updates:** Update `architecture/bifrost-design.md` (`## Durability and visibility`, `## Public surface`, `## Table definitions` / bulk policy, and uncertain-commit reconciliation).

### Pillar 2 — Column-Parallel `BifrostVortexWriter` & `<= 10–11 GB` Vortex `v5` Layout (`~8.0–9.5 GB` on disk)
Shared by **both** Bulk Load and Forge compaction (so both emit `v5` files in a single pass):
1. **Large Optimal Files (`~1.75–2 GiB` each, `4–7` files on ClickBench):** `DEFAULT_ROW_BLOCK_SIZE = 65,536` (8× fewer segments, full 16-core morsel parallelism via `SplitBy`).
2. **Column-parallel Vortex writer (`E1`, landed):** Process-wide `VortexEncodeRuntime` across all cores; deleted `SharedOnPairParsers` & raw `OnPair` bypass (`-1,505 LOC`).
3. **File-Scoped Lexicographically Sorted Dictionaries (`E2a`, `wyrd2026.11.0`, `CORE_2026_08_3`-safe fallback):**
   - Built per immutable file for **strings** AND **medium-cardinality wide integers** (`NDV < 25%` of file rows, e.g. `UserID`, `ClientIP`; auto-abort dict on `< 2×` reuse to fix `HID` thrashing).
   - **Single forward-only code representation:** Stream `u32` codes in arrival order (zero cross-batch code buffering in RAM) while accumulating unique values; at `finish()`, sort the dictionary lexicographically into **16 KiB front-coded Zstd-3 blocks** and persist a compact **`rank_remap: BitPacked<u32>`** sidecar (mapping `arrival_id -> lexicographic_rank` in O(1); `E3` translates via `rank_remap` when order/min/max matters).
   - Store a **`lengths: BitPacked<u16>`** sidecar with `u16::MAX` sentinel overflow to a sparse `u32` sidecar for strings `> 65,535` bytes, plus **`is_sorted: true`** metadata. Preserve legacy/non-dictionary fallback paths for high-cardinality or aborted columns before `E3` deletes local-dict workarounds.
   - **Sorted-dict binary-search pruning & code-equality rewrite (mandatory in `vortex` for `E2a`):** Binary-search 16 KiB block first-keys (`O(log B)`, decompressing at most 1 block) for `Eq`/`NotEq` predicates (e.g. `col = lit`, `col <> ''`): if absent → prune entire file for `Eq` (`0` codes read) or retain all non-null rows for `NotEq`; if present → rewrite directly to SIMD `codes == k` / `codes != k` (avoiding full-dict Zstd decode and 100M random `BoolArray::take` gathers across 16/43 queries, `~150–300+ ms` win).
   - Store `u32` codes with FastLanes BitPack / RLE.
   - **Memory safety (`MemoryPool`):** Charge all per-writer dictionary accumulation to Bifrost's shared `MemoryPool` with a per-writer RAM cap (auto-abort high-NDV dict or force an early file roll) so concurrent partition writers can never OOM a 32 GiB pod.
4. **Numeric compression:** Monotonic unsorted `_row_id` (already 0-byte free via `fast_append` in `E1.5`), FastLanes BitPack/FOR/RLE for narrow ints, selective `Pco` / Zstd-1 (65K frames) on high-entropy `i64`s (`WatchID`, `*Hash`, timestamps).
5. **Automatic Dictionary Trigram Bitmaps (`E2b`, separated from `E2a`):** Deliver and measure `E2a` dictionary compression/query gains first before enabling `E2b` trigram indexing. When enabled, build 1 bit per 256-entry sorted dict block per trigram automatically by default (`README.md:157`) with **incremental `MemoryPool` charging and early abandonment** during construction (bounding build CPU/RAM, not just serialized bytes) plus a `2%` serialized-size cap.

### Pillar 3 — File-Dict Native Query Engine (Deletes `~8,300 LOC` of Local-Dict Workarounds)
With file-scoped sorted dictionaries (100% Iceberg-immutable, zero cross-file/cross-tenant state, supporting arbitrary `N` files and dynamically derived bit-packing widths; translating arrival codes via `rank_remap` where lexicographic order is needed):
- **`GROUP BY str` (e.g. `Q33, Q34, Q12, Q14`):** Bounded per-file direct-indexed `u32` dense histogram (with existing hash fallback when `NDV` exceeds dense budget, avoiding unconditional per-worker NDV allocation churn) + `N`-way sorted-dict merge → `1,261 ms → ~210–250 ms`.
- **`MIN`/`MAX(str)` (e.g. `Q28, Q21, Q22`):** `MIN`/`MAX(u32)` over `rank_remap[arrival_id]` (zero `memcmp`, zero decompression) + single eval per file dict → `Q28: 635 ms → ~90 ms`.
- **`octet_length(str)` (e.g. `Q27`):** Direct `u16` sidecar lookup (with `u32` overflow fallback; zero decompression) → `177 ms → ~38 ms`.
- **`ORDER BY str LIMIT K` (e.g. `Q25`):** `N`-way head peek on sorted dicts → `81 ms → ~6 ms`.
- **`FixedPlusStr` (e.g. `Q16, Q18`):** Dynamically pack fixed-width + dict IDs into `u64`/`u128` based on actual bit widths (e.g., 51-bit `u64` on ClickBench) → `759 ms → ~220 ms`.
- **`COUNT(DISTINCT)` (e.g. `Q04, Q05, Q08–Q11, Q13`):** Bounded per-file dense bitsets over `dict_id` (with hash fallback) + fused `DenseU32Table` → `1,056 ms → ~340–395 ms`.
- **`LIKE '%...%'` + General Wide Top-K (e.g. `Q20–Q26`):** Trigram bitmaps prune non-matching dict blocks + general 2-phase late-materialization `VortexTopKScanExec` for `SortExec(fetch=K)` over `DataSourceExec(VortexSource)` covering **`Q23–Q26`** in one operator (avoiding Arrow `Utf8View` materialization on 12M surviving rows in `Q24`/`Q26`) → `618 ms → ~145–175 ms`.
- **Scan hygiene (`vortex-scan` & `oracle/vortex_scan.rs`):** Short-circuit 0-column `COUNT(*) WHERE pred` (`Q01, Q20`) in `ProjectionPlanner` directly from `selected.mask.true_count()` (~15 LOC), and align hardcoded `.with_batch_size(8_192)` (`oracle/vortex_scan.rs:946, 988`) with large-block scans.

### Pillar 4 — Hardware Roofline Polish (Staged & Measurement-Gated, Zero `unsafe` in `wyrd-vortex`)
- **Stage 4a (always):** Worker-scratch FastLanes decode (eliminating `execute::<PrimitiveArray>` / `mi_page_free_list_extend` churn across 65K blocks for non-dict primitives at `vortex_engine/vector/mod.rs:647-650`) + post-`E3` `samply` check of `96× V2ScanBuilder::prepare()` overhead on light-tail queries.
- **Stage 4b (conditional on post-`E3`/`4a` `samply` bottlenecks):** Conditional `(VortexArray, Mask)` selection-vector pass-through when `mask.density() >= 0.25` (if `MaskStage` copy > 30 ms on `Q27/Q28`), pooled slab reuse, and runtime AVX-512 `vmovntdq` NT-SWWC & `vpcmpeqb` strictly isolated in `vortex` behind `is_x86_feature_detected!` + portable scalar/NEON fallback (zero `cfg(target_os)`), implemented only if `samply` proves remaining bottlenecks justify them.

### Pillar 5 — General Relational Optimizer Rules + Official Self-Contained ClickBench Scripts
- **Cross-tier consolidation (`wyrd-vortex` / `vortex` / `datafusion`):** Keep storage formats, file-scoped dicts, trigram bitmaps, and SIMD/THP kernels in `vortex`; keep general relational rewrites in `datafusion` (**linear aggregate folding** `SUM(x + c) → SUM(x) + c * COUNT(x)` for `Q29: 35 → ~5 ms` and **functional-dependency `GROUP BY` minimization** for `Q35: 97 → ~32 ms`); keep Iceberg/Forge/Scribe/Oracle orchestration and `vortex_engine` execution cleanly in `wyrd-vortex`.
- **Official self-contained ClickBench harness:** `benchmarks/clickbench/{benchmark.sh,create.sql,queries.sql}` invoked directly by `mise` (with `WYRD_SERVER_BIN` override locally, pinned release in prod, `WYRD_CPU_LIMIT=16` / `32 GiB` locally, auto-detect on AWS `c6a.4xlarge`).

### Explicitly Excluded (Incompatible with Wyrd Architecture or Unjustified Complexity)
- Table-wide mutable global dictionaries (violates Iceberg immutability, distributed compaction, and multi-tenant isolation).
- Embedded `mmap` engine bypassing HTTP/Auth/Audit (violates Wyrd client/server, tenancy, and audit invariants).
- Ingest-time `UNIQUE` tracking on arbitrary columns (prohibitive write amplification).
- Cranelift JIT pipeline codegen (deferred unless needed after Stages 0–4; high complexity/maintenance surface).

---

## 4. Code Deletion Ledger (`~8,300+ LOC` Removed)

| Obsolete Subsystem | Est. LOC Deleted | Replaced By |
|---|---:|---|
| `vortex_engine/ingest/dictionary.rs` (`PendingDictPreAgg`) | ~1,000 | ~150 LOC per-file `u32` dense histogram |
| `vortex_engine/german_str.rs` (`CompressedOnPairDict`, `TokenDelimMeta`, compressed registry) | ~1,350 | Plain inline/arena `GermanStr` (used only post-file-reduction) |
| `storage/range_cache.rs` (`DecodedOnPairCache`) | ~450 | Standard `RangeCache` over 4–8 file dicts |
| `vortex/mod.rs` + `forge/` (`SharedOnPairParsers`, raw OnPair bypass) | ~900 | File-scoped sorted front-coded Zstd-3 dicts |
| `vortex_engine/dict_eval.rs` (`CompactedDict`, `SharedDictEvalRegistry`, OnPair token state machine) | ~1,150 | 1-pass sorted-dict eval → `Vec<u32>` remap |
| `vortex_engine/{ingest,merge,vector,count_distinct}` local-dict & `HashedGermanStr` specializations | ~3,450 | Unified fixed-width `u32`/`u64`/`u128` + bitset `COUNT(DISTINCT)` |
| **Total Removed** | **`~8,300 LOC`** | **~1/3 of `vortex_engine` + `SharedOnPair` deleted** |

---

## 5. Implementation Order — Controlled Ablation Ladder (`E0`–`E5`)

> **This table defines the exact step-by-step implementation order.** Agent work ends after `E4` passes all 4 local goals (`ClickBench-ready scripts`, `<= 2.0 s` query, `<= 120 s` load, `<= 10 GB` data size, zero write regressions). **`E5` (AWS) is manual-only by the user — agents must never run AWS steps.**

| Exp / Stage | Scope & Deliverables | Target Metric Transition | Verification Gate |
|---|---|---|---|
| **`E0` (Stage 0) — Control & Official ClickBench Scripts** *(DONE: `f45557bb6a`)* | Commit R4.6 + `StorageOrigin` (`vortex@e89ccbbbb`) as clean pre-`E0` checkpoint; create official self-contained `benchmarks/clickbench/{benchmark.sh,create.sql,queries.sql}` invoked by `mise`; fix `measure_published_storage()` to report both `live_snapshot_bytes` & `total_disk_bytes`. | Clean control `B0`; exact live vs. total Iceberg accounting | Gates 1–4 + `benchmark.sh` dry-run + `results/ledger.jsonl` |
| **`E1` (Stage 1) — Column-Parallel Vortex Writer & `-SharedOnPair`** *(DONE — Track B kept; Track A streaming tweaks reverted)* | Kept Track B (`0974fd1618` + `parallel_encode` split): process-wide column-parallel `VortexEncodeRuntime` + `BULK_ROW_BLOCK_SIZE = 65_536` (opt-in for Forge & `E1.5` Bulk Load; Scribe stays on `8_192` / `CurrentThreadRuntime`), deleted `SharedOnPairParsers` (`-1,505 LOC`), Forge parallel planning & sort-free bin-pack. Reverted Track A Scribe/WAL/shard tweaks back to `f45557bb6a` after Gate 5 exposed `-61.9%` `otlp-logs-skewed-c64` regression (full details in [experiment-log.md](experiment-log.md)). | Live Vortex: **`12.64 → 11.98 GiB`**; `-1,505 LOC`; streaming Scribe path restored 100% to pre-`E1` | Unit tests + clippy PASS |
| **`E1.5` (Stage 1.5) — Atomic Parallel Bulk Load** *(DONE: `b9248b8f8`)* | Add synchronous `POST /v1/bifrost/tables/{ns}/{name}/bulk-load` (`BulkIngest` in `vala-bifrost-redux`, `wyrd-spec::vala::api` contracts, `WyrdBodyLimitService` streaming pass-through + `EdgeTimeoutLayer` hand-off with idle-read timeout / frame cap / bounded queue / `MemoryPool` pre-reservation / `spawn_blocking` offload, `BifrostRecord` RBAC + system-table refusal + outbox audit, `MANAGED_COLUMNS` + PG `wyrd_ingested_at`, `expected_table_version` + policy check); **1 `BifrostVortexWriter` per active physical partition** (bounded partition cap, sequential rolling at `target_file_size_bytes * 7 / 8` ≈ `1.75 GiB`, sharing `VortexEncodeRuntime`); direct object-store streaming; 1 atomic `fast_append()` commit (`wyrd.bulk_op_id` checked on admission/replay, every refreshed CAS head, and ambiguous errors; definite-conflict CAS retry; 0-byte `_row_id`) + `NOTIFY bifrost_cut`; immediate cleanup of confirmed-uncommitted objects (keeping `orphan_gc` unchanged like Scribe, zero new PG tables); `wyrd_client::Bifrost::bulk_load`; update `architecture/bifrost-design.md`; refactor `clickbench.rs` & `release_server.rs` (call `bulk_load`, remove `publish_scribe()` & `WYRD_METRICS_BENCHMARK_SNAPSHOT=1` on normal ClickBench, start `load_started` before registration, move `count_hits_rows()` after queries, emit `total_disk_bytes` as ClickBench `data_size`). | **Load: `87.89 s`** (`1.14M rows/s`, `6.4×` vs baseline); **7 optimal files**; **Live == Total = `11.59 GiB`** (`0 B` dead data); Best-Hot `8.57 s` (`43/43 --verify` PASS) | Gates 1–4 PASS (`verify:bifrost` + 10/10 Postgres journeys; no L1 sweep) |
| **`E2` (Stage 2) — Vortex `v5` File-Scoped Sorted Dicts (`E2a`: DONE `9a9c1d745`) + Adaptive Trigram Bitmaps (`E2b`: NEXT)** | **`E2a` (DONE):** File-scoped rolling lexicographically sorted front-coded Zstd-3 dicts (`wyrd2026.11.0`, `CORE_2026_08_3`-safe fallback, `160 MiB` cap with eager roll flush & `MemoryPool` tracking) + single-flight `SortedDictPlanCache` + lazy `Concat` metadata pruning + V1/V2 binary-search `Eq`/`NotEq` rewrite (`114.98 s` load, **`10.60 GiB` / 6 files live == total**, `43/43 --verify` PASS). **`E2b` (IN PROGRESS):** Automatic trigram bitmaps with incremental `MemoryPool` charging, early build abandonment, `2%` serialized cap, and V1/V2 `LIKE`/`NOT LIKE` pruning + block-selective eval. | Data Size (Live & Total): **`11.59 GiB → 10.60 GiB`** (`<= 10–11 GB`); `E2b` prunes `Q20–Q23` `LIKE` | Gates 1–4 at `E2a` & `E2b` (`verify:bifrost`); **1× `benchmark:l1:bifrost-writes` after `E2b`** (L1 Checkpoint #1) |
| **`E3` (Stage 3) — File-Dict Native `vortex_engine` & `-8,300 LOC` Deletion Pass** | Arbitrary-`N` file-dict native execution (`rank_remap`-aware `MIN`/`MAX(u32)` & `ORDER BY LIMIT`, bounded per-file dense histograms & bitsets with hash fallback, `u16` sidecar `octet_length`, dynamically bit-packed `FixedPlusStr`, trigram `LIKE` pruning + general 2-phase late-mat `VortexTopKScanExec` covering `Q23–Q26`, 0-col `ProjectionPlanner` short-circuit for `Q01/Q20`, align `.with_batch_size` from `8_192`); delete `~8,300 LOC` of obsolete local-dict workarounds (Section 4). | Query Best-Hot: **`5.96 s → ~2.5 s`**; **`-8,300 LOC`** | Gates 1–4 (`--reuse-state` 43/43 `--verify`, distributed `Partial` parity, `verify:bifrost`, `samply` profile; no L1 sweep) |
| **`E4` (Stage 4) — Hardware Roofline & Optimizer Polish** | **`4a`:** Zero-alloc worker-scratch FastLanes decode (non-dict primitives) + DataFusion linear aggregate folding (`SUM(x + c)`) & functional-dependency `GROUP BY` minimization (`Q29`, `Q35`) + `samply` audit of `96× V2ScanBuilder::prepare()`. **`4b` (conditional on `samply`):** `(VortexArray, Mask)` dense selection pass-through (`Q27/Q28`), pooled slab reuse + runtime AVX-512 `vmovntdq` NT-SWWC & `vpcmpeqb` (strictly in `vortex`, scalar/NEON fallback). Final back-to-back quiet-host 100M confirmation. | Query Best-Hot: **`~2.5 s → <= 2.0 s`** (`~1.65 s`) | Full Gates 1–5: back-to-back 100M `43/43 --verify`, `verify:bifrost`, **1× `benchmark:l1:bifrost-reads` (7/7) + 1× `benchmark:l1:bifrost-writes`** (L1 Checkpoint #2) |
| **`E5` (Stage 5) — External Reference Replication (`c6a.4xlarge`)** *(MANUAL — USER ONLY, OUT OF AGENT SCOPE)* | **Manual step executed by the user** (never run by an agent): run `benchmarks/clickbench/benchmark.sh` on AWS `c6a.4xlarge` (Ubuntu 24.04, 16 vCPU Zen 3, 32 GiB RAM, 500 GB `gp2` EBS, fresh load + `drop_caches`). | Official ClickBench submission (`~2.7–3.3 s` projected, #1 single-node) | User-run `results/c6a.4xlarge.json` + paper replication |

---

## 6. Mandatory 6-Gate Experimentation & Verification Protocol

1. **Gate 1 — Unit, Parity, Distributed `Partial`, OOM & Clippy:**
   `cargo test --locked -p vala-bifrost-redux --lib vortex_engine` + `cargo clippy --locked -p vala-bifrost-redux --tests -- -D warnings` (plus owning tests in `vortex` and `datafusion` when touched). Assert zero-decompression / fast-path invariants and `pool.reserved() == 0` on OOM.
2. **Gate 2a — 1-File Mini-ClickBench `debug` 43/43 `--verify` (~25 s):**
   Fast end-to-end SQL parity, panic, and memory check on `clickbench-state-1file`.
3. **Gate 2b — 1-File `debug` `--profile cpu` Wiring Proof (~10 s):**
   Profile target queries on 1-file `debug` and verify new `vortex_engine` / `vortex` symbols appear in top frames **before** spending 12 min on a `dist` LTO build.
4. **Gate 3 — Independent Code Review & Remediation:**
   Mandatory independent **Codex review** using the owning repository's review skill (`.agents/skills/wyrd-task-review/SKILL.md` for `wyrd-vortex`, `vortex/.agents/skills/vortex-review/SKILL.md` for `vortex`, `datafusion/.agents/skills/datafusion-review/SKILL.md` for `datafusion`) for structural soundness, SQL edge cases, multi-tenant isolation, memory accounting, **overengineering, invented complexity, and added bottlenecks**. **Every Gate 3 review prompt MUST attach Gate 2a (`debug` 1-file `--verify`) and Gate 2b (`debug` 1-file `--profile cpu` top frames + `vx segments` layout) evidence** — reviews without mini-bench profile evidence are incomplete, and every follow-up edit requires re-running Gates 2a–3 before any `dist` build. Any `vortex-layout` write-strategy change MUST include a real `vortex-file` (`VortexWriteOptions`) or `BifrostVortexWriter` integration test (never `TestSegments`-only). Fix all findings and re-run Gates 1–2.
5. **Gate 4a & 4b — Quiet-Host 100M-Row ClickBench (`dist`, `--verify`) + Immediate `samply` Slicing:**
   Commit locally first, verify quiet host, run 100M `--verify` (back-to-back on milestone breaks), slice per-query `samply` profiles, and log results + lessons in [experiment-log.md](experiment-log.md).
6. **Gate 5 — Selective L1 Parquet Read Sweep & 50-Tenant Write Verification (2 Checkpoints Only — Do NOT Run at Every Intermediate Stage):**
   - `mise run verify:bifrost` runs at every stage.
   - Heavy 15–30 min L1 sweeps run **only at 2 checkpoints**:
     - **Checkpoint #1 (after `E2b`, once all writer/format changes finish):** `mise run benchmark:l1:bifrost-writes` (**50-tenant write benchmark**).
     - **Checkpoint #2 (final closeout after `E4`):** `mise run benchmark:l1:bifrost-reads` (**7/7 sweep over Parquet**) + `mise run benchmark:l1:bifrost-writes` (**50-tenant write benchmark**).
   - **Multi-Tenant Isolation & Fair-Eviction Invariants:** Verify that time-based and global-memory-pressure flush triggers stay intact under 50-tenant concurrent load, and that there is **zero cross-tenant sharing** of caches, dictionaries, buffers, or flush state.

---

## 7. Paper Provenance & Change Packet Index

| File | Role |
|---|---|
| [plan.md](plan.md) | **Authoritative single source of truth** (this document): unified 5-stage redesign, 8 Mandatory Rules, 6-Gate Protocol. |
| [experiment-log.md](experiment-log.md) | Complete chronological experiment ledger (Waves 1–17, Waves A–L, Structural Cleanup, R1–R4.5), commit SHAs, `samply` diagnoses, and falsified hypotheses. |
| [research/executive-audit-2026-12-06.md](research/executive-audit-2026-12-06.md) | 3-agent executive audit snapshot diagnosing baseline data size (`23.74 GiB`), load+compact (`563.89 s`), and query (`5.96 s`) bottlenecks. |
| [research/sub-2s-roofline-study.md](research/sub-2s-roofline-study.md) | First-principles Zen 5 hardware roofline & `< 2.0 s` physics study across Regimes A, B, and C. |
| [research/superseded-orthogonal-engine-plan.md](research/superseded-orthogonal-engine-plan.md) | Superseded orthogonal engine plan (Waves A–H + Phase 3), preserved intact for historical record. |
| [research/superseded-roadmap-4-5s.md](research/superseded-roadmap-4-5s.md) | Superseded pure-engine R1–R6 roadmap (`6.87 s → < 4.5 s`), preserved intact for historical record. |
