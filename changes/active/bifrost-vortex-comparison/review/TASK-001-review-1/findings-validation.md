# TASK-001 Findings Validation

- **Reviewed candidate:** `f800bd481fb4dfb98415f8a7d8442becd4fdf08c` (evidence `4acb12a853d8279e37305d5121a16e5c5d8d6c02`)
- **Base (Arm C):** `8875e825806d44fc8907b3626cc4abb2957aaca3`
- **Vortex fork:** `5c66fada0bde5d9779fa8b954cc0ac4da4e3e7b4`
- **Iceberg fork:** `9850dfd7161fb7f654ad6ef02625142775ad5189`

## Validation of proposed findings

### `FIND-TASK-001-1` (from `PROP-1`) — `CONFIRMED`

- **Classification:** `MISSING`
- **Severity:** High (blocking)
- **Requirement / Authority:** `spec.md` REQ-009 (lines 225-227, 244-245), `spec.md` REQ-001 (lines 89-90), `TASK-001` Scenario 3 (lines 208-218) and Verification and immutable outputs (lines 288-291), binding maintainer decision (`STATE.md` item 38, `design/follow-up-vortex-compaction.md:57-65`, `TASK-002:57-62`).
- **Source verification:**
  - Confirmed `crates/wyrd/wyrd-testing/src/bin/capacity/query/mod.rs:2175-2180`: `Residence::all_published()` checks only `memtable_bytes == 0.0 && staged_members == 0.0 && outstanding_claims == 0.0 && !published.is_empty()`. No Iceberg snapshot or manifest check exists anywhere in `capacity/query/isolated.rs` or `capacity/query/mod.rs`.
  - Confirmed `crates/wyrd/wyrd-testing/src/bin/capacity/query/mod.rs:2261`: `parquet()` filters exclusively on `extension == VORTEX_EXTENSION` (`.vortex`), breaking A/C Parquet discovery if applied as a shared harness patch.
  - Confirmed `crates/wyrd/wyrd-testing/src/bin/capacity/query/telemetry.rs:881` and `crates/wyrd/wyrd-testing/src/bin/capacity/query/ui/workload.rs:466`: both unconditionally open files via `SealedRun::open_recovered`, which cannot read A/C Parquet files; meanwhile `datasets.events` and `logs.records` are never opened to prove their format.
  - Confirmed `crates/wyrd/wyrd-testing/src/bin/capacity/query/isolated.rs:1122-1126`: `Isolated::prepare` does not set `wyrd.forge.enable-compaction=false` on the L1 read tables (whereas `competing.rs:960-978` already has the Iceberg catalog table-property update pattern).
  - Confirmed `TASK-001` records no identical measurement-only harness patch identity for A/C/B.
- **Required fix:** Implement the format-neutral capacity harness changes, published-read Iceberg promotion + actual-format proof, and `wyrd.forge.enable-compaction=false` setup at `crates/wyrd/wyrd-testing/src/bin/capacity/query/`, verify with focused tests, and record the common measurement-only patch identity for A/C/B in `TASK-001`.

## Coverage and non-finding notes

- **REQ-001 through REQ-008:** Confirmed complete and verified against source, independent gate execution (`fmt`, `lints`, `codegen:check`, `check:deps`, `check:tenant-isolation`, focused `vala-bifrost-redux` 44/44 and `capacity` unit test), and recorded journey logs.
- **Oracle journey carry-forward (`43eb604c2` -> `f800bd481`):** Verified via `git log` / `git show` that commits `f6e2b16fb` and `f800bd481` touch only tests, `evidence::bloom_bytes` (used only by `verification_runtime.rs`), and `capacity/query/`; no production Oracle/Scribe/Forge execution path changed after `43eb604c2`. Carrying forward `oracle 64/70` is valid.
- **Hot-path wait audit:** Verified `git diff 8875e8258..f800bd481 -- crates/vala/vala-bifrost-redux/src/scribe/` adds zero `.await` or `block_on` calls. Added awaits in `oracle/vortex_scan.rs` (`validate_file` footer-cache-hit HEAD), `scan_sizing.rs` (zone-map pruning), and `vortex/bloom/reader.rs` (Parquet-order Bloom) sit on sanctioned existing boundaries.
- **Non-blocking nit (not retained as finding):** `Cargo.toml:287` comment still mentions `fallible allocation`, which was removed in Spec Rev 5.
