---
id: TASK-001-R1
kind: remediation
status: proposed
spec: SPEC-bifrost-vortex-comparison
spec_revision: 8
parent_task: TASK-001
findings: [FIND-TASK-001-1]
requirements: [REQ-001, REQ-009]
---

# Remediation: Format-neutral capacity harness with published-read Iceberg promotion proof

## Subject and finding reference

- **Spec:** `SPEC-bifrost-vortex-comparison` revision 8 (`changes/active/bifrost-vortex-comparison/spec.md`)
- **Original task:** `TASK-001` (`changes/active/bifrost-vortex-comparison/tasks/TASK-001-implement-vortex-path.md`)
- **Reviewed candidate:** `f800bd481fb4dfb98415f8a7d8442becd4fdf08c` (evidence `4acb12a853d8279e37305d5121a16e5c5d8d6c02`, base C `8875e825806d44fc8907b3626cc4abb2957aaca3`)
- **Validated finding:** `FIND-TASK-001-1` (`MISSING`, High) in `findings-validation.md`

## Diagnosed gap

`spec.md` REQ-009, `TASK-001` Scenario 3, `TASK-001` Verification and immutable outputs, and the binding maintainer decision (`STATE.md` item 38, `design/follow-up-vortex-compaction.md:57-65`, `TASK-002:57-62`) require that:

1. Published-read setup (`benchmark:l1:bifrost-reads`, `Experiment::Parquet`) proves actual persisted format and real Iceberg promotion across the benchmarked tables, rather than inferring format from filename extension/size or running against hot-published objects.
2. Published-read setup sets `wyrd.forge.enable-compaction=false` on its tables identically in all arms so Forge compaction is equivalently excluded without hidden failed work on B or compaction on C.
3. Measurement-only harness changes are format-neutral and apply identically to A, C, and B without changing A's server behavior, with the common patch/commit identity recorded in `TASK-001` for `TASK-002`.

In candidate `f800bd481`:
- `crates/wyrd/wyrd-testing/src/bin/capacity/query/mod.rs:2175-2180` (`Residence::all_published`) checks only Scribe hot publication (`memtable_bytes == 0.0 && staged_members == 0.0 && outstanding_claims == 0.0 && !published.is_empty()`), never Forge promotion or Iceberg manifests.
- `crates/wyrd/wyrd-testing/src/bin/capacity/query/mod.rs:2261` (`parquet()`) filters only on `extension == VORTEX_EXTENSION`, and `telemetry.rs:881` / `ui/workload.rs:466` open files exclusively as Vortex `SealedRun`, breaking A/C Parquet compatibility and leaving non-span tables (`datasets.events`, `logs.records`) without actual format proof beyond file extension.
- `crates/wyrd/wyrd-testing/src/bin/capacity/query/isolated.rs:1122-1126` (`Isolated::prepare`) never sets `wyrd.forge.enable-compaction=false`, and `TASK-001` records no common measurement-only patch identity for A/C/B.

## Correction boundary, owners, and non-goals

- **Smallest correction boundary:** `crates/wyrd/wyrd-testing/src/bin/capacity/query/{mod.rs,isolated.rs,telemetry.rs,ui/workload.rs}` and `changes/active/bifrost-vortex-comparison/tasks/TASK-001-implement-vortex-path.md` (recording the measurement-only patch identity).
- **Existing owners to reuse:**
  - Iceberg catalog table-property update pattern in `crates/wyrd/wyrd-testing/src/bin/capacity/query/competing.rs:960-978` for setting `wyrd.forge.enable-compaction=false`.
  - Existing Iceberg catalog/table manifest inspection (`iceberg::table::Table` / manifest list / manifest entries) and existing Parquet (`ParquetRecordBatchReaderBuilder` / `ParquetMetaDataReader`) and Vortex (`SealedRun::open_recovered`) footer readers.
- **Preserved behavior:** All existing L1 fixture sizes, SQL queries, client counts, phase/window plans, selectors, official report schema, and all passing REQ-001..REQ-008 Bifrost Vortex production code remain unchanged.
- **Non-goals:** Do not modify production Scribe/Oracle/Forge/Vortex code, fork repositories, or `Cargo.toml`; do not execute TASK-002 benchmarks; do not introduce a new benchmark runner or comparison reader.

## Observable closure scenarios

1. **Format-neutral discovery and footer inspection (unit/integration in `wyrd-testing --bin capacity`):**
   - `parquet()` / `parquet_bytes()` discovers both `.parquet` and `.vortex` data objects for a table and ignores other tables and metadata JSON.
   - `shredded_keys()` and `published_rows()` read both Parquet and sealed Vortex files accurately, and reject a file whose content does not match a valid Parquet or Vortex footer (e.g., a renamed or corrupt file).
2. **Published-read setup proves Iceberg promotion, actual format, and compaction exclusion (focused integration/unit proof in `wyrd-testing --bin capacity`):**
   - `Isolated::prepare` for `Experiment::Parquet` sets `wyrd.forge.enable-compaction=false` on the benchmarked tables, waits for Forge promotion (not just Scribe hot publication), and verifies that each benchmarked table's current Iceberg snapshot manifests contain active data files whose declared `DataFileFormat` and physical file headers/footers match the arm's expected format.
   - Negative check: a table with only hot-published files (no promoted Iceberg snapshot/manifest entries) or a file whose physical format disagrees with its manifest/extension is refused by the setup proof.
3. **Common measurement-only patch recorded in `TASK-001`:**
   - Record the exact commit/patch identity for the measurement-only harness changes in `TASK-001` and confirm it applies cleanly to A (`66269308a`), C (`8875e8258`), and B without altering A's server behavior.

## Required verification commands

```sh
mise run fmt
mise run lints
mise exec -- cargo nextest run --locked -p wyrd-testing --bin capacity -E 'test(/^query::/)'
```

## Implementation evidence

- **Status:** `IMPLEMENTED` (behavioral verification PASS; remediation TDD PASS — RED then GREEN).
- **Closure scenario 1 (format-neutral discovery and footer inspection):**
  - Added `crates/wyrd/wyrd-testing/src/bin/capacity/query/format.rs` (`is_data_object`, `inspect_data_file`, `DataFormat`, `DataFileFooter`) and `arm_format.rs` (Parquet-only on A/C; Parquet + sealed Vortex on B). Updated `mod.rs::parquet()`, `telemetry.rs::shredded_keys()`, and `ui/workload.rs::published_rows_in()`.
  - RED before implementation on B: `mise exec -- cargo nextest run --locked -p wyrd-testing --bin capacity --no-capture -E 'test(=query::tests::parquet_bytes_count_only_the_tables_own_objects) | test(=query::telemetry::tests::shredded_keys_reads_parquet_and_rejects_corrupt_files)'` — 0/2 passed (`left: 4, right: 7` missing `.parquet`; `invalid magic bytes, got [80, 65, 82, 49]` rejecting Parquet in Vortex-only reader).
  - GREEN selectors: `query::tests::parquet_bytes_count_only_the_tables_own_objects`, `query::format::tests::is_data_object_matches_parquet_and_vortex_only`, `query::telemetry::tests::shredded_keys_reads_parquet_and_rejects_corrupt_files`, `query::ui::workload::tests::published_rows_reads_parquet_and_rejects_corrupt_files`, `query::arm_format::tests::vortex_and_parquet_footers_are_read_and_mismatches_rejected` (B), `query::arm_format::tests::parquet_arm_rejects_vortex_files` (A/C).
- **Closure scenario 2 (Iceberg promotion, actual format, and compaction exclusion):**
  - Added `wait_for_promotion_and_disable_compaction`, `disable_compaction`, `verify_table_promotion`, `verify_promoted_files`, and `PARQUET_READ_TABLES` in `format.rs` (reusing `operator_catalog` and `ENABLE_COMPACTION` shared with `competing.rs`), and wired `wait_for_promotion_and_disable_compaction` into `isolated.rs::Isolated::prepare` for `Experiment::Parquet`.
  - GREEN selectors: `query::format::tests::promotion_proof_accepts_promoted_parquet_and_refuses_hot_only_or_corrupt` (A/C/B — proves promoted Parquet acceptance and refusal of hot-only, partially promoted, corrupt physical bytes, and unsupported manifest format), `query::arm_format::tests::promotion_proof_accepts_vortex_and_refuses_mismatched_format` (B — proves promoted Vortex acceptance and refusal of Parquet-labeled manifest or Parquet bytes disguised as `.vortex`).
- **Closure scenario 3 (cross-arm patches recorded in `TASK-001`):**
  - **Arm A:** branch `bifrost-vortex-arm-a`, worktree `/home/thorrester/Documents/GitHub/wyrd-worktrees/bifrost-vortex-arm-a`, commit `563c863baa15826321af7152ce408cf450187773` over `66269308abd8ec9c8e0366aec9fda08c0753ff62` — `mise run fmt` PASS, `mise run lints` PASS, `capacity` `test(/^query::/)` 44/44 PASS.
  - **Arm C:** branch `bifrost-vortex-arm-c`, worktree `/home/thorrester/Documents/GitHub/wyrd-worktrees/bifrost-vortex-arm-c`, commit `6f65e7af5e60820b9c3234449954768b8f381d51` over `8875e825806d44fc8907b3626cc4abb2957aaca3` — `mise run fmt` PASS, `mise run lints` PASS, `capacity` `test(/^query::/)` 44/44 PASS.
  - **Arm B:** branch `wyrd-vortex`, worktree `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex`, commit `c9226cf4bcd434cb5befa3b0223fbcab155dba22` over `4acb12a853d8279e37305d5121a16e5c5d8d6c02` — `mise run fmt` PASS, `mise run lints` PASS, `capacity` `test(/^query::/)` 45/45 PASS.
  - Non-goals preserved: zero production Scribe/Oracle/Forge/Vortex, fork, `Cargo.toml`, or migration changes; zero `#[allow]`/`#[ignore]`; no benchmarks executed.
  - Material limit: `wait_for_promotion_and_disable_compaction` end-to-end execution against a live release `wyrd-server` runs when TASK-002 executes `benchmark:l1:bifrost-reads`; its core Iceberg-manifest / disk-coverage / physical-footer / format-mismatch proof is unit-verified across A, C, and B.
