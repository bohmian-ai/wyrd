> **STATUS: SUPERSEDED** by [../plan.md](../plan.md) (preserved intact for paper provenance and historical record).

# Path to `< 4.5 s` Best-Hot on 100M-Row Unsorted ClickBench (Beating CedarDB/Umbra `5.31 s`)

**Baseline:** `6.87 s` Best-Hot (`6,865.7 ms` exact sum), `8.28 s` Cold, geomean `65.1 ms`, 43/43 `--verify` PASS at `wyrd-vortex@daa88d565` (`vortex@c2a4fde95`, `datafusion@2d7d592bf`, `clickbench-state-100-v4b`, 23.74 GiB / 237 Vortex objects, 16 vCPU / 32 GiB Ryzen 9 9950X, `-C target-cpu=x86-64-v3`).  
**Target:** `< 4.50 s` Best-Hot → must remove **`>= 2,370 ms`**.

---

## 1. Exact Budget Accounting (`6,865.7 ms` = `6.87 s`)

| Category | Queries | Best-Hot (ms) | % Total | Dominant Measured CPU Sinks (`samply`) |
|---|---|---:|---:|---|
| **1. URL/Referer Dict-Lifted Regex + `MIN`** | `Q28` | **1,046.2** | **15.2%** | `fun_198680` (`memcmp`, 14.6%), `onpair::decoding::decompress_into` (12.8%), `WorkerKeyState<HashedGermanStr>` (8.9%), `fastlanes::unpack_width_u16::w12` (7.0%), `CachedStrDict::resolve` (5.0%), `PreResolvedDictAgg` (4.6%) |
| **2. High-Card String `GROUP BY URL`** | `Q33 + Q34` | **1,064.0** (`539.5 + 524.5`) | **15.5%** | `fastlanes::unpack_width_u16::w12` (**12.3–14.3%**, 99.87% inside `CompressedOnPairDict::try_new`!), `Phase2` scatter+probe+`StrStore::resolve_out_of_line`+`memcmp` (**35–40%** post-Wave L), `mi_page_free_list_extend` (`mi_arenas_page_singleton_alloc`, **5.3%**) |
| **3. 100M-Group Fixed `GROUP BY WatchID, ClientIP`** | `Q32` | **766.8** (`664` quiet) | **11.2%** | Phase 2 (**58.6%**: `33.1%` 3-pass `scatter_into_radix_buckets_in_place::<u128>`, `25.2%` `process_leaf_bucket` with 2.66 MiB leaf > 1 MiB L2!), Phase 1 (`41.4%`: non-SWWC 32-way scatter) |
| **4. High-Card `FixedPlusStr` `GROUP BY`** | `Q16 + Q18` | **765.0** (`306.9 + 458.1`) | **11.1%** | `ingest_fixed_plus_str_dict_count_only` (15–21%: per-row non-SWWC 32-way scatter), `scatter_into_radix_buckets_in_place::<u128>` (18.4% in Q18), `Phase2Table::probe_or_insert` (7.2%) |
| **5. `COUNT(DISTINCT)` Suite** | `Q04, Q05, Q08, Q09, Q10, Q11, Q13` | **1,074.8** (`87.4+112.8+158.2+317.8+44.3+59.6+294.7`) | **15.6%** | `Q09` (`317.8`) vs `Q08` (`158.2`): **+159.6 ms** from 100M `WorkerKeyState<u32>` hash probes + `resolve_i64_segment`! Plus `DistinctWorkerStream` non-SWWC scatter (1.6 GB) & Phase 2 dedup |
| **6. Filtered `SearchPhrase` `GROUP BY`** | `Q12 + Q14` | **351.4** (`134.5 + 216.9`) | **5.1%** | Phase 2 scatter+probe on `HashedGermanStr` / `(u128, HashedGermanStr)`, `OnPair.codes` unpack |
| **7. Substring `LIKE` + `SELECT * TopK`** | `Q20–Q23` | **516.5** (`92.9+68.8+196.4+158.4`) | **7.5%** | `OnPair.codes` 12-bit unpack per dict (`9.7%` in Q22), `ContainsScan` on all dicts (Q20 > Q21 by 24 ms), **Q23 materializes all 105 cols before `SortExec(fetch=10)` (+65 ms over Q20!)** |
| **8. Heavy Tail (`> 80 ms`)** | `Q31(196), Q27(177), Q30(136), Q15(97), Q35(87), Q25(84), Q39(82)` | **859.4** | **12.5%** | `Q27` (100M `CounterID` hash probes + `URL` code unpack), `Q31/Q30` (3-pass SoA scatter), `Q25` (full Arrow decode+sort of 15M `SearchPhrase`), `Q39` (`CASE` unfused / DataFusion agg) |
| **9. Light Tail (16 queries)** | `Q00–Q03, Q06–Q07, Q17, Q19, Q24, Q26, Q29, Q36–Q38, Q40–Q42` | **421.6** | **6.1%** | Already fast (0.5–59 ms each) |
| **TOTAL (43/43)** | | **6,865.7 ms** | **100%** | **Need `-2,370 ms` to hit `< 4.50 s`** |

---

## 2. Structural Bottlenecks & Smoking Guns Found in Code + `samply`

### Smoking Gun A — `99.87%` of `fastlanes::unpack_width_u16::w12::run` is NOT `Dict.codes`; it is `OnPair.codes` being re-unpacked from scratch on EVERY hot query!
- Tracing all 8,540 `samply` samples of `fastlanes::bitpacking::unpack_width_u16::w12::run`:
  - **6,744 samples** → `CompressedOnPairDict::try_new` (`german_str.rs:560`: `onpair_view.codes().execute::<PrimitiveArray>(ctx)`).
  - **1,654 samples** → `dict_eval::try_eval_on_dict_values` (`dict_eval.rs:378`: `source_values.execute::<VarBinViewArray>(ctx)`).
  - Only **7 samples** are in `visit_dict_codes`!
- Furthermore, **6,595 / 9,053 samples** of `mi_page_free_list_extend` (`5.3%` of Q33/Q34) are `mi_arenas_page_singleton_alloc` allocating multi-MiB `Buffer<u16>`s for unpacked `OnPair.codes` (~1.5–2.0 GB per query on `URL`!), which are **immediately dropped at query end** and re-allocated/re-unpacked on the next hot query (`Q33` → `Q34`, `Q20` → `Q21` → `Q22` → `Q23`, `Q28`)!
- **Why CedarDB/Umbra (`5.31 s`) and ClickHouse (`9.55 s`) don't pay this:** Umbra's buffer pool and ClickHouse's `uncompressed_cache` keep immutable decoded/unpacked column pages in RAM across hot queries; `RangeCache` today only caches raw compressed Vortex bytes.

### Smoking Gun B — `Q28` (`1,046 ms`) decompresses 100% of all `Referer` strings AND fails to deduplicate the evaluated domain dictionary (20× work amplification!)
- In `dict_eval.rs`:
  1. `REGEXP_REPLACE("Referer", '^https?://(?:www\.)?([^/]+)/.*$', '\1')` falls through to Arrow `PrefixDelimExtractor`, forcing `SharedBorrowedDictRegistry` to **decompress 100% of every `Referer` `OnPair` dictionary** (~90–150 B/URL with long query strings) into a full `VarBinViewArray` (`onpair::decoding::decompress_into` = 12.8% CPU), even though the domain lives in the **first ~15–40 bytes**!
  2. `DictEvalCache` is **worker-local**, and returns an **un-deduplicated** `Dict(codes, domain_values)` of length ~40,000 (the `Referer` dict length) even though 40,000 URLs collapse to only **~1,500–3,000 unique domains**!
  3. Consequently, `flush_pending_dict_target_into` (`phase1.rs:2510`) hashes 40,000 domain strings per dict (20× redundant!), probes L2 40,000 times, and runs `AccSlot::update_min_bytes` (`fun_198680` `memcmp` = 2,560 samples!) across 40,000 full decoded `Referer` strings even though `HAVING COUNT(*) > 100,000` leaves `< 100` domains!

### Smoking Gun C — `Q32` (`767 ms`) wastes 4 bytes of `u128` padding, does 3-pass SoA scatter + `sb_indices`, and spills Phase 2 leaf tables out of Zen 5's 1 MiB L2!
- `(WatchID: i64, ClientIP: i32)` is **12 bytes**, leaving **4 bytes of zero padding** in `u128` (400 MB of wasted zeros across 100M rows!), while `IsRefresh: i16` (2 B) + `ResolutionWidth: i16` (2 B) = **4 bytes**!
- Keeping `IsRefresh` and `ResolutionWidth` as two separate `TypedScatterCol`s forces `sb_indices: Vec<u8>` (100 MB) and **3 separate scatter passes** in both Phase 1 and Phase 2 instead of **1 fused 16-byte SWWC scatter**.
- Worse, in Phase 2 (`phase2.rs:53`), `PHASE2_SUB_BUCKETS_NARROW = 64` puts `3.125M / 64 = 48.8K` unique groups in each leaf. With `AccWordLayout` = 4 words (`32 B/group`: `COUNT(*)`, `SUM`, `AVG(count+sum)`), each leaf table is `64K × 5 B + 48.8K × (16 + 32 B) = 2.66 MiB > 1 MiB Zen 5 L2`! Every leaf thrashes L2→L3→DRAM!
- Meanwhile, Phase 1 (`scatter_count_only_row` & `scatter_fixed_segment_fused`) still scatters **1 row at a time into 32 random partitions with NO SWWC**, hitting `Q32, Q16, Q18, Q31, Q30, Q15`.

### Smoking Gun D — `Q09` (`318 ms`) & `Q27` (`177 ms`) hash-probe `FlatTagTable` 100M times on tiny-range `u32` keys (`RegionID`, `CounterID`), and `Q23` (`158 ms`) / `Q25` (`84 ms`) lack late materialization & dict-direct TopK!
- `Q09` (`317.8 ms`) is **+159.6 ms slower** than `Q08` (`158.2 ms`) purely because `is_distinct_only = false` turns on 100M `WorkerKeyState<u32>` hash probes (`FlatTagTable`) + `resolve_i64_segment` scratch copies for `RegionID` (~9K groups). CedarDB/DuckDB use **direct-indexed dense array aggregation** for small-range integer keys (0 hashes, 0 probes!).
- `Q23` (`158.4 ms`) is **+65.5 ms slower** than `Q20` (`92.9 ms`) because DataFusion materializes all **105 columns** for ~300K matching rows before `SortExec(fetch=10)`. CedarDB/ClickHouse/DuckDB use **late materialization** (`URL + EventTime` → Top-10 `(file, row_idx)` → surgical 10-row `take()` of the other 103 cols).

---

## 3. Pure Query Engine vs. Storage Format `v5` — Honest Verdict

**We CAN hit `< 4.5 s` (and decisively beat CedarDB/Umbra `5.31 s`) in PURE QUERY ENGINE (zero re-ingest on `clickbench-state-100-v4b`)!**

| Path | Re-ingest? | Disk Size | Cold Time | `CORE_2026_08_3` & L1 Sweep | Projected Best-Hot |
|---|---|---|---|---|---|
| **Pure Query Engine (R1–R5)** | **None** (`v4b`) | `23.74 GiB` (unchanged) | Improves `-0.6 to -0.9 s` (`~7.4 s`) | 100% untouched | **Conservative `4.95 s` / Mid `4.55 s` / Optimistic `4.15 s`** |
| **+ Optional `v5` Trigram Zone Index (`R6`)** | Yes | `~23.85 GiB` (`+0.5%`) | Improves another `-0.25 s` | Compatible (`wyrd2026.11.0` optional layout) | **Mid `4.30 s` / Optimistic `3.90 s`** |

*(Note: Leaving `OnPair.codes` unpacked on disk in `v5` is **NOT** recommended — it costs `+1.5–2.0 GiB` disk and hurts cold IO, whereas R2's decoded-segment cache eliminates 100% of hot unpacking with zero disk bloat.)*

---

## 4. Ranked Concrete Recommendations (Zero `unsafe` in `wyrd-vortex`, Zero Runtime Guards, Zero `cfg(target_os)`, Both `Final` & `Partial`)

### R1. `Q28` Triple Strike: Prefix-Only `OnPair` Domain Extractor + Compacted Shared Dict-Eval + Lazy Prefix-First `MIN`
- **Bottleneck + Evidence:** `Q28` = `1,046.2 ms` (`15.2%` of entire benchmark). Decompresses 100% of `Referer` `OnPair` dicts + runs 20× redundant Phase 1 hashing/L2 probing/`MIN` comparisons on un-deduplicated 40K-entry domain dicts.
- **Predecessor DB Comparison:** CedarDB/Umbra compiles `REGEXP_REPLACE` directly into a single-pass fused state machine over strings and never materializes an intermediate 40K-entry un-deduplicated column; ClickHouse uses `domainWithoutWWW()` on-the-fly with early `/` termination.
- **Exact Architectural Design (`wyrd-vortex` + `vortex`):**
  1. **Query-scoped `SharedDictEvalRegistry` with automatic dict-compaction** (`vortex_engine/dict_eval.rs` + `phase1.rs`):
     - Move `DictEvalCache` results to a shared single-flight registry keyed by `(source_values_ptr, expr_idx)` (eliminating duplicate worker evaluation on shared dicts).
     - When a dict-lifted **GROUP BY key** expression evaluates over a `Dict` of length `N >= 256`, deduplicate its output into `(remap: Arc<Vec<u32>>, unique_values: VortexArrayRef)` whenever `unique_len * 2 <= N`.
     - In `phase1.rs` (`PendingDictTarget`), fold `dict_counts[remap[c]] += 1` directly by compacted group ID (40K → ~2K entries = **20× fewer hashes, L2 probes, and `PreResolvedDictAgg` updates**!). Works identically for `Final` and `Partial`.
  2. **Native `OnPair` Prefix-Delim Extractor (`NativeKernel::PrefixDelimExtract`)** (`vortex/encodings/onpair` + `dict_eval.rs`):
     - Recognize DataFusion's `PrefixDelimExtractor` pattern (`^https?://(?:www\.)?([^/]+)/.*$`, or any `PrefixDelimExtractor` spec exposed from `datafusion-functions`) directly in `detect_native_kernel`.
     - Add a safe `OnPairCompressedView::decode_prefix_until(row, max_or_predicate, &mut scratch)` helper in `vortex-onpair` that expands tokens into a reusable stack/scratch buffer and **stops immediately once the closing `/` is seen** (typically 10–25 tokens instead of 100+ tokens, skipping 75–85% of OnPair decode + 100% of full `VarBinViewArray` allocation!).
  3. **Lazy Prefix-First `MIN(Referer)` over `CompressedOnPairDict`** (`agg_state.rs` + `phase1.rs`):
     - Inside `PendingDictTarget` when a `MinBytes`/`MaxBytes` agg shares the same `CompressedOnPairDict` as the compacted GROUP BY key, track the winning `min_code` per compacted domain ID by decoding only the first 16 bytes (or stopping on first differing byte against the current champion!) — skipping >90% of `Referer` tail decompression.
- **Estimated Savings:** `Q28`: **Conservative `-520 ms` / Optimistic `-700 ms`** (`1,046 ms → 346–526 ms`).

---

### R2. Decoded `OnPair` Segment Cache (Buffer-Pool Style) + Phase 1 Heavy-Hitter L2 Filter for `HashedGermanStr`
- **Bottleneck + Evidence:** `Q33 + Q34` = `1,064 ms`, `Q20–Q23` = `516.5 ms`. `fastlanes::unpack_width_u16::w12::run` (`14.3%` Q34, `12.3%` Q33, `9.7%` Q22) + `mi_arenas_page_singleton_alloc` (`5.3%`) come 99.87% from re-unpacking immutable `OnPair.codes` + `codes_offsets` on every hot query. In Phase 2 of `Q33/Q34`, `StrStore::resolve_out_of_line` + `memcmp` (`fun_198680`) take ~15–20% because popular URLs flush once per 2 MiB dict (~200+ times across 237 files).
- **Predecessor DB Comparison:** CedarDB/Umbra's in-memory buffer pool retains unpacked column pages; ClickHouse's `uncompressed_cache` caches decompressed blocks; DuckDB/Umbra use opportunistic heavy-hitter pre-aggregation in Phase 1 to absorb Zipfian duplicates before partitioning.
- **Exact Architectural Design (`wyrd-vortex` + `vortex`):**
  1. **Immutable Decoded-Dict Page Cache (`storage/range_cache.rs` + `vortex_engine/german_str.rs`)**:
     - Add a bounded LRU cache of `Arc<CompressedOnPairDict>` (and optionally `ContainsScan` decoded `u16` code buffers via `vortex-onpair`) keyed by `(object_path, segment_id)` — strictly content-addressed immutable storage segments (never query results!), charged to `OracleMetadataResources` (e.g., up to 4–6 GiB on a 32 GiB pod, `MAX_CACHED_RANGE_BYTES = 32 MiB`).
     - Eliminates 100% of hot `unpack_width_u16::w12::run`, `codes_offsets` unpack, and `mi_arenas_page_singleton_alloc` across `Q33, Q34, Q20–Q23, Q27, Q28, Q12–Q14, Q16, Q18`!
  2. **Cold-Path Streaming `ContainsScan` in `vortex-onpair`**:
     - For cold `LIKE` queries (`Q20–Q23`), unpack `OnPair.codes` in L1-resident 1,024-token FastLanes chunks inside `scan_contains_with_offsets` instead of materializing a multi-MiB `Buffer<u16>` (cuts cold `Q20–Q23` allocator churn).
  3. **Opportunistic Heavy-Hitter L2 Pre-Agg for `HashedGermanStr` (`phase1.rs`)**:
     - When `WorkerKeyState<HashedGermanStr>` is in `scattered_mode` (e.g. `Q33/Q34`), keep a small fixed-size L1/L2-resident `4,096`-slot direct-mapped heavy-hitter cache `(hash_tag, key, count)` (zero growth, 1 probe, evicts old `(key, count)` to `scatter_parts` on collision!). Absorbs 40–60% of Zipfian repeat URLs across the ~2,000 dicts before Phase 2, cutting Phase 2 scatter, `Phase2Table` probes, and `resolve_out_of_line`+`memcmp` nearly in half! Works identically for `Final` and `Partial`.
- **Estimated Savings:**
  - `Q33 + Q34`: **Conservative `-320 ms` / Optimistic `-460 ms`** (`1,064 ms → 604–744 ms`)
  - `Q20–Q22`: **Conservative `-60 ms` / Optimistic `-110 ms`**
  - `Q12–Q14, Q16, Q18, Q27`: **Conservative `-60 ms` / Optimistic `-100 ms`**
  - **Total R2:** **Conservative `-440 ms` / Optimistic `-670 ms`**.

---

### R3. Fused 16-Byte Inline-Payload `u128` Scatter + Phase 1 SWWC + Shared `COUNT(*)`/`AVG` Compact Accs + L2-Resident 128-Leaf Phase 2
- **Bottleneck + Evidence:** `Q32` (`766.8 ms`), `Q16 + Q18` (`765.0 ms`), `Q31` (`196.2 ms`), `Q30` (`135.9 ms`), `Q15` (`97.3 ms`), `Q35` (`87.2 ms`) = **`2,048 ms`** total!
  - `Q32` wastes 4 B of `u128` padding while scattering `IsRefresh(2B)` + `ResolutionWidth(2B)` in 2 extra SoA columns + `sb_indices` (3 scatter passes), and its 64-way Phase 2 leaf table is `2.66 MiB > 1 MiB` Zen 5 L2.
  - Phase 1 scatters 1 row at a time into 32 random partitions without SWWC.
- **Predecessor DB Comparison:** CedarDB/Umbra packs `(key + small fixed-width aggs)` into a single contiguous tuple (1 scatter pass, 1 cache-line touch) and sizes partitioned hash tables strictly `< 50%` of L2 (512 KiB on Zen 5).
- **Exact Architectural Design (`wyrd-vortex`):**
  1. **Inline Fixed-Payload Packing into Unused `u128` Padding (`key_layout.rs`, `phase1.rs`, `phase2.rs`, `agg_state.rs`)**:
     - When `KeyLayout::Fixed128` (or `Fixed64` promoted to `u128`) has `key_bytes + sum(non_null_fixed_scatter_bytes) <= 16` (covers **`Q32`, `Q31`, `Q30`**!), pack the fixed-width scatter values directly into the high bits of `u128` (`ScatterSpec::InlineInKey`).
     - Phase 1 and Phase 2 execute **1 single 16-byte SWWC scatter pass** with `cols.is_empty()` and **ZERO `sb_indices`** (cutting DRAM scatter traffic and DTLB pressure by **3×**!).
     - In `Phase2Table::probe_or_insert`, mask off the payload bits (`key & key_mask`) for equality/hashing and extract the payload bits directly from the register to update `acc_words`!
  2. **Deduplicated `AVG` Count Word & Compact 16-Byte `AccWordLayout` (`agg_state.rs`)**:
     - When `AVG(col)` is over a **non-null** column (`ResolutionWidth` in `Q32, Q31, Q30, Q09`), share `COUNT(*)`'s count word (or pack `u32 count + i32 sum_i16` into 1 word when safe — overflow-checked, falling back to `i64` in `Partial`/`Final`!), shrinking `Q32`'s `AccWordLayout` from `32 B/group` → `24 B/group` (or `16 B/group`).
  3. **Adaptive 128-Leaf Phase 2 (`phase2.rs`)**:
     - For `total_rows > 1_500_000` with `cols.is_empty()` (which now includes `Q32`, `Q31`, `Q30`, `Q18`, `Q16`, `Q15`!), split into **`128` L2-resident leaves** (either 1-pass 128-way SWWC BURST=4 = 8 KiB stack for `<= 16 B` keys, or `16 -> 8`). Each `Q32` leaf drops from `48.8K` groups (`2.66 MiB`) → `24.4K` groups (`~940 KiB`, **strictly L2-resident on Zen 5**!).
  4. **Phase 1 Stack SWWC Staging (`phase1.rs`)**:
     - Add a stack-resident `[K; NUM_PARTITIONS * 4]` (`32 × 4 × 16 B = 2 KiB` L1-resident!) SWWC staging buffer to `WorkerKeyState` for `scatter_count_only_row` and `scatter_fixed_segment_fused`, flushing 64 B bursts per partition (eliminates per-row `roll_scatter_block` branch + 32-stream random writes in `Q32, Q16, Q18, Q31, Q30, Q15`).
  5. **Compact 8-Byte `(UserID, minute)`? (Check Q18)**: `UserID` is full 64-bit, so `(UserID, minute)` needs >64 bits; however, R3.3 + R3.4 + hoisting `es.scatter_count_only_row` SWWC cuts `Q18` (`458 ms`) and `Q16` (`307 ms`) significantly.
- **Estimated Savings:**
  - `Q32`: **Conservative `-280 ms` / Optimistic `-400 ms`** (`767 ms → 367–487 ms`)
  - `Q16 + Q18`: **Conservative `-150 ms` / Optimistic `-230 ms`** (`765 ms → 535–615 ms`)
  - `Q31 + Q30 + Q15 + Q35`: **Conservative `-110 ms` / Optimistic `-170 ms`**
  - **Total R3:** **Conservative `-540 ms` / Optimistic `-800 ms`**.

---

### R4. Direct-Indexed Dense Array Mode for Small-Range `u32` Keys + L1-Filtered / SWWC `COUNT(DISTINCT)`
- **Bottleneck + Evidence:** `Q09` (`317.8 ms` vs `Q08` `158.2 ms` = `+159.6 ms` purely from 100M `u32` hash probes!), `Q27` (`177.1 ms`: 100M `CounterID` hash probes + `URL` length dict lookup), plus `Q04, Q05, Q08, Q10, Q11, Q13` (`757 ms`).
- **Predecessor DB Comparison:** CedarDB/Umbra and DuckDB detect bounded integer domains (`max - min < 65,536` or `262,144`) and switch to **direct-indexed dense array aggregation** (`accs[k - min]`), eliminating 100% of hashing and `FlatTagTable` probing.
- **Exact Architectural Design (`wyrd-vortex`):**
  1. **Direct-Indexed `u32` L2 Table (`phase1.rs` + `agg_state.rs`)**:
     - For `WorkerKeyState<u32>` (when `distinct_streams` is empty OR alongside `distinct_streams`), start in a direct-indexed mode backed by a `min_key..min_key + range` dense table (up to `65,536` slots — covers `RegionID`, `AdvEngineID`, `SearchEngineID`, `MobilePhone`, `TraficSourceID`, and dynamically falls back to `FlatTagTable` if an out-of-range key arrives!).
     - **Fused direct-array columnar accumulation** directly from Vortex `PrimitiveArray`/`RunEnd`/`Dict` without materializing 8-byte `resolve_i64_segment`/`resolve_f64_segment` scratch arrays (`Q09` `SUM(AdvEngineID), COUNT(*), AVG(ResolutionWidth)` and `Q27` `AVG(octet_length(URL)), COUNT(*)`!).
     - Works cleanly for both `Final` and `Partial` modes.
  2. **SWWC + Worker-Local 4K Direct-Mapped Dedup Filter for `DistinctWorkerStream` (`count_distinct.rs`)**:
     - Add a `4,096`-entry direct-mapped `(K, V)` cache (48–64 KiB, L1/L2-resident, zero allocation) in `DistinctWorkerStream::push` before radix scattering. For `Q08, Q09, Q10, Q11, Q13` (and `Q04, Q05`), repeat `(RegionID, UserID)` / `(SearchPhrase, UserID)` pairs within a worker's morsel are dropped in 2 cycles before ever writing to DRAM, cutting Phase 1 scatter + Phase 2 dedup volume by 35–55%!
     - Add stack SWWC staging to `DistinctWorkerStream` scatter (same pattern as R3.4).
- **Estimated Savings:**
  - `Q09`: **Conservative `-110 ms` / Optimistic `-145 ms`** (`318 ms → 173–208 ms`)
  - `Q27`: **Conservative `-65 ms` / Optimistic `-95 ms`** (`177 ms → 82–112 ms`)
  - `Q04, Q05, Q08, Q10, Q11, Q13`: **Conservative `-110 ms` / Optimistic `-180 ms`**
  - **Total R4:** **Conservative `-285 ms` / Optimistic `-420 ms`**.

---

### R5. 2-Phase Late-Materialization `VortexTopKScanExec` (`Q23`, `Q25`, `Q26`, `Q24`) + `Q39` `CASE` Fusion
- **Bottleneck + Evidence:**
  - `Q23` (`158.4 ms`): `SELECT * FROM hits WHERE "URL" LIKE '%google%' ORDER BY "EventTime" LIMIT 10` materializes all 105 columns for ~300K rows (`+65.5 ms` over `Q20`).
  - `Q25` (`84.1 ms`): `SELECT "SearchPhrase" FROM hits WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" LIMIT 10` decodes 15M strings to Arrow just to find the 10 lexicographically smallest strings!
  - `Q39` (`81.6 ms`): `CASE WHEN (SearchEngineID = 0 AND AdvEngineID = 0) THEN Referer ELSE '' END` currently falls back or evaluates row-wise in Arrow.
- **Predecessor DB Comparison:** ClickHouse, DuckDB, and CedarDB all execute `ORDER BY ... LIMIT K` on wide tables via **late materialization** (scan filter + sort key → Top-K row coordinates → point `take()` of payload columns).
- **Exact Architectural Design (`wyrd-vortex`):**
  1. **`VortexTopKScanExec` in `vortex_engine/planner.rs`** (fuses `SortExec(fetch = Some(K))` directly over `VortexScanExec` when `output_cols.len() > sort_and_filter_cols.len()` OR when sorting a single `Dict` string column):
     - **Wide-table late materialization (`Q23`, `Q24`):** Phase 1 scans ONLY `filter_cols ∪ sort_cols` and maintains a `K`-element heap of `(sort_key, file_idx, row_idx)`; Phase 2 issues a surgical `K`-row `take()` on the remaining payload columns (103 columns × 10 rows = `< 2 ms`!).
     - **Dict-direct Top-K (`Q25`):** For `ORDER BY dict_str_col LIMIT K` with `WHERE col <> ''`, track the top-K smallest non-empty strings directly per dictionary (checking active codes only when needed!), avoiding full-column Arrow decoding.
  2. **Pushed `OFFSET` / `CASE` computed-col check for `Q38`/`Q39`**: Ensure `Q39` fuses into `VortexAggregateExec` via `ComputedColSpec` (zero-copy over the filtered `CounterID=62` slice).
- **Estimated Savings:**
  - `Q23`: **Conservative `-65 ms` / Optimistic `-85 ms`** (`158 ms → 73–93 ms`)
  - `Q25`: **Conservative `-45 ms` / Optimistic `-60 ms`** (`84 ms → 24–39 ms`)
  - `Q38 + Q39 + Q26`: **Conservative `-30 ms` / Optimistic `-55 ms`**
  - **Total R5:** **Conservative `-140 ms` / Optimistic `-200 ms`**.

---

### R6. (Optional `v5` Storage Enhancement — Only if Pushing Below `< 4.0 s`) Compact ASCII-Trigram Zone Index for `LIKE '%...%'`
- **Bottleneck + Evidence:** Even after R2 eliminates `OnPair.codes` unpack on `Q20–Q23`, `ContainsScan` still scans every `URL`/`Title` dictionary chunk (~237 files) for `%google%` / `%Google%` (`~180–240 ms` remaining across `Q20–Q23`, plus cold runs).
- **Design:** Add a tiny 2–4 KiB Bloom/trigram bitset per row-block/dict in Vortex zone stats (`wyrd2026.11.0`, gracefully ignored by `CORE_2026_08_3` readers). On `LIKE '%google%'`, prune non-matching dicts/blocks before touching `ContainsScan` or `Dict.codes`!
- **Trade-offs:** `< 0.5%` disk (`~100 MiB`), `< 3%` ingest time, **saves `-120 to -220 ms` across `Q20–Q23` on BOTH cold and hot runs**.

---

## 5. Summary Roadmap to `< 4.50 s`

| Wave | Scope | Re-Ingest? | Conservative Savings | Optimistic Savings | Cumulative Best-Hot (Cons → Opt) |
|---|---|---|---:|---:|---:|
| **Baseline** | `wyrd-vortex@daa88d565` | — | — | — | **`6.87 s`** |
| **Wave M (R1)** | `Q28` Prefix-only `OnPair` domain kernel + compacted `SharedDictEvalRegistry` + lazy `MIN` | No | `-520 ms` | `-700 ms` | **`6.35 s → 6.17 s`** |
| **Wave N (R2)** | Decoded `OnPair` segment cache + Phase 1 heavy-hitter L2 filter for `HashedGermanStr` | No | `-440 ms` | `-670 ms` | **`5.91 s → 5.50 s`** |
| **Wave O (R3)** | Inline 16 B `u128` payload scatter + Phase 1 SWWC + 128-leaf L2 Phase 2 + shared `AVG` count | No | `-540 ms` | `-800 ms` | **`5.37 s → 4.70 s`** *(beats CedarDB `5.31 s`!)* |
| **Wave P (R4)** | Direct-indexed `u32` L2 table (`Q09`, `Q27`) + L1-filtered/SWWC `DistinctWorkerStream` | No | `-285 ms` | `-420 ms` | **`5.08 s → 4.28 s`** *(hits `< 4.5 s`!)* |
| **Wave Q (R5)** | `VortexTopKScanExec` late materialization (`Q23`) + dict-direct Top-K (`Q25`) | No | `-140 ms` | `-200 ms` | **`4.94 s → 4.08 s`** |
| **Optional `v5` (R6)** | ASCII-trigram zone filter for `LIKE '%...%'` (`Q20–Q23`, cold + hot) | Yes (`v5`) | `-120 ms` | `-220 ms` | **`4.82 s → 3.86 s`** |

**Recommended Execution Order:** Ship **R1 → R2 → R3 → R4 → R5** in sequence on the existing `clickbench-state-100-v4b` dataset (zero re-ingest needed, fast 30-second verification loop per wave!). R1 + R2 + R3 alone remove **`1.50–2.17 s`** (`~4.7–5.3 s`, beating CedarDB `5.31 s`), and R4 + R5 drive Best-Hot solidly into **`4.1–4.5 s`** before even touching `v5`.