# Wyrd Bifrost + Vortex Next-Gen OLAP — Revision Plan (Post-E3 Pivot)

> **Status: AUTHORITATIVE SINGLE SOURCE OF TRUTH** *(supersedes [plan.md](plan.md), which is preserved intact for experimental provenance alongside [experiment-log.md](experiment-log.md) and [results/ledger.jsonl](results/ledger.jsonl)).*
>
> **Why This Revision Exists (Hard Empirical Evidence):**
> The `E2a` + `E2b` + `E3` rolling Zstd-3 front-coded `SortedDict` experiment was falsified on 100M `dist` ClickBench (`target/benchmarks/clickbench/20261207t205822532z/result.json`):
> - Saving only **`0.57 GiB`** of disk vs `E1.5` (`11.59 GiB → 11.02 GiB`) cost **`+56.0 s` of load time** (`87.89 s → 143.89 s`, breaking the `<= 120 s` target) and **`+24.66 s` of query time** vs `R3-Baseline` (`5.96 s → 30.62 s`, `5.14×` regression; 37 of 43 queries slower).
> - On-disk layout inspection of all 6 `.vortex` files (`clickbench-state-100-e3`) proved four structural flaws:
>   1. **Rolling `SortedDict` shattered instead of staying file-scoped:** `URL` aborted on F0 (`84.6%` flat) and F1 (`73.6%` flat) into **28 dicts + 429 flat chunks** (26% of rows unindexed); `Referer` shattered into **39 dicts (`1,028 MiB` Zstd-3)**; `Title` into **25 dicts (`589 MiB`)**; `SearchPhrase` into **10 dicts (`135 MiB`)**.
>   2. **Zstd-3 front-coded blocks + zero cross-query decoded cache** forced multi-second Zstd-3 re-decompression on every hot run (`Q28: 6,403 ms`, `Q33/34: 1,971/2,004 ms`, `Q05/13/14/16/18: 2.0–3.5 s` each).
>   3. **Forcing high-NDV integers (`UserID`, `ClientIP`, `CounterID`, `ResolutionWidth`) into `SortedDict`** traded 40 GB/s sequential FastLanes/Pco scans for 2 L3-missing random DRAM gathers per row (`sorted_primitives[rank_remap[code]]`) and dropped `wyrd.bloom.v2`, regressing 10 integer queries by **`+550 ms`**.
>   4. **`E2b` trigram Bloom construction** added **`+28.9 s`** to load while `Q20–Q23` still ran **`2.9×` slower** than `R3-Baseline` (`1,425 ms` vs `486 ms`).
> - Meanwhile, **`E1.5`** (`b9248b8f8`, `OnPair` + FastLanes/Pco + atomic parallel bulk load) ALREADY achieved **`87.89 s` load** (`6.4×` vs `R3-Baseline`), **`11.59 GiB` live == total disk (`0 B` dead data)**, and **`3.05 s`** on the 35 non-broken queries (identical to `R3-Baseline`'s `3.03 s`), with its only gap (`5.96 s → 8.57 s`, `+2.61 s`) caused by `E1` (`0974fd1618`) deleting `SharedOnPairParsers` (which broke `CompressedOnPairDict::dict_fingerprint` equality for compressed-space `GROUP BY` on `Q33/Q34/Q28/Q12–14/Q05`).

---

## 1. Targets & Non-Negotiable Rules

### Targets (100M Unsorted ClickBench, `tuned = no`, `43/43 --verify`, 16 vCPU / 32 GiB Ryzen 9 9950X, 100% Iceberg-Immutable)
- **Query (Best-Hot):** **`<= 2.0 s`** *(strictly monotonic improvement: every stage MUST beat `R3-Baseline` `5.96 s` once `E2-Rev` lands — zero accepted regressions)*
- **Load Time (single-pass atomic bulk load):** **`<= 120 s`** *(maintain `E1.5`'s `~85–95 s`)*
- **Data Size (Live Snapshot AND Total on Disk):** **`<= 11.6–12.2 GiB`** *(target `<= 11.5 GiB`, `0 B` dead data)*
- **Multi-Tenant & L1 Parity:** `mise run verify:bifrost` PASS, `mise run benchmark:l1:bifrost-reads` **7/7 sweep over Parquet**, `mise run benchmark:l1:bifrost-writes` (50-tenant write benchmark) PASS with full tenant isolation & fair-eviction invariants intact.
- **Scope Boundary:** Agent execution stops after `E4` + L1 Checkpoint #2. **`E5` (AWS `c6a.4xlarge`) is manual-only by the user — never run AWS steps.**

### Non-Negotiable Engineering & Process Rules
1. **Zero `unsafe` in `wyrd-vortex`**, zero `cfg(target_os)`, zero `#[allow]`/`#[expect]`, complete rustdoc (`# Errors`, `# Panics`). Hardware SIMD intrinsics live strictly in `vortex` behind runtime `is_x86_feature_detected!` with portable scalar/NEON fallbacks.
2. **Zero hacks, zero runtime guards, zero query-specific shortcuts.** Correctness is structural by type and contract.
3. **No monoliths** (soft cap ~500–800 lines per implementation file; clean module boundaries across `wyrd-vortex`, `vortex`, `datafusion`).
4. **Updated Gate 2b Profile Rule:** Always profile **ALL 43 queries** (`--runs 1 --profile cpu`) on `--files 5` (`--reuse-state`) — never cherry-pick a query subset that hides dense full-scan regressions.
5. **Mandatory Gate 3 Codex Review:** Every stage requires independent Codex review with Gate 1 + Gate 2a (`--verify`) + Gate 2b (all-43-query `samply` profile) attached before any `dist` build.
6. **Strict No-Regression Gate:** No stage advances if 100M `dist` regresses Best-Hot query time or breaks the `<= 120 s` load / `<= 12.2 GiB` disk budgets.
7. **Local Commits Only:** Commit cleanly per verified milestone across repos (zero attribution footers, never push without explicit user approval). Use `WYRD_BENCH_PORT=18080` locally while the user's UI dev server runs on `:8080`.

---

## 2. Explicit Disposition Ledger: KEEP vs. DROP

### KEEP (Carry Forward onto Clean `E1.5` Base)
| Item | Source Commit(s) | Reason / Evidence |
|---|---|---|
| **`E0` + `E1` Track B** (column-parallel `VortexEncodeRuntime`, `BULK_ROW_BLOCK_SIZE = 65_536`) | `wyrd-vortex@0974fd1618` | Fast parallel encoding, Scribe streaming path untouched |
| **`E1.5` Atomic Parallel Bulk Load** (`POST /bulk-load`, `wyrd.bulk_op_id`, `fast_append`, 0-byte `_row_id`) | `wyrd-vortex@b9248b8f8`, `a045ff9b9c` | **`87.89 s` load**, **`11.59 GiB` live == total (`0 B` dead data)**, 7 optimal files |
| **`verify:bifrost` Speedups + `WYRD_BENCH_PORT`** | `wyrd-vortex@e677ae2ee` + port override from `ee2b7f79b` | `ts:build:testing` `4m48s → 10s`, Postgres template DB cloning (`integration:sql` `11s`), parallel nextest |
| **`OnPair` + FastLanes/Pco + `DecodedOnPairCache` / `CompressedOnPairDict` / `PendingDictPreAgg`** | Already intact in `wyrd-vortex@a045ff9b9c` (`E1.5`) & `vortex@e89ccbbbb` | Proven **`5.96 s`** floor (`R3-Baseline`), 100% coverage on 15M-NDV `URL` with zero aborts, fast SIMD decode *(note: `E1.5` does not write `wyrd.bloom.v2`; restore optionally for `Q19`/`Q36–42` if needed)* |
| **Single-Flight `ScanCache` & Warm Inline Prepare + 0-Col `ProjectionPlanner` Short-Circuit** | Cherry-pick from `vortex@5929423e3` & `db69bdbce` onto `vortex@e89ccbbbb` | Eliminates `96× V2ScanBuilder::prepare()` overhead and gives `Q00: 0.7 ms`, `Q01: 6.6 ms` |
| **2-Phase Late-Materialization `VortexTopKScanExec`** *(enhanced with `ProjectionExec` peel for `Q24`/`Q26`)* | Port `top_k_scan.rs` + planner wiring from `wyrd-vortex@ee2b7f79b` | `0.7%` CPU on Phase 1; eliminates wide materialization on `Q23–Q26` |
| **`E4a` DataFusion Optimizer Rules** (`FoldSumConstant` for `Q29`, `EliminateGroupByConstant` for `Q35`) | `datafusion@95ef4d645` | Already built, tested (`989+` tests), and Codex `PASS` (`0/0/0`) |

### DROP / REVERT (Falsified by 100M `dist` & On-Disk Audit)
| Item | Dropped Commit(s) | Reason |
|---|---|---|
| **`E2a` Rolling Zstd-3 Front-Coded `SortedDict` (strings & integers)** | `wyrd-vortex@9a9c1d745` + `vortex` `SortedDict` strategy | Shattered `URL`/`Referer`/`Title` into 102 dicts + 429 flat aborts; Zstd-3 too slow on hot queries; integer `SortedDict` caused `+550 ms` double-gather regression and dropped `wyrd.bloom.v2` |
| **`E2b` Per-Block Trigram Bloom (`VTRG v2`) on `SortedDict`** | `vortex@12a688d6d`, `2da96210a`, `145acc387` | `+28.9 s` load overhead; `Q20–Q23` still `2.9×` slower than `R3-Baseline` |
| **`E3` `SortedDict`-only `vortex_engine` rewrite & deletion of `DecodedOnPairCache` / `OnPair` fast paths** | `wyrd-vortex@ee2b7f79b`, `6976d8d11`, uncommitted `f882fcf8` | Regressed Best-Hot `5.96 s → 30.62 s` (`5.14×`) |

---

## 3. Revised Architecture & Ablation Ladder (`Pivot → E2-Rev → E4a → E4b`)

### Stage P — Clean Pivot Checkpoint (`E1.5` + Kept Wins)
- **Git mechanics:**
  - `vortex`: branch cleanly from `e89ccbbbb` (`E1.5` base, zero `SortedDict`) and cherry-pick ONLY:
    1. Single-flight `ScanCache` & warm inline prepare (`5929423e3`).
    2. 0-column `ProjectionPlanner` short-circuit (`db69bdbce` `vortex-scan` hunk only).
    3. Public `vortex_datafusion::{row_index, is_row_index_expr}` (for `VortexTopKScanExec`).
  - `wyrd-vortex`: reset branch cleanly to `a045ff9b9c` (`E1.5`, preserving full `OnPair` + `DecodedOnPairCache` + `PendingDictPreAgg` intact and keeping `.with_batch_size(8_192)` — do NOT port `65_536` scan batch size from `E3`), then cherry-pick:
    1. `e677ae2ee` (`verify:bifrost` speedups) + `WYRD_BENCH_PORT` override.
    2. Query-scoped per-file `ScanCache` wiring in `morsel.rs`.
    3. `top_k_scan.rs` (`VortexTopKScanExec`, stripping its 4 `SortedDictValues` touchpoints ~140 LOC, and adding `ProjectionExec` peel in `E2-Rev`).
    4. Keep `results/E2a/`, `experiment-log.md`, `results/ledger.jsonl`, `plan.md`, and this `revision-plan.md` preserved for full provenance!
- **Target:** Clean compiling base with `verify:bifrost` speedups + `OnPair`/`FastLanes`/`Pco`/`DecodedOnPairCache` restored.

### Stage `E2-Rev` — Recover & Beat `R3-Baseline` (`<= 5.0–5.5 s` Best-Hot, `<= 100 s` Load, `<= 12.2 GiB` Disk)
Close the exact `+2.61 s` gap between `E1.5` (`8.57 s`) and `R3-Baseline` (`5.96 s`) while bounding `SharedOnPairParsers` disk overhead:
1. **Verified root cause of `E1.5` (`8.57 s`) vs `R3-Baseline` (`5.96 s`):**
   - `0974fd1618` deleted `SharedOnPairParsers`, which previously trained ONE shared `OnPair` token table per UTF-8 column so every chunk embedded byte-identical `(dict_bytes, dict_offsets)`. That enabled `CompressedOnPairDict::dict_fingerprint` matching across all chunks/files for **compressed-space `GROUP BY`** (`Q33: +1,013 ms`, `Q34: +789 ms`, `Q28: +295 ms`, `Q13: +164 ms`, `Q14: +108 ms`, `Q12: +101 ms`, `Q18: +108 ms`, `Q05: +62 ms`).
2. **Clean architectural fixes in `E2-Rev` (all 5 decisions user-locked via `/grill-me`):**
   - **Restore `SharedOnPairParsers` on bulk load** (scoped to `Dict(OnPair)` columns without overriding `FSST` fallback chunks) **+ raise `VORTEX_DICT_MAX_BYTES` from `2 MiB` → `8 MiB`** (still `u16` codes, zero Vortex format change!): cuts dict count ~3× (`7,011 → ~2,500`), cuts duplicate `OnPair` token-table overhead ~3× (`~11.7–12.0 GiB` total disk, `~85–90 s` load), and slashes `PendingDictPreAgg` cross-chunk merges ~3×.
   - **Keep `DecodedOnPairCache` as-is** (`<= 3 GiB`, 32-shard LRU, structurally tenant-isolated via `StorageOrigin`) and **skip `wyrd.bloom.v2` on `BulkIngest`** (`E1.5` is net `15.2 ms` faster across `Q19+Q36–42` without it).
   - **Fix `VortexTopKScanExec` (`Q23–Q26`):** Strip its 4 `SortedDictValues` blocks (~140 LOC), add `ProjectionExec` peel above `SortExec(fetch=K)` so `Q24` and `Q26` (which project out `EventTime`) also take the 2-phase late-materialization fast path, and keep `.with_batch_size(8_192)` (never `65_536`).
   - **Zero-column `ProjectionPlanner` (`Q01`/`Q20`) + per-file `ScanCache` (`96× prepare()` eliminated).**
- **Hard Exit Gate:** 100M `dist` `43/43 --verify` PASS, **Best-Hot `< 5.5 s`** (strictly beating `R3-Baseline` `5.96 s`!), **Load `<= 100 s`**, **Live == Total Disk `<= 12.2 GiB`**, plus `mise run verify:bifrost` PASS and **L1 Checkpoint #1 (`benchmark:l1:bifrost-writes` PASS)**.

### Stage `E4a` — Optimizer Rules, FastLanes Scratch & `OnPair` Hot-Path Kernels (`~5.0–5.5 s → <= 4.0 s`)
Ported directly from `plan.md` Pillar 4a & Pillar 5, plus targeted `OnPair` wins proven by `R3-Baseline`'s top-20 query breakdown:
1. **Pin `datafusion@95ef4d645`** (`FoldSumConstant` for `Q29: 35 → ~5 ms` + `EliminateGroupByConstant` for `Q35: 97 → ~32 ms` & `Q34` constant key folding).
2. **Worker-scratch FastLanes decode for non-dict primitives** (`vortex_engine/vector/mod.rs` — eliminates `execute::<PrimitiveArray>` / `mi_page_free_list_extend` `#1` self-CPU across `Q02–04, Q08–11, Q15–18, Q30–32, Q35`).
3. **Fast `OnPair` byte-length evaluation (`Q27: 177 → ~30–40 ms`):** Compute `octet_length` over `OnPair` token lengths without full string materialization.
4. **SIMD `memmem` / `vpcmpeqb` substring `LIKE` over cached `OnPair` dicts (`Q20–Q23: 486 → ~120–160 ms`):** Evaluate `LIKE '%...%'` once per distinct `OnPair` dictionary entry using cached decoded dicts + SIMD substring search (zero Zstd decompression, zero load-time trigram overhead!).
5. **100M `dist` full-43-query `samply` profile** after `E4a` to rank the exact remaining milliseconds for `E4b`.
- **Hard Exit Gate:** 100M `dist` `43/43 --verify` PASS, **Best-Hot `<= 4.0 s`**, **Load `<= 100 s`**, **Disk `<= 12.2 GiB`**.

### Stage `E4b` — Hardware Roofline Polish & Coarser `u32` `OnPair` Dicts (`~3.8–4.0 s → <= 2.0 s`)
Strictly driven by the post-`E4a` 100M `dist` 43-query `samply` profile:
1. **Dense `(VortexArray, Mask)` selection pass-through** when `mask.density() >= 0.25` (eliminates `MaskStage` copy overhead on `Q27/Q28/Q12–14`).
2. **Pooled radix slab reuse + runtime AVX-512 `vmovntdq` NT-SWWC & `vpcmpeqb`** strictly isolated in `vortex` behind `is_x86_feature_detected!` + portable scalar/NEON fallback (zero `cfg(target_os)`) — attacks `Q32` (`603 ms`), `Q18` (`483 ms`), `Q33/Q34`, `Q09` (`319 ms`).
3. **`u32`-coded coarser `OnPair` dictionaries (if post-`E4a` `samply` confirms `PendingDictPreAgg` cross-chunk merge still dominates `Q33/Q34/Q28`):** Reduce `URL`/`Referer` from ~240–400 `u16` chunks/file to ~8–16 `u32` `OnPair` chunks/file while preserving shared `OnPair` token tables, slashing cross-chunk merge overhead AND cutting duplicate token-table bytes on disk!
4. **Any remaining top-3 hotspots** exposed by the post-`E4a` 100M `dist` `samply` profile (e.g. `Q28` `PrefixDelimExtract` over cached `OnPair` dicts, fused `DenseU32Table` `COUNT(DISTINCT)` on `Q08/Q09`, `Q32`/`Q18` scatter optimization).
- **Hard Exit Gate (Final Closeout):**
  - Back-to-back quiet-host 100M `dist` ClickBench `43/43 --verify` PASS: **Best-Hot `<= 2.0 s`**, **Load `<= 120 s`**, **Live == Total Disk `<= 11.6 GiB`**.
  - `mise run verify:bifrost` PASS.
  - **L1 Checkpoint #2:** `mise run benchmark:l1:bifrost-reads` (**7/7 sweep over Parquet**) + `mise run benchmark:l1:bifrost-writes` (**50-tenant write benchmark PASS**).
  - Archive `results/E4/`, update `results/ledger.jsonl` and `experiment-log.md`, commit locally. **Stop after `E4` — do NOT run `E5` (AWS).**

---

## 4. Mandatory 6-Gate Protocol (Updated)

1. **Gate 1:** `cargo hakari generate --diff`, `cargo fmt --all -- --check`, `cargo clippy --locked -p vala-bifrost-redux --tests -- -D warnings`, targeted `nextest` unit/parity/OOM tests (`pool.reserved() == 0`).
2. **Gate 2a:** `debug` `--files 1 --runs 1 --verify` (43/43 DataFusion parity).
3. **Gate 2b:** `debug` `--files 5 --reuse-state ... --runs 1 --profile cpu` across **ALL 43 queries** — verify new symbols are active and zero unexpected regressions appear.
4. **Gate 3:** Independent Codex review (`gpt-6.1-sol`) with Gate 1 + Gate 2a + Gate 2b (all-43-query profile) attached.
5. **Gate 4:** Quiet-host 100M `dist` ClickBench (`43/43 --verify`, `WYRD_BENCH_PORT=18080` locally) + full 43-query 100M `dist` `samply` profile. Must strictly improve Best-Hot without breaking load/disk budgets.
6. **Gate 5:** `mise run verify:bifrost` at each full milestone; L1 Checkpoint #1 (`benchmark:l1:bifrost-writes`) at `E2-Rev`; L1 Checkpoint #2 (`benchmark:l1:bifrost-reads` 7/7 + `benchmark:l1:bifrost-writes`) at `E4b` closeout.
