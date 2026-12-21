# Phase 5 Spec: Legacy `oracle/vortex_engine/` Retirement Map (`39,503 LOC → 0 LOC`)

> **Hard Phase 5 Exit Gate:** Zero legacy modules under `crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/` may remain at Phase 5 closeout. Delete each module **in the same change** where its `oracle/fused/` replacement passes `43/43 --verify` and its phase budget — never leave dual production engines.

---

## Module-by-Module Retirement Map

| Legacy File (`oracle/vortex_engine/`) | Current LOC | Retired By | Replacement Owner (`oracle/fused/`) |
|---|---:|---|---|
| `dict_eval.rs` | 2,598 | Phase 3–4 | `fused/dict_ops.rs` + `storage/file_cache.rs` (`dict_filter_cache`) |
| `german_str.rs` | 2,319 | Phase 3 | `fused/dict_ops.rs` (`FlatDict` + `code.front_light` exact collision check) |
| `ingest/dictionary.rs` | 1,106 | Phase 3 | `fused/dict_ops.rs` (eliminates `PendingDictPreAgg` / `RedecodeCtx`) |
| `ingest/dense_u32.rs` | 1,182 | Phase 3 | `fused/agg.rs` (`DirectArray` / dense `u32` file-slice counters) |
| `vector/dictionary.rs` | 428 | Phase 3 | `vortex-file/src/prepared.rs` + `FlatDict` handle |
| `vector/read.rs` | 1,754 | Phase 3 | `vortex-file/src/prepared.rs` + `decode_tile_into` (`1,024`-tile) |
| `vector/packing.rs` | 864 | Phase 3 | `fused/agg.rs` (typed `u32`/`u64`/`u128` key packing) |
| `vector/mod.rs` | 711 | Phase 3 | `fused/scan.rs` (aligned `65,536`-row segments eliminate common refinement) |
| `ingest/mod.rs` | 1,779 | Phase 3 | `fused/scan.rs` + `fused/agg.rs` |
| `ingest/worker.rs` | 1,284 | Phase 3 | `fused/scan.rs` (morsel workers with inter-granule cancellation) |
| `agg_state.rs` | 4,108 | Phase 3 | `fused/agg.rs` (compact orthogonal states, no `OnPair` special cases) |
| `key_layout.rs` | 1,149 | Phase 3 | `fused/agg.rs` (`Empty`, `DirectArray`, `FixedU32/64/128`, `RowBytes`) |
| `count_distinct.rs` | 1,830 | Phase 3 | `fused/distinct.rs` (paired distinct with aggregate riders) |
| `merge/radix.rs` | 1,446 | Phase 3 | `fused/radix.rs` (clean port of 2-level L2 `16→256` radix) |
| `merge/mod.rs` | 1,167 | Phase 3 | `fused/radix.rs` + `fused/agg.rs` |
| `merge/table.rs` | 751 | Phase 3 | `fused/agg.rs` |
| `top_k_scan.rs` | 1,792 | Phase 3 | `fused/top_k.rs` (`ZoneWalk` + sorted-dict O(1) + 2-phase late mat) |
| `top_k.rs` | 755 | Phase 3 | `fused/top_k.rs` |
| `unordered_limit.rs` | 720 | Phase 3 | `fused/top_k.rs` (1-granule pilot + dynamic `LockedKeys` pushdown) |
| `having.rs` | 315 | Phase 3 | `fused/dict_ops.rs` + `fused/agg.rs` (`HAVING`-deferred `MIN`) |
| `partitions.rs` | 287 | Phase 3 | `fused/plan.rs` |
| `planner.rs` | 1,524 | Phase 3 | `fused/plan.rs` (behind `fuse_vortex_plans` seam) |
| `mod.rs` | 1,085 | Phase 5 | `fused/mod.rs` (`FusedVortexExec`) |
| `tests.rs` | 7,860 | Phase 3–5 | `fused/tests.rs` (drop obsolete `PendingDictPreAgg` / `2 MiB` tests; retain all parity, OOM, distributed, and edge-case coverage) |
| **TOTAL DELETED** | **39,503** | **Phase 5 Exit** | **Target `oracle/fused/` `~9–11k LOC` (`~28–30k LOC` net removed)** |

---

## Phase 5 Final Closeout Checklist
1. `ls crates/vala/vala-bifrost-redux/src/oracle/vortex_engine` → directory does not exist (`0 LOC` remaining).
2. `WYRD_2026_11_0` backward read verified via DataFusion fallback / minimal adapter (no legacy `vortex_engine` required).
3. Quiet-host 100M `dist` ClickBench (`mise run bench:build` + `mise run benchmark:bifrost:clickbench -- --runs 3 --verify --allow-dirty`) + `benchmarks/clickbench/leaderboard.py --top 3 --compare <result.json> --local-baseline /home/thorrester/.gemini/antigravity-cli/brain/5818ec47-f020-4cc8-81bb-bbc6bfbfe383/scratch/clickhouse-bench/result.json`:
   - `43/43 --verify` PASS
   - Disk `≤ 7.0 GiB` (`0 B` dead), Durable Sorted Load `≤ 75 s`
   - Intermediate gate (`≤ 2.00 s` / `≤ 14.0 ms`) PASS; Final acceptance (`≤ 1.39 s` / `≤ 8.7 ms`) honestly recorded in `experiment-log.md`, `results/ledger.jsonl`, and `results/Structural/`.
4. `mise run verify:bifrost` PASS, `mise run benchmark:l1:bifrost-reads` (7/7 over Parquet) PASS, `mise run benchmark:l1:bifrost-writes` (50-tenant) PASS.
5. Stop before `E5` (AWS `c6a.4xlarge` manual-only by user).
