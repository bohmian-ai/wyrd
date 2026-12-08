# Experimental Design & Implementation Ruleset

Applies to every performance, storage, compaction, or query-engine experiment
across `wyrd` and its maintained forks (`vortex`, `datafusion`), regardless of
which change packet (`changes/active/<slug>/plan.md`) is the active source of
truth. Root `AGENTS.md` and `agent_docs/rust.md` always apply alongside this
document.

---

## 1. Controlled Ablation Structure (`E0` → `En`)

Every experimental program must be structured as a sequence of controlled,
falsifiable milestones so results are publishable and every gain is
attributable to a specific architectural change:

1. **Frozen Control (`E0`):** Pin exact hardware/resource envelope, dataset,
   query suite, and automated runner script before changing production code.
2. **One Primary Independent Variable per Stage (`E1`…`En`):** Isolate one
   architectural pillar per stage (e.g., ingest/compaction vs. storage layout
   vs. query execution vs. hardware roofline) so each stage yields a clean
   ablation row rather than an unattributable bundle.
3. **Full Multi-Axis Measurement:** Never optimize one metric in isolation.
   Record **all** applicable axes at every milestone:
   - Query Best-Hot and Cold (total + geomean, with strict result verification)
   - Load + Compaction wall time and throughput (rows/s)
   - Storage footprint: **both** live snapshot bytes and total on-disk bytes
     (including metadata and any un-GC'd files) plus file count
   - Multi-tenant regression gates (e.g., `benchmark:l1:bifrost-writes` and
     `benchmark:l1:bifrost-reads`)
4. **General-Purpose Only (`tuned: no`):** Every optimization must be
   general-purpose, on by default, and preserve durability, tenant isolation,
   Iceberg immutability, and distributed single-node/follower parity. Never
   cache query results or add benchmark-specific column/query allowlists.

---

## 2. Eight Mandatory Implementation & Review Rules

Every implementor, researcher, and reviewer must enforce all eight rules:

1. **No monoliths:** Keep code modular, well-structured, and maintainable
   (clean domain module boundaries across `wyrd`, `vortex`, and `datafusion`;
   no god objects or combinatorial sprawl).
2. **Reusable zero-cost abstractions:** Follow idiomatic Rust zero-cost
   abstractions, generic composition, and static dispatch — never duplicate
   logic across key, value, or column shapes.
3. **Research when in doubt:** Whenever uncertain about an architectural
   trade-off, hardware interaction, or lingering bottleneck, run a dedicated
   read-only deep-dive research pass on code and profiles before implementing.
4. **Zero runtime guards:** Fragile runtime correctness guards and allowlists
   are a code smell for bad architecture. Enforce invariants structurally by
   type, data layout, and construction; delete obsolete workarounds when a
   cleaner layout supersedes them.
5. **Mandatory independent Codex review + profiled mini-benchmark before
   official `dist` runs:** Every change must pass an independent read-only
   Codex review for correctness, memory accounting, and regressions **and** be
   confirmed active via both an unprofiled (`--verify`) and profiled
   (`--profile cpu`) small-scale run before spending time on a full `dist`
   build and benchmark.
6. **Log every hypothesis & result:** Record every pre-registered hypothesis,
   measured result, root cause, and lesson learned (including falsified
   hypotheses) in the active packet's `experiment-log.md` and
   `results/ledger.jsonl`.
7. **Consult reference OLAP systems:** Compare designs and bottlenecks against
   predecessor engines (ClickHouse, CedarDB/Umbra, DuckDB, DataFusion) to ground
   expectations in hardware physics rather than guesswork.
8. **Audit before discarding a tested implementation:** Before reverting or
   discarding an optimization that underperformed or regressed, run a targeted
   CPU profile and independent diagnosis to confirm whether the idea itself is
   falsified or merely suffered a wiring/sizing bug.
9. **Repository build & benchmark discipline:** **NEVER set `CARGO_TARGET_DIR`**
   and **only run benchmarks through repository `mise` commands** (never invoke
   benchmark scripts or ad hoc `cargo build` commands directly).

---

## 3. Six-Gate Experimentation & Verification Protocol

No experiment advances to the next stage until all applicable gates pass:

1. **Gate 1 — Unit, Parity, OOM & Lints:** Focused `cargo nextest` unit/parity
   tests (including `Final` + `Partial` distributed parity and
   `pool.reserved() == 0` on drop and OOM), `cargo clippy --tests -- -D warnings`,
   and `mise run fmt`.
2. **Gate 2a — Small-Scale End-to-End `--verify`:** Fast `debug` 1-file/smoke
   end-to-end SQL parity, panic, and memory check.
3. **Gate 2b — Small-Scale `--profile cpu` Wiring Proof:** Profile target
   queries on `debug` and confirm the new fast-path symbols appear in the top
   frames **before** building `dist`.
4. **Gate 3 — Independent Code Review & Remediation:** Independent read-only
   Codex review (using the owning repo's review skill) **fed the Gate 2b
   `samply` CPU profile summary/top frames** alongside the diff, auditing
   correctness, multi-tenant isolation, memory accounting, overengineering,
   invented complexity, and added bottlenecks; resolve all findings and
   re-verify Gates 1–2.
5. **Gate 4a & 4b — Quiet-Host Full-Scale `dist` Run + Profile Slicing &
   Logging:** Commit locally first (no attribution footers; never push unless
   asked), confirm quiet host, run full-scale `--verify` benchmark, slice
   per-query `samply` profiles (using fast `.syms.json` `bisect`, never
   `addr2line` on `dist`), and append both `results/ledger.jsonl` and
   `experiment-log.md`.
6. **Gate 5 — Cross-System Regression & Multi-Tenant Gates:** Run
   `mise run verify:bifrost`, `mise run benchmark:l1:bifrost-reads` (7/7 over
   Parquet), and `mise run benchmark:l1:bifrost-writes` (50-tenant write
   benchmark, verifying zero regression in multi-tenant throughput, tail
   latency, and fair flush/eviction isolation).

---

## 4. Two-Layer Reproducible Experiment Record

Every active experimental packet (`changes/active/<slug>/`) maintains two
synchronized records so results stay audit-ready and directly plottable for
publications:

### A. Machine-Readable Ledger (`results/ledger.jsonl`)
Append one JSON object per official `dist` run:

```json
{
  "exp_id": "E0",
  "date": "2026-12-06",
  "commits": { "wyrd": "...", "vortex": "...", "datafusion": "..." },
  "hardware": "9950X-16vcpu-32gib",
  "dataset_state": "clickbench-state-100-v5",
  "live_bytes": 0,
  "total_disk_bytes": 0,
  "file_count": 0,
  "load_secs": 0.0,
  "cold_s": 0.0,
  "best_hot_s": 0.0,
  "geomean_ms": 0.0,
  "verify_pass": true,
  "l1_reads": "7/7",
  "l1_writes_pass": true,
  "verdict": "KEPT",
  "artifacts_dir": "results/E0/"
}
```

Save compact milestone snapshots (`result.json`, `summary.md`, and symbolized
`profile-top20.txt`) under `results/<exp_id>/`. Never commit multi-MB raw
`samply` `.json.gz` traces.

### B. Pre-Register → Measure → Verdict (`experiment-log.md`)
1. **Before building `dist` (Pre-Registration):** Record the experiment ID,
   hypothesis, predicted delta, exact commits across all repos, and the
   falsification criterion that triggers Rule #8.
2. **Immediately after Gate 4 (Measurement & Verdict):** Fill in the
   multi-axis delta table, top-5 profile shifts, explicit verdict (`KEPT`,
   `REMEDIATED`, or `FALSIFIED & REVERTED`), and 1–2 distilled lessons.

---

## 5. Fork Pinning & Hygiene

- Any new commit in the `vortex` or `datafusion` forks must be reviewed under
  that fork's review skill (`vortex-review` / `datafusion-review`), committed
  locally, pinned in root `Cargo.toml`, synced in
  `crates/vala/vala-bifrost-redux/src/oracle/codec.rs`
  (`ORACLE_VORTEX_REVISION` / `ORACLE_DATAFUSION_REVISION`), and verified with
  `mise exec -- cargo hakari generate`.
- Zero `unsafe` in `wyrd-vortex`, zero `cfg(target_os)` gating, zero
  `#[allow]`/`#[expect]` suppressions, complete rustdoc (`# Errors`,
  `# Panics`), and no plan/wave/benchmark identifiers in production code
  comments.
