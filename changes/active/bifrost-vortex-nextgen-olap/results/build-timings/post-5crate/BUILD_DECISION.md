# Bifrost build decision: retain five crates

**Decision: retain the five-crate layout** (`bifrost-storage`, `bifrost-ingest`,
`bifrost-forge`, `bifrost-execution`, `bifrost-oracle`). Do not extract a sixth
crate in S05.

Evidence: [`summary.md`](summary.md) / [`summary.json`](summary.json) for
`post-5crate`, and [`../post-5crate-oracle/summary.md`](../post-5crate-oracle/summary.md)
for the corrected Oracle test-only class. Same host, toolchain, and warm target
directory; one warm-up and five timed samples per class; every edited source
restored and SHA-256-verified after each sample.

## Debug edit loop

| Class | Median s | Threshold s | Result | Recompiled |
|---|---:|---:|---|---|
| `warm_noop_check` | 0.31 | zero recompilations | PASS | none |
| `engine_private_edit` | 6.80 | ≤ 10.08 | PASS | bifrost-storage |
| `scan_private_edit` | 13.20 | ≤ 12.33 | MISS (+0.87) | bifrost-execution |
| `fused_private_edit` | 14.17 | ≤ 13.02 | MISS (+1.15) | bifrost-execution |
| `oracle_test_only_edit` | **8.39** | ≤ 9.81 | PASS | bifrost-oracle |
| `scribe_private_edit` | 5.82 | ≤ 12.11 | PASS | bifrost-ingest |
| `forge_private_edit` | 6.07 | ≤ 10.01 | PASS | bifrost-forge |
| `server_only_edit` | 18.66 | - | recorded | wyrd-server |
| `warm_test_compile` | 23.64 | - | recorded | all five Bifrost crates |

`oracle_test_only_edit` comes from `post-5crate-oracle` (samples 8.39, 8.66,
8.65, 7.22, 6.98 s). It edits
`bifrost-oracle/src/oracle/peer.rs::tests::oracle_peer_projection_digest_is_order_sensitive`
and recompiles only `bifrost-oracle`. The `post-5crate` row (12.46 s) is
invalid: its anchor, `hash_partition.rs`, moved to `bifrost-execution` in S04,
so it measured an execution edit.

## Release rebuild (`bench:build:release`)

| Class | Median s | vs. 331 s unsplit baseline | ≤ 25 s stretch | Recompiled |
|---|---:|---:|---|---|
| `release_bench_rebuild_engine` | 24.23 | 13.7× | PASS | all five Bifrost crates, wyrd-server |
| `release_bench_rebuild_scan` | 24.47 | 13.5× | PASS | bifrost-execution, bifrost-oracle, wyrd-server |
| `release_bench_rebuild_fused` | 20.14 | 16.4× | PASS | bifrost-execution, bifrost-oracle, wyrd-server |
| `release_bench_rebuild_non_inline` | 23.18 | 14.3× | PASS | bifrost-execution, bifrost-oracle, wyrd-server |

All four release classes land at 20.14–24.47 s, 13.5–16.4× faster than the
331 s baseline and inside the 25 s stretch target. None of the 15 timed
execution-edit release samples (scan, fused, non-inline) rebuilt
`bifrost-storage`, `bifrost-ingest`, `bifrost-forge`, or capacity. The engine
anchor lives in `bifrost-storage`, so its wider rebuild is expected. In those
release builds `bifrost-execution` itself compiles in about 4.2 s.

## Why not a sixth crate

The plan (§S05) allows a sixth crate only when all three conditions hold.
None does:

1. **No isolated prototype.** No sixth-crate prototype has been built and
   measured in isolation.
2. **No repeatable improvement.** Without that prototype there are no repeated
   samples showing a sixth crate improves `scan`/`fused` edit latency. These
   timings do not show that the temporary `vortex_engine/` module alone causes
   the misses.
3. **No release-loop payoff.** `scan` (13.20 s) and `fused` (14.17 s) miss the
   v1 debug *investigation* thresholds by 0.87–1.15 s. Release builds already
   compile `bifrost-execution` in about 4.2 s and beat the stretch target. The
   main candidate to split out, temporary `vortex_engine/`, is scheduled for
   deletion in Stage 3A, so a crate boundary around it would be built only to
   be removed.

**Open for Phase 1 acceptance:** the companion release plan treats the `scan`
and `fused` debug thresholds as mandatory, while the master plan calls them
investigation thresholds. Settle which one governs before Phase 1 acceptance.
If they are mandatory, re-measure after the Stage 3A `vortex_engine/` deletion
before considering a sixth crate.
