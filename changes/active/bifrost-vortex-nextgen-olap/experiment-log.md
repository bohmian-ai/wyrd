# Wyrd Bifrost Performance Experiment Log (Target: `<= 4.5 s` Best-Hot)

**North Star:** Beat ClickHouse (`9.55 s`) and CedarDB/Umbra (`5.31 s` #1 on `c6a.4xlarge`, `tuned = no`) on raw general-purpose OLAP throughput (`43/43` strict `--verify`, zero benchmark hacks, full distributed Oracle compatibility) AND maintain **7/7** sweep over optimized Parquet on L1 `benchmark:l1:bifrost-reads`.
**Local 16-vCPU 9950X Targets:** Milestone 1 `< 10.0 s` → Milestone 2 `<= 7.0 s` → Stretch `<= 4.5 s`.

---

## Measured Experiment History

| Wave / Experiment | Commit (`wyrd-vortex` / `df` / `vortex`) | ClickBench 100M Best-Hot | ClickBench Geomean | L1 `bifrost-reads` (vs Parquet) | Verdict & Diagnosis |
|---|---|---:|---:|---|---|
| **Baseline (Wave 1, 228 files)** | pre-Forge | `~26+ s` | `199.3 ms` | 5/7 | Fragmented 228 files + `TwoLevelMergeHub` `O(256×N)` bug. |
| **Forge 2 GiB BinPack + Wave 2** | `bd14c6a34` / `47678c1342` / `806f3f29f` | **`19.06 s`** | `169.0 ms` | 6/7 | Compacted 228 → 7 files + `OnPair::ContainsScan`. |
| **Wave 4b** | `63b2bd188` / `3b4854d78` / `f237b21ee` | **`17.42 s`** | `119.0 ms` | 6/7 | Fixed-width radix promotion gate + `RangeCache` fix. |
| **Wave 5** | `922343343` / `005c5051e` / `87831634c` | **`16.80 s`** | `104.0 ms` | **7/7 SWEEP** (`ui-sql-c8: 520.6 p/s`) | `GroupValuesPackedU128` + `CompiledSchemaPlan` + plan caches. |
| **Wave 6–9b** | `114d1c61e` / `fc5476c09` / `73b2dd1ed` | **`15.12 s`** | `98.6 ms` | *7/7 maintained* | Progressive zone-map pruning, lazy `Final` memory reg, 512-bucket L3 `DirectRadix`, AES-NI hashing. |
| **Wave 11e (CURRENT RECORD)** | `f03ee5ba3` / `fc5476c09` / `6bfb84cee` | **`14.71 s`** *(Run 1 `--verify`: `14.85 s`, in-process cold `16.89 s`; Run 2: `14.71 s`)* | **`98.4 ms`** | *7/7 maintained* | **KEPT.** `VortexSource::open_scan_batches` + fused morsel-driven `VortexAggregateExec` ROF (`Q16: 769 ms`, `Q18: 1,313 ms`, `Q32: 1,340 ms`). |
| **Wave 12d (REJECTED — REGRESSED)** | `a6622f501` / `d2828f245` / `6e5628f6e` | `18.18 s` *(regressed `+3.47 s` vs W11e; in-process cold `23.14 s`; 43/43 `--verify` PASS)* | `107.3 ms` | *not run* | **DIAGNOSED & REVERTED `vortex_agg.rs` (kept DF/Vortex primitives):** `PHASE1_STR_L2_FLUSH_ENTRIES = 16_384` cleared & flushed `l2_table` every 16K unique keys, double-copying `>12B` strings (`l2_table.arena → parts[p].arena`) and failing to deduplicate across flushes (`Q12: 274→412 ms` +51%, `Q16: 769→904 ms` +18%, `Q17: 544→650 ms` +20%, `Q18: 1,313→1,687 ms` +29%, `Q32: 1,340→1,449 ms` +8%; only `Q36: 75→54 ms`, `Q37: 39→27 ms` improved). Restored Wave 11e `vortex_agg.rs` while keeping `datafusion@d2828f245` (`FlatTagTable`, `prefetch_slice_element`, `LocalByteHasher`) and `vortex@6e5628f6e` (`OnPairCompressedView`, `unpack_primitive_chunks`). |
| **Wave 13a (Query Engine on old `clickbench-state-100-tuned`)** | `59b8b7ff8` / `dc78312d0` / `8d79d3fd4` | `19.05 s` *(43/43 `--verify` PASS; Cold `25.38 s`; **wins**: `Q17: 544→157 ms`, `Q04: 341→243 ms`, `Q13: 741→611 ms`, `Q36/Q37 -36%`; **regressions**: `Q33/Q34 +2.75 s`, `Q18/Q16 +1.31 s`, `Q35 +0.33 s`, `Q08/Q09 +0.21 s`)* | `105.3 ms` | *not run* | **DIAGNOSED ALL 4 REGRESSIONS:** 256 per-worker `shards` thrashed L2/L3 on `Q16/Q18/Q33/Q34`; `SingleInt32` fused `Q35` without scatter; `Q08/Q09` scattered 100M un-deduped pairs. |
| **Wave 13b (A/B on new `clickbench-state-100-v2`: 2 MiB `Dict(OnPair)`)** | `59b8b7ff8` / `dc78312d0` / `8d79d3fd4` | `16.03 s` *(**`-3.02 s` from storage alone!** 43/43 `--verify` PASS; Cold `19.79 s`; **Compaction:** `592.39 s` `-8.1%` faster, `21.88 GiB` `-14.6%` smaller, 6 files!)* | **`85.6 ms`** (*NEW RECORD! -13% vs W11e*) | *not run* | **MASSIVE STORAGE + `SharedForwardScalarFnKernel` WINS:** `Q20: 168→68.6 ms` (2.45×), `Q21: 170→86.0 ms` (2.0×), `Q27: 205→146 ms` (-29%), `Q29: 33→23.5 ms` (-29%), `Q32: 1,340→1,253 ms` (NEW RECORD), `Q33: 3,432→2,067 ms` (-1.37 s), `Q36: 75→24.6 ms` (3.1×), `Q37: 39→15.8 ms` (2.5×), `Q38: 31→9.8 ms` (3.2×), `Q39: 73→38.1 ms` (1.9×), `Q17: 544→140.6 ms` (3.9×), `Q04: 341→232 ms` (-32%). Top remaining sinks: `Q33/Q34` (4.26 s), `Q16/Q18` (3.37 s), `Q28` (1.47 s), `Q32` (1.25 s), `Q08/Q09/Q13` (1.67 s), `Q35` (0.45 s), `Q22` (0.39 s). |
| **Wave 14 (on `clickbench-state-100-v2`)** | `5ee994c4b` / `dc78312d0` / `40a0545df` | `18.40 s` *(43/43 `--verify` PASS; `Q04: 84.2 ms` 4.05×, `Q08: 175.9 ms` 2.74×, `Q09: 248.2 ms` 1.75×, `Q21: 67.4 ms` 2.52×; `Q33+Q34` regressed `+3.89 s` due to `ChunkedArray` bypass)* | `82.9 ms` | *not run* | `samply` exposed `ChunkedArray` bypassing all Dict/OnPair fast paths (`>50%` CPU). |
| **Wave 15 (on `clickbench-state-100-v2`)** | `d730c68eb` / `dc78312d0` / `40a0545df` | `15.33 s` *(43/43 `--verify` PASS; Cold `18.78 s`; `Q33+Q34 -2.59 s`, `Q28: 1,283 ms`, `Q35: 292 ms`)* | `81.1 ms` | *not run* | Per-query `samply` caught `opener.rs:1255` (`Utf8View == Utf8` -> `false`) disabling `VortexScanBatch::Vortex` on all string queries, plus `Q32`/`Q16`/`Q18` fixed-width bugs. |
| **Wave 16 (NEW RECORD)** | `7ad92660d` / `dc78312d0` / `e58ae39ba` | `14.14 s` *(43/43 `--verify` PASS; Cold `18.38 s`; `Q18: 902.5 ms`, `Q16: 647.4 ms`)* | `78.6 ms` | *not run* | `samply` caught `CastExpr(Column, Utf8View)` in `opener.rs:1159` keeping `VortexScanBatch::Vortex` off for strings. |
| **Wave 17 (NEW ALL-TIME RECORD!)** | `1970dd9b9` / `dc78312d0` / `01d730951` | **`12.87 s`** *(**NEW RECORD! `-1.27 s` vs W16, `-1.84 s` vs W11e!** 43/43 `--verify` PASS; Cold **`17.81 s`** record; **`Q17: 45.3 ms` 12.0×!**, **`Q32: 1,145 ms` (`-233 ms`!)**, **`Q33+Q34: 3,930 ms` (`-1,172 ms`!)**, **`Q16: 593 ms`**, **`Q18: 878 ms`**, **`Q04: 99.3 ms`**, **`Q08: 192 ms`**, **`Q12: 326 ms`**)* | **`75.9 ms`** (*NEW ALL-TIME RECORD! -22.9% vs W11e*) | *not run* | **`VortexScanBatch::Vortex` FINALLY FIRED ON STRINGS + 32 B `Q32` SLOTS!** |
| **Wave A (Orthogonal Engine v1)** | `19ef90bb3` / `0426ac5bb` / `01d730951` | `18.90 s` *(43/43 `--verify` PASS; Cold `23.40 s`; **wins**: **`Q15: 567→230.3 ms` 2.46×!**, **`Q35: 483→202.0 ms` 2.39×!**, **`Q33: 2,012→1,787.8 ms`**; **regressions**: `Q05: 421→2,575 ms`, `Q17: 45→1,219 ms`, `Q18: 878→1,519 ms` [pre-Wave B], `Q04/08/09 +760 ms`, `Q16 +492 ms`, `Q32 +351 ms`, `Q34 +259 ms`)* | `112.0 ms` | *not run* | **100% DIAGNOSED VIA `samply` (Lesson 15):** `Q33/Q34` re-hashed 85B strings 3× (`37-42.5% hash_bytes_aesni`) + `Q34` decoded 18M rows (`20% decode_german_str_array`); `Q05` scattered 100M un-deduped dict strings (`28.4% dedup`); `Q17` missed `unordered_limit` matcher; `Q32` scattered `i32` via `push_opt` (`13.1%`) instead of non-null `i16`; `Q09` called `get_or_decode_prim` per row (`6.9%`). |
| **Wave A.2 (NEW ALL-TIME RECORD!)** | `a0c7aa518` / `0426ac5bb` / `01d730951` | **`12.63 s`** *(**NEW RECORD! `-6.27 s` vs Wave A, beats Wave 17 `12.87 s` BEFORE Wave B/C/D!** 43/43 `--verify` PASS; Cold **`15.90 s`** `-1.91 s` record!; **`Q33: 985.4 ms`**, **`Q34: 963.5 ms`** [`Q33+Q34 -1.98 s`!], **`Q16: 578.9 ms`**, **`Q12: 208.6 ms`**, **`Q13: 402.1 ms`**, **`Q35: 183.9 ms`**, **`Q15: 306.2 ms`**, **`Q29: 65.0 ms`**, **`Q05: 2,575→656.1 ms`**, **`Q17: 1,219→254.2 ms`**)* | `89.0 ms` | *not run* | **Orthogonal engine already beats the 18.4K-line monolith while `Q18` (`1,437 ms`) and `Q28` (`1,255 ms`) are still unfused (Wave B)!** |
| **Wave B (NEW ALL-TIME RECORD!)** | `02bebf63e` / `0426ac5bb` / `01d730951` | **`11.77 s`** *(**NEW RECORD! `-0.86 s` vs WA.2, `-1.10 s` vs W17!** 43/43 `--verify` PASS; Cold **`15.90 s`**; **`Q33: 928.5 ms`**, **`Q34: 886.5 ms`** [`Q33+Q34: 1,815 ms` vs `3,930 ms` W17!], **`Q18: 863.3 ms`** (`-574 ms`), **`Q16: 523.1 ms`**, **`Q32: 1,496.6 ms`** (`-207 ms`), **`Q35: 164.1 ms`**, **`Q12: 200.9 ms`**, **`Q13: 388.9 ms`**, **`Q14: 315.6 ms`**, **`Q29: 60.6 ms`**; surprise: `Q28` `1,470.5 ms`)* | `89.1 ms` | *not run* | **Orthogonal engine dominates W17 (`11.77 s` vs `12.87 s`); deleted legacy `vortex_agg.rs` in Wave C.** |
| **Wave C (on `clickbench-state-100-v3`)** | `2b1f79636` / `0426ac5bb` / `32af0c7ee` | `12.32 s` *(43/43 `--verify` PASS; Cold `15.91 s`; **Compaction:** **`566.50 s`** `-4.4%` faster than `v2` `592.39 s`, `13.4 GiB` live across 6 files vs `10.95 GiB` `v2` [`+22.4%` from `512 B` Zstd threshold]; **wins:** `Q18: 825.6 ms` record, `Q23: 133.7 ms`, `Q09: 517.7 ms`, `Q12: 200.4 ms`, `Q35: 162.3 ms`; `Q33/Q34`: `1,143 / 1,076 ms`, `Q28`: `1,461 ms`)* | `94.2 ms` | *not run* | **100% DIAGNOSED VIA `samply`:** (1) `redecode_mixed_compressed_phase1` fired on `Q33/Q34` because rare small non-`OnPair` (`FSST`/`VarBinView`) tail chunks flipped `CompressedDictMode::Mixed`, disabling zero-decompression for 99.9% of rows! (2) `512 B` Zstd threshold added `+2.4 GiB` disk with zero `Q22` win (`475 ms` vs `473 ms`). (3) `Q28` (`30.2% WorkerKeyState`) overflowed the 16K L2 table and permanently switched to raw scatter on power-law domains instead of keeping a fixed-size L2 heavy-hitter cache. |
| **Wave C.2 (REJECTED — REGRESSED)** | `d06fbfddf` / `0426ac5bb` / `32af0c7ee` | `14.53 s` *(regressed `+2.76 s` vs Wave B `11.77 s`; Cold `18.05 s`; 43/43 `--verify` PASS; `v3` `24.55 GiB` vs `v2` `21.88 GiB`; `Q15 +152 ms`, `Q16 +342 ms`, `Q18 +404 ms`, `Q33/34 +914 ms`, `Q35 +127 ms`, `Q22 +169 ms`)* | `106.2 ms` | *not run* | **TWO HYPOTHESES CLEANLY FALSIFIED (Lessons 16 & 17):** (1) `DirectMappedL2Cache` evicted 70–95% of high-card keys into 40–56 B `FlushedPart` entries (2–4× more DRAM traffic than raw `Scattered`!); (2) Training `SharedOnPairParsers` on ONLY the first 256 KiB of a `CounterID`-sorted table trained exclusively on `CounterID=1`'s domain vocabulary, bloating compacted files `+2.67 GiB` and slowing `Q20–Q22`. Revert both back to Wave B's `11.77 s` record + `v2` (`10.95 GiB`), keeping `vortex_agg.rs` deletion! |

---

## Lessons Learned & Structural Opportunities (Updated Every Wave)

### Lesson 1 (Wave 12d → Refined in Wave 13a): Why 1 L2-Resident Table Beats 16 Per-Worker Shards on High-Card Composite Keys
- **Original Hypothesis (Wave 12d):** We blamed `PHASE1_STR_L2_FLUSH_ENTRIES = 16_384` for Wave 12d's `Q16/Q18` slowdown.
- **Wave 13a Disproof:** Wave 11e (`f03ee5ba30`, `14.71 s`) **already used `PHASE1_STR_L2_FLUSH_ENTRIES = 16_384`**! When Wave 13a replaced it with 16 per-partition `LocalStrHashTable`s per worker (`16 × 16 = 256` growing tables), `Q18` blew up from `1,313 → 2,348 ms` (`+1,035 ms`!) and `Q16` from `769 → 1,041 ms` (`+272 ms`!) because 256 hash tables completely thrash L2/L3 cache on every insert!
- **True Guiding Principle:**
  - Keep **1 L2-resident pre-agg table per worker** (fits inside Zen 5's 1 MiB L2 cache!) for composite string keys — NEVER 16 growing tables per worker!
  - Better yet, **split `SearchPhrase == ""` (88% of rows) into a pure fixed-width integer table** (`i64` / `(i64, i32)`) so 88M rows never touch a string table or arena at all!

### Lesson 4 (Wave 13a): Never Fuse Unbounded High-Cardinality `SingleInt32` (`Q35`) Without Adaptive Direct-Scatter
- **Measured Outcome:** `Q35` (`GROUP BY ClientIP`, 25M distinct `i32`s) regressed `279 → 609 ms` (`+330 ms`) when fused into `KeyShape::SingleInt32` because `SingleInt32` lacked adaptive 32-way direct scatter (unlike DataFusion's 512-bucket `DirectRadix`).
- **Guiding Principle:** Only fuse `SingleInt32` when it either has `COUNT(DISTINCT)` or uses adaptive direct-scatter for high-cardinality non-dict `Int32` columns.

### Lesson 5 (Wave 13a): Always Consecutive-Run Dedup Sorted Columns Before Scattering `COUNT(DISTINCT)` Pairs
- **Measured Outcome:** `Q04` (`341 → 243 ms`, `-29%`) and `Q13` (`741 → 611 ms`, `-18%`) won big, while `Q08/Q09` (`+211 ms`) scattered 100M un-deduplicated `(RegionID, UserID)` pairs (`1.6 GB` DRAM).
- **Guiding Principle:** Compacted files are sorted by `(CounterID, EventDate, UserID, EventTime)`. A 1-register consecutive check (`if k == prev_k && u == prev_u { continue; }`) before scattering collapses monotonic `UserID` runs in L1 registers with zero DRAM traffic!

### Lesson 6 (Wave 14 Track B): `compact_buffers` Silently Destroyed `u128` `StringView` Sharing Across Duplicate Dict Rows (`Q28`)
- **Mystery:** Raising `VORTEX_DICT_MAX_BYTES` to `2 MiB` improved nearly every string query EXCEPT `Q28` (`1,474 ms` flat).
- **Root Cause Found:** When filtered `Dict(Shared(OnPair))` chunks crossed `128 B/row` with `< 50%` utilization under 2 MiB dicts, `vortex-arrow`'s `compact_buffers` copied every row's outlined bytes into fresh offsets, assigning a distinct `u128` `BinaryView` per row and completely defeating DataFusion's `PrefixDelimExtractor` `u128` view dedup cache!
- **Fix & Principle:** Deduplicate outlined views during compaction (`RewriteViewDedup`) and convert `Dict` directly to Arrow `StringViewArray` via a flat `remapped[code]` table (`dict_to_arrow_byte_view`), preserving exact `u128` view sharing with zero duplicate copies.

### Lesson 7 (Wave 14 Track B): Propagate Narrowed Filter Masks Through `Concat`/`Zoned`/`Take` + Sparse Dict Eval (`Q22`)
- **Mystery:** `Q20` (`68.6 ms`) and `Q21` (`86.0 ms`) sped up 2–2.5× on `v2`, while `Q22` stayed at `392.4 ms`.
- **Root Cause Found:** `Filter::compile` discarded the narrowed mask from earlier conjuncts (`SearchPhrase <> ''`, `Title LIKE '%Google%'`) whenever the child was `Concat`/`Zoned`/`Take`, so `URL NOT LIKE '%.google.%'` still evaluated `OnPair::like` across 100% of `Concat` chunks and 100% of 20K-entry dictionaries!
- **Fix & Principle:** Propagate narrowed masks directly through `Concat`/`Zoned`/`Take` (skipping all-false chunks completely) and use `TakeSource::new_sparse_eval` to gather & evaluate only the unique surviving codes when selection is sparse (`< 25%` of `values_len`).

### Lesson 8 (Wave 14 `--profile cpu` X-Ray): `VortexScanBatch::Vortex` Columns Arrive as `vortex.chunked` — Silently Bypassing Every Dict/OnPair/Primitive Fast Path!
- **Ground-Truth CPU Profile (`Q16,Q18,Q22,Q28,Q32,Q33,Q35`):**
  - `20.37%` `ingest_single_str_decoded` (`Q33`), `10.72%` `ingest_i64_i32_str_decoded` (`Q18`), `7.14%` `Chunked::append_to_builder`, `15.71%` `LocalStrHashTable::flush_into_parts`, `18.11%` `memcpy`, `11.42%` `FixedHashTable::get_or_insert` + `2.15%` `FlatTagTable::grow`, `2.52%` `DecodedIntCol::get_i64`.
- **Root Cause Found:** Whenever a 65K-row scan split spans 2+ underlying `Dict(Shared(OnPair))` or `Flat` chunks, `VortexSource::open_scan_batches` yields a `StructArray` whose column fields are `vortex.chunked` (`ChunkedArray`). Because `vortex_agg.rs` only checked `col.as_opt::<Dict>()` / `col.as_opt::<OnPair>()` at the top level, **ALL** native Vortex fast paths (`DictValuesCache`, `empty_code`, `HIGH_CARD_DICT_DIRECT_THRESHOLD`, `OnPairChunkPreAgg`) were silently bypassed on `Q33/Q34/Q16/Q18` — spending **> 50% of CPU** decompressing `Chunked` arrays into `VarBinViewArray` and double-copying strings in `flush_into_parts`!
- **Guiding Principle:** Always profile with `--profile cpu` immediately after a surprising benchmark, and always unwrap `Chunked` (and `Slice`) recursively when inspecting Vortex column encodings!

### Lesson 9 (Wave 15 Per-Query `--profile cpu` X-Ray — THE SMOKING GUN): `opener.rs:1255` Silently Disabled `VortexScanBatch::Vortex` for EVERY Iceberg String Column!
- **Ground-Truth Per-Query `samply` Profile (Wave 15):**
  - `Q16`: `41.5% ingest_i64_str_decoded` (ZERO `_vortex`!)
  - `Q18`: `42.1% ingest_i64_i32_str_decoded` (ZERO `_vortex`!)
  - `Q33`: `64.9% ingest_single_str_decoded` (ZERO `_vortex`!) + `42.9% flush_into_parts` + `36.5% memcpy`!
  - `Q32`: `14.9% FixedHashTable::get_or_insert`, `13.6% DecodedIntCol::get_i64`, `12.8% FixedPhase1Shard::add_row`, `10.8% select_top_k_fixed`.
- **Root Cause Found (`vortex-datafusion/src/persistent/opener.rs:1255`):** `scan_dtype_matches_output` checked `native_field.data_type() == output_field.data_type()`. Vortex's `to_arrow_field(DType::Utf8)` returns `DataType::Utf8View`, while Iceberg's schema declares string columns as `DataType::Utf8`! That 1-line check evaluated to `false` on **every single string query in ClickBench (`Q12, Q13, Q16, Q17, Q18, Q33, Q34`)**, forcing `VortexOpener` to fall back to `VortexScanBatch::Arrow` and decompress 100M strings before `VortexAggregateExec` ever saw them!
- **Guiding Principle:** Never trust unit tests alone to prove a fast path fires in production — always slice `--profile cpu` per query to confirm the exact production function names are executing!

### Lesson 10 (Wave 16 Per-Query `--profile cpu`): `OracleTableProvider` (`Utf8View`) vs Sealed `validated_schema` (`Utf8`) Inserted `CastExpr(Column, Utf8View)` in `expr_adapter`!
- **Wave 16 Result:** Hit **new all-time record `14.14 s`** (geomean `78.6 ms`, `Q18: 2,002→902.5 ms`, `Q16: 1,144→647.4 ms`) purely from Track 2's RLE scatter fix — yet `samply` showed `Q33` STILL at `64.4% ingest_single_str_decoded` and `14.3% execute_arrow_naive`!
- **Root Cause Found (`opener.rs:1142–1165`):** `OracleTableProvider` promotes `unified_file_schema` to `Utf8View`, while the Vortex file's sealed `validated_schema` has `Utf8`. `DefaultPhysicalExprAdapter::create(unified [Utf8View], this_file [Utf8])` therefore wrapped every string `Column` in `CastExpr(Column, Utf8View)`, making `proj.expr.is::<PhysicalColumn>()` return **`false`** → `projection_is_raw_columns = false` → `can_emit_raw_vortex = false`!
- **Fix (Wave 17):** Strip/recognize no-op same-family `CastExpr(Column, Utf8View/Utf8/LargeUtf8)` in `compile_schema_plan` so `projection_is_raw_columns = true`, `leftover_is_identity = true`, and `can_emit_raw_vortex = true` — and test with `validated_schema = Utf8` + `table_schema = Utf8View`!

### Lesson 11 (Wave 17 Per-Query `--profile cpu`): Zero-Copy `Dict` Reference `GROUP BY` Eliminates `Q33/Q34`'s `38.4%` `memcpy` + `29.7%` `push_count_bytes`!
- **Wave 17 Result:** Hit **new all-time record `12.87 s`** (`-1.27 s` vs W16, `-1.84 s` vs W11e; Cold `17.81 s`; geomean `75.9 ms`; `Q17: 45.3 ms` 12×; `Q32: 966 ms` profile / `1,145 ms` bench; `Q33+Q34: -1.17 s`).
- **Ground-Truth `samply` Profile (Wave 17):** `VortexScanBatch::Vortex` is now 100% active (`79.1% ingest_single_str_vortex`, `72.4% ingest_i64_i32_str_vortex`, ZERO `execute_arrow_naive`). On `Q33`, Phase 2 is only `6.1%`, while **`38.4% memcpy` + `29.7% push_count_bytes` + `4.9% mimalloc`** is spent copying 85-byte URL strings from immutable `VarBinViewArray` dicts into `FlushedStrPart.arena`!
- **Wave 18 Design:** Keep immutable `VarBinViewArray` dicts by `Arc` reference on `FlushedStrPart` and store only 20-byte `(hash, dict_idx, val_idx, count)` entries (ZERO string byte copies!), AND fuse `SingleInt64` (`Q15: 567 ms`) + `SingleInt32` (`Q35: 483 ms`) with 1-register RLE + 1-hop 16B/8B packed tables!

### Lesson 2 (Wave 13 Track 1): Always Inspect Real On-Disk Layouts — Compaction Defaults Can Silently Sabotage Compressed Compute
- **Hypothesis:** `URL` and `Referer` were stored as large `OnPair` or `Dict(OnPair)` chunks ready for compressed-domain `LIKE` and `GROUP BY`.
- **Ground Truth Found:** `VORTEX_DICT_MAX_BYTES = 256 KiB` shredded `URL` into **3,880 tiny 3,726-row dicts per file** (~27K across 7 files), AND `VortexCompressionPreset::Balanced` passed `LongTextCompressor` (Zstd) to `WriteStrategyBuilder::with_compressor`, which compressed `DictLayout.values` with **Zstd** instead of **`OnPair`/`FSST`** — silently disabling `OnPair::ContainsScan`, `OnPairCompressedView`, and O(1) `OnPair::take`!
- **Guiding Principle:** Separate dictionary-values compression (always lightweight `OnPair`/`FSST` for O(1) random access and compressed compute) from non-dict fallback compression (Zstd only for truly unique long blobs). Always verify on-disk encodings after any writer change.

### Lesson 3 (Wave 13 Track 3): Wrapper Encodings (`vortex.shared`) Silently Break Compressed-Domain Pushdown Unless They Forward Parent Kernels
- **Hypothesis:** `Dict(OnPair)` was already running `OnPair`'s compressed `LIKE` DFA and `ByteLength` kernels on `dict.values()`.
- **Ground Truth Found:** Both V1 (`DictReader`) and V2 (`TakeSource`/`Share`) wrap `dict.values()` in `vortex.shared` (`SharedArray`), which registered **zero `ExecuteParentKernel`s**. Every `Like(Shared(OnPair))` and `ByteLength(Shared(OnPair))` fell through to `Shared::execute`, fully decompressing `OnPair` into `VarBinViewArray` and bypassing both compressed-domain kernels!
- **Fix & Principle:** `SharedForwardScalarFnKernel` forwards `Like`, `ByteLength`, `CharLength`, `Compare`, and `Between` directly to `shared.source()` before materialization (`6.34×` faster on `Title`-shaped `Dict(Shared(OnPair))` `LIKE` with zero decompression). Whenever adding a wrapper encoding or a compressed kernel, always assert `!wrapper.is_cached()` / zero-decompression counters in unit tests!

### Lesson 12 (Wave 17–18 Process Rule): Always Run a 10-Second 1-File `debug` `--profile cpu` Wiring Check Before Building `dist`
- **Root Cause:** Across Waves 14–16, multiple 12-minute `dist` LTO builds were spent before discovering via `samply` that a new fast path was silently bypassed (`ChunkedArray`, `opener.rs` `Utf8View == Utf8`, `CastExpr(Column, Utf8View)`).
- **Guiding Principle:** Before any `dist` build, run `--files 1 --queries <targets> --runs 1 --profile cpu --reuse-state clickbench-state-1file` and verify the new engine symbols appear in the top frames.

### Lesson 13 (Clean-Slate OLAP Audit): MPMC Batch Channel & `1,024`-Stream Phase-1 Scatter Violate Zen 5 Cache/TLB Hierarchy
- **Code-Verified Facts (`vortex_agg.rs`):**
  1. `run_phase1` spawns `16` producers + `16` workers (`32` CPU-heavy tasks on 16 vCPUs) over one MPMC `async_channel`, bouncing consecutive 2 MiB `Dict(Shared(OnPair))` batches across cores (breaking `DictValuesCache` reuse and `(CounterID, EventDate, UserID)` sort-order RLE).
  2. `FixedPhase1Shard::Scattered` (`FIXED_SUB_BUCKETS = 32` × `16` partitions × `2` Vecs) maintains **`1,024` simultaneous write streams per core** (on Zen 5 with 64 L1D-TLB entries & 48 KiB L1D) while Phase 2 allocates `8.4 MiB × 16 = 134 MiB > 64 MiB` shared L3.
- **Guiding Principle:** Pin 16 workers directly to contiguous file-range morsels (zero MPMC batch bounce), and use 2-level cache-aware radix partitioning (`16` L1/TLB-resident Phase-1 streams → `256` L2-resident `~1.0 MiB` Phase-2 buckets).

### Lesson 14 (Architectural Inflection Point): Guards Are a Smell of Combinatorial Monolith Architecture
- **Code-Verified Fact:** `vortex_agg.rs` reached **18,412 lines** (and Wave 18 WIP added another `+2,604` lines) by hand-fusing the Cartesian product of `KeyShape × AggMode × ScatterLayout × Encoding` with 7 bespoke hash tables, hardcoded SQL expressions (`TimestampSecondsMinute`), and an `allowed_in_prod` allowlist. Adding more query shapes requires piling on fragile runtime "correctness guards" that add branch latency and maintenance risk.
- **Architectural Pivot:** Replace `vortex_agg.rs` with a clean, modular ~4–5K-line **orthogonal OLAP engine** (`oracle/vortex_engine/`) where correctness is structural (by construction): boundary `Chunked`/`Slice` peeling once, generic dictionary-lifted `PhysicalExpr` evaluation, 7 width-driven physical key layouts + 16 B zero-copy `GermanStr`, SoA native-width `TypedScatterCol` (eliminating shape-specific packed-row guards), and 16-pinned-worker 2-level `16 → 256` L2 radix aggregation.

---

## Current State Checkpoint (2026-12-05, Pre-Orthogonal-Engine Pivot)

- **Best Measured Record (Wave 17, `1970dd9b9e`):**
  - ClickBench 100M Best-Hot: **`12.87 s`** (Cold: `17.81 s`, Geomean: **`75.9 ms`**, 43/43 strict `--verify` PASS)
  - Active 100M State: `/home/thorrester/Documents/GitHub/.dev-data/clickbench-state-100-v2` (**`10.95 GiB`** live compacted across 6 files; `clickbench-state-100-tuned` kept intact for A/B; `clickbench-state-1file` for Gate 2)
  - Latest `samply` profile: `target/benchmarks/clickbench/20261205t194528071z/profiles/queries/`
- **Exact Git State Across All 3 Repos (All Local, Nothing Pushed):**
  - `wyrd-vortex` (`/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex`, branch `wyrd-vortex`): HEAD **`1970dd9b9e`** (Wave 17). Uncommitted WIP: `Cargo.toml`/`Cargo.lock`/`codec.rs` pinned to `datafusion@0426ac5bb`, plus uncommitted Wave 18 `vortex_agg.rs` (+2,604 lines, 30/30 unit tests passing — pending pivot decision on whether to discard before Wave A).
  - `datafusion` (`/home/thorrester/Documents/GitHub/wyrd-vortex-ws/datafusion`, branch `wyrd-vortex`): HEAD **`0426ac5bb`** (clean; exports `pub PrefixDelimExtractor` in `datafusion-functions`).
  - `vortex` (`/home/thorrester/Documents/GitHub/vortex`, branch `wyrd-vortex`): HEAD **`01d730951`** (clean; lossless `Utf8View`/`BinaryView` promotion in `opener.rs`, already pinned in `wyrd-vortex`).
- **Active Plan:** Replaced the old Wave 18–21 patch plan with the clean-slate orthogonal engine plan in `orthogonal_engine_plan.md` (old `optimization_plan.md` deleted to prevent implementor confusion).


---

## Wave D (`5f279050f`, 2026-12-06) — New All-Time Record: `11.56 s` Best-Hot (`14.17 s` Cold, 43/43 `--verify` PASS)

- **State:** `clickbench-state-100-v2` (`10.95 GiB` live across 6 files, `21.88 GiB` total)
- **Changes (Codex CLEAN, Gate 2a 43/43 PASS, Gate 2b `samply` confirmed):**
  1. Reverted Wave C.2 `DirectMappedL2Cache` and Forge `SharedOnPairParsers` wiring (`v3` deleted).
  2. Parallelized global `Phase1Data::Empty` `COUNT(DISTINCT)` across 16 partitions + parallelized 64-sub-bucket dedup for skewed grouped partitions (`>= 512K` pairs) + batched `LocalGroupCounts` `on_unique_count(K, delta)` + `DistinctValue::STORES_HASH = false` for `i32`/`i64`.
  3. Reused L2 allocations via `.clear()` on same-dict co-pre-agg flush + hoisted `PreResolvedDictAgg` + no-hash `CachedStrDict::get_german_str`.
  4. Monomorphized Phase 1 / Phase 2 `scatter_by_indices` + capacity-change-only `tracked.sync()` + reusable `SegmentScratchBufs` `khs` buffers.
- **Measured Impact vs Wave B (`11.77 s`):**
  - **Total Best-Hot:** `11.77 s` → **`11.56 s`** (`-210 ms`, geomean `89.1 → 87.0 ms`); **Cold:** `15.90 s` → **`14.17 s`** (`-1.73 s`!).
  - **`Q04`:** `294.1 ms` → **`110.5 ms`** (`2.66×` faster, `-183.6 ms`)
  - **`Q05`:** `652.1 ms` → **`173.5 ms`** (`3.76×` faster, `-478.6 ms`)
  - **`Q28`:** `1,471 ms` → **`1,349 ms`** (`-122 ms`), **`Q22`:** `473 ms` → **`420 ms`** (`-53 ms`)
  - **Regression diagnosed (`+509 ms`):** `Q13 (+104 ms)`, `Q14 (+59 ms)`, `Q16 (+83 ms)`, `Q33 (+102 ms)`, `Q34 (+161 ms)` regressed because Wave C's `redecode_mixed_compressed_phase1` ran serially over all 100M rows whenever Worker 0 registered chunk 0 as compressed before Worker 1 saw a second per-chunk `OnPair` dictionary on `v2`.
- **Wave D `samply` Profile (`20261206t024023118z`, top 9 queries = `8.12 s` = 70% of total):**
  - `10.8%` `mi_theap_realloc_zero` + `mi_realloc_aligned` + `3.5%` `mi_page_free_list_extend` (`PartitionScatter` doubling reallocs + Phase 2 exact-mean sub-bucket reallocs)
  - `9.7%` `FixedKeySchema::pack_segment_u128` (`2.4%`) + `memset` (`2.0%`) + `read_dict_code` (`2.1%`) + `read_prim_bits` (`1.6%`) + `read_prim_i64` (`1.6%`)
  - `6.1%` `onpair::decoding::decompress_into` + `5.3%` `memcmp` (`Phase2Table` + `AccSlot::update_minmax_bytes`) + `3.7%` `varbinview_bytes_at` + `3.5%` `hash_bytes_aesni`
- **Wave E Target (`~9.1–9.5 s`, beating ClickHouse `9.55 s`):**
  1. Chunked zero-realloc `ScatterBlock`s (`8,192` rows) in Phase 1 + `+6%` Phase 2 sub-bucket headroom.
  2. Hoisted `ptype()` loops in `pack_segment_u128` (zero-`memset` col 0), `resolve_i64_segment`, and `read_dict_code` sites.
  3. Worker-scoped parallel `redecode_mixed_compressed` (only re-decoding workers that actually saw a compressed dict, before Phase 1 assembly).


---

## Wave E (`858ce293c`, 2026-12-06) — New All-Time Record: `10.21 s` Best-Hot (`-1.35 s`, Geomean `78.3 ms`, 43/43 `--verify` PASS)

- **State:** `clickbench-state-100-v2` (`10.95 GiB` live across 6 files, `21.88 GiB` total)
- **Changes (Codex CLEAN after 5 fixes, Gate 2a `4.83 s` debug 43/43 PASS, Gate 2b `samply` confirmed):**
  1. Zero-realloc chunked Phase 1 `PartitionScatter` (`SCATTER_BLOCK_CAP = 8_192`) + `+6%` Phase 2 sub-bucket headroom.
  2. Hoisted `ptype()` loops in `pack_fixed_col_into_u128` (zero-`memset` col 0), `resolve_i64_segment`, and `visit_dict_codes`.
  3. Worker-scoped parallel `redecode_dirty_workers` (offloaded to `spawn_blocking`, only touching workers where `saw_compressed == true`).
- **Measured Impact vs Wave D (`11.56 s`):**
  - **Total Best-Hot:** `11.56 s` → **`10.21 s`** (**`-1.35 s`**, geomean `87.0 → 78.3 ms`!).
  - **`Q32`:** `1,544.6` → **`1,244.0 ms`** (`-300.6 ms`)
  - **`Q18`:** `891.3` → **`662.9 ms`** (`-228.4 ms`)
  - **`Q16`:** `606.6` → **`400.8 ms`** (`-205.8 ms`)
  - **`Q15`:** `299.3` → **`167.8 ms`** (`-131.5 ms`, `1.78×`)
  - **`Q09`:** `508.2` → **`406.1 ms`** (`-102.1 ms`), **`Q08`:** `306.0` → **`224.2 ms`** (`-81.8 ms`)
  - **`Q35`:** `193.8` → **`117.6 ms`** (`-76.2 ms`), **`Q14`:** `373.9` → **`305.0 ms`** (`-68.9 ms`), **`Q30`:** `194.1` → **`127.3 ms`** (`-66.8 ms`), **`Q17`:** `250.6` → **`187.7 ms`** (`-62.9 ms`), **`Q31`:** `267.4` → **`212.5 ms`** (`-54.9 ms`), **`Q13`:** `492.7` → **`449.3 ms`** (`-43.4 ms`).
- **Next:** Execute **Phase 2 Wave F** (pure-engine structural wins from the Gemini Neon 3-repo audit, targeting `~8.0 s` — smashing Milestone 1 `< 10.0 s` and ClickHouse `9.55 s`).


---

## Wave F (`d348f983f`, 2026-12-06) — MILESTONE 1 (`< 10.0 s`) ACHIEVED: `9.95 s` Best-Hot (`12.60 s` Cold, Geomean `73.7 ms`, 43/43 `--verify` PASS)

- **State:** `clickbench-state-100-v2` (`10.95 GiB` live across 6 files, `21.88 GiB` total)
- **Changes (Codex CLEAN after 7 fixes, Gate 2a `4.69 s` debug 43/43 PASS, Gate 2b `samply` confirmed):**
  1. 1-slot `NULL` side accumulator for single-col `FixedU32`/`FixedU64`.
  2. Vectorized segment-resolved L2 updates (`update_from_resolved`).
  3. Generic `HAVING` predicate pushdown (`having.rs`) + `FastNumericGate` `StreamingTopK`.
  4. `Q17` locked-key `FixedPlusStr` fixed-first short-circuit.
  5. Shared `VarBinViewArray` between `DictEvalCache` and `DictValuesCache` + `HashedGermanStr::STORES_HASH = false`.
  6. Chunked `DistinctWorkerStream` + `pair_hash` 2-stage grouped `COUNT(DISTINCT)`.
  7. Native `TimestampSecondsPart` kernel + batched `ingest_fixed_plus_str_batched`.
- **Measured Impact vs Wave E (`10.21 s`):**
  - **Total Best-Hot:** `10.21 s` → **`9.95 s`** (**breaks Milestone 1 `< 10.0 s`**; geomean `78.3 → 73.7 ms`); **Cold:** `16.27 s` → **`12.60 s`** (`-3.67 s`!).
  - **Big Wins:** `Q28: 1,427.5 → 1,067.5 ms` (`-360 ms`!), `Q17: 187.7 → 72.7 ms` (`-115 ms`, `2.58×`!), `Q15: 167.8 → 117.8 ms` (`-50 ms`), `Q34: 1,084.2 → 993.0 ms` (`-91 ms`), `Q33: 1,045.9 → 1,016.1 ms` (`-30 ms`), `Q10: 54.6 → 40.1 ms`, `Q11: 73.3 → 55.4 ms`, `Q04: 102.6 → 91.5 ms`, `Q05: 168.8 → 158.8 ms`, `Q29: 46.8 → 38.5 ms`.
  - **Regressions under Rule #8 Gemini Neon Review (`+466 ms` total):**
    - `Q16 (+143 ms: 400.8 → 543.8 ms)` & `Q18 (+151 ms: 662.9 → 814.2 ms)` — `ingest_fixed_plus_str_batched`.
    - `Q13 (+118 ms: 449.3 → 567.4 ms)` & `Q09 (+53 ms: 406.1 → 459.5 ms)` — `pair_hash` 2-stage grouped `COUNT(DISTINCT)`.
- **Next:** Rule #8 Gemini Neon review of those two regressions + Wave F `samply` profile → combine fixes with **Wave G** (adaptive `16→16` L2-resident Phase 2, compact accumulators, streaming `FastLanes` dict-code histogram, URL-selective `GermanStr`) to smash **Milestone 2 (`<= 7.0 s`)**!


---

## Wave G (`421cb1600`, 2026-12-06) — BEAT CLICKHOUSE (`9.55 s`): `9.35 s` Best-Hot (`12.40 s` Cold, Geomean `71.5 ms`, 43/43 `--verify` PASS)

- **State:** `clickbench-state-100-v2` (`10.95 GiB` live across 6 files, `21.88 GiB` total)
- **Changes (Codex 0 P1 / 4 minor cleanups fixed, Gate 2a `4.76 s` debug 43/43 PASS, Gate 2b `samply` confirmed all 5 new symbols active):**
  1. **Rule #8 Fix A:** Fused single-pass `FixedPlusStr` count-only scatter eliminating `bufs.str_keys` and intermediate `empty_khs`/`main_khs`/`row_indices` (`~12.2 GB` DRAM saved on `Q16/Q18`).
  2. **Rule #8 Fix B:** Restored `group_hash & 15` grouped `COUNT(DISTINCT)` (keeping chunked `8,192`-entry blocks + `STORES_HASH = false`), fixed `16 × 8 = 128`-thread oversubscription (`usize::MAX` for global `Empty`, skew-only `part_pairs * 16 > total_pairs * 2` for grouped).
  3. **Wave G.1:** Adaptive 2-pass `16 → 16` L2-resident Phase 2 (`256` leaves above `512K` rows/partition).
  4. **Wave G.2:** Compact word-packed `AccWordLayout` (`8 B` for `CountStar`/`Count`/`CountDistinct`).
  5. **Wave G.3:** Streaming L1 `FastLanes` bitpacked `DictCodes::Packed` via `vortex::encodings::fastlanes::unpack_primitive_chunks`.
- **Measured Impact vs Wave F (`9.95 s`):**
  - **Total Best-Hot:** `9.95 s` → **`9.35 s`** (**beats ClickHouse `9.55 s` by `200 ms`!** Geomean `73.7 → 71.5 ms`); **Cold:** `12.60 s` → **`12.40 s`**.
  - **Big Wins:** `Q18: 814.2 → 618.5 ms` (`-196 ms`), `Q16: 543.8 → 359.9 ms` (`-184 ms`), `Q13: 567.4 → 389.7 ms` (`-178 ms`), `Q32: 1,228.3 → 1,071.7 ms` (`-157 ms`), `Q09: 459.5 → 415.4 ms` (`-44 ms`), `Q08: 219.8 → 202.3 ms`, `Q17: 72.7 → 65.8 ms`, `Q03: 60.4 → 47.2 ms`.
- **Remaining Top Sinks in `9.35 s`:** `Q33+Q34` (`2,203 ms`), `Q28` (`1,080 ms`), `Q32` (`1,072 ms`), `Q16+Q18` (`978 ms`), `Q12–Q14` (`911 ms`), `Q08+Q09+Q04+Q05` (`862 ms`), `Q20–Q23` (`808 ms`).
- **Next:** Execute **Wave H** (stratified reservoir-sampled global `OnPair` across all Forge input files + `4 MiB` dicts + `256 B` Zstd threshold + `dict_fingerprint`-cached `ContainsScan` DFA in `vortex` fork) to attack `~4.5 s` of string queries and smash **Milestone 2 (`<= 7.0 s`)**!


---

## Wave H (`3284a78f0` on `v4`) & Wave H.3 (`834cde6cb` on `v4b`, 2026-12-06) — NEW ALL-TIME RECORD: `8.37 s` Best-Hot (`10.55 s` Cold, Geomean `72.8 ms`, 43/43 `--verify` PASS)

- **Wave H (`3284a78f0` on `v4`, `23.24 GiB`):** Cold dropped to `11.87 s`, but Best-Hot regressed `9.35 s → 10.37 s` (`Q33 +229 ms`, `Q34 +236 ms`, `Q28 +168 ms`, `Q20 +84 ms`, `Q21 +77 ms`, `Q22 +55 ms`).
- **Rule #8 Gemini Neon Diagnosis (Why `v4` regressed — NOT a bad hypothesis!):**
  1. Forge splits 100M rows into ~12 `BinPack` `CompactionPlan`s (`2 GiB` each); calling `pretrain_shared_onpair_parsers` inside `rewrite_vortex_plan_inner` trained ~12 *different* dictionaries, tripping `SingleCompressed → Mixed` on `Q33/Q34`.
  2. `fallback_compressor` leaked `FSST` (`198` samples) and `LONG_TEXT_MIN_VALUE_BYTES = 256` pushed `256–511 B` `URL`/`Referer` chunks to `Zstd` (`5.3–14.1%` of `Q20`, `9.2%` of `Q21`), both also tripping `Mixed` mode.
  3. `VORTEX_DICT_MAX_BYTES = 4 MiB` spilled L2 cache and blew up `w12` token unpacking (`50.9%` of `Q20-hot`), and `DictValuesCache::get_or_decode_str` skipped `shared_dicts.get_decoded`.
- **Wave H.3 (`834cde6cb` on `clickbench-state-100-v4b`, `23.74 GiB` total, `vortex@f135d8bab`):**
  1. Table-scoped bounded `table_onpair_parsers` cache on `ForgeCore` (`O(64)` Algorithm R reservoir sampling inside `workloads.lanes().laned(...)`) shared across all `BinPack` plans for `(tenant, table_ident)`.
  2. `VORTEX_DICT_MAX_BYTES = 2 MiB`, `LONG_TEXT_MIN_VALUE_BYTES = 512 B`, fallback `FSST → OnPair` replacement (within `1.25×` size ratio), and `shared_dicts.get_decoded_with_slot` reuse in `DictValuesCache::get_or_decode_str`.
- **Measured Impact vs Wave G (`9.35 s`):**
  - **Total Best-Hot:** `9.35 s` → **`8.37 s`** (**`-0.98 s`**, now **`1.18 s` faster than ClickHouse `9.55 s`** and **`4.50 s` faster than Wave 17 monolith `12.87 s`**!).
  - **Cold:** `12.40 s` → **`10.55 s`** (`-1.85 s`!).
  - **Big Wins:** `Q33: 1,121.4 → 788.4 ms` (`-333 ms`), `Q34: 1,081.9 → 766.1 ms` (`-316 ms`), `Q28: 1,080.1 → 940.4 ms` (`-140 ms`), `Q18: 618.5 → 485.7 ms` (`-133 ms`), `Q13: 389.7 → 311.7 ms` (`-78 ms`), `Q14: 300.7 → 233.3 ms` (`-67 ms`), `Q12: 220.8 → 159.0 ms` (`-62 ms`), `Q16: 359.9 → 312.6 ms` (`-47 ms`), `Q05: 154.4 → 131.9 ms` (`-23 ms`).
- **Remaining Top 7 Sinks (`5.55 s` = 66% of `8.37 s`):** `Q33+Q34` (`1,554.5 ms`), `Q32` (`1,114.0 ms`), `Q28` (`940.4 ms`), `Q22` (`528.8 ms`), `Q18` (`485.7 ms`), `Q09` (`400.2 ms`).


---

## Wave I (`b58fc2d77` on `clickbench-state-100-v4b`, 2026-12-06) — NEW ALL-TIME RECORD: `7.46 s` Best-Hot (`9.13 s` Cold, Geomean `68.2 ms`, 43/43 `--verify` PASS)

- **Hypothesis:** Eliminate three structural bottlenecks identified in Wave H.3 (`8.37 s`):
  1. **Zero-copy `CompressedOnPairDict`** (`ByteBuffer` + `PrimitiveArray` offsets with monotonic validation) so `Q33/Q34` compressed-domain `GROUP BY` reads OnPair dict bytes directly without copying into a `Vec<u8>`.
  2. **Sparse `Dict` active-code `take()` (`resolve_sparse_str_dict_segment`)** so selective string queries (`Q21/Q22`) only decompress the subset of dictionary entries hit by surviving rows instead of decoding the entire `2 MiB` OnPair dictionary.
  3. **`NUM_PARTITIONS = 32` + 1-pass `64`-way Phase 2 (`>> 5`, `2,048` leaves)** + **fused `Fixed` Phase 1 scatter (`scatter_fixed_segment_fused`)** to eliminate the 3rd full 100M-row scatter pass on `Q32` (`WatchID, ClientIP`).
- **Measured Impact vs Wave H.3 (`8.37 s`):**
  - **Total Best-Hot:** `8.37 s` → **`7.46 s`** (**`-0.91 s`**, **`2.09 s` faster than ClickHouse `9.55 s`**, **`5.41 s` faster than Wave 17 monolith `12.87 s`**, and only **`0.46 s` away from Milestone 2 `<= 7.0 s`**!).
  - **Cold:** `10.55 s` → **`9.13 s`** (`-1.42 s`!), **Geomean:** `72.8 ms` → **`68.2 ms`**.
  - **Big Wins:** `Q32: 1,114.0 → 727.7 ms` (**`-386.3 ms`, `1.53×`**), `Q22: 528.8 → 192.9 ms` (**`-335.9 ms`, `2.74×`**), `Q21: 155.9 → 68.0 ms` (**`-87.9 ms`, `2.29×`**), `Q33: 788.4 → 717.5 ms` (`-70.9 ms`), `Q34: 766.1 → 725.9 ms` (`-40.2 ms`), `Q31: 225.9 → 195.9 ms`, `Q15: 123.7 → 99.9 ms`, `Q13: 311.7 → 287.9 ms`, `Q35: 114.2 → 95.4 ms`, `Q20: 95.5 → 85.0 ms`.
- **Remaining Top Sinks in `7.46 s` (`5.18 s` = 69.4% of total):**
  - `Q33 + Q34`: `1,443.4 ms` (`717.5 + 725.9 ms`)
  - `Q28`: `975.5 ms`
  - `Q16 + Q18`: `859.3 ms` (`350.9 + 508.4 ms`)
  - `Q08 + Q09 + Q04 + Q05`: `831.8 ms` (`213.6 + 403.3 + 90.9 + 124.0 ms`)
  - `Q32`: `727.7 ms`
  - `Q12 + Q13 + Q14`: `683.2 ms` (`156.9 + 287.9 + 238.4 ms`)
- **Next:** Profile Wave I (`b58fc2d77`) with `samply` (`--queries 9,13,16,18,22,28,32,33,34 --runs 2 --profile cpu`) on `clickbench-state-100-v4b` and spawn a Gemini Neon researcher to design **Wave J** (smashing Milestone 2 `<= 7.0 s` into `~5.5–6.0 s`).


---

## Wave J (`495b1de29` + DataFusion `2d7d592bf` on `clickbench-state-100-v4b`, 2026-12-06) — NEW ALL-TIME RECORD: `7.32 s` Best-Hot (`10.72 s` Cold, Geomean `67.2 ms`, 43/43 `--verify` PASS)

- **Changes:** J1 (flat `Buffer<u32>` `CompressedOnPairDict::codes_offsets` + hoisted `EmptyStrCode`), J2 (skip no-op Phase 1 L2/scatter for `COUNT(DISTINCT)`-only queries), J3 (`PHASE2_SUB_BUCKETS_NARROW = 32` + SWWC staging + columnar `merge_into_table` + Top-K primary-word fast-reject), J4 (inline `<= 12` B compressed `OnPair` strings in `GermanStr`), J5 (overlapping tail loads in DataFusion `hash_bytes_aesni`), J6 (zero-zero-fill `RangeCache::insert_aligned_copy` + reusable `PreResolvedDictAgg` + narrow `u64` `FixedPlusStr::empty_str`).
- **Measured Impact vs Wave I (`7.46 s`):**
  - **Total Best-Hot:** `7.46 s` → **`7.32 s`** (**`-0.14 s`**, new all-time record, **`2.23 s` faster than ClickHouse `9.55 s`**).
  - **Big Wins:** `Q34: 725.9 → 620.5 ms` (**`-105.4 ms`**), `Q33: 717.5 → 627.2 ms` (**`-90.3 ms`**), `Q16: 350.9 → 289.6 ms` (**`-61.3 ms`**), `Q28: 975.5 → 939.4 ms` (`-36.1 ms`), `Q14: 238.4 → 209.3 ms` (`-29.1 ms`), `Q08: 213.6 → 191.5 ms` (`-22.1 ms`), `Q18: 508.4 → 489.6 ms` (`-18.8 ms`), `Q05: 124.0 → 112.1 ms` (`-11.9 ms`).
  - **Regressions / Non-Firing (Rule #8 Triggered!):**
    - `Q32: 727.7 → 891.5 ms` (**`+163.8 ms`** regression — likely `64 → 32` sub-buckets spilling L2 or SWWC/columnar `slot_indices` overhead).
    - `Q09: 403.3 → 399.9 ms` (`-3.4 ms` instead of `-115 ms` — why didn't J2 fire on `Q09`?).
    - `Q27: 186.1 → 247.0 ms` (`+60.9 ms`), `Q13: 287.9 → 306.3 ms` (`+18.4 ms`).
- **Next:** Profile `Q09, Q13, Q27, Q32` on `495b1de29` and run Rule #8 Gemini Neon diagnosis to reclaim the `~340 ms` and smash **Milestone 2 (`<= 7.0 s`)** in **Wave J.2**!


---

## Wave K (`3d21679a3` on `clickbench-state-100-v4b`, 2026-12-06) — NEW ALL-TIME RECORD: `7.23 s` Best-Hot (`10.28 s` Cold, Geomean `66.6 ms`, 43/43 `--verify` PASS)

- **Changes:** J.2 (`PHASE2_SUB_BUCKETS_NARROW = 64` + `SWWC_MAX_BUCKETS = 64`, inline `update_from_scatter`, reusable `sb_scattered`/`sb_flushed` in `Phase2Scratch`), K1 (cross-segment same-dict pre-agg), K2 (single-flight dedup in `SharedBorrowedDictRegistry` & `DictEvalCache`), K3 (direct `RunEnd` run-aware scanning).
- **Measured Impact vs Wave J (`7.32 s`):**
  - **Total Best-Hot:** `7.32 s` → **`7.23 s`** (**`-0.09 s`**, new all-time record, **`2.32 s` faster than ClickHouse `9.55 s`**, only **`0.23 s` from Milestone 2 `<= 7.0 s`**!).
  - **Big Wins:** `Q09: 399.9 → 322.9 ms` (**`-77.0 ms`** — K3 RunEnd!), `Q32: 891.5 → 801.4 ms` (`-90.1 ms`), `Q27: 247.0 → 198.4 ms` (`-48.6 ms`), `Q08: 191.5 → 171.4 ms` (`-20.1 ms`), `Q33: 627.2 → 610.6 ms` (`-16.6 ms`), `Q02: 60.0 → 45.9 ms` (`-14.1 ms`), `Q35: 100.2 → 88.8 ms` (`-11.4 ms`), `Q03: 46.6 → 39.0 ms`, `Q17: 66.0 → 58.3 ms`.
  - **Rule #8 Triggered:**
    - `Q28: 939.4 → 1,047.0 ms` (**`+107.6 ms` regression!** Likely `K2` single-flight mutex contention or `K1` pointer-equality miss / `u64` dict_counts overhead).
    - `Q32: 801.4 ms` vs Wave I's `727.7 ms` (`+73.7 ms` still remaining in Wave J/K Phase 2).
- **Next:** Profile `Q09, Q18, Q28, Q32, Q33, Q34` on `3d21679a3` and run Rule #8 Gemini Neon diagnosis to fix `Q28` + `Q32` and smash **Milestone 2 (`<= 7.0 s`)** into **`~6.3–6.6 s`**!


---

## Wave L (`3504f04d4` on `clickbench-state-100-v4b`, 2026-12-06) — **MILESTONE 2 (`<= 7.0 s`) ACHIEVED: `6.94 s` Best-Hot (`8.55 s` Cold, Geomean `65.2 ms`, 43/43 `--verify` PASS)**

- **Changes:** L1 (`RangeCache::MAX_CACHED_RANGE_BYTES = 32 MiB`, capped at `limit / 4`), L2 (dense sequential `0..dict_len` flush + direct single-pass `resolve_str_dict_direct` bypassing `CachedStrDict::lazy` + offset-4 `u64` fast-reject in `StrStore::cmp_non_null`), L3 (`SWWC_BURST = 8` for `<= 16 B` keys + skip `sb_indices` when `sp.cols.is_empty()`), L4 (columnar agg-outer L2 update in `ingest_segment_rows`).
- **Measured Impact vs Wave K (`7.23 s`):**
  - **Total Best-Hot:** `7.23 s` → **`6.94 s`** (**`-0.29 s`**, **Milestone 2 `<= 7.0 s` achieved**, **`2.61 s` faster than ClickHouse `9.55 s`**, **`5.93 s` faster than Wave 17 monolith `12.87 s`**, **`7.77 s` faster than Wave 11e baseline `14.71 s`**!).
  - **Total Cold:** `10.28 s` → **`8.55 s`** (**`-1.73 s`!** `Q28` Cold `2,512.8 → 1,117.8 ms`, `Q20` Cold `718.7 → 528.2 ms`!).
  - **Big Hot Wins:** `Q34: 632.1 → 552.8 ms` (**`-79.3 ms`**), `Q18: 522.8 → 458.7 ms` (**`-64.1 ms`**), `Q28: 1,047.0 → 984.2 ms` (`-62.8 ms`), `Q27: 198.4 → 177.1 ms` (`-21.3 ms`), `Q12: 161.0 → 140.3 ms` (`-20.7 ms`), `Q23: 160.2 → 146.8 ms` (`-13.4 ms`), `Q22: 219.6 → 206.5 ms` (`-13.1 ms`), `Q33: 610.6 → 598.0 ms` (`-12.6 ms`), `Q09: 322.9 → 317.1 ms`.
- **Remaining Top Sinks in `6.94 s` (`4.75 s` = 68.4% of total):**
  - `Q33 + Q34`: `1,150.8 ms` (`598.0 + 552.8 ms`)
  - `Q28`: `984.2 ms`
  - `Q32`: `801.6 ms` (663.7 ms on quiet profiled run)
  - `Q16 + Q18`: `767.0 ms` (`308.3 + 458.7 ms`)
  - `Q12 + Q13 + Q14`: `645.6 ms` (`140.3 + 286.9 + 218.4 ms`)
  - `Q08 + Q09`: `484.2 ms` (`167.1 + 317.1 ms`)
- **Next:** Run Milestone 2 Gate 5 confirmation (back-to-back 100M `--verify` + `verify:bifrost` + L1 `benchmark:l1:bifrost-reads` 7/7 check), then launch **Wave M** toward **CedarDB (`5.31 s`) / Stretch (`< 4.5 s`)**!

- **Gate 5a Back-to-Back Quiet Confirmation (`3504f04d4`, `20261206t091645985z`, 43/43 `--verify` PASS):** **`6.87 s` Best-Hot** (**`8.28 s` Cold**, geomean **`65.1 ms`**) — `Q33: 539.5 ms`, `Q34: 524.5 ms`, `Q32: 766.8 ms`, `Q18: 458.1 ms`, `Q09: 317.8 ms`, `Q08: 158.2 ms`! Milestone 2 (`<= 7.0 s`) solidly confirmed (`2.68 s` faster than ClickHouse `9.55 s`).


## Structural Cleanup & Deduplication Refactor (`4d12a268e`, `clickbench-state-100-v4b`)

- **Date:** 2026-12-06
- **Commit:** `wyrd-vortex@4d12a268e` (`vortex@c2a4fde95`, `datafusion@2d7d592bf`)
- **Scope:** Full Codex P1 → P2 → P3 structural cleanup & deduplication of `oracle/vortex_engine/`:
  - Replaced `phase1.rs`/`phase2.rs`/`vector.rs` with domain modules (`ingest/`, `merge/`, `vector/`, `memory.rs`, `partitions.rs`, `output.rs`), renamed stage types (`IngestOutput`, `IngestPartitions`, `MergeTable`, `aggregate_output_partition`) with zero aliases.
  - Centralized L2→scatter transition, `ResolvedSegment`, `PendingDictPreAgg` (retiring reservation before merge handoff), `EmptyStrKeyState`, `LockedAggState`, `MergeTable`/`LeafBucketExecutor`, `DistinctDedupScratch`.
  - Unified all 9 duplication families with zero-cost static dispatch; removed all 26 `#[expect]` suppressions, fixed all stale docs, and renamed all 32 `wave_*` tests.
- **Verification:**
  - Codex independent review + remediation re-review (`wyrd-task-review`): **PASS** (0 BLOCKER, 0 MAJOR).
  - Unit tests: `45/45` `vortex_engine` PASS, `0` clippy warnings, `0` `#[expect]`/`#[allow]`/`unsafe`/`cfg(target_os)`.
  - Gate 2a (`debug` 1-file `--verify`): **43/43 PASS**.
  - **100M `dist` ClickBench (`20261206t130611707z`, `v4b`, `--verify`):**
    - **Best-Hot:** **`6.62 s`** (**`-0.25 s` improvement over `6.87 s`! New all-time record!**)
    - **Geomean:** **`64.4 ms`** (vs `65.1 ms`)
    - **Cold:** `10.16 s`
    - **Verify:** **43/43 PASS**
    - **Key wins:** `Q28` `1,046.2 → 907.8 ms` (`-138 ms`), `Q32` `766.8 → 721.8 ms` (`-45 ms`), `Q33` `539.5 → 506.0 ms` (`-33.5 ms`), `Q34` `524.5 → 505.9 ms` (`-18.6 ms`), `Q23` `158.4 → 145.7 ms`. Zero regressions.


## R1 Attempt 1 (`30343f288`, `clickbench-state-100-v4b`) — Rule #8 Diagnosis Triggered

- **Date:** 2026-12-06
- **Commit:** `wyrd-vortex@30343f288` (`vortex@abd79986d`, `datafusion@2d7d592bf`)
- **Scope:** Pinned `vortex@abd79986d` (prefix-only/lazy-compare `OnPair` + streaming bitpacked `ContainsScan`) + `SharedDictEvalRegistry` compaction + `NativeKernel::PrefixDelimExtract` + lazy `MIN`/`MAX`.
- **100M `dist` ClickBench (`20261206t141531717z`, `v4b`, `--verify`):**
  - **Best-Hot:** `6.95 s` (vs `6.62 s` baseline) | **Cold:** `10.77 s` | **Verify:** 43/43 PASS
  - **Streaming `ContainsScan` win:** `Q20` cold `1025.5 → 968.7 ms`, `Q22` cold `395.4 → 369.0 ms`, `Q23` cold `325.4 → 281.1 ms`, `Q21` hot `73.9 → 64.4 ms`, `Q22` hot `197.2 → 186.2 ms`.
  - **Unexpected miss on `Q28`:** `907.8 → 986.0 ms` (`+78 ms` slower instead of `-520 ms` faster). Triggering Rule #8 (`--queries 28 --profile cpu` + Gemini Neon diagnosis) before changing or discarding anything.


## R1-v2 Rule #8 Hot-Path Fixes (`923f904b8`, `clickbench-state-100-v4b`)

- **Date:** 2026-12-06
- **Commit:** `wyrd-vortex@923f904b8` (`vortex@abd79986d`, `datafusion@2d7d592bf`)
- **Scope:** Incremental 2-state `extract_prefix_delim_row` + `NewlineTokenMatcher`, fused `FlatTagTable` compaction, `SharedOnPairView`, and direct primitive slice folding (`try_fold_compacted_prim_agg`).
- **Verification:** Codex independent review + remediation PASS, `51/51` `vortex_engine` unit tests PASS, Gate 2a 43/43 `--verify` PASS.
- **100M `dist` ClickBench (`20261206t145501895z`, `v4b`, `--verify`):**
  - **Geomean:** **`62.9 ms`** (**new all-time record**, vs `64.4 ms` baseline)
  - **Cold:** **`9.35 s`** (`-1.42 s` faster than `10.77 s`; `Q20` cold `1025 → 720 ms`, `Q22` cold `395 → 200 ms`, `Q23` cold `325 → 193 ms`, `Q28` cold `2228 → 1707 ms`)
  - **Best-Hot:** `6.85 s` (`Q28` `986 → 888 ms`, `43/43` PASS)
  - **Profile finding (`20261206t145713110z`):** `SharedOnPairView::try_new` copied `codes`/`offsets` via `.to_vec()` (`5%` `memcpy`) AND `fastlanes::bitpacking::unpack_width_u16::w12::run` (`8.3%` in Q28, `12–14%` in Q33/Q34) + `mi_theap_realloc_zero` (`4.1%`) dominate because immutable `OnPair` segments are re-unpacked from scratch on every hot query. Directly solved by **R2** (buffer-pool decoded `OnPair` LRU cache + unifying zero-copy `CompressedOnPairDict` + 4K heavy-hitter L2 filter).


## R2 (`3b65d4883`) & R2-v2 Remediation (`1e77acb1f`, `clickbench-state-100-v4b`)

- **Date:** 2026-12-06
- **Commits:** `wyrd-vortex@3b65d4883` (R2 v1) → `wyrd-vortex@1e77acb1f` (R2-v2) (`vortex@abd79986d`, `datafusion@2d7d592bf`)
- **R2 v1 (`3b65d4883`, `20261206t163528327z`, 43/43 `--verify` PASS):**
  - **Best-Hot:** `6.81 s` | **Geomean:** `62.5 ms` (new record) | **Cold:** `13.20 s`
  - **Rule #8 Diagnosis (`20261206t163817800z` isolated `Q28,33,34` = `622.5 / 453.7 / 438.7 ms` vs `975.5 / 552.6 / 490.7 ms` in 43-query run):**
    1. Pointer-based `DecodedOnPairCache` key missed Cold→Hot1 (`P1 != P2` after `RangeCache::insert_aligned_copy`), pinned uncharged 4–16 MiB coalesced buffers, and leaked evicted `RangeCache` `MetadataReservation`s.
    2. `extract_onpair_key` traversed unused `slot 3` (`uncompressed_lengths`) and failed closed on common BtrBlocks integer encodings.
    3. `evict_one_lru` locked all 32 shards on every eviction.
    4. `HeavyHitterSlot` regressed `Q33` by `+46.6 ms` (`506.0 → 552.6 ms`, confirmed by clean A/B against `Q34` which had HH disabled and improved `-15.2 ms`).
- **R2-v2 (`1e77acb1f`, `20261206t172801102z`, 43/43 `--verify` PASS, Codex PASS, 57/57 unit tests PASS):**
  - Switched `DecodedOnPairCache` to zero-allocation, zero-`_pinned_buffers` 32-byte `blake3::Hash` content key (skipping slot 3, auditing all BtrBlocks encodings + full `dtype`), independent per-shard LRU caps, lazy `dict_fingerprint`, O(1) `BitPacked` bounds check, and removed `HeavyHitterSlot`.
  - **43-query Best-Hot:** **`6.68 s`** | **Geomean:** **`61.7 ms` (NEW ALL-TIME RECORD!)** | **Cold:** `11.77 s`
  - **Recovered:** `Q33` `552.6 → 498.3 ms` (`-54.3 ms`), `Q34` `476.0 ms`, `Q12` `113.5 ms`, `Q13` `275.1 ms`, `Q16` `271.9 ms`, `Q18` `446.6 ms`, `Q05` `108.4 ms`.
  - **Isolated 4-query A/B (`20261206t173050620z`, `Q28,32,33,34`):** **`Q28` = `605.8 ms` (`-440.4 ms` vs Wave L!! Cold→Hot1 hit at `645.8 ms`)**, **`Q32` = `696.7 ms`**, `Q33` = `519.2 ms`, `Q34` = `484.8 ms`!
  - **Smoking-Gun Root Cause of `+535 ms` 43-query gap (`Q28` `985.7 vs 605.8 ms`, `Q32` `851.3 vs 696.7 ms`):** `RangeCache` uses `mini_moka::sync::Cache` (hardcoded W-TinyLFU admission, no LRU option). After `Q00–Q27` build high frequency counts on `URL`/`SearchPhrase`/`Title`, W-TinyLFU **rejects** first-seen `Referer` (`Q28`) and `WatchID`/`ClientIP` (`Q32`) segments on Cold and Hot 1! Replacing `RangeCache`'s `mini_moka` with a 32-shard independent-cap `LruCache` immediately unlocks that `-535 ms` (`6.68 s → ~6.14 s`) before R3 even lands.


## RangeCache 32-Shard LRU (`55ed2625d`) + R3 (`f10cdcfbe`, `clickbench-state-100-v4b`) — SUB-6s BREAKTHROUGH!

- **Date:** 2026-12-06
- **Commits:** `wyrd-vortex@55ed2625d` (RangeCache 32-shard LRU) + `wyrd-vortex@f10cdcfbe` (R3) (`vortex@abd79986d`, `datafusion@2d7d592bf`)
- **Scope:**
  - `55ed2625d`: Replaced `mini_moka::sync::Cache` (W-TinyLFU) in `RangeCache` with a 32-shard independent-cap `LruCache` (synchronous eviction, immediate `MetadataReservation` release, cross-shard global cap enforcement for large entries).
  - `f10cdcfbe`: R3.1 `InlineInKey` 16-byte `u128` payload packing with `StatisticsContext` exact-zero-null + exact-bounds integer narrowing (packing Iceberg-widened `Int32` `IsRefresh`/`ResolutionWidth` into `1 B`/`2 B` for `Q32` = `15 B <= 16 B`, zero SoA cols/sb_indices), R3.2 shared non-null `COUNT(*)`/`AVG` count word, R3.3 adaptive 128-leaf L2-resident merge (`cols.is_empty()` & `> 1.5M` rows), R3.4 stack-resident `IngestSwwcStage` / `IngestRleSwwcStage`.
- **Verification:** Codex independent review + remediation PASS, `20/20` `range_cache` + `60/60` `vortex_engine` unit tests PASS, `0` clippy warnings, Gate 2a 43/43 `--verify` PASS, Gate 2b `Q32` profile confirmed `scatter_inline_u128_segment` + `IngestSwwcStage` active.
- **100M `dist` ClickBench (`20261206t184053023z`, `v4b`, `--verify`):**
  - **Best-Hot:** **`5.96 s`** (**NEW ALL-TIME RECORD! `-0.72 s` vs `1e77acb1f`, `-0.66 s` vs `4d12a268e`, `-0.91 s` vs Wave L!**)
  - **Geomean:** **`59.0 ms`** (**NEW ALL-TIME RECORD!** vs `61.7 ms` / `64.4 ms`)
  - **Cold:** `11.03 s` (geomean `95.6 ms`)
  - **Verify:** **43/43 PASS**
  - **Key wins:** `Q28` `985.7 → 634.5 ms` (`-351.2 ms`), `Q32` `851.3 → 602.8 ms` (`-248.5 ms`), `Q31` `198.5 → 127.4 ms` (`-71.1 ms`), `Q30` `147.2 → 120.6 ms` (`-26.6 ms`), `Q33` `498.3 → 478.9 ms` (`-19.4 ms`), `Q34` `476.0 → 467.9 ms` (`-8.1 ms`), `Q09` `347.6 → 319.3 ms` (`-28.3 ms`), `Q08` `171.5 → 157.5 ms` (`-14.0 ms`).
- **Next:** Launch **R4** (direct-indexed dense `u32` array mode + 4K direct-mapped L1 dedup filter & stack SWWC in `DistinctWorkerStream`, targeting `Q09`, `Q27`, `Q04–Q13` → `~5.5–5.6 s`, approaching CedarDB `5.31 s`).


## R4 (`5b14bf4e0`) + R4.5 (`82d9d4699`, `8552f767a`, `clickbench-state-100-v4b`) — Rule #8 Regressions Isolated

- **Date:** 2026-12-06
- **Commits:** `wyrd-vortex@5b14bf4e0` (R4) + `82d9d4699` (R4.5 Track A) + `8552f767a` (R4.5 Track B) (`vortex@abd79986d`, `datafusion@2d7d592bf`)
- **100M `dist` ClickBench (`20261206t194056845z`, `v4b`, `--verify`):**
  - **Best-Hot:** `6.38 s` (vs `5.96 s` baseline) | **Geomean:** **`58.8 ms` (NEW ALL-TIME RECORD!)** | **Cold:** `12.18 s` | **Verify:** **43/43 PASS**
  - **Massive Wins (KEEP):** `Q23` `143.3 → 58.0 ms` (`-85.3 ms`, 2.47×!), `Q22` `180.8 → 115.4 ms` (`-65.4 ms`, 1.57×!), `Q32` `602.8 → 598.9 ms` (new record, Hot 2 `711 → 626 ms`), `Q09` `319.3 → 304.4 ms` (`-14.9 ms`), `Q13` `282.5 → 271.9 ms`, `Q36` `21.4 → 13.6 ms`, `Q39` `79.4 → 72.9 ms`.
  - **Rule #8 Regressions Diagnosed (`20261206t194405417z` isolated `Q08,16,18,28,33`):**
    1. `Q16` (`275 → 407 ms`, `+132 ms`) & `Q18` (`483 → 673 ms`, `+190 ms`) = `+322 ms`: removing RLE from `FixedPlusStr` eliminated consecutive `UserID` run collapsing (doubling/tripling Phase 2 volume). Fix: 1-register consecutive-row RLE before SWWC!
    2. `Q28` (`635 → 770 ms`, `+136 ms`; `656 ms` isolated) & `Q33+Q34` (`947 → 1,023 ms`, `+76 ms`): pre-charging `cached_hashes` + `token_delim_meta` (~`+900 MiB`) in `CompressedOnPairDict::allocated_bytes()` shrank `DecodedOnPairCache` capacity and caused mid-query eviction in the 43-query run, plus 2-pass `FlatScatterSlab` hashed/read `HashedGermanStr` keys twice.
    3. `Q04/Q05/Q08` (`+40 ms`): 4K direct-mapped distinct filter added L1/L2 probes on already-unique pairs after 1-register consecutive dedup.
- **Next:** Close out `#4` (`vortex-buffer` `from_external_owner`/`external_owner` + `StorageOrigin` O(1) `DecodedOnPairCache` keying) + fix all 3 Rule #8 regressions (`Q16/Q18` 1-register pre-SWWC RLE, remove `cached_hashes` pre-charge bloat / revert 2-pass slab on `HashedGermanStr`, remove 4K distinct filter while keeping `DistinctSwwcStage` + `DenseU32Table`).


## `E0` — Control, Official ClickBench Scripts & Live-vs-Total Storage Metrics (`f45557bb6`)

- **Date:** 2026-12-06
- **Commits:** `wyrd-vortex@f45557bb6` (includes pre-`E0` `R4.6 + StorageOrigin` at `f45e3f7f5`, `vortex@e89ccbbbb`, `datafusion@2d7d592bf`)
- **Scope:** Created `agent_docs/experimental-design-implementation.md`, `changes/active/bifrost-vortex-nextgen-olap/` (authoritative plan + seeded `results/ledger.jsonl`), official self-contained `benchmarks/clickbench/{benchmark.sh,create.sql,queries.sql,README.md}` wired into `mise.toml`, `--load-only` + post-load `drop_caches` 3-step sequence, `WYRD_USE_NATIVE_RESOURCES` support in `release_server.rs`, and live-snapshot Iceberg manifest measurement in `clickbench.rs` (`live_vortex_bytes = 12.64 GiB / 6 files` vs `total_disk_bytes = 23.74 GiB / 237 files`).
- **Verification:** Codex PASS (`10/10` `wyrd-capacity` tests, `shellcheck` 0 warnings, `check:deps` & `hakari` clean).

## `E1` — Fast Streaming Scribe (`75d42f4f25`, REVERTED) + Column-Parallel Vortex Writer (`0974fd1618`, KEPT)

- **Date:** 2026-12-06
- **Commits:** `wyrd-vortex@75d42f4f25` (Track A, reverted) + `0974fd1618` (Track B, kept with `parallel_encode` opt-in) (`vortex@e89ccbbbb`, `datafusion@2d7d592bf`)
- **Pre-Registered Hypothesis:** Scaling Scribe shards (`1 → (cpu/4).clamp(1,8)`), worker pools (`3*cpu/4`), `LZ4_FRAME` WAL, zero-sort flush, column-parallel `VortexEncodeRuntime`, `65,536`-row blocks, and deleting `SharedOnPairParsers` (`-1,505 LOC`) will bring 100M ClickBench load to `<= 120 s` without regressing 50-tenant streaming writes (`benchmark:l1:bifrost-writes`).
- **Measured 100M ClickBench (`20261206t220114549z`, `0974fd1618`, 43/43 `--verify` PASS):**
  - **Load time:** `563.89 s → 178.36 s` (`3.16×` faster, `560.6k rows/s`)
  - **Live Vortex size:** `12.64 GiB (6 files) → 11.98 GiB (635 files)` (`-0.66 GiB` from deleting `SharedOnPairParsers`)
  - **Total disk footprint:** `23.74 GiB → 12.23 GiB` (`-48.5%`, zero Forge double-write)
  - **Best-Hot (43/43):** `10.45 s` (on 635 uncompacted ~19 MiB Scribe files; `v4b` was `5.96 s` on 6 files)
- **Measured Gate 5 (`benchmark:l1:bifrost-writes`, `20261206t220716911z`, 12/12 `VALID` vs saved baseline `36d230051`):**
  - **Wins:** `native-write-c64` `2.23M → 3.13M rows/s` (`+40.3%`, up to `4.19M/s` after reverting shard/worker inflation), `otlp-*-c1` `+25.9%` to `+57.7%`.
  - **Regressions (UNACCEPTABLE):** `otlp-logs-skewed-c64` `248.6k → 94.7k rows/s` (`-61.9%`), `otlp-logs-c64` `374.3k → 256.1k rows/s` (`-31.6%`), `otlp-logs-tenants-c64` `258.7k → 208.0k rows/s` (`-19.6%`).
- **Root-Cause Diagnosis (3 interacting causes):**
  1. Scaling Scribe to 8 shards on the 32-CPU L1 host starved the hot tenant in `otlp-logs-skewed-c64` to 1/8th memtable budget while oversubscribing `24+24` Scribe threads + `32` `VortexEncodeRuntime` threads.
  2. Raising `DEFAULT_ROW_BLOCK_SIZE` `8,192 → 65,536` and routing 20 concurrent Scribe persistence threads into one shared `VortexEncodeRuntime` spiked `peak_mem` to `29.87 GB`.
  3. Switching `WAL_IPC_COMPRESSION` from `ZSTD(1)` to `LZ4_FRAME` expanded OTLP WAL bytes ~2.8× (`29.5 → 84.1 B/row`), saturating the 16 GiB WAL backlog over the 180 s warmup.
- **Architectural Verdict & Pivot (`E1.5` Atomic Parallel Bulk Load):**
  - Primary-source `ClickHouse/ClickBench` audit (`README.md:139`, `lib/iceberg/README.md` Rule 4) confirmed explicit post-load Forge compaction/GC waits disqualify `tuned = no`, whereas a public synchronous bulk-load API writing optimal files directly during ingest qualifies 100%.
  - **Action taken:** Reverted **all** `E1` Track A Scribe/WAL/Gate/Queue streaming-path changes back to pre-`E1` (`f45557bb6a`) so 50-tenant streaming writes are 100% untouched. Kept **Track B** (`VortexEncodeRuntime`, `BULK_ROW_BLOCK_SIZE = 65_536`, deleted `SharedOnPairParsers` `-1,505 LOC`, Forge parallel planning & sort-free bin-pack) with `VortexWriterOptions::parallel_encode` defaulting to `false` (`8,192` / `CurrentThreadRuntime`) for Scribe and `true` (`65,536` / `VortexEncodeRuntime`) for Forge and `E1.5` Bulk Load.
  - Revised [plan.md](plan.md) with Codex-approved (`APPROVE WITH EDITS`, all 5 simplicity cuts + 4 ClickBench harness compliance fixes + Read-Path Diagnostician blindspots applied) **`E1.5` Atomic Parallel Bulk Load** as the immediate next stage.

---

## `E1` — Pre-Registration: Fast Ingest & Column-Parallel Compaction

- **Hypothesis:** Eliminating single-threaded BtrBlocks trial sampling + `OnPair` retraining (`45–55%`), ZSTD-1 WAL re-encode on 4 threads (`15–20%`), 60K micro-RPCs (`10–15%`), unsorted `lexsort`/`interleave` + SHA-256 (`8–12%`), and single-shard Scribe contention (`5–8%`) will cut 100M-row ClickBench load+compact time from **`563.9 s` → `<= 120 s`** (target `~60–90 s`), cut live size by `~1.5 GiB` (deleting `SharedOnPairParsers` bloat), and improve 50-tenant write throughput (`benchmark:l1:bifrost-writes`).
- **Base Commit:** `wyrd-vortex@f45557bb6` (`vortex@e89ccbbbb`, `datafusion@2d7d592bf`)
- **Falsification Criterion:** Load+compact `> 150 s` OR any regression on `benchmark:l1:bifrost-writes` (50-tenant writes) triggers Rule #8 `samply` profile diagnosis.
- **Status:** COMPLETE (Track B kept; Track A reverted — see `E1` section above).

---

## `E1.5` — Pre-Registration: Atomic Parallel Bulk Load

- **Hypothesis:** Replacing row-by-row gRPC + Scribe WAL + `publish_scribe()` with synchronous streaming Arrow IPC (`POST /v1/bifrost/tables/{ns}/{name}/bulk-load` + `BulkIngest` + `BifrostVortexWriter` with `parallel_encode: true` / `BULK_ROW_BLOCK_SIZE = 65_536` / sequential rolling at `target_file_size_bytes * 7 / 8` ≈ `1.75 GiB` + 1 atomic Iceberg `fast_append()` + `NOTIFY bifrost_cut`) will cut 100M ClickBench load time from **`178.36 s` → `<= 120 s`** (target `~40–75 s`), emit **`~5–7` optimal `~1.75 GiB` Vortex files** with zero dead Scribe data files (`live ≈ total ≈ 11.98 GiB`), and restore Best-Hot 43/43 `--verify` query time to **`<= 5.96 s`** while leaving Scribe's streaming defaults 100% untouched.
- **Base Commit:** `wyrd-vortex@06df0c3789` (`vortex@e89ccbbbb`, `datafusion@2d7d592bf`)
- **Falsification Criterion:** Load time `> 120 s`, `> 10` live Vortex files, Best-Hot `> 6.2 s`, or any `--verify` / `verify:bifrost` failure triggers Rule #8 `samply` CPU diagnosis.
- **Status:** **KEPT (`wyrd-vortex@b9248b8f8`, `vortex@e89ccbbbb`, `datafusion@2d7d592bf`)**
- **Measured 100M ClickBench (`20261207t053417411z`, `clickbench-state-100-e15`, `tuned = false`, 43/43 `--verify` PASS, `99,997,497` post-query `COUNT(*)` verified):**
  - **Load time:** `563.89 s` (`v4b`) / `178.36 s` (`E1`) → **`87.89 s`** (**`1,137,803 rows/s`**, `6.4×` faster than baseline, `2.03×` faster than `E1`, smashing the `<= 120 s` target by `32.1 s`!)
  - **Live Vortex size:** `12.64 GiB` (`v4b`, 6 files) / `11.98 GiB` (`E1`, 635 files) → **`11.59 GiB`** (`12,449,204,582 B`, **7 optimal `~1.75 GiB` files**)
  - **Total disk footprint (`data_size`):** `23.74 GiB` (`v4b`) → **`11.59 GiB`** (`12,449,312,252 B`, `-51.2%`, **zero dead data files** — only `107 KiB` of Iceberg metadata!)
  - **Best-Hot (43/43):** `8.57 s` (geomean `64.6 ms`; Cold `18.45 s`). All non-string queries match or beat `v4b` (`Q00: 0.7 ms`, `Q01: 6.0 ms`, `Q04: 86.4 ms`, `Q20: 68.9 ms`, `Q22: 121.6 ms`, `Q23: 101.4 ms`, `Q24: 19.0 ms`, `Q32: 608.0 ms`); the `+2.45 s` delta vs `v4b` (`5.96 s`) is concentrated entirely in string `GROUP BY`/`MIN`/`MAX` (`Q33: 1,492 ms`, `Q34: 1,257 ms`, `Q28: 930 ms`, `Q12–Q14: +350 ms`) because `E1` deleted `SharedOnPairParsers` (`-1,505 LOC`) ahead of `E2a`/`E3`'s file-scoped sorted Zstd-3 dictionaries.
- **Verification & Key Lessons:**
  - Gates 1–3 passed: `fmt`, `clippy` across 6 crates, 17/17 `bulk::` unit tests, 10/10 real-Postgres `pg_bifrost_bulk_load_journeys` (including atomic SQL fence `vala.bifrost_publish_table_snapshot` race test and end-to-end fault-injected commit reconciliation), Gate 2a 1-file debug 43/43 `--verify`, Gate 3 Codex review + remediation + Gate auth deduplication (`-52 LOC`).
  - **Lesson (`E1.5` Arrow IPC accounting):** `RecordBatch::get_array_memory_size()` sums `buf.capacity()` per buffer without deduplicating shared zero-copy parent `Bytes` allocations. In LZ4 Arrow IPC streams, incompressible buffers (`raw_uncompressed == -1`) slice the single `wire_len` frame, causing a 4 MiB 105-column frame to report `234 MiB` (`~60×` overcount). Counting exact logical `buf.len()` (`batch_buffer_bytes`) and reserving `decoded_bytes + wire_len` bounds resident RAM soundly without false `413`s.
  - **Artifacts:** `results/E1.5/{result.json,summary.md}`, `results/ledger.jsonl`, saved state `clickbench-state-100-e15`.
- **Next:** **`E2a`** (Vortex `v5` file-scoped lexicographically sorted front-coded Zstd-3 dicts + `rank_remap` + `lengths: BitPacked<u16>` + sorted-dict binary-search `Eq`/`NotEq` pruning/rewrite in `vortex`, targeting `<= 10–11 GB` on disk).

---

## `E2a` — Pre-Registration: Vortex `v5` File-Scoped Sorted Front-Coded Zstd-3 Dicts + Binary-Search `Eq`/`NotEq` Pruning

- **Hypothesis:** Replacing per-block `OnPair`/`FSST` string dicts and non-compact fallback compression on `parallel_encode == true` paths (Bulk Load & Forge) with file-scoped lexicographically sorted front-coded Zstd-3 dictionaries (`vortex.sorted_dict` in `WYRD_2026_11_0`, with `rank_remap: BitPacked<u32>`, `lengths: BitPacked<u16>` + sparse `u32` overflow, probe/mid-file auto-abort, `MemoryPool` tracking, and `BtrBlocksCompressorBuilder::from_session().with_compact().exclude_schemes(...)` enabling `Pco`) plus V1/V2 binary-search `Eq`/`NotEq` pruning & code-equality rewrite will shrink 100M ClickBench live == total disk footprint from **`11.59 GiB` (`12.45 GB`) → `<= 10–11 GB` (target `~8.0–9.5 GB`)**, keep load time **`<= 120 s`**, accelerate `Eq`/`NotEq` string queries (`Q01`, `Q19`, `Q20`, `Q36–Q42`), and pass `43/43 --verify` with zero Scribe streaming changes.
- **Base Commit:** `wyrd-vortex@a045ff9b9c` (`vortex@8a392dc0ef20`, `datafusion@2d7d592bf`)
- **Falsification Criterion:** Total disk footprint `> 11.0 GB`, load time `> 120 s`, or any `--verify` / `verify:bifrost` failure triggers Rule #8 per-column size / `samply` diagnosis before advancing to `E2b`.
- **Status:** **KEPT (`wyrd-vortex@9a9c1d745`, `vortex@8b3a2c9b6`, `datafusion@2d7d592bf`)**
- **Measured 100M ClickBench (`20261207t154318357z`, `clickbench-state-100-e2a`, `tuned = false`, 43/43 `--verify` PASS, `99,997,497` post-query `COUNT(*)` verified):**
  - **Load time:** **`114.98 s`** (`869,675 rows/s`, under `<= 120 s` target)
  - **Live Vortex == Total Disk:** **`10.60 GiB`** (`11,382,512,508 B` live / `11,382,616,686 B` total, **6 optimal files**, `0 B` dead data — down `-0.99 GiB` from `E1.5` `11.59 GiB`, down `-13.14 GiB` from `v4b` `23.74 GiB` total)
  - **Best-Hot (43/43):** `24.43 s` (geomean `158.7 ms`; Cold `28.86 s`). Non-string / `Eq`-pruned queries stay fast (`Q00: 0.9 ms`, `Q01: 6.3 ms`, `Q06: 0.5 ms`, `Q19: 23.5 ms`, `Q32: 599.5 ms`, `Q40–Q42: 9.4–13.4 ms`); the remaining time is concentrated in pre-`E2b` `LIKE` (`Q20–Q23 = 6.88 s`) and pre-`E3` eager `decode_all_to_varbinview` on `Q27/Q28/Q33/Q34` (`9.92 s`).
- **Root-Cause Lessons (`E2a` Neon Audit):**
  1. Single-flight `parking_lot::Mutex` + `OnceLock` on `SortedDictPlanCache` eliminated 16× concurrent Zstd-3 decode stampedes.
  2. `vortex-scan::execution::filter::try_metadata_pruning_plan` needed a `Concat` branch (with lazy unselected-chunk preservation) so `SortedDictPrunePlan` fires on rolled `Chunked([SortedDict_0..N])` layouts.
  3. Rolling `SortedDict` at `160 MiB` (flushing & dropping each rolled builder eagerly at `seq_id.descend()`) keeps high-reuse string columns 100% dictionary-encoded and avoids `vortex.string.zstd` -> `ArrowFallback` -> `StrArena` 2× doubling OOMs on `Q28`; aliasing compacted `values` in `dict_eval.rs` eliminated redundant full-dict retention.
  4. Real `vortex-file` / `BifrostVortexWriter` integration tests (never `TestSegments`-only) and Gate 2a/2b mini-bench profile evidence attached to every Gate 3 Codex review are now mandatory.
- **Artifacts:** `results/E2a/{result.json,summary.md}`, `results/ledger.jsonl`, saved state `clickbench-state-100-e2a`.
- **Next:** **`E2b`** (Automatic adaptive trigram bitmaps on `Utf8` `SortedDict` with incremental `MemoryPool` charging, early abandonment, `2%` cap, and V1/V2 `LIKE`/`NOT LIKE` pruning + block-selective eval, followed by L1 Checkpoint #1 `benchmark:l1:bifrost-writes`).

---

## `E2b / E3` (`SortedDict` + `VTRG` Trigram Bloom) — FALSIFIED & Archived

- **Status:** **FALSIFIED & DROPPED** (archived on local branch `archive/e2-e3-sorted-dict` in both `wyrd-vortex` and `vortex`; superseded by `revision-plan.md`).
- **Measured 100M ClickBench (`20261207t205822532z`, `clickbench-state-100-e3`, `tuned = false`, 43/43 `--verify` PASS):**
  - **Load time:** `143.89 s` (exceeded `<= 120 s` cap)
  - **Live == Total Disk:** `11.02 GiB` (`6` files, `0 B` dead)
  - **Best-Hot (43/43):** **`30.62 s`** (Cold `35.01 s` — **`5.14×` slower** than `R3-Baseline` `5.96 s`, 37/43 queries slower)
- **Root-Cause Findings (Independent Diagnostician `9ad8fcab`, proven on disk):**
  1. `URL` aborted on F0/F1 (`28` dicts + `429` flat uncompressed fallback chunks).
  2. `Referer` shattered into `39` rolling dicts (`1,028 MiB` Zstd-3).
  3. Zstd-3 decode on every hot query without cross-query decoded caching dominated CPU.
  4. Integer `SortedDict` caused `+550 ms` double-gather regression on numeric columns.

---

## `Stage P` — Clean Pivot Back Onto `E1.5`

- **Status:** **COMPLETE** (`wyrd-vortex@dcce51519`, `vortex@06d826792`, `datafusion@95ef4d645` staged for `E4a`).
- **Scope:** Reset `vortex` cleanly to `e89ccbbbb` (zero `SortedDict`), cherry-picked only single-flight `ScanCache` + 0-col `ProjectionPlanner` + public `vortex_datafusion::{row_index, is_row_index_expr}` (`312/312` `vortex-scan` + `1,263/1,263` `vortex-datafusion` tests PASS). Reset `wyrd-vortex` cleanly to `E1.5` (`a045ff9b9c`), preserved `revision-plan.md`, `plan.md`, `experiment-log.md`, `results/E2a/`, `results/ledger.jsonl`, cherry-picked `verify:bifrost` speedups (`09184f568`), and restored `WYRD_BENCH_PORT` (`dcce51519`).

---

## `E2-Rev1 / E2-Rev2 / E2-Rev3` — `SharedOnPairParsers` + `8 MiB` Dict Cap Trials (FALSIFIED)

- **`E2-Rev1` (`00b2c4387`, `20261207t223312552z`):** Restored `SharedOnPairParsers` + `VORTEX_DICT_MAX_BYTES = 8 MiB`, ported `VortexTopKScanExec` (with `BinaryHeap` `MemoryPool` accounting), pinned `vortex@06d826792` + per-file `ScanCache`.
  - **100M Result:** Load `81.19 s`, Disk `12.62 GiB`, Best-Hot `8.82 s` (`43/43 --verify` PASS).
  - **Failure Cause:** `DictStrategy`'s 65K-row probe compared `SharedOnPairCompressor` on `Dict` values against `FSST` on flat fallback, causing false-aborts (`591` flat `URL` chunks + `188` flat `Referer` chunks; `Q33/Q34 = 1,494 ms`). Also `VortexTopKScanExec` regressed narrow 1-col `Q24–Q26` by `+446 ms` due to 2-phase late-mat + per-row `Vec<u8>` alloc.
- **`E2-Rev2` (`4359fb369`, `20261207t231350741z`):** Wired `probe_compressor` (`force_onpair=true`) + `fallback_compressor` (`force_onpair=false`) (`0` flat chunks) and added `VortexTopKScanExec` wide-projection gate (`output_col_count > sort_cols + 1`) + zero-alloc borrowed compare (`Q24: 27 ms`, `Q25: 92 ms`, `Q26: 63 ms`).
  - **100M Result:** Load `78.46 s`, Disk `13.18 GiB` (8 files), Best-Hot `7.67 s` (`43/43 --verify` PASS).
  - **Failure Cause:** Single-batch `SharedOnPairParsers` training overfit `hits_0.parquet` (1 website), causing F1–F7 URLs to expand `2.2×` (`115.8 B/URL` vs `53.0 B/URL` in `v4b`; `Q20–Q23 = 1,528 ms`).
- **`E2-Rev3` (`57448e8f8`, `20261208t000545233z` + 100M `samply` `20261208t000959276z`):** Added 32-batch / `64 MiB` strided pre-training window in `bulk/writer.rs` + 8-way concurrent Parquet reader in `clickbench.rs`.
  - **100M Result:** Load **`83.25 s`**, Disk **`13.51 GiB`** (8 files, `0 B` dead — FAIL vs `<= 12.2 GiB`), Best-Hot **`6.86 s`** (Cold `11.59 s`, `43/43 --verify` PASS — FAIL vs `5.96 s` baseline). `Q20–Q23` dropped `2.6×` (`1,528 → 584 ms`), `Q27: 163.9 ms`, `Q36–Q42: 7.7–13.6 ms`, but `Q33: 712.3 ms (+233 ms)`, `Q34: 714.8 ms (+247 ms)`, `Q28: 756.8 ms (+122 ms)`, `Q39: 138.4 ms (+59 ms)`, `Q09: 361.5 ms (+42 ms)`.
- **Joint Agreed Root-Cause Diagnosis (Codex Diagnostician + Gemini Neon Diagnostician, 100% consensus):**
  1. `R4` (`8552f767a2`) regressions were **already fixed** in `f45e3f7f5a` (`R4.6`, ancestor of HEAD).
  2. **Storage/Executor Coupling:** `SharedOnPairCompressor` unconditionally overrode BtrBlocks cost-based local codecs (accepting OnPair up to 25% larger than FSST), bloating disk by **`+1.92 GiB`** vs `E1.5` (`11.59 → 13.51 GiB`), 100% in 4 columns (`URL +785 MiB` to `2,649 MiB`, `OriginalURL +501 MiB`, `Referer +476 MiB`, `Title +110 MiB`).
  3. **Cache Overflow & Dict Size:** Unpacked `URL` (`~3.2–3.5 GiB`) overflowed the `3 GiB` 32-shard `DecodedOnPairCache`, causing repeated `CompressedOnPairDict::try_new` (`9.50%` of 100M `samply` profile) and `fastlanes::unpack_width_u16::w11/w12` (`6.96%`). `8 MiB` (`65,535`-entry) dicts widened `PendingDictPreAgg::flush_into` to `17.33%` inclusive.
  4. **Client Interleaving Rejected:** 8-way interleaving in `clickbench.rs` added `+330 MiB` (`URL +201 MiB`, `OriginalURL +202 MiB`), hurt `Q09`/`Q39` locality, and is not viable for ordinary sequential streams.
  5. **Approved `E2-Rev4` Fix:** Revert 8-way interleaving in `clickbench.rs`; restore `VORTEX_DICT_MAX_BYTES = 2 << 20` and remove `SharedOnPairParsers` + pretrain window from `bulk/writer.rs` (restoring `E1.5`'s `11.59 GiB`, `~85–88 s` load, and `Q20–Q23 ~339 ms`); cache canonical decoded `Arc<VarBinViewArray>` dictionaries in `DecodedOnPairCache` (tenant-isolated `StorageOrigin` key + explicit representation tag, full payload+views `MetadataReservation` accounting, `4.5 GiB` ceiling bounded by `data_cache_bytes`) and fast-skip retroactive `redecode_dirty_workers`. Validate first on existing `clickbench-state-100-e15`, then fresh 100M `dist`.

---

## `E2-Rev4` — Decoupled `DecodedOnPairCache` + Local `2 MiB` Cost-Based Codecs + Strictly Sequential Load (`KEPT`)

- **Status:** **KEPT** (Codex Gate 3 `PASS`, `43/43 --verify` PASS on fresh 100M load, `clickbench-state-100-e2rev4`, archived in `results/E2-Rev/`).
- **Measured 100M ClickBench via `mise run benchmark:bifrost:clickbench` (`16 vCPU / 32 GiB`, `20261208t021853021z`, `tuned = false`, 43/43 `--verify` PASS):**
  - **Load time:** **`83.32 s`** (`1,200,119 rows/s`, `6.8×` faster than `R3-Baseline` `563.89 s`)
  - **Live Vortex == Total Disk:** **`10.73 GiB`** (`11,518,458,675 B`, **7 optimal files, `0 B` dead** — `-0.86 GiB` vs `E1.5` `11.59 GiB`, `-1.91 GiB` vs `v4b` live `12.64 GiB`, `-13.01 GiB` vs `v4b` total `23.74 GiB`, already below `E4b`'s `<= 11.5 GiB` goal!)
  - **Cold total (43/43):** **`10.84 s`** (geomean `97.4 ms` — beats `R3-Baseline` `11.03 s`)
  - **Best-Hot total (43/43):** **`6.30 s`** (geomean **`55.3 ms`** — **beats `R3-Baseline` `59.0 ms` by `-6.3%`**! `Q28: 606.1 ms`, `Q09: 302.0 ms`, `Q32: 604.3 ms`, `Q33: 749.6 ms`, `Q34: 718.6 ms`)
- **Measured 100M Tier-2 Scaling (`mise run benchmark:bifrost:clickbench:32c64g`, `32 vCPU / 64 GiB`, `20261208t022256014z`):**
  - **Cold total:** **`9.79 s`**; **Best-Hot:** **`6.29 s`** (geomean **`55.6 ms`**)
  - **`Q33: 556.5 ms`** (`-193 ms` vs `16c/32g`) and **`Q34: 550.3 ms`** (`-168 ms` vs `16c/32g`) prove `-361 ms` immediate headroom on `16c/32g` by decoupling `DecodedOnPairCache` ceiling from `data_cache_bytes` (`3.875 → 4.5 GiB`) in `E4a`.
  - **`Q09: 302 → 460 ms (+158 ms)`** and **`Q32: 604 → 761 ms (+156 ms)`** isolate the exact `16c → 32c` scaling bottlenecks (per-worker allocator churn & Phase 1→2 fan-in) targeted in `E4a`/`E4b`.
- **Artifacts:** `results/E2-Rev/{result.json,summary.md,result-32c64g.json,summary-32c64g.md}`, `results/ledger.jsonl`, saved state `clickbench-state-100-e2rev4`.
- **Next:** **`E4a`** (`<= 4.0 s` Best-Hot: decouple `DecodedOnPairCache` cap on 32 GiB pods to `4.5 GiB`, pin `datafusion@95ef4d645` for `Q29`/`Q35`, worker-scratch FastLanes decode eliminating `mi_page_free_list_extend`, fast `OnPair` `octet_length` for `Q27`, SIMD `memmem` `LIKE` over cached dicts for `Q20–Q23`, and begin eliminating `16c → 32c` allocator churn).

---

## Phase 3 (`TASK-003`) — Prepared execution through real Oracle consumers

- **Pinned Control:** Wyrd `2c96d8a832` (control `c7c693caa2` / `0bb9b36842`), Vortex `50bc9d8690`, Compaction `be6db90f44`.
  - 16 vCPU / 32 GiB Gate 4 control: `69.88 s` load, `6.95 GiB`, `0 B` dead data, `11.01 s` best-hot / `79.4 ms` geomean, 43/43 verified.
  - 32 vCPU / 64 GiB control: `65.75 s` load, `7.00 GiB`, `8.63 s` best-hot / `75.8 ms` geomean.

### Phase 3 / Journey 3.1 — Official ClickBench leaderboard scoring & disclosure (`REQ-010`)

- **Status:** **COMPLETE** (pinned commit `d3e4270f0`, non-measurement reporting contract; engine Gate 2/3 N/A).
- **Type:** Non-measurement reporting contract (engine Gate 2/3 not applicable).
- **Purpose:** Update `benchmarks/clickbench/leaderboard.py` to compute the official ClickBench shifted-ratio score `geomean((0.010 + time) / (0.010 + cohort_best_time))` in seconds, select `min(run2, run3)` only when both hot repetitions succeed (preserving `0.0` as valid), keep raw hot sum and raw geomean separate without the 1-ms floor, disclose category/hardware/tuned filters, complete 43/43 eligibility, exclusions, pinned official method/source, and keep final SELECT caching disabled while distinguishing intermediate reuse.
- **TDD & Review Handoff:**
  - Test-only RED committed at `0cdad19f76` -> tightened to `816b83d2bf` after Codex `$wyrd-task-review` caught 3 P1 test gaps (explicit official method/source & cache-policy disclosure, explicit unavailable local-baseline status, and 3rd-rep-faster / `0.0` / failed-rep local-result cases).
  - Baseline RED on `816b83d2bf`: `mise exec -- uv run --directory sdks/wyrd-sdk-python pytest -v --tb=short ../../benchmarks/clickbench/test_leaderboard.py` -> **7 collected, 7 failed** (meaningful behavioral failures on old 1-ms floor, `0.0` drop, failed hot rep acceptance, unshifted ratio, missing disclosures).
- **Implementation & GREEN Verification (`d3e4270f0`):**
  - `mise exec -- uv run --directory sdks/wyrd-sdk-python ruff check ../../benchmarks/clickbench/leaderboard.py ../../benchmarks/clickbench/test_leaderboard.py` -> `All checks passed!`
  - `mise exec -- uv run --directory sdks/wyrd-sdk-python pytest -v ../../benchmarks/clickbench/test_leaderboard.py` -> **7 passed in 0.20s** (zero edits to `test_leaderboard.py` after accepted handoff).
- **Learning:** Sharing `select_hot_times` between leaderboard cohort entries and `parse_local_result` prevents local comparison drift on 0-ms and failed-repetition handling.
- **Next:** Journey 3.2 (Prepared scalar SQL + Vortex `PreparedPrimitive<T>` + `oracle/fused/` core + REQ-011 first instrumented milestone).

### Phase 3 / Journey 3.2 — Prepared scalar SQL, `oracle/fused/` core & REQ-011 diagnostics (`REQ-001`, `REQ-002`, `REQ-004`, `REQ-007`, `REQ-008`, `REQ-011`)

- **Status:** **GATE 1 COMPLETE** on `31932a57f` (Vortex `7d466ad83`). Gate 2A/2B (`--debug`) and Gate 3 (`dist` 100-file) deferred to Phase 3 exit after Journey 3.6 per maintainer direction.
- **Principal variable:** Replacing ad-hoc scalar decode/allocation with Vortex `PreparedPrimitive<T>` (`vortex-fastlanes`) + `oracle/fused/` scalar aggregate core + persisted Oracle worker fusion (`rewrite_worker_plan`) + opt-in REQ-011 work diagnostics.
- **Fixed workload & control:** Pinned control `2c96d8a832` (Wyrd `c7c693caa2`/`0bb9b36842`, Vortex `50bc9d8690`, Compaction `be6db90f44`); 16 vCPU / 32 GiB (`11.01 s` best-hot, `79.4 ms` geomean, 43/43 verified).
- **TDD & Review Handoff:**
  - Test-only RED committed at `d08404744` + `8762dd863` -> tightened to `bec26b54c6` after lightweight Codex check flagged 4 P1 fixture gaps; re-check returned **ACCEPT**.
- **Gate 1 Verification on `31932a57f` (Vortex `7d466ad83`):**
  - Vortex `cargo test -p vortex-fastlanes` + `cargo clippy -p vortex-fastlanes --no-deps --all-targets -- -D warnings`: **PASS** (1,389 lib + `prepared_no_alloc` + 4 widen + 4 doctests, 0 warnings).
  - `mise run check:deps` + `mise run check:tenant-isolation`: **PASS**.
  - `mise exec -- cargo clippy --locked -p vala-bifrost-redux -p wyrd-server -p wyrd-capacity --all-targets -- -D warnings`: **PASS** (0 warnings).
  - `vala-bifrost-redux` (`prepared_scalar_tests::` + `profile::` + `vortex_engine::tests::`): **73/73 PASS**.
  - `wyrd-capacity` (`work_diagnostics` + `clickbench::tests::`): **PASS** (5/5 `work_diagnostics` including delayed out-of-order `trace_id` join and explicit `Complete`/`Partial`/`Unavailable`/`NotApplicable` status).
  - `wyrd-testing` Tier-1 Oracle `prepared_scalar::`: **4/4 PASS** (cold/warm/rebound, PeerCluster remote worker prepared read + single leader fold, in-flight cancellation with retained charge + settlement, post-output streaming failure without restart).
- **Learning:** Distributed worker fusion in `TenantWarehouseReads::rewrite_worker_plan` must preserve `AggregateOutputMode::Partial` partition count (`file_groups.len().max(1)`) AND retain the unexecuted original child subtree (`metric_topology_child`) so `datafusion-distributed`'s pre-order `MetricsCollector` aligns 1:1 with the leader's serialized stage plan without changing `vortex_stage_codec`.
- **Next:** Parallel implementation of Journeys 3.3–3.6 modules (`dictionary/`, `distinct.rs`/`merge/`, `admission.rs`, `top_k*`/`unordered_limit.rs`/`sort_order_id` plumbing), landing and Gate-1-verifying each journey cleanly, then Phase 3 exit Gate 2A/2B (`--debug`) -> Codex diagnostician -> Gate 3 (`dist` 16c/32g + 32c/64g) -> `$wyrd-task-review`.

---

### Phase 3 / Track A1 — Runtime partition planning, stable merge-phase grants, and bounded DISTINCT owner folding (`TASK-003`)

- **Status:** **IN PROGRESS** (baseline Wyrd `b65b4b28cc`, Vortex `f2a768d3d0`).
- **Fixed workload & control:** 100M ClickBench (`99,997,497` rows, 100 partitions, `tuned = false`, 16 vCPU / 32 GiB), saved state `/tmp/cb_100m_state_v2`. Last full release baseline at `8528cff01d` (`5,633.46 ms` profiled hot total, `19.96 GiB` Peak RSS, `81.25 GiB` `alloc_space`); current HEAD 5-query diagnostic regression on `Q04`/`Q08`/`Q09`/`Q11`/`Q18` (`5,053.0 ms` hot total across 5 queries alone).
- **Hypothesis:** Replacing compile-time `32`-way fixed partitioning (`NUM_PARTITIONS`/`DISTINCT_PARTITIONS`) with runtime partition planning (`3..=11` bits, wide floor `6` at width >= 8, byte-derived block capacities), establishing one admitted merge-phase memory grant divided across actual concurrent owners, pre-sizing and resetting reusable `DistinctDedupScratch` per admitted owner, and retiring physical 64-way scatter and duplicate serial merge paths will eliminate excessive partition working sets, repeated headroom re-sampling, and owner-table growth churn.
- **Expected structural improvement:** Zero pair relocation after admitted owner initialization, zero physical subdivision scatter copies, peak charged bytes within the admitted merge-phase grant across concurrent owners, and recovery of the `Q04`/`Q08`/`Q09`/`Q11`/`Q18` regression on full 100M release runs.
- **Falsifier:** Structural work-budget counters fail (any physical re-scatter, owner-table growth after fitting init, or reservation leak on cancel/refusal), `43/43 --verify` fails, or full 100M release timing/allocation regresses despite passing structural counters.
- **Planned evidence:** `verify:bifrost:cost-contracts` (including `runtime_partition_distinct_owner_fold_100m_rows`), full `vala-bifrost-redux` oracle/storage unit + integration + journey tests, independent read-only review, supplemental 6-query probe (`4,8,9,11,18,28`), and full 100M release unprofiled (`--runs 3 --verify`) + profiled (`--runs 2 --profile both --diagnostics`) runs with triage and diagnosis.



### Unit 2 — Scheduling, unordered LIMIT and dictionary evaluation

The original run on the working tree at `50acb7410` passed 45 focused and 230 broader tests. The independent review found that those checks missed production dispatch, peak memory and repeated scan opens. The scheduling oracle had caught 49,078 odd-split mismatches. It compares startup and cut arithmetic only.

#### Unit 2 remediation on the same uncommitted worktree

The restored four-file fixture at width 16 reproduced 32 two-pass scans against a budget of eight. A blocked scalar scan left an idle peer without work. At width one, the first claim covered only 786,432 of 3,145,728 bytes. The worker dictionary cache held 37,408 bytes after clear. With 1,600 bytes available, a 100-value dictionary failed during optional hash growth. A sparse selection of short values charged an unselected 64 KiB outlier.

- **F01, F03–F05.** Both grouped LIMIT executors share pilot progress and stream handoff. COUNT incorporates the delivered prefix directly. General aggregation replays the charged prefix once. One worker inherits the unread stream. The pilot admits replacement buffers before growth. Locked workers admit every accumulator and presence flag and fold into the first worker’s storage.
- **F02, F09, F12.** Workers publish the unread part of their claims and advance on scan boundaries. Idle workers select a victim by estimated remaining time. Width one keeps each range together. Coalesced files stay whole. The scan fixture covers both four and sixteen files, and DISTINCT counts successful stream opens separately from unique paths.
- **F07, F08, F10, F11.** Worker and shared dictionary indexes charge replacement capacity before growth. Span retirement and cache clear release backing storage. Optional compaction releases a refused attempt before plain evaluation. A successful compact result holds only its unique values and remap, with continuous reservation ownership.
- **F06.** Sparse gathers resolve logical slice bounds, reject invalid active codes and admit selected descriptors, validity, compressed metadata and payload before decoding. Plain views borrow the source buffers. Long strings reserve arena capacity before copying. The pressure test checks allocator activity on refusal and successful reads that exclude the outlier.
- **F13.** The registered contract exercises a stalled COUNT pilot over 70,000 rows, planned SUM completion, a parked scalar scan with a live peer, replay handoff, sparse scratch peaks, slot retirement and optional compaction and registry refusal. The broader work-budget checks also exposed repeated interning of shuffled equal hosts. Grouping cached images in the admitted chunk restored the existing bound. All 30 dictionary countwalk tests passed in the linked test binary.

The original oracle directory rejected both policies when opening its read-only lock file. The unchanged writable copy ran against this checkout. Scheduling passed 200,204 comparisons and partition passed 1,124,505, both with zero mismatches (run IDs `1797125088399010991` and `1797125088986890362`). Live stealing and physical scan counts are covered separately in Rust.

Test-first process compliance was incomplete. Concurrent module splits blocked some initial builds, and some queued tests ran after implementation. In particular the production LIMIT rewrite, handoff, scratch growth and locked-state tests have no verified pre-change behavioral failure.

The front-coded output retained 750 bytes while an Arrow alias was live. The test now verifies that the last alias releases the charge. The overlap fixture sometimes saw one worker finish before a peer received its batch. The two parallel LIMIT fixtures now hold the first real batch until a peer delivers another, with a bounded wait. This coordination is test-only.

Final verification passed formatting, all-feature and all-target Clippy with warnings denied, the requested 96 tests and all 504 engine, scan and fused tests. One earlier broad run observed a live object-store read after Pass 2 cancellation and one 4,937-byte backing allocation in the warm recycler. Both checks passed unchanged on the final broad run and three further runs alongside the LIMIT overlap check. The two intermittent observations remain unexplained.

The scan changes move existing object-store scan opens to worker claim boundaries. A pilot continuation reuses its open stream. No PostgreSQL, Scribe or Vault waits were added. The largest changed Rust file by line count has 2,484 lines and the largest by size has 101,977 bytes. No suppression or unsafe block was added. The tracked-file name check returned zero matches after replacing external project names with descriptive citations in twelve documents. Those citations retain the inspected revisions and source file references.

### Group 2 — Memory reclaim, depot governance, and layout-aware engine ingest

- **Changes:** Replaced fixed 1 MiB shrink thresholds, 1 GiB region class ceilings, and the fixed 16,384-entry / dense-span ingest floor with ownership-boundary `TrackedReservation::sync`, 28-class (`REGION_MIN..=512 GiB`) page-rounded `RegionDepot` with half-pool parking (`held - beside <= C / 2`), `C / 6` soft retention, pressure-driven reclaim (`ReclaimingMemoryPool`), continuous checkout reservation handoff (`try_take_admitting` / `try_take_vec_admitting` / `take_bounded` / `take_vec_bounded`), query-scoped `RegionDepot::for_pool` wired into production `vortex_engine` and `fused/merge`, query-governed disk-backed spill (`ingest/spill.rs` via `DiskManager` / `SpillFile` / `SpillWriter` charging the process scratch ledger with pre-admitted `SPILL_IO_BUF_BYTES` headroom, `CpuLanes::off_lane` I/O, and `CancellationToken` checks) supporting RLE, non-RLE burst, inline-in-key payload, and typed scatter blocks with `O(frames_in_p)` indexed per-partition seek (`frame_index` + inline-or-heap `PartitionStatsBuf`, admitted in the worker reservation and split into `SealedSpillRun`), frame-payload bounds validation and pre-admitted `TAG_SCATTER_COLS` refill (releasing each frame reservation immediately after folding), inline-in-key payload masking and extraction during spill refill in `merge/mod.rs`, continuous pre-allocation `DenseU32Table` admission across init/growth/promotion, direct `t1_open_bytes` opening budgets in `WorkerKeyState` (including zero/missing estimates without a 16,384-entry fallback) with run-boundary L2 overflow in `ingest_composite_segment`, and strict batch-by-batch byte-weighted `pack_partitions_within_budget` merge execution that releases partition backing even on zero-row selector slices. Deleted unused parallel types `CompactL2CountTable` and `T1BudgetRegion`.
- **Contracts & Tests:** Upgraded `byte_governed_memory_depot_and_engine_ingest_contract` in `oracle/memory_tests.rs` (registered under `verify:bifrost:cost-contracts`) to drive spilled `COUNT(*)`, inline-in-key `COUNT(*) + SUM(i64)`, and typed scatter columns (`TAG_SCATTER_COLS`) through real production merge refill (`execute_merge_partition_at_with_max_groups`), plus mid-spill cancellation cleanup and continuous checkout ownership; added `burst_non_rle_scatter_spills_to_disk_and_recovers_all_keys`, `inline_payload_spill_recovers_exact_counts_and_sums_via_production_merge`, `typed_scatter_cols_refill_enforces_admission_and_rejects_malformed_bitmap`, `dense_u32_stepped_oom_refuses_before_allocating`, and `t1_open_bytes_and_layout_aware_l2_capacity` in `vortex_engine/ingest/tests.rs`.
- **Verification:** Policy oracles (`policy all`: partition 1,124,505/1,124,505, memory 401,704/401,704, scheduling 200,204/200,204), Group 1 differential oracle (17/17 PASS), Group 2 differential oracle (32/32 PASS, run `1797152786306869317`; `g2_spill_steady_state_allocations` metered strictly after 4,000-row warmup with `peak_live_bytes=12,510`, `allocation_calls=44`, `retained=0`), `mise run fmt`, `cargo clippy --locked -p vala-bifrost-redux --all-features --all-targets -- -D warnings` (0 warnings), and focused `cargo nextest` suites on `oracle::memory`, `oracle::hash_partition`, `vortex_engine::ingest`, `vortex_engine::partitions`, `vortex_engine::merge`, and `byte_governed_memory_depot_and_engine_ingest_contract` (81/81 PASS). No PostgreSQL, Scribe, or Vault waits added; no new `unsafe` or suppressions.

### Checkpoint 1 — Full 100M ClickBench Profiled Baseline (`3f0e85ee24`)

- **Commit & Verification:** `3f0e85ee24` (`wyrd-vortex`) / `f2a768d3d0` (`vortex`), **43/43 `--verify` PASS**.
- **Measured Metrics:**
  - Unprofiled best-hot sum: **17.924 s** (`17.92 s`)
  - Profiled best-hot sum: **18.176 s** (`18.18 s`)
  - Query-window server peak RSS (`result.json`): **20.07 GiB** unprofiled / **20.81 GiB** profiled (final diagnostic process window: `21.63 GiB`)
  - Server `alloc_space` (`heap-server-queries.pb.gz`): **164.24 GiB** (`176,350,735,044` bytes)
- **Top Diagnosed Root Causes (81.9% of latency gap owned by Group 3):**
  1. **Q11 (`4,395.5 ms`):** Fused DISTINCT planner rejected `> 1` grouping expression (`oracle/fused/planner.rs:1289`), forcing composite grouped DISTINCT through legacy merge with 85% lazy dictionary string resolution (`with_resolved_entry_bytes` / `StrStore::output_len`).
  2. **Q15 / Q16 / Q18 / Q35 (`1,304–1,459 ms` each):** `WorkerKeyState::roll_scatter_block` (`oracle/vortex_engine/ingest/worker.rs:1227`) polled `CancellationToken::is_cancelled` before checking whether the active scatter block needed rollover, causing `64,775` syscall samples (`84.3%` of all syscalls) and `16,931` contended mutex samples.
  3. **Q08 + Q09 (`2,025.6 ms` combined):** Fused DISTINCT pair scatter (`7.81 GiB`), owner table capacity constructors (`10.17 GiB`), and dictionary burst storage (`2.19 GiB`).
  4. **Q14 (`732.5 ms`) & Q30 (`689.4 ms`):** Early lazy dictionary resolution (`49%`) and legacy scatter/peeling; `take_vec_bounded<T>` accounted for `21.15 GiB` flat allocations.
  5. **Memory telemetry (`3.51 GiB` flat):** `record_memory_transition` (`resources.rs:302–315`) reconstructed labeled `metrics::counter!` / `metrics::gauge!` handles on every memory transition.
  6. **Residual Group 4 scan/decode allocations:** Vortex canonical/VarBinView buffers (`22.76 GiB` cumulative), front-coded dictionary flattening (`8.73 GiB` flat), and repeated `SharedSegmentSource` construction (`3.06 GiB` flat).
