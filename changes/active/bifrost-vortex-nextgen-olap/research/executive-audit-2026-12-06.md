# Wyrd Bifrost + Vortex — Executive 3-Agent Audit & Unified Redesign Plan

> **Targets (100M Unsorted ClickBench, `tuned = no`, 43/43 `--verify`, 100% Iceberg-immutable, zero query-specific hacks):**
> - **Query (Best-Hot, 9950X):** **`<= 2.0 s`** *(projects to `~2.7–3.3 s` on AWS `c6a.4xlarge` — #1 fastest single-node DB, beating CedarDB `5.31 s`)*
> - **Load + Compact:** **`<= 120 s`** *(target `~60–90 s` — beating ClickHouse `300 s` and DuckDB `120 s`)*
> - **Data Size (Live AND Total on Disk):** **`<= 10 GB`** *(target `~7.9–9.5 GB` — smaller than ClickHouse `14.2 GiB` and Parquet `14.7 GiB`)*

---

## 1. Executive Diagnosis: Why All Three Metrics Missed Today

| Metric | Today (`v4b` / `f10cdcfbe`) | Target | Root Cause (Verified on Disk & in Source) |
|---|---:|---:|---|
| **Data Size** | **`23.74 GiB`** (`25.49 GB`, 237 files) | **`<= 10 GB`** (`~8.0–9.5 GB`) | **1)** `11.10 GiB` (229 files, **46.8%**) are **dead superseded Scribe files** never expired/GC'd and double-counted by `clickbench.rs:1447` (live Forge snapshot is 6 files = `12.64 GiB`). **2)** Forge actually **inflated** data by **`+1.54 GiB` (`+13.8%`)** over Scribe via `SharedOnPairParsers` (`256 KiB` global sample → `1.8–2.9 B/token`, `+1.49 GiB`), raw uncompressed `OnPair` child bypass (`145.6 MiB`), `7,115` tiny `2 MiB` dicts (`dict_values = 6.2 GiB` = 10.1× `dict_codes`), `HID` dict thrashing (`36.7 bits/row`), `0 B` of Zstd on strings, and permuted `_row_id` (`+200 MiB`). |
| **Load + Compact** | **`563.89 s`** (`177K rows/s`) | **`<= 120 s`** (`~60–90 s`) | **1)** `45–55%` (~250–310 s): Single-threaded `BifrostVortexWriter` (`CurrentThreadRuntime`, `vortex/mod.rs:1286`) running full BtrBlocks trial sampling + `OnPair::train_rows` on every 1 MiB chunk across 105 cols. **2)** `15–20%` (~85–115 s): Re-encoding 120 GiB to ZSTD-1 Arrow IPC for WAL + walking 105 arrays for XXH3-128 on only **4 ingress threads**. **3)** `10–15%` (~55–85 s): ~60,000+ unary gRPC RPCs (`2,048 rows / 2 MiB` uncompressed IPC), 1 Parquet file at a time + `frame.clone()`. **4)** `8–12%` (~45–65 s): Unnecessary `lexsort_to_indices` + 105-col `interleave_record_batch` copy on unsorted tables + SHA-256 over 25.5 GB. **5)** `5–8%` (~30–45 s): `DEFAULT_SHARD_COUNT = 1` + 237 small flushes/commits. |
| **Query Speed** | **`5.96 s`** (9950X; `~9.5 s` `c6a`) | **`<= 2.0 s`** (`~1.65 s`) | **1)** `7,115` tiny unsorted `2 MiB` local dicts force `PendingDictPreAgg` (`25–31%` CPU), `memcmp` across dicts (`15.3%` Q33), 5.7× redundant `dict_eval` (`Q28`), and `~8,300 LOC` of workaround machinery. **2)** `mi_page_free_list_extend` (`10–13%` #1 self-CPU) from `Canonical::execute` across 12,200 8K-row blocks + unpooled radix slabs. **3)** No trigram zone maps (`Q20–23`), no 2-phase late-mat `TopK` (`Q23`), no file-scoped int dicts (`UserID`/`ClientIP`), no pooled 2 MiB THP / AVX-512 NT-SWWC (`Q32`). |

---

## 2. Unified Co-Design Architecture (One System Solving All Three Targets)

All 5 pillars are **100% general-purpose**, **`tuned: no`**, **Iceberg-immutable**, and **zero runtime guards**:

### Pillar 1 — Fast Streaming Scribe Ingest (`~20–35 s` for 100M rows)
1. **Large-batch / streaming LZ4 Arrow IPC** (`32K–64K` rows / `16–32 MiB`, cutting 60,000 RPCs → ~1,500–3,000 frames; eliminate `frame.clone()` in `gate/mod.rs:1354`; pipeline 4–8 Parquet files concurrently in client).
2. **Zero-reencode LZ4 WAL** (`WAL_IPC_COMPRESSION = LZ4_FRAME` in `scribe/material_plan.rs:202`; stream-hash wire IPC bytes for `logical_data_identity`).
3. **Multi-shard Scribe (`DEFAULT_SHARD_COUNT = (cpu/4).clamp(1, 8)` = 4 on 16 vCPU) + unified 16-thread Rayon pool** (replacing rigid `4 ingress / 10 persistence` split in `resources.rs:636`).
4. **Skip `lexsort_to_indices` + `interleave_record_batch`** (`scribe/parquet_writer.rs:688`) when `sort_keys()` is empty; replace SHA-256 with XXH3-128/CRC32C when S3 SigV4 payload hash isn't required.
5. **Immediate snapshot expiration & superseded-file GC** + fix `measure_published_storage()` (`clickbench.rs:1447`) to report both `live_snapshot_bytes` and `total_disk_bytes`.

### Pillar 2 — Column-Parallel 4–8 File Forge Compaction & `<= 10 GB` Vortex `v5` Layout (`~35–55 s` compact, `~8.0–9.5 GB` on disk)
1. **Target `4–8` large compacted files** (`~1.2–2.3 GB` each) with **`DEFAULT_ROW_BLOCK_SIZE = 65,536`** (8× fewer segments, 16-core morsel parallelism via `SplitBy`).
2. **Column-parallel Vortex writer** (replace single-threaded `CurrentThreadRuntime` at `vortex/mod.rs:1286` with Rayon per-column encoding across all 16 cores; cache winning BtrBlocks scheme per column after first sample — eliminates ~80% of BtrBlocks CPU; delete `SharedOnPairParsers` & raw `OnPair` bypass).
3. **File-Scoped Lexicographically Sorted Dictionaries (`wyrd2026.11.0`, `CORE_2026_08_3`-safe fallback):**
   - For **strings** AND **medium-cardinality wide integers** (`NDV < 25%` of file rows, e.g. `UserID`, `ClientIP`; auto-abort dict on `< 2×` reuse to fix `HID` thrashing!).
   - Store unique values in **lexicographic order**, compressed in **16 KiB front-coded Zstd-3 blocks** (4.5–6.0× compression on sorted URLs/Referers/Titles vs 2.0× OnPair!) with a tiny **`lengths: BitPacked<u16>`** sidecar and **`is_sorted: true`** metadata.
   - Store `u32` codes with FastLanes BitPack / RLE.
4. **Numeric compression:** Monotonic unsorted `_row_id` (Iceberg v3 manifest `first_row_id` inheritance → `~0 MiB`), FastLanes BitPack/FOR/RLE for narrow ints, selective `Pco` / Zstd-1 (65K frames) on high-entropy `i64`s (`WatchID`, `*Hash`, timestamps).
5. **Automatic Dictionary Trigram Bitmaps:** 1 bit per 256-entry sorted dict block per trigram (`< 0.5%` disk overhead = `~15–40 MiB` total).

### Pillar 3 — File-Dict Native Query Engine (Deletes `~8,300 LOC` of Local-Dict Workarounds!)
With 4–8 file-scoped sorted dictionaries:
- **`GROUP BY str` (`Q33, Q34, Q12, Q14`):** Per-file direct-indexed `u32` dense histogram (zero hashing, zero `GermanStr`, zero `memcmp`!) + 4-way sorted-dict merge → `1,261 ms → ~210–250 ms`.
- **`MIN`/`MAX(str)` (`Q28, Q21, Q22`):** `MIN`/`MAX(u32)` over sorted dict IDs (zero `memcmp`, zero decompression!) + single eval per file dict → `Q28: 635 ms → ~90 ms`.
- **`octet_length(str)` (`Q27`):** Direct `u16` sidecar lookup (zero decompression!) → `177 ms → ~38 ms`.
- **`ORDER BY str LIMIT K` (`Q25`):** 4-way head peek on sorted dicts → `81 ms → ~6 ms`.
- **`FixedPlusStr` (`Q16, Q18`):** `(UserID_id, [min], sp_id)` packs into **1 `u64` (51 bits)** → `759 ms → ~220 ms`.
- **`COUNT(DISTINCT)` (`Q04, Q05, Q08–Q11, Q13`):** Per-file dense bitsets over `dict_id` + fused `DenseU32Table(RegionID)` → `1,056 ms → ~340–395 ms`.
- **`LIKE '%...%'` + Wide Top-K (`Q20–Q26`):** Trigram bitmaps prune >98% of dict blocks in `< 2 ms` + 2-phase late-materialization `VortexTopKScanExec` (`Q23`) → `618 ms → ~145–175 ms`.

### Pillar 4 — Hardware Roofline Polish (Zero `unsafe` in `wyrd-vortex`, Portable Fallback)
- **Worker-scratch FastLanes decode** (eliminates `Canonical::execute` `Allocation::allocate_impl` churn).
- **Pooled 2 MiB THP radix slabs + runtime AVX-512 `vmovntdq` NT-SWWC & `vpcmpeqb`** (isolated in `vortex` with `is_x86_feature_detected!` + scalar/NEON fallback) → `Q32: 603 ms → ~182 ms`.

### Pillar 5 — 2 General Relational Optimizer Rules + Official Self-Contained ClickBench Scripts
- Linear aggregate folding (`SUM(x + c) → SUM(x) + c * COUNT(x)`, `Q29: 35 → ~5 ms`) + functional-dependency `GROUP BY` minimization (`Q35: 97 → ~32 ms`).
- Self-contained `benchmarks/clickbench/{benchmark.sh,create.sql,queries.sql}` invoked directly by `mise` (with `WYRD_SERVER_BIN` override locally, pinned release in prod, `WYRD_CPU_LIMIT=16` / `32 GiB` locally, auto-detect on AWS `c6a.4xlarge`).

---

## 3. Code Deletion Ledger (`~8,300+ LOC` Removed)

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

## 4. Proposed Execution Order (Pending Your Approval)

1. **Stage 0 — Clean Baseline & Official ClickBench Scripts:** Finish/commit R4.6 + `StorageOrigin` (already Codex-audited, 117/117 tests) as a clean checkpoint, and build the official self-contained `benchmarks/clickbench/{benchmark.sh,create.sql,queries.sql}` + fix `measure_published_storage()` + snapshot expiration/GC.
2. **Stage 1 — Fast Ingest & Column-Parallel Compaction (`563.9 s → <= 120 s`):** Large-batch LZ4 IPC, LZ4 WAL, 4 Scribe shards, unified 16-thread pool, skip unsorted `lexsort`/`interleave`, column-parallel Vortex writer, cached BtrBlocks scheme, delete `SharedOnPairParsers` & raw OnPair bypass.
3. **Stage 2 — Vortex `v5` File-Scoped Sorted Dicts + Trigram Bitmaps (`23.74 GiB → <= 10 GB`):** 4–8 large compacted files, 65K row blocks, file-scoped lexicographically sorted front-coded Zstd-3 dicts (strings + medium-card ints, auto-abort on `<2×` reuse) + `u16` length sidecar + automatic trigram bitmaps + selective `Pco`/Zstd-1 + contiguous `_row_id`.
4. **Stage 3 — File-Dict Native `vortex_engine` & Deletion Pass (`5.96 s → ~2.5 s`, `-8,300 LOC`):** Per-file `u32` histograms, `u32` `MIN`/`MAX`, `u16` `octet_length`, 4-way sorted-dict `ORDER BY LIMIT`, bitset `COUNT(DISTINCT)`, trigram `LIKE`, 2-phase late-mat `TopK`, and delete the ~8,300 LOC of obsolete local-dict workarounds.
5. **Stage 4 — Hardware Roofline & Optimizer Polish (`~2.5 s → <= 2.0 s`):** Zero-alloc worker-scratch FastLanes decode, pooled 2 MiB THP slabs, runtime AVX-512 `vmovntdq` NT-SWWC + `vpcmpeqb` (in `vortex`), `SUM(x+c)` & functional-dependency `GROUP BY` optimizer rules, followed by full Gate 5 (`43/43 --verify`, `verify:bifrost`, `benchmark:l1:bifrost-reads` 7/7 over Parquet).
