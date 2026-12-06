# Wyrd Bifrost + Vortex Next-Gen OLAP — Authoritative Redesign & Experimentation Plan

> **Status: AUTHORITATIVE SINGLE SOURCE OF TRUTH** *(supersedes [research/superseded-orthogonal-engine-plan.md](research/superseded-orthogonal-engine-plan.md) and [research/superseded-roadmap-4-5s.md](research/superseded-roadmap-4-5s.md), both preserved intact for paper provenance).*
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
> - **Load + Compact:** **`<= 120 s`** *(target `~60–90 s` — beating ClickHouse `300 s` and DuckDB `120 s`)*
> - **Data Size (Live Snapshot AND Total on Disk):** **`<= 10 GB`** *(target `~7.9–9.5 GB` — smaller than ClickHouse `14.2 GiB` and Parquet `14.7 GiB`)*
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

## 3. Unified Co-Design Architecture (One System Solving All Three Targets)

All 5 pillars are **100% general-purpose**, **`tuned: no`**, **Iceberg-immutable**, **multi-tenant safe**, and **zero runtime guards**.

### Pillar 1 — Fast Streaming Scribe Ingest (`~20–35 s` for 100M rows)
1. **Large-batch / streaming LZ4 Arrow IPC:** `32K–64K` rows / `16–32 MiB` frames (cutting 60,000+ unary RPCs → ~1,500–3,000 frames), eliminate `frame.clone()` in `gate/mod.rs:1354`, and pipeline 4–8 Parquet files concurrently in the ingest client.
2. **Zero-reencode LZ4 WAL:** `WAL_IPC_COMPRESSION = LZ4_FRAME` in `scribe/material_plan.rs:202`; stream-hash wire IPC bytes for `logical_data_identity` instead of walking 105 Arrow arrays on 4 ingress threads.
3. **Multi-shard Scribe + unified Rayon pool:** `DEFAULT_SHARD_COUNT = (cpu/4).clamp(1, 8)` (= 4 on 16 vCPU) + unified 16-thread Rayon pool (replacing the rigid `4 ingress / 10 persistence` split in `resources.rs:636`) while strictly preserving per-tenant isolation, time-based flush triggers, and global-memory-pressure fair eviction.
4. **Skip unnecessary unsorted work:** Skip `lexsort_to_indices` + 105-col `interleave_record_batch` (`scribe/parquet_writer.rs:688`) when `sort_keys()` is empty; replace SHA-256 with XXH3-128/CRC32C when S3 SigV4 payload hash isn't required.
5. **Immediate snapshot expiration & superseded-file GC:** Expire superseded Scribe snapshots and garbage-collect dead data files after compaction, and fix `measure_published_storage()` (`clickbench.rs:1447`) to report both `live_snapshot_bytes` and `total_disk_bytes`.

### Pillar 2 — Column-Parallel 4–8 File Forge Compaction & `<= 10 GB` Vortex `v5` Layout (`~35–55 s` compact, `~8.0–9.5 GB` on disk)
1. **Target `4–8` large compacted files (`~1.2–2.3 GB` each):** Raise `DEFAULT_ROW_BLOCK_SIZE = 65,536` (8× fewer segments, full 16-core morsel parallelism via `SplitBy`).
2. **Column-parallel Vortex writer:** Replace single-threaded `CurrentThreadRuntime` (`vortex/mod.rs:1286`) with Rayon per-column encoding across all 16 cores; cache the winning BtrBlocks scheme per column after the first sample (eliminates ~80% of BtrBlocks CPU); delete `SharedOnPairParsers` & raw `OnPair` bypass.
3. **File-Scoped Lexicographically Sorted Dictionaries (`wyrd2026.11.0`, `CORE_2026_08_3`-safe fallback):**
   - Built per immutable compacted file for **strings** AND **medium-cardinality wide integers** (`NDV < 25%` of file rows, e.g. `UserID`, `ClientIP`; auto-abort dict on `< 2×` reuse to fix `HID` thrashing).
   - Store unique values in **lexicographic order**, compressed in **16 KiB front-coded Zstd-3 blocks** (4.5–6.0× compression on sorted URLs/Referers/Titles vs 2.0× OnPair) with a tiny **`lengths: BitPacked<u16>`** sidecar and **`is_sorted: true`** metadata.
   - Store `u32` codes with FastLanes BitPack / RLE.
4. **Numeric compression:** Monotonic unsorted `_row_id` (Iceberg v3 manifest `first_row_id` inheritance → `~0 MiB`), FastLanes BitPack/FOR/RLE for narrow ints, selective `Pco` / Zstd-1 (65K frames) on high-entropy `i64`s (`WatchID`, `*Hash`, timestamps).
5. **Automatic Dictionary Trigram Bitmaps:** 1 bit per 256-entry sorted dict block per trigram (`< 0.5%` disk overhead = `~15–40 MiB` total).

### Pillar 3 — File-Dict Native Query Engine (Deletes `~8,300 LOC` of Local-Dict Workarounds)
With 4–8 file-scoped sorted dictionaries (100% Iceberg-immutable, zero cross-file/cross-tenant state):
- **`GROUP BY str` (`Q33, Q34, Q12, Q14`):** Per-file direct-indexed `u32` dense histogram (zero hashing, zero `GermanStr`, zero `memcmp`) + 4-way sorted-dict merge → `1,261 ms → ~210–250 ms`.
- **`MIN`/`MAX(str)` (`Q28, Q21, Q22`):** `MIN`/`MAX(u32)` over sorted dict IDs (zero `memcmp`, zero decompression) + single eval per file dict → `Q28: 635 ms → ~90 ms`.
- **`octet_length(str)` (`Q27`):** Direct `u16` sidecar lookup (zero decompression) → `177 ms → ~38 ms`.
- **`ORDER BY str LIMIT K` (`Q25`):** 4-way head peek on sorted dicts → `81 ms → ~6 ms`.
- **`FixedPlusStr` (`Q16, Q18`):** `(UserID_id, [min], sp_id)` packs into **1 `u64` (51 bits)** → `759 ms → ~220 ms`.
- **`COUNT(DISTINCT)` (`Q04, Q05, Q08–Q11, Q13`):** Per-file dense bitsets over `dict_id` + fused `DenseU32Table(RegionID)` → `1,056 ms → ~340–395 ms`.
- **`LIKE '%...%'` + Wide Top-K (`Q20–Q26`):** Trigram bitmaps prune >98% of dict blocks in `< 2 ms` + 2-phase late-materialization `VortexTopKScanExec` (`Q23`) → `618 ms → ~145–175 ms`.

### Pillar 4 — Hardware Roofline Polish (Zero `unsafe` in `wyrd-vortex`, Portable Fallback)
- **Worker-scratch FastLanes decode:** Eliminates `Canonical::execute` `Allocation::allocate_impl` / `mi_page_free_list_extend` churn across 65K blocks.
- **Pooled 2 MiB THP radix slabs + runtime AVX-512 `vmovntdq` NT-SWWC & `vpcmpeqb`:** Strictly isolated in `vortex` with runtime `is_x86_feature_detected!` dispatch + portable scalar/NEON fallback (zero `cfg(target_os)`) → `Q32: 603 ms → ~182 ms`.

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

## 5. Controlled Ablation Ladder (`E0`–`E5`)

| Exp / Stage | Scope & Deliverables | Target Metric Transition | Verification Gate |
|---|---|---|---|
| **`E0` (Stage 0) — Control & Official ClickBench Scripts** | Commit R4.6 + `StorageOrigin` (`vortex@e89ccbbbb`) as clean pre-`E0` checkpoint; create official self-contained `benchmarks/clickbench/{benchmark.sh,create.sql,queries.sql}` invoked by `mise`; fix `measure_published_storage()` to report both `live_snapshot_bytes` & `total_disk_bytes`; wire immediate snapshot expiration & superseded-file GC. | Clean control `B0`; disk `23.74 → 12.64 GiB` live/total parity | Gates 1–4 + `benchmark.sh` dry-run + `results/ledger.jsonl` |
| **`E1` (Stage 1) — Fast Ingest & Column-Parallel Compaction** | Large-batch LZ4 IPC (`32K–64K` rows), eliminate `frame.clone()`, 4–8 concurrent client file pipeline, zero-reencode `LZ4_FRAME` WAL + wire-byte stream hash, `DEFAULT_SHARD_COUNT = (cpu/4).clamp(1, 8)` + unified 16-thread Rayon pool (preserving time-based & memory-pressure fair eviction), skip unsorted `lexsort`/`interleave`, XXH3-128/CRC32C where SigV4 not needed, column-parallel Vortex writer, cached BtrBlocks scheme per column, delete `SharedOnPairParsers` & raw `OnPair` bypass. | Load + Compact: **`563.9 s → <= 120 s`** (`~60–90 s`) | Gates 1–5 (explicitly including `benchmark:l1:bifrost-writes` 50-tenant write benchmark!) |
| **`E2` (Stage 2) — Vortex `v5` File-Scoped Sorted Dicts + Trigram Bitmaps** | Target `4–8` large compacted files (`DEFAULT_ROW_BLOCK_SIZE = 65,536`); implement file-scoped lexicographically sorted front-coded Zstd-3 dicts (`wyrd2026.11.0`, `CORE_2026_08_3`-safe fallback) for strings & medium-card wide ints (`NDV < 25%`, auto-abort `< 2×` reuse) + `BitPacked<u16>` length sidecar + `is_sorted: true` + automatic trigram bitmaps (`< 0.5%` disk) + selective `Pco`/Zstd-1 + Iceberg v3 monotonic `_row_id`. | Data Size (Live & Total): **`12.64 GiB → <= 10 GB`** (`~8.0–9.5 GB`) | Gates 1–5 (format compatibility + disk budget + 7/7 L1 reads + 50-tenant L1 writes) |
| **`E3` (Stage 3) — File-Dict Native `vortex_engine` & `-8,300 LOC` Deletion Pass** | Per-file `u32` dense histograms + 4-way sorted-dict merge (`Q33/34/12/14`), `MIN`/`MAX(u32)` over sorted dict IDs (`Q28/21/22`), `u16` sidecar `octet_length` (`Q27`), 4-way sorted-dict `ORDER BY LIMIT` (`Q25`), 51-bit `u64` `FixedPlusStr` (`Q16/18`), per-file bitset `COUNT(DISTINCT)` + fused `DenseU32Table` (`Q04–13`), trigram `LIKE` pruning + 2-phase late-mat `VortexTopKScanExec` (`Q20–26`); delete `~8,300 LOC` of obsolete local-dict workarounds (Section 4). | Query Best-Hot: **`5.96 s → ~2.5 s`**; **`-8,300 LOC`** | Gates 1–5 (`43/43 --verify`, distributed `Partial` parity, `samply` profile) |
| **`E4` (Stage 4) — Hardware Roofline & Optimizer Polish** | Zero-alloc worker-scratch FastLanes decode; pooled 2 MiB THP slabs + runtime AVX-512 `vmovntdq` NT-SWWC & `vpcmpeqb` (strictly in `vortex`, runtime dispatch + scalar/NEON fallback); DataFusion linear aggregate folding (`SUM(x + c)`) & functional-dependency `GROUP BY` minimization (`Q29`, `Q35`); final back-to-back quiet-host 100M confirmation. | Query Best-Hot: **`~2.5 s → <= 2.0 s`** (`~1.65 s`) | Full Gates 1–5 (back-to-back 100M `43/43 --verify`, `verify:bifrost`, L1 reads 7/7, L1 writes 50-tenant) |
| **`E5` (Stage 5) — External Reference Replication (`c6a.4xlarge`)** | Run the exact same `benchmarks/clickbench/benchmark.sh` on AWS `c6a.4xlarge` (Ubuntu 24.04, 16 vCPU Zen 3, 32 GiB RAM, 500 GB `gp2` EBS, fresh load + `drop_caches`). | Official ClickBench submission (`~2.7–3.3 s` projected, #1 single-node) | Official ClickBench `results/c6a.4xlarge.json` + paper replication |

---

## 6. Mandatory 6-Gate Experimentation & Verification Protocol

1. **Gate 1 — Unit, Parity, Distributed `Partial`, OOM & Clippy:**
   `cargo test --locked -p vala-bifrost-redux --lib vortex_engine` + `cargo clippy --locked -p vala-bifrost-redux --tests -- -D warnings` (plus owning tests in `vortex` and `datafusion` when touched). Assert zero-decompression / fast-path invariants and `pool.reserved() == 0` on OOM.
2. **Gate 2a — 1-File Mini-ClickBench `debug` 43/43 `--verify` (~25 s):**
   Fast end-to-end SQL parity, panic, and memory check on `clickbench-state-1file`.
3. **Gate 2b — 1-File `debug` `--profile cpu` Wiring Proof (~10 s):**
   Profile target queries on 1-file `debug` and verify new `vortex_engine` / `vortex` symbols appear in top frames **before** spending 12 min on a `dist` LTO build.
4. **Gate 3 — Independent Code Review & Remediation:**
   Mandatory independent **Codex review** (`gpt-6.1-sol`, medium reasoning) for structural soundness, SQL edge cases, multi-tenant isolation, and memory accounting; fix all findings and re-run Gates 1–2.
5. **Gate 4a & 4b — Quiet-Host 100M-Row ClickBench (`dist`, `--verify`) + Immediate `samply` Slicing:**
   Commit locally first, verify quiet host, run 100M `--verify` (back-to-back on milestone breaks), slice per-query `samply` profiles, and log results + lessons in [experiment-log.md](experiment-log.md).
6. **Gate 5 — Regression, L1 Parquet Read Sweep & 50-Tenant Multi-Tenant Write Verification:**
   - `mise run verify:bifrost`
   - `mise run benchmark:l1:bifrost-reads` (**7/7 sweep over Parquet**)
   - `mise run benchmark:l1:bifrost-writes` (**50-tenant write benchmark**)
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
